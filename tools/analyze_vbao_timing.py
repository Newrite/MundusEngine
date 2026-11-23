"""Inspect GPU slots for every row accepted by the native VBAO cost reducer."""

import argparse
from collections import Counter, defaultdict
import csv
import json
from math import ceil, gcd
from pathlib import Path
import re


REPLAY = re.compile(r"ao(?:_inclusive)?_replay_(deferred|opaque|transparent)_(?:enabled|compiled_off)_[01]")
PHASES = ("deferred", "opaque", "transparent")
BASELINE_PATHS = (
    "render/ssao",
    "render/ssao/ssao_depth_preprocess",
    "render/ssao/ssao_evaluate",
    "render/ssao/ssao_reconstruct_half",
    "render/main_opaque_pass_3d",
    "render/main_transparent_pass_3d",
    "render/early deferred prepass",
    "render/dlss_super_resolution",
    "render/tonemapping",
)


def csv_rows(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream, strict=True)


def quantiles(values):
    ordered = sorted(values)
    return {f"p{q}": round(ordered[ceil(len(ordered) * q / 100) - 1], 5) for q in (50, 95, 99)}


def interval(row):
    return int(row["begin_tick"]), int(row["end_tick"])


def load_capture(report_path):
    report = json.loads(report_path.read_text(encoding="utf-8"))
    pairs = {int(row["flight_row"]): row for row in report["pairs"]}
    if not pairs or len(pairs) != len(report["pairs"]):
        raise ValueError(f"{report_path}: empty or duplicate accepted rows")
    route = report_path.parent / "route"
    flight = dict(enumerate(csv_rows(route / "flight.csv"), 1))
    graph = {int(row["flight_row"]): row for row in csv_rows(route / "gpu_frame_timing.csv")}
    frames = {}
    spans = defaultdict(dict)
    for row in csv_rows(route / "gpu_pass_rows.csv"):
        index = int(row["flight_row"])
        if index not in pairs:
            continue
        if row["record"] == "frame":
            if index in frames:
                raise ValueError(f"Duplicate frame row {index}")
            frames[index] = row
        elif row["record"] == "span" and row["begin_tick"] and row["end_tick"]:
            path = row["path"]
            if path in BASELINE_PATHS or REPLAY.fullmatch(path.rsplit("/", 1)[-1]) or path.endswith("_seed_receiver"):
                if path in spans[index]:
                    raise ValueError(f"Multiple {path} spans on frame {index}")
                spans[index][path] = row

    samples = defaultdict(list)
    timestamp_step = 0
    gaps_ms = []
    previous_end = None
    for index, pair in sorted(pairs.items()):
        identity = (str(pair["queue_id"]), str(pair["submission_id"]))
        frame, graph_frame = frames[index], graph[index]
        if (frame["submission_status"] != "confirmed"
                or (frame["queue_id"], frame["submission_id"]) != identity
                or graph_frame["status"] != "ok" or graph_frame["submitted"] != "true"):
            raise ValueError(f"Unconfirmed graph or wrong submission on frame {index}")
        period_ns = float(graph_frame["period_ns"])
        scale = period_ns / 1e6
        low, high = interval(graph_frame)
        row_spans = spans[index]
        if previous_end is not None:
            gaps_ms.append((low - previous_end) * scale)
        previous_end = high
        for row in row_spans.values():
            start, end = interval(row)
            span_identity = (row["queue_id"], row["submission_id"])
            if (not low <= start < end <= high or int(row["delta_tick"]) != end - start
                    or float(row["period_ns"]) != period_ns
                    or row["status"] != "ok" or row["render_serial"] != frame["render_serial"]
                    or (row["submission_status"], span_identity) not in (
                        ("unattributed", ("", "")), ("confirmed", identity),
                    )):
                raise ValueError(f"Invalid {row['path']} timestamp on frame {index}")
            timestamp_step = gcd(timestamp_step, end - start)
        samples[pair["order"]].append((pair, flight[index], (high - low) * scale, period_ns, row_spans))
    return report, samples, timestamp_step, gaps_ms


