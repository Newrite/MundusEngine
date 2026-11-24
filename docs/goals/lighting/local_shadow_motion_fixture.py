"""Generate the native local shadow motion witness using ordinary V2 light records."""

import argparse
from copy import deepcopy
import json
import math
from pathlib import Path

from local_spot_fixture import INDEX_KEY, SCENE_KEY, SOURCE, pose, write_json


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


def prepare(root):
    root.mkdir(parents=True, exist_ok=False)
    source = root / "authoring"
    index = json.loads((SOURCE / INDEX_KEY).read_text(encoding="utf-8"))
    scene = json.loads((SOURCE / SCENE_KEY).read_text(encoding="utf-8"))
    index["id"] = SPACE
    index["spawn"]["space"] = SPACE
    scene_key = f"world/{SPACE}/scene.json"
    index["spaces"][0].update(id=SPACE, scene=scene_key)
    index["base_objects"][1]["geometry"]["primitive"]["size"] = STATIC_SIZE
    index["base_objects"][1]["color"] = [0.01] * 3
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

    write_json(source, INDEX_KEY, index)
    write_json(source, scene_key, scene)
    write_json(source, f"local-lights/{SPACE}.json", lights)
    write_json(source, "settings/packed-placements.json",
               json.loads(PLACEMENT_POLICY.read_text(encoding="utf-8")))
    write_json(root, "motion.json", dict(
        version=1, space=SPACE, point="motion-point", spot="motion-spot",
        blockers=["point-static", "spot-static"], caster_size=DYNAMIC_SIZE, steps=steps))
    write_json(root, "viewer.json", dict(
        window=dict(resolution=[1280, 720], present_mode="auto_vsync"),
        exterior_atmosphere=dict(exposure_ev100=2.0), load_delay_ms=0))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    prepare(parser.parse_args().directory)
