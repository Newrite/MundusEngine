"""Verify independently authored terrain height and paint in installed Game and Editor."""

import argparse
import hashlib
import math
import re
import shutil
import struct
from pathlib import Path

from PIL import Image, ImageChops

from gpu_capture import run_gpu
from verify_portal_lab_terrain import sample_counts, shared_edges
from verify_records_object_spatial import hash_pack
from verify_records_slice import Check, ROOT, SOURCE, dump, read, receipts
from verify_resource_registration import surface_witness
from verify_stable_placement_move import install, loose_base_hashes, pack_entries, read_packed_bytes, read_packed_json


FIXTURE = ROOT / "data/portal-lab-terrain-mods"
BASE_SCENE = SOURCE / "world/portal-lab/spaces/courtyard.json"
TERRAIN = "mundus.base:0xa6"
SPACE = "mundus.base:0xa1"
HEIGHT_MOD = "Height"
PAINT_MOD = "Paint"
EXTERNAL_MOD = "External"
READER = "Reader"
AUTHOR_PACKAGES = (HEIGHT_MOD, PAINT_MOD, EXTERNAL_MOD)
PACKAGE_IDS = {name: f"acceptance.terrain-{name.lower()}" for name in (*AUTHOR_PACKAGES, READER)}
LAYERS = {HEIGHT_MOD: "mundus.base:0xab", PAINT_MOD: "mundus.base:0xad", EXTERNAL_MOD: "acceptance.terrain-external:0x1"}
COLORS = {HEIGHT_MOD: (0.95, 0.03, 0.07), PAINT_MOD: (0.025, 0.12, 0.95), EXTERNAL_MOD: (0.08, 0.82, 0.14)}
MOD_DIRS = {name: Path("Data/Mods") / f"Terrain{name}" for name in PACKAGE_IDS}
EDGE, CORNER, CONTROL = (15, 8), (16, 16), (47, 31)
NORMAL_WITNESS = (16, 8)
SAMPLES = EDGE, CORNER, CONTROL
RADIUS = 0.06
RESOLUTION = 960, 600
DETAIL_RADIUS = 12.0
GARDEN = (340, 285, 790, 475)
TERRAIN_INDEX = "terrain-prepared/index.json"
BASE_PROBE = "baseline"
NO_REBUILD = ("geometry_built", "paint_built", "pages_published", "payload_bytes_written",
              "component_payload_bytes_written", "component_metadata_bytes_written",
              "manifest_bytes_written", "pack_shard_bytes_written", "pack_catalog_bytes_written")


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def pin_binaries(source, destination):
    destination.mkdir()
    digests = {}
    for name in ("mundus-viewer.exe", "mundus-cook.exe", "mundus-pack.exe"):
        expected = file_hash(source / name)
        shutil.copyfile(source / name, destination / name)
        assert file_hash(destination / name) == expected, name
        digests[name] = expected
    return digests


def select_mods(installation, mods):
    path = installation / "Profiles/Default/Profile.json"
    settings = read(path)
    alternatives = {directory.as_posix() for directory in MOD_DIRS.values()}
    settings["packages"] = [
        *(directory for directory in settings["packages"] if directory not in alternatives),
        *(MOD_DIRS[name].as_posix() for name in mods),
    ]
    dump(path, settings)


def install_for_verification(check, form):
    installation = install(check, form, SOURCE)
    viewer_config = installation / "Profiles/Default/Viewer.json"
    settings = read(viewer_config)
    settings["terrain_detail_radius_meters"] = DETAIL_RADIUS
    dump(viewer_config, settings)
    return installation


