"""Exercise the S5 render sources in the installed, offscreen Portal Lab."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import struct
import time

import numpy as np
from PIL import Image

from gpu_capture import VULKAN_CAPTURE_ENV, run_gpu
from verify_editor_placement_edit import run_route
from verify_records_slice import Check


GAME_SIZE = (1050, 810)
EDITOR_SIZE = (1440, 880)
CONTROLS = [
    (525, 405), (842, 427), (838, 425), (845, 430), (825, 427),
    (525, 575), (530, 570), (520, 590),
    (20, 20), (1049, 0), (1050, 810),
]


def json_read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def dump(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def frame(path):
    [captured] = list(path.glob("frame-*/frame.json"))
    result = json_read(captured)
    camera = result["camera"]
    size = tuple(result["image_size"])
    assert camera["viewport_size"] == list(size), result
    assert camera["name"] == "MainEye", camera
    result["channels"] = {entry["mode"]: entry for entry in result["modes"]}
    common = ("schema_version", "request", "render_frame", "camera")
    result["data"] = {}
    for entry in result["modes"]:
        with Image.open(captured.parent / entry["image"]) as image:
            assert image.size == size, (entry, image.size)
            receipt = json.loads(image.info["MundusFrame"])
            assert all(receipt[key] == result[key] for key in common), receipt
            assert receipt["image_size"] == list(size)
            assert receipt["modes"] == [entry], receipt
            result["data"][entry["mode"]] = np.asarray(image.convert("RGBA"))
        if entry["availability"]["status"] == "ready":
            assert entry["source_render_frame"] == result["render_frame"], (entry, result["render_frame"])
        else:
            assert entry["source_render_frame"] is None, entry
        for control in entry["controls"]:
            if control["target_pixel"] is not None:
                assert control["target_pixel"] == [
                    a + b for a, b in zip(control["viewport_pixel"], camera["viewport_origin"])
                ], control
    if result["tile_image"]:
        with Image.open(captured.parent / result["tile_image"]) as image:
            tiles = np.asarray(image.convert("RGBA"))
            receipt = json.loads(image.info["MundusFrame"])
            assert all(receipt[key] == result[key] for key in common), receipt
            assert receipt["image_size"] == list(image.size)
            assert receipt["modes"] == result["modes"]
        for entry in result["modes"]:
            x, y = entry["tile_origin"]
            w, h = size
            assert np.array_equal(tiles[y:y+h, x:x+w], result["data"][entry["mode"]]), entry
            assert y > 0 and np.ptp(tiles[max(0, y - 18):y, x:x+w, :3]) > 50, entry
    return result


def control(capture, channel, pixel):
    return next(row for row in capture["channels"][channel]["controls"]
                if row["viewport_pixel"] == list(pixel))


def run_capture(installation, path, *extra, settings=None, success=True):
    full_command = [installation / "Game.exe", "--headless", "--profile", "Default", *map(str, extra)]
    receipt = run_gpu(full_command, path.with_suffix(".log"), cwd=installation, timeout=100,
                      settings=settings, success=success, clean_environment=True)
    receipt["sha256"] = sha(full_command[0])
    dump(path.with_suffix(".json"), receipt)
    if "desktop" in receipt:
        assert receipt["desktop"]["samples"] > 0, receipt
    return receipt


def read_ao(path):
    payload = path.read_bytes()
    magic, width, height, texel, render_frame, mesh_frame = struct.unpack_from("<8sIIIIQ", payload)
    assert magic == b"MUNDUSAO" and (width, height) == GAME_SIZE, (magic, width, height)
    assert texel in (2, 4)
    data = np.frombuffer(payload[32:], dtype=f"<f{texel}").astype(np.float32).reshape(height, width)
    return data, {"render_frame": render_frame, "mesh_frame": mesh_frame, "bytes_per_texel": texel}


def idle_capture(installation, output, label, fixture):
    screenshot = installation / "Screenshots" / f"{label}.png"
    run_capture(installation, output / label, "--resolution", "1050x810",
                "--capture-spawn", screenshot, "--capture-spawn-fixture", fixture,
                settings={"MUNDUS_CAPTURE_RENDER_GRAPH": "1"})
    prefix = "SPAWN_RENDER_GRAPH_RECEIPT "
    [receipt] = [json.loads(line[len(prefix):]) for line in
                 (output / f"{label}.log").read_text(encoding="utf-8").splitlines()
                 if line.startswith(prefix)]
    dump(output / f"{label}-graph.json", receipt)
    assert receipt["diagnostic_installed"] is False, receipt
    assert receipt["diagnostic_spans"] == 0, receipt
    assert receipt["placement_attachment"] is False, receipt
    for span in receipt["spans"]:
        assert "render_debug_readback" not in span["path"], span
    if receipt["observed"] == "recorder_inflight_limit":
        return None
    assert receipt["observed"] == "mapped", receipt
    assert receipt["omitted_spans"] == 0, receipt
    for path in ("main_opaque_pass_3d", "upscaling"):
        assert any(path in span["path"] and span["begin"] is not None
                   and span["end"] is not None and span["end"] > span["begin"]
                   for span in receipt["spans"]), (path, receipt)
    return receipt, screenshot


def idle_world_state(receipt, paths):
    return {
        "camera_schedules": paths.count("camera_schedule"),
        "shadow_spans": [path for path in paths if path.startswith("per_view_shadow_pass")],
        "opaque_queues": receipt["opaque_queues"],
    }


def compare_idle(installation, output, plain):
    game = installation / "Game.exe"
    feature = game.with_name("FeatureGame.exe")
    shutil.copyfile(game, feature)
    fixture = installation / "Screenshots" / "idle-spawn.json"
    # Keep the authored spawn and give ordinary view admission time to settle.
    dump(fixture, {"version": 1, "settle_ms": 250})
    try:
        for attempt in range(1, 5):
            pair = {}
            for kind, binary in (("feature", feature), ("plain", plain)):
                shutil.copyfile(binary, game)
                pair[kind] = idle_capture(installation, output, f"idle-{kind}-attempt-{attempt}",
                                          fixture)
            if any(capture is None for capture in pair.values()):
                continue
            feature_receipt, feature_screenshot = pair["feature"]
            plain_receipt, plain_screenshot = pair["plain"]
            feature_paths = sorted(span["path"] for span in feature_receipt["spans"])
            plain_paths = sorted(span["path"] for span in plain_receipt["spans"])
            feature_state = idle_world_state(feature_receipt, feature_paths)
            plain_state = idle_world_state(plain_receipt, plain_paths)
            if feature_state != plain_state:
                print(f"Idle attempt {attempt} captured different world states: "
                      f"feature={feature_state}, plain={plain_state}", flush=True)
                continue
            assert feature_paths == plain_paths, (feature_paths, plain_paths)
            with Image.open(feature_screenshot) as image:
                feature_pixels = np.asarray(image).astype(np.int16)
            with Image.open(plain_screenshot) as image:
                plain_pixels = np.asarray(image).astype(np.int16)
            difference = int(np.abs(feature_pixels - plain_pixels).max())
            assert difference == 0, difference
            break
        else:
            raise AssertionError("No matching idle submissions with mapped GPU timestamps "
                                 "after four attempts. See idle-*-attempt-* receipts.")
        run_capture(installation, output / "plain-feature-flag", "--render-debug",
                    installation / "Screenshots/feature-disabled", success=False)
        assert "built without the render-debug feature" in (
            output / "plain-feature-flag.log").read_text(encoding="utf-8")
    finally:
        shutil.copyfile(feature, game)
    return {"rgb_max_channel_difference": difference,
            "matched_attempt": attempt,
            "feature_render_frame": feature_receipt["render_frame"],
            "plain_render_frame": plain_receipt["render_frame"],
            "opaque_queues": feature_state["opaque_queues"],
            "span_count": len(feature_paths), "diagnostic_spans": 0}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--feature", type=Path, required=True)
    parser.add_argument("--plain", type=Path)
    parser.add_argument("--portal-tie-fixture", type=Path)
    parser.add_argument("--portal-foreground-fixture", type=Path)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True)
    installation = output / "install"
    shutil.copytree(args.fixture, installation, ignore=shutil.ignore_patterns(
        "Cache", "Screenshots", "Game.exe"))
    shutil.copyfile(args.feature, installation / "Game.exe")
    screens = installation / "Screenshots"
    screens.mkdir()
    basic_config = json_read(installation / "Profiles/Default/Viewer.json")
    with_ao = screens / "ao.json"
    enabled = {**basic_config, "lighting": {"ambient_occlusion": {
        "enabled": True, "quality": "low", "resolution": "full",
    }}}
    dump(with_ao, enabled)
    control_args = [item for x, y in CONTROLS for item in ("--render-debug-pixel", f"{x},{y}")]
    shared_args = ["--config", with_ao, "--render-debug-depth", "0,1", *control_args]
    run_capture(installation, output / "game", "--resolution", "1050x810",
                "--render-debug", screens / "game", *shared_args)
    game = frame(screens / "game")
    print("Game statuses:", {k: v["availability"] for k, v in game["channels"].items()}, flush=True)
    for pixel in CONTROLS:
        print(pixel, *(control(game, name, pixel) for name in ("depth", "id", "ao")), flush=True)
    if args.smoke:
        return
    run_capture(installation, output / "editor-cli", "--editor-browse", "--resolution", "1440x880",
                "--render-debug", screens / "editor-cli", *shared_args)
    editor = frame(screens / "editor-cli")
    assert game["camera"]["viewport_origin"] == [0, 0], game["camera"]
    assert editor["camera"]["viewport_origin"] == [0, 70], editor["camera"]
    assert editor["camera"]["target_size"] == list(EDITOR_SIZE), editor["camera"]
    assert game["camera"]["target_size"] == list(GAME_SIZE), game["camera"]
    for field in ("viewport_size", "world_from_view", "clip_from_view", "space"):
        assert game["camera"][field] == editor["camera"][field], field
    assert all(c["availability"]["status"] == "ready"
               for f in (game, editor) for c in f["channels"].values())
    control_pairs = {}
    for pixel in CONTROLS:
        left = control(game, "id", pixel)
        right = control(editor, "id", pixel)
        if left["placement_key"]:
            assert left["placement_key"] == right["placement_key"], (left, right)
            d1 = control(game, "depth", pixel)["sample"]
            d2 = control(editor, "depth", pixel)["sample"]
            assert d1["status"] == d2["status"] == "ready", (d1, d2)
            assert abs(d1["value"] - d2["value"]) < 0.0001, (d1, d2)
            assert np.array_equal(game["data"]["depth"][pixel[1], pixel[0]], [0, 0, 0, 255]), pixel
            control_pairs[left["placement_key"]] = {
                "pixel": pixel, "game_id": left["sample"]["value"], "editor_id": right["sample"]["value"],
                "depth_m": d1["value"], "depth_visualization": "ready black",
            }
    assert len(control_pairs) >= 2, control_pairs
    assert len({round(value["depth_m"], 2) for value in control_pairs.values()}) >= 2, control_pairs
    for host in ("game_id", "editor_id"):
        assert len({value[host] for value in control_pairs.values()}) == len(control_pairs), control_pairs
    assert control(game, "depth", (1050, 810))["sample"]["status"] == "uncovered"
    run_capture(installation, output / "development-runtime", "--resolution", "1050x810",
                "--render-debug-runtime", screens / "development-runtime", *shared_args)
    runtime = frame(screens / "development-runtime")
    assert runtime["camera"]["viewport_size"] == game["camera"]["viewport_size"]
    for entry in ("id", "depth"):
        assert runtime["channels"][entry]["controls"] == game["channels"][entry]["controls"], entry
    run_capture(installation, output / "ao-disabled", "--resolution", "1050x810",
                "--render-debug", screens / "ao-disabled", "--render-debug-modes", "ao")
    disabled = frame(screens / "ao-disabled")
    assert disabled["channels"]["ao"]["availability"]["status"] == "disabled"
    assert disabled["channels"]["ao"]["controls"][0]["sample"]["value"] is None

    legacy_ao = screens / "legacy.aob"
    run_capture(installation, output / "legacy-ao", "--resolution", "1050x810",
                "--config", with_ao, "--capture-spawn-ao", legacy_ao)
    visibility, legacy = read_ao(legacy_ao)
    depth = game["data"]["depth"]
    has_surface = (depth[:, :, 0] == depth[:, :, 1]) & (depth[:, :, 1] == depth[:, :, 2])
    rg = game["data"]["ao"][:, :, 0][has_surface] / 255.
    assert np.isfinite(visibility).all() and (visibility >= 0).all() and (visibility <= 1).all()
    assert np.ptp(rg) > .05 and np.ptp(visibility[has_surface]) > .05
    errors = abs(visibility[has_surface] - rg)
    correlation = np.corrcoef(visibility[has_surface], rg)[0, 1]
    assert errors.mean() < .025 and correlation > .80, (errors.mean(), correlation)
    legacy.update(mean_abs_error=float(errors.mean()), p95_abs_error=float(np.quantile(errors, .95)),
                  correlation=float(correlation), request_frame=game["render_frame"])

    def pause(phase):
        if phase == "waiting-for-tiles":
            time.sleep(.25)
            return
        if phase == "waiting-for-export":
            deadline = time.monotonic() + 10
            while not list((screens / "render-debug").glob("frame-*/frame.json")):
                if time.monotonic() >= deadline:
                    break
                time.sleep(.015)

    def click(name):
        return {"action": "click_record_widget", "group": "render_view", "id": name}

    ui_steps = [
        {"action": "queue_unrelated_render_shader"}, click("menu"), click("tiles"),
        {"action": "workbench_hover", "position": [263.0, 272.5]},
        {"action": "pause", "name": "waiting-for-tiles"},
        {"action": "capture", "name": "installed-tiles"},
        click("save"),
        {"action": "pause", "name": "waiting-for-export"},
        {"action": "workbench_hover", "position": [263.0, 677.5]},
        {"action": "capture", "name": "installed-tiles-ready"},
    ]
    screen, ui_log, _ = run_route(Check(output, args.feature.parent), installation, "editor-ui", ui_steps,
                                  ["--config", with_ao, "--resolution", "1440x880"], at_pause=pause)
    assert (screen / "installed-tiles-ready.png").is_file()
    assert any("unrelated_waiting=true" in line and "status=Ready" in line
               for line in ui_log.read_text(encoding="utf-8").splitlines()), ui_log
    ui_frame = frame(screens / "render-debug")
    assert ui_frame["camera"]["viewport_origin"] == [0, 70]
    assert len(ui_frame["modes"]) == 4
    assert ui_frame["channels"]["id"]["controls"][0]["placement_key"] == "mundus.base:0x4"
    assert all(mode["availability"]["status"] == "ready" for mode in ui_frame["modes"])

    final_comparison = {}
    for label, capture, resolution, flags in (
        ("game", game, "1050x810", []),
        ("editor-cli", editor, "1440x880", ["--editor-browse"]),
    ):
        reference = screens / f"{label}-legacy-final.png"
        run_capture(installation, output / f"{label}-legacy-final", *flags,
                    "--resolution", resolution, "--config", with_ao, "--capture-spawn", reference)
        x, y = capture["camera"]["viewport_origin"]
        width, height = capture["image_size"]
        with Image.open(reference) as image:
            pixels = np.asarray(image.convert("RGB"))[y:y+height, x:x+width]
        errors = abs(capture["data"]["final"][:, :, :3].astype(np.int16) - pixels.astype(np.int16))
        final_comparison[label] = int(errors.max())
        assert np.quantile(errors, .99) <= 1, (label, final_comparison)

    if args.portal_tie_fixture:
        portal = output / "portal-tie/install"
        shutil.copytree(args.portal_tie_fixture, portal,
                        ignore=shutil.ignore_patterns("Cache", "Screenshots", "Game.exe"))
        shutil.copyfile(args.feature, portal / "Game.exe")
        capture_dir = portal / "Screenshots/tie"
        run_capture(portal, output / "portal-tie", "--resolution", "1050x810",
                    "--render-debug", capture_dir, "--render-debug-modes", "final,depth,id",
                    "--render-debug-pixel", "525,405", "--render-debug-pixel", "584,401",
                    settings={"RUST_LOG": VULKAN_CAPTURE_ENV["RUST_LOG"]
                              + ",mundus_viewer::render::diagnostics::gpu=debug"})
        assert "GPU ready observatory view=portal" in (output / "portal-tie.log").read_text(encoding="utf-8")
        tie = frame(capture_dir)
        center = control(tie, "id", (525, 405))["sample"]
        assert center["status"] == "uncovered" and center["value"] > 0, center
        assert center["reason"] == "source placement and portal share depth inside the aperture", center
        assert abs(control(tie, "depth", (525, 405))["sample"]["value"] - 4.) < .001
        assert control(tie, "id", (584, 401))["sample"]["status"] == "uncovered"
    if args.portal_foreground_fixture:
        portal = output / "portal-foreground/install"
        shutil.copytree(args.portal_foreground_fixture, portal,
                        ignore=shutil.ignore_patterns("Cache", "Screenshots", "Game.exe"))
        shutil.copyfile(args.feature, portal / "Game.exe")
        capture_dir = portal / "Screenshots/foreground"
        run_capture(portal, output / "portal-foreground", "--resolution", "1050x810",
                    "--render-debug", capture_dir, "--render-debug-modes", "depth,id",
                    "--render-debug-pixel", "525,405")
        assert "GPU ready observatory view=portal" in (output / "portal-foreground.log").read_text(
            encoding="utf-8")
        foreground = frame(capture_dir)
        center = control(foreground, "id", (525, 405))["sample"]
        assert center["status"] == "ready" and center["value"] > 0, center
        assert abs(control(foreground, "depth", (525, 405))["sample"]["value"] - 3.8) < .001

    idle = compare_idle(installation, output, args.plain) if args.plain else None

    dump(output / "summary.json", {
        "feature_sha256": sha(args.feature), "plain_sha256": sha(args.plain) if args.plain else None,
        "controls": control_pairs, "legacy_ao": legacy, "editor_cli_frame": editor["render_frame"],
        "editor_ui_frame": ui_frame["render_frame"], "development_runtime_frame": runtime["render_frame"],
        "legacy_rgb_max_channel_difference": final_comparison,
        "inactive_render": idle,
    })


if __name__ == "__main__":
    main()
