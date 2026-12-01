"""Summarize `mundus_vk_acquire` phase traces from a native viewer log.

The wgpu-hal Vulkan fork emits one line per acquire when
`MUNDUS_VK_ACQUIRE_TRACE=1`:

    mundus_vk_acquire stage=ok prev_ns=.. acquire_ns=.. fence_ns=.. total_ns=.. index=.. suboptimal=..

Failures can append `vk_result=..` with the Vulkan result name.
`prev_ns` is the wait for the submission that previously used the acquire
semaphore, `acquire_ns` is `vkAcquireNextImageKHR` (zero when a pending image is
reused), and `fence_ns` is the post-acquire wait on the acquired image. The
summary separates those phases so a long ordinary presentation wait is not
reported as a timeout. Trace lines come from a diagnostic build and are not a
physical display measurement.
"""

import argparse
from codecs import BOM_UTF16_BE, BOM_UTF16_LE
from io import TextIOWrapper
import json
import math
from pathlib import Path
import re

LINE = re.compile(
    r"mundus_vk_acquire stage=(?P<stage>\S+)"
    r"(?: target=(?P<target>.*?) stalled_ns=(?P<stalled>\d+))?"
    r"(?: prev_ns=(?P<prev>\d+) acquire_ns=(?P<acquire>\d+) fence_ns=(?P<fence>\d+)"
    r" total_ns=(?P<total>\d+)(?: index=\S+ suboptimal=\S+)?)?"
    r"(?: vk_result=(?P<vk_result>\S+))?"
)
TIMEOUT_STAGES = {
    "previous_submission_timeout",
    "acquire_timeout",
    "fence_timeout",
}


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    index = ((len(ordered) - 1) * fraction)
    low = math.floor(index)
    high = math.ceil(index)
    if low == high:
        return ordered[low]
    weight = index - low
    return ordered[low] * (1 - weight) + ordered[high] * weight


def summarize(path):
    stages = {}
    vk_results = {}
    phases = {"prev_ns": [], "acquire_ns": [], "fence_ns": [], "total_ns": []}
    retries = 0
    pending_reuses = 0
    rows = 0
    with path.open("rb") as source:
        # Windows PowerShell writes native stderr redirections as UTF-16.
        utf16 = source.peek(2).startswith((BOM_UTF16_LE, BOM_UTF16_BE))
        with TextIOWrapper(source, encoding="utf-16" if utf16 else "utf-8", errors="replace") as log:
            for line in log:
                match = LINE.search(line)
                if not match:
                    continue
                stage = match.group("stage")
                stages[stage] = stages.get(stage, 0) + 1
                if vk_result := match.group("vk_result"):
                    vk_results[vk_result] = vk_results.get(vk_result, 0) + 1
                if stage == "retry":
                    retries += 1
                    continue
                if match.group("prev") is None:
                    continue
                rows += 1
                if stage == "ok_reused_pending":
                    pending_reuses += 1
                for phase in phases:
                    value = int(match.group(phase.replace("_ns", "")))
                    # Exclude zero placeholders for waits the call never reached.
                    if value > 0:
                        phases[phase].append(value)
    report = {
        "log": str(path),
        "acquire_rows": rows,
        "stage_counts": stages,
        "vk_result_counts": vk_results,
        "timeouts": sum(count for stage, count in stages.items() if stage in TIMEOUT_STAGES),
        "pending_reuses": pending_reuses,
        "retry_events": retries,
        "phases_us": {},
    }
    for phase, values in phases.items():
        per_us = [value / 1000.0 for value in values]
        report["phases_us"][phase] = {
            "count": len(per_us),
            "p50": percentile(per_us, 0.5),
            "p95": percentile(per_us, 0.95),
            "p99": percentile(per_us, 0.99),
            "max": max(per_us) if per_us else None,
        }
    fence = report["phases_us"]["fence_ns"]
    total = report["phases_us"]["total_ns"]
    report["fence_share_of_total_p50"] = (
        fence["p50"] / total["p50"] if fence["p50"] is not None and total["p50"] else None
    )
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", type=Path, nargs="+")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    reports = [summarize(path) for path in args.logs]
    text = json.dumps(reports, indent=2)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
