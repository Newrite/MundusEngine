"""Verify the original 1025x1025 V6 terrain flight against its disabled-overview control.

The trace describes published ownership and allocator state. The paired window
readbacks sample rendered output separately from the trace.
"""

import argparse
from collections import Counter
import csv
from itertools import groupby
import math
from pathlib import Path
from typing import NamedTuple

from PIL import Image, ImageChops

from verify_terrain_flight import (
    PAGE_WIDTH, SPACE, Residency, direction, pose, read_rows, require, verify_events, verify_frames,
)


GRID = 64
ROOT_LEVEL = 6
# render.rs uses sRGB (0.10, 0.16, 0.23), with no MSAA, tonemapping or dithering.
CLEAR = (26, 41, 59)
OVERVIEW_FIELDS = (
    "frame,event,space,view,generation,level,tile_x,tile_z,stitch_mask,material_handle,"
    "tile_gpu_bytes,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_confirmed_bytes,"
    "read_reserved_bytes,gpu_budget,read_budget,active_tiles,target_tiles,visible_near,"
    "visible_overview,resident_near,active_keys,near_keys,overview_keys"
)


class Tile(NamedTuple):
    level: int
    x: int
    z: int
    stitch: int


def overview_rows(folder):
    with (folder / "terrain_overview.csv").open(newline="", encoding="utf-8") as file:
        reader = csv.DictReader(file, strict=True)
        require(reader.fieldnames == OVERVIEW_FIELDS.split(","), "wrong overview CSV schema")
        last = 0
        for row in reader:
            require(None not in row and None not in row.values(), f"malformed overview line {reader.line_num}")
            frame = int(row["frame"])
            require(0 < frame >= last, f"invalid overview frame {frame}")
            last = frame
            yield row


def coordinates(text, record):
    values = [record(*map(int, item.split(":"))) for item in text.split("|")] if text else []
    require(len(set(values)) == len(values), f"duplicate coordinate in trace roster {text!r}")
    return set(values)


def near_coordinate(x, z):
    return x, z


