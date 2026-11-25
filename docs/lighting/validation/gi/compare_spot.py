"""Compare real emitter mutation, finite segment visibility, signed atlas samples and pre-DLAA RGB."""
import argparse
import hashlib
import json
import math
from pathlib import Path

from compare_hdr import fields, signature
from compare_wall import ARMS, need, samples, ulp16
from compare_workgroups import trace_jobs
from spot_fixture import VARIANTS, SOURCE_LIGHT, expectation
from wall_geometry import geometry, linear, normalize


def run(path, gain, variant):
    expected=geometry()
    phases, receipts, withdrawn, source, costs=[],[],set(),{},{}
    timings,changes,recovery={},{},{}
    times=trace_jobs(path,True,128)
    for line in path.read_text(encoding="utf-8").splitlines():
        f=fields(line)
        if "viewport_hdr timing " in line:
            timings[signature(f,"generation id frame")]=f
        elif "ray_spot change " in line:
            changes[int(f["next_stage"])]=f
        elif "ray_irradiance spot_gpu " in line:
            source[f["generation"]]=f
        elif "ray_irradiance gpu " in line:
            costs[f["generation"]]={k:f[k] for k in ("blas_new","blas_ms","tlas_ms","cpu_upload_us","trace_us","trace_result_us")}
        elif "ray_irradiance withdraw " in line:
            withdrawn.add(f["generation"])
        elif "ray_spot sample " in line:
            stage=len(phases)
            g=f["generation"]
            need(stage==int(f["stage"]) and g not in withdrawn and g in times and g in costs,"unowned spot stage")
            if receipts:
                prior=receipts[-1]
                need(prior["generation"] in withdrawn and int(g)>int(prior["generation"]) and f["previous"]==f"Some({prior['generation']})"
                     and signature(f,"root light room_revision")==signature(prior,"root light room_revision"),"mutation changed room, source entity, or retained stale field")
            need((g in source)==(stage!=1) and float(f["lumens"])==(0 if stage==1 else SOURCE_LIGHT["lumens"]),
                 "unexpected source intensity or stale spot dispatch")
            if stage!=1:
                raw=source[g]
                need(signature(f,"root light")==signature(raw,"root light"),"wrong GPU source identity")
                params=json.loads(raw["params"])
                direction=normalize([-1,1,0] if variant=="offcone" else SOURCE_LIGHT["direction"])
                outer=math.cos(math.radians(SOURCE_LIGHT["outer_angle_degrees"]))
                inner=math.cos(math.radians(SOURCE_LIGHT["inner_angle_degrees"]))
                scale=1/(inner-outer)
                candela=[linear(c)*SOURCE_LIGHT["lumens"]/(4*math.pi) for c in SOURCE_LIGHT["color"]]
                ref=[[*SOURCE_LIGHT["position"],1/SOURCE_LIGHT["range_meters"]**2],[*direction,scale],
                     [*candela,-outer*scale]]
                need(len(params)==len(ref) and all(len(a)==len(b) and all(math.isclose(x,y,abs_tol=1e-5,rel_tol=1e-5) for x,y in zip(a,b)) for a,b in zip(params,ref)),
                     "different raster light photometry, pose or cone")
                if variant=="open":
                    need(int(raw["queries"])>=int(raw["visible"])>0,"no certified spot segments")
                if variant=="blocked":
                    need(int(raw["blocked"])>0,"finite blocker not traversed")
            accepted={}
            phases.append(samples(path,gain,expected,generation=g,accepted=accepted))
            if stage:
                change=changes[stage]
                need(change["previous"]==receipts[-1]["generation"],"change targets a different generation")
                issued=int(change["issued_us"])
                phase_times={}
                for (request,frame),key in accepted.items():
                    time=timings.get((g,request,frame))
                    if time is None:
                        continue
                    need(time["jitter"]==key[0][5],"timing and physical sample jitter differ")
                    pair=(int(time["completed_us"])-issued,int(time["encode_us"])-issued)
                    need(pair[0]>=pair[1]>=0,"HDR predates source mutation")
                    phase_times[key]=min(phase_times.get(key,pair),pair)
                need(len(phase_times)==8,"missing exact HDR time on eight phases")
                first=min(v[0] for v in phase_times.values())
                stable=max(v[0] for v in phase_times.values())
                recovery[g]=dict(first_qualified_us=first,first_encode_us=min(v[1] for v in phase_times.values()),
                                 eight_stable_us=stable,passed=first<=250000 and stable<=1000000)
            receipts.append(f)
    need(len(phases)==3 and phases[0]==phases[2] and phases[0].keys()==phases[1].keys(),"spot restoration or jitter set differs")
    return phases[:2],{f["generation"]:dict(**costs[f["generation"]],batches=times[f["generation"]]["batches"],
                                           peak_trace_batch_us=times[f["generation"]]["peak_batch_us"],
                                           trace_budget_pass=times[f["generation"]]["peak_batch_us"]<=min(650,times[f["generation"]]["gpu_budget_us"]),
                                           recovery=recovery.get(f["generation"]),source=source.get(f["generation"])) for f in receipts}


