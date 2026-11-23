"""Reduce native render submissions to observed lighting GPU lower bounds.

python tools/lighting_package_ledger.py ROUTE_DIRECTORY OUTPUT_DIRECTORY
"""
import argparse
import csv
from collections import Counter, defaultdict
from contextlib import closing
from dataclasses import dataclass
from itertools import groupby
import hashlib
import json
import math
from pathlib import Path
import sqlite3

from verify_lighting_gpu_rows import STAGES, summary, union


LUTS = ("transmittance_lut", "multiscattering_lut", "sky_view_lut", "aerial_view_lut")
PASSES = {
    "per_view_shadow_pass": "shadows",
    "shadow_c3_tiled_replacement": "shadows",
    "ssao": "ao", "ssao_depth_preprocess": "ao", "ssao_evaluate": "ao",
    "ssao_spatial_denoise": "ao", "ssao_reconstruct_half": "ao",
    "opaque_snapshot": "reflections", "ssr": "reflections",
    "ssr_history_reproject": "reflections", "ssr_history_view_copy": "reflections",
    "planar_water_invalidate": "planar_update", "planar_water_export": "planar_update",
    "scene_cube_face_copy": "local_probe_update",
    "sun_volumetric_fog": "fog", "volumetric_lighting": "fog",
    "sun_fog_march_half": "fog", "sun_fog_resolve_half": "fog",
    "atmosphere_luts": "atmosphere", "render_sky": "atmosphere",
    "atmosphere_environment": "sky_probe",
    "copy_deferred_lighting_id": "shared_resolve", "deferred_lighting": "shared_resolve",
}
FACES = {f"scene_cube_face_{n}" for n in range(6)}
GAPS = ("untimed CPU preparation and direct queue uploads",
        "lighting share of primary forward opaque/transparent shading and clustering",
        "contact shadow and GI sampling share within fused shading",
        "unobserved queues and cross-queue critical path",
        "generic camera schedules lacking scene-probe or planar producer identity",
        "allocation lifetimes, driver padding, transient memory and process plateau")
SHADOW_OVERLAY = {"shadow_overlay_c2", "shadow_overlay_c3", "shadow_overlay_pair"}
SHADOW_ATLAS = "shadow_atlas_chunk"
UPDATE = STAGES | SHADOW_OVERLAY | {SHADOW_ATLAS, "environment_filter", "lut_dispatch", "planar_update", "local_probe_update"}


def records(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream)


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def merged(intervals):
    start = end = None
    for begin, finish in intervals:  # sorted by beginning in one queue clock
        if start is None or begin > end:
            if start is not None:
                yield start, end
            start, end = begin, finish
        else:
            end = max(end, finish)
    if start is not None:
        yield start, end


def bounds(row):
    b, e = int(row["begin_tick"]), int(row["end_tick"])
    require(0 < b < e, "invalid_interval")
    return b, e


def split_graph(intervals, begin, end):
    before = inside = after = cross_start = cross_end = 0
    for b, e in intervals:
        before += max(0, min(e, begin) - b)
        inside += max(0, min(e, end) - max(b, begin))
        after += max(0, e - max(b, end))
        cross_start += int(b < begin < e)
        cross_end += int(b < end < e)
    return before, inside, after, cross_start, cross_end


def category(owner, path, view):
    if owner in STAGES or owner in SHADOW_OVERLAY or owner == SHADOW_ATLAS:
        return owner
    if owner == "environment_map_filter":
        return "environment_filter"
    if owner == "atmosphere_lut":
        return "lut_dispatch"
    if owner == "camera_schedule" and view and view["eye"] and view["generation"]:
        if view["role"] == "planar_mirror":
            return "planar_update"
        if view["role"] in FACES:
            return "local_probe_update"
    if path.startswith(("shadow_directional_light_", "shadow_point_light_", "shadow_spot_light_")):
        return "shadows"
    return PASSES.get(path)


@dataclass
class Measurement:
    queue: int
    submit: int
    period: float
    graph_begin: int
    graph_end: int
    intervals: list
    updates: list
    components: dict
    unattributed: set
    jobs: list
    overlays: list
    atlas_chunks: list


