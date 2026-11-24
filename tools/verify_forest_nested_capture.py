"""Inventory ordinary forest logs and reduce matched physical tier receipts."""

import argparse
import json
import math
import re
from collections import Counter
from pathlib import Path
from statistics import median


PHASES = (
    "opaque_prepass", "mask_prepass", "opaque_deferred", "mask_deferred",
    "opaque_forward", "mask_forward",
)
CPU_PATHS = ("demand", "visibility", "extraction", "specialization", "queue")
TIERS = (128, 256, 512, 1024)
ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
EVENTS = {
    "forest runtime scoped color submitted": "primary_submission",
    "forest runtime promoted cut physically emitted": "promotion_submission",
    "forest runtime scoped source work": "scoped_source_work",
    "forest main Update visits": "room_update_work",
    "forest main physical frame": "diagnostic_lower_submission",
    "forest upper primary physical frame": "diagnostic_upper_submission",
}
PHASE_COST = re.compile(r"PhaseCost \{ commands: (\d+), instances: (\d+), indices: (\d+) \}")
ROOT = re.compile(r"\broot=HlodNode \{ level: Cell(\d+), xz: \[(-?\d+), (-?\d+)\] \}")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def uint(value):
    require(type(value) is int and value >= 0, f"invalid counter: {value!r}")
    return value


def sha256(value):
    require(isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value),
            f"invalid capture fingerprint: {value!r}")
    return value


def node(data):
    width, x, z = data
    require(width in TIERS and type(x) is int and type(z) is int, f"invalid node: {data}")
    return width, x, z


def footprint_tiles(footprint, width):
    parent, x, z = footprint
    require(width in TIERS and width <= parent, "tier is outside the shared footprint")
    span = parent // width
    return {(width, x * span + dx, z * span + dz) for dx in range(span) for dz in range(span)}


