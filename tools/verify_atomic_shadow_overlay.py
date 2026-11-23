"""Verify submitted C2/C3 commands for a Coastal B capture (CPU replay only).

Usage: python tools/verify_atomic_shadow_overlay.py CASE OUTPUT --source FULL_GIT_SHA
OUTPUT receives the input hashes, package ledger, and per-attempt receipts.
"""
import argparse
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re

from lighting_package_ledger import SHADOW_OVERLAY, analyze, bounds, records, require

OPTICS = re.compile(r"\b(?:DEBUG|INFO) mundus_viewer::render::shadow_lod::tile_runtime::optics: (.+)")
ANCHOR = re.compile(r"\bINFO mundus_viewer::render::shadow_lod::depth_probe::standing: "
                    r"c3_still_extract flight_row=(\d+) mesh_frame=\d+ app_frame=(\d+)$")
EVENTS = {
    "prepared dormant cooked sun optical table": "prepare",
    "cooked sun optical overlay stayed dormant and discarded its encoder": "discard",
    "cooked sun optical overlay stayed dormant": "legacy_reject",
    "cooked sun overlay source membership was no longer current": "membership_reject",
    "cooked sun optical overlay layer recorded": "layer",
    "cooked sun optical C2/C3 selection armed": "armed",
}
CASCADES = {f"per_view_shadow_pass/shadow_directional_light_0_cascade_{n}": n for n in (2, 3)}


def read_log(lines):
    anchors = []
    events = defaultdict(list)
    for line in lines:
        a = ANCHOR.search(line.rstrip())
        if a:
            anchors.append(tuple(map(int, a.groups())))
        m = OPTICS.search(line)
        if not m:
            continue
        message, sep, fields = m[1].partition(" frame=")
        if message not in EVENTS:
            continue
        require(sep, "malformed optical event: " + message)
        frame = int(fields.split()[0])
        event = {"kind": EVENTS[message]}
        for key, val in re.findall(r"\b(\w+)=(\d+|[A-Za-z]+)\b", fields):
            event[key] = int(val) if val.isdigit() else val
        for key, val in re.findall(r"\b(texture|overlay)=TextureId\((\d+)\)", fields):
            event[key] = int(val)
        if a := re.search(r"\batlas=\((\d+), TextureId\((\d+)\)\)", fields):
            event["generation"], event["atlas_texture"] = map(int, a.groups())
        if a := re.search(r"\battempted=\[(\d+), (\d+)\]", fields):
            event["attempted"] = list(map(int, a.groups()))
        events[frame].append(event)
    return anchors, events


def register(headers, timeline, anchors):
    """Main Last advances FrameCount once, then each RenderApp extraction latches one serial.

    SubApps::update (also renderer_extract in pipelined mode) extracts once per main update.
    GlobalsPlugin copies the same MainWorld FrameCount in that extraction. The standing
    probe reads it directly. Refuse interpolation without the entire extraction census.
    """
    pairs = {}
    for row, r in headers.items():
        if r.get("app_frame"):
            frame = int(r["app_frame"])
            require(frame not in pairs, "duplicate direct app frame")
            pairs[frame] = row
    for row, frame in anchors:
        require(row in headers and pairs.get(frame, row) == row and
                all(f == frame or v != row for f, v in pairs.items()), "conflicting standing anchor")
        pairs[frame] = row
    n = len(headers)
    if n and all(r.get("app_frame") for r in headers.values()):
        return pairs, "direct extracted MainWorld FrameCount"
    if (not pairs or set(headers) != set(range(1, n+1)) or
            any(int(timeline[k]) != n for k in ("game_rows", "extract_observed")) or
            any(int(timeline[k]) for k in ("extract_zero", "extract_repeated", "extract_mismatch",
                                           "game_writer_dropped", "render_writer_dropped")) or
            any(not r["render_serial"] for r in headers.values())):
        return pairs, "direct observations only"
    offset = {frame-int(headers[row]["render_serial"]) for frame, row in pairs.items()}
    require(len(offset) == 1, "inconsistent measured extractor clocks")
    delta, = offset
    first_serial = int(headers[1]["render_serial"])
    if any(int(headers[row]["render_serial"]) != first_serial+row-1 for row in range(1, n+1)):
        return pairs, "direct observations only"
    require(0 <= first_serial+delta <= first_serial+n-1+delta < 2**32, "frame counter wrap")
    return {int(r["render_serial"])+delta: row for row, r in headers.items()}, "anchored contiguous extraction"


