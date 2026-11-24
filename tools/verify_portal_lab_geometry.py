"""Verify addressed mesh reads and residency against Portal Lab's authored index."""

import argparse
import csv
import json
from pathlib import Path


SHARED_MESH = "sculpture"
COURTYARD_MESH = "obelisk"
POSE_FIELDS = ("x", "y", "z", "qx", "qy", "qz", "qw")
PLACEMENTS = {
    SHARED_MESH: {("courtyard", "sculpture-west"), ("courtyard", "sculpture-east"),
                  ("observatory", "sculpture")},
    COURTYARD_MESH: {("courtyard", "obelisk")},
}


def read_csv(path):
    with path.open(encoding="utf-8", newline="") as stream:
        return list(csv.DictReader(stream))


def authored_ranges(index_path):
    index = json.loads(index_path.read_text(encoding="utf-8"))
    ranges = {}
    for mesh in index["meshes"]:
        start = 0
        tiers = []
        skin = mesh.get("skin")
        for level, lod in enumerate(mesh["lods"]):
            geometry = (56 if skin else 32) * lod["vertices"] + 4 * lod["indices"]
            end = start + geometry
            if skin and level == len(mesh["lods"]) - 1:
                end += skin["rig_bytes"]
            tiers.append((start, end, geometry))
            start = end
        ranges[mesh["id"]] = tiers
    return ranges


def placement_poses(rows):
    poses = {}
    for row in rows:
        if row["event"] == "attach":
            placement = (row["space"], row["placement"], row["base"])
            pose = tuple(float(row[field]) for field in POSE_FIELDS)
            previous = poses.setdefault(placement, pose)
            if pose != previous:
                raise ValueError(f"{placement}: pose changed during LOD switch or reload")
    return poses


def verify(rows, ranges, loose, limited):
    def require(condition, message):
        if not condition:
            raise ValueError(message)

    def events(event, mesh):
        return [row for row in rows if row["event"] == event and row["mesh"] == mesh]

    require(rows, "empty mesh residency trace")
    require(all(0 <= int(row["gpu_reserved_bytes"]) <= int(row["gpu_budget"]) for row in rows),
            "mesh GPU reservation exceeded its budget")
    reads = [row for row in rows if row["event"] == "read"]
    requests = {
        (row["mesh"], row["generation"], row["lod"], row["start"], row["end"])
        for row in rows if row["event"] == "request"
    }
    require(reads, "no completed mesh range reads")
    for row in reads:
        mesh, level = row["mesh"], int(row["lod"])
        require((mesh, row["generation"], row["lod"], row["start"], row["end"]) in requests,
                f"{mesh}: completed range read has no matching request")
        start, end = int(row["start"]), int(row["end"])
        require((start, end) == ranges[mesh][level][:2], f"{mesh}: read was outside the indexed LOD")
        logical, actual = int(row["logical_bytes"]), int(row["payload_bytes_read"])
        limit = int(row["read_bound"])
        require(logical == end - start and logical <= actual <= limit <= int(row["read_budget"]),
                f"{mesh}: invalid measured payload size or admission bound")
        require(not loose or actual == logical, f"{mesh}: loose range reads amplified payload")

    live = {}
    private_ready = None
    private_standby = False
    private_reused = None
    private_revisit = False
    private_released = False
    for row in rows:
        event, handle = row["event"], row["mesh_handle"]
        allocation = (row["mesh"], row["lod"], ranges[row["mesh"]][int(row["lod"])][2])
        if event == "gpu_ready":
            require(handle and handle not in live, "duplicate or missing GPU mesh handle")
            live[handle] = allocation
            if row["mesh"] == COURTYARD_MESH and private_ready is None:
                private_ready = (handle, row["generation"])
        if event == "attach":
            require(live.get(handle) == allocation, "placement references an unavailable GPU mesh")
            if row["mesh"] == COURTYARD_MESH and private_ready is not None:
                private_revisit |= ((handle, row["generation"]) == private_reused and not private_released
                                    or private_released and handle != private_ready[0])
        if event == "gpu_release":
            require(live.pop(handle, None) == allocation, "GPU release has no live mesh allocation")
            private_released |= (handle, row["generation"]) == private_ready
        if row["mesh"] == COURTYARD_MESH and (handle, row["generation"]) == private_ready:
            if event == "standby":
                require(live.get(handle) == allocation, "standby mesh lacks live GPU storage")
                private_standby = True
            elif event == "reuse_standby":
                require(private_standby and live.get(handle) == allocation and not private_released,
                        "courtyard-only mesh reused without matching live standby")
                private_reused = private_ready
        require(sum(item[2] for item in live.values()) <= int(row["gpu_reserved_bytes"]),
                "live GPU mesh allocations exceed reservation")

    for mesh, expected in PLACEMENTS.items():
        attachments = {(row["space"], row["placement"]) for row in events("attach", mesh)}
        require(expected <= attachments, f"{mesh}: missing placements {sorted(expected - attachments)}")

    coarse = str(len(ranges[SHARED_MESH]) - 1)
    require(coarse != "0", "the shared mesh must have a simplified LOD")
    shared = events("gpu_ready", SHARED_MESH)
    shared_coarse = [row for row in shared if row["lod"] == coarse]
    require(len(shared_coarse) == 1 and shared_coarse[0]["mesh_handle"],
            "the shared coarse allocation did not survive both room transitions")
    require(not events("evict", SHARED_MESH), "the shared mesh was evicted while still demanded")
    shared_reads = [row for row in reads if row["mesh"] == SHARED_MESH and row["lod"] == coarse]
    require(len(shared_reads) == 1 and int(shared_reads[0]["payload_bytes_read"]) < ranges[SHARED_MESH][-1][1],
            "coarse geometry was reread or fetched through a whole-resource read")
    if limited:
        require(all(row["lod"] != "0" for row in shared) and events("budget_hold", SHARED_MESH),
                "restricted budget did not hold the shared mesh at an admitted tier")
    else:
        require(any(row["lod"] == "0" for row in shared), "mesh detail never reached the GPU")
        require(events("upgrade", SHARED_MESH) and events("downgrade", SHARED_MESH),
                "mesh detail never made both visual transitions")

    require(private_revisit,
            "courtyard-only mesh lacks a warm rebind or a fresh rebind after GPU retirement")
    placement_poses(rows)

    return (len(reads), sum(int(row["logical_bytes"]) for row in reads),
            sum(int(row["payload_bytes_read"]) for row in reads),
            max(int(row["gpu_reserved_bytes"]) for row in rows))


