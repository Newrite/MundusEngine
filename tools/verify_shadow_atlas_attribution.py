"""Join private sun tile and receiver upload receipts to native GPU packets.

Usage: python tools/verify_shadow_atlas_attribution.py CASE OUTPUT
"""
import argparse
from collections import Counter, defaultdict
import hashlib
import json
import math
from pathlib import Path
import re

from lighting_gpu_timing import union_ticks
from lighting_package_ledger import SHADOW_ATLAS, analyze, records, require


ENCODED = "cooked sun private tile commands encoded"
TIMING = "cooked sun private raster timing"
UPLOAD = "cooked sun receiver table writes queued"
LOG_EVENT = re.compile(
    r"\bINFO mundus_viewer::render::shadow_lod::(tile_producer|tile_atlas_gpu): "
    + f"({ENCODED}|{TIMING}|{UPLOAD}) (.+)$"
)
FIELD = re.compile(r"\b([a-z_]+)=(-?\d+|true|false)(?=\s|$)")
TICKS = re.compile(r"\braw_ticks=\[(\d+), (\d+), (\d+), (\d+)\]")


def read_log(lines):
    chunks, timings, uploads = {}, {}, {}
    untagged_timings = 0
    for line in lines:
        match = LOG_EVENT.search(line.rstrip())
        if not match:
            continue
        owner, event, fields = match.groups()
        require(owner == ("tile_atlas_gpu" if event == UPLOAD else "tile_producer"),
                "wrong atlas log target")
        values = {k: v == "true" if v in ("true", "false") else int(v)
                  for k, v in FIELD.findall(fields)}
        if event == UPLOAD:
            frame = values["app_frame"]
            require(frame not in uploads and 0 <= frame < 2**32 and values["camera"] > 0,
                    "duplicate or invalid receiver upload frame")
            table, reset, selection = (values[k] for k in ("table_bytes", "reset_bytes", "selection_bytes"))
            require(table >= 64 and (table - 64) % 80 == 0 and reset == selection == 8,
                    "invalid receiver table byte receipt")
            uploads[frame] = values
            continue
        job = values.get("job_id", 0)
        if event == TIMING:
            if job == 0:
                untagged_timings += 1
                continue
            tick_match = TICKS.search(fields)
            require(job > 0 and job not in timings and tick_match and type(values["accepted"]) is bool,
                    "duplicate or malformed tile timing receipt")
            values["raw_ticks"] = tuple(map(int, tick_match.groups()))
            timings[job] = values
        else:
            require(job > 0 and job not in chunks and 0 <= values["app_frame"] < 2**32
                    and min(values["camera"], values["atlas_generation"], values["issued_frame"]) > 0
                    and values["layer"] >= 0
                    and all(type(values[k]) is bool for k in ("depth_recorded", "readback"))
                    and (values["readback"] or not values["depth_recorded"]),
                    "duplicate or malformed tile command receipt")
            chunks[job] = values
    require(timings.keys() <= chunks.keys(), "tile timing without a command receipt")
    return chunks, timings, uploads, untagged_timings


def raw_packets(route, app_frames):
    headers, jobs, submits = {}, {}, set()
    for row in records(route / "gpu_pass_rows.csv"):
        if row["record"] == "frame":
            if row["submission_status"] == "confirmed":
                submit = (int(row["queue_id"]), int(row["submission_id"]))
                require(min(submit) > 0 and submit not in submits,
                        "duplicate or invalid confirmed queue submission")
                submits.add(submit)
            app_frame = row.get("app_frame")
            if app_frame and int(app_frame) in app_frames:
                frame = int(app_frame)
                require(frame not in headers, "duplicate raw app frame")
                headers[frame] = row
            continue
        owner, leaf = row["pending_owner"], row["path"].rsplit("/", 1)[-1]
        if SHADOW_ATLAS not in (owner, leaf):
            continue
        job = int(row["job_id"] or 0)
        require(owner == leaf == SHADOW_ATLAS and job > 0 and job not in jobs,
                "duplicate or malformed raw atlas job")
        jobs[job] = row
    return headers, jobs


