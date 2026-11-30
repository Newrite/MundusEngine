"""Run the native viewer and preserve its combined stdout and stderr bytes."""

import argparse
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("viewer", type=Path)
    parser.add_argument("viewer_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()

    with args.log.open("xb") as log:
        return subprocess.run(
            [str(args.viewer.resolve()), *args.viewer_args],
            stdout=log,
            stderr=subprocess.STDOUT,
        ).returncode


if __name__ == "__main__":
    raise SystemExit(main())
