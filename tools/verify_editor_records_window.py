"""Exercise the installed Editor's Records window with offscreen rendering."""

import argparse
import time
from pathlib import Path

from PIL import Image

from gpu_capture import run_cli
from verify_editor_placement_edit import phases, run_route
from verify_editor_records_changes import field, lookup, pause, widget_ids
from verify_editor_records_workspace import active, click, named, observe, step, text
from verify_installed_records_editing import LATE, SMITH, SWORD, Verification, observed
from verify_records_slice import Check, dump


def window(name, detached):
    return step("observe_records_window", name=name, detached=detached)



def late(damage):
    return step("effective_weapon", key=SWORD, provider=LATE, damage=damage, mass_grams=920)

def verify(check):
    fixture = Verification(check.out, check.binaries, False)
    start = fixture.snapshot("start")

    def settle_popup(name):
        if name in {"popup-ready", "popup-reattached"}:
            time.sleep(0.35)

    proof, _, events = run_route(check, fixture.root, "records-window", [
        *active("Smith"), click("records_tab"), *text("LateSword"),
        named("record_result", SWORD), pause("docked-ready"),
        step("remember_world"), window("docked", False),
        click("detach_records"), window("detached", True),
        step("records_window_focus", detached=True),
        *field(LATE, "damage", 75), click("record_apply_cell"),
        late(75), observed(SMITH, 69, 810), window("late-applied", True),
        step("records_window_focus", detached=False),
        step("records_window_shortcut"),
        late(75), window("unfocused-undo-ignored", True),
        step("records_window_focus", detached=True),
        step("records_window_shortcut"),
        late(73), observed(SMITH, 69, 810), window("undone", True),
        step("records_window_shortcut", redo=True),
        late(75), observed(SMITH, 69, 810), window("redone", True),
        *field(SMITH, "massGrams", 815), observed(SMITH, 69, 815, draft=True),
        step("records_window_gesture", detached=True),
        pause("detached-input-processed"), window("records-owns-input", True),
        step("capture_records_window", name="records-detached"),
        step("reused_world"),
        step("records_window_focus", detached=False),
        pause("held-records-key-transferred"), window("held-records-key-transferred", True),
        step("records_window_gesture", detached=False),
        pause("primary-input-processed"), window("world-owns-input", True),
        step("reused_world"), click("attach_records"),
        window("reattached", False), observed(SMITH, 69, 815, draft=True),
        click("detach_records"), window("detached-again", True),
        step("close_records_window"),
        window("closed-to-tab", False), observed(SMITH, 69, 815, draft=True),
        click("save"), pause("changes-ready"), observe("staged"),
        click("save_selected"), step("save_outcome", package=LATE), observe("published"),
        click("records_tab"), click("detach_records"), window("detached-after-save", True),
        observed(SMITH, 69, 815, draft=True),
        named("record_input", f"{SMITH}/massGrams"),
        step("record_text", text="817", replace=True), click("record_apply_cell"),
        observed(SMITH, 69, 817),
        click("record_history"), named("record_version", LATE), click("record_fields"),
        pause("copy-source-ready"), click("create_patch"),
        pause("popup-ready"), observe("detached-copy"),
        step("capture_records_window", name="records-detached-copy"),
        step("capture", name="world-with-detached-copy"),
        click("attach_records"), window("copy-reattached", False),
        pause("popup-reattached"), observe("attached-copy"),
        step("capture", name="records-attached-copy"),
    ], extra=["--resolution", "1600x960"], at_pause=settle_popup)

    shown = phases(events, "records_window")
    docked = shown["docked"]
    for phase in shown.values():
        assert phase["world_eye"] == docked["world_eye"], phase
        assert sorted(phase["world_cameras"]) == sorted(docked["world_cameras"]), phase
        assert phase["viewport"] == docked["viewport"], phase
    for name in ("detached", "late-applied", "unfocused-undo-ignored",
                 "undone", "redone", "records-owns-input", "held-records-key-transferred"):
        assert shown[name]["pose"] == docked["pose"], (name, shown[name])
    for name in ("records-owns-input", "held-records-key-transferred", "world-owns-input"):
        assert shown[name]["global_w_pressed"], (name, shown[name])
    assert shown["world-owns-input"]["pose"]["translation"] == docked["pose"]["translation"]
    assert shown["world-owns-input"]["pose"]["rotation"] != docked["pose"]["rotation"]
    assert shown["reattached"]["tab"] == shown["closed-to-tab"]["tab"] == "Records"
    assert shown["detached"]["window"] != shown["detached-again"]["window"]
    records_owner, = [row for row in shown["records-owns-input"]["focus"] if row["focused"]]
    world_owner, = [row for row in shown["world-owns-input"]["focus"] if row["focused"]]
    assert not records_owner["primary"] and world_owner["primary"]
    for name in ("records-detached", "records-detached-copy"):
        with Image.open(proof / f"{name}.png") as image:
            assert image.size == (1180, 760), (name, image.size)

    records = phases(events, "records")
    assert widget_ids(records, "staged", "package_status") == {
        f"{LATE}/Selected for publishing", f"{SMITH}/Apply field input before saving",
    }
    assert widget_ids(records, "published", "package_outcome") == {f"{LATE}/published"}
    for mode in ("detached-copy", "attached-copy"):
        assert widget_ids(records, mode, "copy_source") == {f"Source · {LATE} / {SWORD}"}
    end = fixture.snapshot("selective-save")
    assert end["late"] != start["late"]
    assert all(end[key] == start[key] for key in ("smith", "patch", "profile"))
    lookup(check, fixture, "game-late-only", LATE, 75, 920)
    assert 'field "massGrams" 810' in fixture.export("saved-smith", "Smith")

    dump(check.out / "observations.json", {"windows": shown, "records": records})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, required=True)
    args = parser.parse_args()
    verify(Check(args.output.resolve(), args.binaries.resolve()))


if __name__ == "__main__":
    run_cli(main)
