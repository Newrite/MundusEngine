"""Stage a held-pose and live-motion native control using the verified wall branch."""

import argparse
from hashlib import sha256
import json
from pathlib import Path
import shutil
import sys

import numpy as np

from prepare_skin import BRANCH_DIGEST, box_segment, donor_incident, donor_paths, padded_actor
from wall_geometry import WALL_PACKAGE, diagnostic_viewer
from native_record_authoring import DEFAULT_COOKER, add_visual_records, inspect_objects


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, obj):
    path.write_text(json.dumps(obj, indent=2), encoding="utf-8")


def independently_trace(source, index, scene, actor, mesh, envelope, config):
    from skin_pose_oracle import f32, joint_matrices, phase, skin_payload

    lod, = mesh["lods"]
    offset = lod["vertices"] * 56 + lod["indices"] * 4
    vertices, joints, weights, faces, rig = skin_payload(source, {"rig_offset": offset})
    rest = joint_matrices(rig)
    inverse_binds = np.linalg.inv(rest)
    duration = f32(rig["duration"])
    actor_phase = phase(rig, scene["space"], actor["id"])
    translation = actor["pose"]["translation"]
    bounds = index["spaces"][0]["bounds"]
    world = list(zip(bounds["min"], bounds["max"]))
    paths = list(donor_paths(index, scene, config, world, world))

    def geometry(time):
        if time is None:
            points = vertices[:, :3]
        else:
            palette = joint_matrices(rig, f32((time + actor_phase) % duration)) @ inverse_binds
            points = (np.einsum("nvij,nj->nvi", palette[joints], vertices) * weights[:, :, None]).sum(1)[:, :3]
        return (points + translation)[faces]

    def triangle_segment(triangles, origin, ray, limit):
        a, b, c = triangles.transpose(1, 0, 2)
        e1, e2 = b-a, c-a
        p = np.cross(ray, e2)
        det = np.sum(e1*p, axis=1)
        valid = np.abs(det) > 1e-8
        divisor = np.where(valid, det, np.inf)
        s = origin-a
        q = np.cross(s, e1)
        u = np.sum(s*p, axis=1) / divisor
        v = np.sum(ray*q, axis=1) / divisor
        t = np.sum(e2*q, axis=1) / divisor
        return np.any(valid & (u >= 0) & (v >= 0) & (u+v <= 1) & (t >= .001) & (t <= limit))

    result = {"box-05": sum(weight for segments, weight in paths
                            if not any(box_segment(envelope, *segment) for segment in segments))}
    for label, time in (("rest", None), ("pose-0", 0.), ("pose-05", .5)):
        triangles = geometry(time)
        result[label] = sum(weight for segments, weight in paths
                            if not any(triangle_segment(triangles, *segment) for segment in segments))
    result = {label: donor_incident(index, scene, term) for label, term in result.items()}
    if not result["pose-05"] > max(result["rest"], result["pose-0"], result["box-05"]) + 10:
        raise ValueError("the held pose fails to separate rest and the conservative box")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("conservative_inputs", type=Path)
    parser.add_argument("output", type=Path, help="fresh fixture directory")
    parser.add_argument("--oracle-dir", required=True, type=Path, help="streamed-skin-native evidence directory")
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
    args = parser.parse_args()
    sys.path.insert(0, str(args.oracle_dir.resolve(strict=True)))
    source = args.output / "source"
    shutil.copytree(args.conservative_inputs / "crossing/source", source)
    base = source / "world/portal-lab"
    index = read(base / "index.json")
    scene = read(base / "wall.json")
    actor, = (p for p in scene["placements"] if p["id"] == "animated-branch")
    accepted = inspect_objects(diagnostic_viewer(), source, index, (actor["base"],))[actor["base"]]
    mesh, = (m for m in index["meshes"] if m["key"] == accepted["geometry"]["mesh"])
    if sha256((source / mesh["key"]).read_bytes()).hexdigest() != BRANCH_DIGEST:
        raise ValueError("expected the proved five-joint branch payload")
    actor["pose"]["translation"] = [20.25, 4, 8.5]
    add_visual_records(args.cooker, source, index, WALL_PACKAGE,
                       materials={actor["base"]: {"color": [0, 0, 0]}}, objects={})
    envelope = padded_actor(mesh, actor["pose"])
    bounds = index["spaces"][0]["bounds"]
    if not all(a <= lo < hi <= b for a, b, (lo, hi) in zip(bounds["min"], bounds["max"], envelope)):
        raise ValueError("actor leaves the mounted room")
    write(base / "index.json", index)
    write(base / "wall.json", scene)
    camera_config = read(args.conservative_inputs / "whole-normal.json")["ray_irradiance"]
    rigid_index = {**index, "meshes": [m for m in index["meshes"] if m != mesh],
                   "record_bases": [b for b in index["record_bases"] if b["id"] != actor["base"]]}
    rigid_scene = {**scene, "placements": [p for p in scene["placements"] if p != actor]}
    prediction = independently_trace(source, rigid_index, rigid_scene, actor, mesh, envelope, camera_config)
    for label, seconds, mode in (("pose-0", 0, "held"), ("pose-05", .5, "held"),
                                 ("box-05", .5, "envelope"), ("motion", .5, "motion")):
        for stage in ("normal", "muted"):
            config = read(args.conservative_inputs / f"whole-{stage}.json")
            config["ray_irradiance"]["deformed_skin"] = {
                "space": "wall", "placement": actor["id"], "settle_ms": 100,
                "max_triangles": 256, "proof": {"held_seconds": seconds, "mode": mode},
            }
            write(args.output / f"{label}-{stage}.json", config)
    write(args.output / "control.json", {
        "branch_sha256": BRANCH_DIGEST, "bounds": envelope, "actor": actor,
        "oracle_sha256": sha256((args.oracle_dir / "skin_pose_oracle.py").read_bytes()).hexdigest(),
        "predicted_donor_plus_z": prediction,
    })


if __name__ == "__main__":
    main()
