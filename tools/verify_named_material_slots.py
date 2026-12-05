"""Verify two named GLB materials through installed Game and Editor on Windows.

The original Portal Lab spatial source is used in each installation. The same
source GLB feeds two existing bases. A file-only package reorders the GLB and
repaints one RGBA texel, and an independent Records package changes a slot's
Texture reference. Run after a locked release build with a Vulkan-capable
display and Pillow. Use a fresh output directory.
"""

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import statistics
import struct
import subprocess
import time
from pathlib import Path

from PIL import Image

from capture_editor_picking import Desktop, HEIGHT, WIDTH, wait_for_window
from verify_editor_picking import native_requests
from verify_records_object_spatial import OBELISK, SCULPTURE, hash_pack
from verify_records_slice import Check, ROOT, SOURCE, WORLD, dump, read, receipts
from verify_resource_registration import (
    add_policy, loose_mirrors, read_witness, startup_counters, surface_products,
    surface_witness,
)


CONTENT = Path("Data/Mods/TreeSlots")
FILES = Path("Data/Mods/TreeFiles")
LINK = Path("Data/Mods/TreeLink")
PACKAGE = "acceptance.tree-slots"
REPLACER = "acceptance.tree-files"
LINK_PACKAGE = "acceptance.tree-link"
PRIVATE_TREE = "trees/tree.glb"
PUBLIC_TREE = "resources/slot-fixture/tree.glb"
PUBLIC_PAINT = "resources/slot-fixture/paint.png"
IMAGES = ("bark", "leaves", "paint", "alternate")
TEXTURES = {"paint": 6, "alternate": 7}
COLOURS = {
    "bark": (224, 137, 52),
    "leaves": (27, 204, 19),
    "paint": (222, 21, 28),
    "repaint": (18, 213, 227),
    "alternate": (221, 21, 213),
}
EDIT_PIXEL = (2, 4)
CAMERA = (-0.8, 1.28, 12.1)
POSES = {
    "sculpture-east": (2.1, 0.9, 1.75),
    "obelisk": (-2.0, 0.65, 8.2),
}
QUADS = {
    "bark": (-0.165, -0.38, 0.165, 0.49),
    "leaves": (-0.61, 0.34, 0.61, 1.14),
}
CROWN_LIFT = 0.02
CROWN_MASK = (
    "...##...",
    "..####..",
    ".######.",
    "########",
    "#####..#",
    "#####..#",
    ".######.",
    "..####..",
)
LOGGING = "mundus_viewer::render::shadow_lod::products=debug"


def image_path(name):
    return f"trees/{name}.png"


def object_put(key, texture=None):
    override = "" if texture is None else f'''
        list "baseColorOverrides" {{
            struct {{
                field "slot" "leaves"
                field "texture" "{PACKAGE}:0x{TEXTURES[texture]:x}"
            }}
        }}'''
    return f'''    put "{key}" "mundus.native.base-object" version=4 {{
        struct "visual" {{
            struct "geometry" {{
                field "kind" "model"
                field "model" "{PACKAGE}:0x1"
            }}{override}
        }}
    }}
'''


def package_kdl():
    images = "".join(f'''    put "{PACKAGE}:0x{number:x}" "mundus.native.image" version=1 {{
        field "payload" "{image_path(name)}"
        field "publicPath" "resources/slot-fixture/{name}.png"
        field "interpretation" "base_color_srgb"
    }}
''' for number, name in enumerate(IMAGES, 2))
    textures = "".join(f'''    put "{PACKAGE}:0x{number:x}" "mundus.native.texture" version=3 {{
        field "interpretation" "base_color_srgb"
        field "image" "{PACKAGE}:0x{IMAGES.index(name) + 2:x}"
    }}
''' for name, number in TEXTURES.items())
    return f'''package "{PACKAGE}" version=1 release=1 next="0x8" {{
    requires "mundus.base" 1
    requires "mundus.core" 1
    put "{PACKAGE}:0x1" "mundus.native.model" version=1 {{
        field "payload" "{PRIVATE_TREE}"
        field "publicPath" "{PUBLIC_TREE}"
        list "images" {{
            struct {{
                field "uri" "bark.png"
                field "image" "{PACKAGE}:0x2"
            }}
            struct {{
                field "uri" "leaves.png"
                field "image" "{PACKAGE}:0x3"
            }}
        }}
    }}
{images}{textures}{object_put(SCULPTURE)}{object_put(OBELISK, "paint")}}}
'''