def inspect_order(samples, production_opaque_threshold_ms, repeat_threshold_ms):
    slots = defaultdict(list)
    inclusive = []
    graphs = []
    frame_intervals = []
    production_hot = 0
    opaque_repeat_hot = 0
    over_budget = 0
    over_budget_with_hot_production_opaque = 0
    for pair, flight, graph_ms, period_ns, spans in samples:
        graph_scale = period_ns / 1e6
        times = {path: int(row["delta_tick"]) * graph_scale for path, row in spans.items()}
        opaque_hot = times["render/main_opaque_pass_3d"] > production_opaque_threshold_ms
        opaque_repeat = pair["phases"]["opaque"]
        production_hot += opaque_hot
        opaque_repeat_hot += max(opaque_repeat["enabled_repeat_ms"], opaque_repeat["compiled_off_repeat_ms"]) > repeat_threshold_ms
        over = pair["inclusive_ao_ms"] > 0.45
        over_budget += over
        over_budget_with_hot_production_opaque += over and opaque_hot
        inclusive.append(pair["inclusive_ao_ms"])
        graphs.append(graph_ms)
        frame_intervals.append(float(flight["frame_interval_ms"]))
        for path in BASELINE_PATHS:
            slots[path].append(times[path])
        replay = defaultdict(list)
        for path, row in spans.items():
            if match := REPLAY.fullmatch(path.rsplit("/", 1)[-1]):
                replay[match[1]].append((int(row["begin_tick"]), times[path], path.rsplit("/", 1)[-1]))
            elif path.endswith("_seed_receiver"):
                slots[path].append(times[path])
        for phase in PHASES:
            chronological = sorted(replay[phase])
            if len(chronological) != 4:
                raise ValueError(f"Expected four {phase} draws on frame {pair['flight_row']}")
            for slot, (_, ms, label) in enumerate(chronological, 1):
                slots[f"{phase}_{slot}:{label}"].append(ms)
    return {
        "rows": len(samples),
        "first_flight_row": samples[0][0]["flight_row"],
        "last_flight_row": samples[-1][0]["flight_row"],
        "required_and_confirmed_tiles": sorted({(row["required"], row["confirmed"]) for _, row, *_ in samples}),
        "graph_ms": quantiles(graphs),
        "game_frame_interval_ms": quantiles(frame_intervals),
        "inclusive_ao_ms": quantiles(inclusive),
        "production_opaque_above_threshold": production_hot,
        "opaque_repeat_above_threshold": opaque_repeat_hot,
        "over_budget": over_budget,
        "over_budget_with_hot_production_opaque": over_budget_with_hot_production_opaque,
        "slots_ms": {label: quantiles(values) for label, values in slots.items()},
    }


def inspect(report_path, opaque_threshold_ms, repeat_threshold_ms):
    report, samples, timestamp_step, gaps = load_capture(report_path)
    periods = Counter(period for order in samples.values() for *_, period, _ in order)
    return {
        "source": report["source"],
        "invalid_joins": report["invalid_joins"],
        "timestamp_period_ns_rows": periods,
        "pass_interval_tick_gcd": timestamp_step,
        "accepted_graph_to_graph_gap_ms": quantiles(gaps),
        "production_opaque_threshold_ms": opaque_threshold_ms,
        "repeat_threshold_ms": repeat_threshold_ms,
        "orders": {order: inspect_order(rows, opaque_threshold_ms, repeat_threshold_ms) for order, rows in samples.items()},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path, nargs="+")
    parser.add_argument("--opaque-threshold-ms", type=float, default=1.7)
    parser.add_argument("--repeat-threshold-ms", type=float, default=0.1)
    args = parser.parse_args()
    print(json.dumps([inspect(path, args.opaque_threshold_ms, args.repeat_threshold_ms) for path in args.reports], indent=2))


if __name__ == "__main__":
    main()
