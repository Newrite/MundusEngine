"""Check the conservative nearest-depth bound for the native contact ray."""

from itertools import product
import math
import random
import struct
import unittest


def f32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


SCALE = f32(1 + f32(0.000002))


def reciprocal(reversed_depth):
    return f32(1 / reversed_depth) if reversed_depth else math.copysign(math.inf, reversed_depth)


def finish(nearest, linear, ray, thickness):
    if math.isnan(nearest):
        nearest = linear
    if math.isnan(linear):
        linear = nearest
    distance = f32(f32(max(nearest, linear) * SCALE) - ray)
    penetration = f32(ray - min(nearest, linear))
    return penetration if distance < 0 and penetration < thickness else None


def nearest_rejects(nearest, ray, thickness):
    return f32(f32(nearest * SCALE) - ray) >= 0 or f32(ray - nearest) >= thickness


def march(samples, thickness, reject):
    loads = 0
    for index, (nearest, linear, ray) in enumerate(samples):
        loads += 1
        if reject and nearest_rejects(nearest, ray, thickness):
            continue
        loads += 4
        hit = finish(nearest, linear, ray, thickness)
        if hit is not None:
            return (index, hit), loads
    return (None, 0.0), loads


class ShortRay(unittest.TestCase):
    def test_clipped_reverse_z_empty_and_nonfinite_inputs(self):
        distances = tuple(reciprocal(z) for z in (0., 1., 0.08, 0.00001, math.nan))
        for nearest, linear, ray, thickness in product(distances, distances, distances, (0., .001, 1.25, 12.5)):
            if nearest_rejects(nearest, ray, thickness):
                self.assertIsNone(finish(nearest, linear, ray, thickness))

    def test_nearest_rejection_preserves_first_blocker_and_penetration(self):
        random_sample = random.Random(84)
        baseline_loads = visits = candidate_loads = control_hits = 0
        for length, thickness, distance in product((2, 8, 16, 64), (.001, .3, 1.25), (1.25, 25, 1100)):
            for _ in range(25):
                samples = []
                for i in range(length):
                    z = f32(distance + (i + random_sample.random()) * .05 / length)
                    taps = [f32(1 / (distance + random_sample.uniform(-.7, .7))) for _ in range(4)]
                    nearest = reciprocal(random_sample.choice(taps))
                    linear = reciprocal(f32(sum(taps) / 4))
                    samples.append((nearest, linear, z))
                before, cost = march(samples, thickness, False)
                after, candidate = march(samples, thickness, True)
                self.assertEqual(before, after)
                self.assertLessEqual(candidate, cost)
                visits += cost // 5
                baseline_loads += cost
                candidate_loads += candidate
                control_hits += before[0] is not None
        self.assertGreater(control_hits, 100)
        self.assertLess(candidate_loads, baseline_loads)
        print(f"Analytic corpus has {visits} visited steps and {control_hits} hits. Depth taps {baseline_loads} to {candidate_loads}.")


if __name__ == "__main__":
    unittest.main()
