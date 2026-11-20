"""Build original Coastal Highlands props in Blender background mode.

blender --background --factory-startup --python-exit-code 1 --python \
    tools/build_coastal_highlands_assets.py -- /path/to/dcc

Choose a new output path, as with the mesh converter. The generator publishes
the directory after validating and saving the complete set. Uses Blender's
bundled NumPy. PNGs have sRGB bytes and straight alpha. Asset
JSON uses Y up and image-top V=0, while the packed .blend uses Z up and V=1.
"""

import argparse
import hashlib
import json
import math
import random
import struct
import sys
import tempfile
import zlib
from pathlib import Path

import bpy
import numpy as np
from mathutils import Vector
from mathutils.bvhtree import BVHTree


TAU = math.tau
UP = Vector((0, 0, 1))
TREE_SPECIES = ("woody-alder", "silver-birch", "coast-spruce")
SHRUB_SPECIES = ("moor-heath", "coast-gorse")
ROCK_SPECIES = ("jointed-greywacke", "scarp-ledge")
CUTOFF = 0.45


def seed_for(name):
    return int.from_bytes(hashlib.sha256(name.encode()).digest()[:4], "big")


def save_png(path, rgba):
    def chunk(tag, data):
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data)))

    h, w, channels = rgba.shape
    assert channels in (3, 4) and rgba.dtype == np.uint8
    lines = b"".join(b"\0" + row.tobytes() for row in rgba)
    header = struct.pack(">IIBBBBB", w, h, 8,
                         6 if channels == 4 else 2, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
                     + chunk(b"sRGB", b"\0") + chunk(b"IDAT", zlib.compress(lines, 8))
                     + chunk(b"IEND", b""))


def stone_or_bark(species):
    """Periodic lithology/bark with weathering at three spatial scales."""
    rng = np.random.default_rng(seed_for(species))
    y, x = np.mgrid[0:512, 0:512] / 512
    field = np.zeros_like(x)
    for octave in (2, 4, 8, 16, 32, 64):
        for _ in range(3):
            a, b = rng.integers(-octave, octave + 1, 2)
            field += np.sin(TAU * (a*x + b*y) + rng.uniform(0, TAU)) / octave**0.61
    grains = rng.normal(0, 1, x.shape)
    if species in ROCK_SPECIES:
        bedding = y + .013*np.sin(TAU*x) + .007*np.sin(TAU*(3*x+y)) + .004*field
        layers = np.sin(TAU*5*bedding) + .3*np.sin(TAU*17*bedding)
        seams = np.exp(-np.square(np.sin(TAU*3*bedding)/.15))
        joints = np.exp(-np.square(np.sin(TAU*(3*x+.24*np.sin(TAU*y)+.07*field))/.095))
        shade = 11*field + 6*layers - 22*seams - 11*joints + 3*grains
        ochre = np.maximum(layers-.1, 0)
        base = (130, 133, 129) if species == "scarp-ledge" else (117, 123, 120)
        color = np.array(base) + shade[..., None] + ochre[..., None]*[9, 3, -4]
    elif species == "silver-birch":
        slash = np.sin(TAU*(y*19+.09*np.sin(TAU*x*4))) + .52*field
        shade = 9*field - 68*np.clip((slash-1.13)*3, 0, 1) + 2*grains
        color = np.array((185, 180, 155)) + shade[..., None]
    else:
        grooves = np.sin(TAU*(x*13 + .28*np.sin(TAU*(2*x+y)) + .08*field))
        shade = 11*field + 5*grooves - 21*np.maximum(grooves-.38, 0) + 3*grains
        color = np.array((103, 96, 74) if species == "woody-alder" else (98, 81, 67))
        color = color + shade[..., None]
    return np.dstack((np.uint8(color.clip(0, 255)), np.full(x.shape, 255, np.uint8)))


