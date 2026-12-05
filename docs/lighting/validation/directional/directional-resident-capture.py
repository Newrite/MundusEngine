"""Prepare or run a pinned Continental directional-geometry arm from a matched held launch."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tools"))
from gpu_capture import CaptureError, VULKAN_CAPTURE_ENV, run_cli, run_gpu


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path, help="directory with held launch.json and config.json")
    parser.add_argument("arm", choices=("A", "B", "A2"))
    parser.add_argument("output", type=Path)
    parser.add_argument("--run-pin", type=Path, help="execute only when a verified binary.json is supplied")
    parser.add_argument("--five-degrees", action="store_true")
    parser.add_argument("--receiver-depth-m", type=float, nargs=2, metavar=("NEAR", "FAR"),
                        help="qualify bounded main C3 refinement, applied in B only")
    parser.add_argument("--receiver-fixture", type=Path,
                        help="authored eye, receiver and control for same-frame native depth/HDR")
    parser.add_argument("--max-groups", type=int, default=64)
    parser.add_argument("--max-added-index-references", type=int, default=1_000_000)
    parser.add_argument("--category-pack", type=Path, required=True,
                        help="published single-record pack of data/coastal-lod-categories")
    args = parser.parse_args()
    if args.receiver_fixture and not args.receiver_depth_m:
        parser.error("--receiver-fixture also requires --receiver-depth-m in every arm")
    if args.receiver_depth_m:
        near, far = args.receiver_depth_m
        if not (args.five_degrees and 0 < near < far and math.isfinite(far)):
            parser.error("--receiver-depth-m requires positive increasing depths and --five-degrees")
        if not (0 < args.max_groups <= 2**32 - 1 and 0 < args.max_added_index_references <= 2**64 - 1):
            parser.error("receiver caps need positive group and index budgets")
    baseline = args.baseline.resolve()
    previous = read(baseline / "launch.json")
    config = read(baseline / "config.json")
    category = args.category_pack.resolve()
    authored = (ROOT / "data/coastal-lod-categories/lod-categories/coastal-highlands.json").read_bytes()
    shards = list(category.glob("*.raw"))
    if len(shards) != 1 or shards[0].read_bytes() != authored:
        raise ValueError("The category pack must contain the current standalone authored record")
    category_index = (category / "active.idx").read_bytes()
    if b"lod-categories/coastal-highlands.json" not in category_index:
        raise ValueError("The pack index is missing the Coastal category VFS key")
    output = args.output.resolve()
    shadow = config["static_shadow_lod"]
    shadow.update(primary_c3_lod_before_queue=True, far_cascade_lods=True,
                  independent_resident_lods=bool(args.receiver_depth_m) or args.arm == "B")
    shadow.pop("near_receiver_refinement", None)
    if args.receiver_depth_m and args.arm == "B":
        shadow["near_receiver_refinement"] = {
            "receiver_depth_m": args.receiver_depth_m,
            "max_groups": args.max_groups,
            "max_added_index_references": args.max_added_index_references,
        }
    fixture = args.receiver_fixture.read_bytes() if args.receiver_fixture else None
    if fixture is not None:
        config["exterior_water"]["planar_mesh_lods"]["receipts"] = True
    argv = list(previous["args"])
    argv[argv.index("--config") + 1] = str(output / "config.json")
    argv[argv.index("--terrain-flight-route") + 1] = str(output / "route")
    at = argv.index("--config")
    argv[at:at] = ["--pack", str(category)]
    env = {key: value for key, value in previous["environment"].items() if value is not None}
    for key in ("MUNDUS_C3_MASK_D32", "MUNDUS_C3_MASK_D32_FIVE_DEGREES", "MUNDUS_C3_RECEIVER_FIXTURE"):
        env.pop(key, None)
    env.update(MUNDUS_C3_DEPTH_PROBE=str(output / "c3-depth.d32"),
               MUNDUS_C3_VALLEY_STILL_PNG=str(output / "settled.png"))
    if args.five_degrees:
        env.update(MUNDUS_C3_MASK_D32=str(output / "mask-depth"),
                   MUNDUS_C3_MASK_D32_FIVE_DEGREES="1")
    if argv[:1] != ["--headless"]:
        argv.insert(0, "--headless")
    settings = {key: env.get(key, os.environ.get(key, default))
                for key, default in VULKAN_CAPTURE_ENV.items()}
    env.update(settings)
    pin = read(args.run_pin) if args.run_pin else None
    if pin:
        for kind in ("viewer", "dll"):
            with Path(pin[kind]["path"]).open("rb") as stream:
                if hashlib.file_digest(stream, "sha256").hexdigest().lower() != pin[kind]["sha256"].lower():
                    raise ValueError(f"{kind} hash differs from supplied pin")
    output.mkdir(parents=True)
    if args.five_degrees:
        (output / "mask-depth").mkdir()
    fixture_sha = None
    if fixture is not None:
        path = output / "receiver-fixture.json"
        path.write_bytes(fixture)
        env["MUNDUS_C3_RECEIVER_FIXTURE"] = str(path)
        fixture_sha = hashlib.sha256(fixture).hexdigest()
    save(output / "config.json", config)
    save(output / "launch.json", dict(arm=args.arm, args=argv, environment=env, binary=pin,
                                      category_index_sha256=hashlib.sha256(category_index).hexdigest(),
                                      category_payload_sha256=hashlib.sha256(authored).hexdigest(),
                                      receiver_fixture_sha256=fixture_sha))
    if pin:
        inherited = {k: v for k, v in os.environ.items() if not k.startswith("MUNDUS_")}
        try:
            result = run_gpu([pin["viewer"]["path"], *argv], output / "viewer.stdout.log",
                             cwd=Path.cwd(), settings=settings, environment=inherited | env,
                             stderr_log=output / "viewer.stderr.log",
                             audit_path=output / "desktop-audit.json")
        except CaptureError as error:
            save(output / "exit.json", {"exit_code": error.exit_code})
            raise
        save(output / "exit.json", {"exit_code": result["exit"]})
        log = (output / "viewer.stderr.log").read_text(encoding="utf-8-sig")
        if "terrain flight completed" not in log:
            raise ValueError("Capture lacks a completed native Coastal route")


if __name__ == "__main__":
    run_cli(main)