def measured_chunks(output):
    measured = {}
    for frame in records(output / "frames.csv"):
        for span in json.loads(frame["shadow_atlas_chunks"] or "[]"):
            job = span["job"]
            require(job not in measured, "duplicate attributed atlas job")
            measured[job] = span | {k: int(frame[k]) for k in
                                    ("flight_row", "render_serial", "app_frame", "queue", "submission")}
            measured[job]["period_ns"] = float(frame["period_ns"])
    return measured


def chunk_receipt(chunk, timing, header, raw, measurement):
    accepted = None
    inner = None
    if timing:
        require(chunk["readback"] and all(timing[k] == chunk[k]
                for k in ("tile_x", "tile_y", "layer", "issued_frame")), "tile timing identity mismatch")
        begin, compute_end, raster_begin, end = timing["raw_ticks"]
        if 0 < begin < compute_end <= raster_begin <= end:
            inner = timing["raw_ticks"]
        accepted = timing["accepted"]
        require(not accepted or (chunk["depth_recorded"] and inner), "invalid accepted tile timing")

    result = chunk | {
        "kind": "chunk", "admission_accepted": accepted, "tile_query_ticks": inner,
        "gpu_time_ns": None, "raw_packet_status": header["status"] if header else None,
        "raw_span_status": raw["status"] if raw else None,
    }
    if measurement:
        require(measurement["app_frame"] == chunk["app_frame"] and measurement["camera"] == chunk["camera"],
                "tile job, frame, camera or submission mismatch")
    if header:
        result.update(flight_row=int(header["flight_row"]), render_serial=int(header["render_serial"]))
    if not header or not raw or not measurement:
        result["status"] = ("missing_raw_packet" if not header else
                            "missing_raw_span" if not raw else "unverified_raw_span")
        return result
    identity = ("flight_row", "render_serial", "queue_id", "submission_id")
    require(all(raw[k] == header[k] for k in identity)
            and raw["submission_status"] == header["submission_status"] == "confirmed"
            and tuple(int(raw[k]) for k in identity) == tuple(measurement[k] for k in
                  ("flight_row", "render_serial", "queue", "submission"))
            and chunk["app_frame"] == int(header["app_frame"])
            and measurement["ordinal"] == int(raw["ordinal"]),
            "tile job, frame, camera or submission mismatch")
    begin, end = measurement["begin_tick"], measurement["end_tick"]
    require(not inner or begin <= inner[0] <= inner[-1] <= end, "tile query outside raw atlas span")
    return result | measurement | {"status": "confirmed", "gpu_time_ns": (end - begin) * measurement["period_ns"]}


def upload_receipt(upload, header):
    """The two writes are queued under one observed serial for its successor."""
    result = upload | {"kind": "receiver_upload", "gpu_time_ns": None,
                       "queue_write_bytes": upload["table_bytes"] + upload["selection_bytes"]}
    queue = upload["before_queue"]
    before = upload["before_submit"]
    if not header:
        status = "missing_raw_packet"
    elif int(header["app_frame"]) != upload["app_frame"]:
        status = "wrong_app_frame"
    elif (header["submission_status"] != "confirmed" or
          queue <= 0 or queue != upload["after_queue"] or before < 0 or before != upload["after_submit"] or
          (queue, before + 1) != (int(header["queue_id"]), int(header["submission_id"]))):
        status = "unconfirmed_queue_serial"
    else:
        return result | {"status": "confirmed", "flight_row": int(header["flight_row"]),
                         "render_serial": int(header["render_serial"]), "queue": queue, "submission": before + 1}
    return result | {"status": status}