def packet(frame, spans, views, graph):
    require(frame["record"] == "frame", "missing_frame_header")
    require(frame["status"] == "mapped", "incomplete_raw_frame:" + frame["status"])
    require(frame["omitted_spans"] == "0", "incomplete_raw_frame:omitted_spans")
    require(len(spans) == int(frame["span_count"]), "span_count_mismatch")
    require(graph is not None and graph["status"] == "ok" and graph["submitted"] == "true",
            "missing_submitted_graph")
    gb, ge = bounds(graph)
    period = float(frame["period_ns"])
    require(math.isfinite(period) and period > 0 and period == float(graph["period_ns"]),
            "graph_period_mismatch")
    submit = (frame["queue_id"], frame["submission_id"])
    require(frame["submission_status"] == "confirmed" and all(submit) and min(map(int, submit)) > 0,
            "unconfirmed_submit")
    require(frame["rtgi_status"] == "ok", "incomplete_rtgi_join:" + frame["rtgi_status"])
    owned = defaultdict(list)
    unknown = set()
    jobs = []
    overlays = []
    atlas_chunks = []
    atlas_jobs = set()
    # The native view sidecar repeats the render span's ordinal and ticks. Rebuild
    # its camera/generation envelope as well, so a missing or stale role cannot
    # upgrade an unrelated camera to the cost of a cubemap face or planar mirror.
    def identity(v):
        return v["camera"],v["role"],v["eye"],v["generation"]
    envelopes = defaultdict(list)
    for s in spans:
        if s["pending_owner"] == "camera_schedule" and s["ordinal"] in views:
            envelopes[identity(views[s["ordinal"]])].append(bounds(s))
    seen = set()
    dispatch = Counter()
    for span in spans:
        op = span["ordinal"]
        require(span["record"] == "span" and int(op) >= 0 and op not in seen, "invalid_ordinal")
        seen.add(op)
        require(span["status"] == "ok", "incomplete_span:" + span["status"])
        b, e = bounds(span)
        require(float(span["period_ns"]) == period and int(span["delta_tick"]) == e-b,
                "raw_duration_mismatch")
        owner = span["pending_owner"]
        rawpath = span["path"]
        path = rawpath.removeprefix("render/")
        view = views.get(op)
        if owner in ("camera_schedule","camera_job"):
            require(view is not None, "missing_camera_witness")
        if view:
            require(view["status"] in ("confirmed_view", "confirmed_job") and
                    (view["queue_id"], view["submission_id"]) == submit and
                    view["path"] == path and view["kind"] == span["kind"] and
                    bounds(view) == (b, e) and float(view["period_ns"]) == period,
                    "unconfirmed_view_join:" + path)
            if owner == "camera_job":
                require(view["status"] == "confirmed_job", "unconfirmed_camera_job")
            else:
                env = envelopes.get(identity(view), ())
                require(view["status"] == "confirmed_view" and len(env) == 1 and
                        env[0][0] <= b < e <= env[0][1], "unconfirmed_camera_envelope")
        if owner:
            require(span["submission_status"] == "confirmed" and
                    (span["queue_id"], span["submission_id"]) == submit, "owner_submit_mismatch")
        leaf = path.rsplit("/", 1)[-1]
        group = category(owner, leaf, view)
        if not group:
            unknown.add(path if path != "camera_schedule" or not view
                        else f"camera_schedule/{view['role']}")
            continue
        if not (owner or view):
            unknown.add("unowned/" + path)
            continue
        if owner in STAGES:
            require(int(span["job_id"] or 0) > 0, "missing_rtgi_job")
            jobs.append((owner, int(span["job_id"])))
        if owner == SHADOW_ATLAS:
            job = int(span["job_id"] or 0)
            require(job > 0 and job not in atlas_jobs and 0 <= int(frame["app_frame"]) < 2**32
                    and leaf == owner and span["kind"] == "encoder", "unconfirmed_atlas_chunk")
            require(view and view["status"] == "confirmed_view" and view["role"] in ("main_eye", "reflection_receiver")
                    and view["camera"] and view["eye"] == view["camera"] and gb <= b < e <= ge,
                    "unconfirmed_atlas_chunk_camera")
            atlas_jobs.add(job)
            atlas_chunks.append(dict(job=job, camera=int(view["camera"]), ordinal=int(op), begin_tick=b, end_tick=e))
        if owner in SHADOW_OVERLAY:
            generation = int(span["job_id"] or 0)
            require(generation > 0 and leaf == owner and span["kind"] == "encoder",
                    "unconfirmed_overlay_generation_or_stage")
            require(view and view["status"] == "confirmed_view" and view["camera"] and view["eye"],
                    "unconfirmed_overlay_camera")
            layers = {"cascades": [2, 3]} if owner == "shadow_overlay_pair" else {"cascade": int(owner[-1])}
            overlays.append(dict(atlas_generation=generation, camera=int(view["camera"]),
                                 eye=int(view["eye"]), ordinal=int(op), begin_tick=b, end_tick=e) | layers)
        if group == "lut_dispatch":
            dispatch[leaf.removeprefix("atmosphere_")] += 1
        owned[group].append((b, e))
    require(set(views) <= seen, "orphan_view_span")
    if atlas_chunks:
        seq = owned[SHADOW_ATLAS]
        require(union(seq) == sum(e-b for b,e in seq), "overlapping_atlas_chunks")
    rtgi = [interval for stage in STAGES for interval in owned.get(stage, ())]
    require(len(rtgi) == int(frame["rtgi_expected_spans"]) and
            union(rtgi) == int(frame["rtgi_command_union_ticks"]), "rtgi_union_mismatch")
    filters = owned.get("environment_filter", [])
    if frame["environment_filter_status"] == "ok":
        require(union(filters) == int(frame["environment_filter_union_ticks"]), "filter_union_mismatch")
    else:
        unknown.add("environment_filter/" + frame["environment_filter_status"])
    if frame["rtgi_environment_status"] == "ok":
        require(filters or frame["environment_filter_action"] == "reused", "unobserved_environment_join")
        require(union(rtgi + filters) == int(frame["rtgi_environment_union_ticks"]),
                "rtgi_environment_union_mismatch")
    elif frame["rtgi_environment_union_ticks"]:
        raise ValueError("unconfirmed_combined_union")
    if frame.get("atmosphere_lut_status") == "ok":
        require(0 < int(frame["atmosphere_lut_views"]) == int(frame["atmosphere_lut_ready"]),
                "unready_lut_join")
        require(union(owned.get("lut_dispatch", [])) == int(frame["atmosphere_lut_union_ticks"])
                and dispatch == Counter({k: int(frame[k+"_dispatches"]) for k in LUTS}),
                "lut_dispatch_mismatch")
    else:
        unknown.add("lut_dispatch/" + (frame.get("atmosphere_lut_status") or "unobserved"))
    if "rtgi_atlas_clear_bytes" not in frame:
        unknown.add("unobserved/rtgi_atlas_init_and_resident_bytes")
    else:
        clear = int(frame["rtgi_atlas_clear_bytes"])
        clear_jobs = [j for stage, j in jobs if stage == "rtgi_atlas_init"]
        require((clear == 0 and not clear_jobs and not frame["rtgi_atlas_clear_method"]) or
                (clear > 0 and clear_jobs == [int(frame["rtgi_atlas_clear_job"] or 0)] and
                 frame["rtgi_atlas_clear_method"] in ("clear_texture", "storage_zero") and
                 min(int(frame[k] or 0) for k in ("rtgi_atlas_clear_texture", "rtgi_atlas_clear_view")) > 0),
                "atlas_clear_join_mismatch")
    all_intervals = sorted(i for seq in owned.values() for i in seq)
    require(all_intervals, "no_owned_lighting_interval")
    update = [i for group, seq in owned.items() if group in UPDATE for i in seq]
    if frame["environment_capture_action"] == "encoded":
        update.extend(owned.get("sky_probe", []))
    return Measurement(int(submit[0]), int(submit[1]), period, gb, ge,
            list(merged(all_intervals)), list(merged(sorted(update))), owned, unknown, jobs, overlays, atlas_chunks)


