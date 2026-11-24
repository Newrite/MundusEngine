"""Verify large terrain editor captures against raw viewer and GPU ledgers."""

import argparse
from collections import defaultdict
import csv
import itertools
import json
import math
from pathlib import Path
import re
import struct

from PIL import Image, ImageChops

from verify_terrain_flight import FULL_COARSE_BYTES, SPACE, percentiles, require
from verify_terrain_overview import (
    CLEAR, Tile, coordinates, near_coordinate, overview_rows, verify_cut, verify_draws,
)

USER_LAYER = Path("world/portal-lab/edits.json")
SOURCE_SCENE = Path("world/portal-lab/terrain-corpus.json")
SEAM = ((31, 32), (32, 32))
FAR = Tile(1, 17, 18, 2)
EPOCH = 2

# World X/Z, authored brush radius, and height increment.
BRUSHES = {"near": (256., 260., 1.5, 4.), "far": (280., 296., 34., 10.)}
EYES = {
    "near": ((254., 7., 260.), (256., -1., 260.)),
    "far": ((254., 28., 260.), (280., 4., 296.)),
    "away": ((244., 7., 260.), (246., -1., 260.)),
}
OWNER_FIELDS = {
    ("coarse", 0, 31, 32, 0): "west_coarse",
    ("coarse", 0, 32, 32, 0): "east_coarse",
    ("overview", *FAR): "far_material",
}
POSE_FIELDS = ("x", "y", "z", "qx", "qy", "qz", "qw")


def rows(path):
    with path.open(newline="", encoding="utf-8") as handle:
        reader = csv.DictReader(handle, strict=True)
        for row in reader:
            require(None not in row and None not in row.values(),
                    f"{path.name}: malformed row {reader.line_num}")
            yield row


def group_frames(records, name):
    result = defaultdict(list)
    prior = 0
    for row in records:
        frame = int(row["frame"])
        require(0 < frame >= prior, f"{name}: frames out of order")
        prior = frame
        result[frame].append(row)
    return result


def f32(number):
    return struct.unpack("<f", struct.pack("<f", number))[0]


def load_source(path):
    with (path / SOURCE_SCENE).open(encoding="utf-8") as file:
        scene = json.load(file)
    terrain = scene["terrain"]
    require(scene["space"] == SPACE and scene["version"] == 8, "wrong original terrain scene")
    require((terrain["origin"], terrain["spacing"], terrain["dimensions"])
            == ([0., 0.], .5, [1025, 1025]), "wrong terrain lattice")
    source = terrain["samples"]
    require(len(source) == 1025 ** 2, "wrong original source sample count")
    heights, updates = {}, {}
    for view, (x, z, radius, delta) in BRUSHES.items():
        heights[view] = f32(source[int(2 * z) * 1025 + int(2 * x)]["height"])
        xs = range(int(2 * (x - radius)), int(2 * (x + radius)) + 1)
        zs = range(int(2 * (z - radius)), int(2 * (z + radius)) + 1)
        for iz in zs:
            for ix in xs:
                distance = math.hypot(x - ix / 2, z - iz / 2)
                if distance >= radius:
                    continue
                prior = source[iz * 1025 + ix]
                updated = f32(f32(prior["height"]) + delta * (1 - distance / radius))
                if updated != f32(prior["height"]):
                    require((ix, iz) not in updates, "proof brushes overlap")
                    updates[ix, iz] = (updated, prior["material"])
    return heights, updates


def verify_layer(live_path, held_path, updates):
    saved = (live_path / USER_LAYER).read_bytes()
    require(saved == (held_path / USER_LAYER).read_bytes(), "held and live saves differ")
    layer = json.loads(saved)
    require((layer["version"], layer["world"], layer["placements"], layer["portals"])
            == (7, SPACE, [], []), "wrong authoring save")
    samples = {}
    for entry in layer["terrain_samples"]:
        coordinate = tuple(entry["coordinate"])
        require(entry["space"] == SPACE and coordinate not in samples, "invalid sparse sample")
        samples[coordinate] = f32(entry["sample"]["height"]), entry["sample"]["material"]
    require(samples.keys() == updates.keys(), "save did not contain the exact brush footprint")
    for coordinate, (height, material) in samples.items():
        expected_height, expected_material = updates[coordinate]
        require(abs(height - expected_height) <= 2e-6 and material == expected_material,
                f"wrong saved sample at {coordinate}")
    print(f"Identical live and held sparse layers contain {len(samples)} changed samples.")


