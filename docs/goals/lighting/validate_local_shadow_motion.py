"""Verify matched opaque receivers and actual submitted stock local shadow phases."""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
import re

from validate_local_spot_fixture import HDR_VALUE, HDR_WORLD, field, log_lines, require


def pair(lines, record):
    submission = record["submission"]
    key = f"viewport_hdr id={submission['request']} frame={submission['frame']} "
    rows = [line for line in lines if key in line]
    require(len(rows) == 2, f"{record['stage']}: incomplete submitted HDR pair")
    result = []
    for role, point in zip(("receiver", "control"), record["receiver_points"]):
        line = next((row for row in rows if field(row, "role") == role), "")
        match_world = HDR_WORLD.search(line)
        match_color = HDR_VALUE.search(line)
        eye = re.search(r"eye_position=Vec3\(([^)]+)\)", line)
        require(line and field(line, "status") == "matched_opaque_depth"
                and match_world and match_color and eye,
                f"{record['stage']}: {role} did not sample the opaque wall")
        world = tuple(map(float, match_world[1].split(",")))
        color = json.loads(match_color[1])
        require(math.dist(world, point) < 0.05 and len(color) == 4 and all(map(math.isfinite, color)),
                f"{record['stage']}: {role} moved from the authored wall patch")
        require(math.dist(tuple(map(float, eye[1].split(","))), (0, 1.7, 0)) < 0.001
                and math.isclose(float(field(line, "exposure")), 2**-2 / 1.2, rel_tol=1e-5),
                f"{record['stage']}: eye or exposure changed")
        result.append(color[:3])
    return result