def install_project(check, installation, name, form="author"):
    target = installation / MOD_DIRS[name]
    requires = {"mundus.base": 1}
    if name == EXTERNAL_MOD:
        requires["mundus.core"] = 1
    dump(target / "Manifest.json", {
        "version": 2, "id": PACKAGE_IDS[name], "release": 1, "records": "Records.mrec", "requires": requires,
    })
    document = Path("Projects") / target.name / "Package.kdl"
    (installation / document).parent.mkdir(parents=True)
    if name == READER:
        (installation / document).write_text(
            f'package "{PACKAGE_IDS[name]}" version=1 release=1 next="0x1" {{\n    requires "mundus.base" 1\n}}\n',
            encoding="utf-8",
        )
    else:
        shutil.copyfile(FIXTURE / name / "records/package.kdl", installation / document)
    check.run(f"{form}-{name}-compile", [
        check.cook, "records-compile", installation, MOD_DIRS[name], document,
    ])


def stroke_steps(op, coordinate, name):
    at = {"at": list(coordinate), "radius": RADIUS}
    repeat = [{"op": "undo"}, {"op": "redo"}]
    if op == "height":
        edits = [{"op": "height", "delta": 0.45, **at}, *repeat, {"op": "smooth", "strength": 0.23, **at}]
    else:
        edits = [{"op": "paint", "layer": LAYERS[name], **at}]
    return [*edits, *repeat, {"op": "save"}]


def png_witness(path):
    with Image.open(path) as source:
        image = source.convert("RGB")
        assert image.size == RESOLUTION and any(lo != hi for lo, hi in image.getextrema()), path
    return {"path": str(path), "sha256": file_hash(path), "size": list(image.size)}


def f32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


def expected_height(coordinate):
    source = read(BASE_SCENE)["terrain"]
    width, depth = source["dimensions"]
    x, z = coordinate
    heights = {}
    for row in range(max(z-1, 0), min(z+2, depth)):
        for column in range(max(x-1, 0), min(x+2, width)):
            heights[column, row] = f32(source["samples"][row * width + column]["height"])
    baseline = heights[coordinate]
    lifted = f32(baseline + f32(0.45))
    heights[coordinate] = lifted
    average = sum(heights.values()) / len(heights)
    return baseline, lifted, f32(lifted + (average - lifted) * f32(0.23))


def pixel_delta(a, b):
    with Image.open(a["path"]) as first, Image.open(b["path"]) as second:
        diff = ImageChops.difference(first.convert("RGB").crop(GARDEN), second.convert("RGB").crop(GARDEN))
        channels = iter(diff.tobytes())
        changed = sum(max(value) > 4 for value in zip(channels, channels, channels, strict=True))
        return {"changed_rgb_pixels": changed, "bbox_in_garden": diff.getbbox(), "garden": GARDEN}


def run_route(installation, label, editor=None, steps=()):
    print(label, flush=True)
    directory = installation / "Screenshots" / label
    dump(directory / "terrain-steps.json", {
        "version": 1, "terrain": TERRAIN, "space": SPACE, "samples": SAMPLES, "steps": steps,
    })
    args = [installation / "Game.exe", "--resolution", f"{RESOLUTION[0]}x{RESOLUTION[1]}",
            "--terrain-edit-route", directory]
    if editor is not None:
        args += ["--editor", MOD_DIRS.get(editor, Path("Data/Mods/Editor"))]
    log = directory / "viewer.log"
    audit = run_gpu(args, log, cwd=installation, clean_environment=True)
    assert audit["render_target"] == "image" and audit["input"] == "none" and audit["exit"] == 0, audit
    if audit.get("desktop") is not None:
        desktop = audit["desktop"]
        assert desktop["samples"] > 0, desktop
        assert not any(desktop[field] for field in ("windows", "foreground", "vanished_windows")), desktop
    text = log.read_text(encoding="utf-8")
    assert "Vulkan" in text, log
    checkpoints = receipts(text, "TERRAIN_EDIT_RECEIPT")
    assert [row["op"] for row in checkpoints] == ["baseline", *(step["op"] for step in steps)], checkpoints
    assert [row["index"] for row in checkpoints] == list(range(1 + len(steps))), checkpoints
    startup, = receipts(text, "TERRAIN_PREPARED")
    return {"log": str(log), "audit": str(log.with_suffix(".json")), "checkpoints": checkpoints,
            "terrain_prepared": startup, "native_surfaces": surface_witness(text),
            "before": png_witness(directory / "terrain-before.png"),
            "after": png_witness(directory / "terrain-after.png")}


