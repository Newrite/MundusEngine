"""Stage a held-pose and live-motion native control using the verified wall branch."""

import argparse
from hashlib import sha256
import json
from pathlib import Path
import shutil

from prepare_skin import BRANCH_DIGEST, padded_actor


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, obj):
    path.write_text(json.dumps(obj, indent=2), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("conservative_inputs", type=Path)
    parser.add_argument("output", type=Path, help="fresh fixture directory")
    args = parser.parse_args()
    source = args.output / "source"
    shutil.copytree(args.conservative_inputs / "crossing/source", source)
    base = source / "world/portal-lab"
    index = read(base / "index.json")
    scene = read(base / "wall.json")
    actor, = (p for p in scene["placements"] if p["id"] == "animated-branch")
    material, = (b for b in index["base_objects"] if b["id"] == actor["base"])
    mesh, = (m for m in index["meshes"] if m["id"] == material["geometry"]["mesh"])
    if sha256((source / mesh["key"]).read_bytes()).hexdigest() != BRANCH_DIGEST:
        raise ValueError("expected the proved five-joint branch payload")
    actor["pose"]["translation"] = [20.25, 4, 8.5]
    material["color"] = [0, 0, 0]
    envelope = padded_actor(mesh, actor["pose"])
    bounds = index["spaces"][0]["bounds"]
    if not all(a <= lo < hi <= b for a, b, (lo, hi) in zip(bounds["min"], bounds["max"], envelope)):
        raise ValueError("actor leaves the mounted room")
    write(base / "index.json", index)
    write(base / "wall.json", scene)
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
        "predicted_donor_plus_z": {"pose-0": 106.362, "pose-05": 125.993, "rest": 106.362},
    })


if __name__ == "__main__":
    main()
