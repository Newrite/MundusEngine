"""Capture the installed Editor's selected instance against independently placed occluders.

Run with a fresh output directory and locked release binaries. All images are
the final headless target, including the Editor UI. Pixel probes go through the
ordinary asynchronous viewport picker. Pillow only crops and magnifies evidence.
"""

import argparse
import math
import re
from pathlib import Path

import numpy as np
from PIL import Image

from gpu_capture import PICK_LOGGING, run_cli
import verify_named_material_slots as slots
from verify_editor_placement_edit import edit, navigation, phases, pointer, preview, run_route
from verify_editor_placement_history import PROFILE_PICK, SIZE, VIEWPORT, active, counters, observe, search, step, unchanged
from verify_editor_picking import match_pixel_requests
from verify_records_slice import Check, ROOT, WORLD, dump, read, receipts
from verify_stable_placement_move import (
    COURTYARD, KEY, MOD_A, MOD_B, OBSERVATORY, PACKAGE_A, PACKAGE_B, SECTION, SPACE_KEYS,
    STANDING, capture_args, contribution, install, mount_package, prepare_mods, seed_source,
    select_mods, write_b_section,
)


WIDTH, HEIGHT = map(int, SIZE.split("x"))
VIEW_HEIGHT = VIEWPORT[3] - VIEWPORT[1]
FOCAL = VIEW_HEIGHT / (2 * math.tan(math.pi / 8))


def workbench_pixel(x, y):
    # Convert a control in the former full-size perspective to the workbench camera's gate.
    scale = VIEW_HEIGHT / HEIGHT
    return (round(PROFILE_PICK[0] + (x - WIDTH / 2) * scale),
            round(PROFILE_PICK[1] + (y - HEIGHT / 2) * scale))


def workbench_box(left, top, right, bottom):
    x0, y0 = workbench_pixel(left, top)
    x1, y1 = workbench_pixel(right, bottom)
    return np.s_[max(VIEWPORT[1], y0):min(VIEWPORT[3], y1),
                 max(VIEWPORT[0], x0):min(VIEWPORT[2], x1)]
STONE_CAMERA = (3, 1.06, 11.8)
TREE_CAMERA = (-4, 1.05, 11.8)
STONE = "mundus.base:0x1c"
PLINTH = "mundus.base:0x1d"
REAR = "mundus.base:0x1e"
FRONT = "mundus.base:0x1f"
TREES = {REAR: (-3.75, 0.45, 7), FRONT: (-4.22, 0.49, 7.8)}


def pose(position):
    return {"translation": position, "rotation": STANDING}


def source_fixture(check):
    source = check.out / "source"
    origin, _ = seed_source(source)
    world = read(source / WORLD)
    bases = {row["id"]: row["definition"] for row in world["record_bases"]}
    section = read(source / SECTION)
    for key, base, position in [
        (STONE, "obelisk", (3.26, 0.80, 8.7)),
        (PLINTH, "courtyard-basin-base", (1.34, 0.73, 9.7)),
        (REAR, "sculpture", TREES[REAR]),
        (FRONT, "sculpture", TREES[FRONT]),
    ]:
        section["operations"].append(contribution(
            key, SPACE_KEYS[COURTYARD], bases[base], base, pose(position),
        ))
    dump(source / SECTION, section)
    return source, origin


def add_tree_model(check, installation, form):
    # Both placements inherit both slots of the same cooked model and materials.
    assets = check.out / "tree"
    if not assets.exists():
        slots.write_glb(assets / slots.PRIVATE_TREE, ("bark", "leaves"))
        for name in slots.IMAGES:
            slots.write_image(assets / slots.image_path(name), name)
    manifest = check.out / "tree-manifest.json"
    dump(manifest, {"version": 2, "id": slots.PACKAGE, "release": 1,
                    "assets": ["Assets"], "records": "Records.mrec"})
    doc = check.out / "tree-package.kdl"
    doc.write_text(slots.package_kdl(), encoding="utf-8")
    mount_package(check, installation, form, slots.CONTENT, slots.PACKAGE, assets,
                  document=doc, manifest=manifest)
    slots.enable_package(installation, slots.CONTENT)


