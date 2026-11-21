"""Replay archived rigid, same-space C3 sweep geometry and prepare a fixed-tier B arm.

Requires numpy and ijson. Only static_model_uploads uses a per-flight-row publication
signal in the archived capture. The live c3-reuse.csv includes additional signals.
"""
import argparse
import csv
import json
import math
from collections import Counter, defaultdict
from pathlib import Path

import ijson
import numpy as np


def records(path):
    with path.open(encoding="utf-8-sig", newline="") as file:
        yield from csv.DictReader(file)


def normalize(v):
    return v / np.linalg.norm(v)


def study(args):
    config = json.loads(args.config.read_bytes())
    with args.scene.open("rb") as file:
        sun = next(ijson.items(file, "sun", use_float=True))
    with args.scene.open("rb") as file:
        space = next(ijson.items(file, "space"))
    assert sun["shadows"] and config["exterior_shadows"]["cascade_count"] == 4
    # Inputs are the recorded camera pose and authored sun, plus the viewer's
    # default perspective FOV, split overlap, Gaussian filter and light bias.
    width, height = config["window"]["resolution"]
    far = min(sun["shadow_distance"], config["camera_far_meters"])
    first = config["exterior_shadows"]["first_cascade_far_meters"]
    near = first * (far / first) ** (2 / 3) * 0.8
    corners = np.array([(dx * z * math.tan(math.pi / 8) * width / height,
                         dy * z * math.tan(math.pi / 8), -z)
                        for z in (near, far)
                        for dx, dy in ((1, -1), (1, 1), (-1, 1), (-1, -1))])
    diameter = math.ceil(max(np.linalg.norm(corners[a] - corners[6]) for a in (0, 4)))
    light_z = -normalize(np.asarray(sun["direction"], dtype=float))
    light_x = normalize(np.cross([0, 1, 0], light_z))
    basis = np.stack((light_x, np.cross(light_z, light_x), light_z))
    size = 2048
    texel = diameter / size
    guard = 32 * texel
    guarded_texel = (diameter + 2 * guard) / size
    bias = 1.8 * math.sqrt(2) * guarded_texel + 0.02
    pad = np.array([3 * guarded_texel + bias] * 2 + [bias])
    uploads = {int(r["flight_row"]): bool(int(r["write_calls"]))
               for r in records(args.route / "static_model_uploads.csv") if r["status"] == "prepared"}
    counts = Counter()
    moving = set()
    stock_prev = None
    anchors = {}
    for row, frame in enumerate(records(args.route / "flight.csv"), 1):
        if frame["space"] != space or frame["room_ready"] != "true":
            anchors.clear()
            stock_prev = None
            continue
        position = np.array([float(frame["actual_" + k]) for k in "xyz"])
        quat = np.array([float(frame["actual_q" + k]) for k in "xyzw"])
        # q * v * inverse(q), in double precision for independent reconstruction.
        crossed = 2 * np.cross(quat[:3], corners)
        world = corners + quat[3] * crossed + np.cross(quat[:3], crossed) + position
        light = world @ basis.T
        low, high = light.min(axis=0), light.max(axis=0)
        center = np.floor((low[:2] + high[:2]) / (2 * texel)) * texel
        snapped = np.floor(center / guarded_texel) * guarded_texel
        half_width = size * guarded_texel / 2
        box = (np.r_[snapped - half_width, low[2] - guard] + pad,
               np.r_[snapped + half_width, high[2] + guard] - pad)
        if not (np.all(low >= box[0]) and np.all(high <= box[1])):
            raise ValueError(f"fresh producer cannot contain row {row}")
        move = (frame["leg"] in ("1", "2") and frame["guard"] == "accepted"
                and float(frame["actual_x"]) != float(frame["before_x"]))
        if move:
            moving.add(row)
            if stock_prev is not None and np.array_equal(center, stock_prev[0]):
                counts["stock_same_snapped_xy"] += 1
                if abs(low[2] - stock_prev[1]) > 0.01 or abs(high[2] - stock_prev[2]) > 0.01:
                    counts["same_xy_depth_change_over_1cm"] += 1
        stock_prev = (center, low[2], high[2])
        upload = uploads.get(row)
        for mode in ("geometry", "geometry_and_uploads"):
            old = anchors.get(mode)
            if mode == "geometry_and_uploads" and upload is None:
                anchors.pop(mode, None)
                reason = "unobserved"
            else:
                fits = old is not None and np.all(low >= old[0]) and np.all(high <= old[1])
                if old is None:
                    reason = "cold"
                elif mode == "geometry_and_uploads" and upload:
                    reason = "content_write"
                elif not fits:
                    reason = "guard"
                else:
                    reason = "candidate"
                if reason != "candidate":
                    anchors[mode] = box
            if move:
                counts[f"{mode}_{reason}"] += 1
    index = json.loads(args.world_index.read_bytes())
    lods = {m["id"]: m["lods"] for m in index["meshes"] if not m.get("skin")}
    # Only consider a single coarsest mesh certified against EVERY authored
    # source tier, even those absent in this run. Identical tiers have zero delta.
    budget = config["static_shadow_lod"]["max_error_texels"] * texel
    fixed = {mesh for mesh, levels in lods.items() if len(levels) > 1 and
             all(l["error"] + levels[-1]["error"] <= budget
                 and l["indices"] >= levels[-1]["indices"] for l in levels[:-1])}
    handles = {}
    for rec in records(args.route / "meshes.csv"):
        if key := rec["mesh_handle"]:
            value = rec["mesh"], int(rec["lod"])
            if handles.setdefault(key, value) != value:
                raise ValueError("ambiguous physical mesh handle")
    workload = {}
    memberships = defaultdict(list)
    modeled = defaultdict(int)
    observed = defaultdict(int)
    for rec in records(args.route / "shadow-cascade-workload.csv"):
        row = int(rec["flight_row"])
        if row not in moving:
            continue
        if rec["record_type"] == "sample" and int(rec["omitted_views"]):
            raise ValueError("truncated view sample")
        if (rec["view_kind"], rec["light_kind"], rec["subview"]) != ("main", "directional", "3"):
            continue
        if rec["record_type"] == "view":
            assert math.isclose(float(rec["texel_size"]), texel, abs_tol=1e-5)
            assert float(rec["far_bound"]) == far
            assert rec["direct"] == "true" and rec["occlusion"] == "false"
            assert int(rec["omitted_mesh_bins"]) == 0 and row not in workload
            workload[row] = int(rec["indexed_triangles"])
            for field in ("ready_static", "unready_static", "unsupported_static",
                          "other_unbatchable", "batchable_bins", "nonmesh_bins",
                          "multidraw_sets", "pending_entities"):
                memberships[field].append(int(rec[field]))
        elif rec["record_type"] == "mesh" and (n := int(rec["indexed_triangles"])):
            mesh, level = handles[rec["effective_mesh_handle"]]
            instances = int(rec["instances"])
            observed[row] += n
            if mesh in fixed:
                assert n == instances * (lods[mesh][level]["indices"] // 3)
                modeled[row] += n - instances * (lods[mesh][-1]["indices"] // 3)
    assert workload and all(observed[r] == n for r, n in workload.items())
    def quant(values):
        return dict(zip(("p50", "p95"), map(int, np.quantile(values, [0.5, 0.95], method="inverted_cdf"))))
    report = {"moving_rows": len(moving), "counts": dict(sorted(counts.items())),
              "stock_texel_m": texel, "guarded_texel_m": guarded_texel,
              "nominal_copy_bytes_per_main_frame": size * size * 4,
              "observed_copy_ms": None, "observed_dynamic_overlay_ms": None,
              "certified_cache_hits": 0, "sampled_c3_views": len(workload),
              "observed_phase_membership": {field: quant(values) for field, values in memberships.items()},
              "fixed_coarsest_meshes": sorted(fixed),
              "stock_triangle_inputs": quant(list(workload.values())),
              "fixed_coarsest_triangle_savings": quant([modeled[row] for row in workload]),
              "modeled_remaining_inputs": quant([n-modeled[r] for r, n in workload.items()])}
    if args.candidate_config:
        policy = config["static_shadow_lod"]["mesh_ids"]
        policy.extend(sorted(fixed.difference(policy)))
        args.candidate_config.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("route", "config", "scene", "world_index"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("--candidate-config", type=Path)
    study(parser.parse_args())
