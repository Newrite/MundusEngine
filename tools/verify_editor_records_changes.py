"""Verify the installed Records Changes and profile decisions through headless egui."""

import argparse
import time
from pathlib import Path

from PIL import Image

from gpu_capture import run_cli
from verify_editor_placement_edit import phases, run_route
from verify_editor_records_workspace import add_package, active, capture, click, named, observe, step, text
from verify_editor_workbench import pick
from verify_installed_records_editing import LATE, OBJECT, PATCH, SMITH, SWORD, Verification, observed
from verify_records_slice import Check, dump, read, receipts

BASE = "mundus.base"
NEIGHBOR = f"{SMITH}:0x1"
COMPACT = [960, 600]


def pause(name):
    return step("pause", name=name)


def field(package, name, value):
    address = f"{package}/{name}"
    return [
        named("record_cell", address), named("record_input", address),
        step("record_text", text=str(value), replace=True),
    ]


def fill(name, value):
    return [named("copy_input", name), step("record_text", text=value, replace=True)]


def lookup(check, fixture, name, provider, damage, mass, key=SWORD):
    # The independent Game process exits at the object lookup after emitting the
    # weapon receipt. The open Editor can keep its admitted world during this check.
    log = check.run(name, [fixture.game, "--lookup-weapon", key,
                          "--lookup-object", OBJECT], gpu=True)
    receipt, = receipts(log.read_text(encoding="utf-8"), "RECORDS_RECEIPT")
    assert receipt["key"] == key and receipt["origin"] == key.split(":")[0], receipt
    assert receipt["provider"] == provider, receipt
    assert (receipt["result"]["damage"], receipt["result"]["mass_grams"]) == (damage, mass), receipt
    return receipt


def widget_ids(data, phase, group):
    return {row["id"] for row in data[phase]["widgets"] if row["group"] == group}


def profile_route(check, fixture, name, steps, open_session=False):
    plan = fixture.root / "Screenshots" / f"{name}.json"
    dump(plan, steps)
    args = [fixture.game, "--editor-browse", "--editor-profile-proof", plan]
    if open_session:
        args += ["--lookup-weapon", SWORD, "--capture-spawn", f"Screenshots/{name}-opened.png"]
    return check.run(name, args, gpu=True)


def profile_decisions(check):
    fixture = Verification(check.out, check.binaries, False)
    baseline = fixture.digest(fixture.profile)
    alternate = fixture.profile.parent.parent / "Spare" / "Profile.json"
    initial = read(fixture.profile)
    dump(alternate, initial)
    alternate_hash = fixture.digest(alternate)
    move = step("move_up", folder="Data/Mods/Late")
    reopened = profile_route(check, fixture, "profile-keep-and-discard", [
        move, {"click": "profiles"}, {"click": "Spare"},
        {"expect_draft": "Default", "changed": True, "pending": True},
        {"capture": "Screenshots/profile-switch-dirty.png"},
        {"click": "keep"},
        {"expect_draft": "Default", "changed": True, "pending": False},
        {"click": "reload"},
        {"expect_draft": "Default", "changed": True, "pending": True},
        {"capture": "Screenshots/profile-reload-dirty.png"},
        {"click": "discard_and_continue"},
        {"expect_draft": "Default", "changed": False, "pending": False},
        step("open"),
    ], open_session=True)
    editor, = receipts(reopened.read_text(encoding="utf-8"), "RECORDS_RECEIPT")
    assert editor["provider"] == LATE and editor["result"]["damage"] == 73, editor
    assert fixture.digest(fixture.profile) == baseline and fixture.digest(alternate) == alternate_hash
    lookup(check, fixture, "game-after-keep-discard", LATE, 73, 920)
    profile_route(check, fixture, "profile-save-and-switch", [
        move, {"click": "profiles"}, {"click": "Spare"},
        {"expect_draft": "Default", "changed": True, "pending": True},
        {"click": "save_and_continue"},
        {"expect_draft": "Spare", "changed": False, "pending": False},
        {"capture": "Screenshots/profile-save-and-switch-done.png"},
        {"finish": True},
    ])
    after = fixture.digest(fixture.profile)
    assert after != baseline and fixture.digest(alternate) == alternate_hash
    assert read(fixture.profile) == {**initial, "packages": initial["packages"][:-2] + [
        "Data/Mods/Late", "Data/Mods/Smith",
    ]}
    lookup(check, fixture, "game-after-save-and-switch", SMITH, 69, 810)


