"""Exercise the installed Records workspace on two independent headless profiles."""

import argparse
import hashlib
import time
from pathlib import Path

from PIL import Image

import verify_resource_registration as resources

from gpu_capture import run_cli
from verify_editor_placement_edit import phases, run_route
from verify_editor_placement_history import fingerprint
from verify_editor_workbench import pick, same_view, state
from verify_installed_records_editing import LATE, SMITH, SWORD, Verification, weapon
from verify_records_slice import Check, ROOT, dump, read, receipts
from verify_stable_placement_move import (
    KEY as PLACEMENT, OBSERVATORY, OBELISK_DEFINITION, POSE_B, SECTION,
    SPACE_KEYS, contribution, mount_package,
)

BASE = "mundus.base"
ORIGIN = "browse.catalog"
KEY = f"{ORIGIN}:0x1"
SCHEMA = "browse.catalog.entry"
SIZE = (1600, 960)
COMPACT = (960, 600)
FIELD_COUNT = 48


def step(action, **fields):
    return {"action": action, **fields}


def click(widget):
    return step("click_widget", widget=widget)


def named(group, id):
    return step("click_record_widget", group=group, id=id)


def text(value, replace=True):
    return [click("record_search"), step("record_text", text=value, replace=replace)]


def scroll(group, id, dx, dy):
    return step("record_scroll", group=group, id=id, delta=[dx, dy])


def observe(name):
    return step("observe_records", name=name)


def capture(name):
    return step("capture", name=name)


def active(folder):
    return [step("open_picker"), step("existing", folder=f"Data/Mods/{folder}")]


def add_package(check, root, folder, package, body, requires, next_id=1, schema=None):
    target = Path("Data/Mods") / folder
    source = Path("Projects/RecordsWorkspace") / f"{folder}.kdl"
    manifest = {"version": 2, "id": package, "release": 1, "records": "Records.mrec"}
    if schema:
        manifest["schemas"] = ["Schemas/Record.kdl"]
    dump(root / target / "Manifest.json", manifest)
    if schema:
        schema_path = root / target / "Schemas/Record.kdl"
        schema_path.parent.mkdir()
        schema_path.write_text(schema, encoding="utf-8")
    (root / source).parent.mkdir(exist_ok=True, parents=True)
    dependencies = "".join(f'    requires "{id}" 1\n' for id in requires)
    (root / source).write_text(
        f'package "{package}" version=1 release=1 next="{next_id:#x}" {{\n'
        f'{dependencies}{body}\n}}\n',
        encoding="utf-8",
    )
    check.run(f"compile-{folder}", [
        root / "Tools/mundus-cook.exe", "records-compile", root, target, source,
    ])
    profile_file = root / "Profiles/Default/Profile.json"
    profile = read(profile_file)
    profile["packages"].append(target.as_posix())
    dump(profile_file, profile)


def route(check, root, steps):
    before = fingerprint(root)
    proof, log, seen = run_route(check, root, "records-browse", steps,
        extra=["--resolution", f"{SIZE[0]}x{SIZE[1]}"],
        at_pause=lambda _: time.sleep(0.35))
    assert before == fingerprint(root)
    captures = sorted(proof.glob("*.png"))
    assert captures, proof
    for frame in captures:
        with Image.open(frame) as image:
            expected = COMPACT if frame.name.startswith("compact-") else SIZE
            assert image.size == expected, (frame, image.size)
    world = phases(seen, "workbench")
    for name, value in world.items():
        same_view(world["compact-world" if name.startswith("compact-") else "before"], value)
    if "compact-world" in world:
        compact = world["compact-world"]
        assert compact["gui_viewport"] == [[0, 0], list(COMPACT)]
        assert compact["pixels_per_point"] == 1.5
        for key in ("room", "camera", "eye", "scene", "streaming"):
            assert world["before"][key] == compact[key]
    picks = receipts(log.read_text(encoding="utf-8"), "VIEWPORT_PICK_RECEIPT")
    assert all(receipt["outcome"] == "outside_viewport" for receipt in picks), picks
    return {"captures": list(map(str, captures)), "world": world, "picks": picks,
            "records": phases(seen, "records"), "log": str(log),
            "executable_sha256": hashlib.sha256((root / "Game.exe").read_bytes()).hexdigest()}


