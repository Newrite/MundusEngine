"""Prepare or run one native Coastal validation arm with a separately pinned viewer."""
import argparse
import collections
import hashlib
import json
import os
from pathlib import Path
import subprocess


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, body):
    path.write_text(json.dumps(body, indent=2) + "\n", encoding="utf-8")


def verify_roster(path, record):
    frame, _, rows = read(path)
    expected = {g["stock_key"]: g["instances"] for g in record["groups"]}
    actual = collections.Counter()
    for row in rows:
        if row["key"] in expected:
            if row["kind"] != "rigid" or row["mask"] or row["instances"] != expected[row["key"]]:
                raise ValueError("Changed physical opaque member")
            actual[row["key"]] += 1
    if frame != record["frame"] or actual != collections.Counter(expected.keys()):
        raise ValueError("Reference stock C3 roster differs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recovery", type=Path, help="shared artifacts/lighting/recovery directory")
    parser.add_argument("arm", choices=["stock", "warm-stock", "replace", "revoke", "stock-partition"])
    parser.add_argument("output", type=Path, help="new output directory")
    parser.add_argument("--run-pin", type=Path, help="execute using the verified release binary.json")
    parser.add_argument("--quiet", action="store_true", help="omit standing depth/roster probes")
    parser.add_argument("--revoke-after", type=int, default=64, help="admitted current-tier frames")
    parser.add_argument("--cohort-partition", action="store_true",
                        help="capture current stock cohort/residual or the queue-committed seed on the held primary C3")
    args = parser.parse_args()
    if args.cohort_partition and (args.quiet or args.arm not in ("stock", "replace")):
        parser.error("--cohort-partition requires an optical stock or replace arm")
    root = args.recovery.resolve()
    out = args.output.resolve()
    record = read(Path(__file__).with_name("west-oak.json"))
    reference = root / record["capture"]
    verify_roster(reference / "settled.casters.json", record)
    cells = sorted({(*g["cell"], g["shard"]) for g in record["groups"]})
    archive = root / "rev2-c3-optics-922d295/opaque-writer-scout-29-6/native-01"
    environment = dict(WGPU_BACKEND="vulkan", NO_COLOR="1", RUST_LOG="info,wgpu_core=warn,wgpu_hal=error")
    if args.arm == "stock-partition":
        if args.quiet:
            parser.error("The physical stock partition needs depth readback")
        argv = read(archive / "args.json")
        config = read(archive / "viewer-config.json")
        environment.update(MUNDUS_C3_SNAP_DEPTH_PAIR=str(out / "depth"), MUNDUS_C3_SNAP_DEPTH_HOLD="1",
            MUNDUS_C3_SNAP_DEPTH_AFTER_SECONDS="16", MUNDUS_C3_SNAP_DEPTH_SOURCE="stock",
            MUNDUS_C3_SNAP_RESTORED_STOCK="1", MUNDUS_C3_PRE_DLAA_HDR=str(out / "depth/hdr"),
            MUNDUS_C3_PRE_DLAA_ROI="696,784,1512,864", MUNDUS_ROUTE_TRACY="0",
            MUNDUS_C3_SNAP_STOCK_PARTITION=";".join(",".join(map(str, c)) for c in cells))
    else:
        argv = read(reference / "launch.json")["args"]
        config = read(reference / "config.json")
        selected = config["static_shadow_lod"]["selected_opaque_c3"]
        del selected["page"], selected["ordered_pose_hash"]
        selected.update(pages=[{"cell": [x,y], "shard": s} for x,y,s in cells], mesh=record["mesh"],
                        effective_level=record["effective_level"], offer=args.arm in ("replace","revoke"),
                        skip_warmup=args.arm=="stock")
        if args.arm == "revoke":
            if args.revoke_after < 1:
                parser.error("Expected positive admitted frame count")
            selected["revoke_after"] = args.revoke_after
        environment["MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS"] = "24"
        if not args.quiet:
            environment.update(MUNDUS_C3_DEPTH_PROBE=str(out / "c3-depth.d32"),
                               MUNDUS_C3_VALLEY_STILL_PNG=str(out / "settled.png"))
    argv[argv.index("--config")+1] = str(out / "config.json")
    argv[argv.index("--terrain-flight-route")+1] = str(out / "route")
    pin = None
    if args.run_pin:
        pin = read(args.run_pin)
        for item in (pin["viewer"], pin["dll"]):
            with Path(item["path"]).open("rb") as stream:
                if hashlib.file_digest(stream, "sha256").hexdigest().lower() != item["sha256"].lower():
                    raise ValueError("Binary pin hash mismatch")
    out.mkdir(parents=True)
    if args.arm == "stock-partition":
        (out / "depth").mkdir()
    if args.cohort_partition:
        record_path = out / "cohort-record.json"
        save(record_path, record)
        environment["MUNDUS_C3_COHORT_PARTITION"] = str(record_path)
    save(out / "config.json", config)
    save(out / "launch.json", dict(arm=args.arm, args=argv, environment=environment, binary=pin))
    if pin:
        env = {k:v for k,v in os.environ.items() if not k.startswith(("MUNDUS_C3_", "MUNDUS_C2_", "MUNDUS_MIRROR_C3_", "MUNDUS_STATIC_SUN_"))}
        with (out/"viewer.stdout.log").open("wb") as stdout, (out/"viewer.stderr.log").open("wb") as stderr:
            result = subprocess.run([pin["viewer"]["path"],*argv], env=env | environment,
                                    stdout=stdout, stderr=stderr)
        save(out/"exit.json", {"exit_code":result.returncode})
        result.check_returncode()


if __name__ == "__main__":
    main()