def physical_cost(phases):
    require(set(phases) == set(PHASES), "all six physical phases must be explicit")
    result = {}
    for phase in PHASES:
        draws = uint(phases[phase]["draws"])
        indices = uint(phases[phase]["indices"])
        require(indices % 3 == 0 and bool(indices) == bool(draws),
                f"{phase} requires submitted indexed triangle-list commands")
        result[phase] = {"draws": draws, "triangles": indices // 3}
    return result


def cpu_work(counters):
    require(set(counters) == set(CPU_PATHS), "incomplete footprint-specific CPU path counters")
    return {name: uint(counters[name]) for name in CPU_PATHS}


def alpha_stats(row, phases):
    alpha = row["alpha"]
    result = {}
    for path in ("deferred", "forward"):
        stats = alpha.get(path)
        draws = phases[f"mask_{path}"]["draws"]
        if draws:
            require(stats is not None, f"missing physical mask statistics for {path}")
            invocations = uint(stats["invocations"])
            visible = uint(stats["visible_pixels"])
            require(invocations >= visible > 0, f"missing visible {path} alpha contribution")
            result[path] = (invocations, visible)
        else:
            require(stats is None or stats == {"invocations": 0, "visible_pixels": 0},
                    f"nonzero mask statistics on the empty {path} scope")
    return result


def read_samples(path):
    try:
        with path.open(encoding="utf-8-sig") as stream:
            for line_number, line in enumerate(stream, 1):
                if line.strip():
                    yield json.loads(line)
    except json.JSONDecodeError as error:
        raise ValueError(f"{path}:{line_number}: {error}") from error


def sample_cost(row):
    for name in ("camera", "render_eye", "gpu_submission"):
        uint(row[name])
    require(row["submitted_frame"] == row["app_frame"],
            "render submission and application frame differ")
    phases = physical_cost(row["phases"])
    color = tuple(phases[phase] for phase in PHASES[2:])
    draws = sum(phase["draws"] for phase in color)
    require(draws > 0, "missing physical color commands")
    return {
        "draws": draws,
        "triangles": sum(phase["triangles"] for phase in color),
        "phases": phases,
        "covered_cpu": cpu_work(row["covered_cpu"]),
        "representative_cpu": cpu_work(row["representative_cpu"]),
        "alpha": alpha_stats(row, phases),
    }


def compare_arm(path, spec, pins, footprint, width):
    expected = footprint_tiles(footprint, width)
    selection = spec["frames"]
    if selection and type(selection[0]) is int:
        selection = [selection]
    windows = sorted(tuple(map(uint, pair)) for pair in selection)
    require(windows and all(start <= end for start, end in windows), f"{path}: invalid selected windows")
    require(all(a[1] < b[0] for a, b in zip(windows, windows[1:])),
            f"{path}: overlapping selected windows")
    by_pose = {}
    frames = set()
    for row in read_samples(path):
        frame = uint(row["app_frame"])
        if row["view"] != spec["view"] or not any(start <= frame <= end for start, end in windows):
            continue
        if node(row["footprint"]) != footprint:
            continue
        require(frame not in frames, f"{path}: duplicate scope receipt at {frame}")
        frames.add(frame)
        require(row["pins"] == pins, f"{path}: capture input changed at {frame}")
        require(row["complete_submission"] is True, f"{path}: partial emission at {frame}")
        tiles = [node(tile) for tile in row["submitted_tiles"]]
        require(len(tiles) == len(set(tiles)) and set(tiles) == expected,
                f"{path}: mixed, incomplete, or overlapping tier at {frame}")
        pose = sha256(row["pose"])
        coverage = sha256(row["coverage"])
        cut = sample_cost(row)
        require(not any(cut["covered_cpu"].values()),
                f"{path}: covered stock revisited at {frame}: {cut['covered_cpu']}")
        require(type(row["demand_rebuilt"]) is bool, "missing demand rebuild witness")
        by_pose.setdefault((pose, coverage), []).append((cut, row["demand_rebuilt"]))
    require(len(frames) == sum(end - start + 1 for start, end in windows),
            f"{path}: missing scoped submissions in the selected hold")
    return by_pose


def representative_costs(samples):
    rebuild = [counts["representative_cpu"]["demand"] for counts, rebuilt in samples if rebuilt]
    require(rebuild, "each matched pose needs a sampled demand rebuild")
    return {
        name: median(rebuild if name == "demand" else
                     [counts["representative_cpu"][name] for counts, _ in samples])
        for name in CPU_PATHS
    }


def summarize(samples):
    costs = [counts for counts, _ in samples]
    representative = representative_costs(samples)
    return {
        "frames": len(samples),
        "draws": median([cost["draws"] for cost in costs]),
        "triangles": median([cost["triangles"] for cost in costs]),
        "covered_cpu": {path: 0 for path in CPU_PATHS},
        "representative_cpu": representative,
        "representative_cpu_visits": sum(representative.values()),
        "phases": {phase: {metric: median([cost["phases"][phase][metric] for cost in costs])
                           for metric in ("draws", "triangles")} for phase in PHASES},
        "alpha": {path: {"invocations": median([cost["alpha"][path][0] for cost in costs]),
                         "visible_pixels": median([cost["alpha"][path][1] for cost in costs]),
                         "invocations_per_visible_pixel": median(
                             [cost["alpha"][path][0] / cost["alpha"][path][1] for cost in costs]
                         )}
                  for path in costs[0]["alpha"] if all(path in cost["alpha"] for cost in costs)},
    }


def compare(path):
    with path.open(encoding="utf-8-sig") as stream:
        spec = json.load(stream)
    footprint = node(spec["footprint"])
    require(footprint[0] in TIERS[1:], "comparison needs a 256, 512, or 1024 m parent")
    pins = spec["pins"]
    for name in ("binary", "pack", "config"):
        sha256(pins[name])
    windows = spec["arms"]
    require(set(windows) == {"A", "B", "A2"}, "expected fine, coarse, and fine control windows")
    require(len({windows[arm]["view"] for arm in windows}) == 1,
            "main and reflected measurements require separate comparisons")
    require(windows["A"]["view"] in {"main", "reflected"}, "invalid physical eye role")
    arms = {
        arm: compare_arm(path.parent / entry["capture"], entry, pins, footprint,
                         footprint[0] if arm == "B" else footprint[0] // 2)
        for arm, entry in windows.items()
    }
    require(arms["A"].keys() == arms["B"].keys() == arms["A2"].keys(),
            "pose or exact authored coverage differs between arms")
    pairs = []
    for pose, coverage in sorted(arms["A"]):
        samples = {arm: summarize(rows[(pose, coverage)]) for arm, rows in arms.items()}
        a, b, a2 = (samples[arm] for arm in ("A", "B", "A2"))
        require(a["phases"] == a2["phases"], "fine physical control did not repeat")
        require(b["draws"] < a["draws"] and b["triangles"] < a["triangles"],
                "coarser tier did not reduce both actual draw commands and triangles")
        cpu_a, cpu_b, cpu_a2 = (arm["representative_cpu_visits"] for arm in (a, b, a2))
        require(cpu_b < min(cpu_a, cpu_a2),
                "coarser tier did not reduce representative CPU work")
        pairs.append({"pose": pose, "coverage": coverage, "arms": samples})
    return {"footprint": footprint, "view": windows["A"]["view"], "matched": pairs}


def cross_views(path):
    with path.open(encoding="utf-8-sig") as stream:
        spec = json.load(stream)
    parent = node(spec["footprint"])
    start, end = map(uint, spec["frames"])
    require(start <= end, "inverted cross-view window")
    require(spec["main_width"] != spec["reflected_width"], "expected distinct tiers")
    expected = {view: footprint_tiles(parent, spec[f"{view}_width"])
                for view in ("main", "reflected")}
    frames = {}
    for row in read_samples(path.parent / spec["capture"]):
        frame = uint(row["app_frame"])
        view = row["view"]
        if not start <= frame <= end or view not in expected or node(row["footprint"]) != parent:
            continue
        require(row["pins"] == spec["pins"] and row["complete_submission"] is True,
                f"incomplete or foreign cross-view submission at {frame}")
        tiles = [node(tile) for tile in row["submitted_tiles"]]
        require(len(tiles) == len(set(tiles)) and set(tiles) == expected[view],
                f"wrong {view} tier coverage at {frame}")
        views = frames.setdefault(frame, {})
        require(view not in views, f"duplicate {view} submission at {frame}")
        views[view] = (row, sample_cost(row))
    require(len(frames) == end - start + 1, "missing cross-view frames")
    observations = []
    for frame, views in sorted(frames.items()):
        require(views.keys() == expected.keys(), f"missing reciprocal submission at {frame}")
        main, main_cost = views["main"]
        reflected, reflected_cost = views["reflected"]
        link = reflected["link"]
        require(main["camera"] != reflected["camera"] and main["render_eye"] != reflected["render_eye"],
                f"both receipts refer to the same eye at {frame}")
        require(main["gpu_submission"] == reflected["gpu_submission"] == link["gpu_submission"]
                and link["receiver"] == main["camera"]
                and link["capture"] == reflected["camera"]
                and uint(link["generation"]) > 0 and link["sampled"] is True,
                f"the receiver did not sample this exact reflected submission at {frame}")
        require(sha256(main["coverage"]) == sha256(reflected["coverage"]),
                f"views did not preserve the same authored footprint at {frame}")
        observations.append({"app_frame": frame, "main": main_cost, "reflected": reflected_cost})
    return {"footprint": parent, "physical_cross_view_frames": observations}


def inventory(path):
    counts = Counter()
    physical = {}
    with path.open(encoding="utf-8-sig") as stream:
        for line in stream:
            for marker, name in EVENTS.items():
                if marker not in line:
                    continue
                line = ANSI.sub("", line)
                match = re.search(r"\b(?:app_frame|frame)=(\d+)\b", line)
                require(match is not None, f"{path}: missing app-frame field in {name}")
                role = re.search(r"\breflected=(true|false)\b", line)
                if role:
                    name += "/reflected" if role[1] == "true" else "/main"
                counts[name] += 1
                if name.startswith(("primary_submission", "promotion_submission")):
                    root = ROOT.search(line)
                    eye = re.search(r"\beye=(\S+)", line)
                    cost = PHASE_COST.findall(line)
                    require(root is not None and eye is not None and len(cost) == 2,
                            f"{path}: invalid physically submitted scope")
                    by_phase = [tuple(map(int, phase)) for phase in cost]
                    require(all(indices % 3 == 0 for _, _, indices in by_phase),
                            f"{path}: non-triangle physical cost")
                    key = f"{name}:{','.join(root.groups())}:eye={eye[1]}"
                    frame = int(match[1])
                    report = physical.setdefault(key, {
                        "frame_range": [frame, frame], "receipt_count": 0,
                        "physical_deferred_costs": set(),
                    })
                    report["frame_range"][0] = min(report["frame_range"][0], frame)
                    report["frame_range"][1] = max(report["frame_range"][1], frame)
                    report["receipt_count"] += 1
                    report["physical_deferred_costs"].add(tuple(by_phase))
                break
    for report in physical.values():
        report["physical_deferred_costs"] = [
            {phase: {"draws": draws, "instances": instances, "triangles": indices // 3}
             for phase, (draws, instances, indices) in zip(("opaque", "mask"), costs)}
            for costs in sorted(report["physical_deferred_costs"])
        ]
    return {"file": str(path), "receipts": dict(sorted(counts.items())),
            "physical": dict(sorted(physical.items()))}


def cpu_receipts(path):
    marker = "forest footprint CPU receipt json="
    with path.open(encoding="utf-8-sig") as stream:
        for line_number, line in enumerate(stream, 1):
            _, found, payload = ANSI.sub("", line).partition(marker)
            if found:
                try:
                    row = json.loads(payload)
                    uint(row["app_frame"])
                    require(row["stage"] in {"update", "demand", "binding", "render_admission", "visibility", "scoped_stock"},
                            f"unexpected CPU stage: {row['stage']!r}")
                except (KeyError, TypeError, ValueError) as error:
                    raise ValueError(f"{path}:{line_number}: {error}") from error
                yield row


def station_route(path, arm):
    with path.open(encoding="utf-8-sig") as stream:
        station = json.load(stream)
    lower, upper = station["bounds"]
    require(len(lower) == len(upper) == 3
            and all(math.isfinite(a) and math.isfinite(b) and a < b
                    for a, b in zip(lower, upper)), "expected finite authored bounds")
    enter, exit = station["enter_meters"], station["exit_meters"]
    require(math.isfinite(enter) and math.isfinite(exit) and enter > exit > 0,
            "expected positive authored enter/exit hysteresis")
    x, z = ((lower[axis] + upper[axis]) / 2 for axis in (0, 2))
    offset = min(0.25, (upper[0] - lower[0]) / 4)
    rotation = [-math.sqrt(0.5), 0, 0, math.sqrt(0.5)]
    margin = (enter - exit) / 2
    seed = enter + margin if arm == "B" else max(exit - margin, exit / 2)
    hold = exit + margin

    def leg(duration, distance, shift=0):
        return {"duration_ms": duration, "translation": [x + shift, upper[1] + distance, z],
                "rotation": rotation}

    motion = [leg(1800, seed), leg(4000, seed), leg(700, hold), leg(1100, hold)]
    for shift in (offset, -offset, 0):
        motion.extend((leg(500, hold, shift), leg(700, hold, shift)))
    return {"version": 1, "settle_ms": 1400, "motion": motion, "hdr_pairs": []}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("inventory", "compare", "cross", "route", "cpu"))
    parser.add_argument("input", type=Path)
    parser.add_argument("--arm", choices=("A", "B", "A2"))
    arguments = parser.parse_args()
    try:
        commands = {"inventory": inventory, "compare": compare, "cross": cross_views}
        if arguments.operation == "route":
            require(arguments.arm is not None, "route requires --arm")
            result = station_route(arguments.input, arguments.arm)
        else:
            require(arguments.arm is None, "--arm is only for route generation")
            if arguments.operation == "cpu":
                for row in cpu_receipts(arguments.input):
                    print(json.dumps(row, separators=(",", ":"), sort_keys=True))
                return
            result = commands[arguments.operation](arguments.input)
    except (KeyError, OSError, TypeError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
