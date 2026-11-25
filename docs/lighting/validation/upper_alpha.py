"""Run or reduce the opt-in Coastal upper-tier alpha proof."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys


ARMS = ("A", "B", "A2")
SAMPLES = "app:" + ",".join(map(str, range(8, 1533, 12)))
PATH_ARGS = ("--config", "--capture-spawn-fixture", "--capture-spawn", "--hlod-cache")
MEASURES = (
    "fragment_shader_invocations", "unique_visible_marked_mask_pixels",
    "fragment_invocations_per_visible_mask_pixel",
)
PHYSICAL = "forest upper primary physical frame"
MODEL = "forest upper coalesced model binding"
NODE = r"\bnode=HlodNode \{ level: Cell(\d+), xz: \[(-?\d+), (-?\d+)\] \}"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def check_file(path, sha256):
    with path.open("rb") as source:
        assert hashlib.file_digest(source, "sha256").hexdigest() == sha256, f"changed file: {path}"


def value(args, flag):
    return args[args.index(flag) + 1]


def verify_inputs(baseline, pin):
    inputs = read(baseline / "inputs.json")
    comparison = read(baseline / "comparison.json")
    assert comparison["node"] == [inputs["width"], *inputs["cell"]]
    assert inputs["width"] in (512, 1024)
    for record, file in (("config", "viewer-config.json"), ("capture", "spawn-capture.json")):
        check_file(baseline / file, inputs[record]["sha256"])
    for mount in inputs["mounts"]:
        check_file(Path(mount["mount"]) / "active.idx", mount["sha256"])
    preflight = inputs["preflight"]
    check_file(Path(preflight["path"]), preflight["sha256"])
    for key in ("packet_catalog", "placement_catalog"):
        entry = inputs["cache"][key]
        check_file(Path(entry["path"]), entry["sha256"])
    for key in ("viewer", "dll"):
        check_file(Path(pin[key]["path"]), pin[key]["sha256"])
    viewer, dll = (Path(pin[key]["path"]) for key in ("viewer", "dll"))
    assert viewer.parent == dll.parent and dll.name.lower() == "nvngx_dlss.dll"
    assert all(re.fullmatch("[0-9a-f]{40}", pin[key]) for key in ("source", "tree"))
    root = Path.cwd().resolve()
    git = ["git", "-c", f"safe.directory={root.as_posix()}"]
    generated_tree = subprocess.check_output([*git, "rev-parse", f"{pin['source']}^{{tree}}"],
                                             text=True).strip()
    assert generated_tree == pin["tree"], "binary pin has a different source tree"
    transaction = subprocess.check_output(
        [*git, "show", f"{pin['source']}:crates/mundus-viewer/src/forest_view/upper/transaction.rs"],
        text=True,
    )
    assert all(
        field in transaction for field in ("main_camera_bits", "render_eye_bits")
    ), "release lacks exact upper-eye receipts"
    return inputs


def run(baseline, output, pin_path, samples, check_only):
    pin = read(pin_path)
    inputs = verify_inputs(baseline, pin)
    if check_only:
        print(f"Upper{inputs['width']} inputs and release {pin['source']} verified")
        return
    output.mkdir(parents=True)
    shutil.copyfile(pin_path, output / "binary.json")
    for name in ("inputs.json", "viewer-config.json", "spawn-capture.json"):
        shutil.copyfile(baseline / name, output / name)
    mounts = [arg for mount in inputs["mounts"] for arg in ("--pack", mount["mount"])]
    for arm in ARMS:
        stock = arm != "B"
        job = output / arm
        job.mkdir()
        cache = job / "cache"
        original_cache = Path(inputs["cache"]["source"])
        shutil.copytree(original_cache, cache)
        for key in ("packet_catalog", "placement_catalog"):
            record = inputs["cache"][key]
            check_file(cache / Path(record["path"]).relative_to(original_cache), record["sha256"])
        args = mounts + [
            "--config", str(output / "viewer-config.json"), "--hlod-cache", str(cache),
            "--capture-spawn", str(job / "capture.png"),
            "--capture-spawn-fixture", str(output / "spawn-capture.json"),
            "--capture-spawn-wait-terrain", "--capture-spawn-fixed-environment",
        ]
        environment = {
            "WGPU_BACKEND": "vulkan", "NO_COLOR": "1",
            "RUST_LOG": "info,mundus_viewer::forest_view::upper::models=debug,wgpu_core=warn,wgpu_hal=error",
            "MUNDUS_FOREST_MAIN_RECEIPTS": "1", "MUNDUS_FOREST_UPPER_DRAW": "1",
            "MUNDUS_FOREST_UPPER_MODELS": None,
            "MUNDUS_FOREST_UPPER_CONTROL": "1" if stock else None,
            "MUNDUS_NODE_PACKET_FIXTURE": None, "MUNDUS_MAIN_LOD_CENSUS_APP_FRAME": None,
            "MUNDUS_MAIN_LOD_ALPHA_STATS": None, "MUNDUS_MAIN_LOD_ALPHA_COVERAGE": None,
            "MUNDUS_ALPHA_MASK_SAMPLES": samples,
        }
        env = os.environ.copy()
        for key, value_ in environment.items():
            if value_ is None:
                env.pop(key, None)
            else:
                env[key] = value_
        write(job / "launch.json", {
            "source": pin["source"], "viewer": pin["viewer"]["path"],
            "args": args, "environment": environment,
        })
        print(f"Upper{inputs['width']} {arm}", flush=True)
        with (job / "viewer.stdout.log").open("wb") as stdout, \
             (job / "viewer.stderr.log").open("wb") as stderr:
            result = subprocess.run(
                [pin["viewer"]["path"], *args], env=env, stdout=stdout, stderr=stderr, check=False,
            )
        write(job / "exit.json", {"exit_code": result.returncode})
        assert result.returncode == 0 and (job / "capture.png").is_file(), f"failed arm: {job}"
    reduce(output)


def group(pattern, line):
    found = re.search(pattern, line)
    assert found is not None, (pattern, line)
    return found[1]


def number(name, line):
    return int(group(rf"\b{name}[:=]\s*(\d+)", line))


def array(name, line):
    return json.loads("[" + group(rf"\b{name}[:=]\s*\[([^\]]+)\]", line) + "]")


def flag(name, line):
    return group(rf"\b{name}=(true|false)", line) == "true"


def receipt(value_, kind, line, index_field):
    body = group(rf"\b{value_}=Some\({kind} \{{(.*?)\}}\)", line)
    return tuple(array(field, body) for field in ("draws", "instances", index_field))


def counts(expected, field):
    phases = expected["phases"]
    return [0, 0, phases["opaque"][field], phases["mask"][field], 0, 0]


def same_pose(a, b):
    return all(math.isclose(x, y, rel_tol=0, abs_tol=3e-6 if i < 12 else 0.003)
               for i, (x, y) in enumerate(zip(a, b, strict=True)))


def requested_frames(spec):
    assert spec.startswith("app:"), "expected app:FRAME,FRAME for held alpha samples"
    frames = sorted(map(int, spec[4:].split(",")))
    assert len(set(frames)) == len(frames) <= 128 and all(0 <= frame < 2**32 for frame in frames)
    return frames


def world_from_view(pose):
    x, y, z, w = pose["rotation"]
    return [
        1 - 2 * (y*y + z*z), 2 * (x*y + z*w), 2 * (x*z - y*w), 0,
        2 * (x*y - z*w), 1 - 2 * (x*x + z*z), 2 * (y*z + x*w), 0,
        2 * (x*z + y*w), 2 * (y*z - x*w), 1 - 2 * (x*x + y*y), 0,
        *pose["translation"], 1,
    ]


def qualified_samples(root, arm, fixture, viewport, requested):
    stock = arm != "B"
    assert read(root / "exit.json")["exit_code"] == 0
    log = (root / "viewer.stderr.log").read_text(encoding="utf-8-sig")
    log = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", log)
    assert not re.search(r"\bERROR\b|panicked at", log)
    for signal in ("backend: Vulkan,", "mode=DLAA render=3440x1440 output=3440x1440",
                   "spawn capture confirmed native DLAA GPU pass", "scripted_water_seconds=0"):
        assert signal in log, signal
    lines = log.splitlines()
    legs = {number("leg", line): number("frame", line)
            for line in lines if "spawn fixture motion leg" in line}
    target = [fixture["width"], *fixture["cell"]]
    selected = {}
    models = {}
    foreign = set()
    for line in lines:
        if PHYSICAL not in line and MODEL not in line:
            continue
        node = [int(part) for part in re.search(NODE, line).groups()]
        frame = number("app_frame", line)
        if node != target:
            if PHYSICAL in line and flag("applied_proxy", line):
                foreign.add(frame)
        elif MODEL in line:
            buffers = set(re.findall(r"BufferId\((\d+)\)", line))
            if buffers:
                models[frame] = buffers
        else:
            assert frame not in selected, f"duplicate scope receipt at app frame {frame}"
            selected[frame] = line
    proof = read(root / "main-alpha-mask-proof.json")
    assert proof["clock"] == "app_frame" and proof["pass"] == "primary early AlphaMask3dDeferred"
    assert [sample["request"] for sample in proof["samples"]] == requested
    expected = fixture["expected"]
    far_view = world_from_view(fixture["poses"]["far"])
    rows = []
    statuses = {}
    for sample in proof["samples"]:
        frame = sample["request"]
        line = selected.get(frame)
        if not legs[1] < frame < legs[2] or not line or frame in foreign:
            continue
        status = (sample["fragment_status"], sample["coverage_status"])
        if status != ("mapped", "mapped"):
            statuses[status] = statuses.get(status, 0) + 1
            continue
        if flag("applied_proxy", line) == stock:
            continue
        assert flag("selected_proxy", line) == flag("applied_proxy", line) and flag("control", line) == stock
        assert sample["app_frame"] == frame and sample["flight_row"] is None
        assert sample["main_camera"] == number("main_camera_bits", line)
        assert sample["render_eye"] == number("render_eye_bits", line)
        assert sample["viewport_pixels"] == viewport
        assert same_pose(sample["world_from_view"], far_view)

        cohort = sample["cohort"]
        assert cohort["whole_mask_phase"]
        assert cohort["mask_prepared_items"] == cohort["marked_mask_items"] > 0
        assert cohort["opaque_prepared_items"] == cohort["verified_opaque_items"]
        pixels = sample[MEASURES[1]]
        assert 0 < pixels <= viewport and sample[MEASURES[0]] > 0
        assert math.isclose(sample[MEASURES[2]], sample[MEASURES[0]] / pixels, rel_tol=1e-12)

        draws, instances, indices = receipt("source", "StaticMeshSourceReceipt", line, "index_references")
        if stock:
            required = counts(expected, "instances")
            if [instances[i] + instances[i + 2] for i in (2, 3)] != required[2:4]:
                continue
            assert all(draws[i] > counts(expected, "draws")[i] and indices[i] > 0
                       for i in (2, 3))
        else:
            assert draws == instances == indices == [0] * 6
            draws, instances, indices = receipt("receipt", "UpperReceipt", line, "indices")
            assert (draws, instances, indices) == tuple(
                counts(expected, key) for key in ("draws", "instances", "indices"))
            buffers = set(re.findall(r"BufferId\((\d+)\)", line))
            model_frame = max(candidate for candidate in models if candidate <= frame)
            assert buffers == models[model_frame] and len(buffers) == expected["bindings"]
            assert cohort["packet_mask_prepared_items"] >= draws[3]
        authority = array("authority", line)
        geometry = array("digest", line.split("geometry_manifest:", 1)[1])
        rows.append(sample | {"authority": authority, "geometry": geometry,
                              "scoped_draws": draws, "scoped_instances": instances,
                              "scoped_indices": indices})
    assert len(rows) >= 3, f"{arm}: fewer than three fully qualified far-hold samples ({statuses})"
    return rows


def reduce(output):
    fixture = read(output / "inputs.json")
    pin = read(output / "binary.json")
    config = read(output / "viewer-config.json")
    viewport = math.prod(config["window"]["resolution"])
    common = None
    reference = None
    acts = {}
    for arm in ARMS:
        job = output / arm
        launch = read(job / "launch.json")
        args, env = launch["args"], launch["environment"].copy()
        assert launch["source"] == pin["source"] and launch["viewer"] == pin["viewer"]["path"]
        assert env.pop("MUNDUS_FOREST_UPPER_CONTROL") == (None if arm == "B" else "1")
        assert env["MUNDUS_FOREST_UPPER_DRAW"] == "1" and env["WGPU_BACKEND"] == "vulkan"
        assert all(env[key] is None for key in ("MUNDUS_MAIN_LOD_ALPHA_STATS", "MUNDUS_MAIN_LOD_ALPHA_COVERAGE"))
        requested = requested_frames(env["MUNDUS_ALPHA_MASK_SAMPLES"])
        assert "--capture-spawn-wait-terrain" in args and "--capture-spawn-fixed-environment" in args
        assert [Path(args[i + 1]) for i, arg in enumerate(args) if arg == "--pack"] == [
            Path(mount["mount"]) for mount in fixture["mounts"]]
        launch_cut = (env, [arg for i, arg in enumerate(args) if i == 0 or args[i - 1] not in PATH_ARGS])
        if common is None:
            common = launch_cut
        assert common == launch_cut
        assert Path(value(args, "--config")) == output / "viewer-config.json"
        assert Path(value(args, "--capture-spawn-fixture")) == output / "spawn-capture.json"
        assert Path(value(args, "--capture-spawn")) == job / "capture.png"
        assert Path(value(args, "--hlod-cache")) == job / "cache"
        samples = qualified_samples(job, arm, fixture, viewport, requested)
        reference = reference or samples[0]
        for sample in samples:
            assert same_pose(sample["world_from_view"], reference["world_from_view"])
            assert all(math.isclose(a, b, rel_tol=0, abs_tol=1e-6)
                       for a, b in zip(sample["clip_from_view"], reference["clip_from_view"], strict=True))
            for key in ("authority", "geometry"):
                assert sample[key] == reference[key], f"changed {key} witness"
        acts[arm] = {
            "samples": samples,
            "scoped_mask_instances": {
                phase: sorted({sample["scoped_instances"][index] for sample in samples})
                for phase, index in (("deferred", 3), ("forward", 5))
            },
            "metrics": {
                key: {"min": min(values), "median": median(values), "max": max(values)}
                for key in MEASURES if (values := [sample[key] for sample in samples])
            },
        }

    def change(key, arm):
        a = acts[arm]["metrics"][key]["median"]
        b = acts["B"]["metrics"][key]["median"]
        return (b / a - 1) * 100

    path = output / "upper-alpha-comparison.json"
    write(path, {"node": [fixture["width"], *fixture["cell"]], "source": pin["source"],
                 "scope": "Entire primary early deferred masked phase at the signed far station",
                 "scoped_phase_order": ["opaque_prepass", "mask_prepass", "opaque_deferred",
                                        "mask_deferred", "opaque_forward", "mask_forward"],
                 "arms": acts, "median_change_percent": {
                     key: {"B_vs_A": change(key, "A"), "B_vs_A2": change(key, "A2")}
                     for key in MEASURES}})
    print(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    native = commands.add_parser("run")
    native.add_argument("baseline", type=Path, help="accepted upper-physical station run")
    native.add_argument("binary_pin", type=Path, help="signed release containing eye-bit receipts")
    native.add_argument("output", type=Path, help="fresh evidence directory")
    native.add_argument("--check-only", action="store_true")
    native.add_argument("--samples", default=SAMPLES)
    commands.add_parser("reduce").add_argument("output", type=Path)
    args = parser.parse_args()
    if args.command == "run":
        requested_frames(args.samples)
        run(args.baseline.resolve(), args.output.resolve(), args.binary_pin.resolve(), args.samples, args.check_only)
    else:
        reduce(args.output.resolve())


if __name__ == "__main__":
    try:
        main()
    except (AssertionError, OSError, ValueError) as error:
        sys.exit(str(error) or "alpha proof did not qualify")