def dot(a, b):
    return sum(x * y for x, y in zip(a, b, strict=True))


def cross(a, b):
    x, y, z = a
    u, v, w = b
    return y * w - z * v, z * u - x * w, x * v - y * u


def normalize(vector):
    length = math.sqrt(dot(vector, vector))
    return tuple(value / length for value in vector)


def difference(a, b):
    return tuple(x - y for x, y in zip(a, b, strict=True))


def camera_axes(view):
    eye, look = EYES[view]
    forward = normalize(difference(look, eye))
    right = normalize(cross(forward, (0., 1., 0.)))
    return eye, right, cross(right, forward), forward


def rotate(vector, quaternion):
    axis, scalar = quaternion[:3], quaternion[3]
    doubled = tuple(2 * value for value in cross(axis, vector))
    perpendicular = cross(axis, doubled)
    return tuple(v + scalar * d + p for v, d, p in zip(vector, doubled, perpendicular, strict=True))


def verify_pose(frame, view):
    actual = tuple(float(frame[field]) for field in POSE_FIELDS)
    eye, right, up, forward = camera_axes(view)
    rotation = actual[3:]
    require(actual[:3] == eye and abs(dot(rotation, rotation) - 1) < 1e-5,
            f"{frame['checkpoint']}: wrong camera position or rotation")
    for local, expected in zip(((1., 0., 0.), (0., 1., 0.), (0., 0., -1.)),
                               (right, up, forward), strict=True):
        require(max(abs(v) for v in difference(rotate(local, rotation), expected)) < 1e-5,
                f"{frame['checkpoint']}: wrong camera orientation")


def target_crop(view, height, size):
    # Bevy's default perspective projection has a 45 degree vertical field of view.
    eye, right, up, forward = camera_axes(view)
    x, z, radius, delta = BRUSHES[view]
    width, image_height = size
    focus = image_height / (2 * math.tan(math.pi / 8))
    # Sample the brush interior at both elevations. The center alone projects
    # along one screen column and can miss visible changes along the seam.
    extent = min(radius / 4, 2.)
    points = itertools.product((x - extent, x + extent), (height, height + delta),
                               (z - extent, z + extent))
    positions = []
    for point in points:
        ray = difference(point, eye)
        depth = dot(ray, forward)
        require(depth > 0., f"{view}: brush is behind the camera")
        positions.append((width / 2 + focus * dot(ray, right) / depth,
                          image_height / 2 - focus * dot(ray, up) / depth))
    xs, ys = zip(*positions, strict=True)
    padding = max(5, math.ceil(image_height * .022))
    crop = (math.floor(min(xs)) - padding, math.floor(min(ys)) - padding,
            math.ceil(max(xs)) + padding, math.ceil(max(ys)) + padding)
    require(0 <= crop[0] < crop[2] <= width and 0 <= crop[1] < crop[3] <= image_height,
            f"{view}: projected brush footprint left the readback")
    return crop


def open_patch(path, view, height, size):
    with Image.open(path) as image:
        require(image.format == "PNG" and image.size == size, f"wrong PNG size or format for {path}")
        patch = image.convert("RGB").crop(target_crop(view, height, size))
    area = patch.width * patch.height
    colors = patch.getcolors(maxcolors=area)
    require(len(colors) >= 16 and sum(count for count, color in colors if color == CLEAR) < area * .05,
            f"{path.name}: projected edit region has no terrain detail")
    return patch


def changed_pixels(first, second, tolerance):
    red, green, blue = ImageChops.difference(first, second).split()
    maximum = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    return sum(maximum.histogram()[tolerance + 1:])


def require_visible_edit(before, after, view):
    count = changed_pixels(before, after, 4)
    width, height = before.size
    require(count >= max(12, math.ceil(width * height * .03)),
            f"{view}: the projected edit region did not change")
    return count


