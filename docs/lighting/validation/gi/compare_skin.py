"""Verify a pinned skin fixture and reduce native ABBA captures."""

import argparse
from hashlib import file_digest
import json
import math
from pathlib import Path
from statistics import median

from compare_hdr import fields, signature
from compare_wall import ARMS, JOB, need, series, ulp16
from prepare_skin import BRANCH_DIGEST, PLACEMENTS, padded_actor, predict
from wall_geometry import CONFIG, SOURCE, diagnostic_viewer, geometry
from native_record_authoring import inspect_objects


VARIANTS = ("original", "clear", "crossing")
MODES = ("loose", "pack", "paged")
WORLD = Path("world/portal-lab")
BRANCH = WORLD / "meshes/wind-bent-branch.mesh"
SCENE = "placements products portals triangles terrain_triangles unknown_boxes"
TRACE = JOB + " region_unknown unknown_boxes tlas_instances blas_new blas_reused"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def digest(path):
    with path.open("rb") as f:
        return file_digest(f, "sha256").hexdigest()


def pin(root):
    manifest = read(root / "cooked-inputs.json")
    old_geometry = read(root / "geometry.json")
    need(digest(root / "geometry.json") == manifest["geometry"].lower(), "geometry receipt hash changed")
    need(old_geometry["branch_sha256"] == BRANCH_DIGEST, "unexpected actor product")
    hashes = {name: digest(root / name) for name in ("geometry.json", "cooked-inputs.json")}
    for layout in ("whole", "paged"):
        for stage in ("normal", "muted"):
            expected = read(CONFIG)
            receiver = expected["ray_irradiance"]["receiver"]
            if layout == "whole":
                del receiver["hdr_capture_phase_count"]
            receiver["hdr_mute_probe_rgb"] = stage == "muted"
            key = f"{layout}-{stage}.json"
            need(read(root / key) == expected, f"unexpected fixed-camera config {key}")
            hashes[key] = digest(root / key)
    arms = {(row["variant"], row["mode"]): row["indexes"] for row in manifest["arms"]}
    need(len(manifest["arms"]) == len(arms) == 9 and
         arms.keys() == {(v, m) for v in VARIANTS for m in MODES}, "unexpected cook receipts")
    oracle = {}
    for variant in VARIANTS:
        source = root / variant / "source"
        index, scene = (read(source / WORLD / f) for f in ("index.json", "wall.json"))
        envelope = None
        if variant in PLACEMENTS:
            accepted = inspect_objects(diagnostic_viewer(), source, index, ("animated-branch",))["animated-branch"]
            placement, mesh, base = scene["placements"].pop(), index["meshes"].pop(), index["record_bases"].pop()
            need(placement["id"] == placement["base"] == base["id"] == "animated-branch" and
                 accepted["geometry"] == {"kind": "mesh", "mesh": mesh["key"]} and
                 mesh["key"] == BRANCH.as_posix()
                 and mesh["skin"]["joint_count"] == 5 and placement["pose"]["translation"] == PLACEMENTS[variant]
                 and digest(source / BRANCH) == digest(root / variant / "loose" / BRANCH) == BRANCH_DIGEST,
                 f"{variant} actor input or cooked payload changed")
            envelope = padded_actor(mesh, placement["pose"])
            cooked_index = read(root / variant / "loose" / WORLD / "index.json")
            cooked_scene = read(root / variant / "loose" / WORLD / "wall.json")
            need(cooked_index["meshes"][-1] == mesh and cooked_scene["placements"][-1] == placement,
                 f"{variant} cooked actor descriptor or pose changed")
        need(index == read(SOURCE / "index.json") and scene == read(SOURCE / "wall.json"),
             f"{variant} changed the baseline wall records")
        receiver_mesh = index["meshes"][0]["key"]
        need(digest(source / receiver_mesh) == digest(root / variant / "loose" / receiver_mesh)
             == digest(SOURCE.parents[1] / receiver_mesh), f"{variant} receiver payload changed")
        bounds = index["spaces"][0]["bounds"]
        world = list(zip(bounds["min"], bounds["max"]))
        if envelope is not None:
            need(all(a <= lo < hi <= b for (a, b), (lo, hi) in zip(world, envelope)), "actor leaves room")
        regions = {"whole_room": world, "paged": geometry()["field"]}
        config = read(CONFIG)["ray_irradiance"]
        prediction = {name: predict(index, scene, config, world, region, envelope)
                      for name, region in regions.items()}
        need(all(math.isclose(value, old_geometry["variants"][variant][name][key], rel_tol=1e-8)
                 for name, record in prediction.items() for key, value in record.items()),
             f"{variant} frozen geometry and padded-envelope calculation differ")
        oracle[variant] = {"actor_bounds": envelope, **prediction}
        for mode in MODES:
            mount = root / variant / mode
            index_file = mount / (WORLD / "index.json" if mode == "loose" else "active.idx")
            entry, = arms[(variant, mode)]
            need(digest(index_file) == entry["Hash"].lower(), f"{variant}/{mode} cook index changed")
        for directory in ("source", *MODES):
            for path in (root / variant / directory).rglob("*"):
                if path.is_file() and path.suffix != ".lock" and ".cook-cache" not in path.parts:
                    hashes[path.relative_to(root).as_posix()] = digest(path)
    return {"cooker": manifest["cooker"], "input_sha256": hashes, "prediction": oracle}


