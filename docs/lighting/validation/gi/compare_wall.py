"""Reduce two independent, predeclared muted/normal ABBA series for the wall fixture."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re
import struct

from compare_hdr import fields, signature
from wall_geometry import geometry

ARMS = ("a1", "b1", "b2", "a2")
JOB = ("space room_revision crossing primary_rays hits known unknown sun_visible sun_occluded "
       "covered_lobes lit_lobes max_radiance rigid_hits rigid_known rigid_lit boundary_unknown")
VIEW = "pixel viewport_min size eye_position eye_rotation jitter exposure main prepass opaque_world boundary_weight"


def need(condition, message):
    if not condition:
        raise ValueError(message)


def vector(s):
    return [float(v) for v in re.search(r"Vec3\(([^)]+)\)", s)[1].split(",")]


def ulp16(x):
    u, = struct.unpack("<H", struct.pack("<e", x))
    y, = struct.unpack("<e", struct.pack("<H", u + 1))
    return y-x


def samples(path, gain, expected, generation=None, accepted=None, unknown_boxes=0):
    jobs, published, ready, hdr, probe = {}, set(), set(), {}, {}
    fields_seen = set()
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        f = fields(line)
        if generation is not None and "generation" in f and f["generation"] != generation:
            continue
        if "ray_irradiance receiver_region " in line:
            fields_seen.add((tuple(json.loads(f["field_min"])), tuple(json.loads(f["field_max"]))))
        elif "ray_irradiance gpu " in line and (
            f["space"] == "wall" and f["unknown_boxes"] == str(unknown_boxes)
            and f["grass_boxes"] == f["terrain_hits"] == "0"
            and min(int(f[k]) for k in ("rigid_known", "sun_visible", "sun_occluded", "covered_lobes")) > 0
            and int(f["primary_rays"]) == expected["primary_rays"] and float(f["trace_us"]) > 0
        ):
            jobs[f["generation"]] = signature(f, JOB)
        elif "ray_irradiance publish " in line:
            published.add(f["generation"])
        elif "ray_irradiance raster " in line:
            opaque, compiled = map(int, f["deferred_opaque"].split("/"))
            if (f["bound_atlas"] == f["irradiance_layout"] == "true"
                    and f["deferred_irradiance_pipeline"] == "Some(true)" and opaque == compiled > 0
                    and f["opaque_bins"] == f["ready_bins"]):
                ready.add(f["generation"])
        elif "viewport_hdr id=" in line and f.get("volume_identity") == "active_view_probe" and f["status"] == "matched_opaque_depth":
            if f["probe_intensity"] == f"Some({gain:.1f})":
                key = signature(f, "id frame role")
                need(key not in hdr, f"duplicate HDR record {key}")
                hdr[key] = f
        elif "viewport_hdr_probe id=" in line:
            key = signature(f, "id frame role")
            need(key not in probe, f"duplicate deferred probe record {key}")
            probe[key] = f

    need(fields_seen == {(tuple(a for a,b in expected["field"]), tuple(b for a,b in expected["field"]))}, f"{path}: unexpected field(s) {fields_seen}")
    phases = defaultdict(set)
    for (request, frame, role), inside in hdr.items():
        if role != "receiver" or inside["generation"] not in (jobs.keys() & published & ready):
            continue
        keys = [(request,frame,r) for r in ("receiver","control")]
        if not all(k in hdr and k in probe for k in keys):
            continue
        outside = hdr[keys[1]]
        need(signature(inside,"generation eye probe atlas texture slot view_binding_array_group") ==
             signature(outside,"generation eye probe atlas texture slot view_binding_array_group"), "mixed output pair")
        rows, inspection = [hdr[k] for k in keys], [probe[k] for k in keys]
        if not all(p["pass_id"] == "1" and float(p["gain"]) == gain for p in inspection):
            continue
        results = []
        for i, (row, p) in enumerate(zip(rows, inspection)):
            def uvec(values):
                return f"UVec2({values[0]}, {values[1]})"
            need(row["pixel"] == uvec(expected["pixels"][i]) and row["size"] == uvec(expected["resolution"])
                 and row["viewport_min"] == "UVec2(0, 0)", "different viewport or predeclared pixel")
            need(vector(row["eye_position"]) == expected["camera"] and row["eye_rotation"] == "Quat(0.0, 0.0, 0.0, 1.0)"
                 and math.isclose(float(row["exposure"]),expected["exposure"],rel_tol=1e-5), "different pose or exposure")
            n = json.loads(p["normal"])
            rgb = tuple(json.loads(row["scene_linear_rgba"]))
            g = json.loads(p["gbuffer"])
            lobes = json.loads(p["lobes"])
            need(all(math.isfinite(x) for x in (*n,*rgb,*(x for l in lobes for x in l))), "nonfinite sample")
            need(sum((a-b)**2 for a,b in zip(n[:3],(0,0,1))) < 1e-5, "wrong receiver face")
            weight = float(row["boundary_weight"][5:-1])
            need(abs(n[3]-weight) < 1e-4 and (weight > .05 if i == 0 else weight == 0), "field weight mismatch")
            need(math.dist(vector(row["opaque_world"]),expected[("receiver","control")[i]]) < .025, "different sampled surface")
            need(all(0 <= l[3] <= 1 for l in lobes), "uncertified or retired atlas")
            base = [((g[0] >> (8*c) & 255)/255)**2.2 for c in range(3)]
            metallic = (g[2] >> 8 & 255)/255
            ao = (g[2] >> 16 & 255)/255
            need(all(.35 < c < .41 for c in base) and metallic == 0 and ao == 1, "wrong deferred receiver material")
            incident = tuple(sum(n[k]**2*lobes[k][c] for k in range(3)) for c in range(4))
            predicted = tuple(incident[c]*base[c]*(1-metallic)*ao*weight*float(row["exposure"]) for c in range(3))
            results.append((rgb, tuple(g),tuple(n), tuple(tuple(l) for l in lobes),incident,predicted))
        phase = (signature(inside, VIEW),signature(outside, VIEW))
        if accepted is not None:
            accepted[(request,frame)] = phase
        phases[phase].add((jobs[inside["generation"]],*results))
    need(len(phases) == 8 and len({key[0][5] for key in phases}) == 8,
         f"{path}: expected eight registered phases, got {len(phases)}; "
         f"ray generations={sorted(jobs)}, published={sorted(published)}, "
         f"deferred raster ready={sorted(ready)}, matched HDR rows={len(hdr)}, "
         f"probe rows={len(probe)}, lighting pass IDs={sorted({p['pass_id'] for p in probe.values()})}")
    need(all(len(s) == 1 for s in phases.values()), f"{path}: divergent repeats in one capture")
    return {k: next(iter(s)) for k,s in phases.items()}


def series(directory, physical, unknown_boxes=0, generations=None):
    a,b,bb,aa = [samples(directory/f"{arm}.log", gain, physical, generation=generation, unknown_boxes=unknown_boxes)
                 for arm, gain, generation in zip(ARMS, (0,1,1,0), generations or (None,)*4)]
    need(a == aa and b == bb and a.keys()==b.keys(), f"{directory}: repeats or registered phases differ")
    result = {}
    for key,(job,r,o) in a.items():
        job_b,s,t = b[key]
        need(job_b == job and r[1:]==s[1:] and o==t, "muting changed ray inputs, atlas, outside color or raster material")
        observed = tuple(v-u for u,v in zip(r[0][:3],s[0][:3]))
        need(r[0][3] == s[0][3], "receiver alpha changed")
        for value,predicted,baseline in zip(observed,r[5],r[0]):
            need(abs(value-predicted) <= max(3*ulp16(baseline), .1*abs(predicted)), "scene delta disagrees with sampled deferred term")
        result[key] = (r,o,observed)
    return result


def compare(root):
    physical=geometry()
    white,black = (series(root/d,physical) for d in ("white","black"))
    need(white.keys()==black.keys(), "donor variants have different phases or geometry")
    rows=[]
    for key,(w,out,dw) in sorted(white.items()):
        b,out_b,db = black[key]
        # A material edit changes donor radiance. Receiver material, fallback coverage,
        # the muted receiver and the outside result have to agree across both variants.
        need(w[:3]==b[:3] and w[4][3]==b[4][3] and out[:3]==out_b[:3], "donor edit changed muted baseline or receiver ownership")
        transfer = [w[4][c]-b[4][c] for c in range(3)]
        for c in range(3):
            baseline = w[0][c]
            need(dw[c] > max(.002, .01*baseline, 8*ulp16(baseline)), "white donor below minimum practical HDR change")
            need(abs(db[c]) <= .25*dw[c], "black wall retained more than one quarter of the change")
            need(abs(transfer[c]-physical["predicted_plus_z_white_minus_black"]) <= .25*physical["predicted_plus_z_white_minus_black"], "directional transfer disagrees with analytic wall geometry")
        rows.append(dict(jitter=key[0][5],world=key[0][9],white_hdr_delta=dw,black_hdr_delta=db,
                         white_sample_rgba=w[4],black_sample_rgba=b[4],white_predicted_hdr=w[5],black_predicted_hdr=b[5]))
    return dict(wall_donor_transfer=True,geometry=physical,phases=rows)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output",type=Path)
    args=parser.parse_args()
    try:
        report=compare(args.output)
    except (ValueError,KeyError,OSError) as error:
        report=dict(wall_donor_transfer=False,reason=str(error))
    print(json.dumps(report,indent=2))
    raise SystemExit(0 if report["wall_donor_transfer"] else 1)
