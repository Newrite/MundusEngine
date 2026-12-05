#!/usr/bin/env python3
"""Verify one live and one reopened authoring-residency route, plus loose cooker output."""

import argparse
import csv
from hashlib import sha256
import json
from pathlib import Path
import struct

from PIL import Image, ImageChops


INDEX = Path("world/portal-lab/index.json")
LAYER = Path("world/portal-lab/edits.json")
PROOF = "authoring-residency-proof.csv"
LEDGER = "authoring_residency.csv"
SAVE_LEDGER = "authoring_save.csv"
SEAM = ((0, 0), (1, 0), (0, 1), (1, 1))
SAMPLE = (16, 16)
FINE_VERTEX = struct.Struct("<IfffH")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def rows(path):
    with path.open(newline="", encoding="utf-8") as file:
        return list(csv.DictReader(file))


def records(path):
    return json.loads(path.read_bytes())


def bits(value):
    return struct.unpack("<I", struct.pack("<f", value))[0]


def annex(number):
    return f"annex-{number:03}"


def expected_edits(count):
    return {
        annex(number): (bits(1 + (number % 4) / 4), (number + 2) % 3)
        for number in range(count)
    }


def sample(row):
    return int(row["height_bits"], 16), int(row["material"])


def check_ledger(folder, source, scene_paths, admitted, cancel):
    ledger = rows(folder / LEDGER)
    require(ledger and ledger[0]["event"] == "open", "missing opening residency event")
    require(int(ledger[0]["resident_scenes"]) == 0, "a scene was admitted during open")
    installed, discarded, requested = [], [], []
    active = None
    for row in ledger:
        event = row["event"]
        number, raw, worker, residents, backing = (
            int(row[key]) for key in (
                "request", "raw_bytes", "worker_terrain_bytes",
                "resident_scenes", "resident_terrain_bytes",
            )
        )
        space = row["space"]
        require(0 <= residents <= 1 and (backing == 0 if residents == 0 else backing > 0),
                f"invalid resident scene or array accounting at {event} {space}")
        if event == "request":
            require(active is None and number == len(requested) + 1,
                    "concurrent scene requests or skipped request number")
            require(raw == worker == 0 and row["source"] == "authoring",
                    "invalid authoring request accounting")
            requested.append(space)
            active = (number, space)
        elif event in {"install", "discard"}:
            require(active == (number, space) and row["source"] == "authoring",
                    "completion did not match the active authoring request")
            active = None
            size = (source / scene_paths[space]).stat().st_size
            require(raw == size or (event == "discard" and raw == 0),
                    f"{event} {space} read {raw} bytes, expected {size}")
            if event == "install":
                require(residents == 1 and worker > 0, f"{space} lacked admitted terrain")
                installed.append(space)
            else:
                discarded.append(space)
        else:
            require(event in {"open", "evict"} and number == raw == worker == 0,
                    f"unexpected residency event {event}")
    require(active is None and installed == admitted, "wrong scene admission sequence")
    require(ledger[-1]["event"] == "install" and ledger[-1]["space"] == admitted[-1],
            f"{folder.name}: the last installed scene did not remain resident")
    require(discarded == ([annex(0)] if cancel else []), "wrong cancelled admission sequence")
    expected = admitted[:1] + ([annex(0)] if cancel else []) + admitted[1:]
    require(requested == expected, "wrong authoring demand sequence")
    first = next(row for row in ledger if row["event"] == "install")
    print(f"{folder.name}: startup scene bytes {first['raw_bytes']}, "
          f"peak resident terrain bytes {max(int(r['resident_terrain_bytes']) for r in ledger)}, "
          f"peak worker terrain bytes {max(int(r['worker_terrain_bytes']) for r in ledger)}, "
          f"requests {len(requested)}, installs {len(installed)}, discards {len(discarded)}")
    return requested


