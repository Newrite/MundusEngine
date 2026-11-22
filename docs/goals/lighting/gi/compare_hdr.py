"""Compare registered pre-DLAA RTGI probe-RGB controls from four fixed-camera runs."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import re
import struct


def fields(line):
    return dict(re.findall(r"\b([a-z][a-z_0-9]*)=(.*?)(?= [a-z][a-z_0-9]*=|$)", line.strip()))


def signature(row, names):
    return tuple(row[name] for name in names.split())


def samples(path, gain):
    pairs = defaultdict(dict)
    jobs = {}
    grass = {}
    published = set()
    raster = set()
    count = 0
    with path.open(encoding="utf-8", errors="replace") as log:
        for line in log:
            if "ray_irradiance gpu " in line:
                row = fields(line)
                if int(row["lit_lobes"]) > 0 and float(row["trace_us"]) > 0:
                    jobs[row["generation"]] = signature(row, "space room_revision crossing primary_rays hits known unknown sun_visible sun_occluded covered_lobes lit_lobes max_radiance")
            elif "ray_irradiance grass_gate " in line:
                row = fields(line)
                if row["disjoint"] == "true":
                    grass[(row["generation"], row["eye"], row["atlas"], f'Some({row["texture"]})')] = signature(
                        row, "space room_revision crossing coord terrain_tile domain_min domain_max grass_boxes"
                    )
            elif "ray_irradiance publish " in line:
                published.add(fields(line)["generation"])
            elif "ray_irradiance raster " in line:
                row = fields(line)
                deferred = [tuple(map(int, row[key].split("/"))) for key in ("deferred_opaque", "deferred_masked")]
                if (row["bound_atlas"] == "true" and row["irradiance_layout"] == "true"
                    and row["opaque_bins"] == row["ready_bins"]
                    and all(ready == total for ready, total in deferred)
                    and int(row["ready_bins"]) + sum(total for _, total in deferred) > 0
                    and row["deferred_irradiance_pipeline"] != "Some(false)"):
                    raster.add(row["generation"])
            elif "viewport_hdr id=" in line:
                count += 1
                row = fields(line)
                if (row.get("status") == "matched_opaque_depth"
                    and row.get("volume_identity") == "active_view_probe"
                    and row.get("probe_intensity") == f"Some({gain:.1f})"):
                    key = signature(row, "id frame eye generation probe atlas texture slot view_binding_array_group")
                    role = row["role"]
                    if role in pairs[key]:
                        raise ValueError(f"duplicate {role} in {key}")
                    pairs[key][role] = row

    matches = defaultdict(list)
    for (request, frame, _, generation, *_), pair in pairs.items():
        if generation not in published or generation not in raster or generation not in jobs:
            continue
        if set(pair) != {"receiver", "control"}:
            continue
        inside, outside = pair["receiver"], pair["control"]
        terrain = grass.get(signature(inside, "generation eye atlas texture"))
        if terrain is None:
            continue
        if outside["boundary_weight"] != "Some(0.0)":
            continue
        weight = re.fullmatch(r"Some\(([^)]+)\)", inside["boundary_weight"])
        if not weight or not 0 < float(weight.group(1)) <= 1:
            continue
        # Entity/texture IDs are process-local. Register the view, geometry,
        # interpolated position and traced field payload across processes.
        geometry = "pixel viewport_min size eye_position eye_rotation jitter exposure main prepass opaque_world boundary_weight"
        key = (jobs[generation], signature(inside, geometry), signature(outside, geometry), terrain)
        colors = tuple(
            struct.unpack("<4e", struct.pack("<4e", *json.loads(r["scene_linear_rgba"])))
            for r in (inside, outside)
        )
        matches[key].append(((request, frame, generation), colors))
    return matches, count


def compare(paths):
    arms = [samples(path, gain) for path, gain in zip(paths, (0, 1, 1, 0), strict=True)]
    common = set.intersection(*(set(rows) for rows, _ in arms))
    phases = []
    for key in sorted(common):
        runs = [rows[key] for rows, _ in arms]
        all_colors = [{colors for _, colors in run} for run in runs]
        a = all_colors[0] | all_colors[3]
        b = all_colors[1] | all_colors[2]
        repeatable = len(a) == len(b) == 1
        delta = None
        outside_equal = False
        positive = False
        if repeatable:
            (muted, control_a), = a
            (normal, control_b), = b
            delta = [light - dark for light, dark in zip(normal, muted)]
            outside_equal = control_a == control_b
            positive = min(delta[:3]) >= 0 and max(delta[:3]) > 0 and delta[3] == 0
        phases.append(dict(
            jitter=key[1][5],
            receiver_world=key[1][9],
            terrain_tile=key[3][4],
            positive=positive,
            repeatable=repeatable,
            outside_equal=outside_equal,
            delta_rgba=delta,
            requests=[[ref for ref, _ in run] for run in runs],
        ))
    passed = (len({p["jitter"] for p in phases}) >= 2 and
              all(p["positive"] and p["repeatable"] and p["outside_equal"] for p in phases))
    return dict(fixed_receiver_rgb_detected=passed, phases=phases,
                diagnostic_lines=[count for _, count in arms],
                qualifying_pairs=[sum(map(len, rows.values())) for rows, _ in arms])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", nargs=4, type=Path, metavar="LOG",
                        help="combined viewer logs in muted, normal, normal, muted order")
    result = compare(parser.parse_args().logs)
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["fixed_receiver_rgb_detected"] else 1)
