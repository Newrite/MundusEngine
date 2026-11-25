"""Bound the matched native C3 depth change over the complete receiver volume."""

import argparse
import csv
import hashlib
import json
import math
from pathlib import Path
import re
import runpy

import numpy as np


def require(condition, message):
    if not condition:
        raise ValueError(message)


def write_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def matched_camera(pose, extent):
    position = np.asarray(pose[:3], dtype=np.float64)
    orientation = np.asarray(pose[3:], dtype=np.float64)
    orientation /= np.linalg.norm(orientation)
    axis, scalar = orientation[:3], orientation[3]
    # Same local-to-world convention as Bevy Transform.rotation.
    rotation = np.stack([
        basis + 2 * np.cross(axis, np.cross(axis, basis) + scalar * basis)
        for basis in np.eye(3)
    ], axis=1)
    world_from_view = np.eye(4)
    world_from_view[:3, :3] = rotation
    world_from_view[:3, 3] = position

    # The Coastal standing main eye uses the stock 45° perspective and native
    # viewport, with Mundus MAIN_NEAR. Jitter is covered by the world-space guard.
    tan_y = math.tan(math.pi / 8)
    tan_x = tan_y * extent[0] / extent[1]
    clip_from_view = np.array([
        [1 / tan_x, 0, 0, 0], [0, 1 / tan_y, 0, 0],
        [0, 0, 0, 0.08], [0, 0, -1, 0],
    ])
    return world_from_view, clip_from_view, tan_x, tan_y


def depth_plane(path):
    words = np.fromfile(path, dtype="<u4")
    require(words.shape == (2048 ** 2,) and np.all(words <= 0x3f800000),
            f"invalid native C3 D32 extent or words in {path}")
    return words


def compare(root):
    evidence = json.loads((root / "qualification.json").read_text(encoding="utf-8"))
    geometry_qualified = evidence["status"] == "near_geometry_confirmed_receiver_optics_pending"
    require(geometry_qualified or evidence.get("matched_receiver_projection_inputs"),
            "run the native receiver reducer on matched physical input and projection evidence first")
    baseline, refined, repeat = (evidence["arms"][arm] for arm in ("A", "B", "A2"))
    require(baseline["clip"] == refined["clip"] == repeat["clip"], "different shadow matrices")
    require(baseline["pose"] == refined["pose"] == repeat["pose"], "different camera poses")
    paths = {arm: root / arm / "c3-depth.d32" for arm in ("A", "B", "A2")}
    a, b, repeat = (depth_plane(path) for path in paths.values())
    require(np.array_equal(a, repeat), "repeated stock D32 mismatch")
    changed = a != b
    require(int(np.count_nonzero(changed)) == evidence["depth"]["A_B"]["words_changed"],
            "native qualification and D32 delta disagree")
    low, high = evidence["receiver_span_m"]
    extent = (3440, 1440)
    require(0 < low < high, "invalid receiver interval")
    world_from_view, clip_from_view, tan_x, tan_y = matched_camera(baseline["pose"], extent)
    shadow_clip = np.asarray(baseline["clip"]).reshape((4, 4), order="F")
    require(np.array_equal(shadow_clip[3, :], [0, 0, 0, 1]),
            "unsupported non-orthographic directional depth")
    depths = np.array([
        (shadow_clip @ world_from_view @ np.array([x * d * tan_x, y * d * tan_y, -d, 1]))[2]
        for d in (low, high) for x in (-1, 1) for y in (-1, 1)
    ])
    gradient = np.linalg.norm(shadow_clip[2, :3])

    with (root / "B" / "route" / "shadow-cascade-workload.csv").open(
        encoding="utf-8-sig", newline="",
    ) as stream:
        matching = [
            row for row in csv.DictReader(stream)
            if int(row["flight_row"]) == refined["flight_row"] and row["record_type"] == "view"
            and row["view_kind"] == "main" and row["light_kind"] == "directional" and row["subview"] == "3"
        ]
    require(len(matching) == 1, "missing unique physical C3 texel size")
    texel = float(matching[0]["texel_size"])
    far = refined["split_far_m"][1]
    # Bound the exact default GPU normal bias for every unit normal and the
    # depth bias. Use one full pixel on each far-plane axis for native jitter.
    bias_m = 1.8 * math.sqrt(2) * texel + 0.02
    jitter_m = 2 * far * (tan_x / extent[0] + tan_y / extent[1])
    receiver = np.array([depths.min(), depths.max()])
    guarded = receiver + gradient * (bias_m + jitter_m) * np.array([-1, 1])
    old = a.view("<f4")[changed]
    new = b.view("<f4")[changed]
    may_change = (np.minimum(old, new) <= guarded[1]) & (np.maximum(old, new) >= guarded[0])
    potential = int(np.count_nonzero(may_change))
    status = ("surface_probe_needed" if potential else
              "no_receiver_comparison_can_change" if len(old) else "no_changed_c3_depth")
    report = {
        "status": status,
        "caster_geometry_qualified": geometry_qualified,
        "geometry_unqualified_reason": evidence.get("error"),
        "binary": refined["pin"],
        "flight_row": refined["flight_row"],
        "camera_pose": baseline["pose"],
        "camera_projection": "reconstructed native Coastal unjittered perspective",
        "camera_extent_px": list(extent),
        "main_clip_from_world_col_major": (clip_from_view @ np.linalg.inv(world_from_view)).flatten(order="F").tolist(),
        "c3_clip_from_world_col_major": baseline["clip"],
        "receiver_span_m": [low, high],
        "receiver_reverse_z": receiver.tolist(),
        "guarded_receiver_reverse_z": guarded.tolist(),
        "normal_and_depth_bias_guard_m": float(bias_m),
        "jitter_guard_m": float(jitter_m),
        "c3_reverse_z_per_world_meter": float(gradient),
        "d32_sha256": {arm: write_digest(path) for arm, path in paths.items()},
        "d32_changed_words": len(old),
        "d32_changed_words_reverse_z_bounds": [float(min(old.min(), new.min())), float(max(old.max(), new.max()))] if len(old) else None,
        "d32_words_that_could_change_a_receiver_compare": potential,
    }
    if refined.get("fixture_sha256"):
        report["receiver_volume_status"] = status
        clip_depth_guard = gradient * bias_m
        support_radius = math.ceil(bias_m / texel) + 3
        analyze_receiver_pair(
            root, evidence, (a, b, repeat), world_from_view, shadow_clip,
            clip_depth_guard, support_radius, report,
        )
        if status == "surface_probe_needed" and geometry_qualified:
            report["status"] = report["surface_status"]
        elif status == "surface_probe_needed":
            report["status"] = "optics_diagnostic_caster_identity_unqualified"
    return report


