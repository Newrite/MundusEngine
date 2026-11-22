"""Analytic contact ray witness for a slope and an independent short blocker."""

from dataclasses import dataclass
import math

NEAR = 0.08
WIDTH = 960
FOCAL = 720.0
ORIGIN_Z = 2.0
SLOPE = 0.7
LENGTH = 0.3
THICKNESS = 0.1
STEPS = 16


@dataclass(frozen=True)
class Blocker:
    left: float
    right: float
    depth: float

    def intersects(self, ray_slope, ray_length):
        ray_x = (self.depth - ORIGIN_Z) / ray_slope
        return self.left <= ray_x <= self.right and 0.0 < math.hypot(ray_x, self.depth - ORIGIN_Z) <= ray_length


def projected_depth(pixel, center, blocker):
    # Intersect a camera ray with the plane z = ORIGIN_Z + SLOPE * x.
    view_x_per_z = (pixel - center) / FOCAL
    terrain_z = ORIGIN_Z / (1.0 - SLOPE * view_x_per_z)
    if blocker and blocker.left <= view_x_per_z * blocker.depth <= blocker.right:
        return NEAR / min(terrain_z, blocker.depth)
    return NEAR / terrain_z


def march(ray_slope, blocker, viewport_origin, jitter, reject_receiver):
    center = viewport_origin + WIDTH / 2 + 0.5
    x_end = LENGTH / math.hypot(1.0, ray_slope)
    z_end = ORIGIN_Z + ray_slope * x_end
    end_pixel = center + FOCAL * x_end / z_end
    depth_begin = NEAR / ORIGIN_Z
    depth_end = NEAR / z_end
    slope_per_pixel = -depth_begin * SLOPE / FOCAL
    steps = max(2, min(STEPS, int(end_pixel - center)))
    for i in range(steps):
        t = (i + jitter) / steps
        pixel = center + (end_pixel - center) * t
        nearest_pixel = math.floor(pixel) + 0.5
        nearest = projected_depth(nearest_pixel, center, blocker)
        offset = nearest_pixel - center
        expected = depth_begin + slope_per_pixel * offset
        rounding = 4.0 * 1.1920929e-7 * (1.0 + abs(offset)) * max(abs(depth_begin), abs(expected))
        if reject_receiver and abs(nearest - expected) <= rounding:
            continue
        left = math.floor(pixel - 0.5) + 0.5
        blend = pixel - left
        linear = ((1.0 - blend) * projected_depth(left, center, blocker)
                  + blend * projected_depth(left + 1.0, center, blocker))
        near_z, far_z = sorted((NEAR / nearest, NEAR / linear))
        ray_z = NEAR / (depth_begin + (depth_end - depth_begin) * t)
        penetration = ray_z - near_z
        if far_z * 1.000002 < ray_z and penetration < THICKNESS:
            return max(0.0, min(1.0, 2.0 * penetration / THICKNESS - 1.0))
    return 1.0


def main():
    # A near-grazing light relative to a displaced triangle. No independent
    # blocker exists, but the stock depth slab can count the triangle itself.
    grazing_slope = SLOPE + 0.04
    blocker_ray = SLOPE - 0.25
    short = Blocker(0.08, 0.16, ORIGIN_Z + 0.12 * blocker_ray)
    beyond = Blocker(0.36, 0.44, ORIGIN_Z + 0.4 * blocker_ray)
    assert short.intersects(blocker_ray, LENGTH) and not beyond.intersects(blocker_ray, LENGTH)
    for viewport_origin in (0, 32):
        for jitter in (0.125, 0.375, 0.625, 0.875):
            assert march(grazing_slope, None, viewport_origin, jitter, False) < 1.0
            assert march(grazing_slope, None, viewport_origin, jitter, True) == 1.0
            assert march(blocker_ray, short, viewport_origin, jitter, True) < 1.0
            assert march(blocker_ray, beyond, viewport_origin, jitter, True) == 1.0
    print("Contact oracle passed for the planar negative, short positive and out-of-range blocker.")


if __name__ == "__main__":
    main()
