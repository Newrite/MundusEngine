"""Join Editor pixel and physical input receipts to GPU depth and authored witnesses."""

import argparse
from bisect import bisect_right
from collections import Counter
import csv
from datetime import datetime
import json
import math
from pathlib import Path
import re

from capture_editor_picking import HEIGHT, NEAR, VEGETATION_CATALOG, WIDTH, sha256, write_json
from native_record_authoring import inspect_objects
from summarize_presentmon import stats, summarize


def optional(line, field):
    match = re.search(rf'\b{field}=Some\(([^)]*)\)', line)
    return match.group(1) if match else None


def timestamp(line):
    value = datetime.fromisoformat(line.split(None, 1)[0])
    return round(value.timestamp() * 1_000_000_000)


def native_requests(log):
    submissions = {}
    resolutions = {}
    samples = {}
    for line in log.splitlines():
        if "viewport depth submitted" in line:
            request_id, x, y = map(int, re.search(
                r"request_id=(\d+).*pixel_x=(\d+) pixel_y=(\d+)", line,
            ).groups())
            ordinal = re.search(r"ordinal=(\d+)", line)
            submissions[request_id] = (timestamp(line), [x, y], int(ordinal[1]) if ordinal else None)
        elif "viewport placement sampled" in line:
            request_id = int(re.search(r"request_id=(\d+)", line)[1])
            samples[request_id] = {field: optional(line, field) for field in
                                   ("main_depth", "prepass_depth", "raw_tag")}
        elif "viewport depth resolved" in line:
            request_id = int(re.search(r"request_id=(\d+)", line)[1])
            record = {field: optional(line, field) for field in
                      ("placement", "sampled_depth", "placement_tag", "render_frame")}
            record["outcome"] = re.search(r'outcome="([^"]+)"', line)[1]
            record["resolved_ns"] = timestamp(line)
            elapsed = re.search(r"elapsed_us=(\d+)", line)
            record["elapsed_us"] = int(elapsed[1]) if elapsed else None
            if record["placement"] is not None:
                record["placement"] = json.loads(record["placement"])
            if record["sampled_depth"] is not None:
                record["sampled_depth"] = float(record["sampled_depth"])
            resolutions[request_id] = record
    for request_id, record in resolutions.items():
        record.update(samples.get(request_id, {}))
    return submissions.items(), resolutions


def authored_scene(run):
    argv = run["argv"]
    source = Path(argv[argv.index("--loose") + 1])
    world = json.loads((source / "world/portal-lab/index.json").read_bytes())
    space = next(s for s in world["spaces"] if s["id"] == world["spawn"]["space"])
    placements = json.loads((source / space["scene"]).read_bytes())["placements"]
    return source, world, placements


def match_pixel_requests(log, requests):
    submitted, resolved = native_requests(log)
    submitted = dict(submitted)
    prefix = "VIEWPORT_PICK_RECEIPT "
    receipts = [json.loads(line[len(prefix):]) for line in log.splitlines() if line.startswith(prefix)]
    if len(receipts) != len(requests):
        raise ValueError(f"expected {len(requests)} pixel requests, found {len(receipts)} receipts")
    rows = []
    for request, receipt in zip(requests, receipts, strict=True):
        request_id = receipt["request_id"]
        if (receipt["input"] != "programmatic_pixel" or receipt["command_id"] != request["command_id"]
                or receipt["pixel"] != list(request["pixel"])
                or request_id not in submitted or request_id not in resolved
                or submitted[request_id][1] != receipt["pixel"]
                or receipt["outcome"] != resolved[request_id]["outcome"]
                or receipt["placement"] != resolved[request_id]["placement"]):
            raise ValueError(f"pixel request {request} disagrees with GPU receipt {receipt}")
        result = resolved[request_id]
        for field, logged in (("render_frame", "render_frame"), ("gpu_tag", "raw_tag"),
                              ("placement_tag", "placement_tag")):
            value = result.get(logged)
            if receipt[field] != (int(value) if value is not None else None):
                raise ValueError(f"pixel request {request} disagrees with GPU {logged}: {receipt}")
        start, _, ordinal = submitted.pop(request_id)
        row = {**request, **receipt, **result, "ordinal": ordinal,
               "request_to_result_ms": (result["resolved_ns"] - start) / 1e6}
        rows.append(row)
    cancelled = set(map(int, re.findall(r"viewport depth cancelled request_id=(\d+)", log)))
    if unaccounted := submitted.keys() - cancelled:
        raise ValueError(f"pixel capture has unresolved GPU submissions {sorted(unaccounted)}")
    return rows


