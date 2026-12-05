"""Run a headless local shadow motion route and preserve its combined native log."""

import argparse
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools"))
from gpu_capture import VULKAN_CAPTURE_ENV, run_cli, run_gpu


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("viewer", type=Path)
    parser.add_argument("viewer_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.log.exists():
        parser.error(f"use a fresh log path: {args.log}")
    settings = {key: os.environ[key] for key in VULKAN_CAPTURE_ENV if key in os.environ}
    run_gpu([args.viewer.resolve(), *args.viewer_args], args.log, cwd=Path.cwd(), settings=settings)


if __name__ == "__main__":
    run_cli(main)
