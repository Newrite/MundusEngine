"""Generate matched local shadow cache arms with spatially varied opaque groups."""

import argparse
from copy import deepcopy
from itertools import product
import json
import math
from pathlib import Path
import random

from local_shadow_motion_fixture import (
    POINT, POINT_DYNAMIC, POINT_LIT, SPACE, SPOT, SPOT_DYNAMIC, SPOT_LIT,
    cook_fixture_mesh, prepare, segment,
)
from local_spot_fixture import INDEX_KEY, SOURCE_PACKAGE, pose, write_json
from native_record_authoring import add_visual_records


BANDS = {
    "point-near": ((-7.60, -4.10, 7), (4.50, 5.45, 3), (-5.40, -1.65, 8)),
    "point-far": ((-9.00, -3.00, 10), (3.80, 5.65, 4), (-10.70, -7.00, 8)),
    "spot-near": ((4.95, 6.41, 4), (4.39, 4.83, 2), (-5.40, -1.65, 8)),
    "spot-far": ((3.30, 6.80, 8), (3.70, 5.00, 4), (-10.70, -7.00, 8)),
}
KEY = "assets/mixed-shadow-rock.mesh"
SEED_POLICY = dict(min_static_triangles_per_megapixel=1,
                   update_texels_per_frame=16 * 1024 ** 2,
                   update_triangles_per_frame=1_000_000)


def rock_geometry(rings=16, slices=24):
    vertices, indices = [], []
    radii = (0.21, 0.18, 0.17)

    def vertex(theta, phi, u, v):
        ring = math.sin(theta)
        radial = (ring * math.cos(phi), math.cos(theta), ring * math.sin(phi))
        roughness = 1 + ring * (0.09 * math.sin(5 * phi + 2 * theta)
                                 + 0.06 * math.cos(3 * phi - 7 * theta))
        normal = [axis / radius for axis, radius in zip(radial, radii)]
        length = math.hypot(*normal)
        vertices.append(dict(position=[radius * axis * roughness for radius, axis in zip(radii, radial)],
                             normal=[axis / length for axis in normal], uv=[u, v]))

    vertex(0, 0, 0.5, 0)
    for i in range(1, rings):
        for j in range(slices):
            vertex(math.pi * i / rings, math.tau * j / slices, j / slices, i / rings)
    bottom = len(vertices)
    vertex(math.pi, 0, 0.5, 1)
    for j in range(slices):
        following = (j + 1) % slices
        indices.extend((0, 1 + following, 1 + j))
        for i in range(rings - 2):
            a, b = 1 + i * slices + j, 1 + i * slices + following
            indices.extend((a, b, a + slices, b, b + slices, a + slices))
        indices.extend((bottom - slices + j, bottom - slices + following, bottom))
    return dict(vertices=vertices, indices=indices)


def add_bands(scene, index, count, source, cooker):
    materials = {}
    objects = {}
    for band, (name, axes) in enumerate(BANDS.items()):
        base = f"mixed-{name}"
        materials[base] = {"color": [0.06 + 0.01 * band, 0.072, 0.081]}
        objects[base] = {"geometry": {"kind": "mesh", "mesh": KEY}, "material": base}
        rng = random.Random(31940 + band)
        lattice = list(product(*([a + (b - a) * i / (n - 1) for i in range(n)] for a, b, n in axes)))
        rng.shuffle(lattice)
        for i, position in enumerate(lattice[:count]):
            place = pose(*(v + rng.uniform(-0.028, 0.028) for v in position))
            angle = rng.uniform(-math.pi, math.pi) * 0.5
            place["rotation"] = [0, math.sin(angle), 0, math.cos(angle)]
            scene["placements"].append(dict(id=f"{base}-{i:03}", base=base, pose=place))
    add_visual_records(cooker, source, index, SOURCE_PACKAGE, materials=materials, objects=objects)


def add_calibration_steps(motion):
    baseline = motion["steps"][0]
    for kind, face, origin, patch, control in (("point", 4, POINT, POINT_DYNAMIC, POINT_LIT),
                                                ("spot", 0, SPOT, SPOT_DYNAMIC, SPOT_LIT)):
        blocked = segment(origin, patch, 0.3)
        clear = (blocked[0], blocked[1] + 0.65, blocked[2])
        for hold, mover in (("cold", clear), ("warm-clear", clear), ("warm-block", blocked), ("warm-return", clear)):
            step = deepcopy(baseline)
            step.update(name=f"mixed-{kind}-{hold}", pair=[patch, control], caster=mover,
                        motion_ms=0 if hold == "warm-clear" else 500)
            if hold == "cold":
                step["mixed_seed_build"] = dict(kind=kind, face=face)
            motion["steps"].append(step)


def generate(root, cooker, instances_per_band):
    available = min(math.prod(axis[2] for axis in band) for band in BANDS.values())
    if not 2 <= instances_per_band <= available:
        raise ValueError(f"fixture lattice needs 2–{available} instances per band")
    prepare(root, cooker)
    authoring = root / "authoring"
    scene_key = f"world/{SPACE}/scene.json"
    index = json.loads((authoring / INDEX_KEY).read_bytes())
    scene = json.loads((authoring / scene_key).read_bytes())
    geometry = rock_geometry()
    cook_fixture_mesh(root, authoring, index, cooker,
                      dict(id="mixed-shadow-rock", key=KEY, geometry=geometry), "mixed-shadow-rock")
    add_bands(scene, index, instances_per_band, authoring, cooker)
    write_json(authoring, INDEX_KEY, index)
    write_json(authoring, scene_key, scene)
    motion = json.loads((root / "motion.json").read_bytes())
    add_calibration_steps(motion)
    write_json(root, "motion.json", motion)
    viewer = json.loads((root / "viewer.json").read_bytes())
    write_json(root, "viewer-off.json", viewer)
    viewer["exterior_shadows"] = dict(mixed_local_seed=SEED_POLICY)
    write_json(root, "viewer-on.json", viewer)
    write_json(root, "mixed-workload.json", dict(instances_per_band=instances_per_band,
                                                 bands=list(BANDS), mesh_triangles=len(geometry["indices"]) // 3))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--cooker", type=Path, required=True)
    parser.add_argument("--instances-per-band", type=int, required=True)
    args = parser.parse_args()
    generate(args.directory, args.cooker, args.instances_per_band)
