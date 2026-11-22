"""Scalar oracle for VBAO's angular sectors and the native planar control."""

import math
from pathlib import Path
import struct
import sys
import unittest


SECTORS = 32


def dot(a, b):
    return sum(x * y for x, y in zip(a, b, strict=True))


def normalize(v):
    length = math.sqrt(dot(v, v))
    return tuple(x / length for x in v)


def minus(a, b):
    return tuple(x - y for x, y in zip(a, b, strict=True))


def scale(v, scalar):
    return tuple(x * scalar for x in v)


def saturate(x):
    return min(1.0, max(0.0, x))


def acos_approx(x):
    x = max(-1.0, min(1.0, x))
    angle = (math.pi / 2 - 0.156583 * abs(x)) * math.sqrt(1 - abs(x))
    return math.pi - angle if x < 0 else angle


def interval_mask(lo, hi, original_count=None):
    count = original_count or SECTORS
    if original_count:
        start = int(lo * count)
        size = math.ceil((hi - lo) * count)
    else:
        start = max(0, math.ceil(lo * count - 0.5))
        end = max(start, math.ceil(hi * count - 0.5))
        size = end - start
    return (((1 << size) - 1) << start) & ((1 << count) - 1)


def occlusion_interval(delta, eye, tangent, normal, side, thickness):
    nv, nt = dot(normal, eye), dot(normal, tangent)
    normal_angle = math.copysign(acos_approx(saturate(nv / math.hypot(nv, nt))), nt)
    back = minus(delta, scale(eye, thickness))
    def horizon(sample):
        return saturate(0.5 + (side * acos_approx(dot(normalize(sample), eye)) - normal_angle) / math.pi)
    return sorted((horizon(delta), horizon(back)))


class PlanarSlope:
    """Exact authored height h(z) = 0.6z in both native witnesses."""

    def __init__(self, width=960, height=720, camera_x=0.0):
        slope, pitch, look_z = 0.6, math.radians(55), 2.8
        up = (0.0, math.cos(pitch), -math.sin(pitch))
        back = (0.0, math.sin(pitch), math.cos(pitch))
        normal = normalize((0.0, 1.0, -slope))
        self.width, self.height = width, height
        self.eye = (camera_x, math.tan(pitch) * look_z, look_z)
        self.up, self.back, self.world_normal = up, back, normal
        self.eye_height = dot(normal, self.eye)
        self.normal = (normal[0], dot(normal, up), dot(normal, back))
        packed = tuple(round((0.5 + 0.5 * x) * 1023) / 1023 * 2 - 1 for x in normal)
        self.guide = (packed[0], dot(packed, up), dot(packed, back))
        self.focal = height / 2 / math.tan(math.pi / 8)

    def ray(self, x, y):
        return ((x - self.width / 2) / self.focal, (self.height / 2 - y) / self.focal, -1.0)

    def plane_depth(self, x, y):
        return -0.08 * dot(self.ray(x, y), self.normal) / self.eye_height

    def world_point(self, x, y):
        ray = self.ray(x, y)
        t = 0.08 / self.plane_depth(x, y)
        world_y, world_z = (self.eye[k] + t * (ray[1] * self.up[k] - self.back[k]) for k in (1, 2))
        return self.eye[0] + t * ray[0], world_y, world_z, t

    def inverse_depth(self, x, y):
        depth = self.plane_depth(x, y)
        return struct.unpack("<e", struct.pack("<e", depth))[0]

    def point(self, x, y, bias=0.0):
        x0, y0 = math.floor(x - 0.5) + 0.5, math.floor(y - 0.5) + 0.5
        u, v = x - x0, y - y0
        def row(y):
            return (1 - u) * self.inverse_depth(x0, y) + u * self.inverse_depth(x0 + 1, y)
        depth = (1 - v) * row(y0) + v * row(y0 + 1)
        return scale(self.ray(x, y), 0.08 / (depth + bias))