def verify_checkpoints(folder, limited, grouped=False):
    rows = read_csv(folder / "mesh-route.csv")
    west, east = "sculpture-west", "sculpture-east"
    for name in ("18-mesh-near.png", "19-mesh-far.png"):
        if not (folder / name).is_file():
            raise ValueError(f"missing GPU readback {name}")
    batch = {row["placement"]: row for row in rows if row["event"] == "spawn" and row["base"] == SHARED_MESH}
    if batch.keys() != {west, east} or any(int(row["bin_instances"]) < 2 for row in batch.values()):
        raise ValueError("shared placements were not observed in one opaque render bin")
    if ((batch[west]["mesh_handle"], batch[west]["material_handle"]) !=
            (batch[east]["mesh_handle"], batch[east]["material_handle"]) or
            (batch[west]["entity"] == batch[east]["entity"]) != grouped):
        raise ValueError("opaque bin evidence did not preserve two distinct placements")
    if grouped:
        sculptures = [r for r in rows if r["space"] == "courtyard" and r["base"] == SHARED_MESH]
        if any(int(r["bin_instances"]) != 2 for r in sculptures):
            raise ValueError("native group did not have exactly two GPU-ready members at each checkpoint")
        reload = {r["placement"]: r for r in sculptures if r["event"] == "reload"}
        if (reload.keys() != {west, east} or reload[west]["entity"] != reload[east]["entity"] or
                reload[west]["entity"] == batch[west]["entity"]):
            raise ValueError("reloaded sculptures did not share a fresh representative")
        def pose(row):
            return tuple(float(row[field]) for field in POSE_FIELDS)
        if pose(batch[west]) == pose(batch[east]):
            raise ValueError("grouped sculpture poses must be distinct")
        for row in sculptures:
            original = batch[row["placement"]]
            entity = original["entity"] if row["event"] == "spawn" else reload[west]["entity"]
            if (row["entity"] != entity or row["marker"] != original["marker"] or
                    pose(row) != pose(original)):
                raise ValueError("native member identity, representative or pose changed")
    opened = {row["space"]: row for row in rows if row["event"] == "open"}
    if opened["courtyard"]["mesh_handle"] != opened["observatory"]["mesh_handle"] or opened["observatory"]["portal_visible"] != "true":
        raise ValueError("portal and main render views did not share a visible mesh handle")

    stages = {row["event"]: row for row in rows if row["placement"] == west}
    near, culled, far = (stages[stage] for stage in ("near", "culled", "far"))
    if tuple(row["main_visible"] for row in (near, culled, far)) != ("true", "false", "true"):
        raise ValueError("culling proof did not hide and reshow the selected placement")
    identity = ("space", "placement", "base", "entity", "material_handle", *POSE_FIELDS)
    if any(near[key] != row[key] for row in (culled, far) for key in identity):
        raise ValueError("LOD change or culling modified the selected placement")
    if near["marker"] != "inspectable" or far["marker"] != near["marker"]:
        raise ValueError("typed marker was lost")
    if limited:
        if near["lod"] == "0" or near["budget_hold"] != "true":
            raise ValueError("limited near view did not preserve a visible coarse mesh")
    elif near["lod"] != "0" or far["lod"] == "0" or near["mesh_handle"] == far["mesh_handle"]:
        raise ValueError("default camera did not bind distinct near and far levels")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--index", type=Path, default=Path("data/portal-lab/world/portal-lab/index.json"))
    parser.add_argument("--loose", action="store_true")
    parser.add_argument("--grouped", action="store_true", help="require both courtyard sculptures in one native static draw")
    parser.add_argument("--limited", action="store_true")
    parser.add_argument("--compare-edited", type=Path)
    args = parser.parse_args()
    try:
        rows = read_csv(args.trace)
        ranges = authored_ranges(args.index)
        reads, logical, actual, peak = verify(rows, ranges, args.loose, args.limited)
        verify_checkpoints(args.trace.parent, args.limited, args.grouped)
        if args.compare_edited:
            edited = read_csv(args.compare_edited)
            verify(edited, ranges, False, False)
            verify_checkpoints(args.compare_edited.parent, False, args.grouped)
            old, new = placement_poses(rows), placement_poses(edited)
            if old.keys() != new.keys():
                raise ValueError("cooked editor layer changed placement or base identity")
            changed = {placement[:2] for placement in old if old[placement] != new[placement]}
            if changed != {("courtyard", "sculpture-west")}:
                raise ValueError(f"editor changed unexpected mesh placements: {sorted(changed)}")
    except (OSError, KeyError, IndexError, ValueError) as error:
        parser.exit(1, f"{args.trace}: {error}\n")
    print(f"{args.trace}: reads={reads} logical_bytes={logical} payload_bytes_read={actual} "
          f"peak_reserved_bytes={peak}")


if __name__ == "__main__":
    main()
