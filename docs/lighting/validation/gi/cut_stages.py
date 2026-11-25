"""Join the four registered editor arms to CPU preparation, admission and GPU receipts."""
import argparse
import csv
from datetime import datetime
import json
from pathlib import Path
import sys
from compare_editor import compare, read
from compare_hdr import fields, signature
from compare_wall import ARMS, need
from compare_workgroups import manifest, trace_jobs
from wall_geometry import geometry


def stages(directory, prepared):
    directory = directory.resolve()
    config = json.loads((directory/"normal.json").read_bytes())["ray_irradiance"]
    need(config["ray_workgroups"] and config["adaptive_trace_batches"]
         and bool(config.get("prewarm_authored_scene",False))==prepared,"unexpected scheduler")
    report=compare(directory,cut=True)
    rows=[]
    for arm in ARMS:
        log=directory/f"{arm}.log"
        jobs=trace_jobs(log,True,config["rays_per_probe"],adaptive=True)
        latency=report["latency"][arm]
        current=None
        seen={}
        for line in log.read_text(encoding="utf-8").splitlines():
            f=fields(line)
            if "ray_editor change " in line:
                current=f["stage"]
                issued=datetime.fromisoformat(line.split()[0])
                row=seen[current]={}
            if current is None:
                continue
            g=latency[current]["generation"]
            wall_us=round((datetime.fromisoformat(line.split()[0])-issued).total_seconds()*1e6)
            if "ray_irradiance source " in line:
                need("cpu_scene_us" not in row,"duplicate CPU assembly after change")
                row["cpu_scene_us"]=wall_us
            elif f.get("generation")==g:
                if "ray_irradiance editor_prepared " in line:
                    row["private_atlas_us"]=wall_us
                    row["prepared_owner"]=signature(f,"space source_generation room_revision root")
                elif "ray_irradiance editor_admitted " in line:
                    row["admit_dispatch_us"]=wall_us
                    row["admitted_owner"]=signature(f,"space source_generation room_revision root")
                elif "ray_editor sample " in line:
                    row["sample_owner"]=signature(f,"space source_generation room_revision root")
                elif "ray_irradiance batch " in line and f["batch"]=="1":
                    row["first_trace_encode_us"]=wall_us-int(f["mapped_us"])
                elif "ray_irradiance gpu " in line:
                    row["gpu_receipt_us"]=wall_us
                elif "ray_irradiance publish " in line:
                    row["publish_us"]=wall_us
        for stage,t in latency.items():
            g=t["generation"]
            r=seen[stage]
            job=jobs[g]
            need(r["cpu_scene_us"]<=r["first_trace_encode_us"]<=r["gpu_receipt_us"]<=r["publish_us"],
                 f"{arm}/{stage}: incomplete stage order")
            if prepared and stage in ("Turned","Reopened"):
                need(r["cpu_scene_us"]<=r["private_atlas_us"]<=r["admit_dispatch_us"]<=r["first_trace_encode_us"]
                     and r["prepared_owner"]==r["admitted_owner"]==r["sample_owner"],
                     f"{arm}/{stage}: private CPU/atlas work or raster admission was not observed")
            need(job["warm_full_field"] and job["batch_count"]==1,"expected single calibrated full-field dispatch")
            rows.append(dict(arm=arm,stage=stage,generation=g,cpu_scene_us=r["cpu_scene_us"],
                        private_atlas_us=r.get("private_atlas_us"),admit_dispatch_us=r.get("admit_dispatch_us"),
                        first_trace_encode_us=r["first_trace_encode_us"],gpu_receipt_us=r["gpu_receipt_us"],
                        publish_us=r["publish_us"],first_compatible_draw_observed_us=t["first_compatible_draw_observed_us"],
                        first_hdr_encode_us=t["first_qualified_encode_us"],first_hdr_map_us=t["first_qualified_us"],
                        eight_stable_us=t["eight_stable_us"],dispatches=job["batch_count"],gpu_trace_us=round(job["trace_us"],3),
                        calibrated_full_us=job["calibrated_full_us"]))
    return rows


def verify_pair(reference,candidate):
    need(manifest(reference.resolve())==manifest(candidate.resolve()),"executable, material, room or packed edits differ")
    for name in ("normal.json","muted.json"):
        a,b=(json.loads((d/name).read_bytes()) for d in (reference,candidate))
        need(not a["ray_irradiance"].pop("prewarm_authored_scene",False) and b["ray_irradiance"].pop("prewarm_authored_scene") and a==b,
             f"{name}: pair changed more than editor scene preparation")
    for arm in ARMS:
        result=[read(d/f"{arm}.log",int(arm.startswith("b")),geometry(),cut=True)[0] for d in (reference,candidate)]
        need(result[0]==result[1],f"{arm}: different registered material, geometry or HDR")


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path)
    parser.add_argument("--reference",type=Path)
    args=parser.parse_args()
    if args.reference:
        stages(args.reference,False)
        verify_pair(args.reference,args.directory)
    records=stages(args.directory,args.reference is not None)
    writer=csv.DictWriter(sys.stdout,fieldnames=list(records[0]),lineterminator="\n")
    writer.writeheader()
    writer.writerows(records)
    if args.reference:
        raise SystemExit(0 if all(r["first_hdr_map_us"]<=250_000 and r["eight_stable_us"]<=1_000_000 and r["gpu_trace_us"]<=650
                                  for r in records if r["arm"].startswith("b")) else 1)
