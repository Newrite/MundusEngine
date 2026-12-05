"""Qualify matched Coastal West directional shadow captures from native receipts."""

import argparse
import ast
from collections import Counter, defaultdict
import csv
import json
import math
from pathlib import Path
import re

import numpy as np


ARMS = ("A", "B", "A2")
SCOPES = ("main_c2", "main_c3", "other_c2", "other_c3")
COUNTS = (
    "queued", "ready_static", "instances", "indexed_triangles", "source_indexed_triangles",
    "replaced_static", "replaced_instances", "unready_static", "unsupported_static",
    "other_unbatchable", "standard_mask_instances", "standard_mask_indexed_triangles",
    "batchable_bins", "multidraw_sets", "nonmesh_bins",
)
ROSTER_COUNTS = tuple(key for key in COUNTS if key not in (
    "indexed_triangles", "replaced_static", "replaced_instances",
))


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def rows(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream)


def one(matches, name):
    values = list(matches)
    require(len(values) == 1, f"expected one {name}, found {len(values)}")
    return values[0]


def bound_geometry(route, frame):
    handles = defaultdict(set)
    bound = {}
    for filename in ("meshes.csv", "mesh-draw-lods.csv"):
        for row in rows(route / filename):
            if not (row["mesh_handle"] and row["mesh"] and row["lod"]):
                continue
            tier = (row["mesh"], int(row["lod"]))
            handles[row["mesh_handle"]].add(tier)
            if filename == "mesh-draw-lods.csv" and int(row["frame"]) <= frame:
                key = (row["space"], row["root"], row["draw"])
                bound[key] = (*tier, int(row["instances"]))
    require(bound, "missing stock color source-binding ledger")
    # The ledger identifies source bindings. It is not a color draw census.
    return handles, Counter(bound.values())


def caster_roster(path, frame, handles):
    census_frame, direct_batches, members = read(path)
    require(census_frame == frame, "caster census and D32 flight rows differ")
    require(members, "empty caster census")
    counts = Counter(row["kind"] for row in members)
    keys = Counter((row["kind"], row["key"]) for row in members if row["key"])
    missing = Counter(row["kind"] for row in members if not row["key"])
    duplicate = Counter()
    for (kind, _), occurrences in keys.items():
        if occurrences > 1:
            duplicate[kind] += occurrences
    if missing or duplicate:
        return direct_batches, None, counts, {"unidentified_rows": missing, "duplicate_rows": duplicate}
    roster = {}
    for row in members:
        key = (row["kind"], row["key"])
        source, effective = row["source"], row["effective"]
        if row["kind"] == "rigid":
            source = one(handles[source], "source authored tier")
            effective = one(handles[effective], "effective authored tier")
        else:
            require(source == effective, "unresolved non-rigid caster replacement")
            source = effective = None  # Stable authored draw/pose key names this member.
        roster[key] = (source, effective, row["instances"], row["mask"])
    return direct_batches, roster, counts, {"unidentified_rows": {}, "duplicate_rows": {}}


