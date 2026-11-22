"""Reduce same-submission timing pairs for prepared contact-shadow draws."""

import argparse
from collections import Counter, defaultdict
from pathlib import Path
import re
import runpy
import sys


PARENT = "render/deferred_lighting"
OFF = ("contact_steps_off_first", "contact_steps_off_second")
ON = ("contact_steps_on_first", "contact_steps_on_second")
ORDERED = {(OFF[0], ON[0], ON[1], OFF[1]): "abba", (ON[0], OFF[0], OFF[1], ON[1]): "baab"}
MIN_PER_ORDER = 24
PHASES = ("deferred", "opaque", "transparent")
MODES = ("enabled", "steps_zero", "compiled_off")
PHASE_SPAN = re.compile(r"(?:render/deferred_lighting/|render/)contact_replay_(deferred|opaque|transparent)_(enabled|steps_zero|compiled_off)_([01])")
PHASE_SEED = re.compile(r"render/contact_replay_(opaque|transparent)_seed_(receiver|no_receiver)")


def by_row(rows):
    values = {}
    for row in rows:
        index = int(row["flight_row"])
        if index <= 0 or index in values:
            raise ValueError(f"Invalid or duplicate flight row {index}")
        values[index] = row
    return values


def compare_spans(spans, frame, graph, period, join):
    """Accept one complete, nonoverlapping, order-balanced parent and four draws."""
    found = {}
    for span in spans:
        kind, path = span["kind"], span["path"]
        if (kind, path) == ("render", PARENT):
            label = "parent"
        elif kind == "encoder" and path.startswith(PARENT + "/") and path.rsplit("/", 1)[-1] in OFF + ON:
            label = path.rsplit("/", 1)[-1]
        else:
            continue
        status = join["classify"](span, frame, graph, period)
        if status != "ok":
            return None, f"{label}_{status}"
        if span["submission_status"] == "confirmed" and any(span[key] != frame[key] for key in ("queue_id", "submission_id")):
            return None, f"{label}_submission_mismatch"
        if label in found:
            return None, f"duplicate_{label}"
        begin, end = join["interval"](span)
        if end <= begin:
            return None, f"nonpositive_{label}"
        found[label] = (begin, end)
    if set(found) != {"parent", *OFF, *ON}:
        return None, "incomplete_paired_draws"
    start, end = found.pop("parent")
    order = tuple(sorted(found, key=found.__getitem__))
    if (order not in ORDERED or found[order[0]][0] < start or found[order[-1]][1] > end
            or any(found[left][1] > found[right][0] for left, right in zip(order, order[1:]))):
        return None, "invalid_draw_order_or_parent"
    duration = {label: (end - begin) * period / 1e6 for label, (begin, end) in found.items()}
    off_a, off_b = (duration[name] for name in OFF)
    on_a, on_b = (duration[name] for name in ON)
    return {"order": ORDERED[order], "off_ms": (off_a + off_b) / 2, "on_ms": (on_a + on_b) / 2,
            "delta_ms": (on_a + on_b - off_a - off_b) / 2,
            "off_repeat_ms": abs(off_a - off_b), "on_repeat_ms": abs(on_a - on_b)}, "ok"