def editing(check):
    fixture = Verification(check.out, check.binaries, False)
    start = fixture.snapshot("start")

    def barrier(name):
        time.sleep(0.35)
        if name == "late-published":
            partial = fixture.snapshot(name)
            assert partial["late"] != start["late"] and partial["smith"] == start["smith"]
            assert partial["profile"] == start["profile"]
            lookup(check, fixture, "game-late-only", LATE, 75, 920)
        elif name == "smith-published":
            both = fixture.snapshot(name)
            assert both["smith"] != start["smith"] and both["late"] == fixture.checkpoints["late-published"]["late"]
            assert both["profile"] == start["profile"]
        elif name == "external-write":
            late = fixture.export("late-before-outside-write", "Late")
            external = fixture.root / "Projects/RecordsEditing/OutsideLate.kdl"
            assert 'field "damage" 75' in late
            external.write_text(late.replace('field "damage" 75', 'field "damage" 79', 1), encoding="utf-8")
            fixture.run("outside-publisher", fixture.cook, "records-compile", fixture.root,
                        "Data/Mods/Late", external.relative_to(fixture.root))
            outsider = fixture.snapshot(name)
            assert outsider["late"] != fixture.checkpoints["patch-published"]["late"]
        elif name == "patch-published":
            record = fixture.snapshot(name)
            assert record["profile"] == start["profile"] and record["patch"]
            lookup(check, fixture, "game-patch-disabled", LATE, 75, 920)

    proof, _, seen = run_route(check, fixture.root, "records-changes", [
        *active("Smith"), click("records_tab"), *text("LateSword"),
        named("record_result", SWORD), pause("comparison-ready"), step("remember_world"),
        *field(LATE, "damage", 75), observe("late-destination"), capture("late-destination"),
        click("record_apply_cell"),
        step("effective_weapon", key=SWORD, provider=LATE, damage=75, mass_grams=920),
        *field(SMITH, "massGrams", 815),
        click("save"), pause("changes-painted"), observe("staged"), capture("staged-and-applied"),
        pick((650, 400), outside=True),
        click("records_tab"), *text("SmithNeighbor"), named("record_result", NEIGHBOR),
        *text("LateSword"), named("record_result", SWORD),
        observed(SMITH, 69, 815, draft=True),
        named("record_cell", f"{SMITH}/massGrams"), click("record_apply_cell"),
        observed(SMITH, 69, 815),
        click("changes"), named("save_package", SMITH), observe("both-selected"),
        named("save_package", SMITH), observe("late-selected"),
        step("resize_workbench", size=COMPACT, zoom=1.5),
        pause("compact-ready"), capture("compact-save-only-late"),
        click("save_selected"), step("save_outcome", package=LATE), pause("late-published"),
        observe("late-published"), capture("late-published"),
        step("resize_workbench", size=[1600, 960], zoom=1),
        click("world"), click("records_tab"), *text("SmithNeighbor"),
        named("record_result", NEIGHBOR), *text("LateSword"), named("record_result", SWORD),
        observed(SMITH, 69, 815),
        *field(SMITH, "massGrams", 817), click("record_apply_cell"),
        observed(SMITH, 69, 817), step("reused_world"),
        click("changes"), named("save_package", SMITH), click("save_selected"),
        step("save_outcome", package=SMITH), pause("smith-published"),
        click("records_tab"), click("record_history"), named("record_version", SMITH),
        click("create_patch"), *fill("folder", "Patch"), *fill("package", PATCH),
        observe("historical-patch"), pause("historical-source-create-patch-painted"), capture("historical-source-create-patch"),
        named("copy_confirm", "Create patch"),
        step("effective_weapon", key=SWORD, provider=PATCH, damage=69, mass_grams=817),
        named("record_version", BASE), pause("override-source-painted"), click("copy_override"),
        named("copy_control", "destination"), named("copy_target", PATCH),
        pause("full-key-preserving-override-painted"), capture("full-key-preserving-override"), named("copy_confirm", "Copy as override"),
        step("effective_weapon", key=SWORD, provider=PATCH, damage=10, mass_grams=800),
        named("record_version", SMITH), pause("standalone-source-painted"), click("copy_new"),
        named("copy_control", "destination"), named("copy_target", PATCH),
        pause("standalone-new-record-painted"), capture("standalone-new-record"), named("copy_confirm", "Copy as new record"),
        step("effective_weapon", key=f"{PATCH}:0x1", provider=PATCH, damage=69, mass_grams=817),
        click("changes"), named("save_package", PATCH),
        capture("patch-ready-to-publish"), click("save_selected"),
        step("save_outcome", package=PATCH), pause("patch-published"),
        capture("patch-published-disabled"),
        click("records_tab"), *text(SWORD), named("record_result", SWORD),
        click("record_fields"), click("record_all_columns"),
        named("record_cell", f"{BASE}/damage"), pause("field-source-painted"), click("copy_field"),
        named("copy_control", "destination"), named("copy_target", SMITH),
        pause("copy-field-to-smith-painted"), capture("copy-field-to-smith"), named("copy_confirm", "Copy field"),
        observed(SMITH, 10, 817), step("undo"), observed(SMITH, 69, 817),
        *field(LATE, "damage", 80), click("record_apply_cell"),
        pause("external-write"), click("changes"), named("save_package", LATE),
        click("save_selected"), step("save_outcome", package=LATE, error="change"),
        observe("stale-rejected"), capture("stale-write-rejected"),
    ], extra=["--resolution", "1600x960"], at_pause=barrier)
    observations = phases(seen, "records")
    assert f"Edit destination · {LATE} / damage" in widget_ids(observations, "late-destination", "cell_destination")
    assert widget_ids(observations, "staged", "package_status") == {
        f"{LATE}/Selected for publishing", f"{SMITH}/Apply field input before saving",
    }
    assert widget_ids(observations, "both-selected", "package_status") == {
        f"{SMITH}/Selected for publishing", f"{LATE}/Selected for publishing",
    }
    assert widget_ids(observations, "late-selected", "package_status") == {
        f"{SMITH}/Applied · unsaved", f"{LATE}/Selected for publishing",
    }
    assert widget_ids(observations, "late-published", "package_outcome") == {f"{LATE}/published"}
    assert widget_ids(observations, "historical-patch", "copy_source") == {f"Source · {SMITH} / {SWORD}"}
    assert f"{LATE}/failed" in widget_ids(observations, "stale-rejected", "package_outcome")
    assert fixture.snapshot("outside-bytes-preserved") == fixture.checkpoints["external-write"]
    with Image.open(proof / "compact-save-only-late.png") as image:
        assert list(image.size) == COMPACT
    assert 'field "massGrams" 817' in fixture.export("published-Smith", "Smith")
    assert 'field "damage" 79' in fixture.export("outside-Late", "Late")
    exported = fixture.export("published-Patch", "Patch")
    assert f'put "{SWORD}"' in exported and f'put "{PATCH}:0x1"' in exported
    assert 'next="0x2"' in exported

    profile_before_enable = read(fixture.profile)
    profile_route(check, fixture, "profile-enable-patch", [
        step("enable", folder="Data/Mods/Patch"), step("save"), {"finish": True},
    ])
    assert read(fixture.profile) == {
        **profile_before_enable, "packages": profile_before_enable["packages"] + ["Data/Mods/Patch"],
    }
    lookup(check, fixture, "game-patch-override", PATCH, 10, 800)
    lookup(check, fixture, "game-patch-new-key", PATCH, 69, 817, key=f"{PATCH}:0x1")
    dump(check.out / "observations.json", observations)