def sparse(check):
    fixture = Verification(check.out, check.binaries, False)
    root = fixture.root
    moved = "browse.relocated"
    mount = Path("Data/Mods/RecordsRelocated")
    section = check.out / "placement"
    dump(section / SECTION, {"version": 2, "operations": [
        contribution(PLACEMENT, SPACE_KEYS[OBSERVATORY], OBELISK_DEFINITION, "obelisk", POSE_B),
    ]})
    mount_package(check, root, "loose", mount, moved, section)
    profile_file = root / "Profiles/Default/Profile.json"
    profile = read(profile_file)
    profile["packages"].append(mount.as_posix())
    dump(profile_file, profile)
    for i in range(55):
        package = f"browse.extra{i:02}"
        add_package(check, root, f"Extra{i:02}", package,
                    weapon(f"{package}:0x1", 100+i, 800+i, f"OtherWeapon{i:02}"),
                    [BASE, "mundus.core"], next_id=2)
    result = route(check, root, [
        *active("Smith"),
        state("before"),
        click("records_tab"),
        *text("lAtEsWoRd"),
        named("record_result", SWORD),
        step("pause", name="first-comparison-painted"),
        capture("three-versions"),
        observe("three"),
        *text(SWORD),
        observe("key"),
        click("record_package_filter"),
        named("record_package", LATE),
        observe("package"),
        *text("LateNeighbor"),
        observe("package-other"),
        click("record_active_only"),
        observe("active-only"),
        click("record_active_only"),
        *text("SmithSword"),
        observe("historical-name"),
        click("record_differences"),
        observe("differences"),
        capture("differences"),
        named("record_cell", f"{LATE}/damage"),
        named("record_input", f"{LATE}/damage"),
        step("record_text", text="75", replace=True),
        step("pause", name="late-cell-painted"),
        capture("late-cell-active-smith"),
        observe("late-edit"),
        step("resize_workbench", size=COMPACT, zoom=1.5),
        state("compact-definition"),
        scroll("record_cell", f"{BASE}/damage", -600., 0.),
        step("pause", name="compact-cell-painted"),
        capture("compact-late-cell"),
        observe("compact-edit"),
        click("record_version_actions"),
        step("pause", name="compact-menu-painted"),
        capture("compact-late-actions"),
        observe("compact-actions"),
        click("record_apply_cell"),
        step("effective_weapon", key=SWORD, provider=LATE, damage=75, mass_grams=920),
        step("resize_workbench", size=SIZE, zoom=1.),
        step("undo"),
        step("effective_weapon", key=SWORD, provider=LATE, damage=73, mass_grams=920),
        click("record_package_filter"),
        click("record_all_packages"),
        *text("obelisk"),
        named("placement_result", PLACEMENT),
        observe("placement"),
        capture("placement-locations"),
        click("record_history"),
        named("record_version", BASE),
        observe("placement-origin"),
        capture("placement-origin"),
        pick((650, 400), outside=True),
        state("records"),
        click("world"),
        state("after"),
        step("resize_workbench", size=COMPACT, zoom=1.5),
        state("compact-world"),
        click("records_tab"), click("record_fields"),
        capture("compact-placement-fields"),
        state("compact-records"),
    ])
    data = result["records"]
    expected = [BASE, SMITH, LATE]
    for name in ("three", "key", "package", "historical-name"):
        value = data[name]["value"]
        assert value["selected"] == SWORD, value
        assert value["shown"]["columns"] == expected, value
        cat = value["catalogue"]
        assert cat["matches"] == 1 and cat["packages"] == 60, cat
    assert data["package"]["value"]["catalogue"]["package"] == LATE
    assert data["package-other"]["value"]["catalogue"]["matches"] == 1
    assert data["active-only"]["value"]["catalogue"]["matches"] == 0
    edit = [widget["rect"] for widget in data["late-edit"]["widgets"]
            if widget["group"] == "record_input" and widget["id"] == f"{LATE}/damage"]
    assert len(edit) == 1 and edit[0][1][1] - edit[0][0][1] >= 18, edit
    compact_edit = [widget["rect"] for widget in data["compact-edit"]["widgets"]
                    if widget["group"] == "record_input" and widget["id"] == f"{LATE}/damage"]
    assert len(compact_edit) == 1 and compact_edit[0][1][1] - compact_edit[0][0][1] >= 18, compact_edit
    compact_actions = data["compact-actions"]
    assert compact_actions["value"]["selected"] == SWORD and compact_actions["value"]["viewed"] == LATE
    actions = {widget["id"]: widget["rect"] for widget in compact_actions["widgets"]
               if widget["group"] == "record_action"}
    for command in ("Copy as override...", "Copy as new record..."):
        (left, top), (right, bottom) = actions[command]
        assert 0 <= left < right <= COMPACT[0] / 1.5 and 0 <= top < bottom <= COMPACT[1] / 1.5, actions
    difference = data["differences"]["value"]
    assert difference["differences_only"] is True
    assert difference["shown"]["different"] == ["Editor ID", "damage  /  u16", "massGrams  /  u32"]
    placement = data["placement"]["value"]
    assert placement["selected"] == PLACEMENT and placement["placement"]
    assert placement["placement_version"]["viewed"] == moved
    assert "observatory" in placement["placement_version"]["space"], placement
    origin = data["placement-origin"]["value"]
    assert origin["placement_version"]["viewed"] == BASE
    assert "courtyard" in origin["placement_version"]["space"], origin
    for value, history in ((placement, False), (origin, True)):
        assert {"viewed", "history", "differences_only", "shown", "asset"}.isdisjoint(value), value
        shown = value["placement_version"]
        assert shown["history"] is history and shown["differences_only"] is False, shown
        assert shown["columns"] == [BASE, SMITH, moved], shown
    assert data["three"]["value"]["world_placement_revision"] == origin["world_placement_revision"]
    assert len(result["picks"]) == 1
    dump(check.out / "result.json", result)


