"""Exercise installed placement authoring and measure its incremental publication."""

import argparse
import hashlib
import shutil
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from gpu_capture import PICK_LOGGING, run_cli
from verify_editor_placement_history import (
    BASE, ORDER, PROFILE_PICK, SIZE, WEAPON, active, fingerprint, observe, search, step, verify_lifecycle,
)
from verify_editor_picking import match_pixel_requests
from verify_records_slice import Check, ROOT, dump, read, receipts
from verify_stable_placement_move import (
    COURTYARD, KEY, MOD_A, MOD_B, OBSERVATORY, PACKAGE_A, PACKAGE_B, POSE_A, POSE_B,
    SECTION, capture_args, install, lookup, pack_entries, page_label, pose_bytes,
    prepare_mods, read_packed_json, seed_source, select_mods, write_b_section,
)


def edit(op, **fields):
    return step("placement_edit", command={"op": op, **fields})


def preview(name, **expected):
    return step("observe_placement_preview", name=name, expected=expected)


def pointer(event, dx=0, dy=0):
    return step("placement_pointer", event=event, delta=[dx, dy])


def drag(dx, dy=0):
    return [pointer("press"), pointer("move", dx // 2, dy // 2), pointer("move", dx, dy),
            pointer("release", dx, dy)]


def pause(name):
    return step("pause", name=name)


def navigation(name, room):
    return step("observe_navigation", name=name, room=room)


def source_witness(installation):
    return {path: {"sha256": sha, "bytes": (installation / path).stat().st_size}
            for path, sha in fingerprint(installation).items()}


def indexes(projection):
    def signature(path):
        data = path.read_bytes()
        return {"sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}

    def describe(path, key):
        pack = Path(path)
        entry = pack_entries(pack)[key]
        return {
            "logical_index": {"digest": entry["digest"], "bytes": entry["bytes"]},
            "physical_vfs_index": signature(pack / "active.idx"),
            "entries": pack_entries(pack),
        }

    result = {
        f"{room} page index": describe(receipt["effective_pack"], receipt["effective_index"])
        for room, receipt in projection["rooms"].items()
    }
    locator = projection["locator"]
    result["locator manifest"] = describe(locator["pack_path"], locator["index_key"])
    return result


def file_witness(installation):
    root = installation / "Cache"
    result = {}
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(installation)
        if path.is_file() and any(part.lower() == "placements" for part in relative.parts):
            stat = path.stat()
            result[relative.as_posix()] = {
                "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                "bytes": stat.st_size, "mtime_ns": stat.st_mtime_ns,
            }
    return result


def author_section(installation, directory, form):
    folder = installation / directory
    manifest = read(folder / "Manifest.json")
    descriptor, = manifest["placements"]
    mount = folder / manifest["assets"][descriptor["mount"]]
    if form == "packed":
        return read_packed_json(mount, pack_entries(mount)[descriptor["key"]])
    return read(mount / descriptor["key"])


def run_route(check, installation, name, steps, extra=(), at_pause=None):
    proof = installation / "Screenshots" / name
    dump(proof / "steps.json", steps)
    command = [installation / "Game.exe", "--editor-browse", "--editor-mod-proof", proof,
               "--resolution", SIZE, *extra]
    with ThreadPoolExecutor(max_workers=1) as executor:
        run = executor.submit(check.run, name, command, gpu=True, logging=PICK_LOGGING)
        for action in steps:
            if action["action"] != "pause":
                continue
            phase = action["name"]
            while not (proof / f"{phase}.ready").exists() and not run.done():
                time.sleep(0.02)
            if not run.done():
                if at_pause:
                    at_pause(phase)
                (proof / f"{phase}.resume").write_bytes(b"resume")
        log = run.result()
    text = log.read_text(encoding="utf-8")
    events = receipts(text, "MOD_RECEIPT")
    assert events[-1] == {"complete": True, "steps": len(steps)}, (log, events)
    return proof, log, events


def phases(events, field):
    return {row[field]: row for row in events if field in row}


def identity(items):
    return {name: (item["digest"], item["bytes"]) for name, item in items.items()}


def edited_products(before, after):
    page_changes = {}
    for room, from_room in before["pages"].items():
        old = identity(from_room)
        new = identity(after["pages"][room])
        changed = sorted(name for name in old.keys() | new.keys() if old.get(name) != new.get(name))
        page_changes[room] = {
            "changed": {name: {"before": old.get(name), "after": new.get(name)} for name in changed},
            "reused": sorted(old.keys() - set(changed)),
            "changed_payload_bytes": sum(new[name][1] for name in changed if name in new),
        }
    old_buckets = identity(before["locator_buckets"])
    new_buckets = identity(after["locator_buckets"])
    changed = sorted(name for name in old_buckets.keys() | new_buckets.keys()
                     if old_buckets.get(name) != new_buckets.get(name))
    return {"pages": page_changes, "locator": {
        "changed": {key: {"before": old_buckets.get(key), "after": new_buckets.get(key)} for key in changed},
        "reused": sorted(old_buckets.keys() - set(changed)),
        "changed_payload_bytes": sum(new_buckets[key][1] for key in changed if key in new_buckets),
    }}


def difference(before, after):
    return {key: {"before": before.get(key), "after": after.get(key)}
            for key in before.keys() | after.keys() if before.get(key) != after.get(key)}


def early(check, installation, form):
    name = f"{form}-early-edit"
    before = lookup(check, installation, form, "early-before")
    authors = source_witness(installation)
    snapshots = {}
    authored_before = author_section(installation, MOD_A, form)
    before_indexes = indexes(before)
    args, _, _ = capture_args(installation, name, True, True)
    args = args[3:-2] + ["--pick-pixel", ",".join(map(str, PROFILE_PICK))]

    def snapshot(phase):
        snapshots[phase] = file_witness(installation)
        if phase != "after-save":
            assert source_witness(installation) == authors, ("writes before Save", phase)

    proof, log, events = run_route(check, installation, name, [
        *active(MOD_A),
        step("target", id=PACKAGE_A, enabled=True, order=ORDER),
        step("select", key=WEAPON),
        step("set_field", key=WEAPON, field="damage", value=94),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        navigation("before", OBSERVATORY),
        pause("before-preview"),
        edit("open", source=PACKAGE_A),
        preview("initial", room=COURTYARD, target=PACKAGE_A, base="obelisk"),
        *drag(190),
        preview("moved"),
        edit("undo"), preview("undo"),
        edit("redo"), preview("redo"),
        pointer("press"), pointer("move", -100, -30), preview("second-drag", dragging=True),
        pointer("cancel"), preview("cancel", dragging=False),
        step("capture", name="edited-a"),
        pause("before-save"),
        edit("save"),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B, placement_dirty=False),
        preview("reopened"),
        pause("after-save"),
        edit("profile"),
        navigation("after", OBSERVATORY),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_B),
        step("select", key=WEAPON),
        step("inspector", key=WEAPON, provider=BASE, fields={"damage": 94, "massGrams": 800}, draft=True),
        step("effective_weapon", key=WEAPON, provider=BASE, damage=10, mass_grams=800),
        step("capture", name="profile-b"),
    ], args, snapshot)
    text = log.read_text(encoding="utf-8")
    pick, = match_pixel_requests(text, [{"command_id": 1, "pixel": list(PROFILE_PICK)}])
    assert (pick["placement_key"], pick["placement_provider"], pick["space"]) == (KEY, PACKAGE_B, OBSERVATORY), pick
    views = {name: row["value"] for name, row in phases(events, "preview").items()}
    assert pose_bytes(views["initial"]["pose"]) == pose_bytes(POSE_A), views
    assert views["undo"]["pose"] == views["initial"]["pose"], views
    for name in ("redo", "cancel", "reopened"):
        assert views[name]["pose"] == views["moved"]["pose"], views
    assert views["second-drag"]["pose"] != views["moved"]["pose"], views
    assert abs(views["moved"]["pose"]["translation"][0] - POSE_A["translation"][0]) > 0.3, views
    cameras = phases(events, "navigation")
    assert cameras["before"]["pose"] == cameras["after"]["pose"], cameras
    assert cameras["before"]["open"] == cameras["after"]["open"], cameras

    after = lookup(check, installation, form, "early-after")
    assert pose_bytes(after["keys"][KEY]["placement"]["pose"]) == pose_bytes(POSE_B)
    assert before["pages"] == after["pages"] and before["locator_entries"] == after["locator_entries"]
    assert snapshots["before-preview"] == snapshots["before-save"] == snapshots["after-save"]
    active_section = author_section(installation, MOD_A, form)
    old, *old_neighbors = authored_before["operations"]
    changed, *neighbors = active_section["operations"]
    assert neighbors == old_neighbors
    assert {key: old.get(key) for key in ("key", "definition", "marker", "baseAlias", "origin", "source")} == {
        key: changed.get(key) for key in ("key", "definition", "marker", "baseAlias", "origin", "source")
    }
    assert pose_bytes(changed["pose"]) == pose_bytes(views["moved"]["pose"]), changed
    all_author_changes = difference(authors, source_witness(installation))
    locks = {
        path: change for path, change in all_author_changes.items()
        if path.endswith(("/.Profile.lock", "/.terrain.lock", "/catalog.lock", "/publish.lock"))
    }
    assert all((installation / path).stat().st_size == 0 for path in locks), locks
    author_changes = {path: change for path, change in all_author_changes.items() if path not in locks}
    assert all(path.startswith(MOD_A.as_posix() + "/Assets/") for path in author_changes), author_changes

    return {"before": before, "after": after, "products": edited_products(before, after),
            "indexes": {"before": before_indexes, "after": indexes(after)},
            "author_changes": author_changes, "lock_files": locks, "authored_a": {"before": authored_before, "after": active_section}, "derived_files": snapshots, "pick": pick, "views": views,
            "author_save": receipts(text, "PLACEMENT_SAVE_RECEIPT"), "startup_locator": receipts(text, "PLACEMENT_KEYED_STARTUP"),
            "startup_pages": receipts(text, "PLACEMENT_STARTUP_ROOM"),
            "screens": [str(proof / name) for name in ("edited-a.png", "profile-b.png")], "log": str(log)}