def quat(row):
    q = tuple(float(row["actual_q" + k]) for k in "xyzw")
    n = math.sqrt(sum(x*x for x in q))
    require(math.isfinite(n) and n > 0, "invalid_actual_orientation")
    return tuple(x/n for x in q)


def angle(a, b):
    return math.degrees(2 * math.acos(min(1., abs(sum(x*y for x, y in zip(a, b))))))


def register_route(db, route):
    db.executescript("""
      CREATE TABLE route(row INTEGER PRIMARY KEY, space TEXT, elapsed REAL, motion TEXT,
        hold INTEGER, snap INTEGER DEFAULT 0, cross_start INTEGER DEFAULT 0, cross_end INTEGER DEFAULT 0,
        turn REAL, x REAL, y REAL, z REAL, qx REAL, qy REAL, qz REAL, qw REAL);
    """)
    last = None
    for row, r in enumerate(records(route/"flight.csv"), 1):
        pos = tuple(float(r["actual_"+k]) for k in "xyz")
        q = quat(r)
        changed = bool(last and r["space"] != last[0])
        turn = angle(q, last[2]) if last else None
        motion = "moving" if last and pos != last[1] else "stationary"
        db.execute("""INSERT INTO route(row,space,elapsed,motion,cross_end,turn,x,y,z,qx,qy,qz,qw)
                   VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                   (row, r["space"], float(r["elapsed_ms"]), motion, changed, turn, *pos, *q))
        if changed:
            db.execute("UPDATE route SET cross_start=1 WHERE row=?", (row-1,))
        last = (r["space"], pos, q)
    events = route/"standing_events.csv"
    if events.is_file():
        start = None
        for r in records(events):
            if r["event"] == "hold_started":
                require(start is None, "overlapping_hold_events")
                start = r
            elif r["event"] == "hold_finished":
                require(start and start["hold"] == r["hold"] and start["direction"] == r["direction"],
                        "unmatched_hold_events")
                a, b = int(start["flight_row"]), int(r["flight_row"])
                require(a <= b and float(r["elapsed_ms"])-float(start["elapsed_ms"]) >= 8000,
                        "unverified_eight_second_hold")
                first = db.execute("SELECT * FROM route WHERE row=?", (a,)).fetchone()
                require(first is not None and abs(first["elapsed"]-float(start["elapsed_ms"])) <= .01,
                        "hold_start_registration_mismatch")
                cut = start["cut"] == "true"
                if cut:
                    require(first["turn"] is not None and first["turn"] >= 165., "snap_pose_unconfirmed")
                n = 0
                for sample in db.execute("SELECT * FROM route WHERE row BETWEEN ? AND ?", (a,b)):
                    n += 1
                    require(all(abs(sample[k]-first[k]) < .001 for k in ("x","y","z")) and
                            angle(tuple(first["q"+k] for k in "xyzw"),
                                  tuple(sample["q"+k] for k in "xyzw")) < .1, "hold_pose_drift")
                require(n == b-a+1 and abs(sample["elapsed"]-float(r["elapsed_ms"])) <= .01,
                        "hold_end_registration_mismatch")
                db.execute("UPDATE route SET hold=? WHERE row BETWEEN ? AND ?", (int(r["hold"]),a,b))
                db.execute("UPDATE route SET snap=? WHERE row=?", (cut,a))
                start = None
        require(start is None, "missing_hold_end")


def ingest_route(db, route):
    register_route(db, route)
    db.executescript("""
      CREATE TABLE timeline(row INTEGER PRIMARY KEY,render_status TEXT,gpu_request TEXT);
      CREATE TABLE graph(row INTEGER PRIMARY KEY,status TEXT,submitted TEXT,
                         begin_tick TEXT,end_tick TEXT,period_ns TEXT);
      CREATE TABLE view(row INT,serial INT,ordinal TEXT,role TEXT,camera TEXT,eye TEXT,generation TEXT,
        kind TEXT,path TEXT,status TEXT,queue_id TEXT,submission_id TEXT,begin_tick TEXT,end_tick TEXT,
        period_ns TEXT, PRIMARY KEY(row,serial,ordinal)) WITHOUT ROWID;
      CREATE TABLE frame(row INTEGER PRIMARY KEY,serial INT UNIQUE,status TEXT,q INT,submit_id INT,
        period REAL,gb INT,ge INT,ticks INT,pre INT,inside INT,post INT,cross_start INT,cross_end INT,
        updates TEXT,observed TEXT,unknown TEXT,jobs TEXT,atlas_bytes INT,overlays TEXT,app_frame INT,atlas_chunks TEXT);
      CREATE UNIQUE INDEX confirmed_submit ON frame(q,submit_id);
      CREATE TABLE intervals(q INT,kind TEXT,b INT,e INT);
      CREATE INDEX scan ON intervals(q,kind,b,e);
      CREATE TABLE execution(row INT PRIMARY KEY,b INT,e INT,period REAL,ticks INT DEFAULT 0,update_ticks INT DEFAULT 0);
      CREATE TABLE cost(stage TEXT,elapsed REAL);
    """)
    db.executemany("INSERT INTO timeline VALUES(:flight_row,:render_status,:gpu_request)",
                   (r for r in records(route/"frame_timeline.csv") if r["record_type"] == "frame"))
    for r in records(route/"gpu_frame_timing.csv"):
        db.execute("INSERT INTO graph VALUES (?,?,?,?,?,?)",
                   (r["flight_row"],r["status"],r["submitted"],r["begin_tick"],r["end_tick"],r["period_ns"]))
    db.executemany("""INSERT INTO view VALUES(:flight_row,:render_serial,:ordinal,:role,:camera,:eye,
                   :generation,:kind,:path,:status,:queue_id,:submission_id,:begin_tick,:end_tick,:period_ns)""",
                   records(route/"gpu_view_rows.csv"))


def ingest_packets(db, route):
    for (row, serial), group in groupby(records(route/"gpu_pass_rows.csv"),
            key=lambda r: (int(r["flight_row"]),int(r["render_serial"]))):
        frame = next(group)
        spans = list(group)
        views = {v["ordinal"]:v for v in db.execute(
            "SELECT * FROM view WHERE row=? AND serial=?", (row,serial))}
        graph = db.execute("SELECT * FROM graph WHERE row=?", (row,)).fetchone()
        try:
            require(db.execute("SELECT 1 FROM route WHERE row=?", (row,)).fetchone(), "missing_flight_row")
            lifecycle = db.execute("SELECT render_status,gpu_request FROM timeline WHERE row=?", (row,)).fetchone()
            require(lifecycle and tuple(lifecycle) == ("complete","queued"), "incomplete_render_lifecycle")
            m = packet(frame,spans,views,graph)
        except (ValueError, TypeError, KeyError) as exc:
            db.execute("INSERT INTO frame(row,serial,status) VALUES(?,?,?)", (row,serial,str(exc)))
            continue
        pre, inside, post, cross_start, cross_end = split_graph(m.intervals, m.graph_begin, m.graph_end)
        updates = sorted(k for k in m.components if k in UPDATE)
        if frame["environment_capture_action"] == "encoded" and m.components.get("sky_probe"):
            updates.append("sky_probe")
        observed = {k:union(seq) for k,seq in m.components.items()}
        db.execute("INSERT INTO frame VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                   (row,serial,"ok",m.queue,m.submit,m.period,m.graph_begin,m.graph_end,
                    pre+inside+post,pre,inside,post,cross_start,cross_end,
                    ",".join(updates),json.dumps(observed,sort_keys=True),",".join(sorted(m.unattributed)),
                    json.dumps(m.jobs),frame.get("rtgi_atlas_resident_bytes") or None,
                    json.dumps(m.overlays) if m.overlays else None, frame.get("app_frame") or None,
                    json.dumps(m.atlas_chunks) if m.atlas_chunks else None))
        for kind, seq in (("all", m.intervals), ("update", m.updates)):
            db.executemany("INSERT INTO intervals VALUES(?,?,?,?)", ((m.queue,kind,b,e) for b,e in seq))
    orphan = db.execute("""SELECT count(*) FROM view v LEFT JOIN frame f
                          ON v.row=f.row AND v.serial=f.serial WHERE f.row IS NULL""").fetchone()[0]
    require(not orphan, "orphan_view_packets")


def ordered_windows(windows):
    prev_end = None
    for row, begin, end in windows:
        require(begin < end and (prev_end is None or begin >= prev_end), "overlapping_execution_windows")
        yield row, begin, end
        prev_end = end


def distribute(intervals, windows, add):
    """Linear ordered intersection; emit exact shares on a single queue clock."""
    windows = ordered_windows(windows)
    window = next(windows, None)
    total = assigned = 0
    for b,e in intervals:
        total += e-b
        while window and window[2] <= b:
            window = next(windows, None)
        while window and window[1] < e:
            row, wb, we = window
            amount = min(e,we)-max(b,wb)
            if amount > 0:
                add(row, amount)
                assigned += amount
            if we > e:
                break
            window = next(windows, None)
    return {"observed_ticks":total,"assigned_ticks":assigned,"unassigned_ticks":total-assigned}


def execution(db):
    # The graph observer stamps the renderer's single graphics queue. Only interpolate
    # between adjacent, positive-joined frames, and never across a queue/period change.
    db.execute("""INSERT INTO execution(row,b,e,period)
      SELECT f.row,p.ge,f.ge,f.period FROM frame f JOIN frame p ON p.row=f.row-1
      WHERE p.status='ok' AND f.status='ok' AND p.serial=f.serial-1 AND p.q=f.q
        AND p.submit_id<f.submit_id AND p.period=f.period AND p.ge<=f.gb""")
    totals = {}
    for (q,) in db.execute("SELECT DISTINCT q FROM frame WHERE status='ok'"):
        require(db.execute("SELECT COUNT(DISTINCT period) FROM frame WHERE q=?", (q,)).fetchone()[0] == 1,
                "queue_clock_period_changed")
        totals[q] = {}
        for kind, field in (("all","ticks"),("update","update_ticks")):
            seq = db.execute("SELECT b,e FROM intervals WHERE q=? AND kind=? ORDER BY b,e", (q,kind))
            windows = db.execute("""SELECT x.row,x.b,x.e FROM execution x JOIN frame f ON x.row=f.row
                                  WHERE f.q=? ORDER BY x.b""",(q,))
            def add(row, ticks):
                db.execute(f"UPDATE execution SET {field}={field}+? WHERE row=?", (ticks,row))
            totals[q][kind] = distribute(merged(seq), iter(windows), add)
    return totals


def report(db, output):
    totals = execution(db)
    reasons = Counter()
    unknowns = Counter()
    fields = ("flight_row","render_serial","space","motion","hold","snap","space_cross_start","space_cross_end",
              "status","queue","submission","period_ns","graph_begin","graph_end","submitted_union_ticks",
              "before_graph_ticks","inside_graph_ticks","after_graph_ticks","intervals_cross_graph_start",
              "intervals_cross_graph_end","submitted_updates","component_union_ticks","unattributed_paths",
              "rtgi_stage_jobs","observed_rtgi_atlas_bytes","execution_begin","execution_end","execution_ticks",
              "execution_update_ticks","execution_lower_bound_ms","shadow_overlay_passes","app_frame","shadow_atlas_chunks")
    output.mkdir(parents=True,exist_ok=True)
    with (output/"frames.csv").open("w", newline="",encoding="utf-8") as f:
        out = csv.writer(f)
        out.writerow(fields)
        for r in db.execute("""SELECT a.row,f.serial,space,motion,hold,snap,a.cross_start,a.cross_end,
          coalesce(f.status,'missing_raw_packet') AS reason,q,submit_id,f.period,gb,ge,f.ticks,
          pre,inside,post,f.cross_start,f.cross_end,updates,observed,unknown,jobs,atlas_bytes,
          x.b,x.e,x.ticks AS exe,x.update_ticks,x.ticks*x.period/1000000.0 AS ms,f.overlays,f.app_frame,f.atlas_chunks
          FROM route a LEFT JOIN frame f ON a.row=f.row LEFT JOIN execution x ON a.row=x.row ORDER BY a.row"""):
            out.writerow(r)
            reasons[r["reason"]] += 1
            unknowns.update(filter(None,(r["unknown"] or "").split(",")))
            if r["ms"] is None:
                continue
            cohorts = ["all", r["motion"]]
            if r["hold"]:
                cohorts.append("hold")
            if r["snap"]:
                cohorts.append("snap")
            if r[6]:
                cohorts.append("space_cross_start")
            if r[7]:
                cohorts.append("space_cross_end")
            if r["update_ticks"]:
                cohorts.append("observed_update")
            db.executemany("INSERT INTO cost VALUES(?,?)", ((c,r["ms"]) for c in cohorts))
    memory = db.execute("SELECT count(atlas_bytes),min(atlas_bytes),max(atlas_bytes) FROM frame").fetchone()
    overlay_counts = Counter()
    for (attempts,) in db.execute("SELECT overlays FROM frame WHERE overlays IS NOT NULL"):
        for overlay in json.loads(attempts):
            overlay_counts.update(overlay["cascades"] if "cascades" in overlay else [overlay["cascade"]])
    atlas_chunks = sum(len(json.loads(chunks)) for (chunks,) in
                       db.execute("SELECT atlas_chunks FROM frame WHERE atlas_chunks IS NOT NULL"))
    results = summary(db)
    for key,v in results.items():
        v["rows_over_6_ms"] = db.execute("SELECT count(*) FROM cost WHERE stage=? AND elapsed>6",
                                         (key,)).fetchone()[0]
    return {"scope":"Lower bound on confirmed lighting GPU intervals. Each execution window is "
            "[previous Graph end, current Graph end) on adjacent verified frames of the same queue. "
            "Raw submit ownership and Graph crossing lengths are retained separately. Percentiles use "
            "nearest rank on per-window unions. All route rows are included, without foreground filtering.",
            "complete_package_budget":"unestablished","uncovered":GAPS,
            "update_scope":"Positive producer activity. Untagged optional updates remain unknown.",
            "clock_scope":"The native collector confirms one submission on one graphics queue per "
            "source row. Other queues lack a Graph anchor. Clock conservation covers accepted rows only.",
            "attribution_scope":"Named unattributed paths lack independent attribution. Their work may "
            "already lie inside a counted producer envelope. Primary-camera shading is never charged wholesale.",
            "absent_components":"An absent component key is unobserved. Component costs overlap.",
            "shadow_overlay_coverage":{f"c{cascade}":({"positive_passes":overlay_counts[cascade]} if cascade in overlay_counts
                else {"status":"unobserved"}) for cascade in (2,3)},
            "shadow_overlay_scope":"A recorded private C2/C3 pass includes its clear and any encoded draws, "
            "including optical fallback attempts. Successful optical selection and the receiver-table queue "
            "uploads have separate evidence.",
            "shadow_atlas_coverage":{"confirmed_spans":atlas_chunks} if atlas_chunks else {"status":"unobserved"},
            "shadow_atlas_scope":"The encoder envelope includes recorded clear, compaction, indirect copies, "
            "private raster, and timestamp resolve/readback. CPU attempt and receiver upload receipts are "
            "joined by verify_shadow_atlas_attribution.py.",
            "frame_status":reasons, "execution_cohorts":results, "clock_conservation":totals,
            "observed_rtgi_memory":{"covered_rows":memory[0],"min_resident_texel_bytes":memory[1],
                "max_resident_texel_bytes":memory[2],"complete_package_plateau":"unestablished"},
            "unattributed_path_frame_counts":unknowns}


def analyze(route, output):
    with closing(sqlite3.connect("")) as db:
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA cache_size=-8192")
        db.execute("PRAGMA temp_store=FILE")
        ingest_route(db, route)
        ingest_packets(db, route)
        data = report(db, output)
    sources = [route/f for f in ("flight.csv","frame_timeline.csv","gpu_frame_timing.csv",
                                 "gpu_pass_rows.csv","gpu_view_rows.csv","standing_events.csv")]
    sources += [route.parent/f for f in ("measurement.json","viewer-config.json","binary.json","inputs.json")]
    provenance = {}
    for path in sources:
        if path.is_file():
            with path.open("rb") as source:
                provenance[path.name] = hashlib.file_digest(source,"sha256").hexdigest()
    data["measurement_mode"] = "allocator_diagnostics" if (route/"lighting_allocator.jsonl").exists() else "timestamp_capture"
    data["allocator_scan_active"] = data["measurement_mode"] == "allocator_diagnostics"
    data["route"] = str(route.resolve())
    data["source_sha256"] = provenance
    measurement = route.parent/"measurement.json"
    if measurement.is_file():
        receipt = json.loads(measurement.read_text(encoding="utf-8-sig"))
        data["recorded_binary"] = {k:receipt.get(k) for k in ("commit","viewer_sha256")}
    return data


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("route",type=Path)
    ap.add_argument("output",type=Path)
    ap.add_argument("--require-shadow-overlay", choices=("c2","c3"), action="append", default=[],
                    help="Fail after writing the report if this cascade has no confirmed positive pass")
    args = ap.parse_args()
    try:
        data = analyze(args.route,args.output)
    except (OSError, ValueError, KeyError, sqlite3.Error) as exc:
        ap.exit(2, f"{args.route}: {exc}\n")
    (args.output/"report.json").write_text(json.dumps(data,indent=2,allow_nan=False)+"\n", encoding="utf-8")
    for cascade in args.require_shadow_overlay:
        if "positive_passes" not in data["shadow_overlay_coverage"][cascade]:
            ap.exit(1, f"{args.route}: no confirmed positive private {cascade.upper()} pass\n")
