"""Verify the GPU and VFS trace produced by the Portal Lab route."""

import argparse
import csv
from dataclasses import asdict, dataclass
from pathlib import Path


@dataclass
class Job:
    texture: str
    mip: int
    requested: int
    stale: bool = False
    gpu: str = ""
    replaced_mip: int | None = None


def replay(rows, path, *, require_settled=False):
    """Replay the uploader and its byte reservations from the beginning of a trace."""
    reader = upload = None
    live = {}
    bound = {}
    retired = set()
    descriptors = {}
    demands = {}
    budgets = None
    overlaps = []
    peak_reserved = peak_read = reserved = requested_bytes = read_bytes = 0
    last_frame = published_frame = -1

    def check(condition, message):
        if not condition:
            raise SystemExit(f"{path}: line {line}: {message}")

    for line, row in enumerate(rows, start=2):
        event, texture, gpu = (row[k] for k in ("event", "texture", "gpu_texture"))
        frame = int(row["frame"])
        mip = int(row["mip"]) if row["mip"] else None
        views = tuple(int(row[k]) if row[k] else None for k in ("main_mip", "portal_mip"))
        desired = min((m for m in views if m is not None), default=None)
        width, height, levels, start, end, logical, read_bound, payload = (
            int(row[k]) for k in (
                "width", "height", "mip_count", "start", "end", "logical_bytes", "read_bound",
                "payload_bytes_read",
            )
        )
        gpu_budget, read_budget = int(row["gpu_budget"]), int(row["read_budget"])
        if budgets is None:
            budgets = (gpu_budget, read_budget)
        check(budgets == (gpu_budget, read_budget), "configured budgets changed")
        if event == "demand":
            check(mip == desired, "demand does not match its view mips")
            demands[texture] = views
        else:
            check(demands.get(texture, (None, None)) == views, "view demand changed without a demand event")
        tail = (texture, mip, logical)
        check(frame >= last_frame, "texture frame regressed")
        last_frame = frame
        check(0 <= start <= end and logical == end - start, "invalid logical range")
        if mip is not None:
            descriptor = (width, height, levels, start, end, read_bound)
            check(descriptors.setdefault((texture, mip), descriptor) == descriptor,
                  "descriptor changed for the same texture mip")
        if event not in {"read", "discard_read"}:
            check(payload == 0, "unexpected read payload")

        if event == "demand":
            for job in (reader, upload):
                if job and job.texture == texture and job.requested != desired:
                    job.stale = True
        elif event in {"request", "request_limited"}:
            check(reader is None, "second simultaneous texture reader")
            check(mip is not None and desired is not None and
                  (mip == desired if event == "request" else mip > desired),
                  "requested mip disagrees with view demand")
            check(0 < logical <= read_bound <= read_budget, "request exceeds read budget")
            if upload:
                check(upload.texture != texture, "texture slot already uploading or awaiting bind")
                check(event == "request", "limited read-ahead during an active upload")
                overlaps.append(dict(line=line, frame=frame, reader_texture=texture, reader_mip=mip,
                                     upload_texture=upload.texture, upload_mip=upload.mip))
            reader = Job(texture, mip, desired)
            reserved += logical
            peak_read = max(peak_read, read_bound)
        elif event in {"read", "discard_read", "discard_read_error"}:
            check(reader and (reader.texture, reader.mip) == (texture, mip),
                  "unexpected read completion")
            check(reader.stale == (event != "read"), "stale reader published or current reader discarded")
            if event != "discard_read_error":
                check(0 < logical <= payload <= read_bound <= read_budget, "invalid VFS range read")
                requested_bytes += logical
                read_bytes += payload
            if event == "read":
                check(upload is None, "second simultaneous texture upload")
                upload = reader
            else:
                reserved -= logical
            reader = None
        elif event == "gpu_ready":
            check(upload and (upload.texture, upload.mip) == (texture, mip) and not upload.gpu,
                  "GPU image lacks a matching upload")
            check(gpu and gpu not in live, "duplicate or missing GPU image")
            check(width > 0 and height > 0 and 0 < levels <= max(width, height).bit_length(),
                  "invalid GPU descriptor")
            chain_bytes = 4 * sum(max(1, width >> n) * max(1, height >> n) for n in range(levels))
            check(chain_bytes == logical, "GPU descriptor byte count mismatch")
            live[gpu] = tail
            upload.gpu = gpu
        elif event in {"retire", "evict"}:
            check(bound.get(texture) == gpu and live.get(gpu) == tail, "retired image is not bound")
            if event == "evict":
                check(desired is None, "texture evicted while a view still wanted it")
            else:
                check(upload and upload.texture == texture and upload.gpu and not upload.stale
                      and upload.replaced_mip is None, "retire lacks a confirmed replacement")
                upload.replaced_mip = mip
            del bound[texture]
            retired.add(gpu)
        elif event in {"bind", "upgrade", "downgrade", "discard_gpu"}:
            check(upload and (upload.texture, upload.mip, upload.gpu) == (texture, mip, gpu)
                  and live.get(gpu) == tail, "binding lacks its exact GPU image")
            check(upload.stale == (event == "discard_gpu"), "stale GPU image bound or current image discarded")
            if event == "discard_gpu":
                check(upload.replaced_mip is None, "stale upload displaced an existing binding")
                retired.add(gpu)
            else:
                old = upload.replaced_mip
                check(texture not in bound and old != mip, "replacement lacks a distinct retired tier")
                expected = "bind" if old is None else ("upgrade" if old > mip else "downgrade")
                check(event == expected, "incorrect mip replacement direction")
                check(frame != published_frame, "two texture publications in one update")
                published_frame = frame
                bound[texture] = gpu
            upload = None
        elif event == "gpu_release":
            check(gpu in retired and live.get(gpu) == tail, "GPU release lacks its retired allocation")
            retired.remove(gpu)
            del live[gpu]
            reserved -= logical
        elif event in {"material_main", "material_portal"}:
            check(bound.get(texture) == gpu and live.get(gpu) == tail,
                  "material lacks its current GPU image")
        elif event in {"fallback_main", "fallback_portal"}:
            check(texture not in bound and not gpu and mip is None, "fallback with a bound GPU image")
        elif event == "budget_hold":
            check(reader is None and upload is None, "speculative budget hold during active work")
        else:
            check(False, f"unknown texture event {event!r}")

        check(0 <= reserved == int(row["gpu_reserved_bytes"]) <= gpu_budget,
              f"GPU reservations disagree with trace or exceed budget (replayed {reserved})")
        peak_reserved = max(peak_reserved, reserved)

    if require_settled and (reader or upload or retired):
        raise SystemExit(f"{path}: unfinished texture read, upload or GPU retirement at route exit")
    return dict(overlaps=overlaps, pending_read=asdict(reader) if reader else None,
                pending_upload=asdict(upload) if upload else None, retired=sorted(retired),
                requested_bytes=requested_bytes, read_bytes=read_bytes,
                peak_reserved=peak_reserved, peak_read_reserved=peak_read)


