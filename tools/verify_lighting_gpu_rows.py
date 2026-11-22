"""Recompute confirmed RTGI and environment unions from native gpu_pass_rows.csv."""
import argparse
from collections import Counter, defaultdict
import csv
from itertools import groupby
import json
import math
import sqlite3
from pathlib import Path

STAGES = {"rtgi_blas", "rtgi_tlas", "rtgi_trace", "rtgi_trace_transfer",
          "rtgi_receipt_transfer", "rtgi_retire", "rtgi_atlas_init"}


def union(intervals):
    end = 0
    total = 0
    for a, b in sorted(intervals):
        total += max(0, b - max(a, end))
        end = max(end, b)
    return total


def summary(database):
    # One temporary on-disk sample table keeps exact percentiles without retaining
    # every frame and stage in Python memory on long runs.
    database.execute("CREATE INDEX ordered_cost ON cost(stage, elapsed)")
    result = {}
    for stage, n in database.execute("SELECT stage, count(*) FROM cost GROUP BY stage"):
        def percentile(fraction):
            index = math.ceil(n * fraction) - 1
            return database.execute(
                "SELECT elapsed FROM cost WHERE stage = ? ORDER BY elapsed LIMIT 1 OFFSET ?",
                (stage, index)).fetchone()[0]
        result[stage] = dict(rows=n, p50_ms=percentile(.50), p95_ms=percentile(.95),
                             p99_ms=percentile(.99), max_ms=percentile(1))
    return result


def analyze(path):
    database = sqlite3.connect("")
    try:
        return analyze_into(path, database)
    finally:
        database.close()