def match_clicks(run, log, placements):
    submissions, resolutions = native_requests(log)
    rows = [dict(click, outcome="no_request") for click in run["clicks"]]
    releases = [row["release_utc_ns"] for row in rows]
    for request_id, (start, pixel, ordinal) in submissions:
        index = bisect_right(releases, start + 5_000) - 1
        if index < 0 or rows[index]["pixel"] != pixel or "request_id" in rows[index]:
            raise ValueError(f"cannot match physical pixel {pixel} of request {request_id} to a single input")
        row = rows[index]
        row.update(request_id=request_id, outcome="unresolved", ordinal=ordinal)
        if result := resolutions.get(request_id):
            row.update(result)
            row["release_to_request_ms"] = (start - releases[index]) / 1e6
            row["release_to_result_ms"] = (row["resolved_ns"] - releases[index]) / 1e6
            row["request_to_result_ms"] = (row["resolved_ns"] - start) / 1e6
            if ordinal is not None and row["outcome"] == "accepted":
                row["placement"] = placements[ordinal]["id"]
    return rows


def verify_portal(directory, rows, baseline, log):
    from PIL import Image

    if not re.search(r"placement page attached .*batches=1 model_rows=2 .*pick-triangle", log):
        raise ValueError("missing two-row rendered batch witness")
    for row in rows:
        picked = row.get("placement")
        expected = row["placement_expected"]
        if baseline and row["case"] == "behind_bounds_only":
            expected = "pick-near"
        if picked != expected:
            raise ValueError(f"{row['case']}: picked {picked!r}, expected {expected!r}")
        depth = row.get("sampled_depth")
        if depth is None or not math.isclose(depth, row["depth"], abs_tol=2e-7):
            raise ValueError(f"{row['case']}: native depth {depth}, expected {row['depth']}")
        if not baseline:
            if not row["render_frame"] or row.get("main_depth") is None or row.get("prepass_depth") is None:
                raise ValueError(f"{row['case']}: incomplete native frame/depth evidence")
            same_depth = row["main_depth"] == row["prepass_depth"]
            if expected is not None:
                if not same_depth or not row["placement_tag"] or row["placement_tag"] != row.get("raw_tag"):
                    raise ValueError(f"{row['case']}: native ID/depth do not agree")
            elif same_depth or row["placement_tag"]:
                raise ValueError(f"{row['case']}: aperture compositing did not reject the source ID")
        if row["repeat"] == 0:
            with Image.open(directory / row.get("screenshot", f"{row['case']}.png")) as screenshot:
                if screenshot.size != (WIDTH, HEIGHT):
                    raise ValueError(f"{row['case']}: unexpected native capture size")
                row["screen_rgb"] = screenshot.getpixel(tuple(row["pixel"]))