def verify(path, limited):
    with path.open(encoding="utf-8", newline="") as trace:
        rows = list(csv.DictReader(trace))
    result = replay(rows, path, require_settled=True)

    def require(condition, message):
        if not condition:
            raise SystemExit(f"{path}: {message}")

    require(result["read_bytes"] > 0, "no measured texture reads")
    material_views = {}
    mosaic_events = set()
    stale_mosaic = retried_mosaic = shared_demand = shared_image = limited_mosaic = False
    mosaic_request_limited = False
    solar_images = set()
    solar_evicted = set()
    solar_released = False
    for row in rows:
        event, texture, gpu = (row[key] for key in ("event", "texture", "gpu_texture"))
        if texture == "mosaic":
            shared_demand |= bool(row["main_mip"] and row["portal_mip"])
            if event in {"request", "request_limited"}:
                mosaic_request_limited = event == "request_limited"
            if event in {"discard_read", "discard_read_error"}:
                stale_mosaic = True
            if event in {"bind", "upgrade", "downgrade"}:
                retried_mosaic |= stale_mosaic
                mosaic_events.add(event)
                limited_mosaic |= mosaic_request_limited
            if event in {"material_main", "material_portal"}:
                views = material_views.setdefault(gpu, set())
                views.add(event)
                shared_image |= len(views) == 2
            if event == "gpu_release":
                material_views.pop(gpu, None)
        if texture == "solar":
            if event == "gpu_ready":
                solar_images.add(gpu)
            if event == "evict":
                solar_evicted.add(gpu)
            if event == "gpu_release":
                solar_images.remove(gpu)
                solar_released |= gpu in solar_evicted
                solar_evicted.discard(gpu)

    require(solar_released, "the observatory-only texture did not release")
    require(not solar_images, "an observatory-only image was still live at route exit")
    if limited:
        require(limited_mosaic, "the budget did not select a coarser mosaic allocation")
    else:
        require({"upgrade", "downgrade"} <= mosaic_events, "no real mosaic upgrade and downgrade")
        require(stale_mosaic and retried_mosaic, "no stale mosaic read followed by a retry")
        require(shared_demand and shared_image,
                "no shared GPU mosaic used by both views")
    print(f"{path}: verified, logical_bytes={result['requested_bytes']}, "
          f"payload_bytes_read={result['read_bytes']}, peak_reserved_bytes={result['peak_reserved']}, "
          f"overlaps={len(result['overlaps'])}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--limited", action="store_true")
    args = parser.parse_args()
    verify(args.trace, args.limited)
