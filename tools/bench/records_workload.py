"""Emit a deterministic KDL package for matched resident-definition measurements.

Each synthetic weapon references the installed Portal Lab sculpture definition.
"""
import argparse
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
PACKAGE_ID = "mundus.benchmark"
MAX_LOCAL_ID = 2**32 - 1


def generate(destination, count):
    if not 0 <= count <= MAX_LOCAL_ID:
        raise ValueError("additional definitions exceed the workload package ledger")
    next_id = min(count + 1, MAX_LOCAL_ID)
    exhausted = " exhausted=#true" if count == MAX_LOCAL_ID else ""
    destination.parent.mkdir(parents=True, exist_ok=True)
    with destination.open("x", encoding="utf-8") as source:
        source.write(f'package "{PACKAGE_ID}" version=1 release=1 next="{next_id:#x}"{exhausted} {{\n')
        source.write('    requires "mundus.base" 1\n')
        for i in range(count):
            source.write(
                f'    put "{PACKAGE_ID}:{i+1:#x}" "mundus.game.weapon-definition" version=1 {{\n'
                '        field "visualBase" "mundus.base:0x10"\n'
                f'        field "damage" {i % 99 + 1}\n'
                f'        field "massGrams" {i % 10000 + 1}\n'
                '    }\n'
            )
        source.write('}\n')


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--additional", type=int, default=25000)
    options = parser.parse_args()
    generate(options.destination, options.additional)
