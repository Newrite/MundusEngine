"""Verify registered models and a shared image through installed Game and Editor.

Run after building the release viewer, cooker and mundus-pack. Use a fresh
output directory on Windows with a Vulkan-capable display, and install Pillow.
The installed base world is packed in both cases. The new packages are tested
first as loose assets, then with the same registered inputs in VFS packs.
"""

import argparse
import csv
import hashlib
import json
import math
import re
import shutil
import statistics
import struct
from pathlib import Path

from PIL import Image

from verify_records_object_spatial import OBELISK, SCULPTURE, hash_pack
from gpu_capture import run_cli
from verify_records_slice import Check, ROOT, SOURCE, WORLD, dump, read, receipts


CONTENT = Path("Data/Mods/RegisteredModels")
REPLACER = Path("Data/Mods/RegisteredFiles")
PACKAGE = "acceptance.resources"
PUBLIC_IMAGE = "resources/acceptance/granite.png"
PUBLIC_SCULPTURE = "resources/acceptance/sculpture.glb"
PUBLIC_OBELISK = "resources/acceptance/obelisk.glb"
PRIVATE_IMAGE = "acceptance/images/granite.png"
PRIVATE_SCULPTURE = "acceptance/models/sculpture.glb"
PRIVATE_OBELISK = "acceptance/models/obelisk.glb"
URI = "granite.png"
CAMERA = (-0.8, 1.28, 12.1)
SIZE = (1600, 900)
MODEL_POINTS = {
    "sculpture-east": (2.1, 0.9, 1.75),
    "obelisk": (-2.0, 0.65, 8.2),
}
SCULPTURE_EDGE = (2.1 + 0.38, 0.9 + 0.22, 1.75 - 0.75 * 0.22)
BASE_RGB = (232, 21, 21)
CHANGED_RGB = (18, 220, 225)


def object_put(key, model):
    return f'''    put "{key}" "mundus.native.base-object" version=4 {{
        struct "visual" {{
            struct "geometry" {{
                field "kind" "model"
                field "model" "{PACKAGE}:{model}"
            }}
        }}
    }}
'''


def model_put(number, source, public):
    return f'''    put "{PACKAGE}:{number}" "mundus.native.model" version=1 {{
        field "payload" "{source}"
        field "publicPath" "{public}"
        list "images" {{
            struct {{
                field "uri" "{URI}"
                field "image" "{PACKAGE}:0x1"
            }}
        }}
    }}
'''


def package_kdl():
    return f'''package "{PACKAGE}" version=1 release=1 next="0x4" {{
    requires "mundus.base" 1
    requires "mundus.core" 1
    put "{PACKAGE}:0x1" "mundus.native.image" version=1 {{
        field "payload" "{PRIVATE_IMAGE}"
        field "publicPath" "{PUBLIC_IMAGE}"
        field "interpretation" "base_color_srgb"
    }}
{model_put("0x2", PRIVATE_SCULPTURE, PUBLIC_SCULPTURE)}
{model_put("0x3", PRIVATE_OBELISK, PUBLIC_OBELISK)}
{object_put(SCULPTURE, "0x2")}
{object_put(OBELISK, "0x3")}}}
'''


def write_glb(path, outline):
    """Write a single textured primitive that faces the camera and authored sun."""
    data = bytearray()
    views = []
    accessors = []

    def append(values, component_type, kind, fmt, bounds=False):
        while len(data) % 4:
            data.append(0)
        offset = len(data)
        for value in values:
            data.extend(struct.pack("<" + fmt, *value))
        views.append({"buffer": 0, "byteOffset": offset, "byteLength": len(data) - offset})
        accessor = {
            "bufferView": len(views) - 1, "componentType": component_type,
            "count": len(values), "type": kind,
        }
        if bounds:
            accessor.update(min=list(map(min, zip(*values))), max=list(map(max, zip(*values))))
        accessors.append(accessor)
        return len(accessors) - 1

    pos = append([(x, y, -0.75 * y) for x, y in outline], 5126, "VEC3", "fff", bounds=True)
    normal = append([(0, 0.6, 0.8)] * len(outline), 5126, "VEC3", "fff")
    # The world-space center of each model samples the top-left texel.
    uv = append([(0.25 + 0.25 * x, 0.25 - 0.25 * y) for x, y in outline], 5126, "VEC2", "ff")
    triangles = [(index,) for edge in range(1, len(outline) - 1) for index in (0, edge, edge + 1)]
    indices = append(triangles, 5123, "SCALAR", "H")
    body = {
        "asset": {"version": "2.0"}, "scene": 0,
        "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": pos, "NORMAL": normal, "TEXCOORD_0": uv},
            "indices": indices, "material": 0,
        }]}],
        "materials": [{
            "name": "stone", "extras": {"mundus": {"slot": "stone"}},
            "pbrMetallicRoughness": {
                "baseColorTexture": {"index": 0}, "roughnessFactor": 0.85, "metallicFactor": 0,
            },
        }],
        "images": [{"uri": URI}], "textures": [{"source": 0, "sampler": 0}],
        "samplers": [{"wrapS": 33071, "wrapT": 33071, "magFilter": 9729, "minFilter": 9987}],
        "accessors": accessors, "bufferViews": views, "buffers": [{"byteLength": len(data)}],
    }
    descriptor = json.dumps(body, separators=(",", ":")).encode("utf-8")
    descriptor += b" " * (-len(descriptor) % 4)
    data.extend(b"\0" * (-len(data) % 4))
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(
        struct.pack("<4sII", b"glTF", 2, 28 + len(descriptor) + len(data))
        + struct.pack("<I4s", len(descriptor), b"JSON") + descriptor
        + struct.pack("<I4s", len(data), b"BIN\0") + data
    )