def rejected_creation(check, widget, key):
    fixture = Verification(check.out, check.binaries, False)
    start = fixture.snapshot("before")
    rejected = {}

    def barrier(name):
        time.sleep(0.35)
        if name == "rejected":
            rejected.update(fixture.snapshot(name))
            rejected["folder_exists"] = fixture.patch.parent.exists()
            rejected["staging_names"] = sorted(
                path.name for path in (fixture.root / "Data/.EditorModStaging").glob("*")
            )
            dump(check.out / "rejected-destination.json", rejected)
            lookup(check, fixture, "game-after-rejected-copy", LATE, 73, 920)

    create_patch = widget == "create_patch"
    confirm = (named("copy_confirm", "Create patch") if create_patch
               else step("copy", folder="Patch", package=PATCH))
    fill_target = [*fill("folder", "Patch"), *fill("package", PATCH)] if create_patch else []
    _, _, seen = run_route(check, fixture.root, "rejected-create", [
        *active("Smith"), click("records_tab"), *text("LateSword"),
        named("record_result", SWORD), pause("selection-painted"),
        *field(LATE, "visualBase", "mundus.base:0xdead"),
        pause("source-painted"), click(widget), *fill_target,
        pause("destination-painted"), capture("before-rejected-copy"), confirm,
        pause("copy-submitted"), step("status", contains="0xdead"),
        step("effective_weapon", key=SWORD, provider=LATE, damage=73, mass_grams=920),
        pause("rejected"), observe("rejected"), capture("rejected-destination"),
        named("record_input", f"{LATE}/visualBase"),
        step("record_text", text=OBJECT, replace=True),
        pause("corrected-source-painted"), capture("corrected-same-destination"),
        confirm, step("effective_weapon", key=key, provider=PATCH, damage=73, mass_grams=920),
        click("save"), pause("ready-for-publication"), click("save_selected"),
        step("save_outcome", package=PATCH),
    ], extra=["--resolution", "1600x960"], at_pause=barrier)
    observations = phases(seen, "records")
    failed = observations["rejected"]["value"]
    assert failed["selected"] == SWORD and failed["viewed"] == LATE, failed
    assert failed["shown"]["columns"] == [BASE, SMITH, LATE], failed
    assert f"{LATE}/visualBase" in widget_ids(observations, "rejected", "record_input")
    if create_patch:
        assert "Create patch" in widget_ids(observations, "rejected", "copy_confirm")
    assert rejected == {**start, "folder_exists": False, "staging_names": []}, rejected
    saved = fixture.snapshot("corrected-copy-published")
    assert saved == {**start, "patch": fixture.digest(fixture.patch)} and saved["patch"], saved
    assert f'put "{key}"' in fixture.export("patch-after-retry", "Patch")
    lookup(check, fixture, "game-after-corrected-copy", LATE, 73, 920)


