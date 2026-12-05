"""Prepare and reduce viewport-aligned, pre-lighting VBAO visibility captures."""

import argparse
import json
import math
from pathlib import Path
import struct

import numpy as np

from native_record_authoring import DEFAULT_COOKER, add_visual_records
from verify_terrain_contact_native import (
    BOXES, CONTACT_PACKAGE, WIDTH, HEIGHT, PITCH, SLOPE, camera, intersection, save, sha,
    write_case,
)


POSES = {"center": 0.0, "left": -0.013, "right": 0.013, "no-grass": 0.0}
ARMS = {"full-high": ("high", "full"), "full-low": ("low", "full"), "half-low": ("low", "half")}
GRASS_MIN, GRASS_MAX = (-1.58, -0.35), (-1.12, 0.45)
ROCK_FOOT = np.array((0.02, -0.42 * SLOPE, -0.42))
ROCK_RADIUS = 0.29
ROCK = ROCK_FOOT + ROCK_RADIUS * np.array((0., 1., -SLOPE)) / math.hypot(1., SLOPE)
RADIUS = 0.7285
FOCAL = HEIGHT / 2 / math.tan(math.pi / 8)
RESOLUTIONS = {"960x720": (960, 720), "3440x1440": (3440, 1440)}
HEADER = struct.Struct("<8sIIIIQ")
TOOL_DIR = Path(__file__).resolve().parent
TOOLS = ("verify_half_vbao_native.py", "verify_terrain_contact_native.py", "run_half_vbao_native.ps1",
         "replay_vbao_guides.py", "native_record_authoring.py", "gpu_capture.py")


def configure_extent(resolution):
    global WIDTH, HEIGHT, FOCAL
    extent = tuple(resolution)
    if extent not in RESOLUTIONS.values():
        raise ValueError(f"Unexpected AO witness resolution: {extent}")
    WIDTH, HEIGHT = extent
    FOCAL = HEIGHT / 2 / math.tan(math.pi / 8)


def arms(pose):
    return ("full-high",) if pose == "no-grass" else tuple(ARMS)


def areas(pose):
    x = POSES[pose]
    eye = camera(x)
    j, i = np.indices((HEIGHT, WIDTH))
    front = np.array((0.0, -math.sin(PITCH), -math.cos(PITCH)))
    up = np.array((0.0, math.cos(PITCH), -math.sin(PITCH)))
    direction = front + ((HEIGHT / 2 - j - 0.5) / FOCAL)[..., None] * up
    direction[..., 0] = (i + 0.5 - WIDTH / 2) / FOCAL
    t = (SLOPE * eye[2] - eye[1]) / (direction[..., 1] - SLOPE * direction[..., 2])
    receiver = eye + t[..., None] * direction
    rx, rz = receiver[..., 0], receiver[..., 2]
    ground = (t > 1) & (t < 20) & (np.abs(rx) < 6) & (np.abs(rz) < 6)

    center_delta = ROCK - eye
    d2 = (direction * direction).sum(axis=-1)
    d = direction @ center_delta
    discriminant = d ** 2 - d2 * (center_delta @ center_delta - ROCK_RADIUS ** 2)
    sphere_entry = (d - np.sqrt(np.maximum(discriminant, 0.0))) / d2
    rock_occludes = (discriminant > 0) & (sphere_entry < t)
    ground_only = ground & ~rock_occludes
    for center in BOXES.values():
        entry, hit = intersection(eye, direction, center, 0.015)
        ground_only &= ~(hit & (entry < t))

    grass = ground & (rx > GRASS_MIN[0] - 0.13) & (rx < GRASS_MAX[0] + 0.13)
    grass &= (rz > GRASS_MIN[1] - 0.22) & (rz < GRASS_MAX[1] + 0.22)
    rock_d = np.hypot(rx - ROCK_FOOT[0], rz - ROCK_FOOT[2])
    rock_ground = ground_only & (rock_d < 0.43)
    opaque = ground & (np.abs(rx - BOXES["opaque"][0]) < 0.42) & (np.abs(rz) < 0.18)
    alpha_d = np.abs(rx - BOXES["alpha"][0])
    alpha = ground & (alpha_d < 0.38) & (np.abs(rz) < 0.18)
    alpha_hole = ground_only & (alpha_d < 0.08) & (np.abs(rz) < 0.10)
    # The entire screen-space neighborhood is far beyond AO radius here.
    open_slope = ground_only & (rz < -1.75) & (np.abs(rx) < 2.4)
    return {
        "open_slope": open_slope,
        "rock_terrain": rock_ground,
        "thin_opaque": opaque,
        "alpha_cutout": alpha,
        "alpha_hole": alpha_hole,
        "near_grass": grass,
    }, t


