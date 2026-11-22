"""Compare linear cubemap E/pi against a direct solid-angle integral (requires NumPy).

Raw input/output are tightly packed little-endian RGBA16F faces, +X -X +Y -Y +Z -Z.
"""
import argparse
import json
import math
from pathlib import Path

import numpy as np


LUMA = np.array([0.2126, 0.7152, 0.0722])


def cube(size):
    edge = np.linspace(-1.0, 1.0, size + 1)
    uv = (edge[:-1] + edge[1:]) / 2
    x, y = np.meshgrid(uv, uv)
    one = np.ones_like(x)
    dirs = np.array([
        (one, -y, -x), (-one, -y, x), (x, one, y),
        (x, -one, -y), (x, -y, one), (-x, -y, -one),
    ]).transpose(0, 2, 3, 1).reshape(-1, 3)
    dirs /= np.linalg.norm(dirs, axis=1)[:, None]
    ex, ey = np.meshgrid(edge, edge)
    corner = np.arctan2(ex * ey, np.sqrt(1 + ex**2 + ey**2))
    area = np.diff(np.diff(corner, axis=0), axis=1)
    mid = (1 + x*x + y*y)**(-1.5)
    return dirs, np.tile(area.ravel(), 6), np.tile(mid.ravel(), 6)


def basis(d):
    x, y, z = d.T
    return np.column_stack((np.full_like(x, 0.282094792),
        0.488602512*x, 0.488602512*y, 0.488602512*z,
        1.092548431*x*y, 1.092548431*y*z, 1.092548431*x*z,
        0.315391565*(3*z*z-1), 0.546274215*(x*x-y*y)))


def sh2(rgb, dirs, midpoint_weights, normals):
    weights = midpoint_weights * (4 * np.pi / midpoint_weights.sum())
    coefficients = basis(dirs).T @ (rgb * weights[:, None])
    coefficients *= np.array([1, 2/3, 2/3, 2/3, .25, .25, .25, .25, .25])[:, None]
    return np.maximum(0., basis(normals) @ coefficients)


def reference(rgb, dirs, areas, normals):
    # Direct clamped cosine on each input texel with exact cubemap cell area.
    # Bound the dot-product scratch independently of cube dimensions.
    weighted = rgb * (areas / np.pi)[:, None]
    output = np.zeros_like(normals)
    for start in range(0, len(normals), 32):
        n = normals[start:start+32]
        block = output[start:start+len(n)]
        for pos in range(0, len(dirs), 8192):
            cosine = n @ dirs[pos:pos+8192].T
            np.maximum(cosine, 0., out=cosine)
            block += cosine @ weighted[pos:pos+8192]
    return output


def angle(a, b):
    scale = np.linalg.norm(a) * np.linalg.norm(b)
    if scale < 1.e-12:
        return None
    return float(np.rad2deg(np.arccos(np.clip(a @ b / scale, -1, 1))))


def compare(output, ref, n, area):
    lum = ref @ LUMA
    observed = output @ LUMA
    error = abs(observed - lum)
    weights = area / area.sum()
    # Exclude truly black or near-black denominators from per-pixel relative error.
    floor = max(1e-9, float(lum.max()) * .01)
    lit = lum >= floor
    horizon = abs(n[:, 1]) < math.sin(math.radians(10))
    moment = lambda l: (l * weights) @ n
    return {
        "rms_rgb": np.sqrt(weights @ ((output-ref)**2)).tolist(),
        "mean_abs_luminance": float(weights @ error),
        "p95_abs_luminance": float(np.percentile(error, 95)),
        "max_abs_luminance": float(error.max()),
        "relative_luminance_floor": floor,
        "lit_texels": int(lit.sum()),
        "p95_lit_relative_luminance": float(np.percentile(error[lit] / lum[lit], 95)) if lit.any() else None,
        "max_dark_abs_luminance": float(error[~lit].max()) if (~lit).any() else None,
        "horizon_max_abs_luminance": float(error[horizon].max()) if horizon.any() else None,
        "mean_radiance_bias": float(weights @ (observed - lum)),
        "dominant_luminance_direction_error_deg": angle(moment(observed), moment(lum)),
    }


def load_cube(path):
    count, extra = divmod(path.stat().st_size, 6 * 4 * 2)
    size = math.isqrt(count)
    if extra or size == 0 or size * size != count:
        raise ValueError(f"{path} has invalid six-face RGBA16F length")
    data = np.fromfile(path, dtype="<f2").reshape(-1, 4)
    if not np.isfinite(data).all():
        raise ValueError(f"non-finite samples in {path}")
    return size, data[:, :3].astype(np.float64)


def controls(size):
    d, area, mid = cube(size)
    n, out_area, _ = cube(16)
    sun = np.array([.6, .4, -.7])
    sun /= np.linalg.norm(sun)
    white = np.array([1., 2., 4.])
    dot = d @ sun
    elevation = math.radians(5)
    low = np.array([math.cos(elevation), math.sin(elevation), 0.])
    height = np.maximum(d[:, 1], 0.)
    disk = np.exp(((d @ low) - 1.) / (1. - math.cos(math.radians(3))))
    sky = np.where(d[:, 1:2] > 0, [1., .6, .31], [.045, .039, .034])
    sky += height[:, None] * np.array([.12, .31, .68])
    sky += disk[:, None] * np.array([120., 70., 29.])
    result = {}
    for label, rgb, analytic in (
        ("isotropic", np.broadcast_to(white, d.shape), np.broadcast_to(white, n.shape)),
        ("linear_direction", (1 + .75 * dot[:, None]) * white,
         (1 + .5 * (n @ sun)[:, None]) * white),
        ("synthetic_sun_5deg", sky, None),
    ):
        output = sh2(rgb, d, mid, n)
        ref = reference(rgb, d, area, n)
        result[label] = compare(output, ref, n, out_area)
        if analytic is not None:
            sh_error = float(abs(output - analytic).max())
            direct_error = float(abs(ref - analytic).max())
            result[label].update(sh_max_analytic_error=sh_error, direct_max_analytic_error=direct_error)
            if sh_error > 1e-6 or direct_error > 0.04:
                raise ValueError(f"{label} failed constant/linear analytic control")
    return result


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--source", type=Path, help="Source mip zero used by this filter dispatch")
    ap.add_argument("--diffuse", type=Path, help="Output of the same dispatch")
    ap.add_argument("--controls", action="store_true", help="Run deterministic synthetic controls")
    ap.add_argument("--control-size", default=32, type=int)
    args = ap.parse_args()
    if bool(args.source) != bool(args.diffuse) or not (args.controls or args.source):
        ap.error("select --controls and/or both --source and --diffuse")
    report = {}
    if args.controls:
        if args.control_size < 16:
            ap.error("--control-size must be at least 16 for the low-sun control")
        report["synthetic_controls"] = controls(args.control_size)
    if args.source:
        size, rgb = load_cube(args.source)
        out_size, diffuse = load_cube(args.diffuse)
        dirs, area, mid = cube(size)
        n, out_area, _ = cube(out_size)
        ref = reference(rgb, dirs, area, n)
        model = sh2(rgb, dirs, mid, n)
        report["registered_cube"] = dict(source_size=size, diffuse_size=out_size,
            gpu_vs_direct=compare(diffuse, ref, n, out_area),
            gpu_vs_sh2_model=compare(diffuse, model, n, out_area),
            sh2_model_vs_direct=compare(model, ref, n, out_area))
    print(json.dumps(report, allow_nan=False, indent=2))


if __name__ == "__main__":
    main()