def require_matching_pixels(expected, actual, label):
    require(actual.size == expected.size and changed_pixels(expected, actual, 2) == 0,
            f"{label}: projected terrain differs")


def phase_for(checkpoint):
    if checkpoint.startswith("live-"):
        return EPOCH, EPOCH, "idle"
    if checkpoint.startswith("held-"):
        return EPOCH, 0, "held"
    return 0, 0, "idle"


def phase(row):
    return int(row["epoch"]), int(row["published"]), row["phase"]


def verify_capture_window(frames, requested, readback, checkpoint):
    first, last = requested, readback
    require(last > first >= 3, f"{checkpoint}: no asynchronous readback window")
    view = checkpoint.rsplit("-", 1)[1]
    for number in range(first - 2, last + 1):
        frame = frames[number]
        require(frame["checkpoint"] == checkpoint and phase(frame) == phase_for(checkpoint),
                f"{checkpoint}: readback joined to the wrong edit phase")
        verify_pose(frame, view)
        ids = ("far_material",) if view == "far" else ("west_fine", "east_fine")
        visible = ("far_visible",) if view == "far" else ("west_visible", "east_visible")
        require(all(frame[field] and frame[field] == frames[first][field] for field in ids)
                and all(frame[field] == "true" for field in visible),
                f"{checkpoint}: the relevant terrain binding changed or was not visible")


def validate_frames(folder, mode, near_budget, overview_budget):
    frames = {}
    previous = 0.
    first_covered = None
    for frame in rows(folder / "large-terrain-edit-frames.csv"):
        number = int(frame["frame"])
        elapsed, interval, update = (float(frame[k]) for k in
                                     ("elapsed_ms", "frame_interval_ms", "terrain_update_ms"))
        require(number == len(frames) + 1, "route omitted a streaming frame")
        require(all(map(math.isfinite, (elapsed, interval, update))) and 0 <= previous <= elapsed
                and interval >= 0 and update >= 0, "invalid route frame times")
        if previous:
            require(abs(elapsed - previous - interval) <= .002, "frame interval disagrees with timestamp")
        previous = elapsed
        validate_budget(frame, "near_reserved", "near_budget", near_budget)
        validate_budget(frame, "overview_reserved", "overview_budget", overview_budget)
        coarse, fine = int(frame["coarse"]), int(frame["fine"])
        require(0 <= fine <= coarse <= 25, "terrain escaped its streaming window")
        required, confirmed = int(frame["required"]), int(frame["confirmed"])
        require(required in {0, 9} and 0 <= confirmed <= required,
                "editor demanded more than its 3×3 coverage core")
        ready = frame["room_ready"] == "true" and required == confirmed == 9
        if ready and first_covered is None:
            first_covered = number
        require(first_covered is None or ready, f"frame {number}: lost local coverage")
        require(mode != "held" or phase(frame)[1] == 0, "held route published an edit")
        frames[number] = frame
    require(first_covered is not None, "no confirmed local startup")
    return frames, first_covered


def validate_budget(row, reserved_field, budget_field, limit):
    actual = int(row[reserved_field])
    require(int(row[budget_field]) == limit and 0 <= actual <= limit,
            f"frame {row['frame']}: invalid {budget_field} ({actual}/{limit})")


def expected_milestones(mode):
    milestones = [("startup-coverage", None), ("startup-mixed-cut", None)]
    def captures(name):
        return [(event, f"{name}.png") for event in ("capture-requested", "readback")]

    if mode == "capture":
        milestones += captures("capture-near") + captures("capture-far")
    else:
        milestones += captures("before-near") + captures("before-far")
        milestones += [("applied", None), ("saved", None)]
        if mode == "held":
            milestones.append(("moved", None))
        milestones += captures(f"{mode}-near") + captures(f"{mode}-far")
    return milestones + [("completed", None)]