def generate(out, cooker):
    out.mkdir(parents=True, exist_ok=False)
    for pose, x in POSES.items():
        world = out / "worlds" / pose
        write_case(world, x, True, cooker)
        index_path = world / "world/portal-lab/index.json"
        index = json.loads(index_path.read_bytes())
        add_visual_records(
            cooker, world, index, CONTACT_PACKAGE,
            materials={"rock": {"color": [0.36, 0.39, 0.44]}},
            objects={"rock": {
                "geometry": {"kind": "sphere", "radiusMeters": ROCK_RADIUS},
                "material": "rock",
            }},
        )
        save(index_path, index)
        scene_path = world / index["spaces"][0]["scene"]
        scene = json.loads(scene_path.read_bytes())
        scene["placements"].append({"id": "rock", "base": "rock", "pose": {
            "translation": ROCK.tolist(), "rotation": [0, 0, 0, 1]}})
        if pose != "no-grass":
            scene["grass_patches"].append({
                "id": "near-grass", "min": GRASS_MIN, "max": GRASS_MAX, "density": 160,
                "seed": 84, "blade_height": [0.15, 0.27], "blade_width": 0.025,
                "color": [0.36, 0.65, 0.18], "terrain_materials": [1],
            })
        save(scene_path, scene)
    for arm, (quality, resolution) in ARMS.items():
        save(out / f"{arm}.json", {
            "dlaa": False, "camera_far_meters": 24.0,
            "window": {"resolution": [WIDTH, HEIGHT], "present_mode": "auto_vsync"},
            "terrain_colors": {"1": [0.62, 0.55, 0.44]},
            "lighting": {"ambient_occlusion": {
                "enabled": True, "quality": quality, "resolution": resolution,
                "radius_meters": RADIUS, "thickness_meters": 0.25,
            }},
        })
    counts = {pose: {name: int(mask.sum()) for name, mask in areas(pose)[0].items()} for pose in POSES}
    if any(n < 32 for masks in counts.values() for n in masks.values()):
        raise ValueError(f"Insufficient projected AO controls: {counts}")
    pins = {path.relative_to(out).as_posix(): sha(path) for path in sorted(out.rglob("*")) if path.is_file()}
    save(out / "inputs.json", {"sha256": pins, "focal_pixels": FOCAL, "counts": counts,
                               "tools_sha256": {name: sha(TOOL_DIR / name) for name in TOOLS},
                               "cooker_sha256": sha(cooker),
                               "camera_x": POSES, "arms": {pose: arms(pose) for pose in POSES},
                               "resolution": [WIDTH, HEIGHT]})
    print(json.dumps(counts, indent=2))


def payload(path):
    data = path.read_bytes()
    magic, w, h, texel, render_frame, mesh_frame = HEADER.unpack_from(data)
    if (magic != b"MUNDUSAO" or (w, h) != (WIDTH, HEIGHT) or texel not in (2, 4)
            or len(data) != HEADER.size + w * h * texel or min(render_frame, mesh_frame) == 0):
        raise ValueError(f"Invalid AO capture header: {path}")
    values = np.frombuffer(data, f"<f{texel}", offset=HEADER.size).astype(np.float32).reshape(h, w)
    if not np.isfinite(values).all() or values.min() < 0 or values.max() > 1:
        raise ValueError(f"Invalid visibility values: {path}")
    return values, {"render_frame": render_frame, "mesh_frame": mesh_frame, "bytes_per_texel": texel}


