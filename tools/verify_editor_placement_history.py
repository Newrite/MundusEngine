'''Verify installed Placement history through Editor UI commands and GPU picking.'''

import argparse
import hashlib
import shutil
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from gpu_capture import PICK_LOGGING, run_cli
from verify_editor_picking import match_pixel_requests
from verify_records_slice import Check, ROOT, dump, read, receipts
from verify_stable_placement_move import (
    COURTYARD, KEY, MISSING, MOD_A, MOD_B, OBELISK_DEFINITION, OBSERVATORY,
    PACKAGE_A, PACKAGE_B, POSE_A, POSE_B, SECTION, SPACE_KEYS, capture_args,
    contribution, install, placement_lifecycle_receipt, pose_bytes, prepare_mods,
    seed_source, select_mods, write_b_section,
)

BASE = "mundus.base"
WEAPON = "mundus.base:0x2"
SECOND = "mundus.base:0xc"
ORDER = ["mundus.core", BASE, PACKAGE_A, PACKAGE_B]
SIZE = "1440x880"
# Expected 1x workbench bounds at SIZE. GPU captures use absolute output pixels.
VIEWPORT = (0, 70, 1050, 880)
PROFILE_PICK = (525, 475)


def step(action, **fields):
    return {"action": action, **fields}


def search(key):
    return step("search_placement", query=key)


def observe(key, status, **expected):
    return step("observe_placement", key=key, expected={"result": {"status": status}, **expected})


def active(folder):
    return [step("open_picker"), step("existing", folder=folder.as_posix())]


def counters(phase):
    return step("placement_counters", phase=phase)


def click(widget):
    return step("click_widget", widget=widget)


def fingerprint(installation):
    hashes = {}
    for directory in ("Profiles", "Data"):
        for path in sorted((installation / directory).rglob("*")):
            if path.is_file():
                with path.open("rb") as stream:
                    hashes[path.relative_to(installation).as_posix()] = hashlib.file_digest(
                        stream, "sha256"
                    ).hexdigest()
    return hashes


def route(check, installation, name, steps, extra=()):
    proof = installation / "Screenshots" / name
    dump(proof / "steps.json", steps)
    before = fingerprint(installation)
    command = [installation / "Game.exe", "--editor-browse", "--editor-mod-proof", proof, *extra]
    with ThreadPoolExecutor(max_workers=1) as executor:
        run = executor.submit(check.run, name, command, gpu=True, logging=PICK_LOGGING)
        for action in steps:
            if action["action"] != "pause":
                continue
            phase = action["name"]
            while not (proof / f"{phase}.ready").exists() and not run.done():
                time.sleep(0.02)
            if not run.done():
                # Allow the collapsing header and Egui input to settle before the capture.
                time.sleep(0.30)
                (proof / f"{phase}.resume").write_bytes(b"resume")
        log = run.result()
    after = fingerprint(installation)
    assert before == after, name
    dump(proof / "source-sha256.json", {"before": before, "after": after})
    seen = receipts(log.read_text(encoding="utf-8"), "MOD_RECEIPT")
    assert seen[-1] == {"complete": True, "steps": len(steps)}, (log, seen)
    return proof, log, seen


def unchanged(events, start, end):
    grouped = {row["phase"]: row["streaming"] for row in events if "phase" in row}
    assert grouped[start] == grouped[end], grouped
    return grouped[start]


def chain(event, providers, status, poses):
    row = event["placement"] if "placement" in event else event["history"]
    assert row["key"] == KEY and row["owner"] == BASE, row
    assert row["winner"] == providers[-1] and row["result"]["status"] == status, row
    entry = row["entry"]
    assert entry["source"] == {"id": "obelisk", "space": SPACE_KEYS[COURTYARD]}, entry
    assert [version["provider"] for version in entry["versions"]] == providers, entry
    for version, authored in zip(entry["versions"], poses, strict=True):
        operation = version["operation"]
        if authored is None:
            assert operation == {"op": "remove"}, operation
        else:
            room, pose = authored
            assert operation["op"] == "put" and operation["space"] == SPACE_KEYS[room], operation
            assert operation["put"]["definition"] == OBELISK_DEFINITION, operation
            assert pose_bytes(operation["put"]["pose"]) == pose_bytes(pose), operation
    return row