def verify_milestones(folder, mode, input_type, size, frames, first_covered):
    opened, *events = rows(folder / "large-terrain-edit-events.csv")
    require((opened["event"], opened["mode"], opened["input"], opened["frame"])
            == ("opened", mode, input_type, "0"), "unexpected viewer input or route mode")
    require([(row["event"], row["filename"] or None) for row in events] == expected_milestones(mode),
            "missing, stale or reordered capture milestones")
    opened_ms = float(opened["elapsed_ms"])
    require(0 < opened_ms <= float(frames[first_covered]["elapsed_ms"]),
            "input did not open before confirmed local startup")
    prior = first_covered
    milestones, captures = {"input-open-ms": opened_ms}, {}
    for row in events:
        number = int(row["frame"])
        event, name = row["event"], row["filename"]
        require(number >= prior, "milestones ran backward in time")
        prior = number
        frame = frames[number]
        require((row["elapsed_ms"], row["checkpoint"]) == (frame["elapsed_ms"], frame["checkpoint"]),
                f"{event}: milestone did not join to the recorded frame")
        if event == "capture-requested":
            milestones[name] = number
        elif event == "readback":
            require((int(row["width"]), int(row["height"])) == size, f"{name}: wrong readback size")
            require(frame["checkpoint"] == Path(name).stem, f"{name}: wrong checkpoint")
            verify_capture_window(frames, milestones[name], number, Path(name).stem)
            captures[name] = milestones[name]
        else:
            milestones[event] = number
    require(milestones["startup-coverage"] == first_covered and milestones["completed"] == len(frames),
            "startup or completion milestone disagrees with the frames")
    if mode != "capture":
        applied, saved = (frames[milestones[key]] for key in ("applied", "saved"))
        verify_pose(applied, "near")
        require(phase(applied) == (0, 0, "idle")
                and phase(saved) == phase_for(f"{mode}-near"), "save did not follow the requested edit")
        if mode == "held":
            moved = frames[milestones["moved"]]
            require(phase(moved) == phase_for("held-near"), "motion did not succeed while held")
            verify_pose(moved, "away")
    return milestones, captures


def product(row):
    return row["kind"], *(int(row[k]) for k in ("level", "x", "z", "mask"))


def verify_transaction(mode, frames, milestones, events, near_budget, overview_budget):
    if mode == "capture":
        require(not events and all(phase(row) == (0, 0, "idle") for row in frames.values()),
                "capture-only readbacks contain a live edit")
        return {}, 0

    applied, saved = (milestones[key] for key in ("applied", "saved"))
    grouped = defaultdict(list)
    for row in events:
        require(row["space"] == SPACE and int(row["epoch"]) == EPOCH
                and applied < int(row["frame"]) <= len(frames), "wrong live edit generation or frame")
        validate_budget(row, "near_reserved", "near_budget", near_budget)
        validate_budget(row, "overview_reserved", "overview_budget", overview_budget)
        grouped[row["event"]].append(row)
    require(len(grouped["begin"]) == 1 and int(grouped["begin"][0]["frame"]) == applied + 1
            and not grouped["failed"], "paired brush edit did not begin in one epoch")
    reads = sum(int(row["sample_reads"]) for row in events)
    require(0 < reads < 1025 ** 2, "lost sample-read accounting or scanned the full terrain")
    require(set(OWNER_FIELDS) <= {product(row) for row in grouped["changed"]},
            "capture plan missed an edited terrain owner")
    if mode == "held":
        holds = grouped["hold_overview"]
        require(holds and min(int(row["frame"]) for row in holds) <= saved
                and not any(grouped[key] for key in ("reserve", "gpu_ready", "replace", "commit")),
                "overview pressure allowed a partial reservation or publication")
        require(all(int(row["frame"]) > saved for row in grouped["hold_near"]),
                "near pressure masked the initial overview hold")
        for number in range(applied, milestones["moved"]):
            frame = frames[number]
            for field in OWNER_FIELDS.values():
                require(frame[field] == frames[applied][field], "held edit changed a visible owner")
        return {}, reads

    require(len(grouped["commit"]) == len(grouped["reserve"]) == 1
            and not any(grouped[key] for key in ("hold_near", "hold_overview", "discard", "replan")),
            "stationary edit did not reserve and publish exactly once")
    commit = int(grouped["commit"][0]["frame"])
    reserve = int(grouped["reserve"][0]["frame"])
    require(applied < reserve <= commit <= saved and phase(frames[commit]) == (EPOCH, EPOCH, "idle"),
            "commit was not observed in the matching viewer frame")
    require(int(grouped["commit"][0]["published"]) == EPOCH
            and all(int(row["published"]) == 0 for row in events if row["event"] != "commit"),
            "transaction exposed a premature publication epoch")

    changed = {product(row): row for row in grouped["changed"]}
    ready = {product(row): row for row in grouped["gpu_ready"]}
    replaced = {product(row): row for row in grouped["replace"]}
    require(len(changed) == len(grouped["changed"]) and len(ready) == len(grouped["gpu_ready"])
            and len(replaced) == len(grouped["replace"]), "duplicate edit product in one transaction")
    require(replaced.keys() == changed.keys()
            and ready.keys() == {key for key in replaced if key[0] != "fine"}
            and OWNER_FIELDS.keys() <= replaced.keys(), "half-published transaction or missing GPU ack")
    for key, row in replaced.items():
        require(int(row["frame"]) == commit and row["old_handle"] and row["new_handle"]
                and row["old_handle"] != row["new_handle"]
                and re.fullmatch(r"[0-9a-f]{64}", row["source_hash"])
                and all(row[field] == changed[key][field] for field in ("old_handle", "source_hash")),
                f"{key}: stale or non-atomic replacement")
        if key in ready:
            ack = ready[key]
            require(reserve <= int(ack["frame"]) <= commit and all(
                row[field] == ack[field] for field in ("old_handle", "new_handle", "source_hash")),
                f"{key}: replacement did not use its GPU-confirmed generation")
    for key, field in OWNER_FIELDS.items():
        row = replaced[key]
        for number in range(applied, len(frames) + 1):
            expected = row["old_handle"] if number < commit else row["new_handle"]
            require(frames[number][field] == expected,
                    f"frame {number}: {field} disagrees with atomic commit at frame {commit}")
    for number in range(applied, commit):
        require(phase(frames[number])[1] == 0, f"frame {number}: early publication")
    return replaced, reads


