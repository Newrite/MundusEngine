"""Stage the proved wind branch in the native wall receiver fixture."""

import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
import shutil
import struct

from wall_geometry import (
    CONFIG, ROOT, SOURCE, WALL_PACKAGE, add, diagnostic_viewer, intersect, linear, lobe_samples,
    normalize, scene_boxes, wall_definitions,
)
from native_record_authoring import DEFAULT_COOKER, add_visual_records


BRANCH_DIGEST = "90c86a855d9151d84657079b4f54775e2812aa275885676fa06f6ea5a78085b0"
PLACEMENTS = {"clear": [12.4, 4, 4], "crossing": [26, 4, 12.25]}


def f32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


def outward(value, upward):
    rounded = f32(value)
    if rounded == 0:
        bits = 1 if upward else 0x80000001
    else:
        bits, = struct.unpack("<I", struct.pack("<f", rounded))
        bits += 1 if (rounded > 0) == upward else -1
    return struct.unpack("<f", struct.pack("<I", bits))[0]


def padded_actor(mesh, pose):
    if pose["rotation"] != [0, 0, 0, 1]:
        raise ValueError("native wall control expects an axis-aligned actor")
    position = list(map(f32, pose["translation"]))
    pad = 64 * mesh["skin"]["joint_count"] * (2**-23 * math.hypot(*position) + 2**-126)
    return [[f32(o + outward(f32(lo) - pad, False)), f32(o + outward(f32(hi) + pad, True))]
            for o, lo, hi in zip(position, mesh["bounds"]["min"], mesh["bounds"]["max"])]


def donor_paths(index, scene, config, world, field):
    _, boxes = scene_boxes(index, scene)
    sun = normalize([-x for x in scene["sun"]["direction"]])

    def first(origin, ray):
        hits = ((hit[0], name, hit[1]) for name, box in boxes.items()
                if (hit := intersect(origin, ray, box)))
        return min(hits, default=None)

    def exit_at(origin, ray, region):
        return min((bounds[d > 0] - p) / d for p, d, bounds in zip(origin, ray, region) if d != 0)

    for origin, ray, weight in lobe_samples([18.5, 3, 4], field, config["grid"], config["rays_per_probe"]):
        hit = first(origin, ray)
        if hit is None or hit[1:] != ("offscreen-wall", (0, -1)):
            continue
        point = add(add(origin, ray, hit[0]), [-1, 0, 0], 0.002)
        if first(point, sun) is not None:
            continue
        limit = exit_at(point, sun, field)
        if limit + 1e-6 < exit_at(point, sun, world):
            continue
        yield ((origin, ray, hit[0]), (point, sun, limit)), weight * -sun[0]


def donor_incident(_index, scene, term):
    donor = wall_definitions(diagnostic_viewer())["donor"]
    return term * linear(donor["surface_color"][0]) * scene["sun"]["illuminance"] / math.pi


def box_segment(actor, origin, ray, distance):
    if actor is None:
        return False
    near, far = 0, distance
    for o, d, (lo, hi) in zip(origin, ray, actor):
        if d == 0:
            if not lo <= o <= hi:
                return False
        else:
            a, b = sorted(((lo - o) / d, (hi - o) / d))
            near, far = max(near, a), min(far, b)
    return near <= far


def predict(index, scene, config, world, field, actor):
    known = unknown = term = 0
    for segments, weight in donor_paths(index, scene, config, world, field):
        if any(box_segment(actor, *segment) for segment in segments):
            unknown += 1
        else:
            known += 1
            term += weight
    incident = donor_incident(index, scene, term)
    return {"known_donor_rays": known, "unknown_donor_rays": unknown, "donor_plus_z": incident}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("branch", type=Path, help="existing converted-branch product directory")
    parser.add_argument("output", type=Path, help="fresh fixture directory")
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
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
        pose = {"translation": position, "rotation": [0, 0, 0, 1]}
        actor = padded_actor(mesh, pose) if position else None
        values = {name: predict(index, scene, config["ray_irradiance"], world, field, actor)
                  for name, field in [("whole_room", world), ("paged", paged)]}
        receipt["variants"][variant] = values
        if position is None:
            continue
        if not all(a <= lo < hi <= b for (a, b), (lo, hi) in zip(world, actor)):
            raise ValueError("actor envelope extends outside room")
        actor_id = "animated-branch"
        placement = {"id": actor_id, "base": actor_id, "pose": pose}
        variant_index = {**index, "meshes": [*index["meshes"], mesh]}
        variant_scene = {**scene, "placements": [*scene["placements"], placement]}
        (output / mesh["key"]).write_bytes(branch)
        add_visual_records(
            args.cooker, output, variant_index, WALL_PACKAGE,
            materials={actor_id: {"color": [0.94, 0.52, 0.19]}},
            objects={actor_id: {"geometry": {"kind": "mesh", "mesh": mesh["key"]}, "material": actor_id}},
        )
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
