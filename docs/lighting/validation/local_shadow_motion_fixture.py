"""Generate the native local shadow motion witness using ordinary V2 light records."""

import argparse
from copy import deepcopy
import json
import math
from pathlib import Path
import shutil
import subprocess

from local_spot_fixture import INDEX_KEY, SCENE_KEY, SOURCE, SOURCE_PACKAGE, pose, write_json
from native_record_authoring import DEFAULT_COOKER, add_visual_records


SPACE = "local-shadow-motion"
POINT = (-6.0, 4.6, 1.3)
SPOT = (6.0, 4.6, 1.3)
POINT_STATIC = (-4.5, 1.7, -11.9)
SPOT_STATIC = (4.5, 1.7, -11.9)
POINT_LIT = (-6.5, 1.7, -11.9)
SPOT_LIT = (6.5, 1.7, -11.9)
POINT_DYNAMIC = (-2.0, 1.7, -11.9)
SPOT_DYNAMIC = (2.0, 1.7, -11.9)
IDLE = (0.0, 6.1, 1.2)
STATIC_SIZE = (0.36, 0.36, 0.26)
DYNAMIC_SIZE = (0.27, 0.33, 0.24)
PLACEMENT_POLICY = SOURCE.parent / "coastal-packed-placements/settings/packed-placements.json"
GROUP_MESH = "motion-shadow-blocker"
GROUP_GRIDS = (4, 2, 1)
CASTER_GRID_SIDE = 13
GENERATED_ERROR_TEXELS = 0.8


def segment(origin, point, t):
    return tuple(a + (b - a) * t for a, b in zip(origin, point))


def aim(direction, yaw_offset=0.0):
    x, y, z = direction
    yaw = math.atan2(-x, -z) + yaw_offset
    pitch = math.atan2(y, math.hypot(x, z))
    s, c = math.sin(yaw / 2), math.cos(yaw / 2)
    a, b = math.sin(pitch / 2), math.cos(pitch / 2)
    return (c * a, s * b, -s * a, c * b)


def light_pose(position, rotation=(0, 0, 0, 1), range_meters=18.0):
    return dict(translation=position, rotation=rotation, range_meters=range_meters)


def box_geometry(grid):
    vertices, indices = [], []
    for axis in range(3):
        u, v = (axis + 1) % 3, (axis + 2) % 3
        for sign in (-1, 1):
            start = len(vertices)
            normal = [0, 0, 0]
            normal[axis] = sign
            for j in range(grid + 1):
                for i in range(grid + 1):
                    position = [0, 0, 0]
                    position[axis] = sign * STATIC_SIZE[axis] / 2
                    position[u] = (i / grid - 0.5) * STATIC_SIZE[u]
                    position[v] = (j / grid - 0.5) * STATIC_SIZE[v]
                    vertices.append(dict(position=position, normal=normal, uv=[i / grid, j / grid]))
            for j in range(grid):
                for i in range(grid):
                    a = start + j * (grid + 1) + i
                    b, d = a + 1, a + grid + 1
                    c = d + 1
                    indices.extend((a, b, c, a, c, d) if sign > 0 else (a, c, b, a, d, c))
    return dict(vertices=vertices, indices=indices)


def planar_blocker():
    side = CASTER_GRID_SIDE
    vertices, indices = [], []
    for y in range(side):
        for x in range(side):
            u, v = x / (side - 1), y / (side - 1)
            vertices.append(dict(position=[(u - 0.5) * STATIC_SIZE[0], (v - 0.5) * STATIC_SIZE[1], 0],
                                 normal=[0, 0, 1], uv=[u, v]))
    for y in range(side - 1):
        for x in range(side - 1):
            a = x + y * side
            indices.extend((a, a + 1, a + side, a + 1, a + side + 1, a + side))
    return dict(vertices=vertices, indices=indices)


def cook_fixture_mesh(root, source, index, cooker, mesh, stem):
    key = mesh["key"]
    description = root / f"{stem}-source.json"
    product = root / f"{stem}-mesh"
    write_json(root, description.name, mesh)
    subprocess.run([str(cooker), "mesh", str(description), str(product)], check=True)
    index["meshes"].append(json.loads((product / "mesh.json").read_bytes()))
    payload = source / key
    payload.parent.mkdir(parents=True, exist_ok=True)
    payload.write_bytes((product / "payload" / key).read_bytes())


