"""Summarize a PresentMon v1-metrics CSV for one captured process.

Reports the displayed and application-present intervals separately, keeps
dropped and unavailable observations visible, and includes deadline misses for
a chosen refresh interval. This reads only what PresentMon observed; it does
not attribute time to an engine system or measure panel response.
"""

import argparse
import csv
import json
import math
from pathlib import Path


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    index = (len(ordered) - 1) * fraction
    low, high = math.floor(index), math.ceil(index)
    if low == high:
        return ordered[low]
    weight = index - low
    return ordered[low] * (1 - weight) + ordered[high] * weight


def stats(values):
    values = [value for value in values if math.isfinite(value)]
    if not values:
        return {"count": 0}
    return {
        "count": len(values),
        "p50": percentile(values, 0.5),
        "p95": percentile(values, 0.95),
        "p99": percentile(values, 0.99),
        "max": max(values),
    }


def summarize(path, refresh_hz):
    present, displayed = [], []
    rows = dropped = unavailable = 0
    swapchains, present_modes, process_ids = set(), set(), set()
    with path.open(newline="", encoding="utf-8-sig") as file:
        reader = csv.DictReader(file)
        for row in reader:
            rows += 1
            process_ids.add(row["ProcessID"])
            swapchains.add(row["SwapChainAddress"])
            present_modes.add(row["PresentMode"])
            if row["Dropped"] == "1":
                dropped += 1
            for column, target in (("msBetweenPresents", present), ("msBetweenDisplayChange", displayed)):
                text = row.get(column, "")
                value = float(text) if text and text != "NA" else math.nan
                if math.isfinite(value) and value > 0:
                    target.append(value)
                else:
                    unavailable += column == "msBetweenDisplayChange"
    frame_deadline = 1000.0 / refresh_hz
    report = {
        "csv": str(path),
        "rows": rows,
        "process_ids": sorted(process_ids),
        "swapchains": sorted(swapchains),
        "present_modes": sorted(present_modes),
        "dropped": dropped,
        "displayed_interval_unavailable": unavailable,
        "refresh_hz": refresh_hz,
        "frame_deadline_ms": frame_deadline,
        "present_interval_ms": stats(present),
        "displayed_interval_ms": stats(displayed),
        "displayed_deadline_misses": sum(1 for value in displayed if value > frame_deadline * 1.5),
        "present_deadline_misses": sum(1 for value in present if value > frame_deadline * 1.5),
    }
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("csv", type=Path, nargs="+")
    parser.add_argument("--refresh-hz", type=float, default=120.0)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    reports = [summarize(path, args.refresh_hz) for path in args.csv]
    text = json.dumps(reports, indent=2)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
