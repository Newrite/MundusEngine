"""Check same-frame spot admission, D32 backing and receiver pixels for matched native holds."""

import argparse
import json
import math
import re
from pathlib import Path
from statistics import median

from PIL import Image


PLANE_BYTES = 2048 * 2048 * 4
ARMS = {"zero": 0, "one": 1, "two": 2}
CONTROLS = {"west_lit": -5.65, "west_blocked": -4, "off_cone": 0,
            "east_blocked": 4, "east_lit": 5.65}
ENTITY = r"\d+v\d+"
SELECTED_LIGHT = re.compile(r'\("room-a", (' + ENTITY + r'), (' + ENTITY + r'), "(west|east)"\)')
PREPARED_LIGHT = re.compile(r"\blight=Some\(MainEntity\((" + ENTITY + r")\)\)")
ESCAPES = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


def require(condition, problem):
    if not condition:
        raise ValueError(problem)


def field(line, name):
    match = re.search(rf"\b{name}=([^ ]+)", line)
    require(match, f"missing {name} in {line}")
    return match[1]


def integer(line, name):
    return int(field(line, name))


def receipts(log, expected):
    lines = ESCAPES.sub("", log.read_text(encoding="utf-8-sig")).splitlines()
    requests = [int(re.search(r"mesh_frame=(\d+)", line)[1])
                for line in lines if "spawn capture request mesh_frame=" in line]
    require(len(requests) == 1, f"{log}: expected one screenshot request")
    frame = requests[0]
    require(any(f"spawn capture receipt mesh_frame={frame}" in line for line in lines)
            and any("spawn capture saved:" in line for line in lines),
            f"{log}: screenshot was not confirmed")
    events = [line for line in lines if re.search(rf"\bframe={frame}(?:\s|$)", line)]
    selected = [line for line in events if "authored spot shadow selection" in line]
    backing = [line for line in events if "authored spot stock shadow backing" in line]
    prepared = [line for line in events if "authored spot stock shadow prepared pass" in line]
    require(len(selected) == 1 and len(backing) == 1,
            f"{log}: expected one app selection and one shared backing in frame {frame}")
    selection = selected[0]
    chosen = SELECTED_LIGHT.findall(selection)
    require(len(chosen) == len(expected) and {name for _, _, name in chosen} == expected,
            f"{log}: requested {sorted(expected)} but selected {chosen}")
    require(field(selection, "availability") == ("Ready" if expected else "InsufficientDepthBytes"),
            f"{log}: unexpected capacity state")
    count = len(expected)
    require(integer(selection, "slots") == count
            and integer(selection, "plane_bytes") == PLANE_BYTES
            and integer(selection, "active_plane_bytes") == count * PLANE_BYTES,
            f"{log}: inconsistent admitted D32 bytes")

    prepared_ids = []
    slots = set()
    for line in prepared:
        light = PREPARED_LIGHT.search(line)
        require(light, f"{log}: prepared pass has no exact main-world light")
        prepared_ids.append(light[1])
        pass_name = field(line, "pass")
        require(pass_name.startswith("shadow_spot_light_"), f"{log}: unexpected pass {pass_name}")
        slots.add(int(pass_name.rsplit("_", 1)[1]))
    require(len(prepared_ids) == count and set(prepared_ids) == {light for _, light, _ in chosen}
            and slots == set(range(count)),
            f"{log}: prepared spot ownership or physical slot changed in capture frame {frame}")

    texture = backing[0]
    layers = integer(texture, "layers")
    require(field(texture, "format") == "Depth32Float"
            and integer(texture, "width") == integer(texture, "height") == 2048
            and integer(texture, "directional_spot_depth_bytes") == layers * PLANE_BYTES,
            f"{log}: expected stock 2048x2048 D32 shared backing")
    return {"frame": frame, "selected": [
        {"space": "room-a", "light_id": name, "root": root, "entity": entity}
        for root, entity, name in chosen
    ], "prepared_slots": sorted(slots), "backing_layers": layers,
        "backing_nominal_bytes": layers * PLANE_BYTES}


def measure(path, eye):
    with Image.open(path) as image:
        rgb = image.convert("RGB")
    width, height = rgb.size
    scale = 11.9 * math.tan(math.pi / 8) * width / height
    result = {}
    for label, world_x in CONTROLS.items():
        pixel_x = round(width * (1 + (world_x - eye) / scale) / 2 - .5)
        pixel_y = height // 2 - 1
        require(3 <= pixel_x < width - 3 and 3 <= pixel_y < height - 3,
                f"{path}: projected control {label} falls outside the screenshot")
        samples = [
            rgb.getpixel((x, y)) for y in range(pixel_y - 3, pixel_y + 4)
            for x in range(pixel_x - 3, pixel_x + 4)
        ]
        level = median(0.2126 * red + 0.7152 * green + 0.0722 * blue
                       for red, green, blue in samples)
        result[label] = {"center": [pixel_x, pixel_y], "median_display_luma": round(level, 3)}
    return (width, height), result


def check_pixels(measured, eye):
    luma = {arm: {name: item["median_display_luma"] for name, item in points.items()}
            for arm, points in measured.items()}
    for label in ("west_lit", "east_lit", "off_cone"):
        values = [luma[arm][label] for arm in ARMS]
        require(max(values) - min(values) <= max(4, luma["two"][label] * 0.06),
                f"{eye}: stable receiver {label} changed across caps: {values}")
    for light in ("west", "east"):
        lit = luma["zero"][f"{light}_lit"]
        require(lit - luma["zero"]["off_cone"] >= 8,
                f"{eye}: {light} lit control barely exceeds the off-cone center")
        label = f"{light}_blocked"
        shadowed = luma["two"][label]
        unshadowed = luma["zero"][label]
        delta = unshadowed - shadowed
        require(delta >= 8, f"{eye}: {light} blocker has only {delta:.1f} display levels of contrast")
        reference = "two" if (eye, light) in {("left", "west"), ("right", "east")} else "zero"
        require(abs(luma["one"][label] - luma[reference][label]) <= max(4, 0.2 * delta),
                f"{eye}: {light} pixel did not match its {reference}-slot control: "
                f"{luma['one'][label]:.1f}, expected about {luma[reference][label]:.1f}")


def validate(directory):
    report = {}
    for side, eye, winner in (("left", -2.8, "west"), ("right", 2.8, "east")):
        expected = {"zero": set(), "one": {winner}, "two": {"west", "east"}}
        observed = {arm: receipts(directory / f"{side}-{arm}.log", owners)
                    for arm, owners in expected.items()}
        baseline = observed["zero"]["backing_layers"]
        require(all(observed[arm]["backing_layers"] == baseline + count
                    for arm, count in ARMS.items()),
                f"{side}: backing did not add exactly one layer per admitted spot")
        captures = {arm: measure(directory / f"{side}-{arm}.png", eye) for arm in ARMS}
        sizes = {size for size, _ in captures.values()}
        require(len(sizes) == 1, f"{side}: mismatched physical screenshot sizes: {sorted(sizes)}")
        measured = {arm: points for arm, (_, points) in captures.items()}
        check_pixels(measured, side)
        report[side] = {arm: dict(observed[arm], image_extent=captures[arm][0],
                                 receiver_controls=measured[arm]) for arm in ARMS}
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path,
                        help="same-build captures named {left,right}-{zero,one,two}.{png,log}")
    args = parser.parse_args()
    try:
        print(json.dumps(validate(args.directory), indent=2))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
