"""Analytic preflight for the preregistered flat, axis-aligned wall fixture."""
import argparse
from functools import lru_cache
import itertools
import json
import math
import os
from pathlib import Path
import struct
import sys

ROOT = Path(__file__).resolve().parents[4]
SOURCE = ROOT / "data/rtgi-wall/world/portal-lab"
CONFIG = Path(__file__).with_name("wall-hdr.json")
WALL_PACKAGE = "mundus.rtgi-wall"
sys.path.insert(0, str(ROOT / "tools"))
from native_record_authoring import DEFAULT_VIEWER, inspect_objects


def add(point, direction, distance):
    return [x + d * distance for x, d in zip(point, direction)]


def normalize(vector):
    length = math.hypot(*vector)
    return [x / length for x in vector]


def linear(c):
    return ((c + 0.055) / 1.055) ** 2.4 if c > 0.04045 else c / 12.92


def intersect(origin, direction, bounds):
    entry, exit = -math.inf, math.inf
    for axis, (o, d, (lo, hi)) in enumerate(zip(origin, direction, bounds)):
        if abs(d) < 1e-12:
            if not lo <= o <= hi:
                return None
            continue
        near, far = sorted(((lo - o) / d, (hi - o) / d))
        if near > entry:
            entry, normal = near, (axis, -math.copysign(1, d))
        exit = min(exit, far)
    if entry > exit or exit <= 0.001:
        return None
    # A back-facing exit is unknown to the actual ray integrator.
    return (entry, normal) if entry > 0.001 else (exit, None)


def receiver_panel(mesh):
    """Certify that the actual streamed LOD is a closed box with outward flat normals."""
    assert mesh["lods"] == [{"vertices": 24, "indices": 36, "error": 0}]
    payload = (SOURCE.parents[1] / mesh["key"]).read_bytes()
    assert len(payload) == 24 * 32 + 36 * 4
    vertices = list(struct.iter_unpack("<8f", payload[:24 * 32]))
    indices = struct.unpack_from("<36I", payload, 24 * 32)
    bounds = list(zip(mesh["bounds"]["min"], mesh["bounds"]["max"]))
    assert bounds == [(-4, 4), (-3, 3), (-.25, .25)]
    faces = {}
    for i in range(0, len(indices), 3):
        a, b, c = (vertices[j] for j in indices[i:i + 3])
        n = a[3:6]
        assert n == b[3:6] == c[3:6] and sum(x*x for x in n) == 1
        axis, = (k for k in range(3) if n[k])
        u, v = (axis + 1) % 3, (axis + 2) % 3
        for p in (a, b, c):
            assert p[axis] == bounds[axis][n[axis] > 0] and p[u] in bounds[u] and p[v] in bounds[v]
        cross = (b[u]-a[u])*(c[v]-a[v]) - (c[u]-a[u])*(b[v]-a[v])
        assert cross*n[axis] > 0
        faces.setdefault((axis, n[axis]), []).append({(p[u], p[v]) for p in (a, b, c)})
    assert len(faces) == 6
    for triangles in faces.values():
        a, b = triangles
        p, q = a & b
        assert p[0] != q[0] and p[1] != q[1]  # shared diagonal, not overlapping half-faces
    return bounds


def diagnostic_viewer():
    return Path(os.environ.get("MUNDUS_DIAGNOSTIC_VIEWER", DEFAULT_VIEWER))


@lru_cache(maxsize=1)
def wall_definitions(viewer):
    authored = json.loads((SOURCE / "index.json").read_text())
    return inspect_objects(viewer, SOURCE.parents[1], authored, ("receiver", "donor", "shade"))


def scene_boxes(index, scene, extra=None):
    accepted = wall_definitions(diagnostic_viewer())
    bindings = {binding["id"]: binding["definition"] for binding in index["record_bases"]}
    assert all(bindings[name] == row["key"] for name, row in accepted.items())
    bases = {name: {"geometry": row["geometry"], "color": row["surface_color"]}
             for name, row in accepted.items()}
    if extra:
        bases.update(extra)
    mesh, = index["meshes"]
    assert bases["receiver"]["geometry"] == {"kind": "mesh", "mesh": mesh["key"]}
    panel = receiver_panel(mesh)
    boxes = {}
    for p in scene["placements"]:
        base = bases[p["base"]]
        assert p["pose"]["rotation"] == [0, 0, 0, 1]
        if p["id"] in ("inside", "outside"):
            assert p["base"] == "receiver"
            local = panel
        else:
            shape = base["geometry"]
            assert shape["kind"] == "box"
            local = [(-w/2, w/2) for w in shape["sizeMeters"]]
        boxes[p["id"]] = [(c+lo, c+hi) for c, (lo, hi) in zip(p["pose"]["translation"], local)]
    return bases, boxes


