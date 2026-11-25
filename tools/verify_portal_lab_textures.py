"""Verify the GPU and VFS trace produced by the Portal Lab route."""

import argparse
import csv
from dataclasses import asdict, dataclass
from pathlib import Path


REQUEST = {"request", "request_limited", "request_pressure_downgrade"}
READ_COMPLETE = {"read", "discard_read", "discard_read_error"}
PUBLICATION = {"bind", "upgrade", "downgrade_pressure"}
BOUND_RETIRE = {"retire", "evict", "texture_release_pressure", "shadow_tail_release_pressure"}
STANDBY_RETIRE = {"texture_standby_release_pressure", "texture_standby_discard", "texture_standby_invalid"}
HOLD = {"texture_bound_hold", "texture_recent_hold", "texture_baseline_hold", "shadow_tail_hold"}


@dataclass
class Job:
    texture: str
    mip: int
    requested: int
    incumbent: str = ""
    pressure: bool = False
    after_release: bool = False
    stale: bool = False
    gpu: str = ""


def replay(rows, path, *, require_settled=False):
    """Replay each slot and account for charged bytes, including GPU retirement."""
    reads, uploads = {}, {}
    live, bound, standby, displaced = {}, {}, {}, {}
    retired = set()
    descriptors, layouts, demands = {}, {}, {}
    limits = None
    overlap_count = 0
    peak_reserved = peak_read = reserved = requested_bytes = read_bytes = 0
    fenced = releasing = 0
    last_frame = -1
    scheduled_bytes = staged_bytes = 0
    tiers = set()
    limited = set()
    cold_reloads = set()
    stale_reads = set()
    retried_reads = set()
    sufficient_tails = set()
    released_mips = {}

    def check(condition, message):
        if not condition:
            raise SystemExit(f"{path}: line {line}: {message}")

    def record_publication(texture, old, mip, job=None):
        released_mips.pop(texture, None)
        if old is not None and old != mip:
            tiers.add((texture, "upgrade" if old > mip else "downgrade"))
        if job is None:
            return
        if texture in stale_reads:
            retried_reads.add(texture)
        if not job.pressure and mip > job.requested:
            limited.add(texture)
        if job.after_release:
            cold_reloads.add(texture)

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
        read_window, upload_window = int(row["read_window"]), int(row["upload_window"])
        if limits is None:
            limits = read_budget, read_window, upload_window
        check(gpu_budget >= 0 and read_budget > 0 and 0 < read_window <= upload_window
              and (read_budget, read_window, upload_window) == limits,
              "invalid GPU allowance or changing texture pipeline limits")
        check(frame >= 0 and frame >= last_frame, "texture frame regressed")
        if frame != last_frame:
            check(not displaced, "incomplete texture replacement at end of frame")
            scheduled_bytes = staged_bytes = 0
        if frame != last_frame or event != "gpu_release":
            releasing = 0
        last_frame = frame

        tail = (texture, mip, logical)
        if mip is None:
            check((width, height, levels, start, end, logical, read_bound) == (0,) * 7,
                  "range supplied without a mip")
        else:
            check(mip >= 0 and width > 0 and height > 0 and levels == max(width, height).bit_length(),
                  "invalid texture tail descriptor")
            texels = sum(max(1, width >> n) * max(1, height >> n) for n in range(levels))
            # The trace omits TextureFormat. A valid tail uses either RG8 or RGBA8,
            # with the same byte stride across the whole resource.
            bytes_per_texel, extra = divmod(logical, texels)
            check(not extra and bytes_per_texel in (2, 4) and 0 <= start < end
                  and logical == end - start and logical <= read_bound <= end,
                  "invalid logical range or texture byte count")
            descriptor = (width, height, levels, start, end, read_bound)
            check(descriptors.setdefault((texture, mip), descriptor) == descriptor,
                  "descriptor changed for the same texture mip")
            base_mip, base_w, base_h, depth, resource_size, stride = layouts.setdefault(
                texture, (mip, width, height, mip + levels, end, bytes_per_texel))
            if mip < base_mip:
                shift = base_mip - mip
                check((max(1, width >> shift), max(1, height >> shift)) == (base_w, base_h),
                      "texture tail dimensions disagree")
                layouts[texture] = (mip, width, height, depth, resource_size, stride)
            else:
                shift = mip - base_mip
                check((max(1, base_w >> shift), max(1, base_h >> shift)) == (width, height),
                      "texture tail dimensions disagree")
            check(depth == mip + levels and resource_size == end and stride == bytes_per_texel,
                  "texture tails disagree on resource extent or texel stride")
        if texture in layouts:
            check(all(0 <= view < layouts[texture][3] for view in views if view is not None),
                  "view demand outside the texture mip range")

        if event not in {"read", "discard_read"}:
            check(payload == 0, "unexpected read payload")
        previous_views = demands.get(texture, (None, None))
        if event == "demand":
            current = bound.get(texture, "")
            check(mip == desired and gpu == current,
                  "demand does not match its view mips or current GPU image")
            demands[texture] = views
            current_mip = live[current][1] if current else None
            if desired is not None and current_mip is not None and current_mip < desired:
                sufficient_tails.add(texture)
            for job in (reads.get(texture), uploads.get(texture)):
                if job:
                    job.stale |= desired is None or (
                        job.requested != desired or (previous_views[0] is None) != (views[0] is None)
                        if job.pressure else current_mip is not None and current_mip <= desired
                    )
        else:
            check(previous_views == views, "view demand changed without a demand event")

        if event in REQUEST:
            check(not gpu and texture not in reads and texture not in uploads,
                  "texture slot already reading or uploading")
            check(len(reads) < read_window, "read window exceeded")
            if read_window == 1:
                check(not (reads or uploads), "serial texture pipeline overlapped work")
            check(mip is not None and desired is not None, "request requires current demand")
            incumbent = bound.get(texture, "")
            pressure = event == "request_pressure_downgrade"
            if pressure:
                check(not (reads or uploads) and incumbent and mip >= desired and mip > live[incumbent][1],
                      "invalid pressure replacement request")
            else:
                check(mip == desired if event == "request" else mip > desired,
                      "requested mip disagrees with view demand")
                check(not incumbent or live[incumbent][1] > mip,
                      "ordinary request did not refine its current tail")
                check(not any(j.pressure for j in (*reads.values(), *uploads.values())),
                      "normal work started during a pressure replacement")
            scheduled_bytes += read_bound
            check(scheduled_bytes <= read_budget, "request wave exceeds read budget")
            if reads or uploads:
                check(event == "request" or (views[0] is not None and not incumbent and levels == 1),
                      "limited read-ahead requires minimum main-view coverage")
                overlap_count += 1
            after_release = not incumbent and mip in released_mips.get(texture, ()) and (texture, mip) not in standby
            reads[texture] = Job(texture, mip, desired, incumbent, pressure, after_release)
            reserved += logical
            peak_read = max(peak_read, read_bound)
        elif event in READ_COMPLETE:
            job = reads.pop(texture, None)
            check(job and mip == job.mip and not gpu, "unexpected read completion")
            if event != "discard_read_error":
                check(logical <= payload <= read_bound <= read_budget, "invalid VFS range read")
                requested_bytes += logical
                read_bytes += payload
            if event == "read":
                check(not job.stale, "stale reader published")
                check(len(uploads) < upload_window, "upload staging window exceeded")
                staged_bytes += logical
                check(staged_bytes <= read_budget, "upload staging wave exceeds byte budget")
                uploads[texture] = job
            else:
                current = bound.get(texture)
                check(job.stale or job.pressure or (current and live[current][1] >= mip),
                      "reader discarded without a possible stale cause")
                reserved -= logical
                stale_reads.add(texture)
        elif event in {"gpu_ready", "gpu_invalid"}:
            job = uploads.get(texture)
            check(job and job.mip == mip and not job.gpu, "GPU image lacks a matching upload")
            check(gpu and gpu not in live, "duplicate or missing GPU image")
            check(event == "gpu_ready" or job.pressure, "ordinary upload has an invalid GPU descriptor")
            job.gpu = gpu
            job.stale |= event == "gpu_invalid"
            live[gpu] = tail
        elif event in BOUND_RETIRE or event == "texture_standby":
            check(gpu and bound.get(texture) == gpu and live.get(gpu) == tail,
                  "removed image is not bound")
            del bound[texture]
            if event == "retire" or (event == "texture_standby" and desired is not None):
                displaced[texture] = gpu
            elif event in BOUND_RETIRE:
                check(desired is None, "texture released while a view still wanted it")
            if event == "texture_standby":
                check((texture, mip) not in standby, "duplicate standby mip")
                standby[texture, mip] = gpu
            else:
                retired.add(gpu)
        elif event in PUBLICATION or event == "discard_gpu":
            job = uploads.pop(texture, None)
            check(job and (job.mip, job.gpu) == (mip, gpu) and live.get(gpu) == tail,
                  "publication lacks its exact GPU image")
            if event == "discard_gpu":
                current = bound.get(texture)
                check(texture not in displaced and (job.stale or job.pressure
                      or (current and live[current][1] >= mip)),
                      "GPU image discarded without a possible stale cause")
                retired.add(gpu)
            else:
                previous = displaced.pop(texture, None)
                old = live[previous][1] if previous else None
                check(texture not in bound and not job.stale and desired is not None,
                      "stale upload or publication without disposing of its old binding")
                if job.pressure:
                    check(event == "downgrade_pressure" and previous == job.incumbent
                          and desired == job.requested and mip > old,
                          "pressure downgrade lost its incumbent")
                else:
                    expected = "bind" if old is None else "upgrade"
                    check(event == expected and (old is None or (old > mip and old > desired)),
                          "incorrect mip publication direction")
                bound[texture] = gpu
                record_publication(texture, old, mip, job)
        elif event == "texture_reuse":
            check(desired is not None and mip is not None
                  and texture not in bound and standby.get((texture, mip)) == gpu and live.get(gpu) == tail,
                  "reuse lacks the matching standby image or demand")
            previous = displaced.pop(texture, None)
            old = live[previous][1] if previous else None
            check(old is None or (old > mip and old > desired),
                  "reuse displaced a sufficient incumbent or did not refine it")
            del standby[texture, mip]
            bound[texture] = gpu
            job = reads.get(texture) or uploads.get(texture)
            if job and (job.pressure or mip <= desired or mip <= job.mip):
                job.stale = True
            record_publication(texture, old, mip)
        elif event in STANDBY_RETIRE:
            check(gpu and standby.get((texture, mip)) == gpu and live.get(gpu) == tail,
                  "retirement lacks its standby image")
            del standby[texture, mip]
            retired.add(gpu)
        elif event == "gpu_release":
            check(gpu in retired and live.get(gpu) == tail, "GPU release lacks its retired allocation")
            retired.remove(gpu)
            del live[gpu]
            reserved -= logical
            releasing += logical
            released_mips.setdefault(texture, set()).add(mip)
        elif event in HOLD or event in {"material_main", "material_portal"}:
            check(gpu and bound.get(texture) == gpu and live.get(gpu) == tail,
                  "bound-image witness lacks its current GPU image")
            if event in HOLD:
                check(desired is None, "idle texture hold has active demand")
        elif event in {"fallback_main", "fallback_portal"}:
            check(texture not in bound and texture not in displaced and not gpu and mip is None,
                  "fallback with a bound GPU image")
        elif event == "budget_hold":
            check(desired is not None and mip == desired and not gpu, "budget hold lacks matching demand")
        else:
            check(event == "demand", f"unknown texture event {event!r}")

        observed = int(row["gpu_reserved_bytes"])
        # gpu_release observes RenderAssets removal. The queue acknowledges its
        # fence asynchronously and has no CSV event. The same-frame release
        # batch is still charged on these rows, and earlier fences may drain.
        carry = observed - reserved
        check(0 <= reserved and releasing <= carry <= fenced + (logical if event == "gpu_release" else 0),
              f"GPU reservations disagree with trace (active, pending and retired {reserved}; observed {observed})")
        # allowance() includes this account's live charge. A callback can drop
        # the lease between the reservation and allowance reads, during note().
        check(reserved <= gpu_budget, "GPU reservations exceed shared allowance")
        fenced = carry
        peak_reserved = max(peak_reserved, observed)

    if displaced or (require_settled and (reads or uploads or retired)):
        raise SystemExit(f"{path}: unfinished texture read, upload or GPU retirement at route exit")
    return dict(overlaps=overlap_count, pending_reads=[asdict(job) for job in reads.values()],
                pending_uploads=[asdict(job) for job in uploads.values()], retired=sorted(retired),
                requested_bytes=requested_bytes, read_bytes=read_bytes, peak_reserved=peak_reserved,
                peak_read_reserved=peak_read, tiers=tiers, limited=limited, cold_reloads=cold_reloads,
                retried_reads=retried_reads, sufficient_tails=sufficient_tails)


