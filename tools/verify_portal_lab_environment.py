"""Verify the animated water, grass edit and shadow controls in Portal Lab readbacks."""

import argparse
import csv
import hashlib
import re
from pathlib import Path

from PIL import Image, ImageChops


CHECKPOINTS = {
    "WaterPhaseZero": "14-water-phase-zero.png",
    "WaterPhaseShifted": "15-water-phase-shifted.png",
    "GardenShadows": "16-garden-shadows.png",
    "GardenShadowsOff": "17-garden-shadows-off.png",
}
PORTAL_CHECKPOINTS = {
    "01-spawn.png", "02-left.png", "03-right.png", "04-oblique.png",
    "05-inside-main-near.png", "06-near-oblique.png", "07-crossed.png",
    "08-released.png", "09-reverse.png", "10-open.png", "11-closed.png",
    "12-texture-near.png", "13-texture-far.png",
}
POSE_FIELDS = ("space", "x", "y", "z", "qx", "qy", "qz", "qw")
READBACK_SIZE = (960, 600)
BASIN = (470, 342, 795, 480)
SPILLWAY = (235, 288, 305, 348)
WATER_BACKGROUND = (0, 0, 960, 140)
GARDEN = (230, 290, 790, 480)
COLUMN_SHADOW = (300, 90, 441, 202)
PUBLICATION = re.compile(
    r"publish (\S+) water_surfaces=(\d+) grass_patches=(\d+)"
    r" sun=(true|false) authored_shadows=(true|false)"
)
GRASS_GPU = re.compile(
    r"grass GPU readings=(\d+) generated_blades=(\d+) chunk_slices=(\d+) "
    r"overflows=(\d+) resident_fields=(\d+) dropped_fields=(\d+)"
)
READY = re.compile(r"GPU ready (\S+) view=(main|portal) shadows_enabled=(true|false) shadow_batches=(\d+)")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def load_checkpoint(path):
    with Image.open(path) as source:
        image = source.convert("RGB")
    require(image.size == READBACK_SIZE, f"{path}: expected {READBACK_SIZE} readback")
    require(any(low != high for low, high in image.getextrema()), f"{path}: uniform readback")
    return image


def changed_pixel_mask(first, second):
    require(first.size == second.size, "control pair has different dimensions")
    red, green, blue = ImageChops.difference(first, second).split()
    maximum = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    return maximum.point(lambda value: 255 if value >= 4 else 0)


def marked_count(image, region=None):
    return (image if region is None else image.crop(region)).histogram()[-1]


def check_frames(folder):
    with (folder / "frames.csv").open(encoding="utf-8", newline="") as trace:
        rows = list(csv.DictReader(trace))
    poses = {}
    for step in CHECKPOINTS:
        phase = [row for row in rows if row["step"] == step]
        require(len(phase) >= 5, f"{folder}: missing settled {step} samples")
        tail = {tuple(row[key] for key in POSE_FIELDS) for row in phase[-5:]}
        require(len(tail) == 1, f"{folder}: unstable camera during {step}")
        poses[step] = tail.pop()
    for first, second in (
        ("WaterPhaseZero", "WaterPhaseShifted"),
        ("GardenShadows", "GardenShadowsOff"),
    ):
        require(poses[first] == poses[second], f"{folder}: camera differs within {first} control")

    images = {step: load_checkpoint(folder / file) for step, file in CHECKPOINTS.items()}
    water = changed_pixel_mask(images["WaterPhaseZero"], images["WaterPhaseShifted"])
    basin, spillway = marked_count(water, BASIN), marked_count(water, SPILLWAY)
    require(min(basin, spillway) >= 64, f"{folder}: missing visible phase change on a water surface")
    require(marked_count(water, WATER_BACKGROUND) == 0, f"{folder}: water control changed the background")
    shaded, unshaded = images["GardenShadows"], images["GardenShadowsOff"]
    lit, shadowed = unshaded.convert("L"), shaded.convert("L")
    brighter = ImageChops.subtract(lit, shadowed).point(lambda value: 255 if value >= 4 else 0)
    darker = ImageChops.subtract(shadowed, lit).point(lambda value: 255 if value >= 4 else 0)
    garden_shadow, column_shadow = marked_count(brighter, GARDEN), marked_count(brighter, COLUMN_SHADOW)
    require(min(garden_shadow, column_shadow) >= 64, f"{folder}: missing grass or column cast shadow")
    require(marked_count(brighter) > marked_count(darker), f"{folder}: no directional shading contrast")

    with (folder / "render.csv").open(encoding="utf-8", newline="") as trace:
        shadow_gpu = [
            float(row["ms"])
            for row in csv.DictReader(trace)
            if row["path"] == "render/per_view_shadow_pass/elapsed_gpu"
            and row["step"] == "GardenShadows"
        ]
    require(any(value > 0 for value in shadow_gpu), f"{folder}: missing shadow GPU span")
    return (
        f"water_pixels={marked_count(water)} basin_pixels={basin} spillway_pixels={spillway} "
        f"brighter_without_shadows={marked_count(brighter)} darker_without_shadows={marked_count(darker)} "
        f"garden_shadow_pixels={garden_shadow} column_shadow_pixels={column_shadow}"
    )


