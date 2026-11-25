"""Check same-frame spot admission, D32 backing and receiver pixels for matched native holds."""

import argparse
import ast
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


def log_lines(log):
    return ESCAPES.sub("", log.read_text(encoding="utf-8-sig")).splitlines()


def capture_frame(log, lines):
    requests = [int(re.search(r"mesh_frame=(\d+)", line)[1])
                for line in lines if "spawn capture request mesh_frame=" in line]
    require(len(requests) == 1, f"{log}: expected one screenshot request")
    frame = requests[0]
    require(any(f"spawn capture receipt mesh_frame={frame}" in line for line in lines)
            and any("spawn capture saved:" in line for line in lines),
            f"{log}: screenshot was not confirmed")
    return frame


def receipts(log, expected):
    lines = log_lines(log)
    return frame_receipts(log, lines, capture_frame(log, lines), expected)


def frame_receipts(log, lines, frame, expected):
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


HDR_PAIRS = (("west_blocked", "west_lit"), ("east_blocked", "east_lit"),
             ("off_cone", "west_lit"))
HDR_VALUE = re.compile(r"scene_linear_rgba=(\[[^\]]+\])")
HDR_WORLD = re.compile(r"opaque_world=Some\(Vec3\(([^)]+)\)\)")


def fixture_capture(log, lines):
    frame = capture_frame(log, lines)
    receipt = [line for line in lines if "spawn fixture capture " in line
               and integer(line, "mesh_frame") == frame]
    require(len(receipt) == 1, f"{log}: missing actual capture exposure and settling receipt")
    receipt = receipt[0]
    require(integer(receipt, "settled_ms") >= 2000 and float(field(receipt, "exposure_ev100")) == 2.0,
            f"{log}: capture lacks 2 s of readiness at EV100 2")
    return frame, receipt


def hdr_optics(log, expected, eye):
    lines = log_lines(log)
    image_frame, receipt = fixture_capture(log, lines)
    eye_entity = field(receipt, "eye")
    pairs = [line for line in lines if "spawn fixture HDR pair " in line]
    require([integer(line, "pair") for line in pairs] == list(range(len(HDR_PAIRS))),
            f"{log}: missing or re-ordered paired HDR controls")
    controls = {}
    for note in pairs:
        id, frame = integer(note, "id"), integer(note, "frame")
        require(frame < image_frame, f"{log}: HDR readback belongs after the settled image")
        matching = [line for line in lines if re.search(rf"viewport_hdr id={id} frame={frame}\s", line)]
        require(len(matching) == 2, f"{log}: missing exact rendered HDR pair {id}")
        ownership = frame_receipts(log, lines, frame, expected) if expected is not None else None
        for role, label in zip(("receiver", "control"), HDR_PAIRS[integer(note, "pair")]):
            line = next((line for line in matching if field(line, "role") == role), "")
            require(line and field(line, "status") == "matched_opaque_depth"
                    and field(line, "eye") == eye_entity,
                    f"{log}: missing matched opaque depth on eye {eye_entity} for {label}")
            require(math.isclose(float(field(line, "exposure")), 2**-2 / 1.2, rel_tol=1e-5),
                    f"{log}: extracted HDR frame used a different exposure for {label}")
            world = HDR_WORLD.search(line)
            rgba = HDR_VALUE.search(line)
            require(world and rgba, f"{log}: missing HDR color or reconstructed position for {label}")
            world = tuple(map(float, world[1].split(",")))
            rgba = ast.literal_eval(rgba[1])
            require(len(rgba) == 4 and all(math.isfinite(v) for v in rgba)
                    and math.dist(world, (CONTROLS[label], 1.7, -11.9)) < 0.04,
                    f"{log}: wrong or invalid HDR receiver {label}: {world}, {rgba}")
            capture_eye = re.search(r"eye_position=Vec3\(([^)]+)\)", line)
            require(capture_eye and math.dist(tuple(map(float, capture_eye[1].split(","))),
                                             (eye, 1.7, 0)) < 0.001,
                    f"{log}: HDR receiver moved from its held eye")
            luma = 0.2126 * rgba[0] + 0.7152 * rgba[1] + 0.0722 * rgba[2]
            sample = {"frame": frame, "rgb_linear": rgba[:3], "luma_linear": luma,
                      "receiver_world": world, "ownership": ownership}
            if label in controls:
                require(math.isclose(controls[label]["luma_linear"], luma, rel_tol=0.02, abs_tol=1e-5),
                        f"{log}: repeated HDR lit control changed before image capture")
            controls[label] = sample
    return {"capture_frame": image_frame, "ev100": 2, "settled_ms": integer(receipt, "settled_ms"),
            "controls": controls}