def presence(check):
    fixture = Verification(check.out, check.binaries, False)
    schema = "proof.presence.item"
    key = "proof.presence:0x1"
    put = f'    put "{key}" "{schema}" version=1'
    add_package(check, fixture.root, "Presence", "proof.presence",
                put + ' { field "name" "Presence test"; }', [], 2,
                f"""record "{schema}" 1 {{
    field 1 "name" "text"
    field 2 "enabled" "bool" optional=#true default=#true
}}
""")
    add_package(check, fixture.root, "RemovedPresence", "proof.removed-presence",
                f'    remove "{key}" "{schema}" version=1', ["proof.presence"])
    add_package(check, fixture.root, "ExplicitPresence", "proof.explicit-presence",
                put + ' { field "name" "Presence test"; field "enabled" #true; }',
                ["proof.presence", "proof.removed-presence"])
    before = fixture.snapshot("presence-before")
    _, _, seen = run_route(check, fixture.root, "records-presence", [
        *active("Smith"), click("records_tab"), *text("Presence test"),
        named("record_result", key), click("record_history"),
        named("record_pin", "proof.removed-presence"), click("record_fields"),
        pause("presence-painted"), observe("presence"), capture("four-presence-states"),
    ], extra=["--resolution", "1600x960"], at_pause=lambda _: time.sleep(0.35))
    observations = phases(seen, "records")
    values = widget_ids(observations, "presence", "record_presence")
    assert {
        f"{SMITH}/enabled: No operation",
        "proof.removed-presence/enabled: Remove",
        "proof.presence/enabled: Omitted / default true",
        "proof.explicit-presence/enabled: Authored default true",
    } <= values, values
    assert fixture.snapshot("presence-after") == before
    dump(check.out / "observations.json", observations)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, required=True)
    parser.add_argument("--case", choices=["editing", "presence", "profiles", "creation", "all"], default="all")
    args = parser.parse_args()
    output, binaries = args.output.resolve(), args.binaries.resolve()
    if args.case in ("editing", "all"):
        editing(Check(output / "editing", binaries))
    if args.case in ("presence", "all"):
        presence(Check(output / "presence", binaries))
    if args.case in ("profiles", "all"):
        profile_decisions(Check(output / "profiles", binaries))
    if args.case in ("creation", "all"):
        for variant, widget, key in [
            ("patch", "create_patch", SWORD),
            ("override", "copy_override", SWORD),
            ("standalone", "copy_new", f"{PATCH}:0x1"),
        ]:
            rejected_creation(Check(output / f"rejected-{variant}", binaries), widget, key)


if __name__ == "__main__":
    run_cli(main)