class Sectors(unittest.TestCase):
    def test_raster_interval_matches_independent_sector_centers(self):
        for lo in range(81):
            for hi in range(lo, 81):
                low, high = lo / 80, hi / 80
                expected = sum(1 << sector for sector in range(SECTORS) if low <= (sector + 0.5) / SECTORS < high)
                self.assertEqual(interval_mask(low, high), expected)

    def test_coplanar_quantization_does_not_claim_a_sector(self):
        slope = PlanarSlope()
        old_occlusion = 0
        for x in (177.5, 315.5, 480.5, 611.5, 783.5):
            for y in (95.5, 120.5, 189.5):
                point = slope.point(x, y, bias=0.00001)
                eye = normalize(scale(point, -1.0))
                for phi in (0.2, 0.7, 1.1, 1.6, 2.1, 2.5):
                    direction = (math.cos(phi), math.sin(phi), 0.0)
                    tangent = normalize(minus(direction, scale(eye, dot(direction, eye))))
                    for side in (1, -1):
                        other = slope.point(x + side * direction[0] * 12, y - side * direction[1] * 12)
                        horizon = occlusion_interval(minus(other, point), eye, tangent, slope.guide, side, 0.25)
                        old_occlusion += bool(interval_mask(*horizon, original_count=6))
                        self.assertEqual(interval_mask(*horizon), 0)
        self.assertGreater(old_occlusion, 0)

    def test_short_foreground_span_still_blocks_visible_sectors(self):
        eye, tangent = (0.0, 0.0, 1.0), (1.0, 0.0, 0.0)
        for side in (1, -1):
            delta = (side * 0.2, 0.0, 0.15)
            low, high = occlusion_interval(delta, eye, tangent, eye, side, 0.25)
            mask = interval_mask(low, high)
            self.assertGreater(mask.bit_count(), 2)
            self.assertLess(mask.bit_count(), SECTORS // 2)

    def test_wide_view_samples_stay_in_the_receiver_slice(self):
        # A UV step produces different view-space slopes in X and Y. Omitting
        # either diagonal scale deflects a ray out of its intended slice.
        for width, height in ((960, 720), (3440, 1440)):
            slope = PlanarSlope(width, height)
            expected_axis = normalize((1., 1., 0.))
            ortho_distance = 18
            correctly_projected = (ortho_distance, -ortho_distance)
            prior_projection = (ortho_distance, -ortho_distance * height / width)
            x, y = width / 2 + 0.5, height / 6 + .5
            point = slope.point(x, y, bias=0.00001)
            eye = normalize(scale(point, -1))
            tangent = normalize(minus(expected_axis, scale(eye, dot(expected_axis, eye))))
            # Independent ray-plane check for the exact clip projection.
            exact_center = scale(slope.ray(x, y), 0.08 / slope.plane_depth(x, y))
            for steps in (correctly_projected, prior_projection):
                sx, sy = x + steps[0], y + steps[1]
                exact_neighbor = scale(slope.ray(sx, sy), 0.08 / slope.plane_depth(sx, sy))
                delta = minus(exact_neighbor, exact_center)
                self.assertAlmostEqual(dot(delta, slope.normal), 0.0, places=12)
                slice_projection = tuple(a * dot(delta, eye) + b * dot(delta, tangent)
                                         for a, b in zip(eye, tangent, strict=True))
                error = math.dist(delta, slice_projection)
                if steps == correctly_projected:
                    self.assertLess(error, 1e-12)
                else:
                    self.assertGreater(error, 0.005)
            before = after = 0
            for side in (1, -1):
                for projection, control in ((prior_projection, True), (correctly_projected, False)):
                    sample = slope.point(x + side * projection[0], y + side * projection[1])
                    horizon = occlusion_interval(minus(sample, point), eye, tangent, slope.guide, side, 0.25)
                    if control:
                        before |= interval_mask(*horizon)
                    else:
                        after |= interval_mask(*horizon)
            self.assertEqual(after, 0)
            if width == 3440:
                self.assertGreater(before, 0)


def planar_guide_audit(fixture):
    """Read a sparse subset of resolved files and matching exact GPU guides."""
    header = struct.Struct("<8sIIIIQ")
    for pose, camera_x in (("center", 0.), ("left", -.013), ("right", .013)):
        root = fixture / "captures" / pose
        with ((root / "half-low.aog").open("rb") as guides,
              (root / "half-low.ao").open("rb") as half,
              (root / "full-high.ao").open("rb") as reference):
            guide = header.unpack(guides.read(header.size))
            paired = header.unpack(half.read(header.size))
            high = header.unpack(reference.read(header.size))
            if ((guide[0], paired[0], high[0]) != (b"MUNDAOGD", b"MUNDUSAO", b"MUNDUSAO")
                    or guide[1:] != paired[1:] or guide[1:4] != high[1:4]):
                raise ValueError(f"Guide and visibility captures do not match at {pose}")
            _, width, height, texel, render_frame, _ = guide
            scalar = struct.Struct({2: "<e", 4: "<f"}[texel])
            normal_base = header.size + width * height * texel
            slope = PlanarSlope(width, height, camera_x)
            depths, angles, visibility = [], [], []
            for row in range(13, height, 23):
                for column in range(17, width, 39):
                    x, y = column + 0.5, row + 0.5
                    wx, _, wz, t = slope.world_point(x, y)
                    # Interior subset of the original open plane mask. The
                    # fixture's finite border and all positive controls are distant.
                    if not (1 < t < 20 and abs(wx) < 2.3 and -5.8 < wz < -2.35):
                        continue
                    index = row * width + column
                    guides.seek(header.size + index * texel)
                    depth = scalar.unpack(guides.read(texel))[0]
                    guides.seek(normal_base + index * 4)
                    bits = struct.unpack("<I", guides.read(4))[0]
                    n = normalize(tuple(((bits >> shift) & 1023) * 2 / 1023 - 1 for shift in (0, 10, 20)))
                    expected = slope.plane_depth(x, y)
                    depths.append(abs(depth - expected) / expected)
                    angles.append(math.degrees(math.acos(min(1, max(-1, dot(n, slope.world_normal))))))
                    reference.seek(header.size + index * texel)
                    visibility.append(scalar.unpack(reference.read(texel))[0])
            if len(depths) < 32 or max(depths) > .001 or max(angles) > .3:
                raise ValueError(f"Native samples diverge from the authored plane at {pose}. "
                                 f"Count {len(depths)}, max depth error {max(depths, default=0)}, "
                                 f"max normal angle {max(angles, default=0)} degrees.")
            print(f"{pose} frame {render_frame}: {len(depths)} depth/normal matches. "
                  f"Max relative depth error {max(depths):.6f}, max normal angle {max(angles):.4f} degrees. "
                  f"Full-high >=.95 in {sum(x >= .95 for x in visibility)}/{len(visibility)}.")


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--guide-fixture":
        planar_guide_audit(Path(sys.argv[2]))
    else:
        unittest.main()