def tile_span(tile):
    level, x, z, stitch = tile
    require(0 <= level <= ROOT_LEVEL and 0 <= stitch < 16, f"invalid tile {tile}")
    span = 2 ** level
    require(0 <= x < GRID // span and 0 <= z < GRID // span, f"tile outside corpus {tile}")
    return span


def page_owners(tiles):
    """Paint each half-open tile rectangle into a base-page bitmap."""
    pages = [None] * (GRID * GRID)
    for tile in tiles:
        _, x, z, _ = tile
        span = tile_span(tile)
        for row in range(z * span, (z + 1) * span):
            for col in range(x * span, (x + 1) * span):
                index = row * GRID + col
                prior = pages[index]
                if prior is not None:
                    raise ValueError(f"coverage overlap at {(col, row)} between {prior} and {tile}")
                pages[index] = tile
    if None in pages:
        row, col = divmod(pages.index(None), GRID)
        raise ValueError(f"coverage gap at {(col, row)}")
    return pages


def verify_cut(tiles):
    pages = page_owners(tiles)
    expected = dict.fromkeys(tiles, 0)
    for z in range(GRID):
        for x in range(GRID):
            here = pages[z * GRID + x]
            neighbors = []
            if x + 1 < GRID:
                neighbors.append((pages[z * GRID + x + 1], 2, 1))
            if z + 1 < GRID:
                neighbors.append((pages[(z + 1) * GRID + x], 8, 4))
            for other, side, opposite in neighbors:
                if here == other:
                    continue
                delta = other.level - here.level
                require(abs(delta) <= 1, f"2:1 violation between {here} and {other}")
                # Levels 0 and 1 already share the same sample spacing.
                if delta == 1 and here.level > 0:
                    expected[here] |= side
                if delta == -1 and other.level > 0:
                    expected[other] |= opposite
    for tile, mask in expected.items():
        require(tile.stitch == mask, f"{tile}: expected stitch mask {mask}")


def verify_draws(active, visible, near_visible, near_resident):
    near_tiles = {Tile(0, x, z, 0) for x, z in near_visible}
    page_owners(list(visible) + list(near_tiles))
    require(near_visible <= near_resident, "visible near owner has no GPU-confirmed coarse page")
    expected_near = {Tile(0, x, z, 0) for x, z in near_resident} & active
    require(near_tiles == expected_near, "wrong near draw ownership for active level-0 pages")
    require(visible == active - near_tiles, "visible overview draws disagree with active ownership")


def surface_sizes(tile):
    tile_span(tile)
    require(tile.level or not tile.stitch, "level-0 overview mesh cannot be stitched")
    cells = 32 if tile.level else 16
    boundary = 4 * cells
    vertices = boundary + (cells // 4 - 1) ** 2
    # Triangulated disk: T = 2V - B - 2. Each stitched side drops
    # every other boundary point from both V and B; its vertex bytes remain.
    skipped = (cells // 2) * tile.stitch.bit_count()
    triangles = 2 * vertices - boundary - skipped - 2
    # Each sample reserves 48 bytes of GPU data and 12 bytes for the shared
    # grid vertex. The shared grid has three u32 indices per triangle.
    return 18 * vertices, 60 * vertices + 12 * triangles


class OverviewTrace:
    def __init__(self, gpu_budget, read_budget):
        self.budgets = gpu_budget, read_budget
        self.reading = {}
        self.read_results = {}
        self.uploading = {}
        self.ready = {}
        self.ready_tiles = Counter()
        self.retired = {}
        self.confirmed_bytes = 0
        self.inflight_read_bytes = 0
        self.inflight_read_gpu = 0
        self.inflight_upload_gpu = 0
        self.peak_reserved = 0
        self.peak_reading = 0
        self.active = frozenset()
        self.visible = {}
        self.committed_visibility = {}
        self.shown_handles = set()
        self.near_resident = {}
        self.read_far = set()
        self.shown_far = set()
        self.released_far = set()
        self.reloaded_far = set()
        self.publish_count = 0
        self.ownership_count = 0
        self.hold_count = 0

    def apply(self, row):
        event = row["event"]
        require((row["space"], row["view"]) == (SPACE, "main"), "unexpected overview space or view")
        generation = int(row["generation"])
        require(generation > 0, f"{event}: invalid generation")
        if row["level"]:
            self.apply_tile(row, event, generation)
        else:
            require(event in {"target", "publish", "ownership", "hold"}, f"unexpected overview event {event}")
            self.hold_count += event == "hold"

        gpu_budget, read_budget = int(row["gpu_budget"]), int(row["read_budget"])
        for actual, expected in zip((gpu_budget, read_budget), self.budgets, strict=True):
            require(actual > 0 and (expected is None or expected == actual), "wrong overview budget")
        self.budgets = gpu_budget, read_budget
        confirmed = int(row["gpu_confirmed_bytes"])
        reserved = int(row["gpu_reserved_bytes"])
        reading = int(row["read_reserved_bytes"])
        require(confirmed == self.confirmed_bytes, f"{event}: overview confirmed bytes disagree with GPU lifecycle")
        # Read reservations cover pending results until upload resizes the
        # charge. Confirmed allocations stay charged through GPU retirement.
        pending = sum(gpu for gpu, _ in self.read_results.values())
        accounted = confirmed + self.inflight_read_gpu + pending + self.inflight_upload_gpu
        require(accounted <= reserved <= gpu_budget, f"{event}: invalid overview GPU reservation")
        if event in {"target", "hold", "publish"}:
            # The sole fixture room has no admitted queued jobs at these boundaries.
            require(reserved == accounted, f"{event}: unexplained overview reservation without queued work")
        require(reading == self.inflight_read_bytes <= read_budget, f"{event}: invalid overview read reservation")
        self.peak_reserved = max(self.peak_reserved, reserved)
        self.peak_reading = max(self.peak_reading, reading)

    def apply_tile(self, row, event, generation):
        tile = Tile(*(int(row[field]) for field in ("level", "tile_x", "tile_z", "stitch_mask")))
        key = generation, tile
        handle = row["material_handle"]
        gpu = int(row["tile_gpu_bytes"])
        logical = int(row["logical_bytes"])
        read = int(row["payload_bytes_read"])
        expected_logical, actual_gpu = surface_sizes(tile)
        require(gpu >= actual_gpu and logical == expected_logical, f"{event} {tile}: invalid costs")
        if event not in {"request", "read", "discard"}:
            require(gpu == actual_gpu, f"{event} {tile}: wrong GPU surface size")
        require(read == (logical if event == "read" else 0), f"{event} {tile}: expected one cooked payload read")
        require(bool(handle) == (event not in {"request", "read", "discard"}),
                f"{event} {tile}: invalid material handle")
        allocation = key, gpu, logical
        if event == "request":
            require(key not in self.reading and key not in self.read_results and key not in self.uploading,
                    f"{tile}: duplicate request")
            self.reading[key] = gpu, logical
            self.inflight_read_gpu += gpu
            self.inflight_read_bytes += logical
        elif event == "read":
            require(self.reading.pop(key, None) == (gpu, logical), f"{tile}: read without the matching request")
            self.inflight_read_gpu -= gpu
            self.inflight_read_bytes -= logical
            self.read_results[key] = gpu, logical
            if tile.level > 0:
                self.read_far.add(tile)
        elif event == "discard":
            require(self.read_results.pop(key, None) == (gpu, logical),
                    f"{tile}: discard without a matching read")
        elif event == "uploaded":
            estimate, requested_logical = self.read_results.pop(key, (0, 0))
            require(gpu <= estimate and logical == requested_logical,
                    f"{tile}: upload without a matching read reservation")
            self.uploading[key] = handle, gpu, logical
            self.inflight_upload_gpu += gpu
        elif event == "gpu_ready":
            require(self.uploading.pop(key, None) == (handle, gpu, logical),
                    f"{tile}: GPU ready without a matching upload")
            self.inflight_upload_gpu -= gpu
            require(handle not in self.ready and handle not in self.retired, f"{tile}: duplicate GPU handle")
            self.ready[handle] = allocation
            self.ready_tiles[tile] += 1
            self.confirmed_bytes += gpu
        elif event == "show":
            require(self.ready.get(handle) == allocation and tile not in self.visible, f"{tile}: show without a unique ready surface")
            self.visible[tile] = handle
            if tile.level > 0:
                self.shown_far.add(tile)
                self.shown_handles.add(handle)
                if tile in self.released_far:
                    self.reloaded_far.add(tile)
        elif event == "hide":
            require(self.ready.get(handle) == allocation and self.visible.pop(tile, None) == handle,
                    f"{tile}: hide without its shown surface")
        elif event == "retire":
            require(self.ready.pop(handle, None) == allocation and self.visible.get(tile) != handle,
                    f"{tile}: retire without a hidden GPU-confirmed surface")
            self.retired[handle] = allocation
            self.ready_tiles[tile] -= 1
            if not self.ready_tiles[tile]:
                del self.ready_tiles[tile]
        elif event == "gpu_release":
            require(self.retired.pop(handle, None) == allocation, f"{tile}: release without matching retirement")
            self.confirmed_bytes -= gpu
            if handle in self.shown_handles:
                self.shown_handles.remove(handle)
                self.released_far.add(tile)
        else:
            raise ValueError(f"unexpected overview event {event}")

    def snapshot(self, row, near):
        event = row["event"]
        active = frozenset(coordinates(row["active_keys"], Tile))
        visible = coordinates(row["overview_keys"], Tile)
        near_visible = coordinates(row["near_keys"], near_coordinate)
        require(
            (len(active), len(visible), len(near_visible), len(near.live))
            == tuple(int(row[key]) for key in ("active_tiles", "visible_overview", "visible_near", "resident_near")),
            f"{event}: ownership roster disagrees with reported counts",
        )
        require(visible == self.visible.keys(), f"{event}: overview roster disagrees with show/hide replay")
        require(active <= self.ready_tiles.keys(), f"{event}: active tile lacked a GPU-confirmed mesh")
        if event == "publish":
            require(active != self.active, "publication repeated an unchanged cut")
            require(len(active) == int(row["target_tiles"]), "publication did not reach its target count")
            verify_cut(active)
            self.publish_count += 1
        else:
            require(active == self.active, "active cut changed outside of publication")
            self.ownership_count += 1
        verify_draws(active, visible, near_visible, near.live.keys())
        if event == "publish":
            self.active = active
        self.committed_visibility = self.visible.copy()
        self.near_resident = near.live.copy()


def verify_overview(folder, laps, near_budget, gpu_budget, read_budget, require_reload):
    trace = OverviewTrace(gpu_budget, read_budget)
    near = Residency(read_rows(folder / "terrain.csv"), near_budget)
    batches = groupby(overview_rows(folder), key=lambda row: int(row["frame"]))
    pending = next(batches, None)
    cuts_per_leg = [set() for _ in range(2 * laps + 1)]
    columns_per_leg = [set() for _ in cuts_per_leg]
    last_cut = [None] * len(cuts_per_leg)
    frame_count = first_publication = 0
    validated_frames = 0
    for frame, flight in enumerate(read_rows(folder / "flight.csv"), 1):
        frame_count = frame
        near.advance(frame)
        snapshots = 0
        try:
            if pending and pending[0] == frame:
                for row in pending[1]:
                    trace.apply(row)
                    if row["event"] in {"publish", "ownership"}:
                        trace.snapshot(row, near)
                        snapshots += 1
                pending = next(batches, None)
            if trace.active:
                if not first_publication:
                    first_publication = frame
                require(snapshots <= 1, "multiple ownership commits in one flight frame")
                require(trace.visible == trace.committed_visibility, "draws changed without an ownership commit")
                require(near.live == trace.near_resident, "near residency changed without an ownership commit")
                require(trace.active <= trace.ready_tiles.keys(), "active tile lost its GPU-confirmed mesh")
                validated_frames += 1
                leg = int(flight["leg"])
                if leg and trace.active is not last_cut[leg]:
                    levels = {tile.level for tile in trace.active}
                    if 0 in levels and len(levels) > 1:
                        cuts_per_leg[leg].add(trace.active)
                        columns_per_leg[leg].add(math.floor(float(flight["actual_x"]) / PAGE_WIDTH))
                    last_cut[leg] = trace.active
        except ValueError as error:
            raise ValueError(f"overview frame {frame}: {error}") from error
    require(pending is None, "overview trace extends beyond the flight")
    require(first_publication and validated_frames == frame_count - first_publication + 1,
            "complete coverage did not persist after first publication")
    require(all(len(cuts) >= 2 for cuts in cuts_per_leg[1:]) and all(len(columns) >= 2 for columns in columns_per_leg[1:]),
            "each leg must see changing, mixed-level cuts at multiple camera columns")
    require(trace.shown_far and trace.shown_far <= trace.read_far, "no loaded far overview draw")
    require(trace.released_far, "no visible far tile completed retirement and allocator release")
    require(not require_reload or trace.reloaded_far, "no far tile was shown again after allocator release")
    print(f"{trace.publish_count} publications, {trace.ownership_count} ownership updates and "
          f"{validated_frames} frames with full published ownership from frame {first_publication}")
    print(f"Distinct mixed-level cuts per leg: {', '.join(str(len(cuts)) for cuts in cuts_per_leg[1:])}")
    print(f"{len(trace.shown_far)} far tile variants shown, {len(trace.released_far)} released, "
          f"{len(trace.reloaded_far)} shown again after release")
    print(f"Peak overview reserved GPU {trace.peak_reserved}/{trace.budgets[0]} bytes, "
          f"read {trace.peak_reading}/{trace.budgets[1]} bytes, {trace.hold_count} holds")
    return first_publication


def capture_frames(folder, near_budget):
    frames = enumerate(read_rows(folder / "flight.csv"), 1)
    following = next(frames, None)
    previous = None
    near = Residency(read_rows(folder / "terrain.csv"), near_budget)
    for event in read_rows(folder / "flight_events.csv"):
        leg = int(event["leg"])
        if event["event"] != "readback" or not leg:
            continue
        elapsed = float(event["elapsed_ms"])
        while following and float(following[1]["elapsed_ms"]) <= elapsed:
            previous = following
            following = next(frames, None)
        require(previous is not None, f"leg {leg}: readback precedes flight frames")
        frame, row = previous
        actual = pose(row, "actual")
        require(int(row["leg"]) == leg and actual[:3] == (256, 14, 260),
                f"leg {leg}: capture time lacks a midpoint camera sample")
        near.advance(frame)
        yield leg, frame, actual, float(row["speed"]), set(near.live)


def verify_ground_frustum(camera, size):
    """Bound every midpoint ray using the original terrain generator's height floor."""
    x, y, z, qx, qy, qz, qw = camera
    require(math.isclose(qx*qx + qy*qy + qz*qz + qw*qw, 1, abs_tol=1e-5), "invalid camera quaternion")
    right = (1 - 2*(qy*qy + qz*qz), 2*(qx*qy + qw*qz), 2*(qx*qz - qw*qy))
    up = (2*(qx*qy - qw*qz), 1 - 2*(qx*qx + qz*qz), 2*(qy*qz + qw*qx))
    forward = (-2*(qx*qz + qw*qy), -2*(qy*qz - qw*qx), -1 + 2*(qx*qx + qy*qy))
    half_height = math.tan(math.pi / 8)  # PerspectiveProjection default vertical FOV is pi / 4.
    half_width = half_height * size[0] / size[1]
    for u in (-half_width, half_width):
        for v in (-half_height, half_height):
            dx, dy, dz = (f + u*r + v*a for f, r, a in zip(forward, right, up, strict=True))
            require(dy < 0, "midpoint capture includes rays above the terrain horizon")
            # Terrain heights exceed -(63*56/256 + 18/8) > -17, including coarse triangles.
            step = (-17 - y) / dy
            require(
                0 < x + step*dx < GRID*PAGE_WIDTH and 0 < z + step*dz < GRID*PAGE_WIDTH,
                "midpoint camera frustum reaches the corpus edge",
            )


def clear_pixels(folder, name, size):
    with Image.open(folder / name) as image:
        require(image.size == size and image.format == "PNG", f"{name}: wrong PNG dimensions or format")
        red, green, blue = ImageChops.difference(image.convert("RGB"), Image.new("RGB", size, CLEAR)).split()
        return ImageChops.lighter(ImageChops.lighter(red, green), blue).histogram()[0]


def verify_readbacks(enabled, disabled, size, near_budget, first_publication):
    full_window = {(x, z) for x in range(30, 35) for z in range(30, 35)}
    full_baseline = matched = enabled_frames = 0
    pixels = math.prod(size)
    disabled_frames = capture_frames(disabled, near_budget)
    for leg, frame, camera, speed, _ in capture_frames(enabled, near_budget):
        enabled_frames += 1
        require(frame > first_publication, f"leg {leg}: readback preceded confirmed overview publication")
        verify_ground_frustum(camera, size)
        name = f"leg-{leg:02}-{direction(leg)}.png"
        on_clear = clear_pixels(enabled, name, size)
        require(on_clear == 0, f"{name}: enabled readback has {on_clear} clear pixels inside the corpus")
        off = next(disabled_frames, None)
        if off is None:
            print(f"{name} clear pixels: enabled {on_clear}/{pixels}")
            continue
        off_leg, _, off_camera, off_speed, off_pages = off
        require((leg, camera, speed) == (off_leg, off_camera, off_speed), f"leg {leg}: A/B camera or speed differs")
        off_clear = clear_pixels(disabled, name, size)
        require(off_clear >= pixels * 0.01, f"{name}: disabled window exposes less than 1% clear background")
        full_baseline += off_pages == full_window
        matched += 1
        print(f"{name} clear pixels: disabled {off_clear}/{pixels} ({off_clear/pixels:.2%}), "
              f"enabled {on_clear}/{pixels}, disabled resident near pages {len(off_pages)}")
    require(next(disabled_frames, None) is None, "disabled run has unmatched readbacks")
    require(full_baseline > 0, "no disabled midpoint readback had the full 5x5 near window")
    print(f"{matched} matched A/B midpoint pairs, {enabled_frames} enabled midpoint readbacks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("enabled", type=Path)
    parser.add_argument("disabled", type=Path)
    parser.add_argument("--laps", type=int, default=2, help="enabled flight laps")
    parser.add_argument("--disabled-laps", type=int, help="disabled flight laps, defaults to --laps")
    parser.add_argument("--resolution", default="960x600")
    parser.add_argument("--gpu-budget", type=int, help="expected near terrain budget in bytes")
    parser.add_argument("--overview-gpu-budget", type=int)
    parser.add_argument("--overview-read-budget", type=int)
    parser.add_argument("--minimum-seconds", type=float, default=0,
                        help="minimum enabled duration, scaled by lap count for the disabled run")
    parser.add_argument("--require-overview-reload", action="store_true")
    args = parser.parse_args()
    if args.laps < 1:
        parser.error("--laps must be positive")
    disabled_laps = args.laps if args.disabled_laps is None else args.disabled_laps
    if not 1 <= disabled_laps <= args.laps:
        parser.error("--disabled-laps must be positive and at most --laps")
    try:
        size = tuple(map(int, args.resolution.lower().split("x")))
        require(len(size) == 2 and all(side > 0 for side in size), "expected a positive WxH resolution")
        require(args.enabled.resolve() != args.disabled.resolve(), "choose two independent flight runs")
        require(next(overview_rows(args.disabled), None) is None, "disabled run scheduled overview work")
        near_budget = args.gpu_budget
        if near_budget is None:
            near_budget = int(next(read_rows(args.enabled / "flight.csv"))["gpu_budget"])
        for run, folder, laps in (("Enabled", args.enabled, args.laps), ("Disabled", args.disabled, disabled_laps)):
            print(f"{run} near terrain flight")
            _, _, duration = verify_events(folder, laps, size, args.minimum_seconds * (laps / args.laps))
            verify_frames(folder, laps, near_budget, False)
            print(f"{run} flight completed {laps} laps in {duration:.3f}s")
        first_publication = verify_overview(
            args.enabled, args.laps, near_budget, args.overview_gpu_budget,
            args.overview_read_budget, args.require_overview_reload,
        )
        verify_readbacks(args.enabled, args.disabled, size, near_budget, first_publication)
    except (OSError, ValueError, KeyError, TypeError, StopIteration, csv.Error) as error:
        parser.exit(1, f"terrain overview verification failed: {error}\n")


if __name__ == "__main__":
    main()