def project(camera, x, y, z):
    scale = FOCAL / (camera[2] - z)
    return [round(PROFILE_PICK[0] + (x - camera[0]) * scale),
            round(PROFILE_PICK[1] - (y - camera[1]) * scale)]


def tree_pixel(key, u, v, camera=TREE_CAMERA):
    x, y, z = TREES[key]
    x0, y0, x1, y1 = slots.QUADS["leaves"]
    dy = y1 - v * (y1 - y0)
    return project(camera, x + x0 + u * (x1 - x0), y + dy,
                   z + slots.CROWN_LIFT - 0.4 * dy)


def capture(check, installation, form, name, camera, inputs, editor=True):
    label = f"{form}-{name}"
    folder = Path("Screenshots") / name
    fixture = folder / "fixture.json"
    dump(installation / fixture, {"version": 1, "settle_ms": 1500, "initial": pose(camera)})
    photo = folder / "world.png"
    args = [installation / "Game.exe", "--resolution", SIZE, "--capture-spawn", photo,
            "--capture-spawn-fixture", fixture, "--capture-spawn-fixed-environment"]
    if editor:
        args += ["--editor-browse"]
    requests = []
    for i, (pixel, expected) in enumerate(inputs, 1):
        args += ["--pick-pixel", ",".join(map(str, pixel))]
        requests.append({"command_id": i, "pixel": pixel, "expected": expected})
    log = check.run(label, args, gpu=True, logging=PICK_LOGGING + ",mundus_selection_outline=debug")
    text = log.read_text(encoding="utf-8")
    rows = match_pixel_requests(text, requests)
    for row in rows:
        assert row["placement_key"] == row["expected"], row
        if row["expected"]:
            assert row["outcome"] == "accepted" and row["gpu_tag"] == int(row["placement_tag"]), row
            assert row["main_depth"] == row["prepass_depth"], row
        else:
            assert row["placement"] is None and row["outcome"] != "accepted", row
    return installation / photo, rows


def gpu_work(check, form, name, expected_draws):
    text = (check.out / f"{form}-{name}.log").read_text(encoding="utf-8")
    rows = [dict((k, int(v)) for k, v in re.findall(r"\b(\w+)=(\d+)", line))
            for line in text.splitlines() if "selection outline GPU work" in line]
    if name == "game":
        assert not rows
        return {"renderer_installed": False, "reported_frames": 0}
    assert rows, name
    row = rows[-1]
    if expected_draws is None:
        assert row["depth_passes"] == row["depth_draws"] == row["composite_passes"] == 0, (name, row)
        return row
    if expected_draws == 0:
        assert all(not r["depth_passes"] and not r["composite_passes"] for r in rows), name
    else:
        assert row["depth_passes"] == row["composite_passes"] == 1, (name, row)
        assert [row["depth_width"], row["depth_height"]] == [WIDTH, HEIGHT]
    assert row["depth_draws"] == expected_draws, (name, row)
    return row


def screenshot(name):
    return step("capture", name=name)