def native_views(route, frame):
    captures = [
        row for row in rows(route / "shadow-cascade-workload.csv")
        if int(row["flight_row"]) == frame and row["record_type"] == "view"
        and row["light_kind"] == "directional" and row["subview"] in ("2", "3")
    ]
    views = {}
    for row in captures:
        scope = f"{row['view_kind']}_c{row['subview']}"
        require(scope in SCOPES and scope not in views, f"unexpected or duplicate view {scope}")
        require(row["phase_present"] == row["direct"] == "true" and row["occlusion"] == "false"
                and row["pending_entities"] == row["omitted_mesh_bins"] == "0"
                and row["mask_bypass"] == "false",
                f"{scope} lacks a complete direct stock phase")
        views[scope] = row
    require(set(views) == set(SCOPES), "missing main or linked mirror C2/C3")
    gpu = [
        row for row in rows(route / "gpu_view_rows.csv")
        if int(row["flight_row"]) == frame and row["status"] == "confirmed_view"
        and int(row["end_tick"]) > int(row["begin_tick"])
    ]
    joins = {}
    for scope, view in views.items():
        expected = f"shadow_directional_light_0_cascade_{view['subview']}"
        if scope.startswith("other"):
            expected += "_mirror_scissor"
        joins[scope] = one(
            (row for row in gpu if row["camera"] == view["camera"]
             and row["path"].rsplit("/", 1)[-1] == expected), f"physical GPU pass for {scope}",
        )
    joins["main_prepass"] = one(
        (row for row in gpu if row["camera"] == views["main_c3"]["camera"]
         and row["path"] == "early deferred prepass"), "physical main deferred prepass",
    )
    epoch = {tuple(row[key] for key in ("render_serial", "queue_id", "submission_id"))
             for row in joins.values()}
    epoch = one(epoch, "common physical submission epoch for all matched passes")
    require(all(epoch), "missing physical submission ID")
    return views, epoch


