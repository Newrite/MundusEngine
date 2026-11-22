"""Scalar oracle for VBAO's angular sectors and the native planar control."""

import math
import struct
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
    """Exact authored height h(z) = 0.6z in the 960 × 720 witness."""

    def __init__(self):
        slope, pitch, look_z = 0.6, math.radians(55), 2.8
        up = (0.0, math.cos(pitch), -math.sin(pitch))
        back = (0.0, math.sin(pitch), math.cos(pitch))
        normal = normalize((0.0, 1.0, -slope))
        self.eye_height = dot(normal, (0.0, math.tan(pitch) * look_z, look_z))
        self.normal = (normal[0], dot(normal, up), dot(normal, back))
        packed = tuple(round((0.5 + 0.5 * x) * 1023) / 1023 * 2 - 1 for x in normal)
        self.guide = (packed[0], dot(packed, up), dot(packed, back))
        self.focal = 360 / math.tan(math.pi / 8)

    def ray(self, x, y):
        return ((x - 480) / self.focal, (360 - y) / self.focal, -1.0)

    def inverse_depth(self, x, y):
        depth = -0.08 * dot(self.ray(x, y), self.normal) / self.eye_height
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


if __name__ == "__main__":
    unittest.main()