def verify_lifecycle(check, installation, form, versions):
    lifecycle_cmd = [installation / "Game.exe", "--editor-browse", "--resolution", SIZE,
                     "--placement-lifecycle", KEY]
    before = fingerprint(installation)
    log = check.run(f"{form}-editor-lifecycle", lifecycle_cmd, gpu=True)
    after = fingerprint(installation)
    assert before == after, log
    dump(check.out / f"{form}-lifecycle-sha256.json", {"before": before, "after": after})
    relocation = placement_lifecycle_receipt(log)
    stages = receipts(log.read_text(encoding="utf-8"), "PLACEMENT_EDITOR_LIFECYCLE")
    assert [row["phase"] for row in stages] == ["before_admission", "after_eviction"], stages
    assert stages[0]["history"] == stages[1]["history"], stages
    for row in stages:
        assert row["before"] == row["after"], row
        chain(row, [BASE, PACKAGE_A, PACKAGE_B], "found", versions)
    assert [row["before"]["room_requests"] for row in stages] == [0, relocation[-1]["room_requests"]]
    return {"observations": stages, "room_events": relocation, "log": str(log)}


def verify_live(check, installation, form, versions):
    name = f"{form}-live-selection"
    args, _, screenshot = capture_args(installation, name, True, True)
    args = args[1:-2]
    args[args.index("--resolution") + 1] = SIZE
    args += ["--pick-pixel", ",".join(map(str, PROFILE_PICK))]
    proof, log, events = route(check, installation, name, [
        *active(MOD_A),
        step("target", id=PACKAGE_A, enabled=True, order=ORDER),
        step("select", key=WEAPON),
        step("set_field", key=WEAPON, field="damage", value=94),
        observe(KEY, "found", active=PACKAGE_A, active_operation="Put", winner=PACKAGE_B, order=ORDER),
        counters("before_inspection"),
        click("world"),
        click("compare_placement"),
        step("pause", name="compare-visible"),
        observe(KEY, "found", comparison=True),
        step("capture", name="history"),
        click("winning_placement_base"),
        step("pause", name="base-visible"),
        step("versions", key=OBELISK_DEFINITION, viewed=PACKAGE_A, columns=[
            {"provider": BASE, "operation": "put", "effective": True},
            {"provider": PACKAGE_A, "operation": None, "active": True},
        ]),
        step("target", id=PACKAGE_A, enabled=True, order=ORDER),
        step("select", key=WEAPON),
        step("inspector", key=WEAPON, provider=BASE, fields={"damage": 94, "massGrams": 800}, draft=True),
        step("effective_weapon", key=WEAPON, provider=BASE, damage=10, mass_grams=800),
        counters("after_inspection"),
    ], args)
    text = log.read_text(encoding="utf-8")
    pick, = match_pixel_requests(text, [{"command_id": 1, "pixel": list(PROFILE_PICK)}])
    startup = receipts(text, "PLACEMENT_KEYED_STARTUP")[-1]
    assert startup["reused"] and startup["published_bytes"] == 0, startup
    assert pick["outcome"] == "accepted" and pick["space"] == OBSERVATORY, pick
    assert (pick["placement_key"], pick["placement_provider"]) == (KEY, PACKAGE_B), pick
    assert pick["raw_tag"] == pick["placement_tag"] and pick["prepass_depth"] == pick["main_depth"], pick
    live = next(row for row in events if row.get("placement", {}).get("comparison"))
    return {
        "history": chain(live, [BASE, PACKAGE_A, PACKAGE_B], "found", versions),
        "streaming": unchanged(events, "before_inspection", "after_inspection"),
        "pick": pick, "screen": str(proof / "history.png"), "capture": str(screenshot),
        "startup_locator": startup,
        "log": str(log), "observations": str(proof / "observations.jsonl"),
    }

def verify_reverse(check, installation, form, versions):
    base, a, b = versions
    name = f"{form}-reverse-order"
    temporary_order = Path("Screenshots") / name / "profile-actions.json"
    dump(installation / temporary_order, [
        step("move_up", folder=MOD_B.as_posix()), step("open"),
    ])
    _, log, events = route(check, installation, name, [
        *active(MOD_A), counters("before_inspection"), search(KEY),
        observe(KEY, "found", active=PACKAGE_A, active_operation="Put", winner=PACKAGE_A,
                order=["mundus.core", BASE, PACKAGE_B, PACKAGE_A]),
        counters("after_inspection"),
    ], ["--resolution", SIZE, "--editor-profile-proof", temporary_order])
    reverse = next(row for row in events if "placement" in row)
    return {"history": chain(reverse, [BASE, PACKAGE_B, PACKAGE_A], "found", [base, b, a]),
            "streaming": unchanged(events, "before_inspection", "after_inspection"), "log": str(log)}