def validate(fixture, receipt, lines, mode):
    stages = receipt["completed_stages"]
    specification = fixture["steps"]
    require(receipt["mode"] == mode and receipt["space"] == fixture["space"] and receipt["error"] is None
            and len(stages) == receipt["expected_stages"] == len(specification), "route did not finish")
    records = {}
    previous = None
    owners = {}
    grouped = fixture.get("grouped_blockers") is not None
    group_owners = None
    group_samples = {}
    for stage, spec in zip(stages, specification):
        name = stage["stage"]
        require(name == spec["name"] and stage["receiver_points"] == spec["pair"], f"unexpected stage {name}")
        require(math.dist(stage["receiver_world"], spec["pair"][0]) < 0.05 and stage["receiver_depth"] > 0,
                f"{name}: receiver depth is missing")
        applied = stage["state"]
        require(applied["outside_eye"] == [True, True, True]
                and math.dist(applied["caster"], spec["caster"]) < 0.001, f"{name}: caster not at its witness pose")
        sub = stage["submission"]
        require(sub["queue_status"] == sub["timestamp_status"] == "ok"
                and sub["omitted_spans"] == 0 and sub["timestamp_period_ns"] > 0
                and sub["frame"] >= stage["request_frame"] and sub["queue"][1] > 0,
                f"{name}: missing submitted GPU queue evidence")
        if previous:
            require(sub["frame"] > previous["frame"] and sub["queue"][0] == previous["queue"][0]
                    and sub["queue"][1] > previous["queue"][1], f"{name}: reused a prior frame or submission")
        previous = sub
        phases = {(phase["kind"], phase["face"]): phase for phase in sub["prepared"]}
        require(set(phases) == {("point", face) for face in range(6)} | {("spot", 0)},
                f"{name}: expected all six point faces and one spot")
        passes = Counter(span["pass"] for span in sub["submitted"] if span["end_tick"] > span["begin_tick"] > 0)
        require(passes == Counter(phase["pass"] for phase in phases.values()),
                f"{name}: prepared shadow phases lack individual GPU intervals")
        if grouped:
            groups = sub.get("groups")
            require(groups and len(groups) == 2 and all(group and group["instances"] == 2
                    and group["source_elements"] in (36, 144, 576) for group in groups),
                    f"{name}: missing two uploaded model rows in an authored group")
            resolved = [group["group"] for group in groups]
            if group_owners is None:
                group_owners = resolved
            require(resolved == group_owners and len(set(resolved)) == 2,
                    f"{name}: authored grouped owner changed")
            require(sub.get("preprocessing"), f"{name}: missing adapter preprocessing mode")
            physical = sub.get("group_draws", [])
            views = {phase["view"] for phase in phases.values()}
            require(all(draw["frame"] == sub["frame"] and draw["view"] in views
                        and draw["group"] in group_owners and draw["instances"] == 2
                        and draw["elements"] in (36, 144, 576) for draw in physical),
                    f"{name}: a grouped draw used unrelated geometry, model rows, view or frame")
            physical_keys = [(draw["view"], draw["group"]) for draw in physical]
            require(len(set(physical_keys)) == len(physical_keys), f"{name}: repeated grouped draw in one view")
            for kind, face, slot in (("point", 4, 0), ("spot", 0, 1)):
                if name != f"{kind}-stationary":
                    continue
                view = phases[(kind, face)]
                draws = [draw for draw in physical
                         if draw["view"] == view["view"] and draw["group"] == group_owners[slot]]
                require(view["queued"][slot] and len(draws) == 1,
                        f"{name}: stationary receiver lacks its actual grouped shadow draw")
                group_samples[kind] = dict(preprocessing=sub["preprocessing"], **draws[0],
                                           source_elements=groups[slot]["source_elements"])
        for kind in ("point", "spot"):
            wanted, actual = spec[kind], applied[kind]
            dot = sum(a * b for a, b in zip(wanted["rotation"], actual["rotation"]))
            require(math.dist(actual["translation"], wanted["translation"]) < 0.001
                    and abs(dot) > 0.99999 and abs(actual["range_meters"] - wanted["range_meters"]) < 0.001,
                    f"{name}: wrong applied {kind} position, orientation or range")
            owned = [phase for (owner, _), phase in phases.items() if owner == kind]
            require(len({phase["light"] for phase in owned}) == 1
                    and all(phase["light"] == owners.setdefault(kind, owned[0]["light"])
                            and math.dist(phase["world_from_view"][12:15], actual["translation"]) < 0.001
                            and phase["viewport"][2] == phase["viewport"][3] > 0 for phase in owned),
                    f"{name}: {kind} GPUs did not use the applied light origin")
        records[name] = (pair(lines, stage), phases)

    def rgb(stage, role, channel):
        return records[stage][0][role][channel]

    def static_matrices(first, second, kind):
        a, b = records[first][1], records[second][1]
        return all(math.dist(phase[field], b[key][field]) < 1e-5
                   for key, phase in a.items() if key[0] == kind
                   for field in ("world_from_view", "clip_from_view"))

    for kind, channel, receiver_face, blocker in (("point", 0, 4, 0), ("spot", 2, 0, 1)):
        still, stationary_control = (rgb(f"{kind}-stationary", i, channel) for i in range(2))
        require(stationary_control > 1e-4 and still < stationary_control * 0.45,
                f"{kind}: offscreen static caster did not shadow the receiver")
        require(records[f"{kind}-stationary"][1][(kind, receiver_face)]["queued"][blocker],
                f"{kind}: offscreen blocker absent from its prepared shadow view")
        require(rgb(f"{kind}-translate", 0, channel) > max(stationary_control * 0.45, still + 1e-4),
                f"{kind}: translation did not move the static shadow")
        require(rgb(f"{kind}-range", 1, channel) < stationary_control * 0.25,
                f"{kind}: shrinking the live range did not extinguish the receiver")
        require(math.isclose(rgb(f"{kind}-return", 0, channel), still, rel_tol=0.06, abs_tol=1e-4),
                f"{kind}: returned static shadow changed")
        clear = rgb(f"{kind}-caster-clear", 0, channel)
        blocked = rgb(f"{kind}-caster-block", 0, channel)
        require(clear > 1e-4 and blocked < clear * 0.45
                and records[f"{kind}-caster-block"][1][(kind, receiver_face)]["queued"][2],
                f"{kind}: moving caster did not reach the submitted shadow view and darken its receiver")
        require(math.isclose(rgb(f"{kind}-caster-clear", 1, channel), rgb(f"{kind}-caster-block", 1, channel),
                             rel_tol=0.05, abs_tol=1e-4), f"{kind}: unchanged lit control moved")
        other = "spot" if kind == "point" else "point"
        for phase in ("rotate", "translate-mid", "translate", "range", "caster-block"):
            require(static_matrices(f"{kind}-stationary", f"{kind}-{phase}", other),
                    f"{kind} {phase}: unaffected light matrices changed")

    require(static_matrices("point-stationary", "point-rotate", "point")
            and all(math.isclose(rgb("point-stationary", i, 0), rgb("point-rotate", i, 0),
                                 rel_tol=0.05, abs_tol=1e-4) for i in range(2)),
            "point rotation changed the axis-aligned cubemap or affected the receiver")
    require(not static_matrices("spot-stationary", "spot-rotate", "spot")
            and rgb("spot-rotate", 1, 2) < rgb("spot-stationary", 1, 2) * 0.25,
            "spot rotation did not move the cone")
    return {"mode": mode, "stages": len(stages), "receiver_pairs": len(stages),
            "point_passes": 6 * len(stages), "spot_passes": len(stages),
            "groups": group_samples,
            "scene_linear_rgb": {name: rgb_pairs for name, (rgb_pairs, _) in records.items()}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("receipt", type=Path)
    parser.add_argument("log", type=Path)
    parser.add_argument("mode", choices=("game", "editor"))
    args = parser.parse_args()
    print(json.dumps(validate(json.loads(args.fixture.read_bytes()), json.loads(args.receipt.read_bytes()),
                              log_lines(args.log), args.mode), indent=2))
