"""Reduce the composed native receipt or quiet ABBA using the original physical capture reader."""
import argparse
import csv
import importlib.util
import json
from pathlib import Path
import re

import numpy as np


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def same(condition, reason):
    if not condition:
        raise ValueError(reason)


def module(path):
    spec = importlib.util.spec_from_file_location("physical_" + path.stem, path)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


def baseline(root, names, intents):
    configs, pins = [], []
    for name, intent in zip(names, intents):
        directory = root / name
        config = read(directory/"config.json")
        choice = config["static_shadow_lod"]["selected_opaque_c3"]
        offer, skip = choice.pop("offer"), choice.pop("skip_warmup")
        revoke = choice.pop("revoke_after", None)
        same((offer, skip, revoke is not None) == intent, f"{name} flags differ")
        configs.append(config)
        pins.append(read(directory/"launch.json")["binary"])
    same(all(x == configs[0] for x in configs), "Scene or cohort configuration differs")
    same(pins[0] and all(x == pins[0] for x in pins), "Arms have different binaries")
    return pins[0]["source"]


def quiet(metrics, root):
    names = ["A1","B1","B2","A2"]
    source = baseline(root,names,[(False,True,False),(True,False,False),(True,False,False),(False,True,False)])
    result = {}
    for name in names:
        directory=root/name
        row=metrics.capture(directory,name.startswith("B"))
        hold, = [r for r in metrics.rows(directory/"route/standing_events.csv") if r["event"]=="hold_started"]
        start=float(hold["elapsed_ms"])
        frames={str(i) for i,r in enumerate(metrics.rows(directory/"route/flight.csv"),1)
                if 6000 <= float(r["elapsed_ms"])-start < 14000 and r["guard"]=="stationary"}
        for label,begin,end in [
                ("game_cpu_elapsed","game_first_ns","game_after_last_ns"),
                ("extract_to_graph_elapsed","extract_snapshot_ns","graph_before_begin_ns"),
                ("render_before_extract_commands_to_cleanup","render_before_extract_commands_ns","render_after_post_cleanup_ns")]:
            samples=[(int(r[end])-int(r[begin]))/1e6 for r in metrics.rows(directory/"route/frame_timeline.csv")
                     if r["flight_row"] in frames and r["render_status"]=="complete" and r[begin] and r[end]]
            same(len(samples)==len(frames), f"Missing {label} samples")
            row[label]=metrics.quantiles(samples)
        result[name]=row
    return dict(source=source, measured_ms_after_hold=[6000,14000],arms=result)


def physical(metrics, root, record):
    names=["A1","B","A2","R"]
    source=baseline(root,names,[(False,True,False),(True,False,False),(False,True,False),(True,False,True)])
    arms={n:metrics.capture(root/n,n=="B") for n in names}
    locks={n:value[0] for n,value in arms.items()}
    stock=arms["A1"][2]
    same(stock==arms["A2"][2]==arms["R"][2] and not arms["B"][2]-stock, "Unexpected physical roster changes")
    gone=[dict(row) for row in (stock-arms["B"][2]).elements()]
    expected={g["stock_key"]:g["instances"] for g in record["groups"]}
    same(len(gone)==len(expected) and {g["key"]:g["instances"] for g in gone}==expected and
         all(g["kind"]=="rigid" and not g["mask"] for g in gone), "Physical omission differs from the recorded cohort")
    effective={g["effective"] for g in gone}
    families=set()
    for csv_name in ("meshes.csv","mesh-draw-lods.csv"):
        with (root/"A1/route"/csv_name).open(encoding="utf-8-sig",newline="") as stream:
            families.update((row["mesh"],row["lod"]) for row in csv.DictReader(stream) if row["mesh_handle"] in effective)
    same(families=={(record["mesh"],str(record["effective_level"]))}, "Physical stock mesh or tier differs")
    same(locks["A1"]["physical_direct_draws"]==locks["A2"]["physical_direct_draws"]==locks["R"]["physical_direct_draws"]==
         locks["B"]["physical_direct_draws"]+len(expected), "Physical command count differs")
    for name in names:
        same(locks[name]["clip"]==locks["A1"]["clip"] and locks[name]["pose"]==locks["A1"]["pose"], "Held lattice differs")
        same(np.array_equal(arms[name][1],arms["A1"][1]), f"{name} changed D32")
    log=(root/"R/viewer.stderr.log").read_text(encoding="utf-8-sig")
    events=re.findall(r"selected opaque C3 prepared stock cohort frame=(\d+) submission=\d+ admitted=(true|false) present_count=(\d+) writers=(\d+)",log)
    transitions=[]
    for frame,admitted,present,writers in events:
        if int(writers)!=len(expected):
            raise ValueError("Restoration changed the admitted cohort")
        if admitted=="true" and int(present)==0 or transitions and admitted=="false" and int(present)==len(expected):
            path=locks["B" if admitted=="true" else "R"]["path"]
            match,=[r for r in arms["R"][3] if r["flight_row"]==frame and r["render_serial"]==frame
                    and r["camera"]==r["eye"] and r["role"]=="reflection_receiver" and r["status"]=="confirmed_view" and r["path"]==path]
            transitions.append((int(frame),admitted,int(present),match["queue_id"],match["submission_id"]))
            if admitted=="false":break
    same(len(transitions)>=2 and transitions[-1][1]=="false" and transitions[-1][0]>transitions[0][0],
         "R lacks joined omission and restoration of the same cohort")
    return dict(source=source, captures=locks, restored=transitions, removed_groups=len(gone), removed_indices=sum(expected.values())*record["indices_per_instance"])


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recovery", type=Path)
    parser.add_argument("runs", type=Path)
    parser.add_argument("--quiet", action="store_true")
    args=parser.parse_args()
    archive=args.recovery/"selected-c3-opaque-29-6-proof"
    record=read(Path(__file__).with_name("west-oak.json"))
    report=(quiet(module(archive/"quiet.py"),args.runs) if args.quiet else physical(module(archive/"compare.py"),args.runs,record))
    print(json.dumps(report,indent=2))
