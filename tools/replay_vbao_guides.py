"""Replay half VBAO reconstruction from exact, frame-matched GPU guides."""

import argparse
import json
from pathlib import Path

import numpy as np

from verify_half_vbao_native import ARMS, HEADER, areas, compare, configure_extent, motion, payload, save, sha


def load_guides(path, visibility_path):
    data = path.read_bytes()
    header = HEADER.unpack_from(data)
    visibility = HEADER.unpack_from(visibility_path.read_bytes())
    magic, width, height, texel, _, _ = header
    if magic != b"MUNDAOGD" or header[1:] != visibility[1:] or texel not in (2, 4):
        raise ValueError(f"Unmatched visibility and reconstruction generation: {path}")
    count = width * height
    half_h, half_w = (height + 1) // 2, (width + 1) // 2
    depth_offset = HEADER.size
    normal_offset = depth_offset + count * texel
    half_offset = normal_offset + count * 4
    if len(data) != half_offset + half_h * half_w * 8:
        raise ValueError(f"Wrong AO guide plane sizes: {path}")
    depth = np.frombuffer(data, dtype=f"<f{texel}", offset=depth_offset, count=count).astype(np.float32).reshape(height, width)
    normals = np.frombuffer(data, dtype="<u4", offset=normal_offset, count=count).reshape(height, width)
    half = np.frombuffer(data, dtype="<u4", offset=half_offset).reshape(half_h, half_w, 2)
    if not np.isfinite(depth).all() or depth.min() < 0 or depth.max() > 1 or (normals >> 30).any():
        raise ValueError(f"Invalid depth or normal encoding: {path}")
    return depth, normals, half


def decode_normal(words):
    components = np.stack([(words >> bits) & 1023 for bits in (0, 10, 20)], axis=-1)
    normal = components.astype(np.float32) * np.float32(2 / 1023) - 1
    return normal / np.linalg.norm(normal, axis=-1)[..., None]


VARIANTS = {
    "exact": (2, 1.0),
    "broad_four": (2, 4.0),
    "flat_four": (2, None),
    "broad_nine": (3, 4.0),
    "alternating_cross_four": (2, None, True),
}