def compare_phases(spans, frame, graph, period, join):
    phases = defaultdict(dict)
    validated = {}
    for span in spans:
        seed = PHASE_SEED.fullmatch(span["path"])
        if seed is not None:
            phase, coverage = seed.groups()
            if (phase in validated or span["kind"] != "encoder"
                    or join["classify"](span, frame, graph, period) != "ok"
                    or (span["submission_status"] == "confirmed"
                        and any(span[k] != frame[k] for k in ("queue_id", "submission_id")))):
                return None, f"invalid_{phase}_receipt"
            if coverage == "no_receiver":
                return None, f"missing_{phase}_receiver_draw"
            validated[phase] = join["interval"](span)
            continue
        matched = PHASE_SPAN.fullmatch(span["path"])
        if matched is None:
            continue
        phase, mode, index = matched.groups()
        key = mode, int(index)
        kind = "encoder" if phase == "deferred" else "render"
        if (kind != span["kind"] or key in phases[phase]
                or join["classify"](span, frame, graph, period) != "ok"
                or (span["submission_status"] == "confirmed" and any(span[k] != frame[k] for k in ("queue_id", "submission_id")))):
            return None, f"invalid_{phase}_replay_span"
        begin, end = join["interval"](span)
        if end <= begin:
            return None, f"nonpositive_{phase}_draw"
        phases[phase][key] = begin, end
    if set(phases) != set(PHASES):
        return None, "incomplete_phases"
    if set(validated) != {"opaque", "transparent"}:
        return None, "missing_draw_receipt"
    totals = {}
    orders = set()
    previous_end = 0
    for phase in PHASES:
        items = phases[phase]
        available = MODES if ("compiled_off", 0) in items else MODES[:2]
        if set(items) != {(mode, slot) for mode in available for slot in (0, 1)}:
            return None, f"incomplete_{phase}_arms"
        sequence = tuple(sorted(items, key=items.__getitem__))
        forward = tuple((mode, 0) for mode in available) + tuple((mode, 1) for mode in reversed(available))
        reverse = tuple((mode, 0) for mode in reversed(available)) + tuple((mode, 1) for mode in available)
        if (sequence not in (forward, reverse)
                or items[sequence[0]][0] < previous_end
                or any(items[a][1] > items[b][0] for a, b in zip(sequence, sequence[1:]))):
            return None, f"wrong_{phase}_order"
        final_start, previous_end = items[sequence[-1]]
        if phase in validated:
            seed_start, seed_end = validated[phase]
            if not items[sequence[-2]][1] <= seed_start < seed_end <= final_start:
                return None, f"misplaced_{phase}_receipt"
        orders.add("enabled_first" if sequence == forward else "enabled_last")
        pairs = {mode: [(items[(mode, i)][1] - items[(mode, i)][0]) * period / 1e6 for i in (0, 1)] for mode in available}
        means = {mode: sum(times) / 2 for mode, times in pairs.items()}
        metrics = {**means, "trace_ms": means["enabled"] - means["steps_zero"],
                   **{f"{mode}_repeat_ms": abs(times[1] - times[0]) for mode, times in pairs.items()}}
        if "compiled_off" in means:
            metrics["off_permutation_ms"] = means["steps_zero"] - means["compiled_off"]
            metrics["both_ms"] = means["enabled"] - means["compiled_off"]
        totals[phase] = metrics
    if len(orders) != 1:
        return None, "inconsistent_phase_order"
    trace = sum(values["trace_ms"] for values in totals.values())
    record = {"order": orders.pop(), "phases": totals, "trace_ms": trace}
    if all("both_ms" in values for values in totals.values()):
        record["off_permutation_ms"] = sum(values["off_permutation_ms"] for values in totals.values())
        record["both_ms"] = sum(values["both_ms"] for values in totals.values())
        record["both_with_repeat_spread_ms"] = record["both_ms"] + sum(
            values["enabled_repeat_ms"] + values["compiled_off_repeat_ms"] for values in totals.values())
    return record, "ok"