def lobe_samples(point, region, grid, samples, turned=False):
    coords=[(p-a)/(b-a)*n-0.5 for p,(a,b),n in zip(point,region,grid)]
    for side in itertools.product(range(2),repeat=3):
        indices=[max(0,min(n-1,math.floor(c)+s)) for c,s,n in zip(coords,side,grid)]
        mix=math.prod((c%1 if s else 1-c%1) for c,s in zip(coords,side))
        origin=[a+(i+0.5)*(b-a)/n for i,(a,b),n in zip(indices,region,grid)]
        directions=[]
        for i in range(samples):
            y=1-2*(i+0.5)/samples
            r=math.sqrt(1-y*y)
            d=[math.cos(i*2.39996323)*r,y,math.sin(i*2.39996323)*r]
            if turned:
                d=[-d[0],d[1],-d[2]]
            if d[2]>0:
                directions.append(d)
        total=sum(d[2] for d in directions)
        for d in directions:
            yield origin,d,mix*d[2]/total


def geometry(turned=False):
    index = json.loads((SOURCE / "index.json").read_text())
    scene = json.loads((SOURCE / "wall.json").read_text())
    config = json.loads(CONFIG.read_text())
    camera = index["spawn"]["pose"]["translation"]
    assert index["spawn"]["pose"]["rotation"] == [0, 0, 0, 1]
    bases,boxes=scene_boxes(index,scene)
    sun = normalize([-x for x in scene["sun"]["direction"]])
    width, height = config["window"]["resolution"]
    half_y = math.tan(math.pi / 8)  # Bevy default PerspectiveProjection.
    def eye_ray(pixel):
        u, v = [(p + 0.5) / size for p, size in zip(pixel, (width, height))]
        return normalize([(2*u-1)*half_y*width/height, (1-2*v)*half_y, -1])

    def trace(o, d):
        hits = [(hit[0], name, hit[1]) for name, bounds in boxes.items() if (hit := intersect(o, d, bounds))]
        return min(hits, default=None)

    receiver_cfg = config["ray_irradiance"]["receiver"]
    pixels = [[int(n*uv) for n, uv in zip((width,height), receiver_cfg["viewport_uv"])], receiver_cfg["hdr_control_pixel"]]
    points = []
    for pixel, surface in zip(pixels, ("inside", "outside")):
        d = eye_ray(pixel)
        t, name, normal = trace(camera, d)
        assert name == surface and normal == (2, 1)
        points.append(add(camera, d, t))
    # The complete donor AABB lies right of the frustum, including its farthest corner.
    donor = boxes["offscreen-wall"]
    assert donor[0][0] - camera[0] > (camera[2] - donor[2][0]) * half_y * width/height
    assert trace(add(points[0], [0,0,1], 0.002), sun)[1] == "sun-blocker" and sun[2] > 0
    donor_point = [donor[0][0] - 0.002, 4, 8.5]
    assert sun[0] < 0 and trace(donor_point, sun) is None
    to_donor = normalize([a-b for a,b in zip(donor_point, points[0])])
    assert trace(add(points[0], [0,0,1], 0.002), to_donor)[1] == "offscreen-wall"
    # Replicate the production +Z quadrature at the eight trilinear neighbours.
    # This predicts the white-minus-black term on the receiver independently of raster.
    world = index["spaces"][0]["bounds"]
    size = config["ray_irradiance"]["field_meters"]
    region = [(max(m, math.floor(p/size)*size), min(M, (math.floor(p/size)+1)*size))
              if M-m > size else (m,M) for p,m,M in zip(points[0],world["min"],world["max"])]
    assert all(a < p < b for p,(a,b) in zip(points[0],region))
    assert any(p < a or b < p for p,(a,b) in zip(points[1],region))
    grid = config["ray_irradiance"]["grid"]
    samples = config["ray_irradiance"]["rays_per_probe"]
    value = 0
    donors = 0
    for o,d,weight in lobe_samples(points[0],region,grid,samples,turned):
        hit = trace(o,d)
        if not hit or hit[1] != "offscreen-wall" or hit[2] != (0,-1):
            continue
        pos=add(add(o,d,hit[0]),[-1,0,0],0.002)
        if trace(pos,sun):
            continue
        exits=[(hi-pos[k])/s if s>0 else (lo-pos[k])/s for k,((lo,hi),s) in enumerate(zip(region,sun))]
        world_exits=[(hi-pos[k])/s if s>0 else (lo-pos[k])/s for k,(lo,hi,s) in enumerate(zip(world["min"],world["max"],sun))]
        if min(exits)+1e-6 < min(world_exits):
            continue
        donors += 1
        value += weight * -sun[0]
    value *= linear(bases["donor"]["color"][0])*scene["sun"]["illuminance"]/math.pi
    assert donors > 0 and value > 30
    if turned:
        def turn(p):
            return [32-p[0],p[1],16-p[2]]
        points = [turn(p) for p in points]
        camera = turn(camera)
        region = [(32-region[0][1],32-region[0][0]),region[1],(16-region[2][1],16-region[2][0])]
    return dict(receiver=points[0], control=points[1], field=region, camera=camera, resolution=[width,height], pixels=pixels,
                exposure=2**(-config['exterior_atmosphere']['exposure_ev100'])/1.2, primary_rays=math.prod(grid)*samples, donor_face=[1 if turned else -1,0,0], receiver_face=[0,0,-1 if turned else 1],
                donor_lobe_hits=donors, predicted_plus_z_white_minus_black=value)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, default=diagnostic_viewer())
    args = parser.parse_args()
    os.environ["MUNDUS_DIAGNOSTIC_VIEWER"] = str(args.viewer.resolve(strict=True))
    print(json.dumps(geometry(), indent=2))