def verify_removed(check, source_installation, form, versions, mods):
    base, a, _ = versions
    installation = source_installation.parent / "removed-install"
    shutil.copytree(source_installation, installation, ignore=shutil.ignore_patterns("Cache", "Screenshots"))
    profiles = installation / "Profiles"
    shutil.copytree(profiles / "Default", profiles / "Removed")
    profile_path = profiles / "Removed/Profile.json"
    profile = read(profile_path)
    profile["config"] = "Profiles/Removed/Viewer.json"
    dump(profile_path, profile)
    authored = shutil.copytree(mods[MOD_B], installation.parent / "PlacementBRemoved")
    write_b_section(check, installation, form, authored,
                    {"version": 2, "operations": [{"op": "remove", "key": KEY}]}, "removed")
    name = f"{form}-removed"
    proof, log, events = route(check, installation, name, [
        *active(MOD_A), counters("before_A"),
        click("browse_placements"),
        step("pause", name="browse-a"),
        click("affected_placements"),
        step("pause", name="filter-a"),
        step("listed_placement", key=SECOND, listed=False),
        click("first_placement"),
        observe(KEY, "removed", active=PACKAGE_A),
        click("compare_placement"),
        step("pause", name="compare-a"),
        observe(KEY, "removed", active=PACKAGE_A, active_operation="Put", winner=PACKAGE_B, comparison=True),
        search(SECOND), observe(SECOND, "found", active_operation="No operation"),
        search(MISSING), observe(MISSING, "missing", active_operation="No operation"),
        search(OBELISK_DEFINITION), observe(OBELISK_DEFINITION, "wrong_type", active_operation="No operation"),
        counters("after_A"),
        *active(MOD_B), counters("before_B"),
        step("listed_placement", key=SECOND, listed=False),
        click("browse_placements"),
        step("pause", name="browse-b"),
        click("first_placement"),
        observe(KEY, "removed", active=PACKAGE_B, active_operation="Remove", winner=PACKAGE_B, comparison=True),
        step("pause", name="removed-visible"),
        step("capture", name="removed-with-filter"),
        counters("after_B"),
    ], ["--resolution", SIZE, "--profile", "Removed"])
    rows = [row for row in events
            if row.get("placement", {}).get("key") == KEY and row["placement"]["comparison"]]
    assert len(rows) == 2, rows
    return {
        "histories": [chain(row, [BASE, PACKAGE_A, PACKAGE_B], "removed", [base, a, None]) for row in rows],
        "streaming_A": unchanged(events, "before_A", "after_A"),
        "streaming_B": unchanged(events, "before_B", "after_B"),
        "screen": str(proof / "removed-with-filter.png"), "log": str(log),
        "observations": str(proof / "observations.jsonl"),
    }


def verify(check, installation, form, origin, mods):
    versions = [(COURTYARD, origin["pose"]), (COURTYARD, POSE_A), (OBSERVATORY, POSE_B)]
    select_mods(installation, [MOD_A, MOD_B])
    report = {
        "lifecycle": verify_lifecycle(check, installation, form, versions),
        "live": verify_live(check, installation, form, versions),
        "reverse": verify_reverse(check, installation, form, versions),
        "removed": verify_removed(check, installation, form, versions, mods),
    }
    from PIL import Image

    for shot in (report["live"]["screen"], report["removed"]["screen"]):
        with Image.open(shot) as image:
            assert image.size == (1440, 880), (shot, image.size)
            image.verify()
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    args = parser.parse_args()
    check = Check(args.output.resolve(), args.binaries.resolve())
    check.out.mkdir(parents=True)
    source = check.out / "source"
    origin, _ = seed_source(source)
    section = read(source / SECTION)
    section["operations"].append(contribution(
        SECOND, SPACE_KEYS[COURTYARD], OBELISK_DEFINITION, "obelisk",
        {"translation": [-4.8, 0.65, 8.3], "rotation": [0, 0, 0, 1]},
    ))
    dump(source / SECTION, section)
    forms = ("loose", "packed") if args.format == "both" else (args.format,)
    for form in forms:
        installation = install(check, form, source)
        mods = prepare_mods(check, installation, form, origin)
        dump(check.out / f"report-{form}.json", verify(check, installation, form, origin, mods))


if __name__ == "__main__":
    run_cli(main)
