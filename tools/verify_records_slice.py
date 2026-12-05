"""Exercise Records through the shipped cooker, packed reader, Editor and Game.

Run after a locked release build. Inputs and evidence are written under a fresh
output directory. Run prepare, spatial and native in that order.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import time

from gpu_capture import VULKAN_CAPTURE_ENV, run_gpu, run_cli

ROOT = Path(__file__).resolve().parents[1]
WORLD = "world/portal-lab/index.json"
SOURCE = ROOT / "data/portal-lab"
MOD = ROOT / "data/portal-lab-records-mod"
WEAPON = "mundus.base:0x2"
MATERIAL = "mundus.base:0x1"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def dump(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def receipts(text, name):
    prefix = name + " "
    return [json.loads(line.split(prefix, 1)[1]) for line in text.splitlines()
            if line.startswith(prefix)]


def assert_color(actual, expected):
    assert len(actual) == len(expected) and all(
        math.isclose(value, target, rel_tol=0, abs_tol=0.00001)
        for value, target in zip(actual, expected)
    ), (actual, expected)


def render_evidence(report):
    if report["render_target"] == "image":
        desktop = report.get("desktop")
        if desktop is not None:
            assert desktop["samples"] and not desktop["windows"] and not desktop["foreground"], desktop
        return {"render_target": "image", "desktop": desktop}
    samples = report["focus"]
    assert samples and samples[-1][1] and any(active for _, active in samples), samples
    return {
        "render_target": "window",
        "samples": len(samples),
        "focused": sum(active for _, active in samples),
        "last_sample_seconds": samples[-1][0],
        "last_sample_focused": samples[-1][1],
    }


def game_witness(log, run, variant):
    text = log.read_text(encoding="utf-8", errors="replace")
    assert "Vulkan" in text, log
    saved_frames = re.findall(r"spawn capture receipt mesh_frame=(\d+)", text)
    assert len(saved_frames) == 1, (log, saved_frames)
    capture = [receipt for receipt in receipts(text, "RECORDS_MATERIAL_RECEIPT")
               if receipt["mesh_frame"] == int(saved_frames[0])]
    assert len(capture) == 1 and capture[0]["space"] == "courtyard", (log, capture)
    targets = [
        {"placement": "sculpture-west"},
        {"placement": "obelisk"},
        {"primitive_base": "courtyard-portal-wall-west"},
        {"primitive_base": "courtyard-floor"},
    ]
    assert [binding["target"] for binding in capture[0]["bindings"]] == targets, capture
    sculpture, obelisk, control, floor = capture[0]["bindings"]
    assert (sculpture["base"], obelisk["base"], control["base"], floor["base"]) == (
        "sculpture", "obelisk", "courtyard-portal-wall-west", "courtyard-floor"), capture
    assert sculpture["entity"] != obelisk["entity"], capture
    assert sculpture["mesh_handle"] != obelisk["mesh_handle"], capture
    for field in ("material_handle", "texture_image_handle", "texture_gpu_id"):
        assert sculpture[field] and sculpture[field] == obelisk[field], (field, capture)
    assert control["material_handle"] and control["material_handle"] != sculpture["material_handle"]
    assert control["base_color_texture"] is None and control["texture_gpu_id"] is None, control
    assert_color(control["base_color_srgb"], [0.54, 0.66, 0.68, 1.0])
    assert floor["mesh_handle"] and floor["material_handle"], floor
    assert floor["base_color_texture"] is None and floor["texture_gpu_id"] is None, floor
    assert_color(floor["base_color_srgb"], [0.26, 0.38, 0.45, 1.0])

    changed = variant in {"mounted", "cooked"}
    color = [0.2, 0.7, 0.9, 1.0] if changed or variant == "edited" else [0.8, 0.6, 0.4, 1.0]
    texture = "solar" if changed else "mosaic"
    for binding in (sculpture, obelisk):
        assert_color(binding["base_color_srgb"], color)
        assert binding["base_color_texture"] == texture, binding

    assert capture[0]["settled_frames_observed"] >= 3, capture
    assert capture[0]["generic_schema_lookups"] == 0, capture
    expected_alpha = "Mask(0.25)" if changed else "Opaque"
    assert all(row["alpha_mode"] == expected_alpha for row in (sculpture, obelisk)), capture
    assert control["alpha_mode"] == "Opaque", capture
    assert floor["alpha_mode"] == "Opaque", floor
    weapons = receipts(text, "RECORDS_RECEIPT")
    assert len(weapons) == 1, (log, weapons)
    weapon, = weapons
    provider, damage = {
        "base": ("mundus.base", 10),
        "mounted": ("newrite.weapons", 12),
        "cooked": ("newrite.weapons", 12),
        "edited": ("mundus.editor", 20),
    }[variant]
    assert (weapon["key"], weapon["origin"], weapon["provider"], weapon["release"]) == (
        WEAPON, "mundus.base", provider, 1), weapon
    assert weapon["stage"] == "effective_content" and weapon["room_admitted"] is False, weapon
    assert (weapon["result"]["status"], weapon["result"]["damage"],
            weapon["result"]["mass_grams"], weapon["result"]["visual_base"]) == (
                "found", damage, 800, "mundus.base:0x10"), weapon
    assert weapon["catalog_bytes"] > 0 and weapon["result"]["payload_bytes_read"] == 0, weapon
    assert text.index("RECORDS_RECEIPT ") < text.index("stage=world_initialization"), log
    return {"render": render_evidence(run), "capture": capture[0], "weapon": weapon}


def compare_native_frames(out):
    from PIL import Image, ImageChops, ImageStat

    # Screen regions for the matched Portal Lab fixture at [0, 1.7, 11.6].
    # The wall region is disjoint from both meshes and the portal aperture.
    regions = {
        "sculpture": (1190, 725, 1394, 1025),
        "obelisk": (580, 1000, 815, 1400),
        "control_wall": (335, 430, 700, 765),
    }
    images = {}
    for name in ("baseline-repeat", "base", "mounted", "cooked"):
        with Image.open(out / (name + ".png")) as image:
            assert image.size == (3440, 1440), (name, image.size)
            images[name] = image.convert("RGB")

    pairs = (("baseline-repeat", "base"), ("mounted", "cooked"), ("base", "mounted"))
    evidence = out / "frame-crops"
    evidence.mkdir()
    errors = {}
    for target, box in regions.items():
        crops = {name: image.crop(box) for name, image in images.items()}
        for name, crop in crops.items():
            crop.save(evidence / f"{target}-{name}.png")
        errors[target] = {
            f"{left}:{right}": sum(ImageStat.Stat(ImageChops.difference(
                crops[left], crops[right])).mean) / 3 for left, right in pairs
        }
    for target in ("sculpture", "obelisk"):
        values = errors[target]
        matched = max(values["baseline-repeat:base"], values["mounted:cooked"])
        assert values["base:mounted"] > max(2, 3 * matched), (target, values)
    wall = errors["control_wall"]
    assert wall["base:mounted"] <= max(2, 3 * wall["baseline-repeat:base"],
                                       3 * wall["mounted:cooked"]), wall
    return {"regions": regions, "mean_absolute_rgb_error_0_to_255": errors}


def check_editor_receipt(directory, reopen):
    proof = read(directory / "proof.json")
    assert proof["error"] is None, proof
    expected = ["reopened"] if reopen else ["baseline", "preview", "undo", "redo"]
    assert [frame["caption"] for frame in proof["frames"]] == expected, proof
    for frame in proof["frames"]:
        caption = frame["caption"]
        assert (directory / (caption + ".png")).stat().st_size > 0, frame
        bindings = {binding["base"]: binding for binding in frame["native"]}
        for base in ["sculpture", "obelisk"]:
            surface = bindings[base]
            assert (surface["record"], surface["texture"]) == (MATERIAL, "mosaic"), surface
            assert_color(surface["color"], [0.8, 0.6, 0.4] if caption in {
                "baseline", "undo"} else [0.2, 0.7, 0.9])
        control = bindings["courtyard-portal-wall-west"]
        assert control["record"] and control["record"] != MATERIAL and control["texture"] is None, control
        assert_color(control["color"], [0.54, 0.66, 0.68])
        floor = bindings["courtyard-floor"]
        assert floor["record"] and floor["record"] not in (MATERIAL, control["record"])
        assert floor["texture"] is None, floor
        assert_color(floor["color"], [0.26, 0.38, 0.45])
        draws = {binding["base"]: binding for binding in frame["renderer_bindings"]}
        for base, expected in bindings.items():
            draw = draws[base]
            assert draw["material_handle"] and draw["mesh_handle"], draw
            assert_color(draw["base_color_srgb"], [*expected["color"], 1.0])
            assert draw["base_color_texture"] == expected["texture"], draw
            if expected["texture"] is not None:
                assert draw["texture_gpu_id"], draw
    expected_providers = ["mundus.editor"] if reopen else [
        "mundus.base", "mundus.editor", "mundus.base", "mundus.editor",
    ]
    for key in (MATERIAL, WEAPON):
        rows = [row for row in proof["records"] if row["key"] == key]
        assert [row["provider"] for row in rows] == expected_providers and all(
            row["source"] for row in rows), rows
    return proof


def check_object_picks(out, viewer, cooker):
    from capture_editor_picking import capture, project_ray
    from verify_editor_picking import match_pixel_requests, mesh_hit_depths

    def prepare(destination, _cooker):
        shutil.copytree(SOURCE, destination)
        world = read(destination / WORLD)
        camera = world["spawn"]["pose"]
        geometry = next(mesh for mesh in world["meshes"] if mesh["id"] == "sculpture")
        space = next(space for space in world["spaces"] if space["id"] == world["spawn"]["space"])
        placements = {row["id"]: row for row in read(destination / space["scene"])["placements"]}
        cases = []
        for key in ("sculpture-west", "sculpture-east"):
            pose = placements[key]["pose"]
            x, y, z = (p - c for p, c in zip(pose["translation"], camera["translation"], strict=True))
            center = project_ray(x / -z, y / -z)
            for dx, dy in [(0, 0), (12, 0), (-12, 0), (0, 20), (0, -20)]:
                pixel = [center[0] + dx, center[1] + dy]
                hits = mesh_hit_depths(destination, geometry, pose, camera, pixel)
                if hits:
                    cases.append({"case": key, "expected": key, "pixel": pixel, "depths": hits})
                    break
            else:
                raise ValueError(f"No projected mesh witness for {key}")
        return cases

    directory = out / "object-picks"
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    options = argparse.Namespace(mode="portal", output=directory, config=ROOT / "config/viewer.json",
                                 source=None, exe=viewer, cooker=cooker, pack=None, cache=None, presentmon=None,
                                 revision=revision, settle=8.0, repeat=1, pause=1.0, deadline=90)
    capture(options, prepare=prepare)
    run = read(directory / "run.json")
    log = (directory / "viewer.log").read_text(encoding="utf-8", errors="replace")
    picked = match_pixel_requests(log, run["pixel_requests"])
    assert len(picked) == 2, picked
    for row in picked:
        assert row["outcome"] == "accepted" and row["placement"] == row["expected"], row
        assert row["main_depth"] == row["prepass_depth"] and row["main_depth"] is not None, row
        assert row["placement_tag"] and row["placement_tag"] == row["raw_tag"], row
        assert any(math.isclose(row["sampled_depth"], depth, rel_tol=0.00015)
                   for _, depth in row["depths"]), row
    dump(directory / "proof.json", picked)


class Check:
    def __init__(self, out, binaries):
        self.out = out
        self.binaries = binaries
        self.cook = binaries / "mundus-cook.exe"
        self.viewer = binaries / "mundus-viewer.exe"

    def run(self, name, args, *, gpu=False, success=True, open_weapon_card=False, cwd=None,
            logging=None):
        args = list(map(str, args))
        log = self.out / (name + ".log")
        settings = dict(VULKAN_CAPTURE_ENV)
        if logging:
            settings["RUST_LOG"] += "," + logging
        if gpu and not open_weapon_card:
            report = run_gpu(args, log, cwd=cwd or self.out, settings=settings, success=success)
            with Path(args[0]).open("rb") as stream:
                report["executable_sha256"] = hashlib.file_digest(stream, "sha256").hexdigest()
            dump(log.with_suffix(".json"), report)
            return log
        focus = []
        window_origin = None
        card_opened_at = None
        failure = None
        start = time.monotonic()
        with log.open("wb") as stream:
            env = dict(os.environ)
            if open_weapon_card:
                env.update(settings)
            proc = subprocess.Popen(args, cwd=cwd or self.out, env=env, stdout=stream,
                                    stderr=subprocess.STDOUT,
                                    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            try:
                if open_weapon_card:
                    from capture_editor_picking import Desktop
                    desktop = Desktop()
                    while proc.poll() is None and time.monotonic() - start < 180:
                        handle = desktop.primary(proc.pid)
                        if handle is not None:
                            if window_origin is None:
                                desktop.place_on_primary(handle)
                                window_origin = desktop.origin(handle)
                            active = desktop.user.GetForegroundWindow() == handle
                            if not active:
                                desktop.focus(handle)
                            focus.append([round(time.monotonic() - start, 3),
                                          desktop.user.GetForegroundWindow() == handle])
                            if (card_opened_at is None and focus[-1][1]
                                    and b"stage=gameplay" in log.read_bytes()):
                                desktop.user.keybd_event(0x79, 0, 0, 0)  # VK_F10
                                time.sleep(0.08)
                                desktop.user.keybd_event(0x79, 0, 2, 0)
                                card_opened_at = time.monotonic() - start
                        time.sleep(0.2)
                proc.wait(timeout=max(1, 180 - (time.monotonic() - start)))
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                failure = error
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
        dump(self.out / (name + ".json"), {
            "argv": args, "cwd": str(cwd or self.out), "exit": proc.returncode,
            "seconds": time.monotonic() - start,
            "focus": focus, "window_origin": window_origin, "f10_seconds": card_opened_at,
            "render_target": "window" if open_weapon_card else None,
            "input": "physical_f10" if open_weapon_card else "none",
            "render_environment": settings if open_weapon_card else {},
            "failure": str(failure) if failure else None,
            "executable_sha256": hashlib.sha256(Path(args[0]).read_bytes()).hexdigest(),
        })
        if failure is not None:
            raise RuntimeError(f"{name} failed: {log}") from failure
        if open_weapon_card and card_opened_at is None:
            raise RuntimeError(f"Game never became ready for the F10 card: {log}")
        if (proc.returncode == 0) != success:
            raise RuntimeError(f"{name} exited with {proc.returncode}: {log}")
        return log

    def prepare(self):
        from native_record_authoring import number_list

        self.out.mkdir(parents=True, exist_ok=False)
        src = self.out / "source"
        shutil.copytree(SOURCE, src)
        index = read(src / WORLD)
        assert index["version"] == 10 and "base_objects" not in index, index
        # Use the same camera for the authored-source and installed Records probes.
        original_pose = index["spawn"]["pose"]["translation"]
        capture_pose = [0, 1.7, 11.6]
        package = src / "records/package.kdl"
        document = package.read_text(encoding="utf-8")

        def start_translation(pose):
            return '\n'.join(['        struct "startPose" {', *number_list("translation", pose, 3)])

        previous = start_translation(original_pose)
        assert document.count(previous) == 1, package
        package.write_text(document.replace(previous, start_translation(capture_pose)), encoding="utf-8")
        index["spawn"]["pose"]["translation"] = capture_pose
        dump(src / WORLD, index)
        mod = self.out / "mod-source"
        shutil.copytree(MOD, mod)
        authored = mod / "records/package.kdl"
        source = authored.read_text(encoding="utf-8")
        opaque = 'field "mode" "opaque"'
        assert source.count(opaque) == 1
        authored.write_text(source.replace(opaque, 'field "mode" "mask"\n            field "cutoff" 0.25'), encoding="utf-8")
        root = self.out / "install"
        self.run("install", [self.cook, "records-install", root, src, mod])
        profile = root / "Profiles/Default/Profile.json"
        full = read(profile)
        assert (root / full["config"]).is_file()
        dump(root / "Profiles/Base/Profile.json",
             dict(full, packages=["Data/Core", "Data/Game"]))
        for folder in full["packages"]:
            self.run("verify-" + Path(folder).name, [self.cook, "records-verify", root, folder])
        export = Path("Projects/Game/AcceptanceExport.kdl")
        (root / export).parent.mkdir(parents=True, exist_ok=True)
        self.run("export-game", [self.cook, "records-export", root, "Data/Game", export])
        content = (root / export).read_text(encoding="utf-8")
        migrated = {row["id"]: row for row in index["record_bases"]}
        assert {k: migrated[k]["definition"] for k in ("sculpture", "obelisk")} == {
            "sculpture": "mundus.base:0x10", "obelisk": "mundus.base:0x11",
        }, migrated
        for base in ["sculpture", "obelisk", "courtyard-floor"]:
            key = migrated[base]["definition"]
            assert f'put "{key}" "mundus.native.base-object" version=4' in content
        for texture in ("mundus.base:0x20", "mundus.base:0x21"):
            assert f'put "{texture}" "mundus.native.texture" version=3' in content
        assert all(f'"{field}"' not in content for field in ("tierNumbers", "tierMaterials"))
        for block in re.findall(r'put "[^"]+" "mundus\.native\.base-object".*?(?=\n    put |\n})',
                                content, re.DOTALL):
            assert '"world"' not in block and '"legacyId"' not in block, block
        # A separate installation has neither authoring files nor KDL sidecars.
        packed = self.out / "packed-only"
        shutil.copytree(root, packed, ignore=shutil.ignore_patterns("*.kdl", "Projects", "Cache"))
        assert not list(packed.rglob("*.kdl"))
        captures = {"version": 1, "settle_ms": 1300,
                    "material_placements": [{"placement": "sculpture-west"},
                                            {"placement": "obelisk"},
                                            {"primitive_base": "courtyard-portal-wall-west"},
                                            {"primitive_base": "courtyard-floor"}]}
        for installation in (root, packed):
            dump(installation / "Logs/capture.json", captures)
            (installation / "Screenshots").mkdir(exist_ok=True)
        dump(self.out / "binaries.json", {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                                         for p in (root / "Game.exe", root / "Tools/mundus-cook.exe")})

    def spatial(self):
        from verify_records_object_spatial import verify

        verify(self)

    def native(self, interactive_f10=False):
        root = self.out / "install"
        packed = self.out / "packed-only"

        def capture(label, installation, profile, expected, card=False):
            file = Path("Screenshots") / (label + ".png")
            fixture = "Logs/capture.json"
            if card:
                fixture = "Logs/card.json"
                dump(installation / fixture, dict(read(installation / "Logs/capture.json"), settle_ms=4500))
            args = [installation / "Game.exe", "--profile", profile, "--resolution", "3440x1440",
                    "--lookup-weapon", WEAPON, "--capture-spawn", file,
                    "--capture-spawn-fixture", fixture, "--capture-spawn-fixed-environment"]
            log = self.run(label + "-game", args, gpu=True, open_weapon_card=card)
            shutil.copyfile(installation / file, self.out / (label + ".png"))
            return game_witness(log, read(self.out / (label + "-game.json")), expected)

        game = {}
        for label in ("base", "baseline-repeat"):
            game[label] = capture(label, root, "Base", "base")
        game["mounted"] = capture("mounted", packed, "Default", "mounted")
        self.run("recook", [self.cook, "records-cook", root, self.out / "source"])
        game["cooked"] = capture("cooked", root, "Default", "cooked")
        dump(self.out / "game-frame-comparison.json", compare_native_frames(self.out))
        recipe = {
            "space": "courtyard", "placement": "sculpture-west", "material": MATERIAL,
            "edits": [{"key": MATERIAL, "field": "color", "before": [0.8, 0.6, 0.4], "value": [0.2, 0.7, 0.9]},
                      {"key": WEAPON, "field": "damage", "before": 10, "value": 20}],
            "observe_bases": ["sculpture", "obelisk", "courtyard-portal-wall-west", "courtyard-floor"],
        }
        editor = {}
        assert not list(packed.rglob("*.kdl")) and not (packed / "Projects").exists()
        for label, reopen in [("edit", False), ("reopen", True)]:
            route = Path("Logs") / label
            dump(packed / route / "recipe.json", dict(recipe, reopen=reopen))
            self.run(label + "-editor", [packed / "Game.exe", "--profile", "Base",
                     "--resolution", "3440x1440", "--editor", "Data/Mods/Editor",
                     "--records-editor-proof", route], gpu=True)
            editor[label] = {
                "render": render_evidence(read(self.out / (label + "-editor.json"))),
                "proof": check_editor_receipt(packed / route, reopen),
            }
        dump(self.out / "editor-acceptance.json", editor)
        shutil.copytree(packed / "Data/Mods/Editor", root / "Data/Mods/Editor")
        base = read(root / "Profiles/Base/Profile.json")
        dump(root / "Profiles/Default/Profile.json", dict(base, packages=[*base["packages"], "Data/Mods/Editor"]))
        self.run("editor-cook", [self.cook, "records-cook", root, self.out / "source", "Data/Mods/Editor"])
        game["edited"] = capture("edited", root, "Default", "edited", card=interactive_f10)
        dump(self.out / "game-materials.json", game)
        check_object_picks(self.out, self.viewer, self.cook)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["prepare", "spatial", "native"])
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--interactive-f10", action="store_true", help="use a foreground Game window and send physical F10 for the edited capture")
    options = parser.parse_args()
    if options.interactive_f10 and options.phase != "native":
        parser.error("--interactive-f10 requires the native phase")
    check = Check(options.output.resolve(), options.binaries.resolve())
    if options.phase == "native":
        check.native(interactive_f10=options.interactive_f10)
    else:
        getattr(check, options.phase)()


if __name__ == "__main__":
    run_cli(main)
