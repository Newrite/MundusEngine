"""Verify the installed World workbench and resize in one headless Portal Lab session."""

import argparse
from pathlib import Path

import numpy as np
from PIL import Image

from gpu_capture import run_cli
from verify_editor_placement_edit import navigation, phases, pointer, preview, run_route
from verify_editor_placement_history import PROFILE_PICK, VIEWPORT, active, observe, step
from verify_records_slice import Check, ROOT, WORLD, dump, read, receipts
from verify_stable_placement_move import (
    CAMERA_B, COURTYARD, EAST, KEY, MOD_A, MOD_B, OBSERVATORY, PACKAGE_A, PACKAGE_B, POSE_A,
    install, pose_bytes, prepare_mods, seed_source, select_mods,
)

SMALL_OUTPUT = [1281, 841]
SMALL_VIEWPORT = [[0, 88], [897, 841]]
SMALL_PICK = [448, 464]
COMPACT_OUTPUT = [960, 600]
COMPACT_VIEWPORT = [[0, 105], [540, 600]]


def state(name):
    return step("observe_workbench", name=name)


def pick(pixel, outside=False):
    return step("workbench_pick", pixel=list(pixel), outside=outside)


def shot(name):
    return step("capture", name=name)


def click(widget):
    return step("click_widget", widget=widget)


def same_view(left, right):
    for key in ("room", "camera", "eye", "scene", "static_groups", "streaming"):
        assert left[key] == right[key], (key, left, right)
    for key in ("viewport", "gui_viewport", "pixels_per_point"):
        assert left[key] == right[key], (key, left, right)