def percentile(values, q):
    return float(np.quantile(values, q)) if values.size else None


def compare(reference, full, half, masks):
    report = {}
    for name, mask in masks.items():
        high, low, candidate = reference[mask], full[mask], half[mask]
        lit = high >= 0.95
        contact = high <= 0.82
        halo = (high - candidate > 0.15) & lit
        full_halo = (high - low > 0.15) & lit
        # Low sample count and half resolution are reported independently.
        fidelity = (candidate <= 0.90) & contact
        full_fidelity = (low <= 0.90) & contact
        lit_n, contact_n = int(lit.sum()), int(contact.sum())
        full_contact, half_contact = int(full_fidelity.sum()), int(fidelity.sum())
        static_pass = int(halo.sum()) <= max(int(full_halo.sum()) + math.ceil(lit_n * 0.015), 1)
        if name in ("rock_terrain", "thin_opaque", "alpha_cutout", "near_grass"):
            static_pass &= contact_n >= 32 and half_contact >= max(12, math.ceil(full_contact * 0.70))
        if name == "open_slope":
            static_pass &= lit_n >= math.ceil(high.size * 0.95)
        report[name] = {
            "pixels": int(high.size), "reference_lit": lit_n, "reference_contact": contact_n,
            "full_retained_contact": full_contact, "half_retained_contact": half_contact,
            "full_lit_halo": int(full_halo.sum()), "half_lit_halo": int(halo.sum()),
            "full_reference_abs_p95": percentile(np.abs(high - low), 0.95),
            "half_reference_abs_p95": percentile(np.abs(high - candidate), 0.95),
            "half_full_abs_p95": percentile(np.abs(low - candidate), 0.95),
            "static_pass": bool(static_pass),
        }
    return report


def motion(images, pose, masks, depth):
    masks_at_pose, _ = areas(pose)
    row, col = np.indices(depth.shape)
    target = col - FOCAL * POSES[pose] / depth
    lo = np.floor(target).astype(int).clip(0, WIDTH - 1)
    hi = (lo + 1).clip(0, WIDTH - 1)
    u = (target - lo).clip(0.0, 1.0)
    def reproject(image):
        return image[row, lo] * (1.0 - u) + image[row, hi] * u
    reference = images["center"]["full-high"] - reproject(images[pose]["full-high"])
    full = images["center"]["full-low"] - reproject(images[pose]["full-low"])
    half = images["center"]["half-low"] - reproject(images[pose]["half-low"])
    # Restrict known planar receivers to mutually visible samples, so no
    # geometry disocclusion is called instability in the AO reconstruction.
    result = {}
    for name in ("open_slope", "rock_terrain", "alpha_hole"):
        common = masks[name] & (reproject(masks_at_pose[name]) >= 0.999)
        full_p95 = percentile(np.abs((full - reference)[common]), 0.95)
        half_p95 = percentile(np.abs((half - reference)[common]), 0.95)
        result[name] = {"pixels": int(common.sum()), "reference_motion_p95": percentile(np.abs(reference[common]), 0.95),
                        "full_motion_residual_p95": full_p95, "half_motion_residual_p95": half_p95,
                        "motion_pass": bool(common.sum() >= 32 and half_p95 <= full_p95 + 0.08)}
    return result