def analyze_receiver_pair(root, evidence, planes, camera, shadow_clip, depth_guard, radius, report):
    roles = ("receiver", "control")
    arms = ("A", "B", "A2")
    wanted = load_fixture(root / "A" / "receiver-fixture.json")
    all_samples = {}
    for arm in arms:
        summary = evidence["arms"][arm]
        fixture_path = root / arm / "receiver-fixture.json"
        require(write_digest(fixture_path) == summary["fixture_sha256"] and load_fixture(fixture_path) == wanted,
                f"{arm} standing fixture fingerprint changed")
        setup = load_fixture(root / arm / "route" / "flight_setup.json")["receiver_fixture"]
        require(all(setup[key] == wanted[key] for key in ("version", "space"))
                and all(np.array_equal(np.float32(setup[key]), np.float32(wanted[key]))
                        for key in ("eye", *roles)), f"{arm} rendered a different fixture")
        all_samples[arm] = submitted_pair(root / arm, summary)
    report["surface"] = all_samples
    metrics = {}
    for role in roles:
        words = [sample[role] for sample in all_samples.values()]
        points = [np.array(word["world"]) for word in words]
        errors_m = [float(np.linalg.norm(point - wanted[role])) for point in points]
        depth = [float(np.dot(point - camera[:3, 3], -camera[:3, 2])) for point in points]
        low, high = evidence["receiver_span_m"]
        c2 = evidence["arms"]["B"]["split_far_m"][0]
        in_band = all(max(c2, low) < value < high for value in depth)
        require(all(word["pixel"] == words[0]["pixel"] and word["exposure"] == words[0]["exposure"]
                    for word in words), f"{role} pixel or exposure differs between arms")
        taps = projected_taps(shadow_clip, planes, points, depth_guard, radius)
        rgb = np.array([word["linear_hdr"][:3] for word in words])
        metrics[role] = {
            "view_depth_m": depth,
            "world_error_m": errors_m,
            "authored_surface_hit": all(error <= 5. for error in errors_m),
            "scope_within_c3_only_interval": in_band,
            "repeat_max_linear_rgb_delta": float(np.max(np.abs(rgb[0] - rgb[2]))),
            "refinement_min_to_stock_max_channel_delta": min(
                float(np.max(np.abs(rgb[1] - rgb[base]))) for base in (0, 2)
            ),
            "c3_taps": taps,
        }
    report["surface_metrics"] = metrics
    receiver = metrics["receiver"]
    control = metrics["control"]
    noise = max(receiver["repeat_max_linear_rgb_delta"], control["repeat_max_linear_rgb_delta"],
                control["refinement_min_to_stock_max_channel_delta"])
    if not all(metric["authored_surface_hit"] for metric in metrics.values()):
        report["surface_status"] = "runtime_opaque_depth_missed_authored_surface"
    elif not all(metric["scope_within_c3_only_interval"] for metric in metrics.values()):
        report["surface_status"] = "runtime_surface_outside_c3_only_band"
    elif not any(block["could_change_compare"] for block in receiver["c3_taps"]):
        report["surface_status"] = "receiver_samples_miss_changed_shadow_taps"
    elif any(block["could_change_compare"] for block in control["c3_taps"]):
        report["surface_status"] = "control_intersects_changed_shadow_taps"
    elif receiver["refinement_min_to_stock_max_channel_delta"] <= noise:
        report["surface_status"] = "receiver_hdr_difference_does_not_exceed_control"
    else:
        report["surface_status"] = "receiver_hdr_change_and_c3_tap_support_observed"