def validate_optical(directory):
    report = {}
    for side, eye, winner in (("left", -2.8, "west"), ("right", 2.8, "east")):
        expected = {"zero": set(), "one": {winner}, "two": {"west", "east"}, "stock": None}
        linear = {arm: hdr_optics(directory / f"{side}-{arm}.log", owners, eye)
                  for arm, owners in expected.items()}
        measured = {arm: {name: sample["luma_linear"] for name, sample in arm_report["controls"].items()}
                    for arm, arm_report in linear.items()}
        for label in CONTROLS:
            reference = measured["two"][label]
            require(math.isclose(measured["stock"][label], reference, rel_tol=0.06, abs_tol=1e-5),
                    f"{side}: stock HDR and two-slot HDR differ at {label}")
            if label.endswith("_lit") or label == "off_cone":
                require(all(math.isclose(c[label], reference, rel_tol=0.06, abs_tol=1e-5)
                            for c in measured.values()), f"{side}: HDR control changed at {label}")
                continue
            unshadowed = measured["zero"][label]
            delta = unshadowed - reference
            require(delta > 1e-5, f"{side}: no linear blocker contrast at {label}")
            one_reference = "two" if label == f"{winner}_blocked" else "zero"
            require(abs(measured["one"][label] - measured[one_reference][label]) <= max(1e-5, 0.2 * delta),
                    f"{side}: wrong linear fallback/visibility at {label}")
        report[side] = {"pre_tonemap_linear": linear}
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


