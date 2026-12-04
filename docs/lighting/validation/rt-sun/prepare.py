"""Prepare a packed-room source and independently check its two reference rays."""
import argparse
import copy
import itertools
import json
import math
from pathlib import Path
import shutil
import struct
import sys


def dump(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")


def receiver_point(eye, pixel, tan_y):
    x, y = pixel
    return [
        eye[0] + ((x + .5) / 320 * 2 - 1) * (320 / 180) * tan_y * 8,
        eye[1] + (1 - (y + .5) / 180 * 2) * tan_y * 8,
        4.0,
    ]


def hits(point, direction, blocker, radii):
    intervals = [
        sorted(((b - r - origin) / d, (b + r - origin) / d))
        for origin, d, b, r in zip(point, direction, blocker, radii)
    ]
    return max(0, *(a for a, _ in intervals)) <= min(b for _, b in intervals)


here = Path(__file__).resolve().parent
root = here.parents[3]
sys.path.insert(0, str(root / "tools"))
from native_record_authoring import DEFAULT_COOKER, add_visual_records

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("output", type=Path)
parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
args = parser.parse_args()
out = args.output
out.mkdir(parents=True, exist_ok=False)
src = out / "source"
shutil.copytree(root / "data/rtgi-wall", src)
room_dir = src / "world/portal-lab"
world = json.loads((room_dir / "index.json").read_text(encoding="utf8"))
room = json.loads((room_dir / "wall.json").read_text(encoding="utf8"))
world["id"] = "rt-sun-segments"
world["spaces"][0]["bounds"]["max"][1] = 16
room["placements"] = [p for p in room["placements"] if p["id"] != "offscreen-wall"]
world["record_bases"] = [b for b in world["record_bases"] if b["id"] != "donor"]
# Both reference receiver pixels lie beyond the stock raster shadow range.
room["sun"]["shadow_distance"] = 1.0

panel = world["meshes"][0]
payload = (src / panel["key"]).read_bytes()
assert len(payload) == 24 * 32 + 36 * 4
vertices = struct.iter_unpack("<8f", payload[:24 * 32])
mesh = copy.deepcopy(panel)
mesh.update(id="opaque-blocker", key="world/portal-lab/meshes/blocker.mesh")
radii = [.35, .35, .35]
mesh["bounds"] = {"min": [-r for r in radii], "max": radii}
scaled = bytearray()
for vertex in vertices:
    position = [vertex[i] * radii[i] / panel["bounds"]["max"][i] for i in range(3)]
    scaled.extend(struct.pack("<8f", *position, *vertex[3:]))
(src / mesh["key"]).write_bytes(scaled + payload[24 * 32:])
world["meshes"].append(mesh)
add_visual_records(
    args.cooker, src, world, "mundus.rtgi-wall", materials={},
    objects={"shade": {"geometry": {"kind": "mesh", "mesh": mesh["key"]},
                       "material_key": "mundus.rtgi-wall:0x3"}},
)

eye = world["spawn"]["pose"]["translation"]
direction = room["sun"]["direction"]
to_sun = [-n / math.hypot(*direction) for n in direction]
tan_y = math.tan(math.pi / 8)
center = receiver_point(eye, (160, 90), tan_y)
control = receiver_point(eye, (200, 90), tan_y)
blocker = [p + d * 8 for p, d in zip(center, to_sun)]
placement = next(p for p in room["placements"] if p["id"] == "sun-blocker")
placement["pose"]["translation"] = blocker
assert hits(center, to_sun, blocker, radii)
assert not hits(control, to_sun, blocker, radii)
for signs in itertools.product([-1, 1], repeat=3):
    corner = [p + s * r for p, s, r in zip(blocker, signs, radii)]
    assert corner[1] - eye[1] > tan_y * (eye[2] - corner[2])

dump(room_dir / "index.json", world)
dump(room_dir / "wall.json", room)
dump(out / "geometry.json", {
    "camera": eye,
    "receiver": center,
    "known_clear": control,
    "to_sun": to_sun,
    "offscreen_blocker": blocker,
    "half_extents": radii,
})
shutil.copyfile(here / "config.json", out / "config.json")
print("Validated eight offscreen corners, blocked pixel (160, 90), clear pixel (200, 90).")
