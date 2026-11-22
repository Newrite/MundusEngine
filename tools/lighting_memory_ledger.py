"""Reduce native post-submit lighting_allocator.jsonl snapshots, matched to their submitted route rows."""
import argparse
from collections import Counter, defaultdict
from contextlib import closing
import csv
import hashlib
import json
from pathlib import Path
import sqlite3

from lighting_package_ledger import records, register_route, require

MIB = 1024 * 1024


def physical(sample):
    census = sample["census"]
    allocated, reserved = census["device_allocated_bytes"], census["device_reserved_bytes"]
    require(0 <= allocated <= reserved, "invalid allocator totals")
    by_owner, blocks = Counter(), defaultdict(list)
    for item in census["allocations"]:
        b, n = item["offset"], item["bytes"]
        require(item["block"] >= 0 and b >= 0 and n > 0 and item["owner"], "invalid allocation")
        blocks[item["block"]].append((b, b+n))
        by_owner[item["owner"]] += n
    for seq in blocks.values():
        seq.sort()
        require(all(a[1] <= b[0] for a,b in zip(seq,seq[1:])), "overlapping physical ranges")
    require(len(census["allocations"]) <= census["device_allocation_count"] and
            sum(by_owner.values()) == census["owned_bytes"] <= allocated, "owned bytes mismatch")
    require(bool(by_owner) == (sample["status"] == "observed"), "invalid empty label status")
    return dict(sorted(by_owner.items()))


def insert_samples(db, route):
    db.executescript("""
      CREATE TABLE submit(row INTEGER PRIMARY KEY,serial INTEGER,q INTEGER,s INTEGER,
                          status TEXT,atlas_bytes INTEGER,texture INTEGER,job INTEGER);
      CREATE TABLE sample(row INTEGER PRIMARY KEY,serial INTEGER,status TEXT,owned INTEGER,
                          allocated INTEGER,reserved INTEGER,classes TEXT,counts TEXT);
    """)
    for r in records(route/"gpu_pass_rows.csv"):
        if r["record"] == "frame":
            db.execute("INSERT INTO submit VALUES(?,?,?,?,?,?,?,?)",
                (r["flight_row"],r["render_serial"],r["queue_id"] or None,r["submission_id"] or None,
                 r["submission_status"],r.get("rtgi_atlas_resident_bytes") or None,
                 r.get("rtgi_atlas_texture") or None,r.get("rtgi_atlas_prepared_job") or None))
    footer = None
    written = 0
    with (route/"lighting_allocator.jsonl").open(encoding="utf-8") as stream:
        for line in stream:
            require(footer is None, "data after writer footer")
            s = json.loads(line)
            if "offered" in s:
                footer = s
                continue
            written += 1
            row, serial = s["row"], s["serial"]
            raw = db.execute("SELECT * FROM submit WHERE row=?", (row,)).fetchone()
            status = s["status"]
            known = status in ("observed","no_owned_labels")
            if known:
                classes = physical(s)
                require(raw and raw["serial"] == serial and raw["status"] == "confirmed" and
                        raw["q"] == s["queue"] and raw["s"] == s["submission"],
                        "allocator sample lacks original submission witness")
                c = s["census"]
                # A positive registered atlas has typed logical texels. Its actual
                # backing allocations must cover those texels at this same submit.
                logical = raw["atlas_bytes"]
                if logical and classes.get("gi/irradiance_atlas",0) < logical:
                    status = "unconfirmed_atlas_backing"
                counts = Counter(a["owner"] for a in c["allocations"])
                db.execute("INSERT INTO sample VALUES(?,?,?,?,?,?,?,?)",
                    (row,serial,status,c["owned_bytes"] if status=="observed" else None,
                     c["device_allocated_bytes"],c["device_reserved_bytes"],json.dumps(classes),
                     json.dumps(counts,sort_keys=True)))
            else:
                require(s["census"] is None, "invalid sample with numeric census")
                db.execute("INSERT INTO sample(row,serial,status) VALUES(?,?,?)", (row,serial,status))
    require(footer and footer["written"] == written and
            footer["offered"] == written+footer["dropped"], "missing or inconsistent writer footer")
    return footer


def plateau(db):
    # A tail covers every row in the final second of a verified >=8 s hold.
    tails = []
    for hold, end in db.execute("SELECT hold,max(elapsed) FROM route WHERE hold IS NOT NULL GROUP BY hold"):
        rows = db.execute("""SELECT r.*,s.owned,s.classes,s.counts FROM route r LEFT JOIN sample s ON r.row=s.row
                         WHERE hold=? AND elapsed>=? ORDER BY r.row""", (hold,end-1000))
        low = high = None
        first_layout = None
        layout_changed = False
        total = valid = 0
        for r in rows:
            total += 1
            q = tuple(r[k] for k in ("qx","qy","qz","qw"))
            sign = 1 if next(x for x in q if x != 0) > 0 else -1
            pose = (r["space"],r["x"],r["y"],r["z"],*(sign*x for x in q))
            if r["owned"] is not None:
                valid += 1
                layout = (r["classes"],r["counts"])
                if first_layout is None:
                    first_layout = layout
                layout_changed |= layout != first_layout
                low = r["owned"] if low is None else min(low,r["owned"])
                high = r["owned"] if high is None else max(high,r["owned"])
        tails.append(dict(hold=hold,pose=pose,rows=total,observed=valid,min_bytes=low,max_bytes=high,
            first_class_bytes=json.loads(first_layout[0]) if first_layout else None,
            first_class_counts=json.loads(first_layout[1]) if first_layout else None,
            class_layout_changed=layout_changed if valid else None))
    visits = defaultdict(list)
    for t in tails:
        visits[t["pose"]].append(t)
    comparisons = []
    for pose, group in visits.items():
        if len(group) < 2:
            continue
        complete = all(t["rows"] == t["observed"] for t in group)
        highs = [t["max_bytes"] for t in group]
        lows = [t["min_bytes"] for t in group]
        exact = complete and len(set(highs+lows)) == 1
        class_flat = all(not t["class_layout_changed"] and
            t["first_class_bytes"] == group[0]["first_class_bytes"] and
            t["first_class_counts"] == group[0]["first_class_counts"] for t in group)
        comparisons.append(dict(pose=pose,exact_observed_class_plateau=class_flat if complete else None,holds=[t["hold"] for t in group],
            exact_observed_byte_plateau=exact if complete else None,
            last_minus_first_peak_bytes=highs[-1]-highs[0] if complete else None))
    return tails, comparisons