def configure_control(installation):
    profile = read(installation / "Profiles/Default/Profile.json")
    profile["packages"].remove(MOD_B.as_posix())
    dump(installation / "Profiles/Control/Profile.json", profile)


def winner(check, installation, form, previous):
    configure_control(installation)
    before = lookup(check, installation, form, "winner-before", profile="Control")
    start = before["keys"][KEY]["placement"]["pose"]
    assert pose_bytes(start) == pose_bytes(previous), start
    assert before["keys"][KEY]["provider"] == PACKAGE_A
    before_indexes = indexes(before)
    authors = source_witness(installation)
    snapshots = {}
    exact_rotation = [0.0, 0.38268343, 0.0, 0.9238795]

    def snapshot(phase):
        snapshots[phase] = file_witness(installation)

    proof, log, events = run_route(check, installation, f"{form}-winning-edit", [
        *active(MOD_A),
        search(KEY),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_A),
        pause("before"),
        edit("open", source=PACKAGE_A),
        preview("initial", room=COURTYARD),
        *drag(450),
        preview("crossed", room=COURTYARD),
        pause("dragged"),
        edit("save"),
        preview("reopened"),
        pause("after"),
        edit("profile"),
        observe(KEY, "found", active=PACKAGE_A, winner=PACKAGE_A),
        step("capture", name="winning"),
    ], ("--profile", "Control"), snapshot)
    text = log.read_text(encoding="utf-8")
    after = lookup(check, installation, form, "winner-after", profile="Control")
    current = after["keys"][KEY]["placement"]["pose"]
    views = {name: row["value"] for name, row in phases(events, "preview").items()}
    assert pose_bytes(views["initial"]["pose"]) == pose_bytes(previous)
    assert pose_bytes(current) == pose_bytes(views["crossed"]["pose"]) == pose_bytes(views["reopened"]["pose"])
    winner_indexes = indexes(after)
    winning_author_changes = difference(authors, source_witness(installation))
    old_address = before["locator_entries"][KEY]["Found"]["address"]
    new_address = after["locator_entries"][KEY]["Found"]["address"]
    assert old_address["page"]["cell"] != new_address["page"]["cell"], (old_address, new_address, views)
    products = edited_products(before, after)
    assert set(products["pages"][COURTYARD]["changed"]) == {
        page_label(old_address["page"]), page_label(new_address["page"]),
    }, products
    assert not products["pages"][OBSERVATORY]["changed"], products
    assert list(products["locator"]["changed"]) == ["mundus.base/000000"], products
    moved_neighbors = {}
    for key in before["locator_entries"].keys() & after["locator_entries"].keys() - {KEY}:
        a = before["locator_entries"][key].get("Found")
        b = after["locator_entries"][key].get("Found")
        if a and b and a["address"] != b["address"]:
            assert a["id"] == b["id"] and a["room"] == b["room"], (key, a, b)
            moved_neighbors[key] = {"before": a["address"], "after": b["address"]}
    assert moved_neighbors
    assert snapshots["before"] == snapshots["dragged"]

    put = {"translation": current["translation"], "rotation": exact_rotation}
    route, rotation_log, _ = run_route(check, installation, f"{form}-rotation", [
        *active(MOD_A), search(KEY), observe(KEY, "found", winner=PACKAGE_A), edit("open", source=PACKAGE_A),
        preview("before"), edit("apply_pose", pose=put), preview("rotated"),
        edit("save"), preview("accepted"), edit("profile"), observe(KEY, "found", winner=PACKAGE_A),
    ], ("--profile", "Control"))
    rotation = lookup(check, installation, form, "rotation", profile="Control")
    assert pose_bytes(rotation["keys"][KEY]["placement"]["pose"]) == pose_bytes(put)
    return {"before": before, "after": after, "products": products, "views": views,
            "indexes": {"before": before_indexes, "after": winner_indexes}, "author_changes": winning_author_changes,
            "address": {"before": old_address, "after": new_address, "neighbors": moved_neighbors},
            "derived_files": snapshots, "file_changes": difference(snapshots["before"], snapshots["after"]),
            "author_save": receipts(text, "PLACEMENT_SAVE_RECEIPT"), "startup_pages": receipts(text, "PLACEMENT_STARTUP_ROOM"),
            "startup_locator": receipts(text, "PLACEMENT_KEYED_STARTUP"), "log": str(log),
            "rotation": {"run": str(rotation_log), "receipt": rotation}, "screenshot": str(proof / "winning.png")}