def long_put(index, editor_id):
    values = "".join(f'        field "value{i:02}" {index + i if i % 3 == 0 else i}\n'
                     for i in range(1, FIELD_COUNT + 1))
    return (f'    put "{KEY}" "{SCHEMA}" version=1 editor-id="{editor_id}" {{\n'
            '        field "name" "Shore access"\n' + values + '    }\n')


def long_chain(check):
    root = check.out / "PortalLab"
    check.out.mkdir(parents=True)
    check.run("installation", [check.cook, "records-install", root, ROOT / "data/portal-lab"])
    schema_fields = "".join(f'    field {i+1} "value{i:02}" "u32"\n' for i in range(1, FIELD_COUNT+1))
    add_package(check, root, "Catalog", ORIGIN, long_put(0, "OriginalAccess"), [], 2,
                f'record "{SCHEMA}" 1 {{\n    field 1 "name" "text"\n{schema_fields}}}\n')
    group = [ORIGIN] + [f"browse.layer{i:02}" for i in range(1, 38)]
    for i, provider in enumerate(group[1:], 1):
        body = (f'    remove "{KEY}" "{SCHEMA}" version=1\n' if i in (4, 20)
                else long_put(i, f"Access{i:02}"))
        requires = [ORIGIN] if i == 1 else [ORIGIN, group[i-1]]
        add_package(check, root, f"Layer{i:02}", provider, body, requires)
    result = route(check, root, [
        *active("Layer03"),
        state("before"), click("records_tab"),
        *text("Shore access"), named("record_result", KEY),
        step("pause", name="first-comparison-painted"),
        capture("long-suggested"), observe("suggested"),
        click("record_history"), named("record_version", group[4]),
        observe("historical-remove"), capture("historical-remove"),
        named("record_pin", group[3]), named("record_pin", group[4]),
        named("record_pin", group[5]),
        click("record_fields"), observe("pinned"),
        capture("nonadjacent-and-remove"),
        click("record_all_columns"), observe("all"),
        capture("all-versions"),
        scroll("record_cell", f"{group[1]}/value01", -1240., -540.),
        step("pause", name="table-wheel-settled"),
        capture("scrolled-both-axes"), observe("scrolled"),
        click("record_suggested_columns"),
        click("record_differences"), observe("differences"), capture("long-differences"),
        click("record_history"),
        scroll("record_version", group[5], 0., -800.),
        step("pause", name="history-wheel-settled"),
        capture("scrolled-history"), observe("history-at-end"),
        named("record_version", group[20]),
        capture("second-remove"), observe("second-remove"),
        state("records"), click("world"), state("after"),
    ])
    data = result["records"]
    assert data["suggested"]["value"]["shown"]["columns"] == [ORIGIN, group[3], group[-1]]
    assert data["suggested"]["value"]["catalogue"]["matches"] == 1
    assert data["historical-remove"]["value"]["viewed"] == group[4]
    assert data["pinned"]["value"]["shown"]["columns"] == [ORIGIN, group[4], group[5], group[-1]]
    assert data["all"]["value"]["shown"]["columns"] == group
    assert data["differences"]["value"]["differences_only"] is True
    assert len(data["differences"]["value"]["shown"]["different"]) == 17
    assert data["second-remove"]["value"]["viewed"] == group[20]
    old = {(widget["group"], widget["id"]): widget["rect"] for widget in data["all"]["widgets"]}
    new = {(widget["group"], widget["id"]): widget["rect"] for widget in data["scrolled"]["widgets"]}
    old_headers = [rect for (kind, _), rect in old.items() if kind == "record_header"]
    new_headers = [rect for (kind, _), rect in new.items() if kind == "record_header"]
    old_fields = [rect for (kind, _), rect in old.items() if kind == "record_field"]
    new_fields = [rect for (kind, _), rect in new.items() if kind == "record_field"]
    assert old_headers and new_headers and old_fields and new_fields
    assert old_headers[0][0][1] == new_headers[0][0][1], (old_headers, new_headers)
    assert old_fields[0][0][0] == new_fields[0][0][0], (old_fields, new_fields)
    assert set(old) != set(new) and ("record_header", ORIGIN) not in new
    assert ("record_field", "value01  /  u32") not in new
    dump(check.out / "result.json", result)


