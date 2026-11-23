"""Check same-frame spot admission, D32 backing and receiver pixels for matched native holds."""

import argparse
from itertools import groupby
import json
import math
import re
from pathlib import Path
from statistics import median
from typing import NamedTuple

from PIL import Image


PLANE_BYTES = 2048 * 2048 * 4
ARMS = {"zero": 0, "one": 1, "two": 2}
CONTROLS = {"west_lit": -5.65, "west_blocked": -4, "off_cone": 0,
            "east_blocked": 4, "east_lit": 5.65}
ENTITY = r"\d+v\d+"
SELECTED_LIGHT = re.compile(r'\("room-a", (' + ENTITY + r'), (' + ENTITY + r'), "(west|east)"\)')
FADE = re.compile(
    r"\((" + ENTITY + r"), (true|false), (\d+), (?:None|Some\((\d+)\))\)"
)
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


class FadeSample(NamedTuple):
    frame: int
    root: str | None
    entity: str | None
    name: str | None
    desired: bool
    weight: int
    completed: int | None
    has_view: bool


def validate_fade(log):
    lines = ESCAPES.sub("", log.read_text(encoding="utf-8-sig")).splitlines()
    states = []
    prepared = {}
    backing_frames = set()
    for line in lines:
        if "authored spot stock shadow backing" in line:
            backing_frames.add(integer(line, "frame"))
        elif "authored spot stock shadow prepared pass" in line:
            frame = integer(line, "frame")
            light = PREPARED_LIGHT.search(line)
            require(light, f"{log}: prepared pass has no light at frame {frame}")
            prepared.setdefault(frame, []).append(light[1])
        elif "authored spot shadow selection" in line:
            frame = integer(line, "frame")
            owners = SELECTED_LIGHT.findall(line)
            fades = FADE.findall(line)
            has_view = "view_receipt=[]" not in line
            require(len(owners) == len(fades) <= 1,
                    f"{log}: expected one or zero fading maps in frame {frame}")
            require(integer(line, "active_plane_bytes") == PLANE_BYTES * len(owners),
                    f"{log}: fading map lost its depth charge in frame {frame}")
            if not fades:
                states.append(FadeSample(frame, None, None, None, False, 0, None, has_view))
                continue
            root, entity, name = owners[0]
            actor, desired, weight, completed = fades[0]
            require(actor == entity and 0 <= int(weight) <= 255,
                    f"{log}: detached fade state in frame {frame}")
            states.append(FadeSample(frame, root, entity, name, desired == "true", int(weight),
                                     int(completed) if completed else None, has_view))

    groups = [list(samples) for _, samples in groupby(states, key=lambda state: state.entity)]
    for former, latter in zip(groups, groups[1:]):
        old, new = former[0], latter[0]
        if (old.name, new.name, new.root, new.weight, new.completed) != (
            "west", "east", old.root, 0, None
        ):
            continue
        retiring = [state for state in former if not state.desired]
        if not any(state.desired and state.weight == 255 for state in former):
            continue
        if not any(0 < state.weight < 255 for state in retiring):
            continue
        full = next((i for i, state in enumerate(latter) if state.weight == 255), None)
        if full is None:
            continue
        incoming = latter[:full + 1]
        if not any(0 < state.weight < 255 for state in incoming):
            continue
        down = [state.weight for state in retiring]
        up = [state.weight for state in incoming]
        require(down == sorted(down, reverse=True) and up == sorted(up),
                f"{log}: visible weight reversed during the measured handoff")
        require(all(state.desired and (state.weight == 0 or state.completed is not None)
                    for state in incoming),
                f"{log}: pending or retiring shadow gained visibility")
        require(all(prepared.get(state.frame) == [state.entity] for state in retiring + incoming),
                f"{log}: handoff lacks a matching per-frame prepared pass")
        negative = next((state.frame for state in states if state.frame > incoming[-1].frame
                         and state.entity is None and state.has_view
                         and state.frame in backing_frames and state.frame not in prepared), None)
        require(negative is not None, f"{log}: missing a later rendered view with zero spot maps")
        return {
            "outgoing": {"light": old.entity, "weights": down},
            "incoming": {"light": new.entity, "weights": up},
            "room_root": old.root,
            "handoff_frame": new.frame,
            "later_empty_view_frame": negative,
        }
    raise ValueError(f"{log}: no complete same-room west-to-east fade and empty-view control")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, nargs="?",
                        help="same-build captures named {left,right}-{zero,one,two}.{png,log}")
    parser.add_argument("--fade-log", type=Path,
                        help="single-room west-to-east run followed by the backwards control")
    args = parser.parse_args()
    if (args.directory is None) == (args.fade_log is None):
        parser.error("provide a capture directory or --fade-log")
    try:
        result = validate_fade(args.fade_log) if args.fade_log else validate(args.directory)
        print(json.dumps(result, indent=2))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
