#!/usr/bin/env python3
"""Verify matching native game/editor memory routes or a separate spawn capture.

Pressure route inputs are the original route JSON and one complete native log
per mode. Preserve log ordering if collecting both stdout and stderr. Retirement
counters measure aggregate fenced lease releases through each stage window.
"""

import argparse
from dataclasses import dataclass, field
from hashlib import file_digest
import json
import math
from pathlib import Path
import re
import sys


TRACE = re.compile(r"\b(INFO|ERROR) (mundus_viewer::[\w:]+): (.*)$")
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
ROUTE = "memory pressure route "
MEMORY_TARGET = "mundus_viewer::memory"
STREAM_TARGET = "mundus_viewer::stream"
CAPTURE_TARGET = "mundus_viewer::spawn_capture"
METRICS = (
    "limit", "hard_limit", "reserved", "pending", "retiring", "released",
    "replacements", "texture", "mesh", "texture_coverage_need", "mesh_coverage_need",
    "confirmed", "texture_confirmed", "mesh_confirmed",
)
CUMULATIVE = ("released", "replacements", "confirmed", "texture_confirmed", "mesh_confirmed")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unsigned(value):
    return type(value) is int and 0 <= value < 2**64


def unique_object(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON keys")
    return obj


def read_plan(path):
    plan = json.loads(path.read_text(encoding="utf-8-sig"), object_pairs_hook=unique_object)
    require(isinstance(plan, dict) and set(plan) == {"ready_timeout_ms", "stages"},
            "route must contain ready_timeout_ms and stages")
    require(unsigned(plan["ready_timeout_ms"]) and plan["ready_timeout_ms"] > 0, "invalid readiness timeout")
    stages = plan.get("stages")
    require(isinstance(stages, list) and len(stages) >= 5 and len(stages) % 2 == 1,
            "route must contain a baseline followed by at least two pressure/recovery cycles")
    names = set()
    caps = set()
    for index, stage in enumerate(stages):
        require(isinstance(stage, dict) and set(stage) <=
                {"name", "phase", "streaming_limit_bytes", "hold_frames", "hold_ms"}, f"invalid stage {index}")
        name = stage.get("name")
        require(isinstance(name, str) and name.strip() and name not in names,
                f"stage {index} must have a unique nonblank name")
        names.add(name)
        expected = "baseline" if index == 0 else ("pressure" if index % 2 else "recovery")
        require(stage.get("phase") == expected, f"{name}: expected {expected} phase")
        require("streaming_limit_bytes" in stage, f"{name}: requested cap is missing")
        cap = stage["streaming_limit_bytes"]
        require(cap is None or (unsigned(cap) and cap > 0), f"{name}: invalid requested cap")
        if expected == "pressure":
            require(cap is not None, f"{name}: pressure requires an explicit cap")
            caps.add(cap)
        frames = stage.get("hold_frames")
        hold_ms = stage.get("hold_ms")
        require(unsigned(frames) and frames > 0 and (hold_ms is None or (unsigned(hold_ms) and hold_ms > 0)),
                f"{name}: invalid hold")
    require(len(caps) >= 2, "pressure stages must request two distinct caps")
    return plan


def trace_messages(path):
    with path.open(encoding="utf-8-sig") as stream:
        for line_number, line in enumerate(stream, 1):
            match = TRACE.search(ANSI.sub("", line.rstrip()))
            if match:
                yield line_number, *match.groups()


@dataclass
class NativeLog:
    events: list = field(default_factory=list)
    adapters: list = field(default_factory=list)
    rooms: set = field(default_factory=set)
    placements: dict = field(default_factory=dict)
    terrain: tuple | None = None
    capture: str | None = None
    timed_out: bool = False


def read_log(path):
    log = NativeLog()
    for number, level, target, message in trace_messages(path):
        if target == MEMORY_TARGET and message.startswith("memory adapter selected "):
            log.adapters.append(message.removeprefix("memory adapter selected "))
        if target.startswith(MEMORY_TARGET) and message.startswith(ROUTE):
            event = json.loads(message.removeprefix(ROUTE), object_pairs_hook=unique_object)
            require(isinstance(event, dict), f"{path}:{number}: expected a JSON route event")
            log.events.append((number, event))
        if target == STREAM_TARGET:
            match = re.match(r"GPU ready (\S+) view=main\b", message)
            if match:
                log.rooms.add(match[1])
            match = re.match(r"mounted effective packed placements space=(\S+) .* placements=(\d+)$", message)
            if match:
                log.placements[("packed", match[1])] = int(match[2])
            match = re.match(r"static_mesh_batches event=gpu_ready space=(\S+) .* mesh_placements=(\d+) ", message)
            if match:
                log.placements[("static", match[1])] = int(match[2])
        if target == CAPTURE_TARGET:
            match = re.match(r"spawn capture terrain ready space=(\S+) near=(\d+)/(\d+)", message)
            if match:
                log.terrain = (match[1], int(match[2]), int(match[3]))
            if message.startswith("spawn capture saved: "):
                log.capture = message.removeprefix("spawn capture saved: ")
            log.timed_out |= level == "ERROR" and message.startswith("spawn capture timed out:")
    return log


def verify_capture(log, png):
    log = read_log(log)
    result = {"room_ready": sorted(log.rooms), "terrain_ready": log.terrain, "capture_saved": log.capture,
              "capture_timed_out": log.timed_out, "verified": False}
    if not log.capture or log.timed_out or not log.terrain or png is None:
        return result
    room, near, required = log.terrain
    require(room in log.rooms and near == required and required > 0, "capture lacks settled near terrain")
    require(re.split(r"[/\\]", log.capture)[-1] == png.name, "PNG filename differs from the native capture receipt")
    from PIL import Image

    with Image.open(png, formats=["PNG"]) as image:
        width, height = image.size
        image.load()
    with png.open("rb") as stream:
        digest = file_digest(stream, "sha256").hexdigest()
    return result | {"verified": True, "png": str(png), "size": [width, height], "sha256": digest}


def scope(event, mode):
    room = event.get("room")
    require(event.get("mode") == mode and event.get("world_ready") is True and
            isinstance(room, str) and bool(room.strip()), f"expected ready {mode} world and room")
    pose = []
    for name, size in (("translation", 3), ("rotation", 4)):
        value = event.get(name)
        require(isinstance(value, list) and len(value) == size and
                all(type(x) in (float, int) and abs(x) <= 3.4028236e38 and math.isfinite(x) for x in value),
                f"invalid camera {name}")
        pose.append(value)
    require(any(pose[1]), "zero camera rotation")
    if next(x for x in pose[1] if x) < 0:
        pose[1] = [-x for x in pose[1]]
    return [room, *pose]


def live(event):
    return event["reserved"] - event["pending"] - event["retiring"]


def check_snapshot(event, previous):
    require(all(unsigned(event.get(key)) for key in (*METRICS, "frame", "elapsed_ms")),
            "missing or invalid snapshot metrics")
    require(event["reserved"] == event["texture"] + event["mesh"] and live(event) >= 0,
            "owner, pending or retiring bytes do not reconcile with reservations")
    require(event["confirmed"] == event["texture_confirmed"] + event["mesh_confirmed"],
            "owner confirmations do not reconcile with total confirmed bytes")
    require(event["limit"] <= event["hard_limit"], "target exceeds hard limit")
    if previous is not None:
        require(all(event[key] >= previous[key] for key in (*CUMULATIVE, "frame", "elapsed_ms")),
                "frame/clock or cumulative counters regressed")
        released = event["released"] - previous["released"]
        require(event["retiring"] + released >= previous["retiring"],
                "retiring bytes disappeared without a matching fenced release")


def verify_span(start, end, plan, index):
    name = plan["name"]
    phase = plan["phase"]
    cap = plan["streaming_limit_bytes"]
    expected = {"stage": index, "name": name, "phase": phase, "requested": cap}
    for event in (start, end):
        require(type(event.get("stage")) is int and "requested" in event and
                (event["requested"] is None or unsigned(event["requested"])) and
                all(event.get(key) == value for key, value in expected.items()),
                f"{name}: event stage differs from route plan")
        require(cap is None or event["limit"] <= cap, f"{name}: admission target exceeds requested cap")
    frames = end["frame"] - start["frame"]
    ms = end.get("held_ms")
    hold_ms = plan.get("hold_ms") or 0
    require(unsigned(end.get("held_frames")) and frames == end["held_frames"] and
            frames >= plan["hold_frames"] and (hold_ms or frames == plan["hold_frames"]),
            f"{name}: invalid native frame window")
    require(unsigned(ms) and ms >= hold_ms and
            abs(ms - (end["elapsed_ms"] - start["elapsed_ms"])) <= 1, f"{name}: invalid native clock window")
    delta = {key: end[key] - start[key] for key in CUMULATIVE}
    native_delta = end.get("delta")
    require(isinstance(native_delta, dict) and all(unsigned(native_delta.get(key)) and
                native_delta[key] == delta[key] for key in CUMULATIVE), f"{name}: native delta disagrees with snapshots")
    return {"stage": index, "name": name, "phase": phase, "requested": cap, "held_frames": frames, "held_ms": ms,
            "start": {key: start[key] for key in METRICS} | {"live": live(start)},
            "end": {key: end[key] for key in METRICS} | {"live": live(end)},
            "released_after_fence_bytes": delta["released"],
            "minimum_newly_retired_bytes_released": max(0, delta["released"] - start["retiring"]),
            "replacement_count": delta["replacements"],
            "confirmed_bytes": delta["confirmed"], "texture_confirmed_bytes": delta["texture_confirmed"],
            "mesh_confirmed_bytes": delta["mesh_confirmed"]}


def stage_findings(stage, previous):
    phase = stage["phase"]
    start, end = stage["start"], stage["end"]
    checks = [
        (end["reserved"] <= end["limit"], "end still exceeds the admission target"),
        (stage["released_after_fence_bytes"] >= start["retiring"],
         "fenced releases did not cover the opening retirement bytes within the stage window"),
    ]
    if phase == "pressure":
        checks += [
            (start["limit"] == end["limit"] == stage["requested"], "requested cap did not bind the admission target"),
            (start["limit"] < previous["end"]["limit"], "admission target did not shrink"),
            (start["reserved"] > start["limit"], "no outstanding pressure at start"),
            (stage["minimum_newly_retired_bytes_released"] > 0, "no new fenced release during pressure"),
        ]
    elif phase == "recovery":
        checks += [
            (start["limit"] > previous["end"]["limit"] and end["limit"] > previous["end"]["limit"],
             "admission target did not recover"),
            (stage["confirmed_bytes"] > 0 and end["live"] > max(start["live"], previous["end"]["live"]),
             "no confirmed live residency recovered within the stage window"),
        ]
    else:
        checks.append((end["texture"] > 0 and end["mesh"] > 0 and end["live"] > 0 and
                       end["texture_confirmed"] > 0 and end["mesh_confirmed"] > 0,
                       "baseline did not exercise both shared owners"))
    return [f"{stage['name']}: {message}" for condition, message in checks if not condition]


def verify_route(path, mode, plan):
    log = read_log(path)
    stages = plan["stages"]
    expected = ["ready", *(["start", "end"] * len(stages)), "complete"]
    events = [event for _, event in log.events]
    kinds = [event.get("event") for event in events]
    errors = [event.get("error") for event in events if event.get("event") == "error"]
    require(kinds == expected, f"native event sequence differs from plan. Events={kinds}, errors={errors}")
    require(len(log.adapters) == 1, "expected exactly one native memory adapter selection")
    camera = scope(events[0], mode)
    room = camera[0]
    count = log.placements.get(("static", room), 0)
    if mode == "game":
        count = log.placements.get(("packed", room), count)
    require(room in log.rooms and count > 0, "no ordinary main room with populated mesh placements")
    for (line, event), previous in zip(log.events, [None, *events[:-1]], strict=True):
        try:
            check_snapshot(event, previous)
            require(scope(event, mode) == camera, "camera or room changed during the route")
        except ValueError as error:
            raise ValueError(f"{path}:{line}: {error}") from error
    require(events[0]["elapsed_ms"] < plan["ready_timeout_ms"], "native readiness deadline was exceeded")
    require(events[0]["frame"] == events[1]["frame"] and events[-2]["frame"] == events[-1]["frame"],
            "native opening or completion does not match the adjacent stage frame")
    observations = []
    findings = []
    for index, stage in enumerate(stages):
        start, end = events[1 + index * 2:3 + index * 2]
        if index > 0:
            require(start["frame"] == events[index * 2]["frame"] + 1,
                    f"{stage['name']}: gap between native stages")
        observation = verify_span(start, end, stage, index)
        findings.extend(stage_findings(observation, observations[-1] if observations else None))
        observations.append(observation)
    if not any(stage["replacement_count"] > 0 for stage in observations if stage["phase"] == "pressure"):
        findings.append("no successful active replacement during pressure")
    return {"adapter": log.adapters[0], "room": room, "translation": camera[1], "rotation": camera[2],
            "placements": count, "room_ready": True, "full_spawn_capture": "separate verification",
            "stages": observations, "findings": findings}


def pressure_report(route, game_log, editor_log):
    require(not game_log.samefile(editor_log), "supply separate game and editor process logs")
    plan = read_plan(route)
    runs = {}
    for mode, log in (("game", game_log), ("editor", editor_log)):
        try:
            run = verify_route(log, mode, plan)
        except (OSError, ValueError) as error:
            run = {"findings": [str(error)]}
        runs[mode] = {"log": str(log), **run}
    findings = [f"{mode}: {finding}" for mode, run in runs.items() for finding in run["findings"]]
    if all("stages" in run for run in runs.values()):
        for key in ("adapter", "room", "translation", "rotation", "placements"):
            if runs["game"][key] != runs["editor"][key]:
                findings.append(f"game and editor differ in {key}")
    return {"verified": not findings, "route": str(route), "runs": runs, "findings": findings}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    pressure = commands.add_parser("pressure", help="verify the same pressure route in the game and editor")
    pressure.add_argument("--route", type=Path, required=True)
    pressure.add_argument("--game", type=Path, required=True, help="native game log")
    pressure.add_argument("--editor", type=Path, required=True, help="native editor log")
    capture = commands.add_parser("capture", help="verify a separate native spawn screenshot (requires Pillow)")
    capture.add_argument("--log", type=Path, required=True)
    capture.add_argument("--png", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "pressure":
            result = pressure_report(args.route, args.game, args.editor)
        else:
            result = verify_capture(args.log, args.png)
    except (ImportError, OSError, ValueError) as error:
        print(f"adaptive memory evidence: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0 if result["verified"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