class Ledgers:
    """Replay independently emitted allocator events, draw keys and handle lifetimes."""

    def __init__(self, folder, budgets, input_type):
        self.near = group_frames(rows(folder / "terrain.csv"), "terrain")
        self.overview = group_frames(overview_rows(folder), "overview")
        self.budgets = budgets
        self.authored = input_type == "authoring"
        self.ready = set(), set()
        self.retired = set(), set()
        self.coarse = {}
        self.fine = {}
        self.far = {}
        self.active = set()
        self.near_draws = set()
        self.overview_draws = set()
        self.first_mixed = None
        self.costs = {}, {}
        self.peaks = [0, 0]
        self.reads = [0, 0]

    def allocation(self, ledger, event, handle, identity, cost):
        ready, retired = self.ready[ledger], self.retired[ledger]
        allocation = identity, handle
        if event == "gpu_ready":
            require(handle and allocation not in ready and allocation not in retired,
                    f"{identity}: duplicate GPU ready")
            ready.add(allocation)
            require(cost > 0, f"{identity}: confirmed allocation has no bytes")
            self.costs[ledger][allocation] = cost
        elif event in {"retire", "edit_retire", "discard"} and allocation in ready:
            ready.remove(allocation)
            retired.add(allocation)
        elif event == "gpu_release":
            require(handle and allocation in retired, f"{identity}: GPU release without retirement")
            retired.remove(allocation)

    def budget(self, index, row):
        validate_budget(row, "gpu_reserved_bytes", "gpu_budget", self.budgets[index])
        self.peaks[index] = max(self.peaks[index], int(row["gpu_reserved_bytes"]))
        if row["event"] == "read":
            actual = int(row["payload_bytes_read"])
            require(actual == 0 if self.authored else actual > 0,
                    f"unexpected VFS reads from {'authoring' if self.authored else 'cooked'} terrain")
            self.reads[index] += actual
        require(row["space"] == SPACE and row["event"] not in {"failed", "read_unmeasured"},
                "wrong space or failed terrain load in raw ledger")

    def near_step(self, row, replacements):
        self.budget(0, row)
        event, lod, handle = (row[key] for key in ("event", "lod", "material_handle"))
        coord = int(row["page_x"]), int(row["page_z"])
        identity = lod, coord
        self.allocation(0, event, handle, identity, int(row['page_gpu_bytes']))
        resident = self.coarse if lod == "coarse" else self.fine
        if event == "attach":
            require((identity, handle) in self.ready[0] and coord not in resident,
                    f"{identity}: attachment lacks a unique confirmed handle")
            resident[coord] = handle
        elif event == "retire" and resident.get(coord) == handle:
            del resident[coord]
        elif event == "edit_retire":
            key = lod, 0, *coord, 0
            tx = replacements[key]
            require(lod == "coarse" and resident.get(coord) == handle == tx["old_handle"]
                    and ((lod, coord), tx["new_handle"]) in self.ready[0],
                    f"{identity}: near ledger lacks the confirmed replacement")
            resident[coord] = tx["new_handle"]

    def overview_step(self, row):
        self.budget(1, row)
        event, handle = row["event"], row["material_handle"]
        if row["level"]:
            tile = Tile(*(int(row[key]) for key in ("level", "tile_x", "tile_z", "stitch_mask")))
            self.allocation(1, event, handle, tile, int(row['tile_gpu_bytes']))
            if event == "show":
                require((tile, handle) in self.ready[1] and tile not in self.far,
                        f"{tile}: show without a unique confirmed handle")
                self.far[tile] = handle
            elif event == "hide":
                require(self.far.pop(tile, None) == handle, f"{tile}: hide without its shown handle")
        elif event in {"publish", "ownership"}:
            active = coordinates(row["active_keys"], Tile)
            if event == "publish":
                require(active != self.active, "overview published the same cut twice")
                verify_cut(active)
                self.active = active
            else:
                require(active == self.active, "overview changed keys without a topology publication")
            if self.first_mixed is None and 0 in {tile.level for tile in active} and FAR in active:
                self.first_mixed = int(row["frame"])
            self.near_draws = coordinates(row["near_keys"], near_coordinate)
            self.overview_draws = coordinates(row["overview_keys"], Tile)
            verify_draws(active, self.overview_draws, self.near_draws, self.coarse.keys())

    def verify_replacement_frame(self, frame, near, overview, replacements):
        near_events = {(row["event"], row["lod"], int(row["page_x"]), int(row["page_z"]),
                        row["material_handle"]) for row in near}
        far_events = {
            (row["event"], Tile(*(int(row[key]) for key in ("level", "tile_x", "tile_z", "stitch_mask"))),
             row["material_handle"]) for row in overview if row["level"]
        }
        for (kind, level, x, z, mask), tx in replacements.items():
            old, new = tx["old_handle"], tx["new_handle"]
            if kind == "overview":
                tile = Tile(level, x, z, mask)
                require(("retire", tile, old) in far_events,
                        f"frame {frame}: far ledger missed retirement of replaced tile {tile}")
                if tile in self.far:
                    require(self.far[tile] == old and
                            {("hide", tile, old), ("show", tile, new)} <= far_events,
                            f"frame {frame}: far ledger missed an atomic switch of {tile}")
            elif kind == "coarse":
                require(("edit_retire", kind, x, z, old) in near_events,
                        f"frame {frame}: near ledger missed replacement at {(x, z)}")
            else:
                require({("retire", kind, x, z, old), ("downgrade", "coarse", x, z, new)} <= near_events,
                        f"frame {frame}: stale fine mesh at {(x, z)}")

    def verify_admission(self, rows, inspected):
        for row in rows:
            event = row["event"]
            if event in {"begin", "replan"}:
                inspected.clear()
            elif event == "changed":
                inspected[product(row)] = row["old_handle"]
            elif event in {"reserve", "hold_overview"}:
                near = sum(self.costs[0][((kind, (x, z)), old)]
                           for (kind, _, x, z, _), old in inspected.items() if kind == "coarse")
                overview = sum(self.costs[1][(Tile(*key[1:]), old)]
                               for key, old in inspected.items() if key[0] == "overview")
                require(near > 0 and overview > 0, "edit admission skipped a GPU ledger")
                reserved_near, reserved_overview = (int(row[field]) for field in
                                                    ("near_reserved", "overview_reserved"))
                if event == "hold_overview":
                    require(self.budgets[0] - reserved_near >= near
                            and self.budgets[1] - reserved_overview < overview,
                            "overview hold disagrees with independently measured allocation costs")
                else:
                    # A replacement retains the old product until the allocator releases it.
                    require(reserved_near >= 2 * near and reserved_overview >= 2 * overview,
                            "paired reserve did not charge old and replacement allocations")

    def replay(self, frames, milestones, captures, replacements, events):
        capture_frames = set(captures.values())
        event_frames = group_frames(events, "live edit")
        inspected = {}
        expected_cut = None
        publication = int(next(iter(replacements.values()))["frame"]) if replacements else None
        for number, frame in frames.items():
            near_rows, overview = self.near.pop(number, ()), self.overview.pop(number, ())
            if number == publication:
                self.verify_replacement_frame(number, near_rows, overview, replacements)
            for row in near_rows:
                self.near_step(row, replacements)
            for row in overview:
                self.overview_step(row)
            self.verify_admission(event_frames.pop(number, ()), inspected)
            require(self.far.keys() == self.overview_draws and self.near_draws <= self.coarse.keys(),
                    f"frame {number}: published terrain coverage did not persist")
            require((len(self.coarse), len(self.fine)) == (int(frame["coarse"]), int(frame["fine"])),
                    f"frame {number}: terrain residency does not match the raw ledger")
            for coord, prefix in zip(SEAM, ("west", "east"), strict=True):
                require(self.coarse.get(coord, "") == frame[f"{prefix}_coarse"],
                        f"frame {number}: wrong {prefix} coarse mesh")
                binding = frame[f"{prefix}_fine"]
                require(not binding or self.fine.get(coord) == binding,
                        f"frame {number}: wrong {prefix} fine mesh")
            require(not frame["far_material"] or self.far.get(FAR) == frame["far_material"],
                    f"frame {number}: wrong far overview mesh")
            if number in capture_frames:
                require(FAR in self.overview_draws and set(SEAM) <= self.near_draws,
                        f"frame {number}: requested captures did not use the selected near and far owners")
                if expected_cut is None:
                    expected_cut = self.active
                require(self.active == expected_cut, "readbacks used different overview cut keys")
        require(not self.near and not self.overview and not event_frames,
                "GPU ledger contains unjoined frames")
        require(self.first_mixed is not None and self.first_mixed <= milestones["startup-mixed-cut"],
                "startup never reached the matching mixed cut")
        return expected_cut


