"""Check the native VBAO guide tile against the original four donor loads."""

import argparse
from pathlib import Path

import numpy as np

from replay_vbao_guides import load_guides


def verify_tile(half, width, height):
    max_y, max_x = np.array(half.shape[:2]) - 1
    tile_offsets = np.arange(6, dtype=np.int32) - 1
    tiles_x = (4 * np.arange((width + 7) // 8)[:, None] + tile_offsets).clip(0, max_x)
    tiles_y = (4 * np.arange((height + 7) // 8)[:, None] + tile_offsets).clip(0, max_y)
    x = np.arange(width, dtype=np.int32)[None, :]
    # Bound the verification arrays independently of the capture height.
    for first in range(0, height, 128):
        y = np.arange(first, min(first + 128, height), dtype=np.int32)[:, None]
        horizontal = x % 2 == y % 2
        axis_x, axis_y = horizontal.astype(np.int32), (~horizontal).astype(np.int32)
        offsets = (
            (0, 0), (-axis_x, -axis_y), (axis_x, axis_y),
            (axis_y * (1 - 2 * (x % 2)), axis_x * (1 - 2 * (y % 2))),
        )
        for slot, (dx, dy) in enumerate(offsets):
            original_x = (x // 2 + dx).clip(0, max_x)
            original_y = (y // 2 + dy).clip(0, max_y)
            local_x, local_y = 1 + (x % 8) // 2 + dx, 1 + (y % 8) // 2 + dy
            if local_x.min() < 0 or local_x.max() >= 6 or local_y.min() < 0 or local_y.max() >= 6:
                raise ValueError(f"Out-of-tile access for {width}×{height}, row {first}, donor {slot}")
            staged_x, staged_y = tiles_x[x // 8, local_x], tiles_y[y // 8, local_y]
            if not np.array_equal(half[original_y, original_x], half[staged_y, staged_x]):
                raise ValueError(f"Wrong packed guide for {width}×{height}, row {first}, donor {slot}")


def verify_extents():
    for height in range(1, 18):
        for width in range(1, 18):
            half_width, half_height = (width + 1) // 2, (height + 1) // 2
            # Distinguish every coordinate, even when a capture has duplicate guide words.
            guides = np.arange(2 * half_width * half_height, dtype=np.uint32)
            verify_tile(guides.reshape(half_height, half_width, 2), width, height)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", type=Path, nargs="+")
    args = parser.parse_args()
    verify_extents()
    print("Verified all four donors for every extent from 1x1 through 17x17")
    for fixture in args.fixtures:
        for pose in ("center", "left", "right"):
            capture = fixture / "captures" / pose
            depth, _, half = load_guides(capture / "half-low.aog", capture / "half-low.ao")
            height, width = depth.shape
            verify_tile(half, width, height)
            geometry = int(np.count_nonzero(depth))
            groups = ((width + 7) // 8) * ((height + 7) // 8)
            tiled = 36 * groups
            print(f"{width}x{height} {pose}: identical packed donors, {geometry * 4} original and {tiled} tiled logical guide fetches")


if __name__ == "__main__":
    main()