def capture(root):
    launch = read(root / "launch.json")
    require(read(root / "exit.json")["exit_code"] == 0, "viewer exited with an error")
    binary = launch["binary"]
    require(binary and all(binary[k]["sha256"] for k in ("viewer", "dll")), "missing binary pin")
    config = read(root / "config.json")
    log = (root / "viewer.stderr.log").read_text(encoding="utf-8-sig")
    adapter = one(set(re.findall(r"(AdapterInfo \{[^\r\n]+\})", log)), "render adapter")
    require(all(needle in log for needle in (
        "mode=DLAA render=3440x1440 output=3440x1440",
        "terrain flight completed",
    )) and "backend: Vulkan" in adapter and not re.search(r"\bERROR\b|panicked at", log),
            "native Vulkan/DLAA optical hold did not complete")
    mesh_frame, shadow_view, width, height, clip = one(re.findall(
        r"c3_depth_probe_issue frame=(\d+).*?view=([^ ]+).*?size=(\d+)x(\d+) clip_from_world=(\[.*?\])", log,
    ), "stock C3 D32 request")
    frame, app_frame = one(
        ((int(row), int(app)) for row, mesh, app in re.findall(
            r"c3_still_extract flight_row=(\d+) mesh_frame=(\d+) app_frame=(\d+)", log,
        ) if mesh == mesh_frame), "standing capture linked to its D32 request",
    )
    width, height, clip = int(width), int(height), json.loads(clip)
    require(re.search(rf"c3_depth_probe_saved frame={mesh_frame}\b", log), "stock C3 D32 was not saved")
    route = root / "route"
    flight = list(rows(route / "flight.csv"))
    hold = {row["event"]: int(row["flight_row"]) for row in rows(route / "standing_events.csv")}
    require(hold["hold_started"] <= frame < hold["hold_finished"]
            and flight[frame - 1]["guard"] == "stationary", "D32 frame missed the stationary hold")
    pose = [flight[frame - 1]["actual_" + key] for key in ("x", "y", "z", "qx", "qy", "qz", "qw")]
    handles, bound = bound_geometry(route, int(mesh_frame))
    direct_batches, roster, caster_counts, identity = caster_roster(root / "settled.casters.json", frame, handles)
    views, epoch = native_views(route, frame)
    counts = {scope: {field: int(row[field]) for field in COUNTS} for scope, row in views.items()}
    require(caster_counts["rigid"] == counts["main_c3"]["ready_static"],
            "main C3 direct rigid census and view totals differ")
    require((root / "settled.png").stat().st_size > 0, "missing settled main-eye screenshot")
    depth = np.fromfile(root / "c3-depth.d32", dtype="<u4")
    require((width, height) == (2048, 2048) and len(depth) == width * height
            and np.all(depth <= 0x3f800000) and np.any(depth),
            "stock C3 D32 extent or depth words are invalid")
    # Directional light's stock orthographic reverse-Z depth row points toward the sun.
    require(len(clip) == 16 and all(map(math.isfinite, clip)), "invalid directional clip transform")
    light = [clip[2], clip[6], clip[10]]
    require(math.hypot(*light) > 0, "degenerate directional light depth row")
    elevation = math.degrees(math.asin(light[1] / math.hypot(*light)))
    receipts = re.findall(
        r"main C3 near receiver refinement frame=(\d+) nominated=(\d+) admitted=(\d+) "
        r"added_index_references=(\d+) app_frame=(\d+) view=(Some\([^)]+\)|None) "
        r"status=(\w+) fitting_groups=(\d+) proved_groups=(\d+)", log,
    )
    receipt = None
    if receipts:
        _, nominated, admitted, indices, receipt_app, view, status, fitting, proved = one(
            (r for r in receipts if r[0] == mesh_frame), "current refinement receipt",
        )
        require(int(receipt_app) == app_frame and view == f"Some({shadow_view})",
                "refinement receipt missed the physical app frame or shadow view")
        receipt = dict(status=status, nominated=int(nominated), fitting=int(fitting),
                       proved=int(proved), admitted=int(admitted), added_index_references=int(indices))
    mirror_draws = None
    if launch.get("receiver_fixture_sha256"):
        phases, tiers = one((
            (phases, tiers) for app, camera, eye, phases, tiers in re.findall(
                r"stock planar static indexed draws recorded app_frame=(\d+) camera=(\d+) eye=(\d+)"
                r".*? phases=(\[.*\]) tiers=(\[.*\])", log,
            ) if (int(app), camera, eye) == (app_frame, views["other_c3"]["camera"], views["main_c3"]["camera"])
        ), "same-frame physical planar color tier receipt")
        mirror_draws = {"phases": ast.literal_eval(phases), "substituted_tiers": sorted(ast.literal_eval(tiers))}
        require(any(counts[0] > 0 for _, counts in mirror_draws["phases"]),
                "same-frame planar receipt recorded no static indexed draws")
    summary = dict(
        pin=[binary["source"], binary["tree"], binary["viewer"]["sha256"], binary["dll"]["sha256"]],
        adapter=adapter,
        category=[launch["category_index_sha256"], launch["category_payload_sha256"]],
        flight_row=frame, mesh_frame=int(mesh_frame), app_frame=app_frame, shadow_view=shadow_view,
        pose=pose, clip=clip, sun_elevation_degrees=elevation, epoch=epoch,
        counts=counts, refinement=receipt, bound_groups=sum(bound.values()), caster_identity=identity,
        main_camera=views["main_c3"]["camera"], mirror_camera=views["other_c3"]["camera"],
        physical_planar_color=mirror_draws, fixture_sha256=launch.get("receiver_fixture_sha256"),
        split_far_m=[float(views[scope]["far_bound"]) for scope in ("main_c2", "main_c3")],
    )
    return dict(config=config, launch=launch, summary=summary,
                bound=bound, roster=roster, direct_batches=direct_batches, depth=depth)


def depth_changes(a, b):
    return dict(
        words_changed=int(np.count_nonzero(a != b)),
        clear_occupancy_changed=int(np.count_nonzero((a == 0) != (b == 0))),
        max_abs_depth=float(np.max(np.abs(a.view("<f4") - b.view("<f4")))),
    )


def shared_inputs(a, b):
    for field in ("pin", "adapter", "category", "pose", "clip", "split_far_m", "fixture_sha256"):
        require(a["summary"][field] == b["summary"][field], f"arms mismatch on {field}")
    # Compare launch arguments and mode keys, ignoring the per-arm output destinations.
    def inputs(launch):
        args = launch["args"]
        headless = args[:1] == ["--headless"]
        if headless:
            args = args[1:]
        require(len(args) % 2 == 0, "expected named launch arguments with values")
        commands = [(key, value) for key, value in zip(args[::2], args[1::2])
                    if key not in ("--config", "--terrain-flight-route")]
        writes = {"MUNDUS_C3_DEPTH_PROBE", "MUNDUS_C3_VALLEY_STILL_PNG", "MUNDUS_C3_MASK_D32",
                  "MUNDUS_C3_RECEIVER_FIXTURE"}
        return headless, commands, {name: value for name, value in launch["environment"].items() if name not in writes}
    require(inputs(a["launch"]) == inputs(b["launch"]), "arms differ in launch inputs")