def checkpoint_sample(checkpoint, at):
    sample, = [row for row in checkpoint["samples"] if tuple(row["at"]) == at]
    return sample


def verify_color(sample, mod):
    def linear(channel):
        return channel / 12.92 if channel <= 0.04045 else ((channel + 0.055) / 1.055) ** 2.4
    assert sample["layer"] == LAYERS[mod], sample
    for wanted, measured in zip(COLORS[mod], sample["albedo"], strict=True):
        assert math.isclose(linear(wanted), measured, abs_tol=2e-6), sample


def verify_brush(result, channel, coordinate, name):
    rows = result["checkpoints"]
    before = checkpoint_sample(rows[0], coordinate)
    after = checkpoint_sample(rows[-1], coordinate)
    for control in set(SAMPLES) - {coordinate}:
        assert all(checkpoint_sample(row, control) == checkpoint_sample(rows[0], control) for row in rows), rows
    if channel == "height":
        baseline, lifted, smoothed = expected_height(coordinate)
        expected = [baseline, lifted, baseline, lifted, smoothed, lifted, smoothed, smoothed]
        assert [f32(checkpoint_sample(row, coordinate)["height"]) for row in rows] == expected, rows
        assert all(checkpoint_sample(row, coordinate)["layer"] == before["layer"] for row in rows), rows
    else:
        assert before == checkpoint_sample(rows[2], coordinate)
        assert after == checkpoint_sample(rows[1], coordinate) == checkpoint_sample(rows[3], coordinate)
        assert all(checkpoint_sample(row, coordinate)["height"] == before["height"] for row in rows), rows
        verify_color(after, name)
    assert rows[-1]["samples"] == rows[-2]["samples"], rows
    delta = pixel_delta(result["before"], result["after"])
    assert delta["changed_rgb_pixels"] > 0, delta
    return delta


def read_terrain_section(package_dir):
    manifest = read(package_dir / "Manifest.json")
    sections = []
    for section in manifest["terrain"]:
        path = package_dir / manifest["assets"][section["mount"]] / section["key"]
        body = read(path)
        assert body["version"] == 1, body
        sections.extend(body["terrains"])
    terrain, = sections
    return manifest, terrain


def save_snapshot(installation, name, destination, coordinates, channel):
    package_dir = installation / MOD_DIRS[name]
    manifest, terrain = read_terrain_section(package_dir)
    assert manifest["id"] == PACKAGE_IDS[name]
    if name != EXTERNAL_MOD:
        assert manifest["requires"] == {"mundus.base": 1}, manifest
    assert terrain["terrain"] == TERRAIN, terrain
    grid = read(BASE_SCENE)["terrain"]
    assert terrain["grid"] == {"origin": grid["origin"], "spacing": grid["spacing"], "paint_steps_per_cell": 1}
    operations = {(row["channel"], tuple(row["coordinate"])): row for row in terrain["operations"]}
    assert len(operations) == len(terrain["operations"]), operations
    assert {coordinate for edit, coordinate in operations if edit == channel} == set(coordinates), operations
    other = {edit for edit, _ in operations} - {channel}
    assert other <= ({"height"} if name == HEIGHT_MOD and channel == "paint" else set()), operations
    if channel == "paint":
        assert all(row["weights"] == [{"layer": LAYERS[name], "weight": 65535}]
                   for (edit, _), row in operations.items() if edit == channel), operations
    for (edit, coordinate), row in operations.items():
        if edit == "height":
            assert f32(row["height"]) == expected_height(coordinate)[-1], row
    if name == PAINT_MOD or (name == HEIGHT_MOD and channel == "height"):
        distributed, expected = read_terrain_section(FIXTURE / name)
        assert distributed["id"] == manifest["id"] and distributed["requires"] == manifest["requires"]
        assert "records" not in distributed and terrain["grid"] == expected["grid"], distributed
        authored = [row for row in expected["operations"] if tuple(row["coordinate"]) in coordinates]
        assert terrain["terrain"] == expected["terrain"] and terrain["operations"] == authored, {
            "saved": terrain["operations"], "distributed": authored,
        }
    shutil.copytree(package_dir, destination)
    return {"manifest": manifest, "terrain": terrain,
            "sha256": {path.relative_to(destination).as_posix(): file_hash(path)
                       for path in destination.rglob("*") if path.is_file()}}