def verify_authored_heights(frames, heights, mode, input_type, edited):
    awaiting_admission = True
    for number, row in frames.items():
        samples = {view: row[view + "_height"] for view in heights}
        if input_type != "authoring":
            require(not any(samples.values()), "cooked proof reported an authored sample")
            continue

        # Lazy authoring has no samples until the room is admitted. The first
        # sample or terrain activity ends that prefix for the rest of the route.
        if awaiting_admission and not (
            any(samples.values())
            or row["room_ready"] != "false"
            or phase(row) != (0, 0, "idle")
            or any(int(row[field]) for field in (
                "required", "confirmed", "coarse", "fine", "near_reserved", "overview_reserved"
            ))
            or any(row[field] for field in (
                "west_coarse", "east_coarse", "west_fine", "east_fine", "far_material"
            ))
            or any(row[field] != "false" for field in ("west_visible", "east_visible", "far_visible"))
        ):
            continue
        awaiting_admission = False

        changed = edited if mode == "capture" else int(row["epoch"]) == EPOCH
        for view, expected in heights.items():
            if changed:
                expected = f32(expected + BRUSHES[view][3])
            actual = samples[view]
            require(actual and f32(float(actual)) == expected,
                    f"frame {number}: wrong authored height for capture epoch ({view})")


