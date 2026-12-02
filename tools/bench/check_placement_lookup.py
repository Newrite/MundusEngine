"""Replay the accepted placement lookup probe against a candidate Viewer."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
import time

ROOT = Path(__file__).resolve().parents[2]
ACCEPTED = ROOT / "artifacts/placement-id-lookup-b025abf5"
SCENARIOS = ("stock", "modded", "withdrawn", "denied", "unindexed")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def receipts(data):
    parsed = []
    for line in data.decode("utf-8-sig").splitlines():
        if line.startswith("{"):
            row = json.loads(line)
            if all(key in row for key in ("world", "space", "id", "result")):
                parsed.append(row)
    return parsed


def checked_rows(rows):
    for row in rows:
        assert row["room_requests"] == 0 and not row["room_resident"], row
    return [{key: value for key, value in row.items() if key != "elapsed_us"} for row in rows]


def launch_options(launch, historical_root, output, unindexed_pack=None):
    raw = launch["argv"][1:]
    options = []
    for flag, value in zip(raw[::2], raw[1::2], strict=True):
        if flag == "--lookup-placement":
            target = value
        elif flag == "--hlod-cache":
            target = output / "placement-cache"
        elif flag == "--pack" and unindexed_pack is not None:
            target = unindexed_pack
        elif flag in {"--pack", "--config"}:
            target = relocate(Path(value), historical_root)
        else:
            raise ValueError(f"Unknown option in the accepted launch record: {flag}")
        options.extend([flag, str(target)])
    return options


def relocate(path, historical_root):
    if path.is_relative_to(historical_root):
        return ROOT / path.relative_to(historical_root)
    return path


def prepare(accepted, output, unindexed_pack):
    game = accepted / "game"
    launches = {name: read_json(game / f"{name}-launch.json") for name in SCENARIOS}
    historical_root = Path(launches["stock"]["argv"][0]).parents[2]
    historic_hashes = read_json(accepted / "sha256.json")
    input_path = accepted / "coastal/inputs.json"
    assert sha256(input_path) == historic_hashes["coastal/inputs.json"], input_path
    pins = {
        str(relocate(Path(path), historical_root)): expected
        for path, expected in read_json(input_path)["pack_index_sha256"].items()
    }
    scenarios = {}
    for name in SCENARIOS:
        launch_file = game / f"{name}-launch.json"
        expected_stdout = game / f"{name}.stdout"
        for historical_file in [launch_file, expected_stdout]:
            rel = historical_file.relative_to(accepted).as_posix()
            assert sha256(historical_file) == historic_hashes[rel], historical_file
        launch = launches[name]
        extra = unindexed_pack if name == "unindexed" else None
        options = launch_options(launch, historical_root, output, extra)
        files = {}
        for flag, value in zip(options[::2], options[1::2], strict=True):
            if flag == "--pack":
                digest = sha256(Path(value) / "active.idx")
                if value in pins:
                    assert digest == pins[value], f"Packed input changed at {value}"
                files[value] = digest
            elif flag == "--config":
                files[value] = sha256(Path(value))
        expected = checked_rows(receipts(expected_stdout.read_bytes()))
        queries = [
            value for flag, value in zip(options[::2], options[1::2], strict=True)
            if flag == "--lookup-placement"
        ]
        assert [f"{row['space']}/{row['id']}" for row in expected] == queries, name
        scenarios[name] = {
            "options": options,
            "returncode": launch["exit"],
            "accepted": str(expected_stdout),
            "accepted_sha256": sha256(expected_stdout),
            "expected": expected,
            "input_sha256": files,
        }
    return scenarios


def run(viewer, output, name, scenario, timeout):
    argv = [str(viewer), *scenario["options"]]
    started = time.monotonic()
    try:
        process = subprocess.run(argv, cwd=ROOT, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired as error:
        (output / f"{name}.stdout").write_bytes(error.stdout or b"")
        (output / f"{name}.stderr").write_bytes(error.stderr or b"")
        write_json(output / f"{name}-launch.json", {"argv": argv, "timeout_seconds": timeout})
        raise
    (output / f"{name}.stdout").write_bytes(process.stdout)
    (output / f"{name}.stderr").write_bytes(process.stderr)
    write_json(output / f"{name}-launch.json", {
        "argv": argv, "exit": process.returncode, "wall_seconds": time.monotonic() - started,
    })

    candidate = checked_rows(receipts(process.stdout))
    assert process.returncode == scenario["returncode"], (name, process.returncode)
    assert len(candidate) == len(scenario["expected"]), (name, len(candidate))
    for before, after in zip(scenario["expected"], candidate, strict=True):
        assert before == after, (name, before, after)

    results = [row["result"] for row in candidate]
    return {
        "queries": len(candidate),
        "status_counts": dict(Counter(result["status"] for result in results)),
        "authorities": sorted({result["authority"] for result in results if "authority" in result}),
        "resources_read": sum(result.get("resources_read", 0) for result in results),
        "checked_bytes": sum(result.get("read_bytes", 0) for result in results),
        "room_requests": 0,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, default=ROOT / "target/release/mundus-viewer.exe")
    parser.add_argument("--accepted", type=Path, default=ACCEPTED)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--unindexed-pack", type=Path)
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument("--check-inputs", action="store_true", help="Check pins without running Viewer.")
    args = parser.parse_args()
    output = args.output.resolve()
    unindexed = args.unindexed_pack.resolve() if args.unindexed_pack else None
    prepared = prepare(args.accepted.resolve(), output, unindexed)
    if args.check_inputs:
        print("Verified historical placement lookup inputs and receipts.")
        return

    viewer = args.viewer.resolve(strict=True)
    output.mkdir(parents=True, exist_ok=False)
    write_json(output / "inputs.json", {
        "viewer": str(viewer), "viewer_sha256": sha256(viewer), "accepted_cases": prepared,
    })
    summary = {
        name: run(viewer, output, name, scenario, args.timeout)
        for name, scenario in prepared.items()
    }
    assert summary["stock"]["authorities"] == summary["withdrawn"]["authorities"], summary
    assert summary["stock"]["authorities"] != summary["modded"]["authorities"], summary
    write_json(output / "checks.json", {
        "method": "Matched accepted probe fields, excluding uncontrolled elapsed times",
        "cases": summary,
        "queries": sum(row["queries"] for row in summary.values()),
        "checks_passed": True,
    })
    print(json.dumps(summary, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
