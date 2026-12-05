"""Verify the installed Geometry override against submitted Vulkan geometry.

Use the stage-one acceptance directory and the Game.exe already installed there.
The verifier copies the packed installation and changes only the capture recipes.
"""

import argparse
import math
import re
import shutil
from pathlib import Path

from verify_editor_picking import mesh_hit_depths
from verify_records_object_spatial import (
    COURTYARD, OBSERVATORY, OBELISK, OBELISK_MESH, SCENE, SCULPTURE, SCULPTURE_MESH,
    hash_pack,
)
from gpu_capture import run_cli
from verify_records_slice import Check, WORLD, assert_color, dump, render_evidence, read, receipts


PLACEMENTS = {
    COURTYARD: ("sculpture-west", "sculpture-east", "obelisk"),
    OBSERVATORY: ("sculpture",),
}
FLOORS = {COURTYARD: "courtyard-floor", OBSERVATORY: "observatory-floor"}
ROOT = Path(__file__).resolve().parents[1]


def fixture(space, placements):
    profile = {
        "version": 1,
        "settle_ms": 850,
        "material_placements": [
            *({"placement": key} for key in PLACEMENTS[space]),
            {"primitive_base": FLOORS[space]},
        ],
    }
    center = lambda key: placements[key]["pose"]["translation"]
    if space == COURTYARD:
        profile.update(
            initial={"translation": [0, 1.7, 11.6], "rotation": [0, 0, 0, 1]},
            hdr_pairs=[*([center(key), [1.5, 0, 6.5]] for key in PLACEMENTS[space]),
                       [[1.5, 0, 6.5], center("obelisk")]],
        )
    else:
        half = math.sqrt(0.5)
        profile.update(
            initial={"translation": [0, 1.65, 0.45], "rotation": [0, 0, 0, 1]},
            motion=[
                {"duration_ms": 500, "translation": [0, 1.65, -0.2], "rotation": [0, 0, 0, 1]},
                {"duration_ms": 850, "translation": [-5.35, 1.65, -2.1], "rotation": [0, -half, 0, half]},
            ],
            hdr_pairs=[[center("sculpture"), [-0.5, 0, -3.0]],
                       [[-0.5, 0, -3.0], center("sculpture")]],
        )
    return profile


def object_proof(check, game, profile, expected):
    keys = [SCULPTURE, OBELISK, expected["floor_key"]]
    log = check.run(f"{profile}-definitions", [game, "--profile", profile,
                    *(item for key in keys for item in ("--lookup-object", key))])
    return {row["key"]: row for row in receipts(log.read_text(encoding="utf-8"), "OBJECT_RECEIPT")}


def hdr_witness(text):
    pose_pattern = r"spawn fixture capture[^\r\n]* position=Vec3\(([^)]*)\) rotation=\[([^]]*)\]"
    camera = re.search(pose_pattern, text)
    if not camera:
        raise ValueError("Missing settled spawn fixture camera")
    eye, rotation = ([float(value) for value in group.split(",")] for group in camera.groups())
    submitted = {int(key): int(frame) for key, frame in re.findall(
        r"spawn fixture HDR pair id=(\d+) frame=(\d+)", text)}
    rows = []
    for line in text.splitlines():
        if "viewport receiver depth id=" not in line:
            continue
        pattern = (r"viewport receiver depth id=(\d+) pixel=(\d+),(\d+) "
                   r"main=Some\(([^)]*)\) prepass=Some\(([^)]*)\) accepted=Some\(([^)]*)\)")
        result = re.search(pattern, line)
        if not result:
            raise ValueError(f"Missing matched opaque depth: {line}")
        ident, x, y, main, prepass, accepted = result.groups()
        rows.append({
            "id": int(ident), "frame": submitted[int(ident)],
            "pixel": [int(x), int(y)], "translation": eye, "rotation": rotation,
            "main": float(main), "prepass": float(prepass), "accepted": float(accepted),
        })
    return rows