def capture_pixels(proof, name, size):
    with Image.open(proof / f"{name}.png") as frame:
        assert frame.size == tuple(size), (name, frame.size)
        return np.asarray(frame.convert("RGB"), dtype=np.int16)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    args = parser.parse_args()
    check = Check(args.output.resolve(), args.binaries.resolve())
    check.out.mkdir(parents=True)
    source = check.out / "source"
    origin, _ = seed_source(source)
    header = read(source / WORLD)
    header["spawn"] = {"space": OBSERVATORY, "pose": {"translation": CAMERA_B, "rotation": EAST}}
    dump(source / WORLD, header)
    # The installed World record supplies the effective spawn. Keep its header fixture in sync.
    package = source / "records/package.kdl"
    document = package.read_text(encoding="utf-8")
    start = document.index('        field "startSpace"')
    end = document.index('        field "header"', start)
    def items(values):
        return "".join(f"                item {float(value)!r}\n" for value in values)
    document = (document[:start] + '        field "startSpace" "mundus.base:0xa2"\n'
                + '        struct "startPose" {\n            list "translation" {\n'
                + items(CAMERA_B) + '            }\n            list "rotation" {\n'
                + items(EAST) + '            }\n        }\n' + document[end:])
    package.write_text(document, encoding="utf-8")
    form = "packed"
    installation = install(check, form, source)
    prepare_mods(check, installation, form, origin)
    select_mods(installation, [MOD_A, MOD_B])
    name = "world-workbench"
    proof, log, events = run_route(check, installation, name, [
        *active(MOD_A),
        navigation("start", OBSERVATORY),
        state("original"), shot("unselected-b"),
        pick(PROFILE_PICK), observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        shot("selected-b"),
        step("resize_workbench", size=SMALL_OUTPUT, zoom=1.25), state("resized"),
        pick([SMALL_VIEWPORT[1][0], SMALL_PICK[1]], outside=True),
        pick([SMALL_PICK[0], SMALL_VIEWPORT[0][1] - 1], outside=True),
        pick(SMALL_PICK), observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        shot("resized-b"),
        click("open_placement"), preview("initial-a", room=COURTYARD, target=PACKAGE_A),
        state("initial-a"), shot("initial-a"),
        click("terrain"), state("terrain"), shot("terrain"),
        click("records_tab"), state("records"), shot("records"),
        click("changes"), state("changes"),
        click("world"), state("world"),
        pointer("press"), pointer("move", 108), preview("dragging-a", dragging=True), shot("dragging-a"),
        pointer("release", 108), preview("moved-a", dragging=False),
        click("undo_placement"), preview("undo-a"), shot("undo-a"),
        click("redo_placement"), preview("redo-a"), shot("redo-a"),
        click("return_profile"), navigation("end", OBSERVATORY),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        state("returned"), shot("returned-b"),
        step("resize_workbench", size=COMPACT_OUTPUT, zoom=1.5), state("compact-b"),
        click("open_placement"), preview("compact-a", room=COURTYARD, target=PACKAGE_A),
        state("compact-a"),
        click("terrain"), state("compact-terrain"),
        click("world"), state("compact-world"), shot("scaled-a"),
        click("return_profile"), navigation("end-compact", OBSERVATORY),
    ])
    layout = phases(events, "workbench")
    assert layout["original"]["viewport"] == [list(VIEWPORT[:2]), list(VIEWPORT[2:])], layout
    assert layout["original"]["gui_viewport"] == [[0, 0], [1440, 880]], layout
    assert layout["resized"]["viewport"] == SMALL_VIEWPORT, layout
    assert layout["resized"]["gui_viewport"] == [[0, 0], SMALL_OUTPUT], layout
    assert layout["resized"]["pixels_per_point"] == 1.25, layout
    for name in ("compact-b", "compact-a"):
        assert layout[name]["viewport"] == COMPACT_VIEWPORT, layout
        assert layout[name]["gui_viewport"] == [[0, 0], COMPACT_OUTPUT], layout
        assert layout[name]["pixels_per_point"] == 1.5, layout
    assert layout["compact-terrain"]["tab"] == "Terrain", layout
    assert layout["compact-world"]["tab"] == "World", layout
    same_view(layout["compact-a"], layout["compact-terrain"])
    same_view(layout["compact-a"], layout["compact-world"])
    capture_pixels(proof, "scaled-a", COMPACT_OUTPUT)
    for key in ("room", "camera", "eye", "scene"):
        assert layout["original"][key] == layout["resized"][key], layout
    for name in ("terrain", "records", "changes", "world"):
        assert layout[name]["tab"].lower() == name, layout
        same_view(layout["initial-a"], layout[name])
    nav = phases(events, "navigation")
    assert nav["start"]["pose"] == nav["end"]["pose"] == nav["end-compact"]["pose"], nav
    previews = {name: row["value"] for name, row in phases(events, "preview").items()}
    pose = {name: view["pose"] for name, view in previews.items()}
    handle_delta = np.array(previews["moved-a"]["handle"]) - previews["initial-a"]["handle"]
    assert np.allclose(handle_delta, [108, 0], atol=0.1), (handle_delta, previews)
    assert pose_bytes(pose["initial-a"]) == pose_bytes(POSE_A), pose
    assert pose["undo-a"] == pose["initial-a"] != pose["moved-a"] == pose["redo-a"], pose
    assert pose["moved-a"] == pose["dragging-a"] == pose["compact-a"], pose
    for key in ("room", "camera", "eye", "scene"):
        assert layout["returned"][key] == layout["compact-b"][key], layout
    picks = receipts(log.read_text(encoding="utf-8"), "VIEWPORT_PICK_RECEIPT")
    status = {tuple(row["pixel"]): row for row in picks}
    for pixel in (PROFILE_PICK, SMALL_PICK):
        row = status[tuple(pixel)]
        assert row["outcome"] == "accepted" and row["placement_key"] == KEY, row
        assert row["placement_provider"] == PACKAGE_B and row["space"] == OBSERVATORY, row
    assert sum(row["outcome"] == "outside_viewport" for row in picks) == 2, picks
    unselected, selected = [capture_pixels(proof, name, (1440, 880)) for name in ("unselected-b", "selected-b")]
    world_region = np.s_[110:800, 300:770]
    old, new = unselected[world_region], selected[world_region]
    r, g, b = np.moveaxis(new, -1, 0)
    amber = (r > g + 10) & (g > b + 15) & (np.abs(new - old).max(axis=2) > 5)
    assert amber.sum() > 100, int(amber.sum())
    resized_b, returned = [capture_pixels(proof, name, SMALL_OUTPUT) for name in ("resized-b", "returned-b")]
    assert np.array_equal(resized_b[110:800, :895], returned[110:800, :895])
    dump(check.out / "workbench.json", {
        "frames": sorted(str(path) for path in proof.glob("*.png")),
        "layout": layout, "picks": picks, "poses": pose, "navigation": nav,
        "amber_pixels": int(amber.sum()), "log": str(log),
    })


if __name__ == "__main__":
    run_cli(main)
