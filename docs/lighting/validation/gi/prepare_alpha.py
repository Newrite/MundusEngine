"""Generate the paged Wall alpha control and an independent finite-ray oracle."""
import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
import shutil
import struct

from wall_geometry import CONFIG, ROOT, SOURCE, WALL_PACKAGE, add, geometry, intersect, linear, lobe_samples, normalize, scene_boxes
from native_record_authoring import DEFAULT_COOKER, add_visual_records


VARIANTS = ("opaque", "covered", "holes", "ambiguous", "batched")
SHIFT = 248
SIZE = 8
CUTOFF = .5
SELECTED = "alpha-interposer"
TEX_RGB = (224, 48, 32)
BASE_RGB = (.9, .8, .7)
DONOR_RGB = (.20, .86, .25)
CARD_CENTER = (24.75, 4., 256.5)
CARD_BOUNDS = ((-.001, .001), (-3.5, 3.5), (-6.5, 3.5))
UVS = ((.08, .08), (.30, .08), (.30, .30), (.08, .30))
TRIANGLES = ((0, 1, 2), (0, 2, 3))


def read(path):
    return json.loads(path.read_text())


def write(path, data):
    path.write_text(json.dumps(data, indent=2), encoding="utf-8")


def texture(variant):
    def alpha(x, y):
        if variant == "holes":
            return 255 if x >= SIZE // 2 and y >= SIZE // 2 else 0
        if variant == "ambiguous":
            return 0 if x < SIZE // 2 and y < SIZE // 2 else 255
        return 255
    n = SIZE
    rows = [[alpha(x, y) for x in range(n)] for y in range(n)]
    mips = []
    while True:
        mips.append(rows)
        if n == 1:
            break
        rows = [[(sum(rows[2*y+dy][2*x+dx] for dy in (0, 1) for dx in (0, 1)) + 2) // 4
                 for x in range(n // 2)] for y in range(n // 2)]
        n //= 2
    raw = bytes(v for mip in mips for row in mip for a in row for v in (*TEX_RGB, a))
    return raw, mips


def bilinear(rows, uv):
    n = len(rows)
    x, y = (max(0, min(n-1, k*n-.5)) for k in uv)
    i, j = int(x), int(y)
    a, b = x-i, y-j
    return sum(rows[min(j+dy,n-1)][min(i+dx,n-1)] * wy * wx
               for dy, wy in enumerate((1-b, b)) for dx, wx in enumerate((1-a, a))) / 255


def oracle(index, scene, config, mips, variant):
    bases, rigid = scene_boxes(index, scene)
    # This oracle works in the original Wall coordinates. Added card geometry
    # and receiver field are translated together by an exact integral offset.
    world = list(zip(index["spaces"][0]["bounds"]["min"], index["spaces"][0]["bounds"]["max"]))
    field = geometry()["field"]
    sun = normalize([-v for v in scene["sun"]["direction"]])
    selected_rgb = tuple(linear(v) * linear(t / 255) for v, t in zip(BASE_RGB, TEX_RGB))
    colors = {p["id"]: tuple(map(linear, DONOR_RGB if p["id"] == "offscreen-wall" else bases[p["base"]]["color"]))
              for p in scene["placements"]}
    colors[SELECTED] = selected_rgb
    x = CARD_CENTER[0]
    y0, y1 = (CARD_CENTER[1]+y for y in CARD_BOUNDS[1])
    z0, z1 = (CARD_CENTER[2]-SHIFT+z for z in CARD_BOUNDS[2])

    def exit_at(origin, direction, bounds):
        return min((span[d > 0]-o)/d for o, d, span in zip(origin, direction, bounds) if d)

    def query(origin, direction, limit, from_light):
        hit = min(((h[0], key, h[1]) for key, bounds in rigid.items()
                   if (h := intersect(origin, direction, bounds)) and h[0] <= limit), default=None)
        if not direction[0]:
            return hit, False
        t = (x-origin[0])/direction[0]
        if not .001 <= t <= (hit[0] if hit else limit):
            return hit, False
        _, y, z = add(origin, direction, t)
        if not (y0 <= y <= y1 and z0 <= z <= z1):
            return hit, False
        if variant != "opaque":
            uv = (.08 + .22*(z-z0)/(z1-z0), .08 + .22*(y-y0)/(y1-y0))
            covered = [bilinear(mip, uv) >= CUTOFF for mip in mips]
            if not any(covered):
                return hit, False
            if not all(covered) or (direction[0] >= 0 if from_light else direction[0] <= 0):
                return hit, True
        return (t, SELECTED, (0, -1)), False

    rgb, coverage, uncertainty = [0.] * 3, 0., 0.
    for origin, ray, weight in lobe_samples([18.5, 3, 4], field, config["grid"], config["rays_per_probe"]):
        hit, unknown = query(origin, ray, exit_at(origin, ray, field), False)
        if unknown:
            uncertainty += weight
        if unknown or hit is None or hit[2] is None:
            continue
        distance, name, (axis, side) = hit
        if -ray[axis] * side <= 0:
            continue
        cosine = sun[axis] * side
        if cosine <= 0:
            coverage += weight
            continue
        point = add(origin, ray, distance)
        point[axis] += .002 * side
        if not all(lo <= p <= hi for p, (lo, hi) in zip(point, field)):
            continue
        limit = exit_at(point, sun, field)
        blocker, unknown = query(point, sun, limit, True)
        if unknown:
            uncertainty += weight
            continue
        if blocker is not None:
            coverage += weight
            continue
        if limit + 1e-6 < exit_at(point, sun, world):
            continue
        coverage += weight
        factor = scene["sun"]["illuminance"] * cosine / math.pi * weight
        rgb = [acc + factor*c for acc, c in zip(rgb, colors[name])]
    return {"incident_rgb": rgb, "coverage": coverage, "mask_uncertainty": uncertainty}


def geometry_mesh(key, bounds, vertices, faces):
    raw = b"".join(struct.pack("<8f", *row) for row in vertices)
    raw += b"".join(struct.pack("<3I", *tri) for tri in faces)
    descriptor = {"id": key, "key": f"world/portal-lab/meshes/{key}.mesh",
                  "bounds": {"min": [a for a, _ in bounds], "max": [b for _, b in bounds]},
                  "lods": [{"vertices": len(vertices), "indices": len(faces)*3, "error": 0}]}
    return descriptor, raw


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="fresh output directory")
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
    args = parser.parse_args()
    original_index, original_scene, config = (read(p) for p in (SOURCE/"index.json", SOURCE/"wall.json", CONFIG))
    vertices = [(*p, -1., 0., 0., *uv) for p, uv in zip(
        ((0,-3.5,-6.5), (0,-3.5,3.5), (0,3.5,3.5), (0,3.5,-6.5)), UVS)]
    card, card_raw = geometry_mesh(SELECTED, CARD_BOUNDS, vertices, TRIANGLES)
    # Keep the green wall's existing physical box, emitted now as a direct mesh.
    receiver_raw = (ROOT / "data/rtgi-wall" / original_index["meshes"][0]["key"]).read_bytes()
    scaled = [(x/16, y*7/6, z*14, nx, ny, nz, u, v) for x,y,z,nx,ny,nz,u,v in struct.iter_unpack("<8f", receiver_raw[:24*32])]
    donor, donor_raw = geometry_mesh("green-wall", ((-.25,.25),(-3.5,3.5),(-3.5,3.5)), scaled,
                                     tuple(struct.iter_unpack("<3I", receiver_raw[24*32:])))
    args.output.mkdir()
    predictions = {}
    for variant in VARIANTS:
        source = args.output / variant / "source"
        shutil.copytree(ROOT / "data/rtgi-wall", source)
        index, scene = (read(source / "world/portal-lab" / f) for f in ("index.json", "wall.json"))
        index["spawn"]["pose"]["translation"][2] += SHIFT
        for end in index["spaces"][0]["bounds"].values():
            end[2] += SHIFT
        for placement in scene["placements"]:
            placement["pose"]["translation"][2] += SHIFT
        card_placement = {"id": SELECTED, "base": SELECTED,
                          "pose": {"translation": list(CARD_CENTER), "rotation": [0,0,0,1]}}
        scene["placements"].append(card_placement)
        if variant == "batched":
            scene["placements"].append({**card_placement, "id": "second-alpha-interposer",
                                        "pose": {**card_placement["pose"], "translation": [27., 4., 256.5]}})
        surface = {"color": BASE_RGB, "baseColorTexture": "alpha-control"}
        if variant != "opaque":
            surface["alpha"] = {"mode": "mask", "cutoff": CUTOFF}
        index["meshes"].extend((card, donor))
        key = "world/portal-lab/textures/alpha-control.rgba8"
        index["textures"] = [{"id": "alpha-control", "key": key, "format": "base_color_srgb", "width": SIZE, "height": SIZE}]
        (source/key).parent.mkdir()
        raw, mips = texture(variant)
        (source/key).write_bytes(raw)
        (source/card["key"]).write_bytes(card_raw)
        (source/donor["key"]).write_bytes(donor_raw)
        add_visual_records(
            args.cooker, source, index, WALL_PACKAGE, textures=("alpha-control",),
            materials={SELECTED: surface, "donor": {"color": DONOR_RGB}},
            objects={
                SELECTED: {"geometry": {"kind": "mesh", "mesh": card["key"]}, "material": SELECTED},
                "donor": {"geometry": {"kind": "mesh", "mesh": donor["key"]}, "material": "donor"},
            },
        )
        write(source/"world/portal-lab/index.json", index)
        write(source/"world/portal-lab/wall.json", scene)
        if variant != "batched":
            predictions[variant] = oracle(original_index, original_scene, config["ray_irradiance"], mips, variant)
        predictions.setdefault(variant, {})["texture_sha256"] = sha256(raw).hexdigest()
        predictions[variant]["last_alpha"] = mips[-1][0][0]
    for gain, name in ((False, "normal"), (True, "muted")):
        cfg = read(CONFIG)
        cfg["ray_irradiance"]["rigid_albedo_material"] = SELECTED
        cfg["ray_irradiance"]["receiver"]["hdr_mute_probe_rgb"] = gain
        write(args.output / f"{name}.json", cfg)
    write(args.output / "prediction.json", predictions)


if __name__ == "__main__":
    main()
