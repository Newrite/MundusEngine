"""Verify matched opaque receivers and actual submitted stock local shadow phases."""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
import re
import struct

from validate_local_spot_fixture import HDR_VALUE, HDR_WORLD, field, log_lines, require


def receiver_pair_bits(points):
    require(
        len(points) == 2 and all(len(point) == 3 and all(map(math.isfinite, point)) for point in points),
        "receiver pair must contain two finite XYZ points",
    )
    # The viewer deserializes both points as f32 before the receipt writes them.
    return struct.pack("<6f", *(value for point in points for value in point))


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


def generated_product(cook, source_elements):
    summaries = [line for line in cook if line.startswith("Shadow geometry ShadowBuild {")]
    require(len(summaries) == 1, "expected one fresh packed shadow cook summary")
    fields = dict(field.split(": ", 1) for field in summaries[0].split(" { ", 1)[1].removesuffix(" }").split(", "))
    require(int(fields.get("built", 0)) == 1 and int(fields.get("generated", 0)) == 1
            and 3 * int(fields["generated_source_triangles"]) == source_elements,
            "cook must certify one generated tier of the single authored blocker")
    elements = 3 * int(fields["generated_triangles"])
    error = float(fields["max_generated_surface_error"])
    require(0 < elements < source_elements and math.isfinite(error) and error > 0,
            "invalid generated geometry count or surface error")
    return elements, error


def projection_error(phase, origins, extents, budget):
    center = [(a + b) * 0.5 for a, b in zip(*origins)]
    half_extents = [abs(a - b) * 0.5 + extent for a, b, extent in zip(*origins, extents)]
    forward = [-value for value in phase["world_from_view"][8:11]]
    light = phase["world_from_view"][12:15]
    nearest = sum((c - eye) * f - h * abs(f) for c, eye, f, h in zip(center, light, forward, half_extents))
    project = phase["clip_from_view"]
    near = project[14]
    focal_pixels = max(0.5 * extent * math.hypot(focal, 1)
                       for extent, focal in zip(phase["viewport"][2:4], (project[0], project[5])))
    require(0 < near < nearest and focal_pixels > 0 and budget > 0, "invalid physical caster projection")
    return min(budget * nearest / (focal_pixels + budget), nearest - near)


def layer_actions(name, sub, phases, previous):
    frame = sub["frame"]
    require(len(phases) == len(sub["prepared"]) == 7, f"{name}: duplicate or missing physical phase")
    require(all(span["end_tick"] > span["begin_tick"] > 0 for span in sub["submitted"]),
            f"{name}: invalid GPU interval")
    subresolution = sub.get("subresolution", [])
    require(all(span["end_tick"] == span["begin_tick"] > 0 for span in subresolution),
            f"{name}: invalid equal-endpoint GPU interval")
    require("depth_taps" in sub, f"{name}: GPU submission needs physical depth")
    spans = Counter(span["pass"] for span in sub["submitted"])
    spans.update(span["pass"] for span in subresolution)
    expected = Counter()
    current = {}
    counts = Counter()
    for key, phase in phases.items():
        depth = phase.get("depth") or {}
        require(depth.get("frame") == frame and depth.get("texture", 0) > 0
                and isinstance(depth.get("layer"), int) and depth["layer"] >= 0,
                f"{name}: stock layer lacks its current physical receipt")
        address = depth["texture"], depth["layer"]
        require(address not in current, f"{name}: two phases claim the same physical layer")
        groups, origin = depth.get("static_groups"), depth.get("producer_frame")
        require(groups is None or isinstance(groups, int) and groups >= 0,
                f"{name}: invalid number of certified static groups")
        first = depth.get("content_frame")
        require((first is None and groups is None) or (groups is not None and isinstance(first, int) and 0 <= first <= frame),
                f"{name}: physical content incarnation disagrees with the certified group count")
        action = depth.get("action")
        if action == "raster":
            require(origin is None, f"{name}: raster claims a historical producer")
            expected[phase["pass"]] += 1
        elif action == "retained":
            require(isinstance(origin, int) and groups is not None and first <= origin < frame
                    and not phase["queued"][2] and not any(d["view"] == phase["view"] for d in sub["group_draws"]),
                    f"{name}: retained depth lacks complete static provenance")
            require(groups >= sum(phase["queued"][:2]) + int(phase.get("control_group") is not None),
                    f"{name}: retained depth omits a visible grouped caster")
            if address in previous:
                old_frame, old_key, old_phase = previous[address]
                if origin <= old_frame:
                    old = old_phase["depth"]
                    require(old_key == key and phase["light"] == old_phase["light"] and phase["view"] == old_phase["view"]
                            and all(phase[field] == old_phase[field] for field in ("viewport", "world_from_view", "clip_from_view", "queued", "control_group"))
                            and old["static_groups"] == groups
                            and old["content_frame"] == first and (old["action"] == "raster" or old["producer_frame"] == origin),
                            f"{name}: retained producer contradicts the prior physical observation")
        else:
            raise ValueError(f"{name}: no stock-layer action")
        current[address] = frame, key, phase
        counts[(key[0], action)] += 1
    require(spans == expected, f"{name}: retained/raster actions disagree with individual GPU intervals")
    point = [phases[("point", face)]["depth"] for face in range(6)]
    require(all(p["texture"] == point[0]["texture"] and p["layer"] == point[0]["layer"] + face
                for face, p in enumerate(point)), f"{name}: point faces did not address one cubemap")
    return current, counts