def startup_witness(text, profile, space):
    line, = [line for line in text.splitlines() if "packed placement startup sealed" in line]
    assert text.index(line) < text.index("stage_started stage=initial_streaming"), line
    pattern = (r'"([^"]+)": StartupPlacementReceipt \{ placements: \d+, reads: PlacementResolveReads '
               r'\{ metadata_bytes: (\d+), canonical_scene_bytes: (\d+), override_bytes: (\d+)'
               r', [^}]*\}, publication: (Some|None)')
    rooms = {
        room: {"metadata_bytes": int(metadata), "canonical_scene_bytes": int(canonical),
               "override_bytes": int(overrides), "published": published == "Some"}
        for room, metadata, canonical, overrides, published in re.findall(pattern, line)
    }
    if profile == "Default":
        assert "page_cache={}" in line and not rooms, line
    else:
        assert {COURTYARD, OBSERVATORY}.issubset(rooms), line
        assert all(room["override_bytes"] == 0 for room in rooms.values()), rooms
        for key in (COURTYARD, OBSERVATORY):
            room = rooms[key]
            cold = space == COURTYARD
            assert (room["canonical_scene_bytes"] > 0) == room["published"] == cold, rooms
    return rooms


def capture(check, installation, profile, space, placements):
    label = f"{profile.lower()}-{space}"
    fixture_path = Path("Logs") / (label + ".json")
    picture = Path("Screenshots") / (label + ".png")
    dump(installation / fixture_path, fixture(space, placements))
    (installation / picture).parent.mkdir(exist_ok=True)
    log = check.run(label, [installation / "Game.exe", "--profile", profile, "--resolution",
                    "3440x1440", "--capture-spawn", picture, "--capture-spawn-fixture",
                    fixture_path, "--capture-spawn-fixed-environment"], gpu=True,
                    logging="mundus_viewer::render::viewport_depth=debug")
    shutil.copyfile(installation / picture, check.out / picture.name)
    text = log.read_text(encoding="utf-8", errors="replace")
    assert "Vulkan" in text, log
    if space == OBSERVATORY:
        assert text.count("cross courtyard -> observatory") == 1, log
    frames = re.findall(r"spawn capture receipt mesh_frame=(\d+)", text)
    assert len(frames) == 1, log
    draw, = [row for row in receipts(text, "RECORDS_MATERIAL_RECEIPT")
             if row["mesh_frame"] == int(frames[0])]
    targets = [row["target"].get("placement") or row["target"]["primitive_base"]
               for row in draw["bindings"]]
    assert targets == [*PLACEMENTS[space], FLOORS[space]], draw
    assert draw["space"] == space and draw["generic_schema_lookups"] == 0, draw
    for row in draw["bindings"][:-1]:
        assert row["entity"] and row["mesh_handle"] and row["material_handle"], row
        assert row["base_color_texture"] == "mosaic" and row["texture_gpu_id"], row
        assert_color(row["base_color_srgb"], [0.8, 0.6, 0.4, 1.0])
    for key, row in zip(PLACEMENTS[space], draw["bindings"], strict=False):
        assert row["base"] == placements[key]["base"], row
    floor = draw["bindings"][-1]
    assert floor["mesh_handle"] and floor["material_handle"] and floor["base"] == FLOORS[space], floor
    assert_color(floor["base_color_srgb"],
                 [0.26, 0.38, 0.45, 1.0] if space == COURTYARD else [0.49, 0.29, 0.23, 1.0])
    if space == COURTYARD:
        west, east, obelisk, _ = draw["bindings"]
        assert len({west["entity"], east["entity"], obelisk["entity"]}) == 3, draw
        assert west["material_handle"] == east["material_handle"] == obelisk["material_handle"], draw
        if profile == "Geometry":
            assert west["mesh_handle"] == east["mesh_handle"] == obelisk["mesh_handle"], draw
        else:
            assert obelisk["mesh_handle"] not in (west["mesh_handle"], east["mesh_handle"]), draw
    return {"draw": draw, "hdr": hdr_witness(text), "startup": startup_witness(text, profile, space),
            "render": render_evidence(read(check.out / (label + ".json")))}