def controls(check, installation, form):
    out = {}
    if form == "loose":
        path = installation / MOD_A / "Assets" / SECTION
        changed_origin = "external/edit-conflict"

        def external(phase):
            section = read(path)
            section["operations"][0]["origin"] = (
                changed_origin if phase == "external" else "external/clean-draft"
            )
            dump(path, section)

        _, log, events = run_route(check, installation, "loose-conflict", [
            *active(MOD_A), search(KEY), observe(KEY, "found", winner=PACKAGE_A), edit("open", source=PACKAGE_A),
            preview("start"), *drag(-70), preview("first-drag"),
            edit("undo"), preview("clean-retained"), pause("external-clean"),
            *active(MOD_B),
            step("status", contains="opened placement section changed on disk"),
            step("target", id=PACKAGE_A, enabled=True),
            edit("reload"), preview("clean-rebased"), edit("redo"), preview("retained"),
            pause("external"),
            *active(MOD_B),
            step("status", contains="opened placement section changed on disk"),
            step("target", id=PACKAGE_A, enabled=True),
            preview("after-rejected-switch"),
            edit("save"), step("placement_status", contains="changed on disk"), preview("after-conflict"),
            edit("reload"), preview("after-reload"), edit("save"), preview("after-retry"),
            edit("profile"), observe(KEY, "found", winner=PACKAGE_A),
        ], ("--profile", "Control"), external)
        history = phases(events, "preview")
        assert history["clean-retained"]["value"]["pose"] == history["clean-rebased"]["value"]["pose"]
        assert history["first-drag"]["value"]["pose"] == history["retained"]["value"]["pose"]
        for name in ("after-rejected-switch", "after-conflict", "after-reload", "after-retry"):
            assert history[name]["value"]["pose"] == history["retained"]["value"]["pose"], history
        assert read(path)["operations"][0]["origin"] == changed_origin
        out["conflict"] = {"log": str(log), "observations": events}

    _, log, events = run_route(check, installation, f"{form}-remove-drop-create", [
        *active(MOD_A), search(KEY), observe(KEY, "found", winner=PACKAGE_A),
        edit("remove"), edit("save"), observe(KEY, "removed", winner=PACKAGE_A, active_operation="Remove"),
        edit("drop"), edit("save"), observe(KEY, "found", winner=BASE, active_operation="No operation"),
        edit("open", source=BASE), preview("explicit-source", source=BASE, target=PACKAGE_A),
        *drag(110), preview("first-override"), edit("save"), preview("saved-override"),
        edit("profile"), observe(KEY, "found", winner=PACKAGE_A),
    ], ("--profile", "Control"))
    placed = lookup(check, installation, form, "first-override", profile="Control")
    out["operations"] = {"log": str(log), "observations": events, "game": placed}
    return out