def depth_taps(name, sub, phases, points):
    """Validate the mapped texture/layer and return receiver taps keyed by light, face and ray."""
    targets = {phase["view"]: (key, phase) for key, phase in phases.items()}
    result = {}
    for sample in sub["depth_taps"]:
        view, ray = sample["view"], sample["point"]
        require(view in targets and ray in (None, 0, 1), f"{name}: unknown physical depth sample")
        key, phase = targets[view]
        bind = phase["depth"]
        require((sample["texture"], sample["layer"]) == (bind["texture"], bind["layer"]),
                f"{name}: depth tap read another texture or layer")
        require(len(sample["pixel"]) == 2 and len(sample["taps"]) == 9
                and all(isinstance(coord, int) and 0 <= coord < extent
                        for coord, extent in zip(sample["pixel"], phase["viewport"][2:]))
                and all(math.isfinite(value) and 0 <= value <= 1 for value in sample["taps"]),
                f"{name}: invalid physical depth footprint")
        projected = sample["projected_depth"]
        require((ray is None and projected is None)
                or (ray is not None and projected is not None and 0 <= projected <= 1),
                f"{name}: invalid reference depth")
        if ray is not None:
            world_matrix, clip_matrix = phase["world_from_view"], phase["clip_from_view"]
            offset = [position - origin for position, origin in zip(points[ray], world_matrix[12:15])]
            # Local shadow transforms have an orthonormal basis and no scale.
            view_point = [sum(a * b for a, b in zip(offset, world_matrix[i:i + 3]))
                          for i in (0, 4, 8)] + [1]
            clip = [sum(view_point[i] * clip_matrix[4 * i + c] for i in range(4))
                    for c in range(4)]
            require(clip[3] > 0, f"{name}: alleged receiver tap is behind the light")
            x, y, z = [value / clip[3] for value in clip[:3]]
            require(abs(x) < 1.00001 and abs(y) < 1.00001
                    and math.isclose(projected, z, rel_tol=1e-5, abs_tol=1e-6)
                    and abs(sample["pixel"][0] - (x * .5 + .5) * phase["viewport"][2]) < 1.01
                    and abs(sample["pixel"][1] - (.5 - y * .5) * phase["viewport"][3]) < 1.01,
                    f"{name}: depth tap is not on the authored receiver ray")
        else:
            require(sample["pixel"] == [extent // 2 for extent in phase["viewport"][2:]],
                    f"{name}: bound layer center was not sampled")
        require((*key, ray) not in result, f"{name}: duplicate physical depth tap")
        result[(*key, ray)] = sample
    require(all((*key, None) in result for key in phases),
            f"{name}: no mapped depth from one or more bound layers")
    return result


def blocker_margin(sample):
    # The median of a 3x3 footprint tolerates a single texel on a triangle edge.
    return sorted(sample["taps"])[4] - sample["projected_depth"]


def validate(fixture, receipt, lines, mode, cook=None):
    stages = receipt["completed_stages"]
    specification = fixture["steps"]
    require(receipt["mode"] == mode and receipt["space"] == fixture["space"] and receipt["error"] is None
            and len(stages) == receipt["expected_stages"] == len(specification), "route did not finish")
    records = {}
    previous = None
    owners = {}
    grouped = fixture.get("grouped_blockers") is not None
    compact = fixture.get("compact_witness")
    generated = fixture.get("generated_witness")
    require((compact is None and generated is None) or grouped, "compact witness requires authored groups")
    require(generated is None or (compact is None and cook is not None),
            "generated witness requires the fresh V2 pack-cook log")
    source_elements = (36, 144, 576)
    draw_elements = source_elements
    if generated is not None:
        source_count = generated["source_elements"]
        generated_count, generated_error = generated_product(cook, source_count)
        source_elements = (source_count,)
        draw_elements = (source_count, generated_count)
    group_owners = None
    group_samples = {}
    layer_history = {}
    layer_counts = Counter()
    control_origin = None
    control_reuse = []
    measured_ms = 0.0
    subresolution_passes = 0
    depth_samples = {}
    for stage, spec in zip(stages, specification):
        name = stage["stage"]
        require(name == spec["name"], f"unexpected stage {name}")
        require(receiver_pair_bits(stage["receiver_points"]) == receiver_pair_bits(spec["pair"]),
                f"{name}: receiver pair differs from the authored f32 coordinates")
        require(math.dist(stage["receiver_world"], spec["pair"][0]) < 0.05 and stage["receiver_depth"] > 0,
                f"{name}: receiver depth is missing")
        applied = stage["state"]
        require(applied["outside_eye"] == [True, True, True]
                and math.dist(applied["caster"], spec["caster"]) < 0.001, f"{name}: caster not at its witness pose")
        sub = stage["submission"]
        require(sub["queue_status"] == "ok" and sub["timestamp_status"] == "mapped"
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
        layer_history, counts = layer_actions(name, sub, phases, layer_history)
        layer_counts.update(counts)
        measured_ms += sum(span["end_tick"] - span["begin_tick"] for span in sub["submitted"]) * sub["timestamp_period_ns"] / 1e6
        subresolution_passes += len(sub.get("subresolution", []))
        depth_samples[name] = depth_taps(name, sub, phases, spec["pair"])
        if fixture.get("retained_control") is not None:
            rear = phases[("point", 5)]
            control = rear["control_group"]
            depth = rear["depth"]
            if name == "point-stationary":
                draws = [draw for draw in sub["group_draws"]
                         if draw["view"] == rear["view"] and draw["group"] == control]
                require(control is not None and depth["action"] == "raster" and depth["static_groups"] == 1
                        and len(draws) == 1 and draws[0]["instances"] == 2 and draws[0]["elements"] > 0,
                        "rear-point control lacks an actual two-instance cold producer")
                control_origin = (control, depth["texture"], depth["layer"], sub["frame"])
            elif depth["action"] == "retained" and control is not None and depth["static_groups"] == 1:
                require(control_origin is not None and (control, depth["texture"], depth["layer"]) == control_origin[:3]
                        and depth["producer_frame"] >= control_origin[3], f"{name}: retained unrelated control")
                control_reuse.append(dict(stage=name, frame=sub["frame"], producer=depth["producer_frame"]))
        if grouped:
            groups = sub.get("groups")
            require(groups and len(groups) == 2 and all(group and group["instances"] == 2
                    and group["source_elements"] in source_elements for group in groups),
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
                        and (draw["group"] in group_owners or any(p.get("control_group") == draw["group"]
                            and p["view"] == draw["view"] for p in phases.values())) and draw["instances"] == 2
                        and draw["elements"] in draw_elements for draw in physical),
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
                draw, source = draws[0], groups[slot]
                sample = dict(preprocessing=sub["preprocessing"], **draw, source_elements=source["source_elements"])
                if compact is not None:
                    backing = source.get("compact_source") or {}
                    target = compact["shadows"][slot]
                    require(backing.get("tier") == compact["source"]["tier"]
                            and source["source_elements"] == compact["source"]["elements"]
                            and backing.get("full_target_resident") is False
                            and draw["mesh"] == source["mesh"]
                            and target["tier"] != backing["tier"]
                            and draw.get("compact_tier") == target["tier"]
                            and draw["elements"] == target["elements"] != source["source_elements"],
                            f"{name}: missing the authored compact tier with absent full-mesh backing")
                    sample.update(source_tier=backing["tier"], full_target_resident=False)
                if generated is not None:
                    backing = source.get("compact_source") or {}
                    require(backing.get("tier") == 0 and backing.get("authored_tiers") == 1,
                            f"{name}: expected a single authored LOD0 source")
                    projection = projection_error(view, fixture["grouped_blockers"][slot],
                                                  generated["blocker_half_extents"], generated["error_texels"])
                    require(draw["mesh"] == source["mesh"],
                            f"{name}: draw does not use the single authored mesh handle")
                    if kind == "point":
                        require(draw.get("compact_generated") is True and draw.get("compact_tier") is None
                                and draw["elements"] == generated_count
                                and generated_error <= projection,
                                f"{name}: expected the certified generated point draw")
                    else:
                        require(draw.get("compact_generated") is False and draw.get("compact_tier") in (None, 0)
                                and draw["elements"] == source_count
                                and projection < generated_error,
                                f"{name}: tight spot slice does not prove its exact fallback")
                        far = phases[("point", 0)]
                        far_draw = next((entry for entry in physical
                                         if entry["view"] == far["view"] and entry["group"] == draw["group"]), {})
                        far_projection = projection_error(far, fixture["grouped_blockers"][slot],
                                                          generated["blocker_half_extents"], generated["error_texels"])
                        require(far["queued"][slot] and far_draw.get("mesh") == draw["mesh"]
                                and far_draw.get("compact_generated") is True and far_draw.get("compact_tier") is None
                                and far_draw.get("elements") == generated_count and generated_error <= far_projection,
                                f"{name}: same group did not use the generated tier in the submitted far point face")
                        sample["same_group_far_point_face"] = dict(**far_draw, allowed_error_m=far_projection)
                    sample.update(source_tier=0, authored_tiers=1, allowed_error_m=projection,
                                  certified_generated_error_m=generated_error)
                group_samples[kind] = sample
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

    def signal(stage, role, channel):
        rgb = records[stage][0][role]
        return rgb[channel] - rgb[1]

    def static_matrices(first, second, kind):
        a, b = records[first][1], records[second][1]
        return all(math.dist(phase[field], b[key][field]) < 1e-5
                   for key, phase in a.items() if key[0] == kind
                   for field in ("world_from_view", "clip_from_view"))

    margins = {}
    for kind, channel, receiver_face, blocker in (("point", 0, 4, 0), ("spot", 2, 0, 1)):
        still, stationary_control = (signal(f"{kind}-stationary", i, channel) for i in range(2))
        require(stationary_control > 1e-4 and still < stationary_control * 0.45,
                f"{kind}: offscreen static caster did not shadow the receiver")
        require(records[f"{kind}-stationary"][1][(kind, receiver_face)]["queued"][blocker],
                f"{kind}: offscreen blocker absent from its prepared shadow view")
        require(signal(f"{kind}-translate", 0, channel) > max(stationary_control * 0.45, still + 1e-4),
                f"{kind}: translation did not move the static shadow")
        require(signal(f"{kind}-range", 1, channel) < stationary_control * 0.25,
                f"{kind}: shrinking the live range did not extinguish the receiver")
        require(math.isclose(signal(f"{kind}-return", 0, channel), still, rel_tol=0.06, abs_tol=1e-4),
                f"{kind}: returned static shadow changed")
        clear = signal(f"{kind}-caster-clear", 0, channel)
        blocked = signal(f"{kind}-caster-block", 0, channel)
        require(clear > 1e-4 and blocked < clear * 0.45
                and records[f"{kind}-caster-block"][1][(kind, receiver_face)]["queued"][2],
                f"{kind}: moving caster did not reach the submitted shadow view and darken its receiver")
        require(all(math.isclose(x, y, rel_tol=0.05, abs_tol=1e-4)
                    for x, y in zip(records[f"{kind}-caster-clear"][0][1],
                                    records[f"{kind}-caster-block"][0][1]))
                and math.isclose(signal(f"{kind}-caster-clear", 1, channel),
                                 signal(f"{kind}-caster-block", 1, channel), rel_tol=0.05, abs_tol=1e-4),
                f"{kind}: unchanged lit control moved")
        def margin(name, ray=0):
            tap = depth_samples[name].get((kind, receiver_face, ray))
            require(tap is not None, f"{name}: receiver ray missing from the actual shadow map")
            return blocker_margin(tap)

        shadowed = ["stationary", "return", "caster-block"]
        lit = ["translate", "caster-clear"]
        values = {stage: margin(f"{kind}-{stage}") for stage in shadowed + lit}
        if kind == "point":
            values["caster-return"] = margin("point-caster-return")
            lit.append("caster-return")
        else:
            values["settled-return"] = margin("settled-return")
            shadowed.append("settled-return")
        values["stationary_control"] = margin(f"{kind}-stationary", 1)
        values["moving_control"] = margin(f"{kind}-caster-block", 1)
        lit.extend(("stationary_control", "moving_control"))
        threshold = 0.001
        require(all(values[stage] > threshold for stage in shadowed),
                f"{kind}: shadow-layer read did not find the expected nearer caster")
        require(all(values[stage] < threshold for stage in lit),
                f"{kind}: a nearer caster survived in a lit shadow-map footprint")
        margins[kind] = values
        other = "spot" if kind == "point" else "point"
        for phase in ("rotate", "translate-mid", "translate", "range", "caster-block"):
            require(static_matrices(f"{kind}-stationary", f"{kind}-{phase}", other),
                    f"{kind} {phase}: unaffected light matrices changed")

    require(static_matrices("point-stationary", "point-rotate", "point")
            and all(math.isclose(signal("point-stationary", i, 0), signal("point-rotate", i, 0),
                                 rel_tol=0.05, abs_tol=1e-4) for i in range(2)),
            "point rotation changed the axis-aligned cubemap or affected the receiver")
    require(not static_matrices("spot-stationary", "spot-rotate", "spot")
            and signal("spot-rotate", 1, 2) < signal("spot-stationary", 1, 2) * 0.25,
            "spot rotation did not move the cone")
    for before, after, channel in (("point-caster-clear", "point-caster-return", 0),
                                   ("spot-stationary", "settled-return", 2)):
        require(all(math.isclose(signal(before, i, channel), signal(after, i, channel),
                                 rel_tol=0.05, abs_tol=1e-4) for i in range(2)),
                f"{after}: receiver or control did not return to its reference lighting")
    if fixture.get("retained_control") is not None:
        require(control_reuse, "no completed nonempty control layer was retained")
    return {"mode": mode, "stages": len(stages), "receiver_pairs": len(stages),
            "point_passes": layer_counts["point", "raster"], "spot_passes": layer_counts["spot", "raster"],
            "point_retained": layer_counts["point", "retained"], "spot_retained": layer_counts["spot", "retained"],
            "sampled_local_gpu_ms": measured_ms, "subresolution_passes": subresolution_passes,
            "physical_depth_blocker_margins": margins, "nonempty_control_reuse": control_reuse,
            "groups": group_samples,
            "direct_light_signal": {name: [[rgb[0] - rgb[1], rgb[2] - rgb[1]] for rgb in rgb_pairs]
                                    for name, (rgb_pairs, _) in records.items()},
            "scene_linear_rgb": {name: rgb_pairs for name, (rgb_pairs, _) in records.items()}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("receipt", type=Path)
    parser.add_argument("log", type=Path)
    parser.add_argument("mode", choices=("game", "editor"))
    parser.add_argument("--generated-cook-log", type=Path, help="fresh pack-cook log for the generated-tier witness")
    args = parser.parse_args()
    print(json.dumps(validate(json.loads(args.fixture.read_bytes()), json.loads(args.receipt.read_bytes()),
                              log_lines(args.log), args.mode,
                              log_lines(args.generated_cook_log) if args.generated_cook_log else None), indent=2))
