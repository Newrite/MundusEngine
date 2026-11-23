"""Analytic perspective controls for the VBAO D32 normal derivation."""

import math
import struct
import unittest


def quantize(value, code):
    return struct.unpack(code, struct.pack(code, value))[0]


def unit(vector):
    return tuple(v / math.hypot(*vector) for v in vector)


def slope(center, negative, positive, inside=(True, True)):
    backward, forward = center - negative, positive - center
    valid_negative = inside[0] and negative > 0
    valid_positive = inside[1] and positive > 0
    tolerance = center * 0.0001 + 0.1 * max(abs(backward), abs(forward))
    if valid_negative and valid_positive and abs(backward - forward) <= tolerance:
        return 0.5 * (backward + forward)
    use_negative = valid_negative and (not valid_positive or abs(backward) < abs(forward))
    gradient = backward if use_negative else forward
    return gradient if (valid_negative or valid_positive) and abs(gradient) <= 0.04 * center else 0.0


def normal(depths, extent, pixel, projection):
    center, left, right, top, bottom = depths
    width, height = extent
    x, y = pixel
    scale_x, scale_y, jitter_x, jitter_y, offset_z = projection
    gx = 0.5 * width * slope(center, left, right, (x > 0, x + 1 < width))
    gy = -0.5 * height * slope(center, top, bottom, (y > 0, y + 1 < height))
    ndc_x = 2 * (x + 0.5) / width - 1 + jitter_x
    ndc_y = 1 - 2 * (y + 0.5) / height + jitter_y
    return unit((-scale_x * gx, -scale_y * gy, center + offset_z - ndc_x * gx - ndc_y * gy))


def plane_depth(extent, pixel, projection, expected_normal, z, quantization="<f"):
    """Intersect raster sample rays with the exact 3D receiver plane."""
    width, height = extent
    x, y = pixel
    scale_x, scale_y, jitter_x, jitter_y, offset_z = projection
    ray = ((2 * (x + 0.5) / width - 1 + jitter_x) / scale_x,
           (1 - 2 * (y + 0.5) / height + jitter_y) / scale_y, -1)
    world_z = -z * expected_normal[2] / sum(q * n for q, n in zip(ray, expected_normal, strict=True))
    return quantize(0.08 / world_z - offset_z, quantization)


def angular_error(normal, reference):
    dot = sum(a * b for a, b in zip(normal, reference, strict=True))
    return math.degrees(math.acos(max(-1.0, min(1.0, dot))))


class NativeDepthNormalTests(unittest.TestCase):
    def test_jittered_smooth_slope_and_edges(self):
        expected = unit((0.23, 0.46, 1.0))
        offsets = ((0, 0), (-1, 0), (1, 0), (0, -1), (0, 1))
        for w, h in ((960, 720), (3440, 1440)):
            projection = (2.414 * h / w, 2.414, 0.62 / w, -0.71 / h, 0.0002)
            r16_errors = []
            for x, y in ((0, 0), (w-1, h-1), (w//3, h//2), (w//2, h//2), (w//2+1, h//2+1)):
                for z in (3, 20, 120):
                    samples = [(max(0, min(w-1, x+dx)), max(0, min(h-1, y+dy))) for dx, dy in offsets]
                    for code in ("<f", "<e"):
                        raw = [plane_depth((w,h), p, projection, expected, z, code) for p in samples]
                        err = angular_error(normal(raw, (w,h), (x,y), projection), expected)
                        if code == "<f":
                            self.assertLess(err, 0.3, ((w,h), (x,y), z))
                        else:
                            r16_errors.append(err)
            self.assertGreater(max(r16_errors), 0.3)

    def test_discontinuity_uses_the_interior_surface(self):
        for position in (1, 2, 3, 4):
            extent, pixel = (3440, 1440), (1400, 900)
            projection = (1.1, 2.4, 0.0, 0.0, 0.0)
            expected = unit((0.1, 0.4, 1.0))
            samples = [(pixel[0]+x, pixel[1]+y) for x,y in ((0,0),(-1,0),(1,0),(0,-1),(0,1))]
            for background in (0.0, 0.008):
                depths = [plane_depth(extent, p, projection, expected, 2.0) for p in samples]
                depths[position] = background
                self.assertLess(angular_error(normal(depths, extent, pixel, projection), expected), 0.3)

    def test_isolated_foreground_and_steep_continuous_plane(self):
        projection = (1.1, 2.4, 0.0, 0.0, 0.0)
        self.assertEqual(normal((0.5, 0.02, 0.02, 0.0, 0.0), (960, 720), (4, 4), projection),
                         (0.0, 0.0, 1.0))
        self.assertAlmostEqual(slope(0.5, 0.46, 0.54), 0.04)


if __name__ == "__main__":
    unittest.main()