def check_depths(source, meshes, space, placements, profile, frame):
    points = frame["hdr"]
    assert len(points) == len(PLACEMENTS[space]) + 1, (space, profile, points)
    for key, hdr in zip(PLACEMENTS[space], points, strict=False):
        assert hdr["accepted"] == hdr["main"] == hdr["prepass"], hdr
        expected = OBELISK_MESH if key == "obelisk" or profile == "Geometry" else SCULPTURE_MESH
        other = SCULPTURE_MESH if expected == OBELISK_MESH else OBELISK_MESH

        def all_depths(mesh):
            return mesh_hit_depths(source, meshes[mesh], placements[key]["pose"], hdr, hdr["pixel"])

        hits = all_depths(expected)
        different = all_depths(other)
        assert any(math.isclose(hdr["main"], depth, rel_tol=0.001) for _, depth in hits), (key, hdr, hits)
        if key != "obelisk":
            assert all(not math.isclose(hdr["main"], depth, rel_tol=0.001)
                       for _, depth in different), (key, hdr, different)
        hdr.update(expected_mesh=expected, placement=key, expected_depths=hits, alternative_depths=different)
    floor = points[-1]
    assert floor["accepted"] == floor["main"] == floor["prepass"], floor
    # Both authored floor boxes have their upper face at world Y=0, and the
    # settled camera rotations contain yaw only.
    focal = 1440 / (2 * math.tan(math.pi / 8))
    expected_depth = 0.08 * (floor["pixel"][1] + 0.5 - 720) / (focal * floor["translation"][1])
    assert math.isclose(floor["main"], expected_depth, rel_tol=0.001), (floor, expected_depth)
    floor["expected_depth"] = expected_depth


def verify(accepted, output):
    output.mkdir(parents=True)
    source = accepted / "spatial/source"
    original = accepted / "spatial/relocated"
    pack = "Data/Game/Assets"
    expected_hash = hash_pack(original / pack)
    assert expected_hash == read(accepted / "spatial/proof.json")["pack_sha256"]
    installation = output / "install"
    shutil.copytree(original, installation, ignore=shutil.ignore_patterns("Cache", "Logs", "Screenshots"))
    assert not list(installation.rglob("*.kdl"))
    assert hash_pack(installation / pack) == expected_hash
    for profile in ("Default", "Geometry"):
        config = read(installation / f"Profiles/{profile}/Profile.json")
        for path in config["packages"][2:]:
            assert not read(installation / path / "Manifest.json").get("assets"), (profile, path)
    world = read(source / WORLD)
    control = {"floor_key": next(row["definition"] for row in world["record_bases"]
                                 if row["id"] == "courtyard-floor")}
    meshes = {row["key"]: row for row in world["meshes"]}
    check = Check(output, ROOT / "target/release")
    witness = {}
    definitions = {}
    for profile in ("Default", "Geometry"):
        definitions[profile] = object_proof(check, installation / "Game.exe", profile, control)
        for space in (COURTYARD, OBSERVATORY):
            placements = {row["id"]: row for row in read(source / f"{SCENE}/{space}.json")["placements"]}
            frame = capture(check, installation, profile, space, placements)
            check_depths(source, meshes, space, placements, profile, frame)
            witness[f"{profile}-{space}"] = frame
    base, override = definitions["Default"], definitions["Geometry"]
    assert base[SCULPTURE]["geometry"]["mesh"] == SCULPTURE_MESH
    assert override[SCULPTURE]["geometry"]["mesh"] == OBELISK_MESH
    assert override[SCULPTURE]["provider"] == "acceptance.geometry"
    for field in ("material", "bindings", "surface_color"):
        assert override[SCULPTURE][field] == base[SCULPTURE][field], (field, base, override)
    for key in (OBELISK, control["floor_key"]):
        assert override[key] == base[key], (key, base, override)
    assert hash_pack(installation / pack) == expected_hash
    dump(output / "proof.json", {"pack_sha256": expected_hash, "profiles": definitions, "frames": witness})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("accepted", type=Path, help="first-slice acceptance directory with the Geometry profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    verify(args.accepted.resolve(strict=True), args.output.resolve())


if __name__ == "__main__":
    run_cli(main)
