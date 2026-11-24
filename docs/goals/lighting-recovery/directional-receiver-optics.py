"""Bound the matched native C3 depth change over the complete receiver volume."""

import argparse
import csv
import hashlib
import json
import math
from pathlib import Path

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
    require(evidence["status"] == "near_geometry_confirmed_receiver_optics_pending",
            "run the matched native receiver reducer on a positive physical result first")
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
    return {
        "status": status,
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="matched native low-sun West qualification root")
    args = parser.parse_args()
    report = compare(args.root)
    output = args.root / "receiver-reprojection.json"
    output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"{report['status']} ({output})")


if __name__ == "__main__":
    main()
