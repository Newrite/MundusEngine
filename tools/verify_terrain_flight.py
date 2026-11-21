"""Verify the bounded production-viewer flight over the original 1025x1025 corpus.

>>> y, forward = sweep_camera(256, 1, 0.0)
>>> y, round(forward[0], 3), round(forward[2], 3)
(32.0, 0.574, 0.819)
>>> y, forward = sweep_camera(FIRST_X, 2, 0.0)
>>> y, forward
(14, (-1.0, 0.0, 0.0))
>>> y, _ = sweep_camera(256, 1, 0.0, altitude=-12, sweep_rise=30)
>>> y
18.0
>>> at_flight_altitude(256, -12, "straight", altitude=-12)
True
"""

import argparse
import csv
import json
import math
from pathlib import Path

from PIL import Image


SPACE = "terrain-corpus"
FIRST_X, LAST_X, FLIGHT_Y, FLIGHT_Z = 28, 484, 14, 260
PAGE_WIDTH = 8
WINDOW_PAGES = 25
FULL_COARSE_BYTES = 15_892_480
POSE = ("x", "y", "z", "qx", "qy", "qz", "qw")
DEFAULT_PITCH = math.degrees(math.atan(-1.6))
SWEEP_PITCH = -12.0
FLIGHT_MIN_Y, FLIGHT_MAX_Y = -32.0, 32.0
DEFAULT_SWEEP_RISE = 40.0


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_rows(path):
    with path.open(newline="", encoding="utf-8") as file:
        yield from csv.DictReader(file)


def direction(leg):
    return "east" if leg % 2 else "west"


def readback(folder, point, size):
    leg = int(point["leg"])
    name = "startup.png" if leg == 0 else f"leg-{leg:02}-{direction(leg)}.png"
    require((int(point["width"]), int(point["height"])) == size, f"{name}: wrong readback size")
    with Image.open(folder / name) as image:
        require(image.size == size, f"{name}: wrong PNG size")
        extrema = image.convert("RGB").getextrema()
        require(any(low != high for low, high in extrema), f"{name}: clear-only readback")


def sweep_camera(x, leg, pitch, *, altitude=FLIGHT_Y, sweep_rise=None, first_x=FIRST_X,
                 last_x=LAST_X, ceiling=FLIGHT_MAX_Y):
    """Return expected Y and forward vector using independently specified route bounds."""
    sign = 1.0 if leg == 0 or leg % 2 else -1.0
    yaw, y = 0.0, altitude
    if first_x < x < last_x:
        phase = math.pi * (x - first_x) / (last_x - first_x)
        yaw = math.radians(-55 * math.sin(3 * phase))
        pitch += min(8, (90 - abs(pitch)) * 0.5) * math.sin(4 * phase)
        rise = min(DEFAULT_SWEEP_RISE, ceiling - altitude) if sweep_rise is None else sweep_rise
        y += rise * math.sin(phase) ** 2
    pitch = math.radians(pitch)
    horizontal = math.cos(pitch)
    return y, (sign * horizontal * math.cos(yaw), math.sin(pitch), horizontal * math.sin(yaw))


def at_flight_altitude(x, y, profile, *, altitude=FLIGHT_Y, sweep_rise=None):
    if profile == "straight":
        return y == FLIGHT_Y if altitude == FLIGHT_Y else math.isclose(y, altitude, rel_tol=1e-7, abs_tol=1e-6)
    expected, _ = sweep_camera(x, 0, 0.0, altitude=altitude, sweep_rise=sweep_rise)
    return math.isclose(y, expected, rel_tol=0, abs_tol=1e-5)


def verify_events(folder, laps, size, minimum_seconds, profile="straight", *, altitude=FLIGHT_Y, sweep_rise=None):
    events = list(read_rows(folder / "flight_events.csv"))
    completed_leg = 2 * laps
    path = [("startup_ready", 0, FIRST_X), ("readback", 0, FIRST_X)]
    for leg in range(1, completed_leg + 1):
        start, end = (FIRST_X, LAST_X) if leg % 2 else (LAST_X, FIRST_X)
        path.extend(
            [("leg_started", leg, start), ("readback", leg, 256), ("leg_finished", leg, end)]
        )
    path.append(("completed", completed_leg, FIRST_X))
    require(len(events) == len(path), "missing route milestones or incomplete flight")
    elapsed = 0.0
    for row, (event, leg, x) in zip(events, path, strict=True):
        require(
            (row["event"], int(row["leg"]), float(row["x"])) == (event, leg, x)
            and float(row["z"]) == FLIGHT_Z
            and at_flight_altitude(x, float(row["y"]), profile, altitude=altitude, sweep_rise=sweep_rise),
            f"unexpected event at leg {leg}: {row}",
        )
        require(row["direction"] == (direction(leg) if leg else ""), f"{event}: wrong direction")
        now = float(row["elapsed_ms"])
        require(math.isfinite(now) and now >= elapsed, f"{event}: nonmonotonic event timestamp")
        elapsed = now
        if event == "readback":
            readback(folder, row, size)
    rolling_seconds = (elapsed - float(events[2]["elapsed_ms"])) / 1000
    require(rolling_seconds >= minimum_seconds, f"flight lasted just {rolling_seconds:.3f}s")
    return float(events[0]["elapsed_ms"]), float(events[1]["elapsed_ms"]), rolling_seconds