def grouped_blockers(root, source, index, scene, cooker, compact_tier, generated_tier):
    mesh = dict(id=GROUP_MESH, key=f"assets/{GROUP_MESH}.mesh")
    if generated_tier:
        mesh["geometry"] = planar_blocker()
    else:
        # The same box is exact at all tiers. The LOD1 bound fits the point
        # face's projection at the blocker and exceeds the spot slice's.
        errors = (0.0014, 0.02) if compact_tier else (0.002, 0.01)
        mesh["geometry"] = box_geometry(GROUP_GRIDS[0])
        mesh["authored_lods"] = [dict(geometry=box_geometry(grid), error=error)
                                 for grid, error in zip(GROUP_GRIDS[1:], errors)]
    cook_fixture_mesh(root, source, index, cooker, mesh, "blocker")
    groups = []
    for placement in scene["placements"][1:3]:
        x, y, z = placement["pose"]["translation"]
        companion = (x, y + 0.8, z)
        scene["placements"].append(dict(id=f"{placement['id']}-companion", base="roof", pose=pose(*companion)))
        groups.append([(x, y, z), companion])
    return groups


def prepare(root, cooker=None, compact_tier=False, generated_tier=False, retained_layer=False,
            ledger_cooker=DEFAULT_COOKER):
    root.mkdir(parents=True, exist_ok=False)
    source = root / "authoring"
    shutil.copytree(SOURCE / "records", source / "records")
    index = json.loads((SOURCE / INDEX_KEY).read_text(encoding="utf-8"))
    scene = json.loads((SOURCE / SCENE_KEY).read_text(encoding="utf-8"))
    index["id"] = SPACE
    index["spawn"]["space"] = SPACE
    scene_key = f"world/{SPACE}/scene.json"
    index["spaces"][0].update(id=SPACE, scene=scene_key)
    scene.update(space=SPACE, sun=None)
    scene["placements"] = scene["placements"][:1]
    for name, origin, patch in (("point-static", POINT, POINT_STATIC),
                                ("spot-static", SPOT, SPOT_STATIC)):
        scene["placements"].append(dict(id=name, base="roof", pose=pose(*segment(origin, patch, 0.3))))

    direction = tuple(b - a for a, b in zip(SPOT, SPOT_STATIC))
    lights = dict(version=2, space=SPACE,
                  point_lights=[dict(id="motion-point", position=POINT, color=[1, 0, 0],
                                     lumens=85_000, range_meters=18, shadows=True)],
                  spot_lights=[dict(id="motion-spot", position=SPOT, direction=direction,
                                    color=[0, 0, 1], lumens=120_000, range_meters=18,
                                    inner_angle_degrees=12, outer_angle_degrees=18,
                                    shadows=True, volumetric=False)])
    baseline = dict(point=light_pose(POINT), spot=light_pose(SPOT, aim(direction)), caster=IDLE)
    steps = []

    def step(name, pair, *, motion_ms=500, point=None, spot=None, caster=None):
        state = deepcopy(baseline)
        if point:
            state["point"].update(point)
        if spot:
            state["spot"].update(spot)
        if caster is not None:
            state["caster"] = caster
        steps.append(dict(name=name, pair=pair, motion_ms=motion_ms, **state))

    point_pair = [POINT_STATIC, POINT_LIT]
    spot_pair = [SPOT_STATIC, SPOT_LIT]
    step("point-stationary", point_pair, motion_ms=0)
    step("spot-stationary", spot_pair, motion_ms=0)
    step("point-rotate", point_pair, point=dict(rotation=(0, 0.5, 0, math.sqrt(0.75))))
    step("point-rotation-return", point_pair)
    step("point-translate-mid", point_pair, point=dict(translation=(-5.35, 4.6, 1.3)))
    step("point-translate", point_pair, point=dict(translation=(-4.7, 4.6, 1.3)))
    step("point-return", point_pair)
    step("point-range", point_pair, point=dict(range_meters=9.5))
    step("point-caster-clear", [POINT_DYNAMIC, POINT_LIT])
    step("point-caster-block", [POINT_DYNAMIC, POINT_LIT], caster=segment(POINT, POINT_DYNAMIC, 0.3))
    step("point-caster-return", [POINT_DYNAMIC, POINT_LIT])
    step("spot-rotate", spot_pair, spot=dict(rotation=aim(direction, 0.48)))
    step("spot-rotation-return", spot_pair)
    step("spot-translate-mid", spot_pair, spot=dict(translation=(6.65, 4.6, 1.3)))
    step("spot-translate", spot_pair, spot=dict(translation=(7.3, 4.6, 1.3)))
    step("spot-return", spot_pair)
    step("spot-range", spot_pair, spot=dict(range_meters=9.5))
    step("spot-caster-clear", [SPOT_DYNAMIC, SPOT_LIT])
    step("spot-caster-block", [SPOT_DYNAMIC, SPOT_LIT], caster=segment(SPOT, SPOT_DYNAMIC, 0.3))
    step("settled-return", spot_pair)

    groups = grouped_blockers(root, source, index, scene, cooker, compact_tier, generated_tier) if cooker else None
    blocker_geometry = ({"kind": "mesh", "mesh": f"assets/{GROUP_MESH}.mesh"} if groups is not None
                        else {"kind": "box", "sizeMeters": STATIC_SIZE})
    materials = {"roof": {"color": [0.01] * 3}}
    objects = {"roof": {"geometry": blocker_geometry, "material": "roof"}}
    if retained_layer:
        # Closed boxes behind the point light, outside both the main eye and the spot cone.
        # A different material keeps this independently identified pair in its own group.
        name = "retained-control"
        materials[name] = {"color": [0.035] * 3}
        objects[name] = {"geometry": blocker_geometry, "material": name}
        control = [[POINT[0], POINT[1] - 0.19, 1.87], [POINT[0], POINT[1] + 0.19, 1.87]]
        for i, location in enumerate(control):
            scene["placements"].append(dict(id=f"retained-control-{i}", base=name, pose=pose(*location)))
    add_visual_records(cooker or ledger_cooker, source, index, SOURCE_PACKAGE,
                       materials=materials, objects=objects)
    write_json(source, INDEX_KEY, index)
    write_json(source, scene_key, scene)
    write_json(source, f"local-lights/{SPACE}.json", lights)
    write_json(source, "settings/packed-placements.json",
               json.loads(PLACEMENT_POLICY.read_text(encoding="utf-8")))
    motion = dict(
        version=1, space=SPACE, point="motion-point", spot="motion-spot",
        blockers=["point-static", "spot-static"], caster_size=DYNAMIC_SIZE, steps=steps)
    viewer = dict(
        window=dict(resolution=[1280, 720], present_mode="auto_vsync"),
        exterior_atmosphere=dict(exposure_ev100=2.0), load_delay_ms=0)
    if groups is not None:
        motion["grouped_blockers"] = groups
        viewer.update(static_mesh_batch=True, static_mesh_batch_cell_meters=16)
    if retained_layer:
        motion["retained_control"] = control
    if compact_tier:
        tiers = [dict(tier=level, elements=36 * grid ** 2) for level, grid in enumerate(GROUP_GRIDS)]
        motion["compact_witness"] = dict(source=tiers[2], shadows=[tiers[1], tiers[0]])
    if generated_tier:
        motion["generated_witness"] = dict(source_elements=6 * (CASTER_GRID_SIDE - 1) ** 2,
                                          blocker_half_extents=[STATIC_SIZE[0] / 2, STATIC_SIZE[1] / 2, 0],
                                          error_texels=GENERATED_ERROR_TEXELS)
        viewer["exterior_shadows"] = dict(local_lod_error_texels=GENERATED_ERROR_TEXELS)
    write_json(root, "motion.json", motion)
    write_json(root, "viewer.json", viewer)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--grouped-cooker", type=Path, help="mundus-cook executable for the grouped rigid mesh arm")
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER,
                        help="mundus-cook for the ungrouped fixture's Records ledger")
    tier_arm = parser.add_mutually_exclusive_group()
    tier_arm.add_argument("--compact-tier", action="store_true", help="require independent authored compact tiers")
    tier_arm.add_argument("--generated-tier", action="store_true", help="require an automatic compact tier and exact fallback")
    tier_arm.add_argument("--retained-layer", action="store_true", help="require a completed nonempty stock point face")
    args = parser.parse_args()
    if (args.compact_tier or args.generated_tier or args.retained_layer) and args.grouped_cooker is None:
        parser.error("local tier and retained-layer witnesses require --grouped-cooker")
    prepare(args.directory, args.grouped_cooker, args.compact_tier, args.generated_tier,
            args.retained_layer, args.cooker)