def process_memory(route):
    path = route.parent/"process.csv"
    if not path.is_file():
        return None
    peaks = {}
    for r in records(path):
        for k in ("working_set_bytes","peak_working_set_bytes","private_bytes"):
            if r.get(k):
                peaks[k] = max(peaks.get(k,0),int(r[k]))
    return peaks or None


def analyze(route, out):
    with closing(sqlite3.connect("")) as db:
        db.row_factory = sqlite3.Row
        register_route(db,route)
        footer = insert_samples(db,route)
        tails, comparisons = plateau(db)
        statuses = Counter()
        peak = peak_allocated = peak_reserved = None
        by_owner = Counter()
        out.mkdir(parents=True,exist_ok=True)
        with (out/"memory_frames.csv").open("w",encoding="utf-8",newline="") as f:
            fields = ("flight_row","render_serial","space","hold","snap","status","owned_bytes",
                      "device_allocated_bytes","device_reserved_bytes","owner_bytes",
                      "rtgi_render_assets_texel_bytes","prepared_atlas_texture_id","prepared_atlas_job","owner_counts")
            writer = csv.writer(f)
            writer.writerow(fields)
            rows = db.execute("""SELECT r.row,s.serial,r.space,r.hold,r.snap,coalesce(s.status,'missing_snapshot'),
                     s.owned,s.allocated,s.reserved,s.classes,p.atlas_bytes,p.texture,p.job,s.counts
                     FROM route r LEFT JOIN sample s ON s.row=r.row LEFT JOIN submit p ON p.row=r.row
                     ORDER BY r.row""")
            for row in rows:
                writer.writerow(row)
                statuses[row[5]] += 1
                if row["allocated"] is not None:
                    peak_allocated=max(peak_allocated or 0,row["allocated"])
                    peak_reserved=max(peak_reserved or 0,row["reserved"])
                if row["owned"] is not None:
                    peak=max(peak or 0,row["owned"])
                    for owner,n in json.loads(row["classes"]).items():
                        by_owner[owner]=max(by_owner[owner],n)
        orphan = db.execute("SELECT count(*) FROM sample s LEFT JOIN route r ON s.row=r.row WHERE r.row IS NULL").fetchone()[0]
        require(not orphan, "orphan snapshot")
    source_files = [route/"lighting_allocator.jsonl", route/"flight.csv", route/"standing_events.csv",
                    route/"gpu_pass_rows.csv", route.parent/"measurement.json", route.parent/"viewer-config.json",
                    route.parent/"process.csv"]
    provenance = {}
    for path in source_files:
        if path.is_file():
            with path.open("rb") as stream:
                provenance[path.name] = hashlib.file_digest(stream,"sha256").hexdigest()
    measure = route.parent/"measurement.json"
    identity = {}
    if measure.is_file():
        receipt = json.loads(measure.read_text(encoding="utf-8-sig"))
        identity = {k:receipt.get(k) for k in ("commit","viewer_sha256","process_id")}
    return {"route":str(route.resolve()),"source_sha256":provenance,"binary":identity,"writer":footer,"row_status":dict(statuses),"observed_lighting_peak_bytes":peak,
        "observed_owner_peaks_bytes":dict(by_owner),"allocator_device_allocated_peak":peak_allocated,
        "allocator_device_reserved_peak":peak_reserved,"process_sample_peaks":process_memory(route),
        "hold_tails":tails,"repeated_pose_comparisons":comparisons,
        "observed_exceeds_high_water_cap":(peak > 1024*MIB) if peak is not None else None,
        "limits_bytes":{"gpu_resident":768*MIB,"gpu_high_water":1024*MIB,
                        "cpu_resident":256*MIB,"cpu_high_water":512*MIB},
        "complete_gpu_resident_and_peak":"unestablished","complete_cpu_resident_and_peak":"unestablished",
        "scope":"Allocator snapshots are host observations immediately after the confirmed graphics "
            "submit. Ranges are physical suballocations indexed by block and offset only within that snapshot. "
            "Every sample includes any still-live labelled allocations, including retained generations. "
            "Backend-only allocations outside these labels, unlabelled driver/AS scratch, shared caster resources, proof-only AO/readback targets, CPU retained "
            "generations and allocations released between samples remain uncovered. In-flight allocations "
            "are not distinguished from host-retained allocations. Device totals cover this allocator across "
            "all owners and pools. Process counters describe the whole viewer. These runs are for memory only."}


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("route",type=Path)
    parser.add_argument("output",type=Path)
    args=parser.parse_args()
    try:
        result=analyze(args.route,args.output)
    except (OSError,KeyError,ValueError,sqlite3.Error) as exc:
        parser.exit(2,f"{args.route}: {exc}\n")
    (args.output/"memory_report.json").write_text(json.dumps(result,indent=2,allow_nan=False)+"\n",encoding="utf-8")
