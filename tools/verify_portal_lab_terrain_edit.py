"""Verify a live terrain edit, its GPU handoff and its budget fallback."""

import argparse
import csv
from pathlib import Path

from PIL import Image

from verify_portal_lab_environment import changed_pixel_mask, marked_count


DIRTY_PAGES = {(1, 0), (1, 1)}
PAGES = {(x, z) for z in range(2) for x in range(3)}
REFERENCE_SIZE = (960, 600)
GARDEN = (340, 285, 790, 475)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_csv(path):
    with path.open(encoding="utf-8", newline="") as trace:
        return list(csv.DictReader(trace))


def page(row):
    return int(row["page_x"]), int(row["page_z"])


def verify_allocations(rows, held):
    initial = {}
    staged = {}
    dirty_epochs = set()
    discarded = set()
    published = []
    budget_holds = []
    peak = 0
    for row in rows:
        if row["space"] != "courtyard":
            continue
        reserve = int(row["gpu_reserved_bytes"])
        require(0 <= reserve <= int(row["gpu_budget"]), "terrain reservation exceeded its budget")
        peak = max(peak, reserve)
        event, epoch, material = row["event"], int(row["edit_epoch"]), row["material_handle"]
        coord = page(row)
        if event == "attach" and row["lod"] == "coarse" and not epoch:
            initial.setdefault(coord, material)
        if event.startswith("edit_"):
            require(epoch > 0 and coord in DIRTY_PAGES, f"edit unexpectedly targeted {coord}")
        if event == "edit_dirty":
            dirty_epochs.add(epoch)
        elif event == "gpu_ready" and epoch:
            staged[epoch, coord] = material
        elif event == "discard" and epoch:
            discarded.add(epoch)
        elif event == "edit_hold":
            budget_holds.append(row)
        elif event == "edit_publish":
            require(material and material == staged.get((epoch, coord)),
                    "edit bound a surface without GPU confirmation")
            require(material != initial.get(coord), "edit rebound an old coarse surface")
            published.append(row)
    require(len(initial) == 6, "live editor was missing initial coarse coverage")
    require(dirty_epochs, "no real terrain edits were observed")
    if held:
        require({page(row) for row in budget_holds} == DIRTY_PAGES and not published,
                "constrained budget did not hold the entire dirty group")
        require(all(row["material_handle"] == initial[page(row)] for row in budget_holds),
                "constrained edit dropped an original coarse handle")
    else:
        final = max(dirty_epochs)
        require(len(published) == len(DIRTY_PAGES) and {page(row) for row in published} == DIRTY_PAGES,
                "dirty pages did not publish as one complete group")
        require({int(row["edit_epoch"]) for row in published} == {final}, "stale edit published")
        require(len({row["frame"] for row in published}) == 1, "shared edge changed across separate GPU updates")
        require(any(epoch < final for epoch in discarded), "rapid brush/undo/redo never canceled stale GPU work")
    return peak, len(dirty_epochs), len(discarded)


def verify_frames(rows, held):
    require(len(rows) >= 10, "missing per-frame coverage observations")
    initial = rows[0]
    require(initial["published"] == "0" and int(initial["placement_count"]) > 0,
            "invalid startup coverage baseline")
    replacements = []
    previous = initial
    for row in rows:
        require(row["room_ready"] == "true", "editor room lost readiness during pending terrain update")
        require(all(row[key] == initial[key] for key in ("room_root", "room_revision", "placement_count")),
                "terrain edit republished the room or removed another placement")
        require(int(row["gpu_reserved_bytes"]) <= int(row["gpu_budget"]), "per-frame terrain budget overrun")
        changed = set()
        for coord in PAGES:
            key = f"{coord[0]}-{coord[1]}"
            before = initial[key].split("|")
            current = row[key].split("|")
            last = previous[key].split("|")
            require(len(current) == 5 and all(current), f"{coord}: missing terrain mesh or material binding")
            require(current[0] == before[0], f"{coord}: terrain entity was rebuilt")
            if current[4].lower() == "coarse":
                require(current[1] == current[3], f"{coord}: incorrect visible coarse material")
            if coord not in DIRTY_PAGES:
                require(current[1] == before[1], f"{coord}: unaffected coarse material changed")
            if current[1] != last[1]:
                changed.add(coord)
        if changed:
            replacements.append(changed)
        previous = row
    if held:
        require(not replacements and any(row["phase"] == "held" for row in rows),
                "constrained route did not preserve confirmed paging coverage")
    else:
        require(replacements == [DIRTY_PAGES], "per-frame evidence lost the atomic shared-edge handoff")
    return len(rows)


def verify_readbacks(before, after, held):
    require(before.size == after.size, "window size changed during terrain edit")
    before, after = before.convert("RGB"), after.convert("RGB")
    require(all(any(low != high for low, high in image.getextrema()) for image in (before, after)),
            "uniform terrain edit readback")
    width, height = before.size
    reference_width, reference_height = REFERENCE_SIZE
    left, top, right, bottom = GARDEN
    garden = (left * width // reference_width, top * height // reference_height,
              right * width // reference_width, bottom * height // reference_height)
    changed = marked_count(changed_pixel_mask(before.crop(garden), after.crop(garden)))
    require(changed == 0 if held else changed >= 100, "garden readback disagrees with edit publication")
    return changed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--held", action="store_true")
    args = parser.parse_args()
    try:
        peak, epochs, discarded = verify_allocations(read_csv(args.folder / "terrain.csv"), args.held)
        frames = verify_frames(read_csv(args.folder / "terrain-edit-frames.csv"), args.held)
        with (Image.open(args.folder / "terrain-edit-before.png") as before,
              Image.open(args.folder / "terrain-edit-after.png") as after):
            changed = verify_readbacks(before, after, args.held)
    except (KeyError, OSError, ValueError) as error:
        parser.exit(1, f"{args.folder}: {error}\n")
    print(f"{args.folder}: held={args.held} frames={frames} edit_epochs={epochs} discarded_epochs={discarded} "
          f"changed_garden_pixels={changed} peak_terrain_reserved_bytes={peak}")


if __name__ == "__main__":
    main()