def link_kdl():
    return f'''package "{LINK_PACKAGE}" version=1 release=1 next="0x1" {{
    requires "mundus.base" 1
    requires "mundus.core" 1
    requires "{PACKAGE}" 1
{object_put(OBELISK, "alternate")}}}
'''


def write_glb(path, order):
    geometry = bytearray()
    views = []
    accessors = []

    def append(values, component_type, kind, fmt, bounds=False):
        geometry.extend(b"\0" * (-len(geometry) % 4))
        offset = len(geometry)
        for value in values:
            geometry.extend(struct.pack("<" + fmt, *value))
        views.append({"buffer": 0, "byteOffset": offset, "byteLength": len(geometry) - offset})
        accessor = {
            "bufferView": len(views) - 1, "componentType": component_type,
            "count": len(values), "type": kind,
        }
        if bounds:
            accessor.update(min=list(map(min, zip(*values))), max=list(map(max, zip(*values))))
        accessors.append(accessor)
        return len(accessors) - 1

    materials = []
    primitives = []
    for index, slot in enumerate(order):
        x0, y0, x1, y1 = QUADS[slot]
        outline = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
        if slot == "bark":
            outline[2:] = [(x1 * 0.45, y1), (x0 * 0.45, y1)]
        lift = CROWN_LIFT if slot == "leaves" else 0
        pos = append([(x, y, lift - 0.40 * y) for x, y in outline], 5126, "VEC3", "fff", bounds=True)
        normal = append([(0, 0.3713907, 0.9284767)] * 4, 5126, "VEC3", "fff")
        uv = append([(0, 1), (1, 1), (1, 0), (0, 0)], 5126, "VEC2", "ff")
        indices = append([(i,) for i in (0, 1, 2, 0, 2, 3)], 5123, "SCALAR", "H")
        primitives.append({
            "attributes": {"POSITION": pos, "NORMAL": normal, "TEXCOORD_0": uv},
            "indices": indices, "material": index,
        })
        material = {
            "name": slot, "extras": {"mundus": {"slot": slot}},
            "pbrMetallicRoughness": {
                "baseColorTexture": {"index": ("bark", "leaves").index(slot)},
                "roughnessFactor": 0.85, "metallicFactor": 0,
            },
        }
        if slot == "leaves":
            material.update(alphaMode="MASK", alphaCutoff=0.5)
        materials.append(material)

    body = {
        "asset": {"version": "2.0"}, "scene": 0,
        "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": primitives}], "materials": materials,
        "images": [{"uri": "bark.png"}, {"uri": "leaves.png"}],
        "textures": [{"source": i, "sampler": 0} for i in (0, 1)],
        "samplers": [{"wrapS": 33071, "wrapT": 33071, "magFilter": 9729, "minFilter": 9987}],
        "accessors": accessors, "bufferViews": views, "buffers": [{"byteLength": len(geometry)}],
    }
    descriptor = json.dumps(body, separators=(",", ":")).encode("utf-8")
    descriptor += b" " * (-len(descriptor) % 4)
    geometry.extend(b"\0" * (-len(geometry) % 4))
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(
        struct.pack("<4sII", b"glTF", 2, 28 + len(descriptor) + len(geometry))
        + struct.pack("<I4s", len(descriptor), b"JSON") + descriptor
        + struct.pack("<I4s", len(geometry), b"BIN\0") + geometry
    )