def profile(check, installation, form, amber):
    name = f"{form}-profile"
    args, folder, _ = capture_args(installation, name, True, True)
    fixture = read(folder / "fixture.json")
    fixture["motion"][-1]["translation"][0] = -5.70  # keep both tips of the obelisk in frame
    dump(folder / "fixture.json", fixture)
    args = args[3:-2] + ["--pick-pixel", ",".join(map(str, PROFILE_PICK))]
    proof, log, events = run_route(check, installation, name, [
        *active(MOD_A), observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        navigation("before", OBSERVATORY), screenshot("b"),
        search(STONE), observe(STONE, "found"), screenshot("b-without-outline"),
        search(KEY), observe(KEY, "found", winner=PACKAGE_B),
        edit("open", source=PACKAGE_A), preview("initial", room=COURTYARD, base="obelisk"),
        screenshot("a"), pointer("press"), pointer("move", 145), preview("drag", dragging=True),
        screenshot("drag"), pointer("release", 145), edit("undo"), preview("undo"), screenshot("undo"),
        edit("redo"), preview("redo"), screenshot("redo"),
        edit("profile"), navigation("after", OBSERVATORY),
        observe(KEY, "found", winner=PACKAGE_B), screenshot("return-b"),
    ], args)
    pick, = match_pixel_requests(log.read_text(encoding="utf-8"), [{"command_id": 1, "pixel": list(PROFILE_PICK)}])
    assert (pick["placement_key"], pick["placement_provider"], pick["space"]) == (KEY, PACKAGE_B, OBSERVATORY)
    views = {k: v["value"]["pose"] for k, v in phases(events, "preview").items()}
    assert views["initial"] == views["undo"] != views["drag"] == views["redo"], views
    for phase, event in phases(events, "preview").items():
        name = "a" if phase == "initial" else phase
        frame = rgb(proof / f"{name}.png")
        for y in (workbench_pixel(0, y)[1] for y in (505, 520, 535)):
            _, x = obelisk_bounds(event["camera"], views[phase]["translation"], y)
            color_error = abs(frame[y, x - 3:x + 4] - amber).max(axis=1)
            assert color_error.min() < 30, (phase, x, y, color_error)
    nav = phases(events, "navigation")
    assert nav["before"]["pose"] == nav["after"]["pose"], nav
    b, neutral, restored = [rgb(proof / f"{name}.png")[workbench_box(465, 80, 920, 780)]
                            for name in ("b", "b-without-outline", "return-b")]
    assert (abs(b - neutral).max(axis=2) > 4).sum() > 300
    assert np.array_equal(b, restored)
    return str(proof), views


def publication(check, installation, form):
    _, _, events = run_route(check, installation, f"{form}-publication", [
        search(STONE), observe(STONE, "found"), counters("start"),
        search(PLINTH), observe(PLINTH, "found"), search(STONE), observe(STONE, "found"),
        counters("end"),
    ])
    return unchanged(events, "start", "end")