def check_proof(folder, expected, requested, reopened, inherited, inherited_sample):
    trace = rows(folder / PROOF)
    edited = list(expected)
    last = edited[-1]
    startup = [("opened", ""), ("startup-ready", "courtyard"), ("startup-readback", "courtyard")]
    if reopened:
        actions = [("reopened", space) for space in edited] + [("inherited", inherited)]
    else:
        actions = [("cancel-request", edited[0]), ("cancel-drained", edited[0])]
        actions += [(event, space) for space in edited for event in ("visit", "edited")]
        actions += [(event, last) for event in (
            "undo-before", "undo-after", "undo-revisit", "redo-before", "redo-after", "redo-revisit"
        )] + [("saved", inherited)]
    require([(r["event"], r["subject"]) for r in trace] == startup + actions,
            f"{folder.name}: missing, unexpected, or out of order checkpoints")
    before = {}
    for row in trace[1:]:
        event, space, camera = (row[key] for key in ("event", "subject", "camera"))
        ordinal = int(row["requests"])
        require(0 < ordinal <= len(requested) and requested[ordinal - 1] == camera,
                f"{event}: camera demand did not match ledger request")
        if event == "cancel-request":
            require(int(row["resident_scenes"]) == 0 and int(row["discarded"]) == 0,
                    "cancelled scene was prematurely admitted")
            continue
        require(int(row["resident_scenes"]) == 1 and int(row["resident_terrain_bytes"]) > 0
                and int(row["coarse"]) > 0, f"{event}: missing resident terrain")
        if event in {"startup-ready", "startup-readback"}:
            require(ordinal == 1 and camera == "courtyard", "startup prefetched another scene")
        elif event == "cancel-drained":
            require(int(row["discarded"]) == 1 and camera == "courtyard", "cancellation did not drain")
        elif event in {"undo-before", "redo-before"}:
            require(camera == "courtyard" and not row["seam_materials"], "history subject was resident")
            before[event.split("-")[0]] = row
        elif event in {"undo-after", "redo-after"}:
            start = before[event.split("-")[0]]
            require(camera == start["camera"] and row["requests"] == start["requests"]
                    and row["resident_terrain_bytes"] == start["resident_terrain_bytes"]
                    and int(row["frame"]) - int(start["frame"]) >= 3,
                    f"{event}: offscreen operation changed admissions or did not wait three frames")
        elif event == "saved":
            require(camera == "courtyard" and ordinal == len(requested)
                    and inherited not in requested, "final inheritance was visited before save")
        else:
            require(camera == space, f"{event}: wrong camera room")
            if event == "inherited":
                wanted = inherited_sample
            else:
                height, material = expected[space]
                wanted = (0 if event in {"visit", "undo-revisit"} else height, material)
            materials = row["seam_materials"].split("|")
            require(sample(row) == wanted and len(materials) == 4 and all(materials)
                    and len(set(materials)) == 4, f"{event} {space}: wrong sample or seam bindings")
            if event == "visit":
                before[space] = materials
            elif event == "edited":
                require(all(a != b for a, b in zip(materials, before[space], strict=True)),
                        f"{space}: not all four GPU-confirmed seam materials were replaced")
    print(f"{folder.name}: startup ready/readback at {trace[1]['elapsed_ms']}/"
          f"{trace[2]['elapsed_ms']} ms")
    return trace[-1]


def save_events(folder):
    with (folder / SAVE_LEDGER).open(newline="", encoding="utf-8") as file:
        reader = csv.DictReader(file)
        require(reader.fieldnames == ["save", "event", "after_request", "key", "raw_bytes"],
                f"{folder.name}: missing or invalid Save ledger header")
        return [tuple(row.values()) for row in reader]


def check_save_reads(folder, source, inherited_key, after_request):
    raw = (source / inherited_key).stat().st_size
    expected = [
        ("1", "begin", after_request, "", ""),
        ("1", "read", after_request, inherited_key, str(raw)),
        ("1", "published", after_request, "", ""),
    ]
    require(save_events(folder) == expected,
            f"{folder.name}: Save must read just {inherited_key} ({raw} bytes) and publish "
            f"at the final courtyard request {after_request}")
    print(f"{folder.name}: one inherited Save read of {raw} bytes after request {after_request}")


def check_saved(initial, saved, expected, inherited):
    original = records(initial / LAYER)
    saved_bytes = (saved / LAYER).read_bytes()
    layer = json.loads(saved_bytes)
    require(set(layer) == {"version", "world", "portals", "placements", "terrain_heights", "terrain_paint", "suns"}
            and layer["version"] == original["version"] == 9
            and layer["world"] == original["world"] == "portal-lab",
            "unexpected user layer metadata")
    placement = {"id": "marker", "space": inherited,
                 "pose": {"translation": [8.5, 1.0, 8.0], "rotation": [0.0, 0.0, 0.0, 1.0]}}
    require(layer["placements"] == original["placements"] == [placement]
            and layer["portals"] == original["portals"] == [],
            "inherited placement changed or unexpected overrides were saved")
    inherited_sample = (0x80000000, (int(inherited.removeprefix("annex-")) + 2) % 3)
    expected = expected | {inherited: inherited_sample}
    require(layer["terrain_paint"] == original["terrain_paint"] == [], "a height brush wrote paint overrides")
    for overrides, wanted in ((original["terrain_heights"], {inherited: inherited_sample}),
                              (layer["terrain_heights"], expected)):
        observed = [
            (row["space"], tuple(row["coordinate"]), bits(row["height"]))
            for row in overrides
        ]
        exact = [(space, SAMPLE, height) for space, (height, _) in wanted.items()]
        require(observed == exact, "lost signed zero, incorrect sparse samples, or noncanonical order")
    print(f"saved V9 layer sha256 {sha256(saved_bytes).hexdigest()}, "
          f"{len(expected)} terrain samples and one inherited placement")
    return inherited_sample, placement