def author(check):
    installation = install_for_verification(check, "authoring")
    for name in AUTHOR_PACKAGES:
        install_project(check, installation, name)
    snapshots = {}
    operations = {}
    for label, name, active, channel, coordinate, targets in (
        ("h-edge", HEIGHT_MOD, (HEIGHT_MOD,), "height", EDGE, (EDGE,)),
        ("h-corner", HEIGHT_MOD, (HEIGHT_MOD,), "height", CORNER, (EDGE, CORNER)),
        ("p-edge", PAINT_MOD, (PAINT_MOD,), "paint", EDGE, (EDGE,)),
        ("p-corner", PAINT_MOD, (PAINT_MOD,), "paint", CORNER, (EDGE, CORNER)),
        ("conflict", HEIGHT_MOD, (HEIGHT_MOD,), "paint", CORNER, (CORNER,)),
        ("external", EXTERNAL_MOD, (EXTERNAL_MOD,), "paint", EDGE, (EDGE,)),
    ):
        select_mods(installation, active)
        steps = stroke_steps(channel, coordinate, name)
        result = run_route(installation, f"author-{label}", name, steps)
        result["image_delta"] = verify_brush(result, channel, coordinate, name)
        snapshot = check.out / "releases" / label
        saved = save_snapshot(installation, name, snapshot, targets, channel)
        operations[label] = {**result, "saved": saved, "strokes": steps}
        snapshots[label] = name, snapshot
    return snapshots, operations


def publish_release(check, installation, form, release, package):
    name, source = package
    destination = installation / MOD_DIRS[name]
    manifest = read(source / "Manifest.json")
    destination.mkdir(parents=True, exist_ok=True)
    for index, asset in enumerate(manifest["assets"]):
        authored = source / asset
        mount = Path("Variants") / release / asset
        if form == "packed":
            check.run(f"{form}-{release}-pack-{index}", [
                check.binaries / "mundus-pack.exe", "pack", authored, destination / mount,
            ])
            index_entries = pack_entries(destination / mount)
            for path in authored.rglob("*"):
                if path.is_file():
                    key = path.relative_to(authored).as_posix()
                    assert path.read_bytes() == read_packed_bytes(destination / mount, index_entries[key]), key
        else:
            shutil.copytree(authored, destination / mount)
        manifest["assets"][index] = mount.as_posix()
    if manifest.get("records"):
        record = Path(manifest["records"])
        target = destination / record
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.exists():
            assert source.joinpath(record).read_bytes() == target.read_bytes(), record
        else:
            shutil.copyfile(source / record, target)
    dump(destination / "Manifest.json", manifest)


def terrain_manifest(installation, startup):
    if path := startup.get("pack_path"):
        candidates = [Path(path)]
    else:
        candidates = [path / "pack" for path in (installation / "Cache").rglob("terrain-prepared")
                      if (path / "pack/active.idx").is_file()]
    pack, = candidates
    entries = pack_entries(pack)
    index = read_packed_json(pack, entries[TERRAIN_INDEX])
    return pack, entries, index


