"""Join editor mutations, production ray jobs and registered pre-DLAA pixels."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
from compare_hdr import fields, signature
from compare_wall import VIEW, need, ulp16, vector
from wall_geometry import geometry

STAGES = ("Baseline","Moved","Undone","Redone","Reopened")
JOB = "space primary_rays hits known unknown sun_visible sun_occluded covered_lobes lit_lobes max_radiance rigid_hits rigid_known rigid_lit boundary_unknown"


def read(path,gain,expected):
    jobs, sources, captures, pairs = {}, {}, {}, defaultdict(dict)
    published, ready, withdrawn = set(), set(), set()
    saw_save = saw_reopen = False
    for line in path.read_text(encoding="utf-8",errors="replace").splitlines():
        f=fields(line)
        g=f.get("generation")
        if "ray_irradiance editor_source " in line:
            sources[f["source_generation"]] = f
        elif "ray_irradiance gpu " in line and f["space"]=="wall":
            need(f["primary_rays"]==str(expected["primary_rays"]) and float(f["trace_us"])>0
                 and all(f[k]=="0" for k in ("terrain_hits","unknown_boxes","grass_boxes"))
                 and all(int(f[k])>0 for k in ("rigid_known","sun_visible","sun_occluded","covered_lobes")),
                 f"{path}: uncertified job {g}")
            jobs[g]=f
        elif "ray_irradiance withdraw " in line:
            withdrawn.add(g)
        elif "ray_irradiance publish " in line:
            need(g not in withdrawn, f"{path}: stale field republished {g}")
            published.add(g)
        elif "ray_irradiance raster " in line and f["space"]=="wall":
            need(g not in withdrawn, f"{path}: stale field acknowledged {g}")
            if f["bound_atlas"]==f["irradiance_layout"]=="true" and int(f["ready_bins"])>0 and f["opaque_bins"]==f["ready_bins"]:
                ready.add(g)
        elif "viewport_hdr id=" in line and f.get("volume_identity")=="active_view_probe" and f["status"]=="matched_opaque_depth":
            key=(g,f["id"],f["frame"])
            need(f["probe_intensity"]==f"Some({gain:.1f})" and f["role"] not in pairs[key], "wrong gain or duplicate sample")
            pairs[key][f["role"]]=f
        elif "ray_editor saved " in line:
            saw_save=True
        elif "ray_editor reopened " in line:
            need(saw_save and int(f["packed_entries"])>0 and g is None, "reopen before packed save")
            saw_reopen=True
        elif "ray_editor sample " in line:
            stage=f["stage"]
            need(stage not in captures and g in jobs and g in published and g in ready and g not in withdrawn, "unowned sample")
            need(stage!="Reopened" or saw_reopen, "absent packed replay")
            src=sources[f["source_generation"]]
            need(src["root"]==f["root"] and src["scene_revision"]==f["editor_revision"] and src["terrain"]=="None"
                 and f["room_revision"]==jobs[g]["room_revision"], "source is not the current disjoint-terrain room")
            need(json.loads(f["field_min"]) == [v[0] for v in expected["field"]]
                 and json.loads(f["field_max"]) == [v[1] for v in expected["field"]], "wrong regional field")
            prior=list(captures.values())
            if prior:
                prev=prior[-1]
                need(prev["generation"] in withdrawn and int(g)>int(prev["generation"])
                     and int(f["source_generation"])>int(prev["source_generation"]), "inherited stale generation")
                need((f["root"]!=prev["root"])==(stage=="Reopened"), "wrong room instance across edit or reopen")
            need(json.loads(f["donor"])==([25.25,4,8.5] if stage in ("Baseline","Undone") else [6,4,8.5]), "wrong donor pose")
            captures[stage]=f

    need(tuple(captures)==STAGES,f"{path}: incomplete sequence {list(captures)}")
    result={}
    for stage,receipt in captures.items():
        g=receipt["generation"]
        phases={}
        for (generation,_,_),roles in pairs.items():
            if generation!=g or set(roles)!={"receiver","control"}: continue
            r,o=roles["receiver"],roles["control"]
            need(signature(r,"eye probe atlas texture slot view_binding_array_group")==signature(o,"eye probe atlas texture slot view_binding_array_group"),
                 "pixel pair belongs to different views")
            for i,row in enumerate((r,o)):
                xy=expected["pixels"][i]
                need(row["pixel"]==f"UVec2({xy[0]}, {xy[1]})" and row["size"]=="UVec2(1280, 720)" and row["viewport_min"]=="UVec2(0, 0)", "viewport changed")
                need(vector(row["eye_position"])==expected["camera"] and row["eye_rotation"]=="Quat(0.0, 0.0, 0.0, 1.0)"
                     and math.isclose(float(row["exposure"]),expected["exposure"],rel_tol=1e-5)
                     and math.dist(vector(row["opaque_world"]),expected[row["role"]])<.025,"wrong visible surface")
                need(row["main"]==row["prepass"] and float(row["boundary_weight"][5:-1])==(1.-i), "wrong opaque depth or field weight")
            key=(signature(r,VIEW),signature(o,VIEW))
            value=tuple(tuple(json.loads(row["scene_linear_rgba"])) for row in (r,o))
            need(key not in phases or phases[key]==value, "divergent repeats within generation")
            phases[key]=value
        need(len(phases)==8 and len({k[0][5] for k in phases})==8,f"{path}: {stage} received {len(phases)} phases")
        result[stage]=(signature(jobs[g],JOB), phases)
    need(result["Baseline"]==result["Undone"] and result["Moved"]==result["Redone"]==result["Reopened"], "undo or packed reopen changed the ray job or registered pixels")
    need(result["Baseline"][0]!=result["Moved"][0], "moving the donor did not change ray intersections")
    return result


def compare(directory):
    expected=geometry()
    a,b,bb,aa=[read(directory/(arm+".log"),gain,expected) for arm,gain in zip(("a1","b1","b2","a2"),(0,1,1,0))]
    need(a==aa and b==bb,"ABBA repeats differ")
    deltas={}
    for stage in STAGES:
        job,muted=a[stage]
        other,normal=b[stage]
        need(job==other and muted.keys()==normal.keys()==a["Baseline"][1].keys(),"gain changed ray workload or viewport")
        deltas[stage]={}
        for phase,(rgb,outside) in muted.items():
            lit,control=normal[phase]
            need(outside==control==a["Baseline"][1][phase][1] and rgb[3]==lit[3], "outside control or alpha changed")
            delta=[v-u for u,v in zip(rgb[:3],lit[:3])]
            if stage in ("Baseline","Undone"):
                need(all(v>max(.002,.01*u,8*ulp16(u)) for v,u in zip(delta,rgb)), "white donor below optical threshold")
            else:
                need(all(abs(v)<=.25*base for v,base in zip(delta,deltas["Baseline"][phase])), "moved donor retained excess energy")
            deltas[stage][phase]=delta
    return {"editor_wall_transfer":True,"phases":8,
            "hdr_delta_range":{stage:[min(min(rgb) for rgb in values.values()),max(max(rgb) for rgb in values.values())] for stage,values in deltas.items()}}


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path)
    try:
        report=compare(parser.parse_args().directory)
    except (ValueError,KeyError,OSError) as error:
        report={"editor_wall_transfer":False,"reason":str(error)}
    print(json.dumps(report,indent=2))
    raise SystemExit(0 if report["editor_wall_transfer"] else 1)
