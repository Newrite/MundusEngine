"""Prepare and verify matched native contact-shadow captures of a planar terrain fixture."""

import argparse
import hashlib
import json
import math
from pathlib import Path

import numpy as np
from PIL import Image

from native_record_authoring import DEFAULT_COOKER, add_visual_records


WIDTH, HEIGHT = 960, 720
SLOPE = 0.6
PITCH = math.radians(55)
LOOK_Z = 2.8
SUN = np.array((0.0, 0.72, 1.0))
SUN /= np.linalg.norm(SUN)
RANGE = 0.3
BOX_SIZE = np.array((0.75, 0.12, 0.026))
BOXES = {"opaque": np.array((0.72, 0.045, 0.0)), "alpha": np.array((-0.72, 0.045, 0.0))}
CASES = {"smooth": (0.0, False), "blockers": (0.0, True), "edge": (-2.43, True)}
ARMS = ("off", "off-repeat", "contact")
CONTACT_PACKAGE = "mundus.contact-terrain"


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def camera(x):
    return np.array((x, math.tan(PITCH) * LOOK_Z, LOOK_Z))


def alpha_texture():
    """A symmetric transparent slot, with the ordinary tight RGBA8 mip chain."""
    data = b""
    for size in (64, 32, 16, 8, 4, 2, 1):
        row = bytearray()
        for x in range(size):
            # Exact box average from mip zero, including subtexel slot edges.
            solid = sum(abs((p + 0.5) / 64.0 - 0.5) >= 0.20 for p in range(x * 64 // size, (x + 1) * 64 // size))
            row.extend((240, 205, 145, round(255 * solid * size / 64)))
        data += row * size
    return data


def write_case(root, x, blockers, cooker):
    scene_key = "world/contact-terrain/spaces/witness.json"
    texture_key = "world/contact-terrain/textures/slot.rgba8"
    index = {
        "version": 10, "representation": "authoring", "id": "contact-terrain",
        "record_bases": [],
        "spawn": {"space": "witness", "pose": {"translation": camera(x).tolist(),
                                                  "rotation": [-math.sin(PITCH / 2), 0, 0, math.cos(PITCH / 2)]}},
        "spaces": [{"id": "witness", "scene": scene_key, "bounds": {"min": [-9, -7, -9], "max": [9, 7, 9]}}],
        "portals": [], "meshes": [],
        "textures": [{"id": "slot", "key": texture_key, "format": "base_color_srgb", "width": 64, "height": 64}] if blockers else [],
    }
    # h(z) is an exact continuous plane before integer-grid triangulation.
    dim = 65
    scene = {
        "version": 8, "space": "witness",
        "placements": [{"id": kind, "base": f"{kind}-plate",
                        "pose": {"translation": center.tolist(), "rotation": [0, 0, 0, 1]}}
                       for kind, center in BOXES.items()] if blockers else [],
        "terrain": {"origin": [-8.0, -8.0], "spacing": 0.25, "dimensions": [dim, dim],
                    "samples": [{"height": round(SLOPE * (-8.0 + z * 0.25), 6), "material": 1}
                                for z in range(dim) for _ in range(dim)]},
        # Eligibility remains on. The 0.5 m CSM range ends before the witness.
        "sun": {"direction": (-SUN).tolist(), "color": [1, 1, 1], "illuminance": 32000,
                "shadows": True, "shadow_distance": 0.5},
        "water_surfaces": [], "grass_patches": [],
    }
    save(root / scene_key, scene)
    if blockers:
        path = root / texture_key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(alpha_texture())
        add_visual_records(
            cooker, root, index, CONTACT_PACKAGE, textures=("slot",),
            materials={
                "opaque-plate": {"color": [0.62, 0.46, 0.25]},
                "alpha-plate": {
                    "color": [0.85, 0.85, 0.85],
                    "baseColorTexture": "slot",
                    "alpha": {"mode": "mask", "cutoff": 0.5},
                },
            },
            objects={
                f"{kind}-plate": {
                    "geometry": {"kind": "box", "sizeMeters": BOX_SIZE.tolist()},
                    "material": f"{kind}-plate",
                }
                for kind in BOXES
            },
        )
    save(root / "world" / "portal-lab" / "index.json", index)


def intersection(origin, direction, center, padding=0.0):
    lo, hi = center - BOX_SIZE / 2 - padding, center + BOX_SIZE / 2 + padding
    nonzero = np.abs(direction) > 1e-9
    inside_parallel = np.all(nonzero | ((origin >= lo) & (origin <= hi)), axis=-1)
    d = np.where(nonzero, direction, 1)
    a, b = (lo - origin) / d, (hi - origin) / d
    enter = np.maximum(0.0, np.max(np.where(nonzero, np.minimum(a, b), -np.inf), axis=-1))
    leave = np.min(np.where(nonzero, np.maximum(a, b), np.inf), axis=-1)
    return enter, inside_parallel & (enter <= leave) & (leave > 0)


def regions(name):
    x, blockers = CASES[name]
    eye = camera(x)
    front = np.array([0.0, -math.sin(PITCH), -math.cos(PITCH)])
    up = np.array([0.0, math.cos(PITCH), -math.sin(PITCH)])
    focal = HEIGHT / 2 / math.tan(math.pi / 8)
    j, i = np.indices((HEIGHT, WIDTH))
    direction = front + ((HEIGHT / 2 - j - 0.5) / focal)[..., None] * up
    direction[..., 0] = (i + 0.5 - WIDTH / 2) / focal
    denominator = direction[..., 1] - SLOPE * direction[..., 2]
    t = (SLOPE * eye[2] - eye[1]) / np.where(np.abs(denominator) > 1e-9, denominator, 1e-9)
    receiver = eye + t[..., None] * direction
    # Skip finite terrain edges, clipping and occluder silhouettes outright.
    ground = ((t > 1) & (t < 20) & (np.abs(receiver[..., 0]) < 6) & (np.abs(receiver[..., 2]) < 6))
    if not blockers:
        return {"smooth": ground, "edge": ground & ((i < 16) | (i >= WIDTH - 16))}
    crossings = {}
    safe_negative = np.ones_like(ground)
    for kind, center in BOXES.items():
        entry, blocked_camera = intersection(eye, direction, center, 0.012)
        ground &= ~(blocked_camera & (entry < t))
        enter, ray_hits = intersection(receiver, SUN, center)
        shadow_point = receiver + enter[..., None] * SUN
        delta = shadow_point - eye
        depth = delta @ front
        sx = WIDTH / 2 + focal * delta[..., 0] / np.maximum(depth, 0.01)
        sy = HEIGHT / 2 - focal * (delta @ up) / np.maximum(depth, 0.01)
        visible = (sx > 6) & (sx < WIDTH - 6) & (sy > 6) & (sy < HEIGHT - 6)
        ray_in_range = ray_hits & (enter >= 0.065) & (enter <= RANGE - 0.015)
        u = (shadow_point[..., 0] - center[0]) / BOX_SIZE[0]
        crossings[kind] = (ray_in_range, visible, u, sx)
        enter_padded, padded_hit = intersection(receiver, SUN, center, 0.025)
        safe_negative &= ~(padded_hit & (enter_padded < RANGE + 0.045))

    opaque, visible, u, sx = crossings["opaque"]
    masks = {"open_ground": ground & safe_negative,
             "edge": ground & safe_negative & ((i < 16) | (i >= WIDTH - 16))}
    if name == "edge":
        # Independently hit world geometry where the light ray exits the screen.
        masks["offscreen_blocker"] = ground & opaque & (sx >= WIDTH + 3)
    else:
        masks["opaque_contact"] = ground & opaque & visible & (np.abs(u) < 0.38)
    alpha, visible, u, _ = crossings["alpha"]
    masks["alpha_solid"] = ground & alpha & visible & (np.abs(u) > 0.24) & (np.abs(u) < 0.38)
    masks["alpha_hole"] = ground & alpha & visible & (np.abs(u) < 0.15)
    return masks


def generate(out, cooker):
    out.mkdir(parents=True, exist_ok=False)
    for name, (x, blockers) in CASES.items():
        write_case(out / "worlds" / name, x, blockers, cooker)
    for arm in ("off", "contact"):
        save(out / f"{arm}.json", {
            "dlaa": True, "camera_far_meters": 24.0,
            "window": {"resolution": [WIDTH, HEIGHT], "present_mode": "auto_vsync"},
            "terrain_colors": {"1": [0.62, 0.55, 0.44]},
            "lighting": {"contact_shadows": {"enabled": arm == "contact", "linear_steps": 16,
                                             "length_meters": RANGE, "thickness_meters": 0.1}},
        })
    pins = {path.relative_to(out).as_posix(): sha(path) for path in out.rglob("*") if path.is_file()}
    region_counts = {case: {name: int(mask.sum()) for name, mask in regions(case).items()} for case in CASES}
    if any(count < 32 for areas in region_counts.values() for count in areas.values()):
        raise ValueError(f"Insufficient projected witness coverage: {region_counts}")
    save(out / "inputs.json", {"sha256": pins, "region_counts": region_counts,
                               "expected_arms": list(ARMS), "resolution": [WIDTH, HEIGHT],
                               "cooker_sha256": sha(cooker)})
    print(json.dumps(region_counts, indent=2))


def luma(path):
    with Image.open(path) as png:
        if png.size != (WIDTH, HEIGHT):
            raise ValueError(f"Unexpected image extent: {path}")
        return np.asarray(png.convert("RGB"), dtype=np.float64) @ np.array([0.2126, 0.7152, 0.0722])


def verify(out):
    input_path = out / "inputs.json"
    pins = json.loads(input_path.read_bytes())
    for path, wanted in pins["sha256"].items():
        if sha(out / path) != wanted:
            raise ValueError(f"Fixture pin mismatch: {path}")
    binary_path = out / "captures" / "binary.json"
    binary_pin = json.loads(binary_path.read_bytes())
    release = {key: binary_pin[key] for key in ("source", "tree")}
    release["viewer_sha256"] = binary_pin["viewer"]["sha256"].lower()
    report = {}
    for case in CASES:
        images = {arm: out / "captures" / case / f"{arm}.png" for arm in ARMS}
        for arm, image in images.items():
            receipt = json.loads(image.with_suffix(".json").read_bytes())
            arm_config = "contact.json" if arm == "contact" else "off.json"
            command = [
                "--loose", str(out / "worlds" / case),
                "--config", str(out / arm_config),
                "--capture-spawn", str(image), "--capture-spawn-wait-terrain",
            ]
            expected = {
                **release, "case": case, "arm": arm, "process_exit": 0, "image_sha256": sha(image),
                "config_sha256": pins["sha256"][arm_config],
                "binary_pin_sha256": sha(binary_path), "fixture_sha256": sha(input_path),
            }
            target = receipt.get("render_target", "window")
            if target == "image":
                command.insert(0, "--headless")
            elif target != "window":
                raise ValueError(f"Unknown capture target {target}: {image}")
            normalized = lambda args: [arg.replace("\\", "/") for arg in args]
            if (any(receipt[key] != wanted for key, wanted in expected.items())
                    or normalized(receipt["command_arguments"]) != normalized(command)):
                raise ValueError(f"Wrong capture receipt: {image}")
        off, repeat, contact = (luma(images[arm]) for arm in ARMS)
        repeat_noise = np.abs(off - repeat)
        darkened = off - contact
        record = {}
        for area, mask in regions(case).items():
            baseline = repeat_noise[mask]
            threshold = max(2.0, float(np.quantile(baseline, 0.99)) + 1.0)
            positive = area in {"opaque_contact", "alpha_solid"}
            n = int(mask.sum())
            if n != pins["region_counts"][case][area]:
                raise ValueError(f"Projected witness differs from its fixture pin: {case}/{area}")
            dark = int((darkened[mask] > threshold).sum())
            bright = int((darkened[mask] < -threshold).sum())
            passed = dark >= max(12, math.ceil(0.10 * n)) and bright <= dark / 5 if positive else dark + bright <= max(1, math.ceil(0.01 * n))
            record[area] = {"n": n, "threshold_luma_codes": threshold, "dark": dark, "bright": bright,
                            "off_repeat_p99": float(np.quantile(baseline, 0.99)),
                            "off_contact_abs_p95": float(np.quantile(np.abs(darkened[mask]), 0.95)), "passed": bool(passed)}
        report[case] = {"regions": record, "image_sha256": {arm: sha(path) for arm, path in images.items()}}
    passed = all(area["passed"] for case in report.values() for area in case["regions"].values())
    save(out / "report.json", {"passed": passed, "release": release, "cases": report})
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("generate", "verify"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER,
                        help="mundus-cook for generating the fixture's Records ledger")
    args = parser.parse_args()
    if args.action == "generate":
        generate(args.directory.resolve(), args.cooker.resolve(strict=True))
        return 0
    return 0 if verify(args.directory.resolve()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
