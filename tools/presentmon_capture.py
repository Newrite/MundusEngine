"""Capture and verify PresentMon 2.6.0 display rows for one viewer process.

`launch` starts PresentMon first and then the viewer, so the capture can select
the process by name and stop when it exits. `capture` targets an already
running local process by PID, which works for a same-user viewer but cannot use
PresentMon's process-name selection or its exit to end the capture.
"""

import argparse
import csv
import json
import math
from pathlib import Path
import re
import subprocess
import sys
import time
import uuid


def read_log(path):
    """PresentMon writes its console log as UTF-16LE with a BOM, so a UTF-8
    decode would hide every message."""
    raw = path.read_bytes()
    if raw[:2] in (b"\xff\xfe", b"\xfe\xff"):
        return raw.decode("utf-16", errors="replace")
    return raw.decode("utf-8-sig", errors="replace")


def verify_capture(csv_path, log_path, process_id=None):
    log = read_log(log_path)
    if re.search(r"\b[1-9][\d,]*\s+ETW events? (?:was|were) lost\b", log, re.IGNORECASE):
        raise ValueError(f"{log_path} reports lost ETW events")
    if "Started recording." not in log:
        raise ValueError(f"{log_path} has no recording start")

    rows = dropped = displayed_intervals = 0
    swapchains = set()
    present_modes = set()
    process_ids = set()
    with csv_path.open(newline="", encoding="utf-8-sig") as file:
        reader = csv.DictReader(file)
        required = {"ProcessID", "SwapChainAddress", "PresentMode", "Dropped", "msBetweenDisplayChange"}
        if not required.issubset(reader.fieldnames or ()):
            raise ValueError(f"{csv_path} is missing PresentMon v1 display columns")
        for row in reader:
            process_ids.add(row["ProcessID"])
            if process_id is not None and row["ProcessID"] != str(process_id):
                raise ValueError(f"{csv_path} includes a row outside PID {process_id}: {row['ProcessID']}")
            status = row["Dropped"]
            if status not in {"0", "1"} or not row["PresentMode"]:
                raise ValueError(f"Incomplete display status on CSV line {reader.line_num}")
            swapchains.add(row["SwapChainAddress"])
            present_modes.add(row["PresentMode"])
            interval = row["msBetweenDisplayChange"]
            duration = float(interval) if interval and interval != "NA" else math.nan
            rows += 1
            dropped += status == "1"
            displayed_intervals += status == "0" and math.isfinite(duration) and duration > 0

    if len(swapchains) != 1 or not all(swapchains):
        raise ValueError(f"Expected one identified swapchain, got {swapchains}")
    if len(process_ids) != 1:
        raise ValueError(f"Expected one process in the capture, got {sorted(process_ids)}")
    if displayed_intervals == 0:
        raise ValueError("No positive displayed interval")
    return {
        "process_id": int(process_ids.pop()),
        "swapchain": swapchains.pop(),
        "present_modes": sorted(present_modes),
        "rows": rows,
        "dropped": dropped,
        "displayed_intervals": displayed_intervals,
    }


def presentmon_command(exe, session, output, seconds, process_id=None, process_name=None):
    target = ["--process_id", str(process_id)] if process_id is not None else ["--process_name", process_name]
    return [str(exe), "--session_name", session] + target + [
        "--output_file", str(output.resolve()),
        "--qpc_time", "--v1_metrics", "--no_console_stats", "--no_track_input",
        "--terminate_on_proc_exit", "--timed", str(seconds), "--terminate_after_timed",
    ]


def try_stop_session(command, log):
    try:
        subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=10, check=True)
    except (OSError, subprocess.SubprocessError):
        return False
    return True


def kill_running_process(process):
    try:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=5)
    except (OSError, subprocess.SubprocessError):
        # The caller still reports the original capture or viewer failure.
        pass


def cleanup_capture(presentmon, session, log, process):
    if process.poll() == 0:
        return
    stopped = False
    try:
        # Ask the collector to stop its named session before forcing it to exit.
        stopped = try_stop_session(
            [str(presentmon), "--session_name", session, "--terminate_existing_session"], log,
        )
        if stopped and process.poll() is None:
            stopped = False
            try:
                process.wait(timeout=5)
            except (OSError, subprocess.SubprocessError):
                pass
            else:
                stopped = True
    finally:
        if not stopped:
            try:
                kill_running_process(process)
            finally:
                try_stop_session(["logman.exe", "stop", session, "-ets"], log)


def session_running(session):
    """PresentMon's console output is block-buffered into a redirected file, so
    the real-time ETW session is the observable readiness state."""
    result = subprocess.run(
        ["logman.exe", "query", "-ets"], capture_output=True, text=True, timeout=15,
    )
    return session in (result.stdout + result.stderr)


def wait_for_recording(session, log_path, process, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"PresentMon exited before recording started; see {log_path}")
        if session_running(session):
            return
        time.sleep(0.1)
    raise RuntimeError(f"PresentMon did not start its ETW session; see {log_path}")