def write_image(path, changed):
    path.parent.mkdir(parents=True, exist_ok=True)
    image = Image.new("RGB", (2, 2), BASE_RGB)
    if changed:
        image.putpixel((0, 0), CHANGED_RGB)
    image.save(path)


def generate_assets(root):
    stock = root / "content"
    files = root / "files"
    replacement = root / "replacement"
    write_image(stock / PRIVATE_IMAGE, changed=False)
    write_image(files / PUBLIC_IMAGE, changed=False)
    write_image(replacement / PUBLIC_IMAGE, changed=True)
    write_glb(stock / PRIVATE_SCULPTURE, [(-0.49, -0.4), (0.49, -0.4), (0.49, 0.4), (-0.49, 0.4)])
    write_glb(stock / PRIVATE_OBELISK, [(-0.40, -0.42), (0.40, -0.42), (0.33, 0.22),
                                       (0, 0.50), (-0.33, 0.22)])
    variant = root / "variant"
    write_glb(variant / PUBLIC_SCULPTURE, [(-0.46, -0.33), (0.46, -0.33), (0.02, 0.50)])
    with Image.open(files / PUBLIC_IMAGE) as before, Image.open(replacement / PUBLIC_IMAGE) as after:
        assert before.mode == after.mode == "RGB" and before.size == after.size == (2, 2)
        stock_pixels = before.tobytes()
        replaced_pixels = after.tobytes()
        assert stock_pixels[0:3] != replaced_pixels[0:3]
        assert stock_pixels[3:] == replaced_pixels[3:]
    return stock, files, replacement, variant