class Residency:
    def __init__(self, rows, gpu_budget):
        self.rows = iter(rows)
        self.next = next(self.rows, None)
        self.gpu_budget = gpu_budget
        self.live = {}
        self.ready = set()
        self.retired = set()
        self.retained = {}
        self.reused = set()
        self.released_coordinates = set()
        self.reloaded = set()

    def advance(self, frame):
        while self.next is not None and int(self.next["frame"]) <= frame:
            self.apply(self.next)
            self.next = next(self.rows, None)

    def apply(self, row):
        budget = int(row["gpu_budget"])
        require(budget < FULL_COARSE_BYTES, "GPU budget permits fully resident terrain")
        require(self.gpu_budget is None or budget == self.gpu_budget, "unexpected terrain GPU budget")
        require(0 <= int(row["gpu_reserved_bytes"]) <= budget, "terrain reservation exceeded its budget")
        if row["lod"] != "coarse" or row["space"] != SPACE:
            return
        coord = int(row["page_x"]), int(row["page_z"])
        allocation = coord, row["generation"], row["material_handle"]
        event = row["event"]
        if event == "gpu_ready":
            self.ready.add(allocation)
        elif event == "attach":
            require(coord not in self.live, f"{coord}: coarse attach while already resident")
            if coord in self.retained:
                require(self.retained.pop(coord) == allocation, f"{coord}: changed retained allocation")
                self.reused.add(coord)
            else:
                require(allocation in self.ready and row["material_handle"], f"{coord}: attach lacked GPU confirmation")
                self.ready.remove(allocation)
                if coord in self.released_coordinates:
                    self.reloaded.add(coord)
            self.live[coord] = allocation
            require(len(self.live) <= WINDOW_PAGES, "coarse allocations exceeded the 5x5 window")
        elif event == "retain":
            require(coord not in self.retained and self.live.pop(coord, None) == allocation, f"{coord}: invalid retained owner")
            self.retained[coord] = allocation
        elif event == "retire_retained":
            require(self.retained.pop(coord, None) == allocation, f"{coord}: retirement of wrong inactive allocation")
            self.retired.add(allocation)
        elif event == "retire":
            require(self.live.pop(coord, None) == allocation, f"{coord}: retired the wrong coarse surface")
            self.retired.add(allocation)
        elif event == "gpu_release":
            require(self.retained.get(coord) != allocation, f"{coord}: premature release of retained allocation")
            self.ready.discard(allocation)
            if allocation in self.retired:
                self.retired.remove(allocation)
                self.released_coordinates.add(coord)


def pose(row, key):
    return tuple(float(row[f"{key}_{field}"]) for field in POSE)


def verify_heading(rotation, forward, frame):
    """Check the camera's local -Z axis in world space.

    A level camera pointing east or west is a quarter turn around world Y.

    >>> h = math.sqrt(0.5)
    >>> verify_heading((0, -h, 0, h), (1, 0, 0), 1)
    >>> verify_heading((0, h, 0, h), (-1, 0, 0), 2)
    """
    qx, qy, qz, qw = rotation
    actual = (-2 * (qx * qz + qw * qy), -2 * (qy * qz - qw * qx), 2 * (qx * qx + qy * qy) - 1)
    # The viewer writes f32 transforms. Compare unit vectors to avoid singular Euler angles.
    require(abs(sum(q * q for q in rotation) - 1) <= 1e-5 and math.dist(actual, forward) <= 1e-5,
            f"frame {frame}: expected camera forward {forward}, got {actual} from {rotation}")