def mesh_hit_depths(source, mesh, placement_pose, camera_pose, pixel):
    # Independent ray/triangle intersection of the authored mesh levels. Keeping
    # direction.z = -1 makes the ray parameter the axial depth used by reverse Z.
    import numpy as np

    def rotate(vector, q):
        axis = np.asarray(q[:3])
        t = 2 * np.cross(axis, vector)
        return vector + q[3] * t + np.cross(axis, t)

    focal = HEIGHT / (2 * math.tan(math.pi / 8))
    direction = np.array([(pixel[0] + 0.5 - WIDTH / 2) / focal,
                          (HEIGHT / 2 - pixel[1] - 0.5) / focal, -1.0])
    direction = rotate(direction, camera_pose["rotation"])
    q = placement_pose["rotation"]
    inverse = [-q[0], -q[1], -q[2], q[3]]
    origin = rotate(np.subtract(camera_pose["translation"], placement_pose["translation"]), inverse)
    direction = rotate(direction, inverse)
    stride = 8 + 4 * mesh.get("tangents", False)
    found = []
    with (source / mesh["key"]).open("rb") as payload:
        for level, lod in enumerate(mesh["lods"]):
            positions = np.fromfile(payload, dtype="<f4", count=lod["vertices"] * stride).reshape(-1, stride)[:, :3]
            triangles = np.fromfile(payload, dtype="<u4", count=lod["indices"]).reshape(-1, 3)
            a, b, c = np.transpose(positions[triangles].astype(np.float64), (1, 0, 2))
            e1, e2 = b - a, c - a
            p = np.cross(direction, e2)
            denominator = np.einsum("ij,ij->i", e1, p)
            valid = denominator > 1e-10
            if not np.any(valid):
                continue
            s = origin - a[valid]
            crossed = np.cross(s, e1[valid])
            denominator = denominator[valid]
            u = np.einsum("ij,ij->i", s, p[valid]) / denominator
            v = crossed @ direction / denominator
            z = np.einsum("ij,ij->i", e2[valid], crossed) / denominator
            hit = (u >= 0) & (v >= 0) & (u + v <= 1) & (z > 0)
            found.extend((level, depth) for depth in NEAR / z[hit])
    return found


def verify_coastal_geometry(rows, source, world, placements, viewer, effective=None):
    selected = {placements[row["placement"]]["base"] for row in rows
                if (row.get("placement") or "").startswith("tree-") and row.get("sampled_depth")}
    authored = inspect_objects(viewer, source, world, selected)
    meshes = {mesh["key"]: mesh for mesh in world["meshes"] if not mesh.get("skin")}
    variants = {}
    if effective:
        catalog = json.loads((effective / VEGETATION_CATALOG).read_bytes())
        variants = {base: group["product"]["mesh"] for group in catalog["groups"]
                    if group["product"] is not None for base in group["base_ids"]}
    checked = set()
    for row in rows:
        if row.get("placement") is None or not row.get("sampled_depth") or row["placement"] in checked:
            continue
        placement = placements[row["placement"]]
        if not placement["id"].startswith("tree-"):
            continue
        base = placement["base"]
        mesh = variants.get(base)
        mounted = effective if mesh is not None else source
        if mesh is None:
            geometry = authored[base]["geometry"]
            if geometry["kind"] != "mesh":
                raise ValueError(f"missing authored tree mesh binding: {authored[base]}")
            mesh = meshes[geometry["mesh"]]
        hits = mesh_hit_depths(mounted, mesh, placement["pose"], world["spawn"]["pose"], row["pixel"])
        if not hits:
            continue
        sampled = row["sampled_depth"]
        level, depth = min(hits, key=lambda hit: abs(hit[1] - sampled))
        # Source vertices and GPU world transforms have independent rounding.
        # A miss here stays visible in the report, including for manufactured LODs.
        if math.isclose(depth, sampled, rel_tol=0.00015):
            row["independent_authored_triangle"] = {
                "mesh": mesh["id"], "level": level, "depth": depth, "generated": mounted == effective,
                "axial_error_m": abs(NEAR / sampled - NEAR / depth),
            }
            checked.add(row["placement"])
    return len(checked)


def compare_coastal(baseline, candidate, rows, run):
    original = json.loads((baseline / "run.json").read_bytes())
    for field in ("config_sha256", "pack_index_sha256", "settle_seconds", "repeats"):
        if original.get(field) != run.get(field):
            raise ValueError(f"different Coastal capture setting {field}")
    previous = json.loads((baseline / "click-observations.json").read_bytes())
    matched = []
    for before, after in zip(previous, rows, strict=True):
        for field in ("case", "pixel", "repeat"):
            if before[field] != after[field]:
                raise ValueError(f"different Coastal input {field}")
        if "release_to_result_ms" in before and "release_to_result_ms" in after:
            matched.append((before, after))
    return {
        "baseline": str(baseline), "candidate": str(candidate),
        "matched_results": len(matched),
        "matched_results_same_nonempty_identity": sum(
            bool(before.get("placement")) and before["placement"] == after.get("placement")
            for before, after in matched
        ),
        "baseline_release_to_result_ms": stats([before["release_to_result_ms"] for before, _ in matched]),
        "candidate_release_to_result_ms": stats([after["release_to_result_ms"] for _, after in matched]),
        "candidate_minus_baseline_ms": stats([after["release_to_result_ms"] - before["release_to_result_ms"]
                                               for before, after in matched]),
    }


