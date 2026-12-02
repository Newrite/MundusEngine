"""Exercise Records through the shipped cooker, packed reader, Editor and Game.

Run after a locked release build. Inputs and evidence are written under a fresh
output directory. Reuse that directory for the native step after the headless step.
"""
import argparse
import copy
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import time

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


def focused_samples(report):
    samples = report["focus"]
    assert samples and samples[-1][1] and any(active for _, active in samples), samples
    return {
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
    ]
    assert [binding["target"] for binding in capture[0]["bindings"]] == targets, capture
    sculpture, obelisk, control = capture[0]["bindings"]
    assert (sculpture["base"], obelisk["base"], control["base"]) == (
        "sculpture", "obelisk", "courtyard-portal-wall-west"), capture
    assert sculpture["entity"] != obelisk["entity"], capture
    assert sculpture["mesh_handle"] != obelisk["mesh_handle"], capture
    for field in ("material_handle", "texture_image_handle", "texture_gpu_id"):
        assert sculpture[field] and sculpture[field] == obelisk[field], (field, capture)
    assert control["material_handle"] and control["material_handle"] != sculpture["material_handle"]
    assert control["base_color_texture"] is None and control["texture_gpu_id"] is None, control
    assert_color(control["base_color_srgb"], [0.54, 0.66, 0.68, 1.0])

    changed = variant in {"mounted", "cooked"}
    color = [0.2, 0.7, 0.9, 1.0] if changed or variant == "edited" else [0.8, 0.6, 0.4, 1.0]
    texture = "solar" if changed else "mosaic"
    for binding in (sculpture, obelisk):
        assert_color(binding["base_color_srgb"], color)
        assert binding["base_color_texture"] == texture, binding

    weapons = receipts(text, "RECORDS_RECEIPT")
    if variant == "inline":
        assert weapons == [], (log, weapons)
    else:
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
        assert weapon["result"]["visual_base_slot"] >= 0, weapon
        assert weapon["catalog_bytes"] > 0 and weapon["result"]["payload_bytes_read"] > 0, weapon
        assert text.index("RECORDS_RECEIPT ") < text.index("stage=world_initialization"), log
    return {"focus": focused_samples(run), "capture": capture[0], "weapon": next(iter(weapons), None)}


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
    for name in ("inline", "base", "mounted", "cooked"):
        with Image.open(out / (name + ".png")) as image:
            assert image.size == (3440, 1440), (name, image.size)
            images[name] = image.convert("RGB")

    pairs = (("inline", "base"), ("mounted", "cooked"), ("base", "mounted"))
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
        matched = max(values["inline:base"], values["mounted:cooked"])
        assert values["base:mounted"] > max(2, 3 * matched), (target, values)
    wall = errors["control_wall"]
    assert wall["base:mounted"] <= max(2, 3 * wall["inline:base"],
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
        assert control["record"] is None and control["texture"] is None, control
        assert_color(control["color"], [0.54, 0.66, 0.68])
    expected_providers = ["mundus.editor"] if reopen else [
        "mundus.base", "mundus.editor", "mundus.base", "mundus.editor",
    ]
    for key in (MATERIAL, WEAPON):
        rows = [row for row in proof["records"] if row["key"] == key]
        assert [row["provider"] for row in rows] == expected_providers and all(
            row["source"] for row in rows), rows
    return proof


class Check:
    def __init__(self, out, binaries):
        self.out = out
        self.binaries = binaries
        self.cook = binaries / "mundus-cook.exe"
        self.viewer = binaries / "mundus-viewer.exe"
        self.probe = binaries / "examples/record_cost.exe"

    def run(self, name, args, *, window=False, success=True, open_weapon_card=False):
        args = list(map(str, args))
        log = self.out / (name + ".log")
        focus = []
        window_origin = None
        card_opened_at = None
        failure = None
        start = time.monotonic()
        with log.open("wb") as stream:
            env = dict(os.environ)
            if window:
                env.update(WGPU_BACKEND="vulkan", RUST_LOG="info,wgpu_core=warn,wgpu_hal=error", NO_COLOR="1")
            proc = subprocess.Popen(args, cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT)
            try:
                if window:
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
                            if (open_weapon_card and card_opened_at is None and focus[-1][1]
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
            "argv": args, "exit": proc.returncode, "seconds": time.monotonic() - start,
            "focus": focus, "window_origin": window_origin, "f10_seconds": card_opened_at,
            "render_environment": {key: env[key] for key in ("WGPU_BACKEND", "RUST_LOG", "NO_COLOR")} if window else {},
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
        self.out.mkdir(parents=True, exist_ok=False)
        original = self.out / "original-portal"
        shutil.copytree(SOURCE, original, ignore=shutil.ignore_patterns("records"))
        self.run("original-cook", [self.cook, original, self.out / "original-pack"])
        src = self.out / "source"
        shutil.copytree(SOURCE, src)
        index = read(src / WORLD)
        # One matched camera sees both mesh bases and the control wall.
        index["spawn"]["pose"]["translation"] = [0, 1.7, 11.6]
        dump(src / WORLD, index)
        control = self.out / "inline"
        shutil.copytree(src, control, ignore=shutil.ignore_patterns("records"))
        for base in index["base_objects"]:
            if base["id"] in {"sculpture", "obelisk"}:
                base.update(color=[0.8, 0.6, 0.4], base_color_texture="mosaic")
        dump(control / WORLD, index)
        self.run("inline-cook", [self.cook, control, self.out / "inline-pack"])
        self.run("base-cook", [self.cook, src, self.out / "base-pack"])

        a = read(MOD / "records/package.json")
        b = copy.deepcopy(a)
        b.update(id="newrite.mass", records=[copy.deepcopy(a["records"][-1])])
        b["records"][0]["value"].update(damage=10, massGrams=600)
        c = copy.deepcopy(b)
        c.update(id="newrite.compat", requires={"mundus.base": 1, a["id"]: 1, b["id"]: 1})
        c["records"][0]["value"]["damage"] = 12
        for label, doc in [("a", a), ("b", b), ("c", c)]:
            root = self.out / ("mod-" + label)
            dump(root / "records/package.json", doc)
            self.run(label + "-pack", [self.cook, "records-pack", root, self.out / (label + "-pack")])

        reuse = self.out / "incremental-pack"
        damage_doc = copy.deepcopy(b)
        damage_doc["records"][0]["value"].update(damage=37, massGrams=800)
        damage_source = self.out / "damage-only"
        dump(damage_source / "records/package.json", damage_doc)
        for label, args, expected in [
            ("first", [src, reuse], "Built"),
            ("damage-only", [src, reuse, damage_source], "Private"),
            ("shared-material", ["--records-overlay", self.out / "a-pack", src, reuse], "Built"),
            ("withdraw", [src, reuse], "Private"),
        ]:
            log = self.run("incremental-" + label, [self.cook, *args])
            report = log.read_text(encoding="utf-8")
            assert f"Native surface product {expected}, 1 texture inputs" in report, report
            if label != "first":
                assert "Scene products built=0 reused=2" in report, report
        withdrawn = read(self.run("withdrawn-weapon", [self.probe, WEAPON, reuse]))
        assert withdrawn["key"] == WEAPON and withdrawn["damage"] == 10, withdrawn

        measurements = []
        for label, order, damage, mass in [
            ("base", "", 10, 800), ("a", "a", 12, 800), ("ab", "ab", 10, 600),
            ("ba", "ba", 12, 800), ("compat", "abc", 12, 600)]:
            packs = [self.out / "base-pack", *(self.out / (p + "-pack") for p in order)]
            for rep in range(3):
                log = self.run(f"cost-{label}-{rep}", [self.probe, WEAPON, *packs])
                cost = read(log)
                assert (cost["key"], cost["damage"], cost["mass_grams"], cost["legacy_id"]) == (
                    WEAPON, damage, mass, "sculpture"), cost
                measurements.append({"arm": label, "repetition": rep, **cost})
        dump(self.out / "costs.json", measurements)
        self.run("invalid-dependency", [self.cook, "--records-overlay", self.out / "c-pack",
                                        src, self.out / "invalid-pack"], success=False)
        self.run("modded-cook", [self.cook, "--records-overlay", self.out / "a-pack",
                                 src, self.out / "modded-pack"])
        renamed = self.out / "renamed-source-directory"
        shutil.copytree(src, renamed)
        manifest = read(renamed / "records/package.json")
        manifest["records"].reverse()
        dump(renamed / "records/package.json", manifest)
        self.run("renamed-cook", [self.cook, renamed, self.out / "renamed-pack"])
        actual = read(self.run("renamed-read", [self.probe, WEAPON, self.out / "renamed-pack"]))
        assert actual["key"] == WEAPON and actual["damage"] == 10

    def native(self):
        window = ["--config", ROOT / "config/viewer.json", "--resolution", "3440x1440"]
        fixture = self.out / "capture.json"
        dump(fixture, {"version": 1, "settle_ms": 1300,
                       "material_placements": [{"placement": "sculpture-west"},
                                               {"placement": "obelisk"},
                                               {"primitive_base": "courtyard-portal-wall-west"}]})
        game = {}
        for name, pack, overlays in [
            ("inline", "inline-pack", []), ("base", "base-pack", []),
            ("mounted", "base-pack", ["a-pack"]), ("cooked", "modded-pack", [])]:
            args = [self.viewer, *window, "--pack", self.out / pack]
            if name != "inline":
                args.extend(["--lookup-weapon", WEAPON])
            for overlay in overlays:
                args.extend(["--records-overlay", self.out / overlay])
            png = self.out / (name + ".png")
            args.extend(["--capture-spawn", png, "--capture-spawn-fixture", fixture,
                         "--capture-spawn-fixed-environment"])
            if name != "inline":
                args.extend(["--records-cache", self.out / (name + "-surface-cache")])
            log = self.run(name + "-game", args, window=True)
            assert png.is_file() and png.stat().st_size > 0
            game[name] = game_witness(log, read(self.out / (name + "-game.json")), name)
        dump(self.out / "game-materials.json", game)
        dump(self.out / "game-frame-comparison.json", compare_native_frames(self.out))
        recipe = {
            "space": "courtyard", "placement": "sculpture-west", "material": MATERIAL,
            "edits": [{"key": MATERIAL, "field": "color", "before": [0.8, 0.6, 0.4], "value": [0.2, 0.7, 0.9]},
                      {"key": WEAPON, "field": "damage", "before": 10, "value": 20}],
            "observe_bases": ["sculpture", "obelisk", "courtyard-portal-wall-west"],
        }
        writable = self.out / "user"
        writable.mkdir(exist_ok=True)
        editor = {}
        for label, reopen in [("edit", False), ("reopen", True)]:
            route = self.out / label
            dump(route / "recipe.json", dict(recipe, reopen=reopen))
            self.run(label + "-editor", [self.viewer, *window, "--loose", self.out / "source",
                                         "--editor", writable, "--records-editor-proof", route], window=True)
            editor[label] = {
                "focus": focused_samples(read(self.out / (label + "-editor.json"))),
                "proof": check_editor_receipt(route, reopen),
            }
        edits = read(writable / "records/package.json")
        assert edits["id"] == "mundus.editor", edits
        assert {operation["key"]: operation["op"] for operation in edits["records"]} == {
            MATERIAL: "put", WEAPON: "put",
        } and len(edits["records"]) == 2, edits
        dump(self.out / "editor-acceptance.json", editor)
        self.run("editor-cook", [self.cook, self.out / "source", self.out / "edited-pack", writable])
        cost = read(self.run("editor-read", [self.probe, WEAPON, self.out / "edited-pack"]))
        assert cost["key"] == WEAPON and cost["damage"] == 20
        edited_args = [self.viewer, *window, "--pack", self.out / "edited-pack",
                       "--lookup-weapon", WEAPON, "--records-cache", self.out / "edited-surface-cache",
                       "--capture-spawn-fixed-environment"]
        closed_png = self.out / "edited-game-closed.png"
        closed_log = self.run("edited-game-closed", [*edited_args, "--capture-spawn", closed_png,
                              "--capture-spawn-fixture", fixture], window=True)
        game["edited_closed"] = game_witness(closed_log, read(self.out / "edited-game-closed.json"), "edited")
        edited_png = self.out / "edited-game.png"
        card_fixture = self.out / "card-capture.json"
        dump(card_fixture, dict(read(fixture), settle_ms=4500))
        edited_log = self.run("edited-game", [*edited_args, "--capture-spawn", edited_png,
                              "--capture-spawn-fixture", card_fixture], window=True, open_weapon_card=True)
        assert edited_png.stat().st_size > 0
        game["edited"] = game_witness(edited_log, read(self.out / "edited-game.json"), "edited")
        from PIL import Image, ImageChops
        with Image.open(closed_png) as closed, Image.open(edited_png) as opened:
            difference = ImageChops.difference(closed.convert("RGB"), opened.convert("RGB"))
            card_bounds = difference.getbbox()
            assert card_bounds, "F10 produced no visible change in the edited Game frame"
            opened.crop(card_bounds).save(self.out / "weapon-card.png")
        game["edited"]["card_bounds"] = card_bounds

        original_png = self.out / "original.png"
        original_log = self.run("original-game", [
            self.viewer, *window, "--pack", self.out / "original-pack",
            "--capture-spawn", original_png,
        ], window=True)
        original = original_log.read_text(encoding="utf-8", errors="replace")
        assert "Vulkan" in original and original_png.stat().st_size > 0, original_log
        frame, = re.findall(r"spawn capture receipt mesh_frame=(\d+)", original)
        assert not receipts(original, "RECORDS_MATERIAL_RECEIPT"), original_log
        assert not receipts(original, "RECORDS_RECEIPT"), original_log
        game["original"] = {
            "focus": focused_samples(read(self.out / "original-game.json")),
            "capture": {"mesh_frame": int(frame), "camera": "authored"},
            "weapon": None,
        }
        dump(self.out / "game-materials.json", game)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["prepare", "native"])
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    options = parser.parse_args()
    check = Check(options.output.resolve(), options.binaries.resolve())
    getattr(check, options.phase)()