def compare(data, mode, report):
    a, b, repeat = (data[name] for name in ARMS)
    aa, bb, rr = (sample["summary"] for sample in (a, b, repeat))
    report["depth"] = {"A_A2": depth_changes(a["depth"], repeat["depth"]),
                       "A_B": depth_changes(a["depth"], b["depth"])}
    for peer in (b, repeat):
        shared_inputs(a, peer)
    configs = [sample["config"] for sample in (a, b, repeat)]
    shadows = [config["static_shadow_lod"] for config in configs]
    policies = [shadow.get("near_receiver_refinement") for shadow in shadows]
    switches = [shadow.get("independent_resident_lods", False) for shadow in shadows]
    for shadow in shadows:
        shadow.pop("near_receiver_refinement", None)
        shadow.pop("independent_resident_lods", None)
    require(configs[0] == configs[1] == configs[2], "unmatched viewer settings")
    require(all(shadow["primary_c3_lod_before_queue"] and shadow["far_cascade_lods"] for shadow in shadows),
            "ordinary primary and far map configuration is missing")
    require(all(all(shadow.get(key) is None for key in (
        "cooked_restore", "cooked_c2_restore", "cooked_upload", "selected_opaque_c3", "forest_shadow_packet",
    )) for shadow in shadows), "capture used a cooked or packet shadow route")
    require(report["depth"]["A_A2"]["words_changed"] == 0, "A/A2 stock C3 D32 differs")
    require(aa["counts"] == rr["counts"] and a["bound"] == repeat["bound"],
            "A/A2 stock phase or color source-binding control differs")
    require(a["direct_batches"] == b["direct_batches"] == repeat["direct_batches"],
            "main C3 batchable stock submission changed")
    require(a["bound"] == b["bound"], "stock color source tier histogram changed")
    require(aa["physical_planar_color"] == bb["physical_planar_color"] == rr["physical_planar_color"],
            "physical planar color counts or authored tier substitutions changed")
    report["changed_counts"] = {
        scope: {field: after[field] - before[field] for field in COUNTS if after[field] != before[field]}
        for scope in SCOPES
        for before, after in [(aa["counts"][scope], bb["counts"][scope])]
    }
    if mode == "ordinary":
        require(switches == [False, True, False] and policies == [None] * 3, "wrong ordinary A/B/A2 flags")
        require(not any(x["refinement"] for x in (aa, bb, rr)), "unexpected near-receiver receipt")
        require(all(aa["counts"][scope]["replaced_static"] > 0 for scope in SCOPES),
                "ordinary control lacks physical coarser substitutions")
        changed = changed_casters(a, b, repeat, report)
        differences = []
        if any(report["changed_counts"].values()):
            differences.append("physical directional counts")
        if changed:
            differences.append("actual primary C3 caster tiers")
        if report["depth"]["A_B"]["words_changed"]:
            differences.append("stock C3 D32 words")
        require(not differences, "ordinary B differs in " + ", ".join(differences))
        return "ordinary_parity_confirmed"

    require(switches == [True] * 3 and policies[0] is None and policies[1] and policies[2] is None,
            "near receiver must be the only changed policy")
    require(all(abs(x["sun_elevation_degrees"] - 5) < 0.001 for x in (aa, bb, rr)),
            "physical C3 transform did not reach five degrees")
    require(aa["refinement"] is None and rr["refinement"] is None and bb["refinement"] is not None,
            "missing or out-of-frame B refinement receipt")
    policy = policies[1]
    near, far = policy["receiver_depth_m"]
    c2_far, c3_far = bb["split_far_m"]
    # Bevy's fixed directional cascade overlap for this matched West recipe.
    require(0.8 * c2_far < near < far < c3_far, "authored receiver span escaped the current C3 split")
    require(all(aa["counts"][scope] == bb["counts"][scope] for scope in SCOPES if scope != "main_c3"),
            "main C2 or linked mirror C2/C3 counts changed")
    before, after = (summary["counts"]["main_c3"] for summary in (aa, bb))
    require(all(before[field] == after[field] for field in ROSTER_COUNTS),
            "main C3 unchanged source, masks or draw roster did not match")
    receipt = bb["refinement"]
    require(receipt["status"] == "prepared", f"receiver proof refused: {receipt['status']}")
    admitted, charged = receipt["admitted"], receipt["added_index_references"]
    require(0 <= admitted <= receipt["proved"] <= receipt["fitting"] <= receipt["nominated"]
            <= policy["max_groups"] and 0 <= charged <= policy["max_added_index_references"],
            "receiver receipt violates the authored caps or admission stages")
    require(admitted > 0 and charged > 0, "receiver proof prepared but admitted no positive bounded work")
    require(3 * (after["indexed_triangles"] - before["indexed_triangles"]) == charged,
            "main C3 index references disagree with the admission receipt")
    report["receiver_span_m"] = [near, far]
    # This marker permits independent negative optical diagnosis. The strict
    # geometry verdict still requires every caster identity below.
    report["matched_receiver_projection_inputs"] = True
    changed = changed_casters(a, b, repeat, report)
    require(len(changed) == admitted, "physical caster count disagrees with the admission receipt")
    for key in changed:
        source, old, members, mask = a["roster"][key]
        new_source, target, new_members, new_mask = b["roster"][key]
        require(key[0] == "rigid" and not mask and not new_mask and source == new_source and members == new_members
                and source[0] == old[0] == target[0] and target[1] < old[1],
                "changed caster is not an exact ready opaque authored refinement")
    report["missing_evidence"] = [
        "Per-group world bounds and matched receiver-footprint attestations are unavailable.",
        "Main color source bindings and GPU prepass submission match. Main color per-draw tier counts are unavailable.",
    ]
    if not bb["fixture_sha256"]:
        report["missing_evidence"].append("This route has no matched main-eye opaque depth and HDR receiver pair.")
    return "near_geometry_confirmed_receiver_optics_pending"


