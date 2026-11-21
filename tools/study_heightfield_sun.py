"""CPU replay of the pinned 5-degree mountain and forest terrain witnesses.

Pass the low-sun-fixed capture directory. Requires NumPy. Reads only the pack
catalog and the fine pages touched by the requested rays. No renderer required.
"""
import argparse
import importlib.util
import json
import math
from pathlib import Path

import numpy as np


CELL = 4.0
PAGE = 64.0
WORLD = 10240.0
TEXELS = 2048
FIELD_STEP = WORLD / TEXELS
FAR = 6000.0


class UnknownPage(Exception):
    pass


class Terrain:
    def __init__(self, source, direction, bounds):
        self.source = source
        to_sun = -np.array(direction)
        self.direction = to_sun[[0, 2]] / np.linalg.norm(to_sun[[0, 2]])
        self.rise = to_sun[1] / np.linalg.norm(to_sun[[0, 2]])
        self.bias = bounds["min"][1] - 1
        self.max_y = bounds["max"][1]
        self.edit = None
        self.invalid = None
        self.pages_read = set()

    def page(self, x, z):
        self.pages_read.add((int(x), int(z)))
        raw = self.source.page(int(x), int(z))
        # 17x17 packed vertices. Height is the first little-endian f32 in each 18-byte vertex.
        return np.ndarray((17, 17), dtype="<f4", buffer=raw, strides=(17 * 18, 18))

    def height(self, points, bilinear=False):
        p = np.clip(points, 0, WORLD) / CELL
        cells = np.minimum(np.floor(p).astype(int), int(WORLD / CELL) - 1)
        u, v = (p - cells).T
        pages, inverse = np.unique(cells // 16, axis=0, return_inverse=True)
        nodes = np.empty((4, len(p)))
        for i, (px, pz) in enumerate(pages):
            take = inverse == i
            if self.invalid == (px, pz):
                raise UnknownPage(self.invalid)
            page = self.page(px, pz)
            cx, cz = cells[take].T
            for j, (dx, dz) in enumerate(((0, 0), (1, 0), (0, 1), (1, 1))):
                h = page[cz % 16 + dz, cx % 16 + dx].astype(float)
                if self.edit is not None:
                    # In-memory, shared-vertex height edit. Smooth 16 m radius,
                    # at most 100 m displacement; each neighbour uses identical coordinates.
                    r = np.hypot((cx + dx) * CELL - self.edit[0], (cz + dz) * CELL - self.edit[1])
                    h += 100 * np.maximum(0, 1 - r / 16) ** 2
                nodes[j, take] = h
        a, b, c, d = nodes
        if bilinear:
            return ((1-u) * a + u*b) * (1-v) + ((1-u) * c + u*d) * v
        return np.where(u + v <= 1, a + u*(b-a) + v*(c-a), d + (1-u)*(c-d) + (1-v)*(b-d))

    def finite_distance(self, p):
        # Registered sun has strictly negative X and Z ground track.
        assert np.all(self.direction < 0)
        return float(np.min(-p / self.direction))

    def breaks(self, p, distance, step):
        stops = [[0., distance]]
        # At x, z, or x+z = k*step the ray crosses an edge of a terrain triangle.
        for origin, velocity in zip((*p, p.sum()), (*self.direction, self.direction.sum())):
            end = origin + distance * velocity
            lo, hi = sorted((origin, end))
            k = np.arange(math.ceil(lo / step), math.floor(hi / step) + 1)
            stops.append((k * step - origin) / velocity)
        return np.unique(np.clip(np.concatenate(stops), 0, distance))

    def exact(self, p, limit=FAR, receiver_height=None):
        end = min(limit, self.finite_distance(p))
        t = self.breaks(p, end, CELL)
        points = p + t[:, None] * self.direction
        h = self.height(points)
        intercept = h - self.rise * t
        i = intercept.argmax()
        first_hit = None
        if receiver_height is not None:
            # Direct ray/triangle intersection along each crossed planar segment.
            clearance = receiver_height + self.rise * t - h
            inside = np.flatnonzero(clearance < 0)
            if len(inside):
                k = int(inside[0])
                first_hit = 0. if k == 0 else float(t[k-1] + (t[k] - t[k-1]) *
                    clearance[k-1] / (clearance[k-1] - clearance[k]))
        return dict(ceiling=float(intercept[i]), distance=float(t[i]), ground=float(h[0]),
                    blocker_xz=points[i].tolist(), ray_length=float(end), segments=len(t)-1,
                    first_hit_m=first_hit)

    def baked_column(self, p):
        # A streamed consumer must validate all intersected upstream pages. Sparse
        # shader samples alone can skip a missing 64 m page at the far end.
        if self.invalid is not None:
            breaks = self.breaks(p, min(FAR, self.finite_distance(p)), PAGE)
            mids = (breaks[:-1] + breaks[1:]) * .5
            pages = np.floor((p + mids[:, None] * self.direction) / PAGE).astype(int)
            if np.any(np.all(pages == self.invalid, axis=1)):
                raise UnknownPage(self.invalid)
        step = t = CELL
        distances = [0.]
        for _ in range(256):
            if t > FAR:
                break
            distances.append(t)
            step *= 1.02
            t += step
        distances = np.array(distances)
        heights = self.height(p + distances[:, None] * self.direction, bilinear=True)
        # The shader's max-height early-out cannot alter the maximum. Use the
        # space's conservative vertical bounds for its bias and termination.
        assert np.max(heights) <= self.max_y
        values = heights - distances * self.rise
        winner = int(values.argmax())
        return np.array([values[winner] - self.bias, distances[winner], heights[0] - self.bias])

    def field(self, p):
        # Non-looping, local origin (0,0), 2048-square target; bake corners at
        # texel centres, quantize each to RGBA16F, then use one bilinear fetch.
        if np.any(p < 0) or np.any(p > WORLD):
            return None
        uv = p / FIELD_STEP - .5
        base = np.floor(uv).astype(int)
        frac = uv - base
        result = np.zeros(3)
        for x in range(2):
            for z in range(2):
                i = np.clip(base + [x, z], 0, TEXELS - 1)
                column = self.baked_column((i + .5) * FIELD_STEP)
                weight = (frac[0] if x else 1-frac[0]) * (frac[1] if z else 1-frac[1])
                result += column.astype(np.float16).astype(float) * weight
        return dict(ceiling=result[0] + self.bias, distance=result[1], ground=result[2] + self.bias)


def soft(field, y):
    penumbra = max(.25, field["distance"] * .00465)
    u = np.clip((y-field["ceiling"] + penumbra)/(2*penumbra), 0, 1)
    return float(u*u*(3-2*u))


def case(terrain, p, y):
    exact = terrain.exact(p, receiver_height=y)
    field = terrain.field(p)
    direct = exact["first_hit_m"] is None
    assert direct == (y >= exact["ceiling"])
    unfiltered = float(terrain.baked_column(p)[0] + terrain.bias)
    return dict(xz=p.tolist(), y=float(y), exact=exact, field=field,
                ceiling_error_m=field["ceiling"] - exact["ceiling"],
                unfiltered_shader_march_ceiling_m=unfiltered,
                unfiltered_march_error_m=unfiltered - exact["ceiling"],
                filtered_and_quantized_minus_unfiltered_m=field["ceiling"] - unfiltered,
                point_sun_oracle=bool(direct), point_sun_field=bool(y >= field["ceiling"]),
                mesh_soft_visibility=soft(field, y),
                terrain_soft_visibility=soft(field, field["ground"] + .5),
                full_world_ceiling_m=terrain.exact(p, float("inf"))["ceiling"])


def run(folder):
    spec = importlib.util.spec_from_file_location("registered_pack", folder / "prepare.py")
    source = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(source)
    registered = json.loads((folder / "prepared.json").read_bytes())
    assert source.DIGEST == registered["pack_catalog_sha256"]
    index = json.loads(source.read(source.INDEX))
    bounds = next(s["bounds"] for s in index["spaces"] if s["id"] == "coastal-highlands")
    terrain = Terrain(source, registered["direction"], bounds)
    mountain, forest = (np.array(registered["case"][k]["target"])[[0, 2]] for k in ("mountain", "forest"))
    results = {}
    for label, p in (("valley", mountain), ("forest", forest), ("world_border", np.array([2., 5615.]))):
        h = terrain.height(p[None, :])[0]
        results[label] = case(terrain, p, h+.5)
    valley = results["valley"]
    assert valley["point_sun_oracle"] is False and valley["point_sun_field"] is False
    assert results["forest"]["point_sun_oracle"] is True and results["forest"]["point_sun_field"] is True
    assert abs(valley["exact"]["ground"] - registered["case"]["mountain"]["target"][1]) < 1e-4
    assert abs(results["forest"]["exact"]["ground"] - registered["case"]["forest"]["target"][1]) < 1e-4
    assert terrain.field(np.array([-.01, 5615.])) is None
    crossing = valley["exact"]["ceiling"]
    edge = [dict(offset_m=d, point_sun_oracle=d >= 0,
                 point_sun_field=bool(crossing+d >= valley["field"]["ceiling"]),
                 mesh_soft_visibility=soft(valley["field"], crossing+d))
            for d in (-20., -1., 0., 1., 20.)]
    # Predeclared neighbourhoods. Compare both hard and soft receivers on the
    # screen-independent field; 25 columns per area, preselected 32 m spacing.
    cohorts = {}
    for name, center in (("mountain", mountain), ("forest", forest)):
        errors, disagree = [], 0
        for dx in range(-64, 65, 32):
            for dz in range(-64, 65, 32):
                p = center + [dx, dz]
                exact, field = terrain.exact(p), terrain.field(p)
                errors.append(field["ceiling"] - exact["ceiling"])
                y = exact["ground"] + .5
                disagree += int((y >= exact["ceiling"]) != (y >= field["ceiling"]))
        cohorts[name] = dict(columns=len(errors), hard_disagreement_ground_lift_50cm=disagree,
                             mean_signed_error_m=float(np.mean(errors)), max_abs_error_m=float(np.max(np.abs(errors))))
    terrain.edit = forest + 128 * terrain.direction
    edit = case(terrain, forest, results["forest"]["y"])
    assert not edit["point_sun_oracle"] and not edit["point_sun_field"]
    terrain.edit = None
    assert terrain.field(forest) == results["forest"]["field"]
    terrain.invalid = tuple(np.floor(np.array(valley["exact"]["blocker_xz"]) / PAGE).astype(int))
    for lookup in (terrain.exact, terrain.field):
        try:
            lookup(mountain)
        except UnknownPage:
            continue
        raise AssertionError("missing blocker page treated as valid")
    return dict(pack_catalog_sha256=source.DIGEST, direction=registered["direction"],
                page_cells=16, height_spacing_m=CELL, field_texel_m=FIELD_STEP, field_texels=TEXELS,
                max_cast_distance_m=FAR, bias_m=terrain.bias, packed_pages_read=len(terrain.pages_read),
                receivers=results, valley_penumbra=edge, nearby_regions=cohorts, edited_forest=edit,
                edit_xz=(forest+128*terrain.direction).tolist(), undo_exact_field_match=True,
                invalid_blocker_page=list(map(int, terrain.invalid)), invalid_reference="unknown",
                invalid_field="unknown", outside_field="uncovered")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("witness_directory", type=Path)
    print(json.dumps(run(parser.parse_args().witness_directory), indent=2))