def hidden_by_remove(check, installation, form, authored_b):
    removed = installation.with_name("removed-install")
    shutil.copytree(installation, removed, ignore=shutil.ignore_patterns("Cache", "Screenshots"))
    authored = installation.with_name("removed-b")
    shutil.copytree(authored_b, authored)
    write_b_section(check, removed, form, authored, {
        "version": 2, "operations": [{"op": "remove", "key": KEY}],
    }, "removed")
    proof, log, events = run_route(check, removed, f"{form}-view-under-remove", [
        *active(MOD_A),
        search(KEY),
        observe(KEY, "removed", winner=PACKAGE_B, active_operation="Put"),
        edit("open", source=PACKAGE_A),
        preview("hidden-put", source=PACKAGE_A, target=PACKAGE_A, room=COURTYARD),
        edit("profile"),
        observe(KEY, "removed", winner=PACKAGE_B),
    ])
    result = lookup(check, removed, form, "removed")
    assert result["keys"][KEY]["status"] == "removed"
    return {"log": str(log), "observations": events, "game": result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    parser.add_argument("--early-only", action="store_true")
    args = parser.parse_args()
    check = Check(args.output.resolve(), args.binaries.resolve())
    check.out.mkdir(parents=True)
    source = check.out / "source"
    origin, _ = seed_source(source)
    forms = ("loose", "packed") if args.format == "both" else (args.format,)
    for form in forms:
        installation = install(check, form, source)
        mods = prepare_mods(check, installation, form, origin)
        # Keep a second operation in the real A section as a sibling witness.
        authored = mods[MOD_A]
        section = read(authored / SECTION)
        neighbor = next(row for row in read(source / SECTION)["operations"] if row["key"] == "mundus.base:0x5")
        section["operations"].append({key: value for key, value in neighbor.items() if key != "source"})
        dump(authored / SECTION, section)
        mounted = installation / MOD_A / "Assets"
        if form == "packed":
            check.run(f"{form}-sibling", [check.binaries / "mundus-pack.exe", "repack", authored, mounted])
        else:
            shutil.copyfile(authored / SECTION, mounted / SECTION)
        select_mods(installation, [MOD_A, MOD_B])
        report = {"early": early(check, installation, form)}
        dump(check.out / f"report-{form}.json", report)
        if not args.early_only:
            report["lifecycle"] = verify_lifecycle(check, installation, form, [
                (COURTYARD, origin["pose"]),
                (COURTYARD, report["early"]["views"]["moved"]["pose"]),
                (OBSERVATORY, POSE_B),
            ])
            report["winner"] = winner(check, installation, form, report["early"]["views"]["moved"]["pose"])
            dump(check.out / f"report-{form}.json", report)
            report["controls"] = controls(check, installation, form)
            if form == "packed":
                report["late_remove"] = hidden_by_remove(check, installation, form, mods[MOD_B])
            dump(check.out / f"report-{form}.json", report)


if __name__ == "__main__":
    run_cli(main)