def verify_run(folder, mode, input_type, edited, size, near_budget, overview_budget, heights):
    frames, first_covered = validate_frames(folder, mode, near_budget, overview_budget)
    milestones, captures = verify_milestones(folder, mode, input_type, size, frames, first_covered)
    verify_authored_heights(frames, heights, mode, input_type, edited)
    events = list(rows(folder / "terrain_live_edit.csv"))
    replacements, sample_reads = verify_transaction(
        mode, frames, milestones, events, near_budget, overview_budget)
    ledger = Ledgers(folder, (near_budget, overview_budget), input_type)
    cut = ledger.replay(frames, milestones, captures, replacements, events)
    print(f"{folder.name} source and index opened at {milestones['input-open-ms']:.3f} ms")
    for key in ("startup-coverage", "startup-mixed-cut"):
        print(f"{folder.name} {key} {frames[milestones[key]]['elapsed_ms']} ms")
    intervals = [float(frame["frame_interval_ms"]) for frame in frames.values()][1:]
    print(f"  frame interval (ms) {percentiles(intervals)}")
    print(f"  peak near/overview GPU bytes {ledger.peaks}, raw VFS payload bytes {ledger.reads}, "
          f"edit sample reads {sample_reads}")
    images = {}
    for name in captures:
        view = Path(name).stem.rsplit("-", 1)[1]
        images[Path(name).stem] = open_patch(folder / name, view, heights[view], size)
    return images, cut