def fixture_inputs(check, files, replacement, variant):
    baseline = files / PUBLIC_IMAGE
    modified = replacement / PUBLIC_IMAGE
    with Image.open(baseline) as original, Image.open(modified) as changed:
        pixel = {
            "mode": original.mode, "size": list(original.size), "coordinate": [0, 0],
            "before": original.getpixel((0, 0)), "after": changed.getpixel((0, 0)),
            "changed_pixels": 1, "implicit_alpha": 255,
        }
    inputs = check.out / "inputs/content"
    paths = [baseline, modified, variant / PUBLIC_SCULPTURE,
             *(inputs / file for file in (PRIVATE_SCULPTURE, PRIVATE_OBELISK))]
    binary_hashes = {}
    for binary in (check.viewer, check.cook, check.binaries / "mundus-pack.exe"):
        with binary.open("rb") as stream:
            binary_hashes[binary.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    return {
        "pixel": pixel, "binaries_sha256": binary_hashes,
        "assets_sha256": {file.relative_to(check.out).as_posix(): hashlib.sha256(file.read_bytes()).hexdigest()
                          for file in paths},
    }


def add_policy(source):
    ceiling = 4 << 20
    dump(source / "settings/packed-placements.json", {"version": 1, "budget": {
        "world_bytes": ceiling, "source_bytes": ceiling, "metadata_bytes": ceiling,
        "staged_bytes": ceiling, "published_bytes": ceiling, "max_placements": 1024,
        "max_override_ids": 16, "max_rooms": 2,
    }})


def install(check, out, formats, stock, files):
    source = out / "source"
    shutil.copytree(SOURCE, source)
    add_policy(source)
    assert (source / WORLD).read_bytes() == (SOURCE / WORLD).read_bytes()
    installations = {}
    for form in formats:
        installation = out / form / "install"
        check.run(f"{form}-install", [check.cook, "records-install", installation, source])
        for mod, package, assets in [(CONTENT, PACKAGE, stock), (REPLACER, "acceptance.files", files)]:
            dump(installation / mod / "Manifest.json", {
                "version": 2, "id": package, "release": 1, "assets": ["Assets"],
                **({"records": "Records.mrec"} if mod == CONTENT else {}),
            })
            if form == "packed":
                check.run(f"{form}-{mod.name}-pack", [
                    check.binaries / "mundus-pack.exe", "pack", assets, installation / mod / "Assets",
                ])
            else:
                shutil.copytree(assets, installation / mod / "Assets")
        authored = Path("Projects/RegisteredModels/Package.kdl")
        path = installation / authored
        path.parent.mkdir(parents=True)
        path.write_text(package_kdl(), encoding="utf-8")
        check.run(f"{form}-compile", [
            check.cook, "records-compile", installation, CONTENT, authored,
        ])
        profile_path = installation / "Profiles/Default/Profile.json"
        profile = read(profile_path)
        profile["packages"].extend([CONTENT.as_posix(), REPLACER.as_posix()])
        dump(profile_path, profile)
        assert not (installation / REPLACER / "Records.mrec").exists()
        installations[form] = installation
    return installations


def replace(check, installation, form, label, file, public, source):
    destination = source / public
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(file, destination)
    published = installation / REPLACER / "Assets"
    if form == "packed":
        check.run(f"{form}-repack-{label}", [
            check.binaries / "mundus-pack.exe", "repack", source, published,
        ])
    else:
        published = published / public
        published.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(file, published)


def observed_colors(path, points):
    with Image.open(path) as image:
        image = image.convert("RGB")
        width, height = image.size
        assert (width, height) == SIZE, image.size
        focal = height / (2 * math.tan(math.pi / 8))
        medians = {}
        for target, (x, y, z) in points.items():
            px = round(width / 2 + (x - CAMERA[0]) * focal / (CAMERA[2] - z))
            py = round(height / 2 - (y - CAMERA[1]) * focal / (CAMERA[2] - z))
            pixels = image.crop((px - 4, py - 4, px + 5, py + 5)).tobytes()
            medians[target] = {
                "pixel": [px, py],
                "rgb": [statistics.median(pixels[offset::3]) for offset in range(3)],
            }
    return medians


def check_colors(result, changed):
    for target, color in result.items():
        r, g, b = color["rgb"]
        prominence = min(g, b) - r if changed else r - max(g, b)
        assert prominence > 18, (target, color, changed)


def draw_witness(text):
    frame, = re.findall(r"spawn capture receipt mesh_frame=(\d+)", text)
    receipt, = [row for row in receipts(text, "RECORDS_MATERIAL_RECEIPT")
                if row["mesh_frame"] == int(frame)]
    assert receipt["space"] == "courtyard" and receipt["generic_schema_lookups"] == 0, receipt
    first, second = receipt["bindings"]
    assert [row["target"]["placement"] for row in (first, second)] == list(MODEL_POINTS), receipt
    assert first["base"] == "sculpture" and second["base"] == "obelisk", receipt
    assert first["mesh_handle"] != second["mesh_handle"], receipt
    assert first["alpha_mode"] == second["alpha_mode"] == "Opaque", receipt
    for field in ("base_color_texture", "texture_gpu_id", "texture_image_handle"):
        assert first[field] and first[field] == second[field], (field, receipt)
    return receipt


def startup_line(text, event):
    lines = [line for line in text.splitlines() if f"event={event} " in line]
    assert len(lines) == 1, (event, lines)
    return lines[0]


def startup_counters(text, event):
    line = startup_line(text, event)
    return {key: int(count) for key, count in re.findall(r"\b(\w+)[=:] ?(\d+)", line)}


def surface_witness(text):
    line = startup_line(text, "native_surfaces")
    status, = re.findall(r"\bstatus=(\w+)", line)
    return {"status": status, **startup_counters(text, "native_surfaces")}


def surface_products(installation):
    directory = installation / "Cache/RecordsSurfaces"
    products = {}
    for product in sorted(directory.iterdir()):
        if product.is_file():
            contents = product.read_bytes()
            products[product.name] = {"bytes": len(contents), "sha256": hashlib.sha256(contents).hexdigest()}
    return products


def loose_mirrors(text):
    rows = re.findall(
        r"^Installed loose assets (.+): (\d+) source bytes read, "
        r"(\d+) retained bytes verified, (\d+) bytes written, (\d+) entries reused, (\d+) shards repaired$",
        text, re.MULTILINE,
    )
    return [{
        "mount": mount, "source_bytes_read": int(source), "retained_bytes_verified": int(verified),
        "bytes_written": int(written), "entries_reused": int(reused), "shards_repaired": int(repaired),
    } for mount, source, verified, written, reused, repaired in rows]


def read_witness(path, key, select=None):
    with path.open(newline="", encoding="utf-8") as file:
        rows = [row for row in csv.DictReader(file) if select is None or row[key] == select]
    reads = {}
    for row in rows:
        if row["event"] in ("read", "gpu_ready"):
            payload = reads.setdefault(row[key], {
                "reads": 0, "payload_bytes_read": 0,
                "gpu_ready": 0, "gpu_ready_payload_bytes": 0,
            })
            if row["event"] == "read":
                payload["reads"] += 1
                payload["payload_bytes_read"] += int(row["payload_bytes_read"])
            else:
                payload["gpu_ready"] += 1
                payload["gpu_ready_payload_bytes"] += int(row["logical_bytes"])
    return reads


def caster_witness(text):
    acquired = []
    bound = []
    submitted = {}
    for line in text.splitlines():
        if "prepared compact caster geometry" in line and "sealed_registered=true" in line:
            recipe, = re.findall(r'\brecipe="([^"]+)"', line)
            acquired.append({
                "recipe": recipe, "reused": "reused=true" in line,
                **{key: int(value) for key, value in re.findall(r"\b(\w+)=(\d+)\b", line)},
            })
        if "compact caster geometry bound" in line and re.search(r"\blayout: Position\b", line):
            bound.append(line)
        if "submitted compact caster geometry" in line:
            submitted = {key: int(value) for key, value in re.findall(r"\b(\w+)=(\d+)\b", line)}
    return {
        "acquired": acquired, "gpu_bound": bound, "submitted": submitted,
    }


def published_resources(check, installation, form, phase, replacing_image, replacing_mesh):
    keys = [f"{PACKAGE}:0x{i}" for i in (1, 2, 3)]
    args = [installation / "Game.exe", *(item for key in keys for item in ("--lookup-resource", key))]
    log = check.run(f"{form}-{phase}-sources", args)
    lines = log.read_text(encoding="utf-8")
    assert "stage=world_initialization" not in lines, log
    data = receipts(lines, "RESOURCE_RECEIPT")
    assert [row["key"] for row in data] == keys, data
    for row, replacing, registered, public in zip(
        data, (replacing_image, replacing_mesh, False),
        (PRIVATE_IMAGE, PRIVATE_SCULPTURE, PRIVATE_OBELISK),
        (PUBLIC_IMAGE, PUBLIC_SCULPTURE, PUBLIC_OBELISK), strict=True,
    ):
        assert row["status"] == "found" and row["record_provider"] == PACKAGE, row
        assert row["file_provider"] == ("acceptance.files" if replacing else PACKAGE), row
        assert row["source"] == (public if replacing else registered), row
        assert row["prepared_payload"], row
    return data


def capture(check, installation, form, label, changed, *, editor=False):
    name = f"{form}-{label}-{'editor' if editor else 'game'}"
    print(f"Capture {name}", flush=True)
    relative = Path("Screenshots") / name
    fixture = relative / "fixture.json"
    photo = relative / "world.png"
    dump(installation / fixture, {
        "version": 1, "settle_ms": 1400,
        "initial": {"translation": CAMERA, "rotation": [0, 0, 0, 1]},
        "material_placements": [{"placement": point} for point in MODEL_POINTS],
    })
    args = [installation / "Game.exe", "--resolution", f"{SIZE[0]}x{SIZE[1]}",
            "--capture-spawn", photo, "--capture-spawn-fixture", fixture,
            "--capture-spawn-fixed-environment"]
    if editor:
        args += ["--editor", "Data/Mods/Editor"]
    log = check.run(name, args, gpu=True, logging="mundus_viewer::render::shadow_lod::products=debug")
    text = log.read_text(encoding="utf-8")
    assert "Vulkan" in text, log
    draw = draw_witness(text)
    color = observed_colors(installation / photo, MODEL_POINTS)
    check_colors(color, changed)
    screenshot_dir = installation / relative
    texture = draw["bindings"][0]["base_color_texture"]
    texture_reads = read_witness(screenshot_dir / "textures.csv", "texture", texture)
    assert texture_reads[texture]["payload_bytes_read"] > 0 and texture_reads[texture]["gpu_ready"], (
        log, texture_reads)
    model_reads = read_witness(screenshot_dir / "meshes.csv", "mesh")
    assert len(model_reads) == 2, (log, model_reads)
    assert all(row["payload_bytes_read"] > 0 and row["gpu_ready"] for row in model_reads.values()), (
        log, model_reads)
    return {
        "screenshot": (installation / photo).relative_to(check.out).as_posix(),
        "draw": draw, "pixels": color, "sculpture_edge": observed_colors(
            installation / photo, {"sculpture_edge": SCULPTURE_EDGE})["sculpture_edge"],
        "textures": texture_reads, "meshes": model_reads,
        "resources": startup_counters(text, "registered_resources"),
        "loose_mirrors": loose_mirrors(text),
        "native_surfaces": surface_witness(text),
        "native_surface_products": surface_products(installation),
        "casters": startup_counters(text, "compact_registered_casters"),
        "caster_runtime": caster_witness(text),
        "pages": [line for line in text.splitlines() if "packed placement startup sealed" in line],
    }


def compare_outputs(before, after, again):
    cold = before["resources"]
    rgb = after["resources"]
    warm = again["resources"]
    assert cold["model_geometry_built"] == 2 and cold["image_mips_built"] == 1, cold
    assert rgb["model_metadata_built"] == rgb["model_geometry_built"] == 0, rgb
    assert rgb["model_geometry_reused"] == 2 and rgb["image_mips_built"] == 1, rgb
    assert rgb["image_mips_reused"] == 0, rgb
    assert warm["model_geometry_built"] == warm["image_mips_built"] == 0, warm
    assert warm["model_geometry_reused"] == 2 and warm["image_mips_reused"] == 1, warm
    assert warm["packed_payloads_written"] == warm["packed_bytes_written"] == 0, warm
    assert warm["source_decode_read_bytes"] == 0, warm
    assert before["native_surfaces"]["status"] == "Built", before["native_surfaces"]
    for capture in (after, again):
        assert capture["native_surfaces"]["status"] == "Private", capture["native_surfaces"]
        assert capture["native_surface_products"] == before["native_surface_products"], capture
    before_pages, = before["pages"]
    assert "publication: Some(" in before_pages and before["casters"]["built"] > 0, before
    hash_fields = r"(?:geometry_key|page_backing|locator_backing): \[(?:\d+, ){31}\d+\]"
    backing = re.findall(hash_fields, before_pages)
    assert len(backing) == 6, before_pages
    for capture in (after, again):
        pages, = capture["pages"]
        assert "canonical_scene_bytes: 0" in pages and "publication: Some(" not in pages, pages
        assert re.findall(hash_fields, pages) == backing, (before_pages, pages)
        assert capture["casters"]["built"] == 0, capture["casters"]
        assert capture["casters"]["reused"] > 0, capture["casters"]
        assert capture["casters"]["source_bytes"] == 0, capture["casters"]
        assert capture["meshes"].keys() == before["meshes"].keys(), capture["meshes"]
        runtime = capture["caster_runtime"]
        assert len(runtime["acquired"]) == len(runtime["gpu_bound"]) == 2, runtime
        assert runtime["submitted"]["opaque_draws"] >= 2, runtime
        assert all(row["reused"] and row["payload_bytes_read"] > 0 for row in runtime["acquired"]), runtime
        assert {row["recipe"] for row in runtime["acquired"]} == {
            row["recipe"] for row in before["caster_runtime"]["acquired"]
        }, runtime


def verify(check, installations, files, replacement, variant):
    proof = {}
    for form, installation in installations.items():
        base = hash_pack(installation / "Data/Game/Assets")
        records = installation / CONTENT / "Records.mrec"
        definitions = hashlib.sha256(records.read_bytes()).hexdigest()
        work = check.out / form / "replacer-source"
        shutil.copytree(files, work)
        baseline = capture(check, installation, form, "cold", False)
        cold_sources = published_resources(check, installation, form, "cold", True, False)
        editor_baseline = capture(check, installation, form, "baseline", False, editor=True)
        replace(check, installation, form, "rgb", replacement / PUBLIC_IMAGE, PUBLIC_IMAGE, work)
        rgb = capture(check, installation, form, "rgb", True)
        warm = capture(check, installation, form, "warm", True)
        rgb_sources = published_resources(check, installation, form, "rgb", True, False)
        assert rgb_sources[0]["prepared_payload"] != cold_sources[0]["prepared_payload"], rgb_sources
        assert rgb_sources[1:] == cold_sources[1:], rgb_sources
        assert rgb["resources"]["source_decode_read_bytes"] == rgb_sources[0]["source_bytes"], rgb
        if form == "loose":
            assert len(rgb["loose_mirrors"]) == 2, rgb
            assert sum(row["bytes_written"] for row in rgb["loose_mirrors"]) == rgb_sources[0]["source_bytes"], rgb
            assert sum(row["bytes_written"] for row in warm["loose_mirrors"]) == 0, warm
        else:
            assert not rgb["loose_mirrors"] and not warm["loose_mirrors"], (rgb, warm)
        editor_rgb = capture(check, installation, form, "rgb", True, editor=True)
        compare_outputs(baseline, rgb, warm)
        assert editor_rgb["resources"]["image_mips_built"] == 0, editor_rgb
        assert editor_rgb["resources"]["model_geometry_built"] == 0, editor_rgb
        assert editor_rgb["casters"]["built"] == 0, editor_rgb
        replace(check, installation, form, "model", variant / PUBLIC_SCULPTURE, PUBLIC_SCULPTURE, work)
        changed_model = capture(check, installation, form, "model", True)
        changed_sources = published_resources(check, installation, form, "model", True, True)
        assert changed_sources[1]["prepared_payload"] != rgb_sources[1]["prepared_payload"], changed_sources
        assert [changed_sources[i] for i in (0, 2)] == [rgb_sources[i] for i in (0, 2)], changed_sources
        assert changed_model["resources"]["model_geometry_built"] == 1, changed_model
        assert changed_model["resources"]["model_geometry_reused"] == 1, changed_model
        assert changed_model["resources"]["image_mips_built"] == 0, changed_model
        assert len(changed_model["meshes"].keys() & rgb["meshes"].keys()) == 1, changed_model
        a, b = [row["sculpture_edge"]["rgb"] for row in (rgb, changed_model)]
        assert max(abs(x - y) for x, y in zip(a, b, strict=True)) > 25, (a, b)
        profile_path = installation / "Profiles/Default/Profile.json"
        profile = read(profile_path)
        profile["packages"].remove(REPLACER.as_posix())
        dump(profile_path, profile)
        restored = capture(check, installation, form, "restored", False)
        restored_sources = published_resources(check, installation, form, "restored", False, False)
        assert ([row["prepared_payload"] for row in restored_sources]
                == [row["prepared_payload"] for row in cold_sources]), restored_sources
        assert base == hash_pack(installation / "Data/Game/Assets")
        assert definitions == hashlib.sha256(records.read_bytes()).hexdigest()
        proof[form] = {
            "base_pack_sha256": base, "registration_mrec_sha256": definitions, "cold": baseline,
            "rgb": rgb, "warm": warm, "editor_baseline": editor_baseline, "editor_rgb": editor_rgb,
            "model": changed_model, "restored": restored,
            "sources": {
                "cold": cold_sources, "rgb": rgb_sources, "model": changed_sources, "restored": restored_sources,
            },
        }
    if len(proof) == 2:
        for phase in ("cold", "rgb", "warm", "editor_baseline", "editor_rgb", "model", "restored"):
            loose, packed = (proof[form][phase] for form in ("loose", "packed"))
            for name in MODEL_POINTS:
                a, b = (s["pixels"][name]["rgb"] for s in (loose, packed))
                assert max(abs(x - y) for x, y in zip(a, b, strict=True)) <= 3, (phase, name, a, b)
        assert proof["loose"]["sources"] == proof["packed"]["sources"]
    proof["inputs"] = fixture_inputs(check, files, replacement, variant)
    dump(check.out / "proof.json", proof)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    parser.add_argument("--prepare-only", action="store_true", help="build the fixtures without rendering")
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    check = Check(out, args.binaries.resolve())
    stock, files, replacement, variant = generate_assets(out / "inputs")
    formats = ("loose", "packed") if args.format == "both" else (args.format,)
    installations = install(check, out, formats, stock, files)
    if not args.prepare_only:
        verify(check, installations, files, replacement, variant)


if __name__ == "__main__":
    run_cli(main)
