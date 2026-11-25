"""Prepare or run one scoped Coastal C3 approximate shadow packet arm."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path, help="compatible held fixture directory containing launch.json")
    parser.add_argument("arm", choices=["A", "B", "A2", "R"])
    parser.add_argument("output", type=Path)
    parser.add_argument("--cache", type=Path, required=True, help="shared writable forest cache for this proof")
    parser.add_argument("--tier", choices=["128", "256"], default="256")
    parser.add_argument("--run-pin", type=Path, help="verified binary.json required for execution")
    args = parser.parse_args()
    output = args.output.resolve()
    launch = read(args.baseline / "launch.json")
    argv = list(launch["args"])
    get = lambda flag: argv.index(flag) + 1
    config = read(Path(argv[get("--config")]))
    fixture = read(Path(argv[get("--capture-spawn-fixture")]))
    shadow = config["static_shadow_lod"]
    shadow["primary_c3_lod_before_queue"] = True
    shadow["forest_shadow_packet"] = {
        "mesh_id": "valley-oak-trunk", "child_distance_m": 100.0, "min_sun_elevation_degrees": 6.0,
        "parent_distance_m": 250.0 if args.tier == "256" else 100000.0,
        "max_source_draws": 94, "max_rows": 470, "offer": args.arm in ("B", "R"),
        "revoke_after": 8 if args.arm == "R" else None,
    }
    config["profiling"].update(gpu_frame_timing=True, gpu_pass_rows=True, shadow_cascade_diagnostics=True)
    argv[get("--config")] = str(output / "config.json")
    argv[get("--hlod-cache")] = str(args.cache.resolve())
    argv[get("--capture-spawn")] = str(output / "capture.png")
    argv[get("--capture-spawn-fixture")] = str(output / "spawn-capture.json")
    for i, flag in enumerate(argv):
        if flag == "--pack" and not (Path(argv[i+1]) / "active.idx").is_file():
            raise ValueError(f"missing packed layer {argv[i+1]}")
    env = {k:v for k,v in launch["environment"].items() if v is not None}
    env["MUNDUS_C3_DEPTH_PROBE"] = str(output / "c3-depth.d32")
    env["RUST_LOG"] += ",bevy_pbr::render::light=debug"
    pin = read(args.run_pin) if args.run_pin else None
    if pin:
        for kind in ("viewer", "dll"):
            with Path(pin[kind]["path"]).open("rb") as stream:
                if hashlib.file_digest(stream, "sha256").hexdigest().lower() != pin[kind]["sha256"].lower():
                    raise ValueError(f"{kind} hash differs from the supplied pin")
    output.mkdir(parents=True)
    save(output / "config.json", config)
    save(output / "spawn-capture.json", fixture)
    save(output / "launch.json", dict(args=argv, environment=env, arm=args.arm, tier=args.tier, binary=pin))
    if pin:
        inherited = {k:v for k,v in os.environ.items() if not k.startswith("MUNDUS_")}
        with (output / "viewer.stdout.log").open("wb") as stdout, (output / "viewer.stderr.log").open("wb") as stderr:
            run = subprocess.run([pin["viewer"]["path"], *argv], env=inherited | env, stdout=stdout, stderr=stderr)
        save(output / "exit.json", {"exit_code": run.returncode})
        run.check_returncode()


if __name__ == "__main__":
    main()
