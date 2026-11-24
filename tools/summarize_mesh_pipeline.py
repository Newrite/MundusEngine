"""Summarize worker concurrency and mesh publication delays from a native trace."""

import argparse
from collections import Counter, defaultdict
import csv
import json
from pathlib import Path


DEPTHS = ("workers", "decoded", "uploading", "confirmed", "coverage")
TIMESTAMPS = ("queued_us", "read_start_us", "read_end_us", "decode_start_us", "decode_end_us")
PHASES = ("decode_complete", "stage_upload", "gpu_ready", "publish")


def stats(samples):
    ordered = sorted(samples)
    if not ordered:
        return {"count": 0}
    return {
        "count": len(ordered),
        "p50_us": ordered[(len(ordered) - 1) // 2],
        "p95_us": ordered[((len(ordered) - 1) * 95) // 100],
        "max_us": ordered[-1],
    }


def concurrency(reads, decodes, uploads):
    points = defaultdict(lambda: [0, 0, 0])
    for lane, intervals in enumerate((reads, decodes, uploads)):
        for start, end in intervals:
            if start < end:
                points[start][lane] += 1
                points[end][lane] -= 1
    active = [0, 0, 0]
    peak = [0, 0, 0]
    combined_worker_peak = overlap = 0
    previous = 0
    for time, changes in sorted(points.items()):
        if active[2] and (active[0] or active[1]):
            overlap += time - previous
        active = [count + change for count, change in zip(active, changes, strict=True)]
        peak = [max(best, count) for best, count in zip(peak, active, strict=True)]
        combined_worker_peak = max(combined_worker_peak, active[0] + active[1])
        previous = time
    return {
        "peak_reads": peak[0],
        "peak_decodes": peak[1],
        "peak_worker_operations": combined_worker_peak,
        "peak_staged_meshes_awaiting_gpu_ack": peak[2],
        "worker_overlap_with_gpu_pending_us": overlap,
    }


def summarize(trace):
    jobs = defaultdict(dict)
    worker_rows = {}
    events = Counter()
    peaks = dict.fromkeys(DEPTHS, 0)
    for row in trace:
        event = row["event"]
        generation = int(row["generation"])
        time = int(row["elapsed_us"])
        if event in PHASES:
            if event in jobs[generation]:
                raise ValueError(f"duplicate {event} for generation {generation}")
            jobs[generation][event] = time
        events[event] += 1
        for key in DEPTHS:
            peaks[key] = max(peaks[key], int(row[key]))
        if event == "decode_complete" and all(row[key] for key in TIMESTAMPS):
            timing = tuple(int(row[key]) for key in TIMESTAMPS)
            if any(start > end for start, end in zip(timing, timing[1:])):
                raise ValueError(f"worker timestamps out of order for generation {generation}")
            worker_rows[generation] = timing

    reads, decodes, uploads = [], [], []
    delays = defaultdict(list)
    for generation, job in jobs.items():
        entered = [job[phase] for phase in PHASES if phase in job]
        if any(start > end for start, end in zip(entered, entered[1:])):
            raise ValueError(f"publication phases out of order for generation {generation}")
        if generation in worker_rows:
            queued, read_start, read_end, decode_start, decode_end = worker_rows[generation]
            reads.append((read_start, read_end))
            decodes.append((decode_start, decode_end))
            delays["read_queue"].append(read_start - queued)
            delays["read"].append(read_end - read_start)
            delays["decode_queue"].append(decode_start - read_end)
            delays["decode"].append(decode_end - decode_start)
            delays["worker_completion_observation"].append(job["decode_complete"] - decode_end)
        if "stage_upload" in job and "gpu_ready" in job:
            uploads.append((job["stage_upload"], job["gpu_ready"]))
        for first, last in zip(PHASES, PHASES[1:]):
            if first in job and last in job:
                delays[f"{first}_to_{last}"].append(job[last] - job[first])
    return {
        "events": dict(events),
        "peak_stage_depths": peaks,
        "concurrency": concurrency(reads, decodes, uploads),
        "delays": {name: stats(samples) for name, samples in sorted(delays.items())},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--require-overlap", action="store_true")
    options = parser.parse_args()
    with options.trace.open(encoding="utf-8", newline="") as source:
        report = summarize(csv.DictReader(source))
    print(json.dumps(report, indent=2))
    if options.require_overlap:
        concurrent = report["concurrency"]
        if not (report["events"].get("publish", 0)
                and concurrent["peak_worker_operations"] >= 2
                and concurrent["worker_overlap_with_gpu_pending_us"] > 0):
            parser.exit(1, "trace lacks publication with concurrent worker and GPU-pending work\n")


if __name__ == "__main__":
    main()