def spray_atlas(species):
    """Four independently drawn botanical sprays. Each UV island uses one tile."""
    palettes = {
        "woody-alder": (94, 133, 63),
        "silver-birch": (128, 151, 62),
        "coast-spruce": (66, 108, 81),
        "moor-heath": (96, 114, 61),
        "coast-gorse": (95, 126, 62),
    }
    base = np.array(palettes[species])
    tile_size = 256
    atlas = np.zeros((512, 512, 4), np.uint8)
    atlas[:, :, :3] = base
    for tile in range(4):
        rng = random.Random(seed_for(species) + tile)
        tile_img = atlas[(tile//2)*256:(tile//2+1)*256, (tile%2)*256:(tile%2+1)*256]

        def blade(start, end, radius, rgb):
            # Pigment varies across a tapered lanceolate leaf or twig stroke.
            a, b = np.asarray(start), np.asarray(end)
            d = b-a
            lo = np.maximum(np.floor(np.minimum(a, b)-radius-1).astype(int), 2)
            hi = np.minimum(np.ceil(np.maximum(a, b)+radius+2).astype(int), tile_size-2)
            if np.any(hi <= lo):
                return
            yy, xx = np.mgrid[lo[1]:hi[1], lo[0]:hi[0]]
            along = ((xx-a[0])*d[0]+(yy-a[1])*d[1]) / max(.01, d@d)
            cross = ((xx-a[0])*d[1]-(yy-a[1])*d[0]) / max(.1, np.linalg.norm(d))
            width = radius * np.sin(math.pi*np.clip(along, 0, 1))**.67
            inside = (along > 0) & (along < 1) & (np.abs(cross) < width)
            shade = 4*(cross > 0) + 8*along + 3*(np.abs(cross) < .8)
            target = tile_img[lo[1]:hi[1], lo[0]:hi[0]]
            target[inside, :3] = np.clip(np.array(rgb) + shade[inside, None], 0, 255)
            target[inside, 3] = 255

        root = np.array((126., 246.))
        tip = np.array((rng.uniform(106, 147), 12.))
        bark = (70, 73, 40)
        blade(root, tip, 3.4, bark)
        fine = species in ("coast-spruce", *SHRUB_SPECIES)
        count = 9 if fine else 7
        for level in range(count):
            for side in (-1, 1):
                t = (level + rng.uniform(.25, .7)) / (count+1)
                origin = root*(1-t) + tip*t
                reach = (1-.67*t) * rng.uniform(83, 104)
                end = origin + [side*reach, -rng.uniform(41, 67)]
                blade(origin, end, 2.4 if fine else 2.0, bark)
                for step in range(12 if fine else 5):
                    s = (step+.24)/(12 if fine else 5)
                    node = origin*(1-s) + end*s
                    for fan in (-1, 1):
                        angle = math.atan2(end[1]-origin[1], end[0]-origin[0])
                        angle += fan*rng.uniform(.52, 1.02)
                        length = rng.uniform(14, 27) if fine else rng.uniform(23, 38)
                        point = node + length*np.array((math.cos(angle), math.sin(angle)))
                        value = rng.uniform(-26, 18) + tile*3 + s*8
                        tint = base + [value, value*.93, value*.65]
                        if species == "coast-gorse" and rng.random() < .09:
                            tint = (183, 155, 55)
                        if species == "moor-heath" and rng.random() < .15:
                            tint = (151, 109, 126)
                        blade(node, point, rng.uniform(2.1, 3.8) if fine else rng.uniform(6, 10), tint)
    return atlas


def direction(angle):
    return Vector((math.cos(angle), math.sin(angle), 0))


class Geometry:
    """Keep split corner UVs and normals in both Blender and the raw bridge."""

    def __init__(self):
        self.points = []
        self.normals = []
        self.uvs = []
        self.faces = []
        self.lookup = {}

    def triangle(self, points, uvs, normals=None):
        if normals is None:
            n = (points[1]-points[0]).cross(points[2]-points[0]).normalized()
            normals = [n] * 3
        indices = []
        for p, n, uv in zip(points, normals, uvs):
            p, n, uv = tuple(p), tuple(n), tuple(uv)
            key = p, n, uv
            index = self.lookup.get(key)
            if index is None:
                index = len(self.points)
                self.lookup[key] = index
                self.points.append(p)
                self.normals.append(n)
                self.uvs.append(uv)
            indices.append(index)
        self.faces.append(tuple(indices))

    def bridge(self):
        def y_up(v):
            return [round(v[0], 7), round(v[2], 7), round(-v[1], 7)]
        return {"vertices": [{"position": y_up(p), "normal": y_up(n),
                              "uv": [round(float(u), 7), round(float(v), 7)]}
                             for p, n, (u, v) in zip(self.points, self.normals, self.uvs)],
                "indices": [i for f in self.faces for i in f]}


def tube(mesh, centers, radii, sides):
    rings, normals = [], []
    tangent = (centers[-1]-centers[0]).normalized()
    reference = Vector((1, 0, 0)) if abs(tangent.x) < .82 else Vector((0, 1, 0))
    total = sum((b-a).length for a, b in zip(centers, centers[1:]))
    travel = [0.]
    for j, (p, r) in enumerate(zip(centers, radii)):
        tangent = (centers[min(j+1, len(centers)-1)]-centers[max(j-1, 0)]).normalized()
        first = (reference - reference.dot(tangent)*tangent).normalized()
        second = tangent.cross(first)
        ns = [first*math.cos(TAU*i/sides)+second*math.sin(TAU*i/sides) for i in range(sides)]
        normals.append(ns)
        rings.append([p+r*n for n in ns])
        if j:
            travel.append(travel[-1]+(p-centers[j-1]).length/total)
    for j in range(len(centers)-1):
        for i in range(sides):
            k = (i+1)%sides
            corners = ((j, i), (j, k), (j+1, k), (j+1, i))
            uv = [(i/sides, 1-travel[j]), ((i+1)/sides, 1-travel[j]),
                  ((i+1)/sides, 1-travel[j+1]), (i/sides, 1-travel[j+1])]
            for tri in ((0, 1, 2), (0, 2, 3)):
                mesh.triangle([rings[a][b] for a, b in (corners[k] for k in tri)],
                              [uv[k] for k in tri],
                              [normals[a][b] for a, b in (corners[k] for k in tri)])
    for j, reverse in [(0, True), (-1, False)]:
        for i in range(sides):
            k = (i+1)%sides
            a, b = (k, i) if reverse else (i, k)
            mesh.triangle([centers[j], rings[j][a], rings[j][b]],
                          [(.5, .5)] + [(.5+.46*math.cos(TAU*t/sides),
                                       .5+.46*math.sin(TAU*t/sides)) for t in (a, b)])


def spray(mesh, base, axis, side, width, tile, folded):
    """Bent spray (or a simple distant plane), explicitly wound on both sides."""
    axis_dir = axis.normalized()
    side = (side - axis_dir*axis_dir.dot(side)).normalized() * (width/2)
    normal = side.cross(axis).normalized()
    # The alpha image's twig root is the bottom-centre and tip is top-centre.
    points = [base-side, base+side, base+axis+side, base+axis-side]
    uvs = [(0, 1), (1, 1), (1, 0), (0, 0)]
    if folded:
        points.append(base+axis*.51+normal*(width*.13))
        uvs.append((.5, .49))
        tris = ((0, 1, 4), (1, 2, 4), (2, 3, 4), (3, 0, 4))
    else:
        tris = ((0, 1, 2), (0, 2, 3))
    atlas = [((tile%2+.006+u*.988)/2, (tile//2+.006+v*.988)/2) for u, v in uvs]
    for tri in tris:
        for order in (tri, tri[::-1]):
            mesh.triangle([points[i] for i in order], [atlas[i] for i in order])


def tree(species, lod):
    trunk, crown = Geometry(), Geometry()
    rng = random.Random(seed_for(species))
    spruce = species == "coast-spruce"
    birch = species == "silver-birch"
    height = 14.4 if spruce else (12.3 if birch else 10.5)
    lean = Vector((.37 if spruce else (1.2 if birch else 1.85), -.33, 0))

    def stem(t):
        return UP*(height*t) + lean*(t*t) + Vector((0, .3*t*math.sin(6*t), 0))

    t_levels = [[0, .035, .18, .36, .58, .78, 1], [0, .035, .36, .70, 1],
                [0, .36, 1]][lod]
    girth = .29 if spruce else (.24 if birch else .37)
    tube(trunk, [stem(t) for t in t_levels],
         [girth*(1.53 if t == 0 else (1-t)**.77+.027) for t in t_levels],
         [10, 8, 5][lod])
    count = 36 if spruce else 16
    for i in range(count):
        t = (i+.6)/count
        angle = TAU*((i%4)/4+(i//4)*.12+rng.uniform(-.025, .025)) if spruce else (
            TAU*(.381966*i+rng.uniform(-.038, .038)))
        main = direction(angle)
        lateral = direction(angle+math.pi/2)
        root = stem((.18+.76*((i//4+rng.uniform(.08,.32))/9)) if spruce else (.22+.61*t))
        length = ((3.20*(1-t)**.72+.24) if spruce else
                  ((2.45 if birch else 3.3) * math.sin(math.pi*(.18+.74*t))**.55))
        length *= rng.uniform(.84, 1.14)
        rise = (.45-.35*t) if spruce else (2.15 if birch else 1.9)*(1-.38*t)
        elbow = root + main*(length*.48) + UP*(rise*(.27 if spruce else .43))
        tip = root + main*length + UP*rise
        if (not spruce or i%3 != 1) and (lod != 2 or i%2 == 0):
            tube(trunk, [root, elbow, tip] if lod == 0 else [root, tip],
                 [girth*.38, girth*.27, .024] if lod == 0 else [girth*.38, .028],
                 3 if spruce else [4, 3, 3][lod])
        for k in range(5):
            sign = 1 if k%2 else -1
            fraction = .34 + k*.135
            foot = elbow.lerp(tip, (fraction-.48)/.52)
            sweep = main*rng.uniform(.25,.56)+lateral*sign*rng.uniform(.45,.82)
            tip2 = foot + sweep*(.45+.24*length)+UP*(.05 if spruce else rng.uniform(.46, 1.07))
            if not spruce and lod == 0 and k == 0:
                tube(trunk, [foot, tip2], [.048, .014], 3)
            for wing in (0, 1):
                a = angle+sign*(.34+.35*wing)+rng.uniform(-.5,.5)
                pitch = (rng.uniform(-1.18, -.54) if spruce else
                         rng.uniform(-1.04,.19) if birch and k >= 2 else rng.uniform(-.45,.94))
                axis = direction(a)+UP*pitch
                blade_side = direction(a+math.pi/2) + UP*rng.uniform(-.95,.95)
                size = (2.35 if spruce else (2.07 if birch else 1.86))*rng.uniform(.76, 1.20)
                size *= (.6+.4*(1-t)) if spruce else 1
                tile = rng.randrange(4)
                if lod == 0 and wing and (k != 2 or spruce):
                    continue
                if spruce and ((lod == 0 and k == 1) or (lod == 1 and k in (2, 3)) or
                               (lod == 2 and (k == 1 or i%4 == 0))):
                    continue
                if lod == 1 and (wing or k == 1):
                    continue
                if lod == 2 and (wing or k not in (1, 3)):
                    continue
                factor = [1., 1.24, 1.55][lod]
                axis = axis.normalized()*(size*factor)
                anchor = tip2-axis*(.22+.12*lod)
                spray(crown, anchor, axis, blade_side, size*factor*(1.32 if spruce else 1.12),
                      tile, lod == 0)
    # A leader closes the treetop and keeps the conifer's silhouette pointed.
    for i in range([6, 4, 3][lod]):
        a = i*TAU/[6, 4, 3][lod]
        spray(crown, stem(.87), UP*(height*.14)+direction(a)*.3,
              direction(a+math.pi/2), .95 if spruce else 1.85, i%4, lod == 0)
    return trunk, crown


def shrub(species, lod):
    mesh = Geometry()
    rng = random.Random(seed_for(species))
    gorse = species == "coast-gorse"
    for i in range(43):
        a = TAU*(.381966*i+rng.uniform(-.04,.04))
        r = math.sqrt((i+.5)/43)
        radial = direction(a)
        base = radial*(r*(.69 if gorse else .55)) + UP*(.03+rng.uniform(.0,.13)*(1-r))
        axis = radial*((.18+.70*r)*rng.uniform(.8,1.24))
        axis += UP*((1.4 if gorse else .73)*(1-.47*r)*rng.uniform(.76,1.2))
        side = direction(a+math.pi/2) + UP*rng.uniform(-.38,.38)
        width = rng.uniform(.48,.82)*(.85 if not gorse else 1.1)
        if i % [1, 2, 5][lod] == 0:
            spray(mesh, base, axis, side, width*[1, 1.2, 1.45][lod], i%4, lod == 0)
    return mesh


def rock(species, lod):
    """Eroded bedding planes on asymmetrical, joined sandstone blocks."""
    mesh = Geometry()
    big = species == "scarp-ledge"
    layers = [(0., .81), (.055, 1.), (.21, .98), (.235, .89), (.29, .92),
              (.46, .91), (.485, .76), (.56, .78), (.69, .81), (.73, .72),
              (.84, .74), (.97, .69), (1., .58)]
    parts = ([(0, 0, 0, 20, 9, 16.5, .08), (-9, -4, 0, 9, 6.7, 9.2, -.30),
              (11, -3.6, 0, 7.4, 5.7, 11.9, -.1)] if big else
             [(-.8, .3, 0, 2.35, 1.68, 2.56, -.38), (1.35, -.65, 0, 1.65, 1.21, 1.81, .65),
              (.15, 1.5, 0, 1.46, .88, .96, -.18)])
    if not big:
        layers = [(z, r*(1+.17*z)+(.07*math.sin(7*z) if z > 0 else 0)) for z, r in layers]
    ring_ids = [list(range(13)), [0, 1, 2, 3, 5, 6, 8, 9, 11, 12],
                [0, 1, 5, 6, 9, 12]][lod]
    sides = ([24, 12, 6] if big else [16, 8, 4])[lod]
    for part, (cx, cy, cz, sx, sy, sz, turn) in enumerate(parts):
        rings = []
        for layer in ring_ids:
            z, radius = layers[layer]
            ring = []
            for i in range(sides):
                a = TAU*i/sides
                warp = (1+.09*math.sin(3*a+.6*part)+.055*math.sin(5*a+part)
                        +.032*math.sin(9*a+layer*.24))
                x = math.copysign(abs(math.cos(a))**.69, math.cos(a))*sx
                y = math.copysign(abs(math.sin(a))**.77, math.sin(a))*sy
                x, y = x*radius*warp, y*radius*warp
                height = z*sz*(1+.09*math.sin(2*a+part)+.034*math.cos(7*a))
                if not big:
                    height += z*(x*.20-y*.23)
                ring.append(Vector((cx+x*math.cos(turn)-y*math.sin(turn)+sx*.19*z,
                                    cy+x*math.sin(turn)+y*math.cos(turn)+sy*.12*z,
                                    cz+height)))
            rings.append(ring)
        z_max = max(v.z for ring in rings for v in ring)
        for j in range(len(rings)-1):
            for i in range(sides):
                k = (i+1)%sides
                corners = (rings[j][i], rings[j][k], rings[j+1][k], rings[j+1][i])
                uv = [(u, 1-p.z/z_max) for u, p in
                      zip((i/sides, (i+1)/sides, (i+1)/sides, i/sides), corners)]
                pairs = ((0,1,2), (0,2,3)) if (i+j)%2 else ((0,1,3), (1,2,3))
                for tri in pairs:
                    mesh.triangle([corners[n] for n in tri], [uv[n] for n in tri])
        for ring, is_top in [(rings[0], False), (rings[-1], True)]:
            center = sum(ring, Vector()) / sides
            extent = [max(abs(v[d]-center[d]) for v in ring) for d in (0, 1)]
            if is_top:
                center.z += sz*.08
            for i in range(sides):
                k = (i+1)%sides
                a, b = (ring[i], ring[k]) if is_top else (ring[k], ring[i])
                pts = [center, a, b]
                mesh.triangle(pts, [(.5+(v.x-center.x)/extent[0]*.46,
                                     .5-(v.y-center.y)/extent[1]*.46) for v in pts])
    return mesh


def fit_bounds(mesh, master):
    """Fit any overshoot from wider coarse sprays back inside LOD 0's AABB."""
    pts = np.array(mesh.points)
    original = np.array(master.points)
    lo, hi = pts.min(0), pts.max(0)
    fitted_lo = np.maximum(lo, original.min(0))
    fitted_hi = np.minimum(hi, original.max(0))
    scale = (fitted_hi-fitted_lo)/(hi-lo)
    mesh.points = (fitted_lo + (pts-lo)*scale).tolist()
    normals = np.array(mesh.normals)/scale
    mesh.normals = (normals/np.linalg.norm(normals, axis=1)[:, None]).tolist()


def distance_bound(source, target, tolerance):
    """Upper bound on directed surface distance by adaptive triangle bisection.

    Distance to any closed triangle set is 1-Lipschitz. A centroid distance
    plus its farthest corner radius bounds the full triangle. Split long faces
    until their bound is within tolerance of the maximum sampled distance.
    """
    bvh = BVHTree.FromPolygons(target.points, target.faces, all_triangles=True)
    points = [Vector(p) for p in source.points]
    unique = {tuple(sorted((tuple(points[i]) for i in f))) for f in source.faces}
    largest_sample = 0.
    upper = 0.
    for face in sorted(unique):
        stack = [tuple(map(Vector, face))]
        while stack:
            a, b, c = stack.pop()
            center = (a+b+c)/3
            distance = bvh.find_nearest(center)[3]
            largest_sample = max(largest_sample, distance)
            bound = distance + max((p-center).length for p in (a, b, c))
            if bound <= largest_sample + tolerance:
                upper = max(upper, bound)
                continue
            # Split along the longest edge to tighten the bound on thin twigs.
            ab, bc, ca = (a-b).length_squared, (b-c).length_squared, (c-a).length_squared
            if bc >= max(ab, ca):
                a, b, c = b, c, a
            elif ca >= max(ab, bc):
                a, b, c = c, a, b
            mid = (a+b)/2
            stack.extend(((a, mid, c), (mid, b, c)))
    return upper


def validate(mesh, master):
    pts, ns, uv, tri = map(np.asarray, (mesh.points, mesh.normals, mesh.uvs, mesh.faces))
    assert np.all(np.isfinite(pts)) and np.all(np.isfinite(ns)) and np.all(np.isfinite(uv))
    assert tri.min() >= 0 and tri.max() < len(pts)
    assert len(np.unique(tri)) == len(pts)
    assert np.max(np.abs(np.linalg.norm(ns, axis=1)-1)) < 1.e-5
    assert uv.min() >= -.000001 and uv.max() <= 1.000001
    edges = pts[tri[:, 1:]] - pts[tri[:, :1]]
    cross = np.cross(edges[:, 0], edges[:, 1])
    area = np.linalg.norm(cross, axis=1) / 2
    assert area.min() > 1.e-8
    assert np.einsum("ij,ij->i", cross, ns[tri].mean(1)).min() > 0
    uv_e = uv[tri[:,1:]]-uv[tri[:,:1]]
    assert np.min(np.abs(uv_e[:,0,0]*uv_e[:,1,1]-uv_e[:,0,1]*uv_e[:,1,0])) > 1.e-10
    ref = np.asarray(master.points)
    assert np.all(pts.min(0) >= ref.min(0)-1.e-6) and np.all(pts.max(0) <= ref.max(0)+1.e-6)
    export_pts = pts[:, (0, 2, 1)].copy()
    export_pts[:, 2] *= -1
    return {"vertices": len(pts), "triangles": len(tri), "min_triangle_area_m2": float(area.min()),
            "bounds_m": [export_pts.min(0).tolist(), export_pts.max(0).tolist()],
            "extent_m": np.ptp(export_pts, axis=0).tolist()}


def blender_material(name, path, masked):
    mat = bpy.data.materials.new(name)
    mat.use_nodes = True
    mat.use_backface_culling = True
    tex = mat.node_tree.nodes.new("ShaderNodeTexImage")
    tex.image = bpy.data.images.load(str(path))
    tex.image.pack()
    tex.image.filepath = "//textures/" + path.name
    shader = mat.node_tree.nodes.get("Principled BSDF")
    mat.node_tree.links.new(tex.outputs["Color"], shader.inputs["Base Color"])
    shader.inputs["Roughness"].default_value = .87
    if masked:
        clip = mat.node_tree.nodes.new("ShaderNodeMath")
        clip.operation = "GREATER_THAN"
        clip.inputs[1].default_value = CUTOFF
        mat.node_tree.links.new(tex.outputs["Alpha"], clip.inputs[0])
        mat.node_tree.links.new(clip.outputs[0], shader.inputs["Alpha"])
    return mat


def archive_mesh(name, geometry, mat, collection, lod):
    raw = bpy.data.meshes.new(f"{name}.LOD{lod}")
    raw.from_pydata(geometry.points, [], geometry.faces)
    raw.update()
    layer = raw.uv_layers.new(name="UVMap")
    for p in raw.polygons:
        for loop_idx in p.loop_indices:
            u, v = geometry.uvs[raw.loops[loop_idx].vertex_index]
            layer.data[loop_idx].uv = (u, 1-v)
        p.use_smooth = True
    raw.normals_split_custom_set_from_vertices(geometry.normals)
    raw.materials.append(mat)
    obj = bpy.data.objects.new(raw.name, raw)
    collection.objects.link(obj)
    obj.hide_render = lod != 0
    obj.hide_viewport = lod != 0
    obj["asset_id"], obj["level"] = name, lod


def portrait(layers, master_layers, yaw, size=144):
    """CPU orthographic cutout rasterization for the silhouette audit."""
    right = np.array((math.cos(yaw), math.sin(yaw), 0))
    eye = np.array((-math.sin(yaw), math.cos(yaw), .14))
    eye /= np.linalg.norm(eye)
    up = np.cross(right, eye)
    axes = np.stack((right, up, eye), axis=1)
    cloud = np.concatenate([np.asarray(g.points) for g in master_layers]) @ axes
    low, high = cloud.min(0), cloud.max(0)
    scale = (size-5) / max(high[:2]-low[:2])
    zbuf = np.full((size, size), -np.inf)
    img = np.zeros((size, size, 4), np.uint8)
    for mesh, tex in layers:
        coords = np.array(mesh.points) @ axes
        coords[:, :2] = (coords[:, :2]-(high[:2]+low[:2])/2)*scale + size/2
        coords[:, 1] = size-coords[:, 1]
        uv, ns = np.asarray(mesh.uvs), np.asarray(mesh.normals)
        for face in mesh.faces:
            idx = np.asarray(face)
            (x0,y0,z0),(x1,y1,z1),(x2,y2,z2) = coords[idx]
            # Image Y is down, projection looks along -eye.
            det = (y1-y2)*(x0-x2)+(x2-x1)*(y0-y2)
            if det < 1.e-9:
                continue
            xlo, xhi = max(0, int(min(x0,x1,x2))), min(size, int(max(x0,x1,x2))+1)
            ylo, yhi = max(0, int(min(y0,y1,y2))), min(size, int(max(y0,y1,y2))+1)
            yy, xx = np.mgrid[ylo:yhi, xlo:xhi] + .5
            a = ((y1-y2)*(xx-x2)+(x2-x1)*(yy-y2))/det
            b = ((y2-y0)*(xx-x2)+(x0-x2)*(yy-y2))/det
            c = 1-a-b
            z = a*z0+b*z1+c*z2
            depth = zbuf[ylo:yhi,xlo:xhi]
            hit = (np.minimum(np.minimum(a,b),c) >= 0) & (z > depth)
            if not np.any(hit):
                continue
            p = np.stack((a,b,c), axis=-1) @ uv[idx]
            pixel = np.clip((p*np.array(tex.shape[1::-1])).astype(int), 0, np.array(tex.shape[1::-1])-1)
            pigment = tex[pixel[...,1], pixel[...,0]]
            hit &= pigment[...,3] >= 255*CUTOFF
            light = .84+.16*np.clip(np.mean(ns[idx], axis=0) @ [-.32,-.53,.78], -1, 1)
            depth[hit] = z[hit]
            canvas = img[ylo:yhi, xlo:xhi]
            canvas[hit] = pigment[hit]
            canvas[hit, :3] = canvas[hit, :3]*light
    return img


def write_json(path, data, pretty=False):
    path.write_text(json.dumps(data, ensure_ascii=True, allow_nan=False,
                               indent=2 if pretty else None,
                               separators=None if pretty else (",", ":"))+"\n", encoding="utf-8")


def build(out):
    bpy.ops.wm.read_factory_settings(use_empty=True)
    bpy.context.preferences.filepaths.save_version = 0
    for folder in ("meshes", "textures"):
        (out/folder).mkdir(parents=True, exist_ok=True)
    manifest, report, gallery = [], {}, []
    for species in (*TREE_SPECIES, *SHRUB_SPECIES, *ROCK_SPECIES):
        collection = bpy.data.collections.new(species)
        bpy.context.scene.collection.children.link(collection)
        if species in TREE_SPECIES:
            trunks, crowns = zip(*(tree(species, lod) for lod in range(3)))
            parts = [(species+"-trunk", "tree-trunk", trunks, stone_or_bark(species)),
                     (species+"-crown", "tree-foliage", crowns, spray_atlas(species))]
        elif species in SHRUB_SPECIES:
            parts = [(species, "shrub", [shrub(species, lod) for lod in range(3)], spray_atlas(species))]
        else:
            parts = [(species, "rock", [rock(species, lod) for lod in range(3)], stone_or_bark(species))]
        for name, role, levels, tex in parts:
            texture = f"textures/{name}.png"
            save_png(out/texture, tex)
            masked = role in ("tree-foliage", "shrub")
            mat = blender_material(name, out/texture, masked)
            previous_error = 0.
            lods, stats = [], []
            baselines = []
            for lod, g in enumerate(levels):
                if lod:
                    fit_bounds(g, levels[0])
                entry = validate(g, levels[0])
                if lod:
                    assert entry["triangles"] < stats[-1]["triangles"]
                    tolerance = max(entry["extent_m"])*.015
                    error = max(previous_error, distance_bound(g, levels[0], tolerance),
                                distance_bound(levels[0], g, tolerance))
                    previous_error = math.ceil((error+1.e-5)*1000)/1000
                entry["error_m"] = previous_error
                entry["silhouettes"] = []
                for j, angle in enumerate((0., .77, 1.57)):
                    mask = portrait([(g, tex)], [levels[0]], angle)[:,:,3] > 0
                    if not lod:
                        baselines.append(mask)
                    base = baselines[j]
                    entry["silhouettes"].append({"yaw_radians": angle, "pixels": int(mask.sum()),
                        "iou_with_lod0": float((mask & base).sum() / (mask | base).sum())})
                stats.append(entry)
                lods.append({"geometry": g.bridge(), "error": previous_error})
                archive_mesh(name, g, mat, collection, lod)
            source = f"meshes/{name}.json"
            write_json(out/source, {"id": name, "key": f"assets/coastal-highlands/{name}.mesh",
                "geometry": lods[0]["geometry"], "lod_targets": [], "authored_lods": lods[1:]})
            manifest.append({"id": name, "role": role, "variant": species, "source": source,
                             "texture": texture, "alpha_cutoff": CUTOFF if masked else None})
            report[name] = {"lods": stats, "alpha_coverage": float(np.mean(tex[:,:,3] > 255*CUTOFF))}
            print(name, [s["triangles"] for s in stats], [s["error_m"] for s in stats], flush=True)
        gallery.append(np.concatenate([portrait([(gs[lod], tex) for _, _, gs, tex in parts],
                          [gs[0] for _, _, gs, _ in parts], .7, 240) for lod in range(3)], axis=1))
    # Space the editable collections for inspection without modifying source pivots.
    strip = bpy.context.scene
    for i, species in enumerate((*TREE_SPECIES, *SHRUB_SPECIES, *ROCK_SPECIES)):
        collection = bpy.data.collections[species]
        strip.collection.children.unlink(collection)
        showcase = bpy.data.objects.new(species+" (collection)", None)
        strip.collection.objects.link(showcase)
        showcase.instance_type = "COLLECTION"
        showcase.instance_collection = collection
        showcase.location.x = (i-2)*15 if i<6 else 86
    rgba = np.concatenate(gallery, axis=0)
    backdrop = np.array([183, 196, 194], np.uint8)
    save_png(out/"asset-lod-sheet.png", np.where(rgba[:,:,3:4] > 0, rgba[:,:,:3], backdrop))
    write_json(out/"topology.json", {"version": 1, "coordinate_system": "Mundus Y up, meters",
        "silhouette": "Orthographic 144px; nearest alpha cutout; 3 azimuths; common LOD0 scale",
        "error": "Bidirectional geometric surface distance upper bounds in meters before alpha testing",
        "assets": report}, True)
    bpy.ops.wm.save_as_mainfile(filepath=str(out/"coastal-highlands.blend"),
                               compress=True, relative_remap=False)
    write_json(out/"asset_set.json", {"version": 1, "assets": manifest}, True)


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("output", type=Path)
    out = args.parse_args(sys.argv[sys.argv.index("--")+1:]).output.resolve()
    if out.exists():
        args.error(f"output already exists: {out}")
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".coastal-assets-", dir=out.parent) as staging:
        product = Path(staging) / "dcc"
        build(product)
        product.rename(out)
