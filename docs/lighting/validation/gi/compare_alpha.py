"""Join the native mask's physical texture, ray coverage, and linear-HDR receipts."""
import argparse
from hashlib import file_digest
import json
import math
from pathlib import Path

from compare_hdr import fields, signature
from compare_wall import ARMS, geometry, need, series, ulp16
from prepare_alpha import BASE_RGB, CUTOFF, SHIFT, TEX_RGB, TRIANGLES, UVS, VARIANTS
from wall_geometry import linear


MODES = (*VARIANTS, "coarse")
PHYSICAL = "texture view sampler"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def pin(root):
    selected = [root / name for name in ("normal.json", "muted.json", "prediction.json")]
    for v in VARIANTS:
        selected += sorted((root / v / "source").rglob("*"))
        selected += sorted((root / v / "pack").glob("*.raw"))
        selected += [root / v / "pack" / "active.idx"]
    hashes = {}
    for path in selected:
        if path.is_file():
            with path.open("rb") as file:
                hashes[path.relative_to(root).as_posix()] = file_digest(file, "sha256").hexdigest()
        else:
            need(path.is_dir(), f"missing pinned file {path}")
    predicted = read(root / "prediction.json")
    for v in VARIANTS:
        texture_key = f"{v}/source/world/portal-lab/textures/alpha-control.rgba8"
        need(hashes[texture_key] == predicted[v]["texture_sha256"], f"{v}: texture bytes changed")
    return hashes


def receipt(path, mode):
    current, bindings, jobs, published, probes, candidates, hits = None, {}, {}, set(), {}, {}, {}
    bound = set()
    tail_fallbacks = []
    captures = False
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        f = fields(line)
        gen = f.get("generation")
        if "ray_irradiance albedo_raster withdrawn" in line:
            current = None
        elif "ray_irradiance albedo_raster material=" in line:
            current = f
        elif "ray_irradiance albedo_tail_fallback " in line:
            tail_fallbacks.append(f)
        elif "ray_irradiance albedo_probe " in line:
            probes[gen] = f
            bindings[gen] = current
        elif "ray_irradiance source " in line:
            source = f
        elif "ray_irradiance gpu " in line:
            jobs[gen] = (f, source)
        elif "ray_irradiance alpha_candidates " in line:
            candidates[gen] = f
        elif "ray_irradiance albedo_hit " in line:
            hits[gen] = f
        elif "ray_irradiance publish " in line:
            published.add(gen)
        elif "ray_irradiance withdraw " in line or "ray_irradiance reject_raster_binding " in line:
            published.discard(gen)
        elif "ray_irradiance raster " in line:
            opaque, compiled = map(int, f["deferred_opaque"].split("/"))
            if (f["bound_atlas"] == f["irradiance_layout"] == "true" and opaque == compiled > 0
                and f["deferred_irradiance_pipeline"] == "Some(true)" and f["opaque_bins"] == f["ready_bins"]):
                bound.add(gen)
            else:
                bound.discard(gen)
        elif "spawn capture receipt " in line:
            captures = True
            break
    ready = published & bound & jobs.keys()
    need(captures and len(ready) == 1, f"{path}: missing captured live GI raster generation")
    gen, = ready
    job, source = jobs[gen]
    negative = mode in ("coarse", "batched")
    boxes = 2 if mode == "batched" else int(negative)
    products = 3 if negative else 4
    triangles = 36 if negative else 38
    need(tuple(map(int, signature(source, "products triangles unknown_boxes"))) == (products, triangles, boxes)
         and int(job["unknown_boxes"]) == boxes and int(job["primary_rays"]) == 32768
         and int(job["tlas_instances"]) == products and float(job["trace_us"]) > 0,
         f"{path}: wrong source assembly or trace")
    result = {"generation": gen, "source": source, "job": job}
    if negative:
        need(gen not in probes and gen not in candidates and gen not in hits and int(job["region_unknown"]) > 0,
             f"{path}: uncertified material reached texture traversal")
        if mode == "coarse":
            need(tail_fallbacks and all(int(tail["source_mip"]) > 0 for tail in tail_fallbacks),
                 f"{path}: no current physical coarse-tail witness")
            result["tail_fallbacks"] = tail_fallbacks
        return result

    binding, probe, hit = bindings.get(gen), probes.get(gen), hits.get(gen)
    need(binding and probe and hit and binding == current and binding["source_mip"] == hit["source_mip"] == "0"
         and signature(binding, PHYSICAL) == signature(probe, PHYSICAL) and hit["texture"] == binding["texture"]
         and probe["corner_bytes"] == "144" and probe["duplicate_texture_bytes"] == "0",
         f"{path}: missing current full-resolution raster texture, UV, or physical binding proof")
    samples, lit = map(int, signature(hit, "sampled lit"))
    if mode in ("opaque", "covered"):
        need(samples >= lit > 0, f"{path}: no lit selected material")
        tri = int(hit["first_lit_triangle"])
        need(0 <= tri < len(TRIANGLES), f"{path}: invalid selected triangle")
        x, y = json.loads(hit["bary"])
        uv = [sum(w*UVS[i][axis] for w, i in zip((1-x-y, x, y), TRIANGLES[tri])) for axis in (0,1)]
        observed_uv = json.loads(hit["uv"])
        reflectance = [linear(v)*linear(c/255) for v, c in zip(BASE_RGB, TEX_RGB)]
        expected = [v * float(hit["cosine"]) * 24000 / math.pi for v in reflectance]
        need(all(abs(a-b) < 1e-5 for a,b in zip(uv, observed_uv))
             and all(math.isclose(a,b,rel_tol=.015) for a,b in zip(reflectance,json.loads(hit["albedo"])))
             and all(math.isclose(a,b,rel_tol=.015) for a,b in zip(expected,json.loads(hit["incident"]))),
             f"{path}: selected triangle UV or authored sRGB diffuse differs")
    else:
        need(samples == lit == 0, f"{path}: a hole or ambiguous hit donated material")
    if mode == "opaque":
        need(gen not in candidates, f"{path}: opaque geometry entered alpha candidate traversal")
    else:
        alpha = candidates[gen]
        need(alpha["mip"] == "0" and alpha["texture"] == binding["texture"] and float(alpha["cutoff"]) == CUTOFF,
             f"{path}: alpha counters came from a different texture or cutoff")
        holes, covered, mixed, side = map(int, signature(alpha, "holes confirmed mip_unknown side_unknown"))
        valid = ((covered > 0 and holes == mixed == 0) if mode == "covered" else
                 (holes > 0 and covered == mixed == side == 0) if mode == "holes" else
                 (mixed > 0 and holes == covered == side == 0))
        need(valid, f"{path}: wrong alpha coverage classes")
        result["alpha_candidates"] = alpha
    return {**result, "binding": binding, "selected_hit": hit}


