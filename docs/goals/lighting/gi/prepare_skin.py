"""Stage the proved wind branch in the native wall receiver fixture."""

import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
import shutil

from wall_geometry import CONFIG, ROOT, SOURCE, add, intersect, linear, lobe_samples, normalize, scene_boxes


BRANCH_DIGEST = "90c86a855d9151d84657079b4f54775e2812aa275885676fa06f6ea5a78085b0"
PLACEMENTS = {"clear": [12.4, 4, 4], "crossing": [26, 4, 12.25]}


def predict(index, scene, config, field, actor):
    bases, boxes = scene_boxes(index, scene)
    sun = normalize([-x for x in scene["sun"]["direction"]])

    def first(origin, ray):
        hits = ((hit[0], name, hit[1]) for name, box in boxes.items()
                if (hit := intersect(origin, ray, box)))
        return min(hits, default=None)

    def intersects_segment(origin, ray, distance):
        if actor is None:
            return False
        if all(low <= value <= high for value, (low, high) in zip(origin, actor)):
            return True
        hit = intersect(origin, ray, actor)
        return hit is not None and hit[0] <= distance

    known = unknown = term = 0
    for origin, ray, weight in lobe_samples([18.5, 3, 4], field, config["grid"], config["rays_per_probe"]):
        hit = first(origin, ray)
        if hit is None or hit[1:] != ("offscreen-wall", (0, -1)):
            continue
        point = add(add(origin, ray, hit[0]), [-1, 0, 0], 0.002)
        if first(point, sun) is not None:
            continue
        limit = min((bounds[d > 0] - p) / d for p, d, bounds in zip(point, sun, field))
        if intersects_segment(origin, ray, hit[0]) or intersects_segment(point, sun, limit):
            unknown += 1
        else:
            known += 1
            term += weight * -sun[0]
    incident = term * linear(bases["donor"]["color"][0]) * scene["sun"]["illuminance"] / math.pi
    return {"known_donor_rays": known, "unknown_donor_rays": unknown, "donor_plus_z": incident}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("branch", type=Path, help="existing converted-branch product directory")
    parser.add_argument("output", type=Path, help="fresh fixture directory")
    args = parser.parse_args()
    mesh = json.loads((args.branch / "mesh.json").read_text())
    branch = (args.branch / "payload" / mesh["key"]).read_bytes()
    if sha256(branch).hexdigest() != BRANCH_DIGEST or mesh["skin"]["joint_count"] != 5:
        raise ValueError("expected the verified five-joint wind branch product")
    index = json.loads((SOURCE / "index.json").read_text())
    scene = json.loads((SOURCE / "wall.json").read_text())
    config = json.loads(CONFIG.read_text())
    bounds = index["spaces"][0]["bounds"]
    world = list(zip(bounds["min"], bounds["max"]))
    paged = [(16, 32), world[1], world[2]]
    mesh["key"] = "world/portal-lab/meshes/wind-bent-branch.mesh"
    args.output.mkdir()
    receipt = {"branch_sha256": BRANCH_DIGEST, "variants": {}}
    for variant, position in [("original", None), *PLACEMENTS.items()]:
        output = args.output / variant / "source"
        shutil.copytree(ROOT / "data/rtgi-wall", output)
        actor = ([(o + lo - 0.0005, o + hi + 0.0005) for o, lo, hi in
                  zip(position, mesh["bounds"]["min"], mesh["bounds"]["max"])] if position else None)
        values = {name: predict(index, scene, config["ray_irradiance"], field, actor)
                  for name, field in [("whole_room", world), ("paged", paged)]}
        receipt["variants"][variant] = values
        if position is None:
            continue
        if not all(a <= lo < hi <= b for (a, b), (lo, hi) in zip(world, actor)):
            raise ValueError("actor envelope extends outside room")
        base = {"id": "animated-branch", "geometry": {"kind": "mesh", "mesh": mesh["id"]}, "color": [0.94, 0.52, 0.19]}
        placement = {"id": base["id"], "base": base["id"], "pose": {"translation": position, "rotation": [0, 0, 0, 1]}}
        variant_index = {**index, "meshes": [*index["meshes"], mesh], "base_objects": [*index["base_objects"], base]}
        variant_scene = {**scene, "placements": [*scene["placements"], placement]}
        (output / mesh["key"]).write_bytes(branch)
        (output / "world/portal-lab/index.json").write_text(json.dumps(variant_index), encoding="utf-8")
        (output / "world/portal-lab/wall.json").write_text(json.dumps(variant_scene), encoding="utf-8")
    for name in ("whole_room", "paged"):
        checks = receipt["variants"]
        original, clear, crossing = (checks[key][name] for key in ("original", "clear", "crossing"))
        if clear != original or crossing["unknown_donor_rays"] == 0 or not 20 < crossing["donor_plus_z"] < clear["donor_plus_z"]:
            raise ValueError(f"{name} does not have both known and unknown witness segments")
    (args.output / "geometry.json").write_text(json.dumps(receipt, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
