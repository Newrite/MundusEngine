"""Generate a deterministic legacy package for matched migration/definition costs.

The six Portal Lab records are read from the first-slice revision. Each additional
weapon references the real sculpture definition. No placements or assets are copied.
"""
import argparse
import json
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[2]
BASE = "ae8bc03262676ce31aac4555e7f096cd44d0ef15"


def original(name):
    data = subprocess.check_output(
        ["git", "show", f"{BASE}:data/portal-lab/records/{name}"], cwd=ROOT
    )
    return json.loads(data)


def generate(directory, count):
    first = 0x22
    if not 0 <= count <= 2**32 - first - 1:
        raise ValueError("additional definitions exceed the origin ledger")
    destination = directory / "records"
    destination.mkdir(parents=True, exist_ok=False)
    package = original("package.json")
    for i in range(count):
        package["records"].append({
            "key": f"mundus.base:{first+i:#x}",
            "schema": "mundus.game.weapon-definition", "version": 1, "op": "put",
            "value": {"visualBase": "mundus.base:0x10", "damage": i % 99 + 1,
                      "massGrams": i % 10000 + 1},
        })
    package["ledger"]["next"] = hex(first + count)
    for name, value in [("package.json", package), ("profile.json", original("profile.json"))]:
        (destination / name).write_text(json.dumps(value, separators=(",", ":")), encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--additional", type=int, default=25000)
    options = parser.parse_args()
    generate(options.directory, options.additional)
