"""Generate matched spotlight shadow controls through the authored world format."""

import argparse
from copy import deepcopy
import json
from pathlib import Path
import shutil
import sys


ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tools"))
from native_record_authoring import DEFAULT_COOKER, add_visual_records

SOURCE = ROOT / "data" / "volumetric-spot-lab"
SOURCE_PACKAGE = "mundus.volumetric-spot-lab"
ROOF_MATERIAL = f"{SOURCE_PACKAGE}:0x2"
INDEX_KEY = "world/portal-lab/index.json"
SCENE_KEY = "world/volumetric-spot-lab/spaces/witness.json"
WORLD = "local-shadow-priority"
PLANE_BYTES = 2048 * 2048 * 4


def pose(x, y, z, backwards=False):
    return {
        "translation": [x, y, z],
        "rotation": [0, 1, 0, 0] if backwards else [0, 0, 0, 1],
    }


def write_json(root, key, content):
    path = root / key
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(content, indent=2) + "\n", encoding="utf-8")


def make_fixture(target, spawn, rooms, fog=False, cooker=DEFAULT_COOKER):
    index = json.loads((SOURCE / INDEX_KEY).read_text(encoding="utf-8"))
    scene = json.loads((SOURCE / SCENE_KEY).read_text(encoding="utf-8"))
    index["id"] = WORLD
    index["spawn"] = {"space": rooms[0], "pose": spawn}
    shutil.copytree(SOURCE / "records", target / "records")
    add_visual_records(
        cooker, target, index, SOURCE_PACKAGE, materials={},
        objects={"roof": {"geometry": {"kind": "box", "sizeMeters": [1, 0.2, 2]},
                          "material_key": ROOF_MATERIAL}},
    )
    bounds = index["spaces"][0]["bounds"]
    index["spaces"] = []
    for room in rooms:
        scene_key = f"world/{WORLD}/spaces/{room}.json"
        index["spaces"].append({"id": room, "scene": scene_key, "bounds": bounds})
        room_scene = deepcopy(scene)
        room_scene["space"] = room
        room_scene["placements"] = [scene["placements"][0]]
        lights = []
        for name, x in (("west", -4), ("east", 4)):
            room_scene["placements"].append(
                {"id": f"roof-{name}", "base": "roof", "pose": pose(x, 3.4, -6.1)}
            )
            lights.append({
                "id": name,
                "position": [x, 4.6, -2],
                "direction": [0, -0.29, -1],
                "color": [1, 0.64, 0.4] if room == "room-b" else [1, 1, 1],
                "lumens": 120_000,
                "range_meters": 13.2,
                "inner_angle_degrees": 11,
                "outer_angle_degrees": 15,
                "shadows": True,
                "volumetric": fog and name == "west",
            })
        write_json(target, scene_key, room_scene)
        write_json(target, f"local-lights/{room}.json", {
            "version": 2,
            "space": room,
            "point_lights": [],
            "spot_lights": lights,
        })
    if len(rooms) == 2:
        # Both local +Z axes point along world -Z into their respective rooms.
        index["portals"] = [{
            "id": "spot-priority-portal",
            "a": {"space": rooms[0], "pose": pose(0, 1.7, 1.5, backwards=True)},
            "b": {"space": rooms[1], "pose": pose(0, 1.7, 1.5, backwards=True)},
            "frame_half_size": [1.3, 1.6],
            "half_size": [1.1, 1.45],
        }]
    write_json(target, INDEX_KEY, index)


def prepare_capture_inputs(directory):
    for name in ("stock", "zero-plane", "one-plane", "two-planes", "one-plane-fade", "one-plane-fog"):
        settings = json.loads((directory / f"{name}.json").read_text(encoding="utf-8"))
        settings["exterior_atmosphere"]["exposure_ev100"] = 2.0
        if name == "one-plane-fog":
            settings["local_spot_shadows"]["fade_ms"] = 250
        write_json(directory, f"optics-{name}.json", settings)

    write_json(directory, "optical-fixture.json", {
        "version": 1,
        "settle_ms": 2000,
        "hdr_pairs": [
            [[-4, 1.7, -11.9], [-5.65, 1.7, -11.9]],
            [[4, 1.7, -11.9], [5.65, 1.7, -11.9]],
            [[0, 1.7, -11.9], [-5.65, 1.7, -11.9]],
        ],
    })
    lateral_motion = [
        {"duration_ms": duration, **pose(x, 1.7, 0)}
        for x in (2.8, -2.8)
        for duration in (1700, 1200)
    ]
    for name, destination, transit in (
        ("handoff", pose(-2.8, 1.7, 0, backwards=True), 1000),
        ("fog", pose(11.5, 1.7, -10.8), 1600),
    ):
        write_json(directory, f"{name}-fixture.json", {
            "version": 1,
            "settle_ms": 2000,
            "motion": [*lateral_motion, {"duration_ms": transit, **destination},
                       {"duration_ms": 1200, **destination}],
        })


def prepare(directory, cooker=DEFAULT_COOKER):
    directory.mkdir(parents=True, exist_ok=False)
    make_fixture(directory / "left", pose(-2.8, 1.7, 0), ["room-a"], cooker=cooker)
    make_fixture(directory / "right", pose(2.8, 1.7, 0), ["room-a"], cooker=cooker)
    make_fixture(directory / "backwards", pose(0, 1.7, 0, backwards=True), ["room-a"], cooker=cooker)
    make_fixture(directory / "portal", pose(0, 1.7, -1), ["room-a", "room-b"], cooker=cooker)
    make_fixture(directory / "fog", pose(-2.8, 1.7, 0), ["room-a"], fog=True, cooker=cooker)
    settings = {
        "window": {"resolution": [1280, 720], "present_mode": "auto_vsync"},
        "exterior_atmosphere": {"exposure_ev100": 8.0},
        "load_delay_ms": 180,
    }
    write_json(directory, "stock.json", settings)
    for name, planes in (("zero-plane", 0), ("one-plane", 1), ("two-planes", 2)):
        settings["local_spot_shadows"] = {
            "active_depth_bytes": planes * PLANE_BYTES,
            "selection_budget_us": 100,
            "minimum_residency_ms": 150,
            "priority_margin": 0.15,
            "receipts": True,
        }
        write_json(directory, f"{name}.json", settings)
    settings["local_spot_shadows"]["active_depth_bytes"] = PLANE_BYTES
    write_json(directory, "one-plane-fade.json", {
        **settings,
        "local_spot_shadows": {**settings["local_spot_shadows"], "fade_ms": 250},
    })
    settings["lighting"] = {"volumetric_fog": {
        "enabled": True,
        "steps": 32,
        "distance_meters": 20,
        "extinction_per_meter": 0.075,
        "scattering_albedo": 0.85,
        "anisotropy": 0.0,
        "local_light_budget": 1,
    }}
    write_json(directory, "one-plane-fog.json", settings)
    prepare_capture_inputs(directory)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
    args = parser.parse_args()
    prepare(args.directory, args.cooker)