def receipt(path, variant, mode, rays, posed=False, gate="spawn capture receipt "):
    sources, jobs, published, bound, skin = [], [], set(), set(), []
    captured = False
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        data = fields(line)
        if "ray_irradiance source " in line:
            sources.append(data)
        elif "ray_irradiance gpu " in line:
            need(sources, f"{path}: missing assembly record")
            jobs.append((data, sources[-1]))
        elif "ray_irradiance publish " in line:
            published.add(data["generation"])
        elif "ray_irradiance withdraw " in line:
            published.discard(data["generation"])
        elif "ray_irradiance raster " in line:
            if (data["bound_atlas"] == data["irradiance_layout"] == "true" and
                data["deferred_irradiance_pipeline"] == "Some(true)" and
                data["opaque_bins"] == data["ready_bins"]):
                opaque, compiled = map(int, data["deferred_opaque"].split("/"))
                if opaque == compiled > 0:
                    bound.add(data["generation"])
            else:
                bound.discard(data["generation"])
        elif "skin_gpu_ready " in line and data["space"] == "wall":
            skin.append(int(data["pose_reserved_bytes"]))
        elif gate in line:
            captured = True
            break
    matches = [(job, source) for job, source in jobs if job["generation"] in published & bound]
    need(captured and len(matches) == 1, f"{path}: expected one captured, current traced and raster-bound generation")
    job, source = matches[0]
    has_actor = variant != "original"
    boxes = int(has_actor and not posed)
    instances = (3 if mode == "paged" else 4) + int(posed)
    products = 3 + int(posed)
    triangles = 36 + 160 * int(posed)
    need(source["space"] == job["space"] == "wall" and
         tuple(map(int, signature(source, SCENE))) == (instances + boxes, products, 0, triangles, 0, boxes) and
         int(job["tlas_instances"]) == instances and int(job["blas_new"]) + int(job["blas_reused"]) == products and
         int(job["unknown_boxes"]) == boxes and int(job["primary_rays"]) == rays and
         int(job["terrain_hits"]) == int(job["grass_boxes"]) == 0 and float(job["trace_us"]) > 0 and
         all(int(job[k]) > 0 for k in ("rigid_known", "rigid_lit", "lit_lobes", "covered_lobes")),
         f"{path}: incorrect actor box, opaque triangle inventory, or GPU coverage")
    uncertain = int(job["region_unknown"])
    need((boxes or uncertain == 0) and (variant != "crossing" or posed or uncertain > 0),
         f"{path}: wrong region uncertainty")
    if mode != "paged":
        need(bool(skin) == has_actor and all(n > 0 for n in skin), f"{path}: wrong raster skin residency")
    return job, source, skin