def load_fixture(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def submitted_pair(root, epoch):
    log = (root / "viewer.stderr.log").read_text(encoding="utf-8-sig")
    row, app = epoch["flight_row"], epoch["app_frame"]
    requests = re.findall(r"c3_receiver_hdr_request flight_row=(\d+) app_frame=(\d+) id=(\d+)", log)
    require(len(requests) == 1, f"{root.name} lacks one HDR pair request")
    flight_row, queued_frame, match_id = requests[0]
    queued = int(queued_frame)
    # Update queues the pair before Bevy's Last frame increment. Join the
    # route's actual extracted app frame separately to the on-submit sample.
    require(int(flight_row) == row and app in (queued, (queued + 1) % 2**32)
            and re.search(rf"c3_still_request flight_row={row} app_frame={queued}\b", log),
            f"{root.name} HDR pair did not use the standing capture request")
    matches = re.findall(
        rf"c3_receiver_hdr_clip id={match_id} app_frame={app} world_from_clip=(\[.*?\])", log,
    )
    require(len(matches) == 1, f"{root.name} lacks an on-submit HDR projection receipt")
    world_from_clip = json.loads(matches[0])
    require(len(world_from_clip) == 16 and all(map(math.isfinite, world_from_clip)),
            f"{root.name} invalid submitted HDR projection")
    stamp = rf"viewport_hdr id={match_id} frame={app} eye=(\d+)v(\d+) role=(receiver|control)"
    samples = {"queued_app_frame": queued, "sampled_app_frame": app,
               "actual_world_from_clip_col_major": world_from_clip}
    for eye_index, eye_generation, role, px, py, exposure, depth, prepass, world, hdr in re.findall(
        stamp + r" status=matched_opaque_depth pixel=UVec2\((\d+), (\d+)\).*?"
        r"exposure=(\S+) main=(\S+) prepass=(\S+) opaque_world=Some\(Vec3\(([^)]+)\)\)"
        r" .*?scene_linear_rgba=(\[.*?\])", log,
    ):
        require(role not in samples and float(depth) > 0 and float(depth) == float(prepass),
                f"{root.name} duplicate or inconsistent opaque depth")
        # Bevy Entity's Debug prints the index/generation. Use the stock D32
        # owner label already captured rather than assuming its binary ABI.
        require(re.search(rf"c3_depth_probe_issue frame={epoch['mesh_frame']} owner={eye_index}v{eye_generation}\b", log),
                f"{root.name} HDR pair used a different camera")
        point = list(map(float, world.split(", ")))
        color = json.loads(hdr)
        require(len(point) == 3 and len(color) == 4 and all(map(math.isfinite, point + color)),
                f"{root.name} invalid world or linear HDR receipt")
        samples[role] = {"pixel": [int(px), int(py)], "exposure": float(exposure),
                         "opaque_depth": float(depth), "world": point, "linear_hdr": color}
    require({"receiver", "control"} <= samples.keys(), f"{root.name} opaque depth/HDR pair missing")
    return samples


def projected_taps(clip, planes, points, depth_guard, radius):
    results = []
    a, b, _ = (plane.view("<f4").reshape((2048, 2048)) for plane in planes)
    for world in points:
        u, v, z, _ = clip @ np.r_[world, 1.]
        texel = [float(1024 * (1 + u)), float(1024 * (1 - v))]
        x, y = (math.floor(p) for p in texel)
        require(radius <= x < 2048 - radius and radius <= y < 2048 - radius,
                "projected point is too close to the stock C3 boundary")
        region = np.s_[y-radius:y+radius+1, x-radius:x+radius+1]
        old, next_depth = a[region], b[region]
        plausible = (old != next_depth) & (np.minimum(old, next_depth) <= z + depth_guard)
        plausible &= np.maximum(old, next_depth) >= z - depth_guard
        taps = [
            [int(x + dx - radius), int(y + dy - radius), float(old[dy, dx]), float(next_depth[dy, dx])]
            for dy, dx in zip(*np.where(plausible))
        ]
        results.append({
            "unbiased_texel_xy": texel,
            "unbiased_reverse_z": float(z),
            "center_A_B_reverse_z": [float(a[y, x]), float(b[y, x])],
            "guarded_neighbor_radius_texels": radius,
            "could_change_compare": taps,
        })
    return results


def stock_preflight(arm, band):
    capture = runpy.run_path(str(Path(__file__).with_name("directional-resident-qualify.py")))["capture"]
    sample = capture(arm)
    summary = sample["summary"]
    require(not sample["config"]["static_shadow_lod"].get("near_receiver_refinement"),
            "stock preflight expects the refinement record absent")
    require(abs(summary["sun_elevation_degrees"] - 5) < 0.001, "stock transform is not at five degrees")
    low, high = band
    c2, c3 = summary["split_far_m"]
    require(c2 < low < high < c3, "preflight interval must be strictly C3-only")
    path = arm / "receiver-fixture.json"
    require(write_digest(path) == summary["fixture_sha256"], "stock preflight fixture fingerprint mismatch")
    fixture = load_fixture(path)
    samples = submitted_pair(arm, summary)
    camera, _, _, _ = matched_camera(summary["pose"], (3440, 1440))
    clip = np.asarray(summary["clip"]).reshape((4, 4), order="F")
    checks = {}
    for role in ("receiver", "control"):
        world = np.array(samples[role]["world"])
        delta = float(np.linalg.norm(world - fixture[role]))
        depth = float(np.dot(world - camera[:3, 3], -camera[:3, 2]))
        u, v, z, _ = clip @ np.r_[world, 1.]
        checks[role] = {
            "world_error_m": delta, "view_depth_m": depth, "under_c3_interval": low < depth < high,
            "unbiased_c3_texel": [float(1024 * (1 + u)), float(1024 * (1 - v))],
            "unbiased_c3_reverse_z": float(z),
        }
    hit = all(row["world_error_m"] <= 5 and row["under_c3_interval"] for row in checks.values())
    return {"status": "stock_authored_surfaces_verified" if hit else "stock_missed_authored_surfaces",
            "flight_row": summary["flight_row"], "physical_epoch": summary["epoch"], "camera_pose": summary["pose"],
            "receiver_span_m": band, "samples": samples, "checks": checks}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="root containing the native A, B and A2 capture arms")
    parser.add_argument("--stock-preflight", nargs=2, metavar=("NEAR_M", "FAR_M"), type=float,
                        help="prove actual stock surface depth in A before launching B and A2")
    args = parser.parse_args()
    output = args.root / ("receiver-preflight.json" if args.stock_preflight else "receiver-reprojection.json")
    try:
        report = stock_preflight(args.root / "A", args.stock_preflight) if args.stock_preflight else compare(args.root)
    except (OSError, ValueError, KeyError, IndexError) as error:
        report = {"status": "not_confirmed", "error": str(error)}
    output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"{report['status']} ({output})")
    return (report["status"] != "stock_authored_surfaces_verified" if args.stock_preflight
            else report["status"] == "not_confirmed")


if __name__ == "__main__":
    raise SystemExit(main())