def analyze_into(path, database):
    database.execute("CREATE TABLE cost (stage TEXT, elapsed REAL)")
    statuses = defaultdict(Counter)
    jobs = Counter()
    direct_range_bytes = 0
    clear_bytes = peak_resident = prepared_bytes = 0
    with path.open(encoding="utf-8-sig", newline="") as stream:
        data = csv.DictReader(stream)
        required = {"rtgi_status", "rtgi_environment_status", "rtgi_command_union_ticks",
                    "rtgi_environment_union_ticks", "rtgi_expected_spans", "job_id",
                    "rtgi_range_upload_bytes", "rtgi_atlas_clear_bytes", "rtgi_atlas_clear_method", "rtgi_atlas_clear_job", "rtgi_atlas_clear_texture", "rtgi_atlas_clear_view", "rtgi_atlas_resident_bytes", "rtgi_atlas_prepared_bytes", "rtgi_atlas_prepared_job", "rtgi_atlas_texture", "rtgi_atlas_view", "submission_status", "pending_owner"}
        if not required.issubset(data.fieldnames or []):
            raise ValueError("native CSV has no complete RTGI observation schema")
        # The writer emits one complete callback packet before starting the next.
        # Read only this recording into memory, regardless of callback ordering.
        for key, group in groupby(data, key=lambda r: (r["flight_row"], r["render_serial"])):
            group = iter(group)
            frame = next(group)
            if frame["record"] != "frame":
                raise ValueError(f"{key} span missing its frame header")
            statuses["rtgi"][frame["rtgi_status"]] += 1
            statuses["rtgi_with_environment"][frame["rtgi_environment_status"]] += 1
            if frame["rtgi_status"] != "ok":
                if frame["rtgi_command_union_ticks"] or frame["rtgi_environment_union_ticks"]:
                    raise ValueError(f"{key} numeric union without RTGI coverage")
                continue
            submit = (frame["queue_id"], frame["submission_id"])
            if frame["submission_status"] != "confirmed" or not all(submit):
                raise ValueError(f"{key} missing confirmed submit")
            dt = float(frame["period_ns"]) / 1e6
            if not math.isfinite(dt) or dt <= 0:
                raise ValueError(f"{key} invalid timestamp period")
            rtgi, filters = [], []
            clear_job = None
            by_stage = defaultdict(list)
            valid_filters = True
            for span in group:
                if span["record"] != "span":
                    raise ValueError(f"{key} unexpected record inside a frame packet")
                owner = span["pending_owner"]
                is_filter = owner == "environment_map_filter"
                if owner not in STAGES and not is_filter:
                    continue
                if (span["queue_id"], span["submission_id"]) != submit or span["submission_status"] != "confirmed":
                    raise ValueError(f"{key} owned span on a different submit")
                if float(span["period_ns"]) != float(frame["period_ns"]):
                    raise ValueError(f"{key} timestamp period changed within one queue submission")
                if span["status"] != "ok":
                    if is_filter:
                        valid_filters = False
                        continue
                    raise ValueError(f"{key} invalid RTGI span on covered frame")
                ticks = (int(span["begin_tick"]), int(span["end_tick"]))
                if not 0 < ticks[0] < ticks[1]:
                    raise ValueError(f"{key} invalid interval")
                if is_filter:
                    filters.append(ticks)
                else:
                    if not span["job_id"]:
                        raise ValueError(f"{key} missing generation")
                    if owner == "rtgi_atlas_init":
                        clear_job = int(span["job_id"])
                    rtgi.append(ticks)
                    by_stage[owner].append(ticks)
                    jobs[int(span["job_id"])] += 1
            cost = union(rtgi)
            if len(rtgi) != int(frame["rtgi_expected_spans"]) or cost != int(frame["rtgi_command_union_ticks"]):
                raise ValueError(f"{key} RTGI count or union mismatch")
            costs = [("rtgi_all", cost * dt)]
            if rtgi:
                costs.append(("rtgi_active", cost * dt))
            for stage in STAGES:
                costs.append((stage, union(by_stage[stage]) * dt))
            clear = int(frame["rtgi_atlas_clear_bytes"])
            method = frame["rtgi_atlas_clear_method"]
            if len(by_stage["rtgi_atlas_init"]) != int(clear > 0) or (
                clear > 0 and method not in ("clear_texture", "storage_zero")
            ) or (clear == 0 and method) or clear < 0:
                raise ValueError(f"{key} atlas clear lacks matching owner or byte evidence")
            if clear:
                if int(frame["rtgi_atlas_clear_job"]) != clear_job or min(int(frame["rtgi_atlas_clear_texture"]), int(frame["rtgi_atlas_clear_view"])) < 1:
                    raise ValueError(f"{key} atlas clear target mismatch")
            clear_bytes += clear
            peak_resident = max(peak_resident, int(frame["rtgi_atlas_resident_bytes"]))
            if frame["rtgi_atlas_prepared_bytes"]:
                if not all(int(frame[field]) > 0 for field in ("rtgi_atlas_prepared_job","rtgi_atlas_texture","rtgi_atlas_view","rtgi_atlas_prepared_bytes")):
                    raise ValueError(f"{key} invalid prepared physical atlas")
                prepared_bytes += int(frame["rtgi_atlas_prepared_bytes"])
            direct_range_bytes += int(frame["rtgi_range_upload_bytes"])
            if frame["rtgi_environment_status"] == "ok":
                if not valid_filters or (not filters and frame["environment_filter_action"] != "reused"):
                    raise ValueError(f"{key} environment coverage unavailable")
                combined = union(rtgi + filters)
                if combined != int(frame["rtgi_environment_union_ticks"]):
                    raise ValueError(f"{key} combined union mismatch")
                costs.append(("rtgi_with_environment", combined * dt))
            elif frame["rtgi_environment_union_ticks"]:
                raise ValueError(f"{key} combined number without coverage")
            database.executemany("INSERT INTO cost VALUES (?, ?)", costs)
    return {"status_counts": statuses, "covered_cost": summary(database),
            "covered_range_upload_bytes": direct_range_bytes, "covered_atlas_clear_bytes": clear_bytes,
            "observed_prepared_atlas_bytes_in_covered_rows": prepared_bytes, "observed_peak_atlas_bytes_in_covered_rows": peak_resident, "job_span_counts": dict(sorted(jobs.items())),
            "scope": "Single confirmed queue submissions. Byte counts cover trace parameter writes. Atlas bytes describe logical texels observed in RenderAssets. Driver padding, resources retained by in-flight commands and CPU or direct upload time remain uncovered."}


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("csv", type=Path)
    args = ap.parse_args()
    try:
        report = analyze(args.csv)
    except (OSError, KeyError, ValueError) as err:
        ap.exit(2, f"{args.csv}: {err}\n")
    print(json.dumps(report, indent=2, allow_nan=False))
