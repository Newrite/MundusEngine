"""Prepare and launch a matched Coastal alpha calibration without cooking it."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess

from verify_forest_scoped_alpha import compare


V2_INDEX = "67c2569a9d0cce3940e6ec92ac168227503a2ff78d2f76a6850b1492e941fe42"
V2_SCENE = "f45990e4bfa2f739b3e5154a17ab4015a119d55b34330ae7bf4268c92e711f06"
WORLD_INDEX = "world/portal-lab/index.json"
ARMS = ("context", "scout-stock", "scout-hlod", "A", "B", "A2")


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, value):
    with path.open("x", encoding="utf-8") as stream:
        json.dump(value, stream, indent=2)
        stream.write("\n")


def link(source, target):
    try:
        os.link(source, target)
    except OSError:
        shutil.copy2(source, target)


def camera_motion(source):
    spawn = source["spawn"]["pose"]["translation"]
    camera = source["camera"]
    transit_height = source["room_bounds"]["max"][1] - 100
    rotation = [-math.sqrt(0.5), 0, 0, math.sqrt(0.5)]
    positions = [
        (2000, [spawn[0], transit_height, spawn[2]]),
        (5000, [camera[0], transit_height, camera[2]]),
        (1600, camera),
        (8000, camera),
    ]
    return {
        "version": 1, "settle_ms": 1400, "hdr_pairs": [],
        "motion": [{"duration_ms": ms, "translation": position, "rotation": rotation}
                   for ms, position in positions],
    }


def prepare(v2, case, utility, config):
    v2, case, utility, config = (path.resolve() for path in (v2, case, utility, config))
    require(not (case / "case.json").exists(), "the calibration case already exists")
    require(not case.is_relative_to(v2) and not v2.is_relative_to(case),
            "case must be separate from the immutable authoring and full pack")
    require(sha(v2 / "pack/active.idx") == V2_INDEX, "the full v2 pack index changed")
    author = v2 / "authoring"
    require(sha(author / "world/coastal-highlands/scene.json") == V2_SCENE,
            "the exact v2 authored scene changed")
    cook = read(v2 / "cook-launch.json")
    cooker = v2 / "mundus-cook.exe"
    require(sha(cooker) == cook["cooker_sha256"], "v2 cooker differs from its recorded pin")
    case.mkdir(parents=True, exist_ok=True)
    source = case / "authoring"
    source_receipt = source / "forest-alpha-source.json"
    membership = source / "forest-alpha-membership.json"
    if not source_receipt.is_file():
        require(not source.exists(), "partial private source exists, use a fresh case")
        subprocess.run([utility, v2 / "pack", author, source, "66", "39"], check=True)
    prepared = read(source_receipt)
    require(prepared["leaf"] == [128, 66, 39]
            and prepared["mask_rows"] > 0 and prepared["opaque_rows"] > 0,
            "the native partition did not certify the planned footprint")
    scene = source / prepared["scene_key"]
    for subtree in ("assets", "lod-categories", "settings"):
        shutil.copytree(author / subtree, source / subtree, copy_function=link)
    index = source / WORLD_INDEX
    index.parent.mkdir(parents=True, exist_ok=True)
    link(author / WORLD_INDEX, index)
    source_receipt.rename(case / source_receipt.name)
    membership.rename(case / membership.name)
    camera = case / "capture.json"
    save(camera, camera_motion(prepared))
    viewer_config = read(config)
    require(viewer_config["static_mesh_batch_deferred"] is True
            and viewer_config["static_mesh_batch_spatial_lod"] is True,
            "calibration needs the ordinary direct deferred forest profile")
    profile = viewer_config.get("profiling", {})
    require(not any(profile.get(key) for key in ("gpu_frame_timing", "gpu_pass_rows", "tracy")),
            "alpha samples need their own run")
    private_config = case / "viewer-config.json"
    shutil.copy2(config, private_config)
    calibration_pack = case / "pack"
    pins = {"full_index_sha256": V2_INDEX, "original_scene_sha256": V2_SCENE,
            "private_scene_sha256": sha(scene), "config_sha256": sha(private_config),
            "camera_fixture_sha256": sha(camera)}
    manifest = {
        "full_pack": str(v2 / "pack"), "calibration_pack": str(calibration_pack),
        "config": private_config.name, "camera_fixture": camera.name,
        "footprint": prepared["leaf"], "pins": pins,
        "cook": [str(cooker), "--placement-pages", "--authoring-provenance",
                 str(source), str(calibration_pack)],
    }
    save(case / "case.json", manifest)
    return manifest


def run_directory(case, run):
    require(re.fullmatch(r"[A-Za-z0-9_-]+", run), "run name must use letters, digits, _ or -")
    return case.resolve() / "runs" / run


def launch(case, run, binary_pin, arm, frames, execute):
    case = case.resolve()
    fixture = read(case / "case.json")
    binary = read(binary_pin)
    viewer = Path(binary["viewer"]["path"])
    require(sha(viewer) == binary["viewer"]["sha256"], "viewer binary changed")
    if dll := binary.get("dll"):
        dll_path = Path(dll["path"])
        require(dll_path.parent == viewer.parent and sha(dll_path) == dll["sha256"], "viewer DLL changed")
    config = case / fixture["config"]
    camera = case / fixture["camera_fixture"]
    require(sha(config) == fixture["pins"]["config_sha256"]
            and sha(camera) == fixture["pins"]["camera_fixture_sha256"], "common capture input changed")
    measured = arm in {"A", "B", "A2"}
    require(bool(frames) == measured, "A, B, and A2 need the native app frames from their scouts")
    if measured:
        require(re.fullmatch(r"app:[0-9]+(?:,[0-9]+)*", frames), "expected app:FRAME,FRAME")
    pack = Path(fixture["full_pack"] if arm == "context" else fixture["calibration_pack"])
    if arm == "context":
        require(sha(pack / "active.idx") == fixture["pins"]["full_index_sha256"], "context pack changed")
    out = run_directory(case, run) / arm
    args = [str(viewer), "--pack", str(pack), "--config", str(config),
            "--hlod-cache", str(out / "hlod-cache"), "--capture-spawn", str(out / "capture.png"),
            "--capture-spawn-fixture", str(camera), "--capture-spawn-wait-terrain",
            "--capture-spawn-fixed-environment"]
    environment = {"WGPU_BACKEND": "vulkan", "NO_COLOR": "1",
                   "RUST_LOG": "info,wgpu_core=warn,wgpu_hal=error"}
    if arm != "context":
        environment.update(MUNDUS_FOREST_MAIN_RECEIPTS="1",
                           MUNDUS_FOREST_FOOTPRINT_CPU=":".join(map(str, fixture["footprint"])))
    if arm in {"A", "A2", "scout-stock"}:
        environment["MUNDUS_FOREST_FOOTPRINT_STOCK_ONLY"] = "main"
    if measured:
        environment.update(MUNDUS_ALPHA_MASK_FOOTPRINT="1", MUNDUS_ALPHA_MASK_SAMPLES=frames)
    receipt = {"binary": binary, "args": args, "environment": environment}
    if execute:
        pack_hash = sha(pack / "active.idx")
        receipt["pins"] = {
            "binary": binary["viewer"]["sha256"],
            "pack": pack_hash,
            "config": fixture["pins"]["config_sha256"],
            "camera_fixture": fixture["pins"]["camera_fixture_sha256"],
        }
        child_env = {k: v for k, v in os.environ.items()
                     if not k.startswith(("MUNDUS_FOREST_", "MUNDUS_ALPHA_MASK_", "MUNDUS_MAIN_LOD_"))
                     and k != "MUNDUS_NODE_PACKET_FIXTURE"}
        out.mkdir(parents=True, exist_ok=False)
        save(out / "launch.json", receipt)
        with (out / "viewer.stdout.log").open("xb") as stdout, (out / "viewer.stderr.log").open("xb") as stderr:
            result = subprocess.run(args, env=child_env | environment, stdout=stdout, stderr=stderr)
        save(out / "exit.json", {"exit_code": result.returncode})
        require(result.returncode == 0, f"viewer exited with code {result.returncode}")
    return receipt


def reduce(case, run):
    fixture = read(case.resolve() / "case.json")
    directory = run_directory(case, run)
    arms = {}
    for arm in ("A", "B", "A2"):
        out = directory / arm
        require(read(out / "exit.json")["exit_code"] == 0, f"{arm} did not complete")
        launch_receipt = read(out / "launch.json")
        pins = launch_receipt["pins"]
        require(pins["camera_fixture"] == fixture["pins"]["camera_fixture_sha256"],
                f"{arm} used a different camera fixture")
        arms[arm] = {
            "pins": pins,
            "probe": f"{arm}/main-alpha-mask-proof.json",
            "log": f"{arm}/viewer.stderr.log",
        }
    descriptor = {"pins": arms["A"]["pins"], "footprint": fixture["footprint"], "arms": arms}
    path = directory / "alpha-comparison-input.json"
    if path.exists():
        require(read(path) == descriptor, "saved comparison inputs differ")
    else:
        save(path, descriptor)
    return compare(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    prep = modes.add_parser("prepare")
    for argument in ("v2", "case", "utility", "config"):
        prep.add_argument(f"--{argument}", required=True, type=Path)
    app = modes.add_parser("launch")
    app.add_argument("--case", required=True, type=Path)
    app.add_argument("--binary-pin", required=True, type=Path)
    app.add_argument("--arm", required=True, choices=ARMS)
    app.add_argument("--frames")
    app.add_argument("--execute", action="store_true")
    reducer = modes.add_parser("reduce")
    reducer.add_argument("--case", required=True, type=Path)
    for mode in (app, reducer):
        mode.add_argument("--run", default="first")
    args = parser.parse_args()
    try:
        if args.mode == "prepare":
            result = prepare(args.v2, args.case, args.utility, args.config)
        elif args.mode == "launch":
            result = launch(args.case, args.run, args.binary_pin, args.arm, args.frames, args.execute)
        else:
            result = reduce(args.case, args.run)
    except (KeyError, OSError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