def observatory_departed(rows):
    material = None
    departed = False
    for row in rows:
        if row["texture"] != "solar":
            continue
        event, gpu = row["event"], row["gpu_texture"]
        if event in PUBLICATION or event == "texture_reuse":
            material, departed = None, False
        elif event in {"material_main", "material_portal"}:
            material = gpu
        elif event == "texture_standby" or event in BOUND_RETIRE:
            departed = bool(material and gpu == material and not row["main_mip"] and not row["portal_mip"])
            material = None
    return departed


def verify(path, limited):
    with path.open(encoding="utf-8", newline="") as trace:
        rows = list(csv.DictReader(trace))
    result = replay(rows, path, require_settled=True)

    def require(condition, message):
        if not condition:
            raise SystemExit(f"{path}: {message}")

    require(result["read_bytes"] > 0, "no measured texture reads")
    require(observatory_departed(rows), "observatory texture did not leave its material binding after use")
    material_views = {}
    shared_demand = shared_image = False
    for row in rows:
        event, texture, gpu = (row[key] for key in ("event", "texture", "gpu_texture"))
        if texture != "mosaic":
            continue
        shared_demand |= bool(row["main_mip"] and row["portal_mip"])
        if event in {"material_main", "material_portal"}:
            views = material_views.setdefault(gpu, set())
            views.add(event)
            shared_image |= len(views) == 2
        if event == "gpu_release":
            material_views.pop(gpu, None)

    # The route deliberately invalidates mosaic standby tails to force a
    # cold request. A valid solar tail can remain parked after leaving its room.
    require("mosaic" in result["cold_reloads"], "the route did not release and reload a mosaic image")
    if limited:
        require("mosaic" in result["limited"], "the budget did not select a coarser mosaic allocation")
    else:
        require("mosaic" in result["sufficient_tails"],
                "no mosaic demand relaxes while the original finer tail is bound")
        require("mosaic" in result["retried_reads"], "no stale mosaic read followed by a retry")
        require(shared_demand and shared_image, "no shared GPU mosaic used by both views")
    print(f"{path}: verified, logical_bytes={result['requested_bytes']}, "
          f"payload_bytes_read={result['read_bytes']}, peak_reserved_bytes={result['peak_reserved']}, "
          f"overlaps={result['overlaps']}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--limited", action="store_true")
    args = parser.parse_args()
    try:
        verify(args.trace, args.limited)
    except (OSError, KeyError, TypeError, ValueError, csv.Error) as error:
        parser.exit(1, f"{args.trace}: {error}\n")