def compare(inputs, output):
    need(read(output / "pinned-inputs.json") == pin(inputs), "fixture changed during native capture")
    predicted = read(inputs / "prediction.json")
    physical = geometry()
    for point in ("camera", "receiver", "control"):
        physical[point][2] += SHIFT
    physical["field"][2] = tuple(v+SHIFT for v in physical["field"][2])
    report = {}
    for mode in MODES:
        root = output / mode
        negative = mode in ("batched", "coarse")
        capture = [receipt(root/f"{arm}.log", mode) for arm in ARMS]
        gathered = series(root, physical, unknown_boxes=2 if mode == "batched" else int(negative),
                          generations=[a["generation"] for a in capture])
        rows = []
        for key,(receiver, control, delta) in sorted(gathered.items()):
            if negative or mode == "ambiguous":
                need(all(abs(d) <= max(.001, 3*ulp16(b)) for d,b in zip(delta, receiver[0])),
                     f"{mode}: uncertified surface leaked centre colour")
            else:
                dominant = int(mode == "holes")
                need(delta[dominant] > max(.002, .01*receiver[0][dominant], 8*ulp16(receiver[0][dominant])),
                     f"{mode}: no useful centre light")
            if not negative:
                expected = predicted[mode]
                need(all(abs(o-p) <= max(1.5,.25*p) for o,p in zip(receiver[4],expected["incident_rgb"]))
                     and abs(receiver[4][3]-expected["coverage"]) <= .03, f"{mode}: colour or signed-lobe alpha disagrees with independent rays")
            rows.append({"jitter": key[0][5], "delta_hdr": delta, "directional_rgba": receiver[4],
                         "muted_hdr": receiver[0], "outside_hdr": control[0]})
        report[mode] = {"captures": capture, "phases": rows}
    for opaque, covered in zip(report["opaque"]["phases"], report["covered"]["phases"]):
        need(opaque["jitter"] == covered["jitter"] and all(abs(a-b) <= max(.001,.10*abs(a))
             for a,b in zip(opaque["delta_hdr"],covered["delta_hdr"])), "fully covered mask changed opaque transfer")
    return {"alpha_coverage": True, "predicted": predicted, "observed": report}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    parser.add_argument("capture", type=Path, nargs="?")
    args = parser.parse_args()
    try:
        print(json.dumps(compare(args.inputs, args.capture) if args.capture else pin(args.inputs), indent=2))
    except (KeyError, OSError, ValueError) as error:
        print(json.dumps({"alpha_coverage": False, "reason": str(error)}, indent=2))
        raise SystemExit(1)
