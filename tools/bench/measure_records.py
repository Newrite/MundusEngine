"""Compare resident stores on byte-identical MREC profiles.

Reuse an installed Portal Lab and build the optional baseline probe against the
same native schemas. Inputs are generated once per run and shared by the probes.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess

from records_workload import PACKAGE_ID, ROOT, generate

EXAMPLE = Path("crates/mundus-game/examples/record_cost.rs")
METER = Path("tools/bench/heap_meter.rs")
PACKAGE_DIR = Path("Data/Mods/RecordsBenchmark")

EXE = ".exe" if os.name == "nt" else ""
PHASES = ("file_io_ns", "decode_ns", "resolve_validate_ns", "prepare_resident_ns")
LOOPS = ("repeated", "borrowed_scalar", "typed_weapons", "owned_weapons")


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def input_paths(root, additional):
    paths = [root / "Data/Core/Core.mrec", root / "Data/Game/Game.mrec"]
    if additional:
        paths.append(root / PACKAGE_DIR / "Records.mrec")
    return paths


def profile_inputs(install, root, additional):
    for folder in ("Data/Core", "Data/Game"):
        shutil.copytree(install / folder, root / folder, ignore=shutil.ignore_patterns("Assets"))
    profile = root / "Profiles/Default"
    profile.mkdir(parents=True)
    installed = json.loads((install / "Profiles/Default/Profile.json").read_text(encoding="utf-8"))
    selected = {"version": installed["version"], "world": installed["world"], "packages": ["Data/Core", "Data/Game"]}
    write(profile / "Profile.json", selected)
    if additional:
        tool = install / "Tools" / f"mundus-cook{EXE}"
        package = root / PACKAGE_DIR
        package.mkdir(parents=True)
        write(package / "Manifest.json", {
            "version": 2, "id": PACKAGE_ID, "release": 1, "records": "Records.mrec",
            "requires": {"mundus.base": 1},
        })
        source = Path("Projects/Benchmark.kdl")
        generate(root / source, additional)
        subprocess.run([tool, "records-compile", root, PACKAGE_DIR, source], check=True, cwd=root)
        selected["packages"].append(PACKAGE_DIR.as_posix())
        write(profile / "Profile.json", selected)
    return input_paths(root, additional)


def run_probe(probe, paths, assets, expected_records, count, cwd):
    args = [probe, "mundus.base:0x2", "--assets", assets, *paths]
    sample = json.loads(subprocess.check_output(args, cwd=cwd))
    assert sample["records"] == sample["distinct_keys"], sample
    if expected_records is not None:
        assert sample["records"] == expected_records, sample
    assert sample["distinct_weapon_keys"] == 1 + count, sample
    assert sample["request_payload_bytes"] == 0, sample
    for name in ("repeated", "borrowed_scalar"):
        loop = sample[name]
        assert loop["live_before"] == loop["live_after"] == loop["peak"], sample
        assert loop["allocation_calls"] == 0, sample
    return sample


def report(samples):
    median = statistics.median
    return {
        "median_ns": {key: median(s[key] for s in samples) for key in PHASES},
        "open_median_ns": median(s["open"]["elapsed_ns"] for s in samples),
        "open_median_live_bytes": median(s["open"]["live_after"] - s["open"]["live_before"]
                                         for s in samples),
        "open_median_peak_bytes": median(s["open"]["peak"] - s["open"]["live_before"]
                                         for s in samples),
        "open_median_additional_peak_bytes": median(s["open"]["peak"] - s["open"]["live_after"]
                                                    for s in samples),
        "per_lookup": {
            key: {
                "median_ns": median(s[key]["elapsed_ns"] / s["repeated_borrowed_reads"]
                                    for s in samples),
                "median_allocation_calls": median(s[key]["allocation_calls"] /
                                                  s["repeated_borrowed_reads"] for s in samples),
            }
            for key in LOOPS
        },
        "samples": samples,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("installation", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--probe", type=Path,
                        default=Path(f"target/release/examples/record_cost{EXE}"))
    parser.add_argument("--baseline-probe", type=Path,
                        help="compare another probe built against these native schemas")
    parser.add_argument("--inputs", type=Path, help="reuse the portal and synthetic inputs from a previous run")
    parser.add_argument("--additional", type=int, default=25000)
    parser.add_argument("--repeats", type=int, default=5)
    options = parser.parse_args()
    if options.repeats < 1:
        parser.error("--repeats must be positive")
    out = options.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    install = options.installation.resolve()
    assets = install / "Data/Game/Assets"
    probes = {"current": options.probe.resolve(strict=True)}
    if options.baseline_probe:
        probes["baseline"] = options.baseline_probe.resolve(strict=True)
    reports = {}
    portal_records = None
    for label, count in (("portal", 0), ("synthetic", options.additional)):
        if options.inputs:
            root = options.inputs.resolve(strict=True) / label
            paths = input_paths(root, count)
        else:
            paths = profile_inputs(install, out / label, count)
        hashes = [sha256(p) for p in paths]
        samples = {name: [] for name in probes}
        for i in range(options.repeats):
            order = list(probes) if i % 2 == 0 else list(reversed(probes))
            for name in order:
                expected_records = portal_records + count if portal_records is not None else None
                sample = run_probe(probes[name], paths, assets, expected_records, count, out)
                samples[name].append(sample)
                if label == "portal" and portal_records is None:
                    portal_records = sample["records"]
        assert [sha256(p) for p in paths] == hashes
        # Both views must visit the same data and produce equivalent scalar reads.
        checks = ("damage", "visual_base", "damage_total", "records",
                  "schemas", "inline_components", "references", "logical_body_bytes")
        first = samples["current"][0]
        for sample in (item for rows in samples.values() for item in rows):
            assert all(sample[key] == first[key] for key in checks), sample
        reports[label] = {
            "additional_weapons": count,
            "mrec_files": [{"path": str(p), "bytes": p.stat().st_size, "sha256": digest}
                           for p, digest in zip(paths, hashes, strict=True)],
            "revisions": {name: report(rows) for name, rows in samples.items()},
        }
    write(out / "measurements.json", {
        "probes": {name: {"path": str(path), "sha256": sha256(path)}
                   for name, path in probes.items()},
        "current_probe_source_sha256": sha256(ROOT / EXAMPLE),
        "heap_meter_source_sha256": sha256(ROOT / METER),
        "rustc_verbose": subprocess.check_output(["rustc", "-Vv"], cwd=ROOT, text=True).strip(),
        "host": {"platform": platform.platform(),
                 "cpu": os.environ.get("PROCESSOR_IDENTIFIER", platform.processor()),
                 "logical_cpus": os.cpu_count()},
        "allocator": "requested Rust System allocations in one single-threaded process",
        "open_boundary": "before reading both MREC files to after publication of a new RecordStore",
        "lookup_boundary": "100 000 shuffled-key reads including persistent key lookup; handle preparation excluded",
        "file_cache": "uncontrolled (probe order alternates within each workload)",
        "workloads": reports,
    })


if __name__ == "__main__":
    main()
