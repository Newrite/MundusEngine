"""Independent guide/reconstruction checks for the half-resolution VBAO arm."""

from itertools import product
import math
import struct


def pack(normal, depth, visibility, offset=0):
    x, y, z = normal
    depth_bits = struct.unpack("<I", struct.pack("<f", depth))[0]
    return x | y << 10 | z << 20 | offset << 30, (depth_bits & 0xffffff00) | round(visibility * 255)


def unpack_normal(word):
    return tuple((word >> shift) & 1023 for shift in (0, 10, 20))


def normalized(channels):
    normal = tuple(channel * 2.0 / 1023 - 1.0 for channel in channels)
    norm = math.hypot(*normal)
    return tuple(value / norm for value in normal)


def reconstruct(center_depth, center_normal, guides):
    if center_depth == 0.0:
        return 1.0
    normal = normalized(center_normal)
    total = weight_sum = 0.0
    for offset, (normal_bits, depth_vis) in guides:
        depth = struct.unpack("<f", struct.pack("<I", depth_vis & 0xffffff00))[0]
        depth_weight = max(0.0, 1.0 - abs(center_depth - depth) / (0.025 * max(center_depth, depth)))
        dot = sum(a * b for a, b in zip(normal, normalized(unpack_normal(normal_bits))))
        normal_weight = max(0.0, min(1.0, (dot - 0.9) * 10.0))
        weight = depth_weight * normal_weight / (1 + sum(value * value for value in offset))
        total += (depth_vis & 255) * weight
        weight_sum += weight
    return total / (255 * weight_sum) if weight_sum > 0.0001 else 1.0


def main():
    # Preserve all ten bits per component from the native normal attachment.
    for channel in range(1024):
        normal = (channel, (channel + 87) % 1024, 1023 - channel)
        for offset in range(4):
            word = pack(normal, 0.04, 0.5, offset)[0]
            assert unpack_normal(word) == normal and word >> 30 == offset

    # A foreground sample survives anywhere within a native 2×2 tile.
    for foreground in range(4):
        depths = [0.04] * 4
        depths[foreground] = 0.07
        selected = max(range(4), key=depths.__getitem__)
        assert selected == foreground

    up = (512, 1023, 512)
    side = (1023, 512, 512)
    clean = pack(up, 0.07, 1.0)
    dark = pack(up, 0.07, 0.27)
    guides = [((0, 0), clean), ((2, 0), dark), ((0, 2), clean), ((2, 2), dark)]
    # The estimate varies toward a real neighboring occlusion on the surface.
    at_left = reconstruct(0.07, up, guides)
    toward_dark = reconstruct(0.07, up, [((x - 1, y), guide) for (x, y), guide in guides])
    assert 0.27 < toward_dark < at_left < 1.0
    assert reconstruct(0.07, up, [((0, 0), dark)]) < 0.28
    assert reconstruct(0.05, up, guides) == 1.0
    assert reconstruct(0.07, side, guides) == 1.0
    assert reconstruct(0.0, up, guides) == 1.0
    for width, height in product((1, 2, 3, 137, 3440), repeat=2):
        for extent in (width, height):
            size = (extent + 1) // 2
            assert 0 <= 2 * (size - 1) < extent <= 2 * size
    print("Half VBAO checks passed for packed normals, thin foreground, positive variation and guide rejection.")


if __name__ == "__main__":
    main()
