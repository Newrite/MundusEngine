"""Measure real and synthetic MREC profiles on identical release binaries.

Run after verify_records_slice.py prepare. Reuse an installed Portal Lab with
Core and Game descriptors. All modifications go into a fresh output directory.
"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import statistics
import subprocess

from records_workload import generate


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("installation", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--probe", type=Path, default=Path("target/release/examples/record_cost.exe"))
    parser.add_argument("--additional", type=int, default=25000)
    parser.add_argument("--repeats", type=int, default=5)
    options = parser.parse_args()
    if options.repeats < 1:
        parser.error("--repeats must be positive")
    out = options.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    probe = options.probe.resolve()
    install = options.installation.resolve()
    tool = install / "Tools/mundus-cook.exe"
    reports = {}
    for label, count in (("portal", 0), ("synthetic", options.additional)):
        root = out / label
        for folder in ("Data/Core", "Data/Game"):
            shutil.copytree(install / folder, root / folder, ignore=shutil.ignore_patterns("Assets"))
        profile = root / "Profiles/Default"
        profile.mkdir(parents=True)
        write(profile / "Profile.json", {"version": 1, "packages": ["Data/Core", "Data/Game"]})
        if count:
            legacy = root / "Projects/Prototype"
            generate(legacy, count)
            source = Path("Projects/Package.kdl")
            for cmd in ([tool, "records-import-v1", root, legacy / "records/package.json", source],
                        [tool, "records-compile", root, "Data/Game", source]):
                subprocess.run(cmd, check=True, cwd=out)
        paths = [root / "Data/Core/Core.mrec", root / "Data/Game/Game.mrec"]
        args = [probe, "mundus.base:0x2", "--assets", install / "Data/Game/Assets", *paths]
        samples = []
        for i in range(options.repeats):
            sample = json.loads(subprocess.check_output(args, cwd=out))
            assert sample["records"] == 6 + count and sample["request_payload_bytes"] == 0, sample
            assert sample["repeated"]["live_after"] == sample["repeated"]["live_before"]
            samples.append(sample)
        fields = ["file_io_ns", "decode_ns", "resolve_validate_ns", "prepare_resident_ns"]
        reports[label] = {
            "additional_weapons": count,
            "mrec_files": [{"name": p.name, "bytes": p.stat().st_size} for p in paths],
            "median_ns": {key: statistics.median(s[key] for s in samples) for key in fields},
            "samples": samples,
        }
    write(out / "measurements.json", {
        "probe_sha256": hashlib.sha256(probe.read_bytes()).hexdigest(),
        "allocator": "requested Rust System allocations in one single-threaded process",
        "file_cache": "uncontrolled", "workloads": reports,
    })


if __name__ == "__main__":
    main()