def check_attempt(events, raw, generation=None):
    kinds = [e["kind"] for e in events]
    require(kinds.count("prepare") == 1 and kinds[0] == "prepare", "missing or duplicate preparation")
    prep = events[0]
    require(min(prep["proven_opaque_c2"], prep["proven_opaque_c3"], prep["atlas_texture"],
                prep["generation"], prep["overlay"]) > 0, "incomplete paired preparation")
    if kinds[-1] == "legacy_reject" and raw:
        require(events[-1]["expected"] == events[-1]["observed"] == prep["generation"],
                "legacy rejection generation mismatch")
        return "rejected_with_submitted_replay"
    if kinds == ["prepare", "membership_reject"]:
        require(not raw, "replay on failed membership")
        return "membership_reject"
    if kinds == ["prepare", "discard"]:
        e = events[-1]
        require(e["expected"] == e["observed"] == prep["generation"] and len(e["attempted"]) == 2
                and e["elapsed_us"] == e["encode_us"]+e["discard_us"] and e.get("reason"),
                "discard generation or CPU receipt mismatch")
        require(not raw, "replay on discarded encoder")
        return "discard"
    require(kinds == ["prepare", "layer", "layer", "armed"], "missing or conflicting outcome")
    c2, c3, armed = events[1:]
    require((c2["layer"], c3["layer"]) == (armed["c2_layer"], armed["c3_layer"])
            and c2["layer"] != c3["layer"] and c2["texture"] == c3["texture"] == armed["overlay"]
            and armed["overlay"] == prep["overlay"] and armed["atlas_texture"] == prep["atlas_texture"]
            and armed["generation"] == prep["generation"] and armed["submission"] > 0
            and min(c2["excluded"], c3["excluded"]) > 0, "armed CPU receipt mismatch")
    require(raw == ["shadow_overlay_pair"] and generation == armed["generation"],
            "armed pair count, owner or generation mismatch")
    return "armed"


def physical_frame(f, views, raw):
    require(sorted(CASCADES[v["path"]] for v in views) == [2, 3], "ordinary C2/C3 absent or ambiguous")
    identity = {(v["camera"], v["eye"]) for v in views}
    require(len(identity) == 1 and all(v["status"] == "confirmed_view" and v["kind"] == "render"
            and (v["render_serial"], v["queue_id"], v["submission_id"]) ==
                (f["render_serial"], f["queue"], f["submission"])
            and int(f["graph_begin"]) <= bounds(v)[0] < bounds(v)[1] <= int(f["graph_end"])
            for v in views), "unconfirmed ordinary camera/submission")
    camera, eye = next(iter(identity))
    overlays = json.loads(f["shadow_overlay_passes"] or "[]")
    require(len(overlays) == len(raw) and all(o["camera"] == int(camera) and o["eye"] == int(eye)
            and int(f["graph_begin"]) <= o["begin_tick"] < o["end_tick"] <= int(f["graph_end"])
            for o in overlays), "overlay physical owner or clock mismatch")
    require(all(o["begin_tick"] >= max(bounds(v)[1] for v in views) for o in overlays),
            "overlay timestamp precedes ordinary shadows")
    return {"camera":camera, "eye":eye, "ordinary":[{"path":v["path"], "ticks":bounds(v)} for v in views],
            "physical_overlays":overlays}