def verify(out):
    input_path = out / "inputs.json"
    inputs = json.loads(input_path.read_bytes())
    configure_extent(inputs["resolution"])
    for name, wanted in inputs["sha256"].items():
        if sha(out / name) != wanted:
            raise ValueError(f"Wrong fixture input: {name}")
    for name, wanted in inputs["tools_sha256"].items():
        if sha(TOOL_DIR / name) != wanted:
            raise ValueError(f"Wrong fixture tool: {name}")
    binary_path = out / "captures/binary.json"
    binary = json.loads(binary_path.read_bytes())
    release = {"source": binary["source"], "tree": binary["tree"],
               "viewer_sha256": binary["viewer"]["sha256"].lower()}
    common = {**release, "fixture_sha256": sha(input_path), "binary_pin_sha256": sha(binary_path), "process_exit": 0}
    images, provenance = {}, {}
    for pose in POSES:
        images[pose], provenance[pose] = {}, {}
        for arm in arms(pose):
            path = out / "captures" / pose / f"{arm}.ao"
            receipt = json.loads(path.with_suffix(".json").read_bytes())
            config = f"{arm}.json"
            args = ["--loose", str(out / "worlds" / pose), "--config", str(out / config),
                    "--capture-spawn-ao", str(path), "--capture-spawn-wait-terrain"]
            array, header = payload(path)
            expected = {**common, **header, "pose": pose, "arm": arm, "image_sha256": sha(path),
                        "log_sha256": sha(path.with_suffix(".stderr.log")), "config_sha256": inputs["sha256"][config]}
            target = receipt.get("render_target", "window")
            if target == "image":
                args.insert(0, "--headless")
            elif target != "window":
                raise ValueError(f"Unknown capture target {target}: {path}")
            normalized = lambda values: [value.replace("\\", "/") for value in values]
            if (any(receipt.get(key) != value for key, value in expected.items())
                    or normalized(receipt["command_arguments"]) != normalized(args)):
                raise ValueError(f"Wrong capture receipt: {path}")
            images[pose][arm], provenance[pose][arm] = array, expected
    if len({item["bytes_per_texel"] for pose in provenance.values() for item in pose.values()}) != 1:
        raise ValueError("Mixed visibility texture formats")
    static = {}
    for pose in POSES:
        masks, _ = areas(pose)
        if {name: int(mask.sum()) for name, mask in masks.items()} != inputs["counts"][pose]:
            raise ValueError(f"Projected controls differ from the pin: {pose}")
        if pose != "no-grass":
            static[pose] = compare(*(images[pose][arm] for arm in ARMS), masks)
    center_masks, depth = areas("center")
    temporal = {pose: motion(images, pose, center_masks, depth) for pose in ("left", "right")}
    grass_delta = np.abs(images["center"]["full-high"] - images["no-grass"]["full-high"])
    grass_changed = int((grass_delta[center_masks["near_grass"]] > 0.10).sum())
    open_changed = int((grass_delta[center_masks["open_slope"]] > 0.10).sum())
    grass_pass = grass_changed >= 32 and open_changed <= 1
    passed = (grass_pass and all(r["static_pass"] for pose in static.values() for r in pose.values())
              and all(r["motion_pass"] for pose in temporal.values() for r in pose.values()))
    save(out / "report.json", {"passed": passed, "source": release, "captures": provenance, "static": static,
                               "motion": temporal, "grass_control": {"near_changed": grass_changed,
                                   "open_changed": open_changed, "passed": grass_pass}})
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("generate", "verify"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER,
                        help="mundus-cook for generating the fixture's Records ledger")
    parser.add_argument("--resolution", choices=RESOLUTIONS, help="viewport extent for newly generated inputs")
    args = parser.parse_args()
    out = args.directory.resolve()
    if args.action == "generate":
        if args.resolution:
            configure_extent(RESOLUTIONS[args.resolution])
        generate(out, args.cooker.resolve(strict=True))
        return 0
    if args.resolution:
        parser.error("verify uses the resolution already pinned in inputs.json")
    return 0 if verify(out) else 1


if __name__ == "__main__":
    raise SystemExit(main())