def inspect_products(installation, launch):
    pack, entries, index = terrain_manifest(installation, launch["terrain_prepared"])
    products = index["rooms"]["courtyard"]["products"]
    names = {key: value["proof"] for key, value in products.items()}
    bodies = {}
    for key, product in products.items():
        body = product["body"]
        location = entries[key]
        assert body["len"] == location["bytes"] and bytes(body["digest"]).hex() == location["digest"]
        bodies[key] = {"bytes": location["bytes"], "digest": location["digest"]}
    fine = {}
    counts = sample_counts(BASE_SCENE)
    for at in counts:
        key = f"terrain/courtyard/{at[0]}-{at[1]}-fine.terrain"
        location = entries[key]
        raw = read_packed_bytes(pack, location)
        assert len(raw) == math.prod(counts[at]) * 18
        fine[at] = [raw[offset:offset+18] for offset in range(0, len(raw), 18)]
    edges = shared_edges(counts, fine)
    vertices = {}
    for x, z in (*SAMPLES, NORMAL_WITNESS):
        copies = {}
        for (page_x, page_z), (width, height) in counts.items():
            lx, lz = x - page_x * 16, z - page_z * 16
            if 0 <= lx < width and 0 <= lz < height:
                vertex = fine[page_x, page_z][lz * width + lx]
                copies[f"{page_x},{page_z}"] = struct.unpack("<4fH", vertex)
        expected_copies = {EDGE: 1, CORNER: 4, CONTROL: 1, NORMAL_WITNESS: 2}
        assert len(copies) == expected_copies[x, z] and len(set(copies.values())) == 1, ((x, z), copies)
        vertices[f"{x},{z}"] = copies
    return {"proofs": names, "bodies": bodies, "vertex_copies": vertices, "verified_shared_edges": len(edges)}


def phase(installation, form, label):
    game = run_route(installation, f"{form}-{label}-game")
    game["products"] = inspect_products(installation, game)
    editor = run_route(installation, f"{form}-{label}-editor", READER)
    editor["products"] = inspect_products(installation, editor)
    assert game["products"] == editor["products"]
    assert game["checkpoints"] == editor["checkpoints"]
    for sample in game["checkpoints"][0]["samples"]:
        copies = game["products"]["vertex_copies"][",".join(map(str, sample["at"]))]
        assert set(copies) == {",".join(map(str, page)) for page in sample["pages"]}, sample
        for fields in copies.values():
            assert tuple(map(f32, (sample["height"], *sample["normal"]))) == fields[:4], sample
            assert sample["material"] == fields[4], sample
    stats = editor["terrain_prepared"]
    assert all(stats[field] == 0 for field in NO_REBUILD), stats
    assert stats["pages_reused"] == len(editor["products"]["proofs"]), stats
    return {"game": game, "editor": editor}


def changed_products(before, after):
    a, b = [state["game"]["products"]["proofs"] for state in (before, after)]
    assert a.keys() == b.keys(), (a.keys(), b.keys())
    return {channel: [key for key, value in b.items() if a[key][channel] != value[channel]]
            for channel in ("geometry", "paint")}


def vertex(state, at):
    rows = state["game"]["products"]["vertex_copies"][f"{at[0]},{at[1]}"]
    return next(iter(rows.values()))