def inactive(check, installation, form, key, status):
    proof, _, events = run_route(check, installation, f"{form}-{status}-in-courtyard", [
        screenshot("idle"), search("mundus.base:0x6"), observe("mundus.base:0x6", "found"),
        screenshot("sculpture"),
        search(key), observe(key, status, winner=PACKAGE_B), screenshot("inactive"),
    ])
    baseline, selected, inactive_frame = [rgb(proof / f"{name}.png")[workbench_box(16, 270, 1040, 815)]
                                          for name in ("idle", "sculpture", "inactive")]
    assert (abs(selected - baseline).max(axis=2) > 4).sum() > 150
    assert np.array_equal(inactive_frame, baseline)
    snapshot = next(event for event in events if event.get("placement", {}).get("key") == key)
    if status == "found":
        assert snapshot["placement"]["result"]["room"] == OBSERVATORY
        assert OBSERVATORY not in snapshot["streaming"]["page_revisions"], snapshot
    return snapshot["streaming"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    args = parser.parse_args()
    check = Check(args.output.resolve(), args.binaries.resolve())
    check.out.mkdir(parents=True)
    source, origin = source_fixture(check)
    for form in (("loose", "packed") if args.format == "both" else (args.format,)):
        installation = install(check, form, source)
        prepare_mods(check, installation, form, origin)
        select_mods(installation, [MOD_A, MOD_B])
        verify(check, installation, form)


def rgb(path):
    with Image.open(path) as image:
        assert image.size == (WIDTH, HEIGHT)
        return np.asarray(image.convert("RGB"), dtype=np.int16)


def magnify(path, box, factor, destination):
    with Image.open(path) as image:
        crop = image.crop(box)
        crop.resize((crop.width * factor, crop.height * factor), Image.Resampling.NEAREST).save(destination)


def obelisk_bounds(camera, position, y):
    # Project the actual source triangles through the capture camera and find the
    # extremes of their union on the scanline, including where another mesh hides them.
    geometry = read(ROOT / "data/portal-lab-mesh-sources/obelisk.json")["geometry"]
    points = np.array([v["position"] for v in geometry["vertices"]]) + position - camera["translation"]
    axis = -np.array(camera["rotation"][:3])
    twice_cross = 2 * np.cross(axis, points)
    points += camera["rotation"][3] * twice_cross + np.cross(axis, twice_cross)
    vertices = [project((0, 0, 0), *point) for point in points]
    crossings = []
    indices = geometry["indices"]
    for i in range(0, len(indices), 3):
        triangle = [vertices[j] for j in indices[i:i + 3]]
        for (x0, y0), (x1, y1) in zip(triangle, triangle[1:] + triangle[:1]):
            if min(y0, y1) <= y + 0.5 < max(y0, y1):
                crossings.append(x0 + (y + 0.5 - y0) * (x1 - x0) / (y1 - y0))
    return round(min(crossings)), round(max(crossings))


def stone_edges(before, after, y, camera=STONE_CAMERA):
    left, right = obelisk_bounds(pose(camera), [3.26, 0.80, 8.7], y)
    delta = abs(after[y] - before[y]).max(axis=1)
    edges = {}
    for kind, x in (("hidden", left), ("visible", right)):
        window = delta[x - 4:x + 5]
        strongest = x - 4 + int(np.argmax(window))
        edges[kind] = {"pixel": [strongest, y], "max_rgb_delta": int(delta[strongest]),
                       "width_px": int((window > 2).sum()), "before": before[y, strongest].tolist(),
                       "after": after[y, strongest].tolist()}
        assert 1 <= edges[kind]["width_px"] <= 4, edges
    # Visibility describes the amber line itself. A bright blue background can
    # produce a bigger before/after channel difference than a dark occluder.
    for edge in edges.values():
        r, g, b = edge["after"]
        assert r > g > b and edge["max_rgb_delta"] > 2, edges
    luma = [0.2126, 0.7152, 0.0722]
    assert np.dot(luma, edges["visible"]["after"]) > np.dot(luma, edges["hidden"]["after"]), edges
    assert np.max(delta[left + 5:right - 4]) <= 1, (left, right, y)
    return edges


def tree_edges(before_path, front_path, rear_path):
    before = rgb(before_path)
    front = abs(rgb(front_path) - before).max(axis=2)
    rear = abs(rgb(rear_path) - before).max(axis=2)
    # The stems are disjoint here. Both rows of the shared opaque mesh are
    # visible, independent from the alpha-masked crown above.
    for own, other, left, right in ((front, rear, 602, 715), (rear, front, 726, 832)):
        assert (own[workbench_box(left, 545, right, 645)] > 4).any(axis=1).all()
        assert other[workbench_box(left, 545, right, 645)].max() <= 1
    # No line at the material boundary where the selected stem joins its crown.
    for key, delta in ((FRONT, front), (REAR, rear)):
        x, y = tree_pixel(key, 0.5, 1)
        assert delta[y - 5:y + 6, x - 8:x + 9].max() <= 1, key
    # The two sides of the alpha hole belong to the crown, and the hole interior is untouched.
    for u in (5 / 8, 7 / 8):
        x, y = tree_pixel(FRONT, u, 0.61)
        assert (front[y - 3:y + 4, x - 6:x + 7] > 4).any(axis=1).all()
    x, y = tree_pixel(FRONT, 0.79, 0.61)
    assert front[y - 3:y + 4, x - 3:x + 4].max() <= 1


def verify(check, installation, form):
    stone_click = (list(workbench_pixel(821, 460)), STONE)
    capture(check, installation, form, "game", STONE_CAMERA, [], editor=False)
    before, _ = capture(check, installation, form, "before", STONE_CAMERA, [])
    after, stone_picks = capture(check, installation, form, "selected", STONE_CAMERA, [stone_click])
    original, selected = rgb(before), rgb(after)
    edges = [stone_edges(original, selected, y) for y in (workbench_pixel(0, y)[1] for y in (559, 575, 591))]
    # A textured patch beside the obstacle, spanning dozens of triangle texels.
    interior = workbench_box(800, 497, 850, 657)
    assert np.array_equal(original[interior], selected[interior])
    hidden = edges[1]["hidden"]["pixel"]
    _, occluder_picks = capture(check, installation, form, "occluder", STONE_CAMERA,
                                [stone_click, (hidden, PLINTH)])
    retained, empty_picks = capture(check, installation, form, "empty", STONE_CAMERA,
                                    [stone_click, (list(workbench_pixel(360, 28)), None)])
    assert np.array_equal(selected[workbench_box(695, 285, 920, 770)], rgb(retained)[workbench_box(695, 285, 920, 770)])
    for name, image in (("before", before), ("selected", after)):
        magnify(image, (*workbench_pixel(708, 450), *workbench_pixel(902, 682)), 3, check.out / f"{form}-{name}-detail.png")
    closer = (*STONE_CAMERA[:2], STONE_CAMERA[2] - 0.6)
    bare, _ = capture(check, installation, form, "closer-before", closer, [])
    near, _ = capture(check, installation, form, "closer-selected", closer,
                      [(project(closer, 3.32, 1.0, 8.7), STONE)])
    close_edges = stone_edges(rgb(bare), rgb(near), workbench_pixel(0, 575)[1], closer)
    assert all(abs(close_edges[k]["width_px"] - edges[1][k]["width_px"]) <= 1 for k in close_edges)
    counts = publication(check, installation, form)
    route, views = profile(check, installation, form, edges[1]["visible"]["after"])
    unloaded = inactive(check, installation, form, KEY, "found")
    retirement = check.run(f"{form}-eviction", [installation / "Game.exe", "--editor-browse",
                           "--resolution", SIZE, "--placement-lifecycle", KEY], gpu=True,
                           logging="mundus_selection_outline=debug")
    evicted = receipts(retirement.read_text(encoding="utf-8"), "PLACEMENT_LIFECYCLE")[-1]
    assert evicted["phase"] == "after_eviction" and not evicted["room_resident"]
    gpu_work(check, form, "eviction", None)
    write_b_section(check, installation, form, check.out / form / MOD_B.name,
                    {"version": 2, "operations": [{"op": "remove", "key": KEY}]}, "removed")
    removed = inactive(check, installation, form, KEY, "removed")
    add_tree_model(check, installation, form)
    first = (tree_pixel(FRONT, 0.30, 0.45), FRONT)
    through = (tree_pixel(FRONT, 0.79, 0.61), REAR)
    tree_before, _ = capture(check, installation, form, "trees-before", TREE_CAMERA, [])
    front, front_picks = capture(check, installation, form, "trees-front", TREE_CAMERA, [first])
    rear, rear_picks = capture(check, installation, form, "trees-rear", TREE_CAMERA, [first, through])
    tree_edges(tree_before, front, rear)
    gpu = {name: gpu_work(check, form, name, count) for name, count in (
        ("game", 0), ("before", 0), ("selected", 1), ("trees-before", 0),
        ("trees-front", 2), ("trees-rear", 2),
    )}
    report = {"publication": counts, "profile": route, "poses": views, "edges": edges,
              "closer_edges": close_edges, "gpu_work": gpu, "unloaded": unloaded, "removed": removed,
              "picks": stone_picks + occluder_picks + empty_picks + front_picks + rear_picks,
              "frames": list(map(str, [before, after, tree_before, front, rear]))}
    dump(check.out / f"{form}-outline.json", report)


if __name__ == "__main__":
    run_cli(main)