def verify_retained_interior():
    # Level 1 uses a one-sample tile stride, and its coarse interior keeps every
    # fourth local grid point. Interior points survive all edge stitch masks.
    span = 16 << FAR.level
    stride = 1 << (FAR.level - 1)
    x, z, _, _ = BRUSHES["far"]
    local = (int(2 * x) - FAR.x * span, int(2 * z) - FAR.z * span)
    require(all(0 < value < span and value % (4 * stride) == 0 for value in local),
            "the far sample is not a retained interior vertex")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("live", "held", "reopen", "baseline-pack", "cooked-loose", "cooked-pack",
                 "live-layer", "held-layer", "source"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--resolution", default="960x600")
    parser.add_argument("--near-budget", type=int, default=262144)
    parser.add_argument("--overview-budget", type=int, default=2097152)
    parser.add_argument("--held-overview-budget", type=int, default=1150000)
    args = parser.parse_args()
    try:
        size = tuple(map(int, args.resolution.split("x")))
        require(len(size) == 2 and all(value > 0 for value in size), "expected a positive WxH resolution")
        require(0 < args.near_budget < FULL_COARSE_BYTES
                and 0 < args.held_overview_budget < args.overview_budget, "invalid proof budgets")
        verify_retained_interior()
        heights, updates = load_source(args.source)
        verify_layer(args.live_layer, args.held_layer, updates)
        runs = (
            ("live", args.live, "live", "authoring", False, args.overview_budget),
            ("held", args.held, "held", "authoring", False, args.held_overview_budget),
            ("reopen", args.reopen, "capture", "authoring", True, args.overview_budget),
            ("baseline", args.baseline_pack, "capture", "cooked-pack", False, args.overview_budget),
            ("loose", args.cooked_loose, "capture", "cooked-loose", True, args.overview_budget),
            ("pack", args.cooked_pack, "capture", "cooked-pack", True, args.overview_budget),
        )
        patches, baseline_cut = {}, None
        for name, path, mode, input_type, edited, overview_budget in runs:
            patches[name], cut = verify_run(path, mode, input_type, edited, size,
                                            args.near_budget, overview_budget, heights)
            if baseline_cut is None:
                baseline_cut = cut
            require(cut == baseline_cut, f"{name}: checkpoint cut differs from live editor")
        for view in BRUSHES:
            before, after = (patches["live"][f"{phase}-{view}"] for phase in ("before", "live"))
            count = require_visible_edit(before, after, view)
            require_matching_pixels(before, patches["baseline"][f"capture-{view}"], f"{view} baseline pack")
            for phase in ("before", "held"):
                require_matching_pixels(before, patches["held"][f"{phase}-{view}"], f"{view} held {phase}")
            for name in ("reopen", "loose", "pack"):
                require_matching_pixels(after, patches[name][f"capture-{view}"], f"{view} {name}")
            print(f"{view}: {count} changed pixels in the projected terrain patch.")
    except (OSError, ValueError, KeyError, TypeError, csv.Error) as error:
        parser.exit(1, f"large terrain edit verification failed: {error}\n")


if __name__ == "__main__":
    main()
