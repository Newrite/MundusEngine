#!/usr/bin/env python3
"""Verify terrain-flight CPU timeline and GPU durations by original recorder row."""

import argparse
from collections import Counter
import csv
import io
import json
from math import ceil, isfinite
from pathlib import Path
import struct


MARKS = (
    "game_first_ns", "route_record_ns", "game_after_last_ns", "extract_snapshot_ns",
    "render_before_extract_commands_ns", "graph_before_begin_ns", "graph_before_submit_ns",
    "graph_after_submit_set_ns", "render_after_post_cleanup_ns",
)
COUNTS = ("game_rows", "extract_observed", "extract_zero", "extract_repeated", "extract_mismatch",
          "game_writer_dropped", "render_writer_dropped")
FRAME_FIELDS = ("record_type", "flight_row", "render_status", "gpu_request", *MARKS, *COUNTS)
GPU_FIELDS = ("flight_row", "status", "submitted", "begin_tick", "end_tick", "period_ns")
MISSING_MARK = {
    "extract_snapshot_ns": "not_extracted", "render_before_extract_commands_ns": "not_rendered",
    "graph_before_begin_ns": "no_render_graph", "graph_after_submit_set_ns": "no_graph_submit_mark",
    "render_after_post_cleanup_ns": "no_post_cleanup_mark",
}
UNAVAILABLE = {"not_initialized", "unsupported_features", "invalid_period"}
SUBMITTED = {"ok", "map_error", "invalid_ticks", "pending_at_exit"}
UNSUBMITTED = UNAVAILABLE | {"ring_full", "not_submitted"}
GPU_REQUESTS = UNAVAILABLE | {"not_attempted", "ring_full", "queued", "writer_full"}
FLIGHT_FIELDS = ("elapsed_ms", "leg", "guard", "before_x", "before_y", "before_z", "actual_x", "actual_y", "actual_z")
CPU_SCOPES = {
    "game_first_to_after_last": ("game_first_ns", "game_after_last_ns"),
    "game_first_to_route_record": ("game_first_ns", "route_record_ns"),
    "route_record_to_game_after_last": ("route_record_ns", "game_after_last_ns"),
    "game_after_last_to_extract": ("game_after_last_ns", "extract_snapshot_ns"),
    "extract_to_render_before_commands": ("extract_snapshot_ns", "render_before_extract_commands_ns"),
    "render_before_commands_to_graph_begin": ("render_before_extract_commands_ns", "graph_before_begin_ns"),
    "graph_begin_to_before_submit": ("graph_before_begin_ns", "graph_before_submit_ns"),
    "before_submit_to_after_submit_set": ("graph_before_submit_ns", "graph_after_submit_set_ns"),
    "graph_begin_to_after_submit_set": ("graph_before_begin_ns", "graph_after_submit_set_ns"),
    "graph_after_submit_set_to_post_cleanup": ("graph_after_submit_set_ns", "render_after_post_cleanup_ns"),
    "render_before_commands_to_post_cleanup": ("render_before_extract_commands_ns", "render_after_post_cleanup_ns"),
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def csv_rows(stream, label, fields, exact=True):
    reader = csv.DictReader(stream, strict=True)
    header = reader.fieldnames or []
    require(tuple(header) == fields if exact else len(header) == len(set(header)) and set(fields) <= set(header),
            f"{label}: unexpected CSV header")
    for line, row in enumerate(reader, 2):
        require(None not in row and None not in row.values(), f"{label}:{line}: wrong number of fields")
        yield row


def uint(text, label, maximum=(1 << 64) - 1):
    require(len(text) <= 20 and text.isascii() and text.isdecimal() and str(int(text)) == text,
            f"{label}: invalid unsigned integer")
    value = int(text)
    require(value <= maximum, f"{label}: unsigned integer out of range")
    return value


def row_id(text, row_count, existing, lab):
    number = uint(text, lab, row_count)
    require(number > 0 and number not in existing, f"{lab}: zero or duplicate flight_row {number}")
    return number


def flight_rows(stream):
    route, moving, held = {}, set(), set()
    for number, row in enumerate(csv_rows(stream, "flight.csv", FLIGHT_FIELDS, exact=False), 1):
        elapsed = float(row["elapsed_ms"])
        before = tuple(float(row[f"before_{axis}"]) for axis in "xyz")
        actual = tuple(float(row[f"actual_{axis}"]) for axis in "xyz")
        leg = uint(row["leg"], f"flight row {number} leg")
        guard = row["guard"]
        require(all(map(isfinite, (elapsed, *before, *actual))) and elapsed >= route.get(number - 1, 0) and
                guard in {"startup", "accepted", "held", "stationary"}, f"flight row {number}: invalid recorder clock/guard")
        route[number] = elapsed
        if leg > 0 and guard == "accepted" and before != actual:
            moving.add(number)
        if leg > 0 and guard == "held":
            held.add(number)
    require(route, "flight.csv has no data rows")
    return route, moving, held


def cpu_rows(stream, number):
    rows, summary = {}, None
    for row in csv_rows(stream, "frame_timeline.csv", FRAME_FIELDS):
        require(summary is None, "frame_timeline.csv has data after the terminal summary")
        if row["record_type"] == "summary":
            require(not any(row[name] for name in FRAME_FIELDS[1:-len(COUNTS)]), "summary contains frame fields")
            summary = {name: uint(row[name], name) for name in COUNTS}
            continue
        require(row["record_type"] == "frame" and not any(row[name] for name in COUNTS), "invalid timeline record type/fields")
        i = row_id(row["flight_row"], number, rows, "timeline row")
        marks = {name: uint(row[name], f"row {i} {name}") if row[name] else None for name in MARKS}
        valid = [value for value in marks.values() if value is not None]
        require(all(marks[name] is not None for name in MARKS[:3]) and all(a <= b for a, b in zip(valid, valid[1:])),
                f"row {i}: missing or nonmonotone CPU marks")
        status = next((reason for name, reason in MISSING_MARK.items() if marks[name] is None), "complete")
        request = row["gpu_request"]
        began = marks["graph_before_begin_ns"] is not None
        require(status == row["render_status"] and request in GPU_REQUESTS and
                (marks["extract_snapshot_ns"] is not None or all(marks[name] is None for name in MARKS[4:])) and
                (began or (marks["graph_before_submit_ns"] is None and marks["graph_after_submit_set_ns"] is None)) and
                began == (request != "not_attempted"),
                f"row {i}: CPU marks, render status or GPU request disagree")
        rows[i] = marks, status, request
    require(summary is not None, "frame_timeline.csv has no terminal summary")
    ordered = [value[0] for _, value in sorted(rows.items())]
    require(all(a["game_after_last_ns"] <= b["game_first_ns"] for a, b in zip(ordered, ordered[1:])),
            "Game marks conflict across original recorder IDs")
    extracted = sum(marks["extract_snapshot_ns"] is not None for marks, _, _ in rows.values())
    require(len(rows) + summary["game_writer_dropped"] + summary["render_writer_dropped"] == summary["game_rows"] <= number and
            extracted + summary["render_writer_dropped"] == summary["extract_observed"] <= summary["game_rows"],
            "timeline frame/extraction/writer counters disagree")
    return rows, summary


def f32(value):
    return struct.unpack("!f", struct.pack("!f", float(value)))[0]


def gpu_rows(stream, summary, number):
    device = summary["device_status"]
    require(summary["scope"] == "render_graph_queue" and device in UNAVAILABLE | {"ready"} and
            isinstance(summary["backend"], str) and (bool(summary["backend"]) or device == "not_initialized"), "invalid GPU summary source")
    for key in ("ring_slots", "extracted", "submitted", "writer_full"):
        require(type(summary[key]) is int and summary[key] >= 0, f"invalid GPU summary {key}")
    require(summary["ring_slots"] > 0 and summary["extracted"] <= number, "invalid GPU ring/extraction count")
    raw_period = summary["period_ns"]
    require(raw_period is None or type(raw_period) in (float, int), "invalid GPU summary period type")
    period = f32(raw_period) if raw_period is not None else None
    require(device != "ready" or period is not None and isfinite(period) and period > 0, "invalid ready GPU clock")
    rows = {}
    for row in csv_rows(stream, "gpu_frame_timing.csv", GPU_FIELDS):
        i = row_id(row["flight_row"], number, rows, "GPU row")
        status = row["status"]
        require(status in SUBMITTED | UNSUBMITTED and row["submitted"] == str(status in SUBMITTED).lower(),
                f"row {i}: inconsistent GPU status and submission flag")
        duration = None
        sample_period = f32(row["period_ns"])
        if status in SUBMITTED | {"ring_full"}:
            require(device == "ready" and sample_period == period, f"row {i}: GPU queue clock unavailable or changed")
        if status in {"ok", "invalid_ticks"}:
            begin, end = (uint(row[name], f"row {i} {name}") for name in ("begin_tick", "end_tick"))
            require((0 < begin < end) == (status == "ok"), f"row {i}: malformed GPU timestamp bracket")
            if status == "ok":
                duration = (end - begin) * sample_period / 1e6
        else:
            require(not row["begin_tick"] and not row["end_tick"], f"row {i}: unexpected GPU ticks")
        rows[i] = status, duration
    statuses = Counter(status for status, _ in rows.values())
    require(summary["extracted"] == len(rows) + summary["writer_full"] and
            summary["submitted"] == sum(statuses[name] for name in SUBMITTED) and
            statuses["pending_at_exit"] <= summary["ring_slots"],
            "GPU terminal outcomes do not match summary counts")
    return rows, statuses


def metric(values, route):
    if not values:
        return {"n": 0}
    ordered = sorted(value for value, _ in values)
    peak, i = max(values, key=lambda entry: (entry[0], -entry[1]))
    return {"n": len(values), **{f"p{p}_ms": ordered[ceil(p * len(values) / 100) - 1] for p in (50, 95, 99)},
            "max_ms": peak, "max_flight_row": i, "max_route_elapsed_ms": route[i]}


def reduce_evidence(flight, timeline, gpu, gpu_summary):
    route, moving, held = flight_rows(flight)
    frames, summary = cpu_rows(timeline, len(route))
    samples, gpu_statuses = gpu_rows(gpu, gpu_summary, len(route))
    require(summary["extract_observed"] == gpu_summary["extracted"], "CPU and GPU extraction counts differ")
    require(len(samples.keys() - frames.keys()) <= summary["render_writer_dropped"], "GPU ordinals lack matching extracted CPU rows")
    known_gpu_drops = 0
    for i, (marks, _, request) in frames.items():
        outcome = samples.get(i, (None, None))[0]
        if marks["extract_snapshot_ns"] is None or request == "writer_full":
            require(outcome is None, f"row {i}: GPU row was written for {request} without a valid request")
        elif request == "queued":
            require(outcome in SUBMITTED | {"not_submitted"}, f"row {i}: queued request lacks matching terminal outcome")
        else:
            want = "not_submitted" if request == "not_attempted" else request
            require(outcome is None or outcome == want, f"row {i}: CPU request and GPU outcome differ")
        known_gpu_drops += marks["extract_snapshot_ns"] is not None and outcome is None
    require(known_gpu_drops <= gpu_summary["writer_full"], "missing GPU rows exceed writer drop summary")

    scopes = {}
    for name, ids in (("all", route.keys()), ("accepted_movement", moving), ("held_movement", held)):
        stages = {key: [] for key in CPU_SCOPES}
        timings, joined = [], 0
        for i in sorted(ids):
            if i in frames:
                marks = frames[i][0]
                for stage, (first, last) in CPU_SCOPES.items():
                    start, end = marks[first], marks[last]
                    if start is not None and end is not None:
                        stages[stage].append(((end - start) / 1e6, i))
            if i in samples and samples[i][1] is not None:
                timings.append((samples[i][1], i))
                joined += i in frames
        scopes[name] = {"flight_rows": len(ids), "cpu_stages": {key: metric(vals, route) for key, vals in stages.items()},
                        "gpu_graph_queue": metric(timings, route), "valid_gpu_rows_with_cpu_timeline": joined}
    return {"timeline_summary": summary, "render_statuses": dict(Counter(row[1] for row in frames.values())),
            "gpu_requests": dict(Counter(row[2] for row in frames.values())), "gpu_summary": gpu_summary,
            "gpu_outcomes": dict(gpu_statuses), "gpu_writer_drops_with_cpu_row": known_gpu_drops,
            "gpu_rows_without_cpu_timeline": len(samples.keys() - frames.keys()),
            "flight_rows_without_cpu_timeline": len(route) - len(frames),
            "scopes": scopes, "quantiles": "nearest rank; max ties use earliest flight_row",
            "interpretation": "CPU differences are elapsed time between marks, not work or wait attribution. GPU durations use separate queue ticks and period. No display timing."}


def verify(directory):
    with (directory / "flight.csv").open(encoding="utf-8-sig", newline="") as flight, \
         (directory / "frame_timeline.csv").open(encoding="utf-8-sig", newline="") as timeline, \
         (directory / "gpu_frame_timing.csv").open(encoding="utf-8-sig", newline="") as gpu:
        summary = json.loads((directory / "gpu_frame_timing_summary.json").read_text(encoding="utf-8-sig"))
        return reduce_evidence(flight, timeline, gpu, summary)


def self_check():
    def csv_data(fields, rows):
        stream = io.StringIO()
        writer = csv.writer(stream)
        writer.writerow(fields)
        writer.writerows(rows)
        stream.seek(0)
        return stream

    def frame(i, status, request, *render):
        start = (i - 1) * 100
        return ("frame", i, status, request, start, start + 10, start + 20, *render, *([""] * len(COUNTS)))

    flight = [(0, 0, "startup", 0, 0, 0, 0, 0, 0), (1, 1, "accepted", 0, 0, 0, 1, 0, 0),
              (2, 1, "held", 1, 0, 0, 1, 0, 0), (3, 1, "accepted", 1, 0, 0, 1, 1, 0),
              (4, 1, "accepted", 1, 1, 0, 1, 1, 1), (5, 1, "accepted", 1, 1, 1, 1, 1, 1)]
    def summary(*counts):
        return ("summary", *([""] * (len(FRAME_FIELDS) - len(COUNTS) - 1)), *counts)

    first = frame(1, "not_extracted", "not_attempted", "", "", "", "", "", "")
    second = frame(2, "complete", "queued", 125, 130, 140, 147, 150, 160)
    third = frame(3, "no_render_graph", "not_attempted", 225, 230, "", "", "", 260)
    fourth = frame(4, "complete", "writer_full", 325, 330, 340, "", 350, 360)
    cpu_summary = summary(6, 4, 1, 2, 1, 1, 1)
    gpu = [(2, "ok", "true", 22, 3000022, 1), (3, "not_submitted", "false", "", "", 1),
           (5, "pending_at_exit", "true", "", "", 1)]
    gpu_summary = dict(scope="render_graph_queue", backend="Vulkan", device_status="ready", period_ns=1,
                       ring_slots=8, extracted=4, submitted=2, writer_full=1)

    def calculate(cpu_frames, gpu_frames, extra=cpu_summary, device=gpu_summary):
        return reduce_evidence(csv_data(FLIGHT_FIELDS, flight),
                               csv_data(FRAME_FIELDS, [*cpu_frames, extra]), csv_data(GPU_FIELDS, gpu_frames), device)

    original = [fourth, first, third, second]  # Producer writes independent jobs in arrival order.
    result = calculate(original, gpu)
    assert result["gpu_writer_drops_with_cpu_row"] == result["gpu_rows_without_cpu_timeline"] == 1
    accepted = result["scopes"]["accepted_movement"]
    assert accepted["flight_rows"] == 3 and accepted["gpu_graph_queue"]["max_flight_row"] == 2
    assert accepted["gpu_graph_queue"]["p95_ms"] == 3 and accepted["valid_gpu_rows_with_cpu_timeline"] == 1
    stages = accepted["cpu_stages"]
    assert stages["graph_begin_to_before_submit"]["n"] == stages["before_submit_to_after_submit_set"]["n"] == 1
    assert stages["before_submit_to_after_submit_set"]["p95_ms"] == 3 / 1e6
    assert stages["graph_begin_to_after_submit_set"]["n"] == 2
    held = result["scopes"]["held_movement"]
    assert held["flight_rows"] == 1 and held["gpu_graph_queue"] == {"n": 0}
    assert held["cpu_stages"]["game_first_to_after_last"]["max_flight_row"] == 3
    for status, summary_period, csv_period in (("unsupported_features", 0, 0), ("invalid_period", None, "NaN"),
                                                ("not_initialized", 0, 0)):
        unavailable = frame(2, "no_graph_submit_mark", status, 125, 130, 140, 145, "", 160)
        totals = summary(1, 1, 0, 0, 0, 0, 0)
        for missing in (False, True):
            terminal = [] if missing else [(2, status, "false", "", "", csv_period)]
            config = {**gpu_summary, "device_status": status, "backend": "" if status == "not_initialized" else "Vulkan",
                      "period_ns": summary_period, "extracted": 1, "submitted": 0, "writer_full": int(missing)}
            assert calculate([unavailable], terminal, totals, config)["scopes"]["all"]["gpu_graph_queue"] == {"n": 0}

    corruptions = (
        ([*original, second], gpu, "duplicate"),
        (original, [*gpu, gpu[0]], "duplicate"),
        (original, [(7, *gpu[0][1:]), *gpu[1:]], "out of range"),
        (original, [(6, *gpu[0][1:]), *gpu[1:]], "GPU ordinals lack matching"),
        ([*original[:-1], (*second[:8], 90, *second[9:])], gpu, "nonmonotone"),
        ([first, second, frame(3, "no_render_graph", "not_attempted", 225, 230, "", 245, "", 260), fourth],
         gpu, "disagree"),
    )
    for cpu_frames, gpu_frames, message in corruptions:
        try:
            calculate(cpu_frames, gpu_frames)
        except ValueError as exc:
            assert message in str(exc), str(exc)
        else:
            raise AssertionError(f"accepted invalid timeline ({message})")
    print(f"PASS: row identity, Game and Render marks, GPU clock, legal missing/unsupported outcomes, and {len(corruptions)} corruptions")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("route", type=Path, nargs="?", help="directory containing flight.csv and all timeline sidecars")
    cli.add_argument("--self-check", action="store_true", help="exercise in-memory CSV fixtures")
    args = cli.parse_args()
    if args.self_check:
        if args.route is not None:
            cli.error("use either a route directory or --self-check")
        self_check()
    elif args.route is None:
        cli.error("a route directory is required")
    else:
        try:
            print(json.dumps(verify(args.route), indent=2, sort_keys=True, allow_nan=False))
        except (OSError, ValueError, KeyError, TypeError, csv.Error, OverflowError) as exc:
            cli.exit(1, f"frame timeline: {exc}\n")


if __name__ == "__main__":
    main()