def changed_casters(a, b, repeat, report):
    incomplete = {
        arm: sample["summary"]["caster_identity"]
        for arm, sample in zip(ARMS, (a, b, repeat))
        if sample["roster"] is None
    }
    require(not incomplete, f"unresolved C3 caster identity: {json.dumps(incomplete, sort_keys=True)}")
    require(a["roster"] == repeat["roster"], "A/A2 stock caster control differs")
    require(a["roster"].keys() == b["roster"].keys(), "physical primary C3 caster membership changed")
    changed = [key for key, old in a["roster"].items() if old != b["roster"][key]]
    report["changed_casters"] = len(changed)
    return changed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="directory containing A, B, A2 capture arms")
    parser.add_argument("mode", choices=("ordinary", "receiver"))
    args = parser.parse_args()
    report = {"mode": args.mode, "arms": {}}
    try:
        data = {}
        for name in ARMS:
            try:
                data[name] = capture(args.root / name)
                report["arms"][name] = data[name]["summary"]
            except (ValueError, OSError, KeyError, IndexError) as error:
                raise ValueError(f"{name}: {error}") from error
        report["status"] = compare(data, args.mode, report)
    except (ValueError, OSError, KeyError, IndexError) as error:
        report.update(status="not_confirmed", error=str(error))
    output = args.root / "qualification.json"
    output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"{report['status']}: {report.get('error', output)}")
    return int(report["status"] == "not_confirmed")


if __name__ == "__main__":
    raise SystemExit(main())