def verify_vertices(states, authored):
    base = states[BASE_PROBE]
    enabled = states["p-corner"]
    disabled = states["disabled"]
    # These are the physical bytes consumed by the ordinary terrain reader.
    for at in (EDGE, CORNER):
        baseline = vertex(base, at)
        height_only = vertex(states["height-only"], at)
        paint_only = vertex(states["paint-only"], at)
        both = vertex(enabled, at)
        original = [row for row in authored["h-corner"]["saved"]["terrain"]["operations"]
                    if tuple(row["coordinate"]) == at]
        height, = original
        assert both[0] == height_only[0] and math.isclose(both[0], height["height"], abs_tol=1e-6)
        assert both[0] > baseline[0] and paint_only[:4] == baseline[:4]
        assert both[1:4] == height_only[1:4] and height_only[4] == baseline[4]
        assert both[4] == paint_only[4] and both[4] != baseline[4]
        assert vertex(disabled, at) == baseline
        for state in (enabled, states["paint-only"], states["reverse"], states["conflict-reverse"]):
            verify_color(checkpoint_sample(state["game"]["checkpoints"][0], at), PAINT_MOD)
    assert vertex(base, CONTROL) == vertex(disabled, CONTROL)
    assert all(vertex(state, CONTROL) == vertex(base, CONTROL) for state in states.values())
    assert vertex(base, NORMAL_WITNESS)[1:4] != vertex(states["h-edge"], NORMAL_WITNESS)[1:4]
    assert vertex(states["conflict"], CORNER)[:4] == vertex(enabled, CORNER)[:4]
    assert vertex(states["conflict"], CORNER)[4] != vertex(enabled, CORNER)[4]
    verify_color(checkpoint_sample(states["conflict"]["game"]["checkpoints"][0], CORNER), HEIGHT_MOD)


def check_delta(before, after, channel, fine):
    changed = changed_products(before, after)
    other = {"geometry": "paint", "paint": "geometry"}[channel]
    assert not changed[other], (channel, changed)
    fine_changes = set()
    for key in changed[channel]:
        if match := re.search(r"/(\d+)-(\d+)-fine\.terrain$", key):
            fine_changes.add(tuple(map(int, match.groups())))
    assert fine_changes == fine, changed
    measured = after["game"]["terrain_prepared"]
    prior_bodies, current_bodies = [state["game"]["products"]["bodies"] for state in (before, after)]
    body_changes = {key for key, value in current_bodies.items() if prior_bodies[key] != value}
    assert body_changes == set(changed[channel]), (body_changes, changed)
    assert measured[f"{other}_built"] == 0 and measured["pages_published"] == len(body_changes), measured
    assert measured["payload_bytes_written"] == sum(current_bodies[key]["bytes"] for key in body_changes), measured
    return changed


def verify(check, installation, form, snapshots, authored):
    base = hash_pack(installation / "Data/Game/Assets"), loose_base_hashes(installation)
    states = {BASE_PROBE: phase(installation, form, BASE_PROBE)}
    manifest_path = installation / MOD_DIRS[HEIGHT_MOD] / "Manifest.json"
    original_height_manifest = None
    for release, active in (
        ("h-edge", (HEIGHT_MOD,)),
        ("h-corner", (HEIGHT_MOD,)),
        ("p-edge", (HEIGHT_MOD, PAINT_MOD)),
        ("p-corner", (HEIGHT_MOD, PAINT_MOD)),
        ("reverse", (PAINT_MOD, HEIGHT_MOD)),
        ("warm", (HEIGHT_MOD, PAINT_MOD)),
        ("conflict", (PAINT_MOD, HEIGHT_MOD)),
        ("conflict-reverse", (HEIGHT_MOD, PAINT_MOD)),
        ("height-only", (HEIGHT_MOD,)),
        ("paint-only", (PAINT_MOD,)),
        ("disabled", ()),
        ("external", (EXTERNAL_MOD,)),
    ):
        if release in snapshots:
            publish_release(check, installation, form, release, snapshots[release])
        if release == "h-corner":
            original_height_manifest = manifest_path.read_bytes()
        if release == "height-only":
            manifest_path.write_bytes(original_height_manifest)
        select_mods(installation, active)
        states[release] = phase(installation, form, release)

    all_four = {(0, 0), (1, 0), (0, 1), (1, 1)}
    transitions = (
        (BASE_PROBE, "h-edge", "geometry", {(0, 0), (1, 0)}),
        ("h-edge", "h-corner", "geometry", all_four),
        ("h-corner", "p-edge", "paint", {(0, 0)}),
        ("p-edge", "p-corner", "paint", all_four),
    )
    changes = {target: check_delta(states[source], states[target], channel, pages)
               for source, target, channel, pages in transitions}
    for target, source in (("reverse", "p-corner"), ("warm", "p-corner"),
                           ("height-only", "h-corner"), ("disabled", BASE_PROBE),
                           ("conflict-reverse", "p-corner")):
        assert not any(changed_products(states[source], states[target]).values()), (source, target)
    for label in ("reverse", "warm"):
        stats = states[label]["game"]["terrain_prepared"]
        assert all(stats[field] == 0 for field in NO_REBUILD), stats
    changes["conflict"] = check_delta(states["p-corner"], states["conflict"], "paint", all_four)
    changes["external"] = check_delta(states["disabled"], states["external"], "paint", {(0, 0)})
    verify_vertices(states, authored)
    assert vertex(states["external"], EDGE)[:4] == vertex(states[BASE_PROBE], EDGE)[:4]
    verify_color(checkpoint_sample(states["external"]["game"]["checkpoints"][0], EDGE), EXTERNAL_MOD)
    images = {}
    for host in ("game", "editor"):
        images[host] = {
            "base_to_height": pixel_delta(states[BASE_PROBE][host]["after"], states["height-only"][host]["after"]),
            "height_to_both": pixel_delta(states["height-only"][host]["after"], states["p-corner"][host]["after"]),
        }
        assert all(delta["changed_rgb_pixels"] > 0 for delta in images[host].values()), images
        images[host]["base_to_disabled"] = pixel_delta(states[BASE_PROBE][host]["after"], states["disabled"][host]["after"])
        images[host]["both_to_reverse"] = pixel_delta(states["p-corner"][host]["after"], states["reverse"][host]["after"])
        images[host]["both_to_warm"] = pixel_delta(states["p-corner"][host]["after"], states["warm"][host]["after"])
    assert base == (hash_pack(installation / "Data/Game/Assets"), loose_base_hashes(installation))
    return {"states": states, "products_changed": changes, "base_backings": base, "image_deltas": images}