def write_image(path, name):
    path.parent.mkdir(parents=True, exist_ok=True)
    rgb = COLOURS["paint" if name == "repaint" else name]
    image = Image.new("RGBA", (8, 8))
    for y, row in enumerate(CROWN_MASK):
        for x, coverage in enumerate(row):
            alpha = 255 if name == "bark" or coverage == "#" else 0
            if name == "bark":
                shade = 0.78 + 0.06 * ((3 * x // 2) % 4)
            elif (x, y) == EDIT_PIXEL:
                shade = 1
            else:
                shade = 0.82 + 0.033 * ((x + 3 * y + 1) % 6)
            image.putpixel((x, y), (*(round(channel * shade) for channel in rgb), alpha))
    if name == "repaint":
        image.putpixel(EDIT_PIXEL, (*COLOURS[name], 255))
    image.save(path)


def generate_assets(root):
    stock, files, overrides = [root / name for name in ("content", "overlay", "overrides")]
    write_glb(stock / PRIVATE_TREE, ("bark", "leaves"))
    write_glb(overrides / PUBLIC_TREE, ("leaves", "bark"))
    for name in IMAGES:
        write_image(stock / image_path(name), name)
    (files / PUBLIC_PAINT).parent.mkdir(parents=True)
    shutil.copyfile(stock / image_path("paint"), files / PUBLIC_PAINT)
    write_image(overrides / PUBLIC_PAINT, "repaint")
    return stock, files, overrides


def install(check, form, stock, files):
    installation = check.out / form / "install"
    source = check.out / form / "world"
    shutil.copytree(SOURCE, source)
    assert (source / WORLD).read_bytes() == (SOURCE / WORLD).read_bytes()
    add_policy(source)
    check.run(f"{form}-install", [check.cook, "records-install", installation, source])
    for mod, identifier, directory in [(CONTENT, PACKAGE, stock), (FILES, REPLACER, files)]:
        dump(installation / mod / "Manifest.json", {
            "version": 2, "id": identifier, "release": 1, "assets": ["Assets"],
            **({"records": "Records.mrec"} if mod == CONTENT else {}),
        })
        if form == "packed":
            check.run(f"{form}-{mod.name}-pack", [
                check.binaries / "mundus-pack.exe", "pack", directory, installation / mod / "Assets",
            ])
        else:
            shutil.copytree(directory, installation / mod / "Assets")
    compile_package(check, form, installation, CONTENT, package_kdl())
    enable_package(installation, CONTENT)
    enable_package(installation, FILES)
    dump(installation / LINK / "Manifest.json", {
        "version": 2, "id": LINK_PACKAGE, "release": 1, "records": "Records.mrec",
    })
    compile_package(check, form, installation, LINK, link_kdl())
    assert not (installation / FILES / "Records.mrec").exists()
    return installation


def compile_package(check, form, installation, package, text):
    project = Path("Projects") / package.name / "Package.kdl"
    path = installation / project
    path.parent.mkdir(parents=True)
    path.write_text(text, encoding="utf-8")
    check.run(f"{form}-{package.name}-compile", [
        check.cook, "records-compile", installation, package, project,
    ])


def enable_package(installation, package):
    path = installation / "Profiles/Default/Profile.json"
    profile = read(path)
    profile["packages"].append(package.as_posix())
    dump(path, profile)


def publish_override(check, installation, form, phase, overrides, key, work):
    authored = work / key
    authored.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(overrides / key, authored)
    mounted = installation / FILES / "Assets"
    if form == "packed":
        check.run(f"{form}-repack-{phase}", [
            check.binaries / "mundus-pack.exe", "repack", work, mounted,
        ])
    else:
        destination = mounted / key
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(authored, destination)


def screenshot_args(installation, name, editor, settle_ms):
    directory = Path("Screenshots") / name
    fixture = directory / "fixture.json"
    photo = directory / "world.png"
    dump(installation / fixture, {
        "version": 1, "settle_ms": settle_ms,
        "initial": {"translation": CAMERA, "rotation": [0, 0, 0, 1]},
        "material_placements": [{
            "placement_slot": {"placement": placement, "slot": slot},
        } for placement in POSES for slot in QUADS],
    })
    args = [installation / "Game.exe", "--resolution", f"{WIDTH}x{HEIGHT}",
            "--capture-spawn", photo, "--capture-spawn-fixture", fixture,
            "--capture-spawn-fixed-environment"]
    if editor:
        args += ["--editor", "Data/Mods/Editor"]
    return args, installation / directory, installation / photo


def pixel_for(placement, slot, uv):
    x0, y0, x1, y1 = QUADS[slot]
    x, y, z = POSES[placement]
    x += x0 + uv[0] * (x1 - x0)
    dy = y1 - uv[1] * (y1 - y0)
    y += dy
    z -= 0.40 * dy
    if slot == "leaves":
        z += CROWN_LIFT
    focal = HEIGHT / (2 * math.tan(math.pi / 8))
    return [round(WIDTH / 2 + (x - CAMERA[0]) * focal / (CAMERA[2] - z)),
            round(HEIGHT / 2 - (y - CAMERA[1]) * focal / (CAMERA[2] - z))]


def sample_pixels(path):
    uv = tuple((edge + 0.5) / 8 for edge in EDIT_PIXEL)
    samples = {}
    with Image.open(path) as image:
        assert image.size == (WIDTH, HEIGHT), image.size
        image = image.convert("RGB")
        for placement in POSES:
            for surface, slot, coordinates in [
                ("bark", "bark", (0.5, 0.5)),
                ("leaves", "leaves", uv),
                ("hole", "leaves", (0.79, 0.61)),
            ]:
                px, py = pixel_for(placement, slot, coordinates)
                pixels = image.crop((px - 4, py - 4, px + 5, py + 5)).tobytes()
                samples[f"{placement}/{surface}"] = {
                    "pixel": [px, py],
                    "rgb": [statistics.median(pixels[i::3]) for i in range(3)],
                }
    return samples


def scene_casters(text):
    acquired, bound, submitted = [], [], {}
    for line in text.splitlines():
        if "prepared compact caster geometry" in line and "sealed_registered=true" in line:
            recipe, = re.findall(r'\brecipe="([^"]+)"', line)
            layout, = re.findall(r"\blayout=(\w+)", line)
            acquired.append({
                "recipe": recipe, "layout": layout, "reused": "reused=true" in line,
                **{key: int(count) for key, count in re.findall(r"\b(\w+)=(\d+)\b", line)},
            })
        if "compact caster geometry bound" in line:
            layout, = re.findall(r"\blayout: (\w+)", line)
            upload, = re.findall(r"\bupload_bytes=(\d+)", line)
            bound.append({"layout": layout, "upload_bytes": int(upload)})
        if "submitted compact caster geometry" in line:
            submitted = {key: int(count) for key, count in re.findall(r"\b(\w+)=(\d+)\b", line)}
    return {"acquired": acquired, "gpu_bound": bound, "submitted": submitted}


def draw_witness(text):
    frame, = re.findall(r"spawn capture receipt mesh_frame=(\d+)", text)
    draw, = [row for row in receipts(text, "RECORDS_MATERIAL_RECEIPT")
             if row["mesh_frame"] == int(frame)]
    assert draw["space"] == "courtyard" and draw["generic_schema_lookups"] == 0, draw
    assert [row["target"]["placement_slot"] for row in draw["bindings"]] == [
        {"placement": placement, "slot": slot} for placement in POSES for slot in QUADS
    ], draw
    first_bark, first_leaf, second_bark, second_leaf = draw["bindings"]
    for pair in ((first_bark, second_bark), (first_leaf, second_leaf)):
        assert pair[0]["mesh_handle"] == pair[1]["mesh_handle"], draw
    assert first_bark["mesh_handle"] != first_leaf["mesh_handle"], draw
    assert first_bark["alpha_mode"] == second_bark["alpha_mode"] == "Opaque", draw
    assert first_leaf["alpha_mode"] == second_leaf["alpha_mode"] == "Mask(0.5)", draw
    for key in ("material_handle", "base_color_texture", "texture_gpu_id", "texture_image_handle"):
        assert first_bark[key] and first_bark[key] == second_bark[key], (key, draw)
        assert first_leaf[key] and second_leaf[key] and first_leaf[key] != second_leaf[key], (key, draw)
    return draw


def capture(check, installation, form, phase, editor=False):
    name = f"{form}-{phase}-{'editor' if editor else 'game'}"
    print(f"Capture {name}", flush=True)
    args, directory, photo = screenshot_args(installation, name, editor, settle_ms=1400)
    log = check.run(name, args, window=True, logging=LOGGING)
    text = log.read_text(encoding="utf-8")
    assert "Vulkan" in text, log
    draw = draw_witness(text)
    asset_ids = {row["base_color_texture"] for row in draw["bindings"]}
    textures = {key: value for key, value in read_witness(directory / "textures.csv", "texture").items()
                if key in asset_ids}
    meshes = read_witness(directory / "meshes.csv", "mesh")
    assert len(meshes) == 2 and len(textures) == 3, (meshes, textures)
    assert all(v["reads"] == v["gpu_ready"] == 1 for v in meshes.values()), meshes
    assert all(v["gpu_ready"] and v["payload_bytes_read"] for v in [*meshes.values(), *textures.values()])
    return {
        "screenshot": photo.relative_to(check.out).as_posix(), "pixels": sample_pixels(photo),
        "draw": draw, "resources": startup_counters(text, "registered_resources"),
        "native_surfaces": surface_witness(text), "surface_products": surface_products(installation),
        "meshes": meshes, "textures": textures, "loose_mirrors": loose_mirrors(text),
        "casters": startup_counters(text, "compact_registered_casters"),
        "caster_runtime": scene_casters(text),
        "pages": [line for line in text.splitlines() if "packed placement startup sealed" in line],
    }


def capture_picks(check, installation, form):
    name = f"{form}-alt-pick"
    print(f"Pick {name}", flush=True)
    args, directory, _ = screenshot_args(installation, name, True, settle_ms=7000)
    log = check.out / (name + ".log")
    environment = dict(
        os.environ, WGPU_BACKEND="vulkan", NO_COLOR="1",
        RUST_LOG="info,wgpu_core=warn,wgpu_hal=error,mundus_viewer::editor::viewport_pick=debug,"
                 "mundus_viewer::render::viewport_depth=debug",
    )
    targets = [
        ("bark", pixel_for("obelisk", "bark", (0.5, 0.5)), "obelisk"),
        ("leaves", pixel_for("obelisk", "leaves", (0.3125, 0.5625)), "obelisk"),
        ("hole", pixel_for("obelisk", "leaves", (0.79, 0.61)), "courtyard-column-west"),
    ]
    desktop = Desktop()
    clicked = []
    with log.open("wb") as stream:
        process = subprocess.Popen([str(arg) for arg in args], cwd=check.out, env=environment,
                                   stdout=stream, stderr=subprocess.STDOUT)
        try:
            handle = wait_for_window(desktop, process, 90)
            desktop.place_on_primary(handle)
            desktop.focus(handle)
            deadline = time.monotonic() + 55
            while process.poll() is None and time.monotonic() < deadline:
                if "GPU ready courtyard view=main" in log.read_text(encoding="utf-8"):
                    break
                time.sleep(0.04)
            else:
                raise RuntimeError(f"Editor never reached courtyard view readiness: {log}")
            time.sleep(0.8)
            for surface, pixel, expected in targets:
                clicked.append({"surface": surface, "pixel": pixel, "expected": expected,
                                **desktop.click(handle, pixel)})
                time.sleep(0.45)
            assert process.wait(timeout=45) == 0, log
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
    submissions, resolutions = native_requests(log.read_text(encoding="utf-8"))
    observed = {tuple(pixel): resolutions[request] for request, (_, pixel, _) in submissions}
    for click in clicked:
        hit = observed[tuple(click["pixel"])]
        assert hit["outcome"] == "accepted" and hit["placement"] == click["expected"], hit
        assert hit["raw_tag"] == hit["placement_tag"] and hit["raw_tag"], hit
        assert hit["main_depth"] == hit["prepass_depth"] and hit["render_frame"], hit
        click["result"] = hit
    bark, leaves, hole = [click["result"] for click in clicked]
    assert bark["placement_tag"] == leaves["placement_tag"] != hole["placement_tag"], clicked
    assert hole["sampled_depth"] < min(bark["sampled_depth"], leaves["sampled_depth"]), clicked
    dump(directory / "physical-clicks.json", clicked)
    return clicked


def sample_distance(first, second, key):
    a, b = [capture["pixels"][key]["rgb"] for capture in (first, second)]
    return max(abs(x - y) for x, y in zip(a, b, strict=True))


def unchanged_pixels(first, second, exclude=()):
    for key in first["pixels"]:
        if key not in exclude:
            assert sample_distance(first, second, key) <= 3, (key, first["pixels"], second["pixels"])


def geometry_proof(capture):
    pages, = capture["pages"]
    backing = re.findall(r"(?:geometry_key|page_backing|locator_backing): \[(?:\d+, ){31}\d+\]", pages)
    assert len(backing) == 6, pages
    shadow = capture["caster_runtime"]
    layouts = {row["layout"] for row in shadow["acquired"] if row["payload_bytes_read"]}
    assert layouts == {"Position", "PositionUv"}, shadow
    assert {row["layout"] for row in shadow["gpu_bound"]} == layouts, shadow
    assert shadow["submitted"]["opaque_draws"] and shadow["submitted"]["masked_draws"], shadow
    return {"pages": backing, "meshes": sorted(capture["meshes"]),
            "shadow_recipes": sorted({row["recipe"] for row in shadow["acquired"]})}


def verify(check, installation, form, files, overrides):
    base = hash_pack(installation / "Data/Game/Assets")
    work = check.out / form / "overlay-source"
    shutil.copytree(files, work)
    cold = capture(check, installation, form, "cold")
    baseline_editor = capture(check, installation, form, "baseline", editor=True)
    publish_override(check, installation, form, "reorder", overrides, PUBLIC_TREE, work)
    reordered = capture(check, installation, form, "reordered")
    reordered_editor = capture(check, installation, form, "reordered", editor=True)
    publish_override(check, installation, form, "rgb", overrides, PUBLIC_PAINT, work)
    rgb = capture(check, installation, form, "rgb")
    rgb_editor = capture(check, installation, form, "rgb", editor=True)
    picks = capture_picks(check, installation, form)
    warm = capture(check, installation, form, "warm")
    enable_package(installation, LINK)
    relink = capture(check, installation, form, "link")
    relink_editor = capture(check, installation, form, "link", editor=True)
    assert base == hash_pack(installation / "Data/Game/Assets")

    initial = geometry_proof(cold)
    assert cold["resources"]["model_geometry_built"] == 2, cold["resources"]
    assert cold["casters"]["built"] == 2, cold["casters"]
    assert cold["native_surfaces"]["status"] == "Built", cold["native_surfaces"]
    assert reordered["resources"]["model_metadata_built"] == 1, reordered["resources"]
    assert reordered["resources"]["image_mips_built"] == 0, reordered["resources"]
    for run in (baseline_editor, reordered, reordered_editor, rgb, rgb_editor, warm, relink, relink_editor):
        assert geometry_proof(run) == initial, run
        pages, = run["pages"]
        assert "canonical_scene_bytes: 0" in pages and "publication: Some(" not in pages, pages
        assert run["resources"]["model_geometry_built"] == run["casters"]["built"] == 0, run
        assert run["resources"]["model_geometry_reused"] == run["casters"]["reused"] == 2, run
        assert run["casters"]["source_bytes"] == run["casters"]["staged_bytes"] == 0, run
    for run in (reordered, rgb, warm):
        assert run["native_surfaces"]["status"] == "Private", run["native_surfaces"]
        assert run["surface_products"] == cold["surface_products"]
    assert rgb["resources"]["image_mips_built"] == 1, rgb["resources"]
    assert rgb["resources"]["source_decode_read_bytes"] == (overrides / PUBLIC_PAINT).stat().st_size
    assert warm["resources"]["image_mips_built"] == warm["resources"]["source_decode_read_bytes"] == 0
    assert warm["resources"]["packed_payloads_written"] == warm["resources"]["packed_bytes_written"] == 0
    assert relink["native_surfaces"]["status"] == "Built", relink["native_surfaces"]
    assert relink["resources"]["image_mips_built"] == 0, relink["resources"]
    assert relink["resources"]["packed_payloads_written"] == 0, relink["resources"]
    assert relink["surface_products"] != rgb["surface_products"]
    for editor in (baseline_editor, reordered_editor, rgb_editor, relink_editor):
        assert editor["native_surfaces"]["status"] == "Private", editor["native_surfaces"]
        assert editor["resources"]["image_mips_built"] == 0, editor["resources"]
    unchanged_pixels(cold, baseline_editor)
    unchanged_pixels(cold, reordered)
    unchanged_pixels(cold, reordered_editor)
    a, b = [cold["pixels"][f"{placement}/leaves"]["rgb"] for placement in POSES]
    assert max(abs(x - y) for x, y in zip(a, b, strict=True)) >= 40, cold["pixels"]
    for first, second in [(reordered, rgb), (rgb, relink)]:
        unchanged_pixels(first, second, exclude={"obelisk/leaves"})
        assert sample_distance(first, second, "obelisk/leaves") >= 40, (first["pixels"], second["pixels"])
    for first, second in [(rgb, warm), (rgb, rgb_editor), (relink, relink_editor)]:
        unchanged_pixels(first, second)
    return {
        "cold": cold, "baseline_editor": baseline_editor, "reordered": reordered,
        "reordered_editor": reordered_editor, "rgb": rgb, "rgb_editor": rgb_editor,
        "warm": warm, "relink": relink, "relink_editor": relink_editor, "picks": picks,
    }


def source_proof(stock, files, overrides):
    before = files / PUBLIC_PAINT
    after = overrides / PUBLIC_PAINT
    with Image.open(before) as a, Image.open(after) as b:
        assert a.size == b.size == (8, 8) and a.mode == b.mode == "RGBA"
        assert a.getchannel("A").tobytes() == b.getchannel("A").tobytes()
        differences = [(x, y) for y in range(8) for x in range(8)
                       if a.getpixel((x, y)) != b.getpixel((x, y))]
        assert differences == [EDIT_PIXEL], differences
        image = {"pixel": EDIT_PIXEL, "original": a.getpixel(EDIT_PIXEL), "edited": b.getpixel(EDIT_PIXEL),
                 "transparent_texels": a.getchannel("A").tobytes().count(0), "alpha_unchanged": True}
    image["source_sha256"] = {
        key: hashlib.sha256(path.read_bytes()).hexdigest()
        for key, path in (("original", before), ("edited", after))
    }
    trees = {}
    for key, path in (("original", stock / PRIVATE_TREE), ("reordered", overrides / PUBLIC_TREE)):
        data = path.read_bytes()
        json_bytes = struct.unpack_from("<I", data, 12)[0]
        glb = json.loads(data[20:20 + json_bytes])
        slots = [material["extras"]["mundus"]["slot"] for material in glb["materials"]]
        trees[key] = {"sha256": hashlib.sha256(data).hexdigest(), "material_slots": slots,
                      "primitive_slots": [slots[p["material"]] for p in glb["meshes"][0]["primitives"]]}
    assert trees["original"]["sha256"] != trees["reordered"]["sha256"]
    assert trees["original"]["material_slots"] == trees["original"]["primitive_slots"] == ["bark", "leaves"]
    assert trees["reordered"]["material_slots"] == trees["reordered"]["primitive_slots"] == ["leaves", "bark"]
    return {"images": image, "models": trees}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    parser.add_argument("--prepare-only", action="store_true")
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    check = Check(out, args.binaries.resolve())
    stock, files, overrides = generate_assets(out / "inputs")
    formats = ("loose", "packed") if args.format == "both" else (args.format,)
    proof = {}
    for form in formats:
        installation = install(check, form, stock, files)
        if not args.prepare_only:
            proof[form] = verify(check, installation, form, files, overrides)
    if len(proof) == 2:
        for phase in ("cold", "baseline_editor", "reordered", "reordered_editor", "rgb", "rgb_editor",
                      "warm", "relink", "relink_editor"):
            unchanged_pixels(proof["loose"][phase], proof["packed"][phase])
    proof["inputs"] = source_proof(stock, files, overrides)
    dump(out / "proof.json", proof)


if __name__ == "__main__":
    main()
