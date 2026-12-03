"""Compare resident stores on byte-identical MREC profiles.

Run after verify_records_slice.py prepare. Reuse an installed Portal Lab with
Core and Game descriptors. With --baseline, build the previous store from an
archived revision using the same measurement loop. Input files are generated
once per run and shared by both executables.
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
import tarfile

from records_workload import ROOT, generate

BASELINE = "c2dbba289ec55126a672aa026bd3f5c7ca57cb5f"
EXAMPLE = Path("crates/mundus-game/examples/record_cost.rs")
METER = Path("tools/bench/heap_meter.rs")
ADAPTER_BEGIN = "// BEGIN STORE ADAPTER"
ADAPTER_END = "// END STORE ADAPTER"
OLD_ADAPTER = """
fn borrow_base_id<'a>(store: &'a RecordStore, key: &RecordKey) -> Option<&'a str> {
    store.value(key)?.get("legacyId")?.as_str()
}

fn borrowed_record<'a>(store: &'a RecordStore, key: &RecordKey) -> impl Sized + use<'a> {
    store.value(key).unwrap()
}

fn borrowed_damage(store: &RecordStore) -> impl Fn(&RecordKey) -> u16 + '_ {
    |key| store.value(key).unwrap()["damage"].as_u64().unwrap() as u16
}

fn owned_weapon(store: &RecordStore, key: &RecordKey) -> impl Sized + use<> {
    store.read(key, store.registry()).unwrap().unwrap()
}

fn resident_representation_stats(_store: &RecordStore) -> Value {
    Value::Null
}
"""

EXE = ".exe" if os.name == "nt" else ""
PHASES = ("file_io_ns", "decode_ns", "resolve_validate_ns", "prepare_resident_ns")
LOOPS = ("repeated", "borrowed_scalar", "typed_weapons", "owned_weapons")


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def baseline_probe(out):
    source = out / "baseline-source"
    source.mkdir()
    archive = out / "baseline.tar"
    subprocess.run(["git", "archive", "-o", archive, BASELINE], cwd=ROOT, check=True)
    with tarfile.open(archive) as tar:
        tar.extractall(source, filter="data")
    archive.unlink()
    start, rest = (ROOT / EXAMPLE).read_text(encoding="utf-8").split(ADAPTER_BEGIN, 1)
    _, end = rest.split(ADAPTER_END, 1)
    (source / EXAMPLE).write_text(
        start + ADAPTER_BEGIN + OLD_ADAPTER + ADAPTER_END + end, encoding="utf-8"
    )
    shutil.copyfile(ROOT / METER, source / METER)
    target = out / "baseline-target"
    cmd = ["cargo", "build", "--release", "--locked", "-j", "2",
           "--target-dir", target, "-p", "mundus-game", "--example", "record_cost"]
    with (out / "baseline-build.log").open("wb") as stream:
        subprocess.run(cmd, check=True, cwd=source, stdout=stream, stderr=subprocess.STDOUT)
    return target / "release" / "examples" / f"record_cost{EXE}"


def profile_inputs(install, root, additional):
    for folder in ("Data/Core", "Data/Game"):
        shutil.copytree(install / folder, root / folder, ignore=shutil.ignore_patterns("Assets"))
    profile = root / "Profiles/Default"
    profile.mkdir(parents=True)
    write(profile / "Profile.json", {"version": 1, "packages": ["Data/Core", "Data/Game"]})
    if additional:
        tool = install / "Tools" / f"mundus-cook{EXE}"
        legacy = root / "Projects/Prototype"
        generate(legacy, additional)
        source = Path("Projects/Package.kdl")
        for cmd in ([tool, "records-import-v1", root, legacy / "records/package.json", source],
                    [tool, "records-compile", root, "Data/Game", source]):
            subprocess.run(cmd, check=True, cwd=root)
    return [root / "Data/Core/Core.mrec", root / "Data/Game/Game.mrec"]


def run_probe(probe, paths, assets, count, cwd):
    args = [probe, "mundus.base:0x2", "--assets", assets, *paths]
    sample = json.loads(subprocess.check_output(args, cwd=cwd))
    assert sample["records"] == sample["distinct_keys"] == 6 + count, sample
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
    baseline = parser.add_mutually_exclusive_group()
    baseline.add_argument("--baseline", action="store_true", help=f"build {BASELINE[:8]}")
    baseline.add_argument("--baseline-probe", type=Path, help="reuse a probe built by --baseline")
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
    if options.baseline:
        probes["baseline"] = baseline_probe(out)
    elif options.baseline_probe:
        probes["baseline"] = options.baseline_probe.resolve(strict=True)
    reports = {}
    for label, count in (("portal", 0), ("synthetic", options.additional)):
        if options.inputs:
            root = options.inputs.resolve(strict=True) / label
            paths = [root / "Data/Core/Core.mrec", root / "Data/Game/Game.mrec"]
        else:
            paths = profile_inputs(install, out / label, count)
        hashes = [sha256(p) for p in paths]
        samples = {name: [] for name in probes}
        for i in range(options.repeats):
            order = list(probes) if i % 2 == 0 else list(reversed(probes))
            for name in order:
                samples[name].append(run_probe(probes[name], paths, assets, count, out))
        assert [sha256(p) for p in paths] == hashes
        # Both views must visit the same data and produce equivalent scalar reads.
        checks = ("damage", "visual_base", "legacy_id", "damage_total", "records",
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
        "baseline_revision": BASELINE if "baseline" in probes else None,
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