def summary_for(proof):
    states = proof["states"]
    return {
        "audited_headless_launches": sum(len(phase) for phase in states.values()),
        "products_changed": proof["products_changed"],
        "measured_preparation": {label: {host: run["terrain_prepared"] for host, run in state.items()}
                                 for label, state in states.items()},
        "seam_samples": {label: state["game"]["checkpoints"][0]["samples"] for label, state in states.items()},
        "image_deltas": proof["image_deltas"],
        "evidence": {label: {host: {kind: run[kind] for kind in ("log", "audit", "after")}
                             for host, run in state.items()} for label, state in states.items()},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    binaries = out / "binaries"
    digests = pin_binaries(args.binaries.resolve(), binaries)
    check = Check(out, binaries)
    snapshots, edits = author(check)
    dump(out / "authored.json", edits)
    assert file_hash(out / "authoring/install/Game.exe") == digests[check.viewer.name]
    forms = ("loose", "packed") if args.format == "both" else (args.format,)
    proof = {}
    for form in forms:
        installation = install_for_verification(check, form)
        install_project(check, installation, READER, form)
        proof[form] = verify(check, installation, form, snapshots, edits)
        assert file_hash(installation / "Game.exe") == digests[check.viewer.name], form
        dump(out / f"proof-{form}.json", proof[form])
    if len(proof) == 2:
        assert proof["loose"]["products_changed"] == proof["packed"]["products_changed"]
        for key in proof["loose"]["states"]:
            loose, packed = (proof[form]["states"][key]["game"] for form in forms)
            for field in ("products", "checkpoints"):
                assert loose[field] == packed[field], (key, field)
    dump(out / "proof.json", {"viewer_sha256": digests[check.viewer.name], "binaries_sha256": digests,
                             "terrain_detail_radius_meters": DETAIL_RADIUS,
                             "audited_authoring_launches": len(edits),
                             "authored": edits, **proof})
    dump(out / "summary.json", {form: summary_for(evidence) for form, evidence in proof.items()})


if __name__ == "__main__":
    main()
