"""Verify terrain GPU residency and edited borders in Portal Lab cooked payloads."""

import argparse
import csv
import json
from pathlib import Path

from verify_portal_lab_environment import load_checkpoint


PAGE_CELLS = 16
SAMPLE_BYTES = 18
SPACE = "courtyard"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_csv(path):
    with path.open(encoding="utf-8", newline="") as trace:
        return list(csv.DictReader(trace))


def sample_counts(scene_path):
    terrain = json.loads(scene_path.read_text(encoding="utf-8"))["terrain"]
    width, depth = (dimension - 1 for dimension in terrain["dimensions"])
    return {
        (x // PAGE_CELLS, z // PAGE_CELLS): (min(width - x, PAGE_CELLS) + 1, min(depth - z, PAGE_CELLS) + 1)
        for z in range(0, depth, PAGE_CELLS)
        for x in range(0, width, PAGE_CELLS)
    }


def verify_residency(trace_path, counts, limited, authoring):
    rows = read_csv(trace_path)
    require(rows, "missing terrain residency events")
    requested = set()
    live = {}
    coarse_start = set()
    fine_requested = False
    saw_fine = False
    relod = False
    distant_retired = False
    held = False
    reads = 0
    logical_bytes = 0
    actual_bytes = 0
    peak_gpu = 0
    for row in rows:
        event, lod = row["event"], row["lod"]
        if row["space"] != SPACE:
            continue
        coord = int(row["page_x"]), int(row["page_z"])
        require(coord in counts, f"unknown terrain page {coord}")
        width, height = counts[coord]
        logical = int(row["logical_bytes"])
        fine_bytes = width * height * SAMPLE_BYTES
        if event != "hold" or logical:
            require(logical > 0 and logical % SAMPLE_BYTES == 0, f"invalid terrain payload size at {coord}")
            require(logical == fine_bytes if lod == "fine" else 0 < logical <= fine_bytes,
                    f"terrain size disagrees with authored grid at {coord}")
        reserve = int(row["gpu_reserved_bytes"])
        peak_gpu = max(peak_gpu, reserve)
        require(0 <= reserve <= int(row["gpu_budget"]), "terrain GPU reservation exceeded its limit")
        generation = row["revision"], row["generation"], coord, lod
        handle = row["material_handle"]
        if event == "request":
            require(int(row["start"]) == 0 and int(row["end"]) == logical, "terrain request read outside its page")
            bound, budget = int(row["read_bound"]), int(row["read_budget"])
            require(bound == 0 if authoring else logical <= bound <= budget, "invalid terrain read reservation")
            requested.add(generation)
            if lod == "fine":
                require(coarse_start == counts.keys(), "fine queued before complete initial coarse coverage")
                fine_requested = True
        elif event == "read":
            require(generation in requested, "terrain read completed without an admitted request")
            actual = int(row["payload_bytes_read"])
            require(actual == (0 if authoring else logical), "terrain I/O exceeded an independent page")
            reads += 1
            logical_bytes += logical
            actual_bytes += actual
        elif event == "gpu_ready":
            require(handle and handle not in live, "duplicate or missing terrain GPU allocation")
            live[handle] = (coord, lod)
        elif event in {"attach", "downgrade"}:
            require(live.get(handle) == (coord, lod), "terrain view selected a surface before GPU preparation")
            if lod == "coarse":
                coarse_start.add(coord)
            elif not fine_requested:
                raise ValueError("fine terrain published before coarse was ready")
            elif event == "attach":
                saw_fine = True
        elif event == "gpu_release":
            require(live.pop(handle, None) == (coord, lod), "terrain GPU release has no matching allocation")
            relod |= lod == "fine"
            distant_retired |= lod == "coarse"
        if event == "hold" and lod == "fine":
            held = True

    require(coarse_start == counts.keys(), "incomplete terrain bootstrap coverage")
    require(distant_retired, "coarse terrain was not released after leaving its space")
    if limited:
        require(held and not saw_fine, "limited route did not remain on visible coarse pages")
    else:
        require(saw_fine and relod, "missing fine publication and subsequent GPU release")
    return reads, logical_bytes, actual_bytes, peak_gpu


def fine_payloads(root, counts):
    pages = {}
    for coord, (width, depth) in counts.items():
        x, z = coord
        binary = (root / f"terrain/{SPACE}/{x}-{z}-fine.terrain").read_bytes()
        require(len(binary) == width * depth * SAMPLE_BYTES, f"{root}: incorrect fine page length {coord}")
        pages[coord] = [binary[offset:offset + SAMPLE_BYTES] for offset in range(0, len(binary), SAMPLE_BYTES)]
    return pages


def shared_edges(counts, pages):
    edges = {}
    for (x, z), (width, height) in counts.items():
        own = pages[x, z]
        if (x + 1, z) in pages:
            stride = counts[x + 1, z][0]
            east = pages[x + 1, z]
            border = own[width - 1::width]
            require(border == east[::stride], f"east-west seam mismatch at {(x, z)}")
            edges[x, z, "east"] = border
        if (x, z + 1) in pages:
            south = pages[x, z + 1]
            border = own[width * (height - 1):]
            require(border == south[:width], f"north-south seam mismatch at {(x, z)}")
            edges[x, z, "south"] = border
    return edges


def verify_edit(before, after, counts):
    original, edited = (fine_payloads(root, counts) for root in (before, after))
    initial_edges, replaced_edges = (shared_edges(counts, pages) for pages in (original, edited))
    changed = {coord for coord in counts if original[coord] != edited[coord]}
    edge = (1, 0, "south")
    require({(1, 0), (1, 1)} <= changed and changed != counts.keys(), "edit missed its two pages or reached every page")
    affected = sum(a != b for a, b in zip(initial_edges[edge], replaced_edges[edge]))
    require(affected > 0, "brush did not alter the authored boundary samples")
    return len(changed), affected, len(initial_edges)


def verify_checkpoints(folder, page_count, limited):
    rows = read_csv(folder / "terrain-route.csv")
    views = {row["view"]: row for row in rows}
    ready, first, mixed, fine, downgrade = (
        views[view] for view in ("StartupReady", "StartupReadback", "Mixed", "Fine", "Downgrade")
    )
    require(len(views) == len(rows) == 5, "missing or repeated terrain checkpoints")
    require(float(ready["elapsed_ms"]) <= float(first["elapsed_ms"]), "coarse readback preceded bootstrap")
    require(all(int(row["coarse"]) == page_count and row["fine"] == "0" for row in (ready, first)),
            "startup readback did not use only coarse coverage")
    load_checkpoint(folder / "00-terrain-startup-coarse.png")
    if limited:
        require(all(row["fine"] == "0" and int(row["held"]) > 0 for row in (mixed, fine, downgrade)),
                "subsequent constrained states did not retain visible coarse coverage")
        names = ("20-terrain-coarse-held.png", "21-terrain-coarse-held.png")
    else:
        require(int(fine["fine"]) == page_count and int(mixed["fine"]) > 0 and int(mixed["coarse"]) > 0,
                "missing mixed and fully detailed terrain coverage")
        require(mixed["1-0"] == "coarse" and mixed["1-1"] == "fine", "mixed seam never exercised both levels")
        require(all(row["held"] == "0" for row in (mixed, fine, downgrade)), "normal route exhausted terrain budget")
        require(all(downgrade[key] == mixed[key] for key in mixed if key[0].isdigit()), "terrain did not return to mixed LOD")
        names = ("20-terrain-mixed.png", "21-terrain-fine.png")
    for name in names:
        load_checkpoint(folder / name)
    frames = read_csv(folder / "frames.csv")
    keys = ("space", "x", "y", "z", "qx", "qy", "qz", "qw")
    poses = []
    for step in ("TerrainMixed", "TerrainFine"):
        tail = [row for row in frames if row["step"] == step][-5:]
        stable = {tuple(row[key] for key in keys) for row in tail}
        require(len(tail) == 5 and len(stable) == 1, f"{step}: no stable comparison camera")
        poses.append(stable.pop())
    require(poses[0] == poses[1], "mixed and fine readbacks used different camera poses")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--source", type=Path,
                        default=Path("data/portal-lab/world/portal-lab/spaces/courtyard.json"))
    parser.add_argument("--limited", action="store_true")
    parser.add_argument("--authoring", action="store_true")
    parser.add_argument("--compare-edited", type=Path, nargs=2, metavar=("BASE_COOKED_LOOSE", "EDITED_COOKED_LOOSE"))
    args = parser.parse_args()
    try:
        counts = sample_counts(args.source)
        reads, logical, actual, peak = verify_residency(args.trace, counts, args.limited, args.authoring)
        verify_checkpoints(args.trace.parent, len(counts), args.limited)
        print(f"{args.trace}: pages={len(counts)} reads={reads} logical_bytes={logical} "
              f"payload_bytes_read={actual} peak_gpu_reserved_bytes={peak}")
        if args.compare_edited:
            changed, samples, edges = verify_edit(*args.compare_edited, counts)
            print(f"edited: changed_pages={changed} changed_seam_samples={samples} exact_edges={edges}")
    except (KeyError, OSError, ValueError) as error:
        parser.exit(1, f"{args.trace}: {error}\n")


if __name__ == "__main__":
    main()