def validate_fade(log, round_trip=False):
    lines = log_lines(log)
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
    handoffs = {}
    for former, latter in zip(groups, groups[1:]):
        old, new = former[0], latter[0]
        direction = (old.name, new.name)
        if direction not in {("west", "east"), ("east", "west")} or (new.root, new.weight, new.completed) != (
            old.root, 0, None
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
        handoffs.setdefault(direction, {
            "outgoing": {"light": old.entity, "weights": down},
            "incoming": {"light": new.entity, "weights": up},
            "room_root": old.root,
            "handoff_frame": new.frame,
            "full_frame": incoming[-1].frame,
        })
    forward = handoffs.get(("west", "east"))
    require(forward, f"{log}: no complete same-room west-to-east fade")
    returned = handoffs.get(("east", "west"))
    if round_trip:
        require(returned and forward["full_frame"] < returned["handoff_frame"],
                f"{log}: no complete reverse handoff after the right hold")
        legs = motion_legs(log, lines)
        require(legs[0] <= forward["handoff_frame"] < legs[2]
                and legs[2] <= returned["handoff_frame"] < legs[4],
                f"{log}: handoff occurred outside its continuous move or endpoint hold")
        final, receipt = fixture_capture(log, lines)
        require("rotation=[0.0, 1.0, 0.0, 0.0]" in receipt
                or "rotation=[0.0, -1.0, 0.0, 0.0]" in receipt,
                f"{log}: final camera rotation was not backwards")
        no_map = next((state for state in states if state.frame == final), None)
        require(no_map and no_map.has_view and no_map.entity is None,
                f"{log}: backwards capture still had a spot selection")
    else:
        final = next((state.frame for state in states if state.frame > forward["full_frame"]
                      and state.entity is None and state.has_view
                      and state.frame in backing_frames and state.frame not in prepared), None)
    require(final is not None and final in backing_frames and final not in prepared,
            f"{log}: missing a later rendered view with zero spot maps")
    if round_trip:
        return {"left_to_right": forward, "right_to_left": returned, "backwards_frame": final}
    return {**forward, "later_empty_view_frame": final}


def motion_legs(log, lines):
    events = [line for line in lines if "spawn fixture motion leg " in line]
    require([integer(line, "leg") for line in events] == list(range(6)),
            f"{log}: expected all six motion legs")
    legs = [integer(line, "frame") for line in events]
    receipts = [line for line in lines if "authored spot shadow selection " in line]
    for start, end, direction in [(legs[0], legs[1], 1), (legs[2], legs[3], -1)]:
        positions = []
        for line in receipts:
            if start <= integer(line, "frame") < end:
                eye = re.search(r"view_receipt=\[\(.*?, Vec3\(([^,]+),", line)
                require(eye, f"{log}: live motion lost its camera")
                positions.append(float(eye[1]))
        require(len(set(positions)) >= 8 and (positions[-1] - positions[0]) * direction >= 5.2
                and all((b - a) * direction >= -1e-5 for a, b in zip(positions, positions[1:])),
                f"{log}: incomplete continuous camera movement")
    return legs


def validate_fog(log):
    lines = log_lines(log)
    legs = motion_legs(log, lines)
    final, receipt = fixture_capture(log, lines)
    position = re.search(r"position=Vec3\(([^)]+)\)", receipt)
    require(position and math.dist(tuple(map(float, position[1].split(","))),
                                   (11.5, 1.7, -10.8)) <= .001
            and "rotation=[0.0, 0.0, 0.0, 1.0]" in receipt,
            f"{log}: final fog capture missed the backdrop-edge pose")
    selections = [line for line in lines if "authored spot shadow selection " in line]
    final_selection = next((line for line in selections if integer(line, "frame") == final), "")
    backing = [line for line in lines if "authored spot stock shadow backing " in line
               and integer(line, "frame") == final]
    require(final_selection and field(final_selection, "pinned") == "None"
            and integer(final_selection, "active_plane_bytes") == 0
            and "selected=[]" in final_selection and len(backing) == 1
            and integer(backing[0], "layers") == 2
            and field(backing[0], "format") == "Depth32Float",
            f"{log}: final fog frame retained a spot slot or lost its directional backing")
    reports = [line for line in lines if "main view sun volumetric fog settings" in line]
    supplied = next((line for line in reports if "local_light: ShadowedSpot" in line), "")
    match = re.search(r"spot: Some\((" + ENTITY + r")\)", supplied)
    require(match and any("spot: None" in line and "local_light: NoEligibleSpot" in line
                          for line in reports[reports.index(supplied) + 1:]),
            f"{log}: no actual fog donor or subsequent fog withdrawal")
    donor = match[1]
    retained = [line for line in lines if "authored spot shadow selection " in line
                and legs[0] <= integer(line, "frame") < legs[4]]
    require(retained and all(field(line, "pinned") == f"Some({donor})"
                             and [light for _, light, _ in SELECTED_LIGHT.findall(line)] == [donor]
                             and integer(line, "active_plane_bytes") == PLANE_BYTES
                             for line in retained),
            f"{log}: fog donor lost its charged plane during relevant movement")
    rendered = {}
    for line in lines:
        if "authored spot stock shadow prepared pass " in line:
            spot = PREPARED_LIGHT.search(line)
            require(spot, f"{log}: missing prepared fog light identity")
            rendered.setdefault(integer(line, "frame"), []).append(spot[1])
    require(all(rendered.get(integer(line, "frame")) == [donor] for line in retained)
            and final not in rendered and any("spawn capture confirmed native sun volumetric fog GPU span"
                                               in line for line in lines),
            f"{log}: missing fog donor preparations, final withdrawal or native fog span")
    return {"pinned_donor": donor, "pinned_frames": len(retained), "withdrawn_frame": final,
            "final_gpu_fog_span_observed": True}



if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, nargs="?",
                        help="same-build captures named {left,right}-{zero,one,two}.{png,log}")
    parser.add_argument("--fade-log", type=Path,
                        help="single-room west-to-east run followed by the backwards control")
    parser.add_argument("--optical", action="store_true", help="check EV100 2 paired linear HDR independently of the PNG gate")
    parser.add_argument("--round-trip", action="store_true", help="require both recorded motion legs")
    parser.add_argument("--fog-log", type=Path, help="check an actual fog donor and its withdrawal")
    args = parser.parse_args()
    if sum(value is not None for value in (args.directory, args.fade_log, args.fog_log)) != 1:
        parser.error("provide a capture directory, --fade-log or --fog-log")
    try:
        if args.fog_log:
            result = validate_fog(args.fog_log)
        elif args.fade_log:
            result = validate_fade(args.fade_log, args.round_trip)
        elif args.optical:
            result = validate_optical(args.directory)
        else:
            result = validate(args.directory)
        print(json.dumps(result, indent=2))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
