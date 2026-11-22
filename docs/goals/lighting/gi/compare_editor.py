"""Join editor mutations, production ray jobs and registered pre-DLAA pixels."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
from compare_hdr import fields, signature
from compare_wall import VIEW, need, ulp16, vector
from wall_geometry import geometry, linear

STAGES = ("Baseline","Moved","Undone","Redone","Reopened")
JOB = "space primary_rays hits known unknown sun_visible sun_occluded covered_lobes lit_lobes max_radiance rigid_hits rigid_known rigid_lit boundary_unknown"


def read(path,gain,expected,cut=False):
    reference = expected
    turned = geometry(True) if cut else None
    stages = (*STAGES[:-1],"Turned","Reopened") if cut else STAGES
    changes, audits, times, recovery = {}, defaultdict(list), {}, {}
    jobs, sources, captures, pairs = {}, {}, {}, defaultdict(dict)
    published, ready, withdrawn = set(), set(), set()
    saw_save = saw_reopen = False
    for line in path.read_text(encoding="utf-8",errors="replace").splitlines():
        f=fields(line)
        g=f.get("generation")
        if "ray_irradiance editor_source " in line:
            sources[f["source_generation"]] = f
        elif "ray_irradiance gpu " in line and (f["space"]=="wall" or cut and f["space"]=="holding"):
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
        elif "ray_irradiance raster " in line and (f["space"]=="wall" or cut and f["space"]=="holding"):
            need(g not in withdrawn, f"{path}: stale field acknowledged {g}")
            if f["bound_atlas"]==f["irradiance_layout"]=="true" and int(f["ready_bins"])>0 and f["opaque_bins"]==f["ready_bins"]:
                ready.add(g)
        elif "viewport_hdr id=" in line and f.get("volume_identity")=="active_view_probe" and f["status"]=="matched_opaque_depth":
            key=(g,f["id"],f["frame"])
            need(f["probe_intensity"]==f"Some({gain:.1f})" and f["role"] not in pairs[key], "wrong gain or duplicate sample")
            pairs[key][f["role"]]=f
        elif "ray_editor change " in line:
            need(f["stage"] not in changes,"duplicate applied change")
            changes[f["stage"]]=f
        elif "ray_editor binding " in line:
            audits[f["stage"]].append(f)
        elif "viewport_hdr timing " in line:
            times[(g,f["id"],f["frame"])]=f
        elif "ray_editor saved " in line:
            saw_save=True
        elif "ray_editor reopened " in line:
            need(saw_save and int(f["packed_entries"])>0 and g is None, "reopen before packed save")
            saw_reopen=True
        elif "ray_editor sample " in line:
            stage=f["stage"]
            expected = turned if stage=="Turned" else reference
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
                need((f["root"]!=prev["root"])==(stage in ("Reopened","Turned")), "wrong room instance across edit or reopen")
            need(json.loads(f["donor"])==([6.75,4,7.5] if stage=="Turned" else [25.25,4,8.5] if stage in ("Baseline","Undone") else [6,4,8.5]), "wrong donor pose")
            captures[stage]=f

    need(tuple(captures)==stages,f"{path}: incomplete sequence {list(captures)}")
    result={}
    for stage,receipt in captures.items():
        g=receipt["generation"]
        expected = turned if stage=="Turned" else reference
        phase_times={}
        phases={}
        for (generation,request,frame),roles in pairs.items():
            if generation!=g or set(roles)!={"receiver","control"}: continue
            r,o=roles["receiver"],roles["control"]
            need(signature(r,"eye probe atlas texture slot view_binding_array_group")==signature(o,"eye probe atlas texture slot view_binding_array_group"),
                 "pixel pair belongs to different views")
            for i,row in enumerate((r,o)):
                xy=expected["pixels"][i]
                need(row["pixel"]==f"UVec2({xy[0]}, {xy[1]})" and row["size"]=="UVec2(1280, 720)" and row["viewport_min"]=="UVec2(0, 0)", "viewport changed")
                need(vector(row["eye_position"])==expected["camera"] and rotation_matches(row["eye_rotation"],stage=="Turned")
                     and math.isclose(float(row["exposure"]),expected["exposure"],rel_tol=1e-5)
                     and math.dist(vector(row["opaque_world"]),expected[row["role"]])<.025,"wrong visible surface")
                need(row["main"]==row["prepass"] and float(row["boundary_weight"][5:-1])==(1.-i), "wrong opaque depth or field weight")
            key=(signature(r,VIEW),signature(o,VIEW))
            value=tuple(tuple(json.loads(row["scene_linear_rgba"])) for row in (r,o))
            need(key not in phases or phases[key]==value, "divergent repeats within generation")
            phases[key]=value
            if cut and stage!="Baseline":
                time=times[(g,request,frame)]
                need(time["jitter"]==r["jitter"]==o["jitter"],"timing belongs to another rendered phase")
                row=(int(time["completed_us"]),int(time["encode_us"]),int(frame),request,r["probe"],r["texture"])
                if key not in phase_times or row < phase_times[key]:
                    phase_times[key]=row
        need(len(phases)==8 and len({k[0][5] for k in phases})==8,f"{path}: {stage} received {len(phases)} phases")
        result[stage]=(signature(jobs[g],JOB), phases)
        if cut and stage!="Baseline":
            pos=stages.index(stage)+1
            successor=changes[stages[pos]] if pos < len(stages) else None
            recovery[stage]=latency(stage,receipt,changes[stage],audits[stage],phase_times,successor)
    need(result["Baseline"]==result["Undone"] and result["Moved"]==result["Redone"]==result["Reopened"], "undo or packed reopen changed the ray job or registered pixels")
    need(result["Baseline"][0]!=result["Moved"][0], "moving the donor did not change ray intersections")
    return result,recovery


def rotation_matches(value, turned):
    q=[float(x) for x in value.removeprefix("Quat(").removesuffix(")").split(",")]
    return len(q)==4 and abs(abs(q[1 if turned else 3])-1)<1e-6 and sum(x*x for x in q)<1.000001


def latency(stage,receipt,change,audits,phase_times,successor=None):
    generation=receipt["generation"]
    issued=int(change["issued_us"])
    by_frame={int(r["frame"]):r for r in audits}
    frames=sorted(by_frame)
    first_frame=int(change["app_frame"])+1  # Update mutation, Last increments FrameCount, then extract.
    end=int(successor["app_frame"]) if successor else (frames[-1] if frames else 0)
    need(audits and len(frames)==len(audits) and frames==list(range(first_frame,end+1)),
         f"{stage}: missing target render frame")
    for f in frames:
        r=by_frame[f]
        need(r["previous"]==change["previous"] and int(r["issued_us"])==issued and int(r["extracted_frame"])==f
             and issued<=int(r["extracted_us"])<=int(r["observed_us"])
             and (not successor or int(r["extracted_us"]) <= int(successor["issued_us"])),
             f"{stage}/{f}: extraction belongs to another mutation or draw frame")
        need(r["active"]==r["compatible"] and r["active"] in ("0","1") and r["writing_bound"]=="false",
             f"{stage}/{f}: incompatible active atlas on rendered view")
        if r["active"]=="1":
            need(r["target_pose"]=="true" and r["published"]==f"Some({generation})"
                 and all(r[k]==receipt[k] for k in ("source_generation","room_revision","editor_revision"))
                 and all(r[k]!="None" and json.loads(r[k][5:-1])==json.loads(receipt["donor"])
                         for k in ("authored_donor","raster_donor"))
                 and r["bound_probe"]!="None" and r["bound_texture"]!="None",
                 f"{stage}/{f}: active atlas disagrees with extracted camera, source, or donor")
    rows=[r for r in audits if r["target_pose"]=="true"]
    need(any(r["active"]=="0" for r in rows) and any(r["write_generation"]==f"Some({generation})" for r in rows),"unobserved withdrawal or update")
    observations=[]
    for key,(completed,encoded,frame,request,probe,texture) in phase_times.items():
        audit=by_frame[frame]
        need(audit["active"]==audit["compatible"]=="1" and audit["published"]==f"Some({generation})"
             and audit["bound_probe"]==f"Some({probe})" and audit["bound_texture"]==texture
             and int(audit["extracted_us"])<=encoded<=int(audit["observed_us"]) and encoded<=completed,"accepted HDR frame lacks exact render owner or monotonic timestamps")
        observations.append(dict(jitter=key[0][5],frame=frame,request=request,
                                 encode_us=encoded-issued,completed_us=completed-issued))
    need(len({o["frame"] for o in observations})==8,"required eight distinct accepted render frames")
    observations.sort(key=lambda o:o["completed_us"])
    first,stable=observations[0]["completed_us"],observations[-1]["completed_us"]
    last_unbound=max((int(r["observed_us"])-issued for r in rows if r["active"]=="0"),default=0)
    return dict(generation=generation,from_generation=change["previous"],space=change["space"],crossing=change["crossing"],
                first_qualified_us=first,eight_stable_us=stable,last_unbound_us=last_unbound,
                first_compatible_draw_observed_us=min(int(r["observed_us"])-issued for r in rows if r["active"]=="1"),
                first_qualified_encode_us=min(o["encode_us"] for o in observations),
                target_render_frames=len(rows),passed=first<=250_000 and stable<=1_000_000,phases=observations)


def compare(directory,cut=False):
    expected=geometry()
    arms=("a1","b1","b2","a2")
    runs=[read(directory/(arm+".log"),gain,expected,cut) for arm,gain in zip(arms,(0,1,1,0))]
    a,b,bb,aa=[optics for optics,_ in runs]
    need(a==aa and b==bb,"ABBA repeats differ")
    deltas={}
    turned_energy=geometry(True)["predicted_plus_z_white_minus_black"] if cut else None
    for stage in a:
        job,muted=a[stage]
        other,normal=b[stage]
        need(job==other and muted.keys()==normal.keys() and (stage=="Turned" or muted.keys()==a["Baseline"][1].keys()),"gain changed ray workload or viewport")
        deltas[stage]={}
        for phase,(rgb,outside) in muted.items():
            lit,control=normal[phase]
            need(outside==control and (stage=="Turned" or outside==a["Baseline"][1][phase][1]) and rgb[3]==lit[3], "outside control or alpha changed")
            delta=[v-u for u,v in zip(rgb[:3],lit[:3])]
            if stage in ("Baseline","Undone","Turned"):
                need(all(v>max(.002,.01*u,8*ulp16(u)) for v,u in zip(delta,rgb)), "white donor below optical threshold")
            else:
                need(all(abs(v)<=.25*base for v,base in zip(delta,deltas["Baseline"][phase])), "moved donor retained excess energy")
            if stage=="Turned":
                predicted=turned_energy*linear(.65)*expected["exposure"]
                need(all(abs(v-predicted)<.25*predicted for v in delta),"opposite signed lobe disagrees with rotated donor quadrature")
            deltas[stage][phase]=delta
    report={"editor_wall_transfer":True,"phases":8,
            "hdr_delta_range":{stage:[min(min(rgb) for rgb in values.values()),max(max(rgb) for rgb in values.values())] for stage,values in deltas.items()}}
    if cut:
        report["latency"]={arm:timing for arm,(_,timing) in zip(arms,runs)}
        report["recovery_within_budget"]=all(s["passed"] for arm in ("b1","b2") for s in report["latency"][arm].values())
    return report


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path)
    try:
        parser.add_argument("--cut",action="store_true")
        args=parser.parse_args()
        report=compare(args.directory,args.cut)
    except (ValueError,KeyError,OSError,IndexError) as error:
        report={"editor_wall_transfer":False,"reason":str(error)}
    print(json.dumps(report,indent=2))
    raise SystemExit(0 if report["editor_wall_transfer"] and report.get("recovery_within_budget",True) else 1)