def reconstruct(depth, normal_bits, half, size=2, spatial=1.0, alternating_cross=False):
    height, width = depth.shape
    rows, columns = np.indices(depth.shape, dtype=np.int32)
    base_y, base_x = ((rows - 1) // 2, (columns - 1) // 2) if size == 2 else (rows // 2 - 1, columns // 2 - 1)
    center_normal = decode_normal(normal_bits)
    weight_sum = np.zeros_like(depth)
    visibility_sum = np.zeros_like(depth)
    effective_taps = np.zeros_like(depth, dtype=np.uint8)
    weight_squares = np.zeros_like(depth)
    if alternating_cross:
        base_y, base_x = rows // 2, columns // 2
        py, px = rows & 1, columns & 1
        horizontal = px == py
        axis_x, axis_y = horizontal.astype(np.int32), (~horizontal).astype(np.int32)
        offsets = ((0, 0), (-axis_x, -axis_y), (axis_x, axis_y),
                   (axis_y * (1 - 2 * px), axis_x * (1 - 2 * py)))
    else:
        offsets = tuple((x, y) for y in range(size) for x in range(size))
    for x, y in offsets:
        tap_y = (base_y + y).clip(0, half.shape[0] - 1)
        tap_x = (base_x + x).clip(0, half.shape[1] - 1)
        guide = half[tap_y, tap_x]
        normal_offset, packed_depth = guide[..., 0], guide[..., 1]
        guide_depth = (packed_depth & np.uint32(0xffffff00)).view(np.float32)
        depth_range = np.float32(0.025) * np.maximum(depth, guide_depth)
        difference = np.abs(depth - guide_depth)
        depth_weight = np.clip(1 - difference / np.maximum(depth_range, np.finfo(np.float32).tiny), 0, 1)
        normal_similarity = (center_normal * decode_normal(normal_offset)).sum(axis=-1)
        normal_weight = np.clip((normal_similarity - np.float32(0.9)) * 10, 0, 1)
        weight = depth_weight * normal_weight
        if spatial is not None:
            offset = normal_offset >> 30
            sample_x = np.minimum(width - 1, 2 * tap_x + (offset & 1).astype(np.int32))
            sample_y = np.minimum(height - 1, 2 * tap_y + (offset >> 1).astype(np.int32))
            distance = (sample_x - columns) ** 2 + (sample_y - rows) ** 2
            weight /= (np.float32(spatial) + distance.astype(np.float32))
        visibility_sum += (packed_depth & 255).astype(np.float32) * weight
        weight_sum += weight
        weight_squares += weight * weight
        effective_taps += weight > np.float32(0.0001)
    supported = (depth > 0) & (weight_sum > np.float32(0.0001))
    visible = np.divide(visibility_sum, 255 * weight_sum, out=np.ones_like(depth), where=supported)
    effective = np.divide(weight_sum ** 2, weight_squares, out=np.zeros_like(depth), where=supported)
    return visible, effective_taps, effective


def replay(fixture, captured_kernel):
    inputs = json.loads((fixture / "inputs.json").read_bytes())
    strict = json.loads((fixture / "report.json").read_bytes())
    configure_extent(inputs["resolution"])
    images = {}
    witnesses = {}
    data = {}
    for pose in ("center", "left", "right"):
        directory = fixture / "captures" / pose
        images[pose] = {}
        for arm in ARMS:
            path = directory / f"{arm}.ao"
            values, header = payload(path)
            receipt = strict["captures"][pose][arm]
            expected = {**header, "image_sha256": sha(path), "fixture_sha256": sha(fixture / "inputs.json")}
            if any(receipt.get(key) != value for key, value in expected.items()):
                raise ValueError(f"Missing or stale strict fixture proof: {path}")
            images[pose][arm] = values
        sidecar = directory / "half-low.aog"
        visibility_path = directory / "half-low.ao"
        data[pose] = load_guides(sidecar, visibility_path)
        exact, counts, effective = reconstruct(*data[pose], *VARIANTS[captured_kernel])
        _, header = payload(visibility_path)
        actual = images[pose]["half-low"]
        # R16Float rounds the reconstructed normalized visibility on store.
        # Allow one half ULP at unity, plus the measured float32 roundoff.
        tolerance = 0.00050 if header["bytes_per_texel"] == 2 else 0.00004
        error = float(np.max(np.abs(actual - exact)))
        if error > tolerance:
            raise ValueError(f"GPU replay mismatch at {pose}: {error} > {tolerance}")
        masks, _ = areas(pose)
        witnesses[pose] = {
            **header, "guide_sha256": sha(sidecar), "visibility_sha256": sha(visibility_path),
            "gpu_replay_max_abs": error,
            "support": {name: {"positive_tap_count": np.bincount(counts[mask], minlength=5).tolist(),
                               "effective_taps_p50": float(np.median(effective[mask])),
                               "fallback_pixels": int((effective[mask] == 0).sum())}
                        for name, mask in masks.items()},
        }
    result = {}
    center_masks, center_depth = areas("center")
    for variant, params in VARIANTS.items():
        runs = {}
        statics = {}
        for pose, original in images.items():
            values, _, _ = reconstruct(*data[pose], *params)
            runs[pose] = {**original, "half-low": values}
            masks, _ = areas(pose)
            statics[pose] = compare(*(runs[pose][arm] for arm in ARMS), masks)
        movements = {pose: motion(runs, pose, center_masks, center_depth) for pose in ("left", "right")}
        passed = (all(record["static_pass"] for regions in statics.values() for record in regions.values())
                  and all(record["motion_pass"] for regions in movements.values() for record in regions.values()))
        result[variant] = {"offline_pass": passed, "static": statics, "motion": movements}
    return {"scope": "Exact reconstruction input replay. Native quality and timing use separate captures.",
            "captured_kernel": captured_kernel, "resolution": inputs["resolution"],
            "reducer_sha256": sha(Path(__file__)), "captures": witnesses, "variants": result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--captured-kernel", choices=("exact", "flat_four", "alternating_cross_four"), default="exact")
    args = parser.parse_args()
    save(args.fixture / "guide-replay.json", replay(args.fixture, args.captured_kernel))


if __name__ == "__main__":
    main()