def display_sample(path, pixels, extent):
    from PIL import Image

    with Image.open(path) as image:
        need(image.size == tuple(extent) and image.mode in ("RGB", "RGBA"), f"{path}: wrong image geometry")
        x, y = pixels[0]
        roi = list(image.crop((x - 3, y - 3, x + 4, y + 4)).convert("RGB").getdata())
    return tuple(median(channel) for channel in zip(*roi))


def compare(inputs, captures):
    proof = pin(inputs)
    need(read(captures / "pinned-inputs.json") == proof, "fixture changed during capture")
    physical = geometry()
    report = {}
    for mode in MODES:
        report[mode] = {}
        for variant in VARIANTS:
            run = captures / variant / mode
            receipts = [receipt(run / f"{arm}.log", variant, mode, physical["primary_rays"]) for arm in ARMS]
            states = {(signature(job, TRACE), signature(source, SCENE)) for job, source, _ in receipts}
            need(len(states) == 1, f"{variant}/{mode}: ABBA ray jobs differ")
            job, source, skin = receipts[0]
            result = {"assembly": dict(zip(SCENE.split(), signature(source, SCENE))),
                      "job": dict(zip(TRACE.split(), signature(job, TRACE))), "skin_bytes": skin,
                      "generations": [job["generation"] for job, _, _ in receipts]}
            if mode == "paged":
                expected = proof["prediction"][variant][mode]["donor_plus_z"]
                rows = []
                for key, (receiver, control, delta) in sorted(series(run, physical, int(variant != "original")).items()):
                    for actual, baseline, incident in zip(delta, receiver[0], receiver[4]):
                        need(actual > max(.002, .01 * baseline, 8 * ulp16(baseline)) and
                             math.isclose(incident, expected, rel_tol=.25),
                             f"{variant}/{mode}: observed HDR or incident transfer differs from prediction")
                    rows.append({"jitter": key[0][5], "muted_hdr": receiver[0], "hdr_delta": delta,
                                 "control_hdr": control[0], "directional_rgba": receiver[4],
                                 "predicted_donor_plus_z": expected})
                result["phases"] = rows
            else:
                a, b, bb, aa = [display_sample(run / f"{arm}.png", physical["pixels"], physical["resolution"]) for arm in ARMS]
                need(max(abs(x-y) for one, two in ((a, aa), (b, bb)) for x, y in zip(one, two)) <= 1,
                     f"{variant}/{mode}: receiver display RGB repeats differ")
                delta = [[y-x for x, y in zip(muted, normal)] for muted, normal in ((a, b), (aa, bb))]
                need(min(min(row) for row in delta) >= 2, f"{variant}/{mode}: no positive display RGB transfer")
                result["display_rgb"] = dict(zip(ARMS, (a, b, bb, aa)))
                result["display_delta"] = delta
            report[mode][variant] = result
        if mode != "paged":
            original, clear, crossing = (report[mode][v]["display_delta"] for v in VARIANTS)
            need(all(abs(a-b) <= 2 and 0 < c < .75*b for ar, br, cr in zip(original, clear, crossing)
                     for a, b, c in zip(ar, br, cr)), f"{mode}: clear transfer or crossing residual differs")
    for variant in VARIANTS:
        loose, pack = (report[mode][variant] for mode in ("loose", "pack"))
        need(loose["job"] == pack["job"] and loose["assembly"] == pack["assembly"] and
             all(abs(x-y) <= 1 for a, b in zip(loose["display_delta"], pack["display_delta"]) for x, y in zip(a, b)),
             f"{variant}: packed and loose whole-room controls disagree")
    return {"skinned_coverage": True, "prediction": proof["prediction"], "observed": report}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    parser.add_argument("captures", type=Path, nargs="?", help="omit to pin cooked inputs before capture")
    args = parser.parse_args()
    try:
        print(json.dumps(compare(args.inputs, args.captures) if args.captures else pin(args.inputs), indent=2))
    except (KeyError, OSError, ValueError) as error:
        print(json.dumps({"skinned_coverage": False, "reason": str(error)}, indent=2))
        raise SystemExit(1)