def resident_page_draws(log):
    fields = ("mesh_placements", "render_entities", "batches", "model_rows", "model_bytes")
    live = {}
    for line in log.splitlines():
        if "viewport depth submitted" in line:
            break
        if "placement page attached" in line:
            root = re.search(r"\broot=(\w+)", line)[1]
            live[root] = {field: int(re.search(rf"\b{field}=(\d+)", line)[1]) for field in fields}
        elif "placement page detached" in line:
            root = re.search(r"\broot=(\w+)", line)[1]
            live.pop(root, None)
    return {"draw_roots": len(live), **{field: sum(row[field] for row in live.values()) for field in fields}}


def check(directory, baseline, comparison=None):
    run = json.loads((directory / "run.json").read_bytes())
    if run["viewer_exit"] != 0:
        raise ValueError(f"nonzero viewer exit: {run['viewer_exit']}")
    report = {}
    inputs = run.get("pixel_requests", run.get("clicks", []))
    if inputs:
        for click in inputs:
            click["placement_expected"] = click.pop("placement", None)
        log = (directory / "viewer.log").read_text(encoding="utf-8")
        source, world, placements = authored_scene(run)
        rows = match_pixel_requests(log, inputs) if "pixel_requests" in run else match_clicks(run, log, placements)
        if inputs[0]["case"] == "overlap_front":
            verify_portal(directory, rows, baseline, log)
        else:
            selected = {row.get("placement") for row in rows}
            by_id = {p["id"]: p for p in placements if p["id"] in selected}
            report["accepted_tree_clicks"] = sum((r.get("placement") or "").startswith("tree-") for r in rows)
            if not run["settings"].get("MUNDUS_C3_RECEIVER_FIXTURE"):
                effective = directory / run["effective_meshes"] if run.get("effective_meshes") else None
                viewer = Path(run["argv"][0])
                if sha256(viewer) != run["binary_sha256"]:
                    raise ValueError("checked object lookup requires the captured viewer binary")
                report["independent_authored_tree_matches"] = verify_coastal_geometry(
                    rows, source, world, by_id, viewer, effective,
                )
            if comparison:
                if "pixel_requests" in run:
                    raise ValueError("physical click timings require an --interactive capture")
                report["matched_coastal"] = compare_coastal(comparison, directory, rows, run)
        if run["settings"].get("MUNDUS_PLACEMENT_PAGE_RECEIPTS"):
            report["resident_page_draws"] = resident_page_draws(log)
        report["outcomes"] = dict(Counter(row["outcome"] for row in rows))
        report["request_to_result_ms"] = stats([r["request_to_result_ms"] for r in rows if "request_to_result_ms" in r])
        report["release_to_request_ms"] = stats([r["release_to_request_ms"] for r in rows if "release_to_request_ms" in r])
        report["release_to_result_ms"] = stats([r["release_to_result_ms"] for r in rows if "release_to_result_ms" in r])
        report["engine_elapsed_ms"] = stats([r["elapsed_us"] / 1000 for r in rows if r.get("elapsed_us") is not None])
        observations = "pixel-observations.json" if "pixel_requests" in run else "click-observations.json"
        write_json(directory / observations, rows)
    if run.get("presentmon_idle"):
        path = directory / "idle/presentmon.csv"
        report["presentmon_idle"] = summarize(path, 120.0)
        with path.open(newline="", encoding="utf-8-sig") as stream:
            gpu = [float(row["msGPUActive"]) for row in csv.DictReader(stream)
                   if row["msGPUActive"] not in ("", "NA") and float(row["msGPUActive"]) > 0]
        report["presentmon_idle"]["gpu_active_ms"] = stats(gpu)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--baseline", action="store_true", help="require the reproduced Portal bounds false hit")
    parser.add_argument("--compare", type=Path, help="compare matching Coastal inputs with a reduced baseline")
    args = parser.parse_args()
    report = check(args.directory, args.baseline, args.compare)
    write_json(args.directory / "summary.json", report)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