def verify(case, output, source):
    def data(path):
        return json.loads(path.read_text(encoding="utf-8-sig"))
    route = case/"route"
    case_info = data(case/"optical-case.json")
    run = data(case/"measurement.json")
    require(case_info["case"] == "B" and case_info["revoke"] is False and
            run["commit"] == case_info["source"] == source and re.fullmatch("[a-f0-9]{40}", source)
            and run["process_exit"] == 0 and not run["collector_failure"]
            and case_info["binary_sha256"].lower() == run["viewer_sha256"].lower(), "wrong B binary or capture")
    require(data(route/"flight_setup.json")["profile"] == "valley-still", "wrong route profile")
    package = analyze(route, output)
    frames = {int(f["flight_row"]): f for f in records(output/"frames.csv")}
    require({f["space"] for f in frames.values()} == {"coastal-highlands"}, "wrong coastal space")
    headers, raw = {}, defaultdict(list)
    for s in records(route/"gpu_pass_rows.csv"):
        row = int(s["flight_row"])
        if s["record"] == "frame":
            require(row not in headers, "duplicate packet")
            headers[row] = s
        elif s["pending_owner"] in SHADOW_OVERLAY or s["path"].rsplit("/", 1)[-1] in SHADOW_OVERLAY:
            raw[row].append(s)
    with (case/"viewer.stderr.log").open(encoding="utf-8-sig") as f:
        anchors, events = read_log(f)
    timeline, = (r for r in records(route/"frame_timeline.csv") if r["record_type"] == "summary")
    mapping, method = register(headers, timeline, anchors)
    ordinary = defaultdict(list)
    for v in records(route/"gpu_view_rows.csv"):
        if v["role"] == "main_eye" and v["path"] in CASCADES:
            ordinary[int(v["flight_row"])].append(v)
    output.mkdir(parents=True, exist_ok=True)
    counts, reasons = Counter(), Counter()
    physical = Counter(s["pending_owner"] for ss in raw.values() for s in ss)
    mapped_rows = set()
    prior = {}
    for row, f in sorted(frames.items()):
        if f["status"] != "ok":
            continue
        queue, submission, begin, end = map(int, (f["queue"], f["submission"], f["graph_begin"], f["graph_end"]))
        if queue in prior:
            last_submit, last_tick = prior[queue]
            require(submission > last_submit and begin >= last_tick, "nonmonotonic submitted Graph clock")
        prior[queue] = submission, end
    with (output/"attempts.jsonl").open("w", encoding="utf-8") as out:
        for frame, ev in sorted(events.items()):
            row = mapping.get(frame)
            record = {"app_frame": frame, "flight_row": row, "events": ev}
            try:
                require(row is not None, "missing extraction bridge")
                mapped_rows.add(row)
                f = frames[row]
                record.update(render_serial=f["render_serial"], queue=f["queue"], submission=f["submission"],
                              packet_status=f["status"], raw_owners=[s["pending_owner"] for s in raw[row]])
                require(f["status"] == "ok", "uncovered raw packet: " + f["status"])
                record.update(physical_frame(f, ordinary[row], raw[row]))
                overlays = record["physical_overlays"]
                verdict = check_attempt(ev, record["raw_owners"], overlays[0]["atlas_generation"] if overlays else None)
            except (KeyError, ValueError) as exc:
                verdict = "unverified"
                reasons[str(exc)] += 1
                record["reason"] = str(exc)
            counts[verdict] += 1
            out.write(json.dumps(record | {"result": verdict})+"\n")
    orphan = sorted(row for row, ss in raw.items() if ss and row not in mapped_rows)
    passed = bool(counts["discard"] and not counts["rejected_with_submitted_replay"] and not reasons and not orphan)
    extra = {}
    for p in (case/"viewer.stderr.log", case/"optical-case.json", route/"flight_setup.json"):
        with p.open("rb") as f:
            extra[p.name] = hashlib.file_digest(f, "sha256").hexdigest()
    report = {"passed": passed, "case": str(case.resolve()), "source": source, "binary_sha256": case_info["binary_sha256"],
              "inputs_sha256": case_info["inputs_sha256"], "sha256": package["source_sha256"] | extra,
              "registration": method, "standing_anchors_flight_row_app_frame": anchors,
              "registered_rows":len(mapping), "route_rows":len(frames), "frame_status":package["frame_status"],
              "event_frames":len(events), "outcomes":counts, "unverified_reasons":reasons,
              "accepted_pair_path":"observed" if counts["armed"] else "unobserved",
              "discard_path":"observed" if counts["discard"] else "unobserved",
              "stock_camera_scope":"Prepared receiver is restricted to Upload.eye (surface.main_camera); "
                                   "both live ordinary cascade passes must register the same unique main eye.",
              "tagged_raw_spans":physical, "unmatched_tagged_rows":orphan,
              "scope":"Submitted encoder intervals only. The package ledger independently joins all physical spans and "
                      "camera envelopes. Stock C2/C3 must be positive on the same main eye and confirmed queue submit. "
                      "The selection log submission is the tile producer serial. Missing/partial packets cannot establish "
                      "absence. D32 optical quality, driver work, direct uploads and other queues are outside this check."}
    (output/"atomic-overlay.json").write_text(json.dumps(report, indent=2)+"\n", encoding="utf-8")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--source", required=True)
    args = parser.parse_args()
    result = verify(args.case, args.output, args.source)
    print(json.dumps({k:result[k] for k in ("passed", "registration", "event_frames", "outcomes",
                                            "unverified_reasons", "tagged_raw_spans")}, indent=2))
    raise SystemExit(0 if result["passed"] else 1)