def check_publication(root, label):
    log = "\n".join(
        (root / f"{label}.{stream}.log").read_text(encoding="utf-8", errors="replace")
        for stream in ("stdout", "stderr")
    )
    published = {}
    for room, water, patches, sun, shadows in PUBLICATION.findall(log):
        state = (int(water), int(patches), sun == "true", shadows == "true")
        require(published.setdefault(room, state) == state, f"{label}: {room} changed on reload")
    require({"courtyard", "observatory"} <= published.keys(), f"{label}: missing room publication")
    require(published["courtyard"] == (2, 2, True, True),
            f"{label}: authored outdoor environment was not streamed")
    fields, map_bytes, covered_texels = peak_grass(root / label / "terrain.csv")
    require(min(fields, map_bytes, covered_texels) > 0, f"{label}: no terrain-owned grass fields")
    samples = [tuple(map(int, sample)) for sample in GRASS_GPU.findall(log)]
    require(any(blades > 0 and slices > 0 and fields > 0 for _, blades, slices, _, fields, _ in samples),
            f"{label}: missing bevy-grass blade generation readback")
    require(all(overflows == 0 and dropped == 0 for _, _, _, overflows, _, dropped in samples),
            f"{label}: grass generation or field table overflow")
    peak_blades = max(blades for _, blades, _, _, _, _ in samples)
    require(published["observatory"][-2:] == (True, False), f"{label}: indoor sun state differs")
    readiness = iter(READY.findall(log))
    for room, view, shadows in (
        ("courtyard", "main", "true"),
        ("observatory", "portal", "false"),
        ("observatory", "main", "false"),
        ("courtyard", "portal", "true"),
        ("courtyard", "main", "true"),
        ("courtyard", "main", "false"),
        ("courtyard", "main", "true"),
    ):
        found = any(
            (name, camera, enabled) == (room, view, shadows) and ((int(batches) > 0) == (shadows == "true"))
            for name, camera, enabled, batches in readiness
        )
        require(found, f"{label}: missing {room} {view} readiness with shadows={shadows}")
    return covered_texels, peak_blades


def peak_grass(path):
    active = {}
    peak = (0, 0, 0)
    fields = ("grass_fields", "grass_map_bytes", "grass_covered_texels")
    with path.open(encoding="utf-8", newline="") as trace:
        for row in csv.DictReader(trace):
            if row["space"] != "courtyard":
                continue
            page = (row["page_x"], row["page_z"])
            if row["event"] == "attach" and row["lod"] == "fine":
                active[page] = tuple(int(row[field]) for field in fields)
                counts = tuple(sum(parts) for parts in zip(*active.values()))
                if counts[2] > peak[2]:
                    peak = counts
            elif row["event"] in {"retire", "downgrade"} or (
                row["event"] == "attach" and row["lod"] == "coarse"
            ):
                active.pop(page, None)
    return peak


def readback_hashes(folder):
    hashes = {}
    for file in sorted(folder.glob("*.png")):
        with file.open("rb") as stream:
            hashes[file.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    required = PORTAL_CHECKPOINTS | set(CHECKPOINTS.values())
    require(required <= hashes.keys(), f"{folder}: missing checkpoints {sorted(required - hashes.keys())}")
    return hashes


def verify(root, height_edit=False):
    coverage = {}
    for label in ("packed", "loose", "edited"):
        coverage[label], blades = check_publication(root, label)
        print(f"{label}: grass_covered_texels={coverage[label]} gpu_peak_blades={blades} "
              f"{check_frames(root / label)}")
    require(coverage["packed"] == coverage["loose"], "pack/loose grass mask coverage differs")
    if height_edit:
        require(coverage["edited"] == coverage["packed"], "height-only edit changed the grass mask")
    else:
        require(coverage["edited"] < coverage["packed"], "terrain paint did not reduce grass mask coverage")
    packed, loose = (readback_hashes(root / label) for label in ("packed", "loose"))
    differing = {name for name in packed.keys() | loose.keys() if packed.get(name) != loose.get(name)}
    require(not differing, f"packed/loose readbacks differ: {sorted(differing)}")
    source, edited = [
        load_checkpoint(root / label / CHECKPOINTS["GardenShadows"]) for label in ("packed", "edited")
    ]
    edited_pixels = marked_count(changed_pixel_mask(source, edited), GARDEN)
    require(edited_pixels >= 64, "edited terrain and grass do not visibly differ")
    print(f"packed/loose: matched {len(packed)} PNG SHA-256 hashes; garden edit changed {edited_pixels} pixels")


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("root", type=Path)
    args.add_argument("--height-edit", action="store_true", help="expect a height-only editor layer")
    options = args.parse_args()
    verify(options.root, options.height_edit)