def reduce(run, pin_path, config, fixed_path, forward=False):
    root = fixed_path.resolve().parents[2]
    scripts = root / "lighting/integration-base/c3"
    sys.path.insert(0, str(scripts))
    from native_proof import read, require, sha, verify_run
    from native_timing import sampled_focus

    fixed = read(fixed_path)
    binary = read(pin_path)
    for name in ("source", "tree"):
        require(re.fullmatch(r"[0-9a-f]{40}", binary[name]), f"Invalid pinned {name}")
    for file in (binary["viewer"], binary["dll"]):
        require(sha(file["path"]) == file["sha256"], f"Wrong pinned resource {file['path']}")
    require(binary["dll"]["sha256"] == fixed["dll_sha256"], "Wrong native DLAA runtime")
    require(sha(run / "binary.json") == sha(pin_path), "Wrong captured binary pin")
    config_sha = sha(config)
    metadata, log = verify_run(run, config, config_sha, binary, fixed)
    require(metadata["presentmon_exit"] is None and metadata["presentmon_sha256"] is None
            and not (run / "presentation.csv").exists(), "Expected engine-only timing")
    settings = [line for line in log.splitlines() if "main view lighting settings" in line]
    marker = "frozen forward and transparent contact timing probe enabled" if forward else "frozen deferred contact timing probe enabled"
    require(len(settings) == 1 and re.search(r"contact_shadows: Enabled\(", settings[0])
            and marker in log, "Probe or contact settings unavailable")
    receipts = []
    if forward:
        receipts = [line for line in log.splitlines() if "frozen contact replay draw receipt" in line]
        require(any("kind=\"opaque\"" in line and re.search(r"replay_draw_tags: [13]\b", line) for line in receipts)
                and any("kind=\"transparent\"" in line and re.search(r"replay_draw_tags: [23]\b", line) for line in receipts),
                "Missing active terrain receiver or authored-water variants")

    standing_path = root / "rtgi-120/standing-camera-presets/compare.py"
    join_path = root / "rtgi-120/gpu-pass-row-reducer/reduce.py"
    standing, join = (runpy.run_path(str(path)) for path in (standing_path, join_path))
    rows = standing["read"]
    route = run / "route"
    flight = rows(route / "flight.csv")
    position, (hold,) = standing["hold_windows"](route, flight, "valley-still")
    require(position == (10016., 250., 5152.), "Wrong standing pose")
    focused, focus = sampled_focus(run, metadata, log, rows)
    task = rows(route / "gpu_pass_rows.csv")
    frames = by_row(row for row in task if row["record"] == "frame")
    graphs = by_row(rows(route / "gpu_frame_timing.csv"))
    spans = defaultdict(list)
    for row in task:
        if row["record"] == "span":
            spans[int(row["flight_row"])].append(row)
    submissions = [(entry["queue_id"], entry["submission_id"]) for entry in frames.values()
                   if entry["submission_status"] == "confirmed"]
    require(len(set(submissions)) == len(submissions), "Duplicate confirmed submission identity")

    selected, rejected = [], Counter()
    for index in range(hold["first_row"], hold["last_row"] + 1):
        flight_row = flight[index - 1]
        elapsed = float(flight_row["elapsed_ms"])
        if not hold["steady_start_ms"] <= elapsed <= hold["end_ms"] or not focused(elapsed):
            continue
        require(flight_row["room_ready"] == "true" and flight_row["guard"] == "stationary"
                and int(flight_row["required"]) == int(flight_row["confirmed"]) > 0, f"Unready hold row {index}")
        frame = frames.get(index)
        graph, bounds, period = join["graph_clock"](graphs.get(index))
        if not frame or frame["submission_status"] != "confirmed" or graph != "ok":
            rejected["missing_confirmed_graph_or_submission"] += 1
            continue
        if (frame["status"] not in ("mapped", "partial_timestamps") or int(frame["omitted_spans"]) > 0
                or len(spans[index]) != int(frame["span_count"])
                or len({span["ordinal"] for span in spans[index]}) != len(spans[index])):
            rejected["incomplete_recorder"] += 1
            continue
        compare = compare_phases if forward else compare_spans
        pair, reason = compare(spans[index], frame, bounds, period, join)
        if pair is None:
            rejected[reason] += 1
        else:
            selected.append({"flight_row": index, "queue_id": frame["queue_id"], "submission_id": frame["submission_id"], **pair})

    summary = {}
    for order in (("enabled_first", "enabled_last") if forward else ORDERED.values()):
        pairs = [row for row in selected if row["order"] == order]
        require(len(pairs) >= MIN_PER_ORDER, f"Insufficient {order} draw pairs: {len(pairs)} valid, rejected={rejected}")
        if forward:
            summary[order] = {"n": len(pairs), "compiled_off_n": sum("both_ms" in row for row in pairs),
                              "trace_ms": standing["QUANT"]([row["trace_ms"] for row in pairs]),
                              "phases": {phase: {} for phase in PHASES}}
            for name in ("off_permutation_ms", "both_ms", "both_with_repeat_spread_ms"):
                values = [row[name] for row in pairs if name in row]
                summary[order][name] = standing["QUANT"](values) if len(values) >= MIN_PER_ORDER else None
            for phase in PHASES:
                for name in ("trace_ms", "off_permutation_ms", "both_ms", "enabled_repeat_ms", "steps_zero_repeat_ms", "compiled_off_repeat_ms"):
                    values = [row["phases"][phase][name] for row in pairs if name in row["phases"][phase]]
                    summary[order]["phases"][phase][name] = standing["QUANT"](values) if len(values) >= MIN_PER_ORDER else None
        else:
            summary[order] = {key: standing["QUANT"]([row[key] for row in pairs])
                              for key in ("off_ms", "on_ms", "delta_ms", "off_repeat_ms", "on_repeat_ms")}
    scope = ("Prepared deferred, opaque and transparent shading. Identical draws, three contact modes. Probe copies and view-uniform preparation are outside the comparison."
             if forward else "Prepared deferred G-buffer, contact-capable shader on/off step uniform. Forward/transparent and off permutation overhead are outside this control.")
    return {"scope": scope,
            "source": binary["source"], "tree": binary["tree"], "binary_pin_sha256": sha(pin_path),
            "viewer_sha256": binary["viewer"]["sha256"], "config_sha256": config_sha,
            "fixed_inputs_sha256": sha(fixed_path), "standing_helper_sha256": sha(standing_path),
            "submission_helper_sha256": sha(join_path), "reducer_sha256": sha(Path(__file__)),
            "focus": focus, "draw_receipts": receipts, "invalid_joins": rejected, "summary": summary, "pairs": selected}


def main():
    import json

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path)
    parser.add_argument("--binary-pin", type=Path, required=True)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--fixed-inputs", type=Path, required=True)
    parser.add_argument("--forward", action="store_true", help="reduce all three frozen shading phases")
    args = parser.parse_args()
    result = reduce(args.run.resolve(), args.binary_pin.resolve(), args.config.resolve(), args.fixed_inputs.resolve(), args.forward)
    (args.run / "contact-trace-report.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(result["summary"], indent=2))


if __name__ == "__main__":
    main()