def check_cooked(cooked, edits, placement):
    inherited = placement["space"]
    index = records(cooked / INDEX)
    scene_paths = {record["id"]: record["scene"] for record in index["spaces"]}
    require(index["version"] == 10 and index["representation"] == "cooked"
            and isinstance(index["record_bases"], list), "expected a cooked WorldIndex v10")
    scene = records(cooked / scene_paths[inherited])
    marker = next(record for record in scene["placements"] if record["id"] == "marker")
    require(scene["version"] == 8 and marker["pose"] == placement["pose"] and "terrain_pages" in scene,
            "cooked inherited marker or terrain is missing")
    for space, sample_value in edits.items():
        for page_x, page_z in SEAM:
            data = (cooked / f"terrain/{space}/{page_x}-{page_z}-fine.terrain").read_bytes()
            require(len(data) == 17 * 17 * FINE_VERTEX.size, "incorrect fine-page record length")
            sample_x, sample_z = SAMPLE[0] - 16 * page_x, SAMPLE[1] - 16 * page_z
            vertex = sample_z * 17 + sample_x
            height, _, _, _, material = FINE_VERTEX.unpack_from(data, vertex * FINE_VERTEX.size)
            require((height, material) == sample_value,
                    f"{space} fine page {(page_x, page_z)} did not retain the exact seam sample")
    print(f"cooked scenes retained {len(edits) * len(SEAM)} exact seam vertices and the inherited marker")


def image(path):
    with Image.open(path) as capture:
        rgb = capture.convert("RGB")
    require(any(low != high for low, high in rgb.getextrema()), f"blank readback {path}")
    return rgb


def changed_pixels(left, right):
    require(left.size == right.size, "mismatched readback size")
    width, height = left.size
    # The camera aims at the edited seam. Its positive displacement projects above center.
    crop = (int(width * 0.4), int(height * 0.25), int(width * 0.6), int(height * 0.6))
    delta = ImageChops.difference(left.crop(crop), right.crop(crop))
    red, green, blue = delta.split()
    strongest = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    # These annexes have no authored sun. A real seam change can move an
    # 8-bit channel by just one code value, so require exact revisit parity.
    return sum(strongest.histogram()[1:])


def check_readbacks(live, reopened):
    for folder in (live, reopened):
        image(folder / "startup.png")
    image(reopened / "inherited.png")
    baseline = image(live / "before-edit.png")
    edited = image(live / "live-edit.png")
    undo = image(live / "undo-revisit.png")
    redo = image(live / "redo-revisit.png")
    reopen = image(reopened / "reopened-edit.png")
    changed = changed_pixels(baseline, edited)
    drift = (changed_pixels(baseline, undo), changed_pixels(edited, redo), changed_pixels(edited, reopen))
    require(changed >= 40 and drift == (0, 0, 0),
            f"seam crop edit changed {changed} pixels, but undo/redo/reopen drift was {drift}")
    print(f"seam readback changed {changed} pixels, undo/redo/reopen drift {drift}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("source", "initial-layer", "saved-layer", "live", "reopen", "cooked"):
        parser.add_argument("--" + name, required=True, type=Path)
    args = parser.parse_args()
    try:
        index = records(args.source / INDEX)
        scene_paths = {space["id"]: space["scene"] for space in index["spaces"]}
        total = len(scene_paths)
        require(total in (8, 128) and index["version"] == 10
                and index["representation"] == "authoring"
                and isinstance(index["record_bases"], list), "unexpected authoring WorldIndex v10 corpus")
        expected = expected_edits(min(total - 3, 24))
        edited = list(expected)
        inherited = annex(total - 3)
        inherited_sample, placement = check_saved(args.initial_layer, args.saved_layer, expected, inherited)
        check_cooked(args.cooked, expected | {inherited: inherited_sample}, placement)
        for folder, reopened in ((args.live, False), (args.reopen, True)):
            admitted = ["courtyard"] + edited + [inherited] if reopened else (
                ["courtyard", "courtyard"] + edited + ["courtyard", edited[-1]] * 2 + ["courtyard"]
            )
            requested = check_ledger(folder, args.source, scene_paths, admitted, cancel=not reopened)
            terminal = check_proof(folder, expected, requested, reopened, inherited, inherited_sample)
            if reopened:
                require(save_events(folder) == [], "reopen issued an unexpected Save")
            else:
                check_save_reads(folder, args.source, scene_paths[inherited], terminal["requests"])
        check_readbacks(args.live, args.reopen)
    except (OSError, ValueError, KeyError, StopIteration, TypeError, csv.Error, struct.error) as error:
        parser.exit(1, f"authoring residency proof failed: {error}\n")


if __name__ == "__main__":
    main()