def verify(case, output):
    log = case / "viewer.stderr.log"
    with log.open(encoding="utf-8-sig") as stream:
        chunks, timings, uploads, untagged = read_log(stream)
    route = case / "route"
    package = analyze(route, output)
    headers, raw_jobs = raw_packets(route, set(uploads) | {c["app_frame"] for c in chunks.values()})
    measured = measured_chunks(output)
    chunk_statuses, upload_statuses, outcomes = Counter(), Counter(), Counter()
    queue_ticks, periods, byte_totals = defaultdict(list), {}, Counter()
    with (output / "atlas-attempts.jsonl").open("w", encoding="utf-8") as stream:
        for job, chunk in sorted(chunks.items()):
            row = chunk_receipt(chunk, timings.get(job), headers.get(chunk["app_frame"]),
                                raw_jobs.get(job), measured.get(job))
            chunk_statuses[row["status"]] += 1
            if row["status"] == "confirmed":
                queue, period = row["queue"], row["period_ns"]
                require(math.isfinite(period) and period > 0 and periods.setdefault(queue, period) == period,
                        "atlas queue clock period changed")
                queue_ticks[queue].append((row["begin_tick"], row["end_tick"]))
                accepted = row["admission_accepted"]
                outcomes["rejected" if accepted is False or not row["depth_recorded"]
                         else "accepted" if accepted is True else "unobserved"] += 1
            stream.write(json.dumps(row, allow_nan=False) + "\n")
        for frame, upload in sorted(uploads.items()):
            row = upload_receipt(upload, headers.get(frame))
            upload_statuses[row["status"]] += 1
            if row["status"] == "confirmed":
                for key in ("table_bytes", "reset_bytes", "selection_bytes", "queue_write_bytes"):
                    byte_totals[key] += row[key]
            stream.write(json.dumps(row, allow_nan=False) + "\n")
    unmatched = sorted(raw_jobs.keys() - chunks.keys())
    gpu_ns = 0.0
    for queue, seq in queue_ticks.items():
        ticks = union_ticks(seq)
        require(ticks == sum(e - b for b, e in seq), "overlapping atlas spans on one queue")
        gpu_ns += periods[queue] * ticks
    with log.open("rb") as stream:
        log_sha = hashlib.file_digest(stream, "sha256").hexdigest()
    report = {
        "case": str(case.resolve()), "recorded_binary": package.get("recorded_binary"),
        "source_sha256": package["source_sha256"] | {log.name: log_sha},
        "atlas_chunks": {"capture_status": ("partial" if unmatched or chunk_statuses["confirmed"] < len(chunks)
                                           else "observed" if chunks else "unobserved"),
                         "statuses": chunk_statuses, "confirmed_outcomes": outcomes,
                         "unmatched_raw_jobs": unmatched, "untagged_tile_timing_receipts": untagged,
                         "gpu_time_ns": gpu_ns if queue_ticks else None},
        "receiver_uploads": {"capture_status": ("partial" if upload_statuses["confirmed"] < len(uploads)
                                               else "observed" if uploads else "unobserved"),
                             "statuses": upload_statuses, "attributed_bytes": byte_totals or None,
                             "gpu_time_ns": None, "gpu_timing_status": "direct_queue_write_untimed"},
        "scope": "Atlas time is a union of confirmed outer encoder spans, including rejected chunks. "
                 "The inner tile queries are diagnostic and are included in that envelope. "
                 "Receiver reset bytes are included in table bytes, and selection bytes count the second write. "
                 "The later selection copy is already inside the paired overlay span when that encoder is submitted.",
    }
    (output / "atlas-attribution.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n",
                                                   encoding="utf-8")
    return report


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("case", type=Path)
    ap.add_argument("output", type=Path)
    ap.add_argument("--require-atlas-chunks", action="store_true")
    ap.add_argument("--require-receiver-uploads", action="store_true")
    args = ap.parse_args()
    try:
        report = verify(args.case, args.output)
    except (OSError, ValueError, KeyError) as exc:
        ap.exit(2, f"{args.case}: {exc}\n")
    atlas = report["atlas_chunks"]
    if args.require_atlas_chunks and (not atlas["statuses"]["confirmed"] or atlas["unmatched_raw_jobs"]):
        ap.exit(1, f"{args.case}: no usable atlas chunk attribution\n")
    if args.require_receiver_uploads and not report["receiver_uploads"]["statuses"]["confirmed"]:
        ap.exit(1, f"{args.case}: no confirmed receiver upload bytes\n")
