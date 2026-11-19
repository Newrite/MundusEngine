"""Verify the GPU and VFS trace produced by the Portal Lab route."""

import argparse
import csv
from pathlib import Path


def verify(path, limited):
    with path.open(encoding="utf-8", newline="") as trace:
        rows = list(csv.DictReader(trace))

    def require(condition, message):
        if not condition:
            raise SystemExit(f"{path}: {message}")

    require(rows, "empty texture trace")
    live = {}
    material_views = {}
    pending = None
    pending_coarser = False
    evicted = set()
    released = set()
    mosaic_events = set()
    stale_mosaic = False
    retried_mosaic = False
    shared_demand = False
    limited_mosaic = False
    requested_bytes = 0
    read_bytes = 0
    peak_reserved = 0

    for line, row in enumerate(rows, start=2):
        event, texture, gpu = (row[key] for key in ("event", "texture", "gpu_texture"))
        mip = int(row["mip"]) if row["mip"] else None
        reservation = int(row["gpu_reserved_bytes"])
        require(reservation <= int(row["gpu_budget"]), f"line {line}: GPU budget exceeded")
        peak_reserved = max(peak_reserved, reservation)
        logical = int(row["logical_bytes"])
        require(
            logical == int(row["end"]) - int(row["start"]),
            f"line {line}: logical bytes differ from the range",
        )
        if event in {"request", "request_limited"}:
            require(pending is None, f"line {line}: overlapping texture requests")
            pending = (texture, mip, "read")
            demands = [int(row[k]) for k in ("main_mip", "portal_mip") if row[k]]
            pending_coarser = event == "request_limited" and bool(demands) and mip > min(demands)
        if event in {"read", "discard_read", "discard_read_error"}:
            require(pending == (texture, mip, "read"), f"line {line}: unexpected read completion")
            pending = (texture, mip, "upload") if event == "read" else None
            if event != "discard_read_error":
                payload = int(row["payload_bytes_read"])
                bound = int(row["read_bound"])
                require(
                    0 < logical <= payload <= bound <= int(row["read_budget"]),
                    f"line {line}: invalid range read or budget accounting",
                )
                requested_bytes += logical
                read_bytes += payload
            if texture == "mosaic" and event.startswith("discard_read"):
                stale_mosaic = True
        if event == "gpu_ready":
            require(pending == (texture, mip, "upload"), f"line {line}: GPU image lacks a read")
            require(gpu and gpu not in live, f"line {line}: duplicate or missing GPU image")
            width, height, levels = (int(row[k]) for k in ("width", "height", "mip_count"))
            chain_bytes = 4 * sum(
                max(1, width >> level) * max(1, height >> level) for level in range(levels)
            )
            require(width > 0 and height > 0 and levels > 0, f"line {line}: empty GPU image")
            require(chain_bytes == logical, f"line {line}: GPU descriptor byte count mismatch")
            live[gpu] = (texture, mip, logical)
            pending = (texture, mip, "bind")
        if event in {"bind", "upgrade", "downgrade", "discard_gpu"}:
            require(pending == (texture, mip, "bind"), f"line {line}: upload completed out of order")
            require(gpu in live, f"line {line}: no live GPU image")
            pending = None
            if texture == "mosaic" and event != "discard_gpu":
                mosaic_events.add(event)
                retried_mosaic |= stale_mosaic
                limited_mosaic |= pending_coarser
        if event in {"material_main", "material_portal"} and texture == "mosaic":
            require(gpu in live, f"line {line}: material names an unavailable GPU image")
            material_views.setdefault(gpu, set()).add(event)
        if texture == "mosaic" and row["main_mip"] and row["portal_mip"]:
            shared_demand = True
        if event == "evict":
            require(
                not row["main_mip"] and not row["portal_mip"],
                f"line {line}: evicted a texture while a view still wanted it",
            )
            require(live.get(gpu) == (texture, mip, logical), f"line {line}: no image to evict")
            evicted.add(gpu)
        if event == "gpu_release":
            allocation = live.pop(gpu, None)
            require(
                allocation == (texture, mip, logical), f"line {line}: release lacks a live GPU image"
            )
            if gpu in evicted:
                evicted.remove(gpu)
                released.add(texture)
        require(
            sum(allocation[2] for allocation in live.values()) <= reservation,
            f"line {line}: live GPU images exceed the reservation",
        )

    require(read_bytes > 0, "no measured texture reads")
    require(pending is None, "unfinished texture job at route exit")
    require("solar" in released, "the observatory-only texture did not release")
    require(
        all(allocation[0] != "solar" for allocation in live.values()),
        "an observatory-only image was still live at route exit",
    )
    if limited:
        require(limited_mosaic, "the budget did not select a coarser mosaic allocation")
    else:
        require({"upgrade", "downgrade"} <= mosaic_events, "no real mosaic upgrade and downgrade")
        require(stale_mosaic and retried_mosaic, "no stale mosaic read followed by a retry")
        require(
            shared_demand and any(len(views) == 2 for views in material_views.values()),
            "no shared GPU mosaic used by both views",
        )

    print(
        f"{path}: verified, logical_bytes={requested_bytes}, "
        f"payload_bytes_read={read_bytes}, peak_reserved_bytes={peak_reserved}"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--limited", action="store_true")
    args = parser.parse_args()
    verify(args.trace, args.limited)