def asset_provenance(check):
    check.out.mkdir(parents=True)
    stock, files, replacement, variant = resources.generate_assets(check.out / "assets")
    root = resources.install(check, check.out, ["packed"], stock, files)["packed"]
    authored = root / resources.CONTENT / "Records.mrec"
    record_hash = hashlib.sha256(authored.read_bytes()).hexdigest()
    replacer = check.out / "replacer-source"
    replacer.mkdir()
    resources.replace(check, root, "packed", "image", replacement / resources.PUBLIC_IMAGE,
                      resources.PUBLIC_IMAGE, replacer)
    resources.replace(check, root, "packed", "model", variant / resources.PUBLIC_SCULPTURE,
                      resources.PUBLIC_SCULPTURE, replacer)
    assert not (root / resources.REPLACER / "Records.mrec").exists()
    definitions = [
        ("image", f"{resources.PACKAGE}:0x1", resources.PUBLIC_IMAGE),
        ("model", f"{resources.PACKAGE}:0x2", resources.PUBLIC_SCULPTURE),
    ]
    steps = [state("before"), click("records_tab")]
    for name, key, _ in definitions:
        steps.extend([*text(key), named("record_result", key), step("pause", name=f"{name}-painted"),
                      capture(f"asset-{name}"), observe(name)])
    result = route(check, root, [*steps, state("records"), click("world"), state("after")])
    for name, key, path in definitions:
        observation = result["records"][name]
        value = observation["value"]
        assert value["selected"] == key and value["viewed"] == resources.PACKAGE, value
        assert value["shown"]["columns"] == [resources.PACKAGE], value
        assert value["asset"] == {"provider": "acceptance.files", "path": path}, value
        assert any(widget["group"] == "asset_source" and widget["id"] == key
                   for widget in observation["widgets"]), observation
    assert hashlib.sha256(authored.read_bytes()).hexdigest() == record_hash
    dump(check.out / "result.json", result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--case", choices=["sparse", "long", "asset", "both"], default="both")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    if args.case in ("sparse", "both"):
        sparse(Check(args.output.resolve() / "sparse", args.binaries.resolve()))
    if args.case in ("long", "both"):
        long_chain(Check(args.output.resolve() / "long", args.binaries.resolve()))
    if args.case == "asset":
        asset_provenance(Check(args.output.resolve() / "asset", args.binaries.resolve()))


if __name__ == "__main__":
    run_cli(main)