def transfer(muted,normal,variant):
    predicted=expectation(variant)
    observed=[]
    for key in muted[0]:
        def unpack(run,on):
            return run[0 if on else 1][key]
        gains={}
        for on in (True,False):
            ray,r,o=unpack(muted,on)
            other,s,t=unpack(normal,on)
            need(ray==other and r[1:]==s[1:] and o==t,"gain changed geometry, material, atlas or outside HDR")
            gains[on]=(r,s,o)
        on,bright,outside=gains[True]
        off,dark,control=gains[False]
        need(on[:3]==off[:3] and outside[:3]==control[:3] and bright[0][3]==dark[0][3]
             and on[4][3]==off[4][3],"direct illumination, coverage, exposure, or receiver changed")
        rgb=[a-b for a,b in zip(bright[0][:3],dark[0][:3])]
        irradiance=[a-b for a,b in zip(on[4][:3],off[4][:3])]
        hdr=[a-b for a,b in zip(on[5],off[5])]
        for i in range(3):
            tol=3*ulp16(bright[0][i])
            need(abs(rgb[i]-hdr[i])<=max(tol,.1*abs(hdr[i])),"registered HDR disagrees with sampled diffuse lobe")
            if variant=="open":
                need(rgb[i]>max(.002,.01*dark[0][i],8*ulp16(dark[0][i]))
                     and abs(irradiance[i]-predicted[i])<=.25*predicted[i],"missing colored bounce or incorrect physical scale")
            else:
                need(rgb[i]==0 and irradiance[i]==0,"spot leak in blocked or off-cone control")
        observed.append(dict(jitter=key[0][5],incident=irradiance,hdr=rgb))
    return dict(predicted_incident=predicted,phases=observed)


def compare(directory):
    hashes=json.loads((directory/"hashes.json").read_text(encoding="utf-8-sig"))
    need(len(hashes)>12 and len({row["Path"] for row in hashes})==len(hashes),"missing or duplicate fingerprints")
    for row in hashes:
        with Path(row["Path"]).open("rb") as source:
            need(hashlib.file_digest(source,"sha256").hexdigest()==row["Hash"].lower(),f"capture input changed {row['Path']}")
    result={}
    for variant in VARIANTS:
        runs=[run(directory/variant/f"{a}.log",int(a.startswith("b")),variant) for a in ARMS]
        a,b,bb,aa=[item[0] for item in runs]
        need(a==aa and b==bb,"separate ABBA runs diverged")
        result[variant]=dict(transfer=transfer(a,b,variant), jobs={arm:f[1] for arm,f in zip(ARMS,runs)})
    return result


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory",type=Path)
    try:
        output=dict(spot_transfer=True,variants=compare(p.parse_args().directory))
    except (OSError,ValueError,TypeError,KeyError,IndexError) as err:
        output=dict(spot_transfer=False,reason=str(err))
    print(json.dumps(output,indent=2))
    raise SystemExit(0 if output["spot_transfer"] else 1)