def verify_frames(folder, laps, gpu_budget, expect_holds, pitch=DEFAULT_PITCH, profile="straight", *,
                  altitude=FLIGHT_Y, sweep_rise=None):
    radians = math.radians(pitch)
    east = (math.cos(radians), math.sin(radians), 0.0)
    west = (-east[0], east[1], 0.0)
    columns = [set() for _ in range(2 * laps + 1)]
    frame_times, terrain_times = [], []
    residency = Residency(read_rows(folder / "terrain.csv"), gpu_budget)
    previous_pose, previous_time, last_leg = None, 0., 0
    holds = accepted = peak_reservation = peak_coarse = peak_fine = 0
    for frame, row in enumerate(read_rows(folder / "flight.csv"), 1):
        elapsed = float(row["elapsed_ms"])
        require(math.isfinite(elapsed) and elapsed >= previous_time, f"frame {frame}: invalid timestamp")
        previous_time = elapsed
        require(row["space"] == SPACE, f"frame {frame}: wrong flight space")
        reservation, budget = int(row["reserved_bytes"]), int(row["gpu_budget"])
        require(0 <= reservation <= budget < FULL_COARSE_BYTES, f"frame {frame}: invalid reservation")
        require(gpu_budget is None or budget == gpu_budget, f"frame {frame}: wrong budget")
        peak_reservation = max(peak_reservation, reservation)
        coarse, fine = int(row["coarse"]), int(row["fine"])
        require(0 <= fine <= coarse <= WINDOW_PAGES, f"frame {frame}: escaped residency window")
        peak_coarse, peak_fine = max(peak_coarse, coarse), max(peak_fine, fine)
        before, proposed, actual = (pose(row, key) for key in ("before", "proposed", "actual"))
        require(previous_pose is None or before == previous_pose, f"frame {frame}: camera jumped without motion")
        previous_pose = actual
        for value in (before, proposed, actual):
            require(
                all(map(math.isfinite, value)) and FIRST_X <= value[0] <= LAST_X
                and value[2] == FLIGHT_Z
                and at_flight_altitude(value[0], value[1], profile, altitude=altitude, sweep_rise=sweep_rise),
                f"frame {frame}: pose left the terrain flight path",
            )
        leg = int(row["leg"])
        require(last_leg <= leg <= min(last_leg + 1, 2 * laps), f"frame {frame}: leg skipped")
        forward = east if leg == 0 or leg % 2 else west
        if profile == "sweep":
            # The motion guard applies the proposed rotation even when translation is held.
            _, forward = sweep_camera(proposed[0], leg, pitch, altitude=altitude, sweep_rise=sweep_rise)
            verify_heading(proposed[3:], forward, frame)
        verify_heading(actual[3:], forward, frame)
        last_leg = leg
        residency.advance(frame)
        require(coarse == len(residency.live), f"frame {frame}: unaccounted coarse allocation")
        if leg == 0:
            verify_heading(before[3:], east, frame)
            verify_heading(proposed[3:], east, frame)
            require(actual[0] == FIRST_X and row["guard"] == "startup", "flight moved before startup")
            continue
        column = math.floor(actual[0] / PAGE_WIDTH)
        core = {(x, z) for x in range(column - 1, column + 2) for z in range(31, 34)}
        require(core <= residency.live.keys(), f"frame {frame}: GPU trace lacks the actual 3x3 core")
        require(
            row["room_ready"] == "true" and int(row["required"]) == int(row["confirmed"]) == len(core),
            f"frame {frame}: actual camera lacked confirmed coverage",
        )
        x_step = (proposed[0] - before[0]) * (1 if leg % 2 else -1)
        require(0 <= x_step <= PAGE_WIDTH / 2, f"frame {frame}: movement exceeded half a page")
        require(row["direction"] == direction(leg), f"frame {frame}: wrong flight direction")
        ready = (
            row["room_ready_before"] == "true"
            and int(row["proposed_required"]) == int(row["proposed_confirmed"]) == len(core)
        )
        outcome = row["guard"]
        if outcome == "accepted":
            require(ready and actual == proposed and actual != before, f"frame {frame}: unsafe motion accepted")
            accepted += 1
        elif outcome == "held":
            require(not ready and actual[:3] == before[:3] and proposed[:3] != before[:3]
                    and actual[3:] == proposed[3:],
                    f"frame {frame}: incorrect motion hold")
            holds += 1
        elif outcome == "stationary":
            require(actual == before == proposed, f"frame {frame}: stationary camera moved")
        else:
            raise ValueError(f"frame {frame}: unexpected guard outcome {outcome}")
        columns[leg].add(column)
        interval, terrain_update = float(row["frame_interval_ms"]), float(row["terrain_update_ms"])
        require(
            math.isfinite(interval) and math.isfinite(terrain_update)
            and interval >= 0 and terrain_update >= 0,
            f"frame {frame}: invalid timing sample",
        )
        frame_times.append(interval)
        terrain_times.append(terrain_update)

    expected_columns = set(range(FIRST_X // PAGE_WIDTH, LAST_X // PAGE_WIDTH + 1))
    residency.advance(math.inf)
    require(all(leg == expected_columns for leg in columns[1:]), "flight skipped terrain columns")
    require(previous_pose is not None and previous_pose[0] == FIRST_X, "flight did not return to start")
    require(not expect_holds or holds, "flight never observed a coverage hold")
    require(residency.reloaded or residency.reused, "no previously detached coarse coordinate returned")
    require(any(terrain_times), "missing terrain update timings")
    print(f"{accepted} accepted steps, {holds} coverage holds, {len(expected_columns)} columns per leg")
    print(f"peak {peak_coarse} coarse, {peak_fine} fine, {peak_reservation} reserved bytes")
    print(f"{len(residency.reloaded)} coordinates retired, GPU-released, and reattached, "
          f"{len(residency.reused)} rebound from inactive GPU ownership")
    print(f"frame interval (ms) {percentiles(frame_times)}")
    print(f"terrain update CPU (ms) {percentiles(terrain_times)}")


def percentiles(samples):
    ordered = sorted(samples)
    values = (ordered[math.ceil(len(ordered) * p) - 1] for p in (0.50, 0.95, 0.99, 1.00))
    return ", ".join(f"{name}={value:.3f}" for name, value in zip(("p50", "p95", "p99", "max"), values))


def verify_optional_setting(metadata, name, expected):
    if expected is None:
        require(name not in metadata, f"flight_setup.json: {name} present without the matching verifier option")
        return
    recorded = metadata.get(name)
    require(type(recorded) in (int, float) and math.isfinite(recorded)
            and math.isclose(recorded, expected, rel_tol=1e-7, abs_tol=1e-6),
            f"flight_setup.json: expected {name} {expected}, got {recorded}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--laps", type=int, default=2)
    parser.add_argument("--resolution", default="960x600")
    parser.add_argument("--gpu-budget", type=int)
    parser.add_argument("--profile", choices=("straight", "sweep"), default="straight")
    parser.add_argument("--pitch", type=float, metavar="DEGREES",
                        help="expected pitch center (defaults: straight atan(-1.6), sweep -12 degrees)")
    parser.add_argument("--altitude", type=float, metavar="METERS", help="expected explicit baseline altitude")
    parser.add_argument("--sweep-rise", type=float, metavar="METERS", help="expected explicit sweep peak rise")
    parser.add_argument("--minimum-seconds", type=float, default=0)
    parser.add_argument("--expect-holds", action="store_true")
    args = parser.parse_args()
    if args.laps < 1:
        parser.error("--laps must be positive")
    pitch = args.pitch
    if pitch is None:
        pitch = SWEEP_PITCH if args.profile == "sweep" else DEFAULT_PITCH
    if not -90 < pitch < 90:
        parser.error("--pitch must be finite and strictly between -90 and 90 degrees")
    altitude = FLIGHT_Y if args.altitude is None else args.altitude
    if not FLIGHT_MIN_Y <= altitude <= FLIGHT_MAX_Y:
        parser.error("--altitude must be finite and inside the fixture's vertical bounds")
    if args.sweep_rise is not None and (args.profile != "sweep"
                                       or not 0 < args.sweep_rise <= FLIGHT_MAX_Y - altitude):
        parser.error("--sweep-rise needs sweep and must be positive, finite and fit below the fixture ceiling")
    try:
        setup = args.folder / "flight_setup.json"
        if setup.exists():
            metadata = json.loads(setup.read_text(encoding="utf-8"))
            recorded = metadata.get("pitch_degrees") if isinstance(metadata, dict) else None
            require(type(recorded) in (int, float) and -90 < recorded < 90
                    and math.isclose(recorded, pitch, rel_tol=0, abs_tol=1e-6),
                    f"flight_setup.json: expected pitch {pitch}, got {recorded}")
            require(metadata.get("profile", "straight") == args.profile,
                    f"flight_setup.json: expected profile {args.profile}")
            verify_optional_setting(metadata, "altitude_meters", args.altitude)
            verify_optional_setting(metadata, "sweep_rise_meters", args.sweep_rise)
        else:
            require(args.profile == "straight" and args.altitude is None and args.sweep_rise is None,
                    "flight_setup.json is required for sweep or explicit height controls")
        size = tuple(map(int, args.resolution.split("x")))
        require(len(size) == 2 and all(value > 0 for value in size), "expected a positive WxH resolution")
        height = {"altitude": altitude, "sweep_rise": args.sweep_rise}
        ready, capture, rolling = verify_events(args.folder, args.laps, size, args.minimum_seconds, args.profile, **height)
        verify_frames(args.folder, args.laps, args.gpu_budget, args.expect_holds, pitch, args.profile, **height)
    except (OSError, ValueError, KeyError) as error:
        parser.exit(1, f"terrain flight verification failed: {error}\n")
    print(f"startup confirmed at {ready:.3f} ms, first readback at {capture:.3f} ms, flight {rolling:.3f} s")


if __name__ == "__main__":
    main()