def prepare_output(output):
    if output.exists():
        raise RuntimeError(f"{output} already exists; capture into a fresh directory")
    output.mkdir(parents=True)


def capture(presentmon, output, process_id, seconds):
    prepare_output(output)
    csv_path = output / "presentmon.csv"
    log_path = output / "presentmon.log"
    session = f"MundusPresent-{uuid.uuid4().hex}"
    command = presentmon_command(presentmon, session, csv_path, seconds, process_id=process_id)
    (output / "presentmon-argv.json").write_text(json.dumps(command, indent=2) + "\n", encoding="utf-8")
    with log_path.open("xb") as log:
        process = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            status = process.wait(timeout=seconds + 10)
        finally:
            cleanup_capture(presentmon, session, log, process)
    if status != 0:
        raise RuntimeError(f"PresentMon exited with {status}. See {log_path}")
    return verify_capture(csv_path, log_path, process_id)


def launch(presentmon, output, seconds, viewer_argv):
    """Start PresentMon, then the viewer, so the target's start is observed."""
    prepare_output(output)
    csv_path = output / "presentmon.csv"
    log_path = output / "presentmon.log"
    session = f"MundusPresent-{uuid.uuid4().hex}"
    name = Path(viewer_argv[0]).name
    command = presentmon_command(presentmon, session, csv_path, seconds, process_name=name)
    (output / "presentmon-argv.json").write_text(json.dumps(command, indent=2) + "\n", encoding="utf-8")
    (output / "viewer-argv.json").write_text(json.dumps(viewer_argv, indent=2) + "\n", encoding="utf-8")
    started = time.time()
    with log_path.open("xb") as log:
        presentmon_process = subprocess.Popen(
            command, stdout=log, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
        )
        try:
            wait_for_recording(session, log_path, presentmon_process)
            with (output / "viewer.stdout.log").open("xb") as stdout, (output / "viewer.stderr.log").open("xb") as stderr:
                viewer_process = subprocess.Popen(viewer_argv, stdout=stdout, stderr=stderr)
                try:
                    viewer_status = viewer_process.wait(timeout=seconds + 120)
                finally:
                    kill_running_process(viewer_process)
            (output / "viewer-exit.json").write_text(json.dumps({
                "process_id": viewer_process.pid,
                "exit_code": viewer_status,
                "started_unix_s": started,
                "finished_unix_s": time.time(),
            }, indent=2) + "\n", encoding="utf-8")
            try:
                presentmon_process.wait(timeout=seconds + 30)
            except subprocess.TimeoutExpired as error:
                raise RuntimeError(f"PresentMon outlived the capture window; see {log_path}") from error
            if presentmon_process.returncode != 0:
                raise RuntimeError(f"PresentMon exited with {presentmon_process.returncode}. See {log_path}")
        finally:
            cleanup_capture(presentmon, session, log, presentmon_process)
    if viewer_status != 0:
        raise RuntimeError(f"Viewer exited with {viewer_status}. See {output / 'viewer.stderr.log'}")
    return verify_capture(csv_path, log_path, viewer_process.pid)


def main():
    argv = sys.argv[1:]
    viewer_argv = []
    if "--" in argv:
        split = argv.index("--")
        argv, viewer_argv = argv[:split], argv[split + 1:]
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    start = commands.add_parser("capture", help="Capture a running process in a fresh directory")
    start.add_argument("presentmon", type=Path)
    start.add_argument("output", type=Path)
    start.add_argument("process_id", type=int)
    start.add_argument("--seconds", type=int, default=10)
    launched = commands.add_parser("launch", help="Capture a program this tool starts after PresentMon")
    launched.add_argument("presentmon", type=Path)
    launched.add_argument("output", type=Path)
    launched.add_argument("--seconds", type=int, default=30)
    verify = commands.add_parser("verify", help="Check CSV and log from an existing capture directory")
    verify.add_argument("output", type=Path)
    verify.add_argument("process_id", type=int, nargs="?")
    args = parser.parse_args(argv)
    if args.command == "launch" and not viewer_argv:
        parser.error("launch needs a viewer command line after --")
    if getattr(args, "process_id", None) is not None and args.process_id <= 0:
        parser.error("process_id must be positive")
    if args.command in {"capture", "launch"} and args.seconds <= 0:
        parser.error("capture seconds must be positive")
    try:
        if args.command == "capture":
            result = capture(args.presentmon.resolve(strict=True), args.output, args.process_id, args.seconds)
        elif args.command == "launch":
            result = launch(args.presentmon.resolve(strict=True), args.output, args.seconds, viewer_argv)
        else:
            result = verify_capture(
                args.output / "presentmon.csv", args.output / "presentmon.log",
                getattr(args, "process_id", None),
            )
    except (OSError, RuntimeError, subprocess.SubprocessError, ValueError) as error:
        parser.exit(1, f"{error}\n")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
