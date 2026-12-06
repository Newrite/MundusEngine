"""Build a fresh Portal Lab and exercise the installed Editor's Records commands."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import subprocess
import time

from gpu_capture import run_gpu

CHECKOUT = Path(__file__).resolve().parents[1]
SWORD = "mundus.base:0x2"
OBJECT = "mundus.base:0x10"
SMITH = "proof.smith"
LATE = "proof.late"
PATCH = "proof.patch"


def save_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def step(action, **arguments):
    return {"action": action, **arguments}


def select(key):
    return step("select", key=key)


def compare(key=SWORD):
    return step("compare", key=key)


def cell(package, field, key=SWORD):
    return step("cell", package=package, field=field, key=key)


def value(value):
    return step("cell_value", value=value)


def observed(package, damage, mass, draft=False):
    return step(
        "inspector", key=SWORD, provider=package,
        fields={"damage": damage, "massGrams": mass}, draft=draft,
    )


def save(*packages):
    return [
        step("click_widget", widget="records_tab"),
        step("click_widget", widget="save"),
        step("choose_save", packages=packages),
        step("click_widget", widget="save_selected"),
    ]


def copy(kind, package, **arguments):
    return [
        step("click_widget", widget="records_tab"),
        step("click_widget", widget=kind),
        step("copy", package=package, **arguments),
    ]


def successful(package):
    return step("save_outcome", package=package)


def weapon(key, damage, mass, editor_id):
    return f"""
    put "{key}" "mundus.game.weapon-definition" version=1 editor-id="{editor_id}" {{
        field "visualBase" "{OBJECT}"
        field "damage" {damage}
        field "massGrams" {mass}
    }}
"""


class Verification:
    def __init__(self, output, binaries, reuse_install):
        self.output = output
        self.root = output / "PortalLab"
        self.game = self.root / "Game.exe"
        self.cook = self.root / "Tools/mundus-cook.exe"
        self.profile = self.root / "Profiles/Default/Profile.json"
        self.smith = self.root / "Data/Mods/Smith/Definitions/Smith.mrec"
        self.late = self.root / "Data/Mods/Late/Definitions/Late.mrec"
        self.patch = self.root / "Data/Mods/Patch/Records.mrec"
        self.checkpoints = {}
        if reuse_install:
            assert self.root.is_dir(), self.root
        else:
            self.output.mkdir(parents=True)
            self.run("install", binaries / "mundus-cook.exe", "records-install", self.root,
                     CHECKOUT / "data/portal-lab")
            self.fixture("Smith", SMITH, 69, 810, self.smith, 1)
            self.fixture("Late", LATE, 73, 920, self.late, 3)
            profile = json.loads(self.profile.read_bytes())
            profile["packages"] += ["Data/Mods/Smith", "Data/Mods/Late"]
            save_json(self.profile, profile)

    def fixture(self, name, package, damage, mass, mrec, release):
        folder = self.root / "Data/Mods" / name
        mrec.parent.mkdir(parents=True)
        save_json(folder / "Manifest.json", {
            "version": 2, "id": package, "release": release,
            "records": mrec.relative_to(folder).as_posix(),
        })
        source = self.root / "Projects" / "RecordsEditing" / f"{name}.kdl"
        source.parent.mkdir(parents=True, exist_ok=True)
        own = weapon(f"{package}:0x1", damage + 1, mass + 1, f"{name}Neighbor")
        override = weapon(SWORD, damage, mass, f"{name}Sword")
        source.write_text(f"""package "{package}" version=1 release={release} next="0x2" {{
    requires "mundus.base" 1
    requires "mundus.core" 1
{override}{own}
}}
""", encoding="utf-8")
        self.run(f"compile-{name}", self.cook, "records-compile", self.root,
                 folder.relative_to(self.root), source.relative_to(self.root))

    def run(self, name, *args):
        path = self.output / f"{name}.log"
        if Path(args[0]) == self.game:
            run_gpu([arg for arg in args if arg != "--headless"], path, cwd=self.root)
        else:
            with path.open("wb") as log:
                completed = subprocess.run(args, cwd=self.root if self.root.exists() else CHECKOUT,
                                           stdout=log, stderr=subprocess.STDOUT, timeout=180, check=False)
            if completed.returncode:
                raise RuntimeError(f"{name} returned {completed.returncode}: {path}")
        return path.read_text(encoding="utf-8", errors="replace")

    @staticmethod
    def digest(path):
        return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None

    def snapshot(self, name):
        hashes = {key: self.digest(path) for key, path in (
            ("smith", self.smith), ("late", self.late), ("patch", self.patch), ("profile", self.profile),
        )}
        self.checkpoints[name] = hashes
        save_json(self.output / "hashes.json", self.checkpoints)
        return hashes

    def lookup(self, name, package, damage, mass, key=SWORD, **expected):
        output = self.run(name, self.game, "--headless", "--lookup-weapon", key,
                          "--capture-spawn", f"Screenshots/{name}.png")
        receipt = next(json.loads(line.removeprefix("RECORDS_RECEIPT ")) for line in output.splitlines()
                       if line.startswith("RECORDS_RECEIPT "))
        assert receipt["provider"] == package, receipt
        assert (receipt["result"]["damage"], receipt["result"]["mass_grams"]) == (damage, mass), receipt
        assert all(receipt["result"].get(field) == value for field, value in expected.items()), receipt

    def export(self, name, folder):
        relative = f"Projects/RecordsEditing/{name}.kdl"
        self.run(name, self.cook, "records-export", self.root, f"Data/Mods/{folder}", relative)
        return (self.root / relative).read_text(encoding="utf-8")

    def editor(self, name, steps, pauses=None):
        # The pointer follows actual widget bounds. Allow the newly opened
        # window and asynchronous record selection to complete their layout.
        callbacks = dict(pauses or ())
        expanded = []
        for i, current in enumerate(steps):
            if current["action"] == "click_widget":
                settle = f"widget-{i}-ready"
                expanded.append(step("pause", name=settle))
                callbacks[settle] = lambda: time.sleep(0.24)
            expanded.append(current)
        waits = [(current["name"], callbacks[current["name"]])
                 for current in expanded if current["action"] == "pause"]
        folder = self.root / "Screenshots" / name
        save_json(folder / "steps.json", expanded)
        flags = [self.game, "--editor-browse", "--headless", "--resolution", "1440x880",
                 "--editor-mod-proof",
                 folder.relative_to(self.root)]
        if not waits:
            self.run(name, *flags)
            return
        with ThreadPoolExecutor(max_workers=1) as executor:
            run = executor.submit(self.run, name, *flags)
            for pause, callback in waits:
                deadline = time.monotonic() + 100
                while not (folder / f"{pause}.ready").exists():
                    if run.done():
                        run.result()
                        raise RuntimeError(f"{name} completed before {pause}")
                    if time.monotonic() > deadline:
                        raise RuntimeError(f"{name} did not reach {pause}")
                    time.sleep(0.1)
                callback()
                (folder / f"{pause}.resume").touch()
            run.result()

    def verify(self):
        before = self.snapshot("before")
        order = ["mundus.core", "mundus.base", SMITH, LATE]
        self.lookup("lookup-before", LATE, 73, 920)

        def after_late():
            actual = self.snapshot("late-only")
            assert actual["smith"] == before["smith"] and actual["profile"] == before["profile"]
            assert actual["late"] != before["late"]
            self.lookup("lookup-late-only", LATE, 75, 920)

        self.editor("selective-save", [
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            step("target", id=SMITH, enabled=True, order=order),
            select(SWORD), compare(), step("remember_world"),
            cell(LATE, "damage"), value(75), step("capture", name="late-cell-with-active-smith"),
            step("apply_cell"),
            step("set_field", key=SWORD, field="massGrams", value=815),
            select(OBJECT), compare(OBJECT), select(SWORD), compare(),
            observed(SMITH, 69, 815, draft=True), step("apply_draft"),
            observed(SMITH, 69, 815), step("reused_world"),
            step("click_widget", widget="save"), step("choose_save", packages=[LATE]),
            step("pause", name="save-visible"), step("capture", name="save-only-late"),
            step("click_widget", widget="save_selected"), successful(LATE),
            observed(SMITH, 69, 815), step("pause", name="late-only"),
            *save(SMITH), successful(SMITH),
            step("target", id=SMITH, enabled=True, order=order),
        ], [("save-visible", lambda: time.sleep(0.35)), ("late-only", after_late)])
        both = self.snapshot("both-saved")
        assert both["smith"] != before["smith"] and both["late"] == self.checkpoints["late-only"]["late"]
        assert both["profile"] == before["profile"]
        assert 'field "massGrams" 815' in self.export("smith-after-selective-save", "Smith")
        assert 'field "damage" 75' in self.export("late-after-selective-save", "Late")

        self.editor("copy-patch", [
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            select(SWORD), compare(), observed(SMITH, 69, 815),
            cell(LATE, "damage"),
            *copy("copy_field", SMITH), observed(SMITH, 75, 815),
            *save(SMITH), successful(SMITH), step("pause", name="field-only"),
            step("view_version", provider=SMITH),
            *copy("copy_override", PATCH, folder="Patch"),
            step("effective_weapon", key=SWORD, provider=PATCH, damage=75, mass_grams=815),
            compare(), step("view_version", provider=SMITH),
            *copy("copy_new", PATCH),
            step("effective_weapon", key=f"{PATCH}:0x1", provider=PATCH, damage=75, mass_grams=815),
            *save(PATCH), successful(PATCH),
            step("target", id=SMITH, enabled=True, order=order + [PATCH]),
            step("open_picker"), step("existing", folder="Data/Mods/Patch"),
            step("target", id=PATCH, enabled=False, order=order + [PATCH]),
        ], [("field-only", lambda: self.snapshot("smith-field-copy"))])
        patch_saved = self.snapshot("patch-saved-disabled")
        assert patch_saved["profile"] == before["profile"] and patch_saved["late"] == both["late"]
        assert patch_saved["smith"] == self.checkpoints["smith-field-copy"]["smith"]
        self.lookup("lookup-patch-disabled", LATE, 75, 920)
        patch_text = self.export("patch-before-enabling", "Patch")
        assert f'put "{SWORD}"' in patch_text and f'put "{PATCH}:0x1"' in patch_text
        assert 'next="0x2"' in patch_text and f'requires "{SMITH}"' not in patch_text

        plan = "Screenshots/enable-patch.json"
        save_json(self.root / plan, [
            step("select", name="Default"), step("enable", folder="Data/Mods/Patch"),
            step("save"), {"finish": True},
        ])
        self.run("enable-patch", self.game, "--editor-browse", "--headless", "--editor-profile-proof", plan)
        profile = json.loads(self.profile.read_bytes())
        assert profile["packages"][-3:] == ["Data/Mods/Smith", "Data/Mods/Late", "Data/Mods/Patch"]
        self.lookup("lookup-patch-enabled", PATCH, 75, 815)
        self.lookup("lookup-copy-enabled", PATCH, 75, 815, key=f"{PATCH}:0x1")
        self.editor("reopen", [
            select(SWORD), compare(), step("view_version", provider=SMITH),
            step("versions", key=SWORD, viewed=SMITH, columns=[
                {"provider": "mundus.base", "fields": {"damage": 10, "massGrams": 800}},
                {"provider": SMITH, "fields": {"damage": 75, "massGrams": 815}},
                {"provider": LATE, "fields": {"damage": 75, "massGrams": 920}},
                {"provider": PATCH, "fields": {"damage": 75, "massGrams": 815}, "effective": True},
            ]),
            select(f"{PATCH}:0x1"), compare(f"{PATCH}:0x1"),
            step("effective_weapon", key=f"{PATCH}:0x1", provider=PATCH, damage=75, mass_grams=815),
        ])
        assert f'put "{SMITH}:0x1"' in self.export("smith-with-neighbor", "Smith")
        assert f'put "{LATE}:0x1"' in self.export("late-with-neighbor", "Late")

        self.editor("validation-retry", [
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            select(SWORD), compare(), cell(LATE, "damage"), value(70000),
            step("apply_cell"), step("status", contains="damage"),
            step("versions", key=SWORD, viewed=LATE, columns=[
                {"provider": "mundus.base"}, {"provider": SMITH},
                {"provider": LATE, "fields": {"damage": 75}}, {"provider": PATCH},
            ]),
            value(76), step("apply_cell"),
            select(OBJECT), compare(OBJECT), step("view_version", provider="mundus.base"),
            *copy("copy_new", SMITH),
            select(f"{PATCH}:0x1"), compare(f"{PATCH}:0x1"),
            cell(PATCH, "visualBase", f"{PATCH}:0x1"), value(f"{SMITH}:0x2"), step("apply_cell"),
            *save(LATE, PATCH), successful(LATE),
            step("save_outcome", package=PATCH, error=f"{SMITH}:0x2"),
            step("pause", name="partial"), *save(SMITH, PATCH), successful(SMITH), successful(PATCH),
        ], [("partial", lambda: self.lookup("lookup-partial", PATCH, 75, 815, key=f"{PATCH}:0x1",
                                            visual_base=OBJECT))])
        self.lookup("lookup-after-retry", PATCH, 75, 815, key=f"{PATCH}:0x1", visual_base=f"{SMITH}:0x2")
        final_patch = self.export("patch-final", "Patch")
        assert f'requires "{SMITH}"' in final_patch and 'next="0x2"' in final_patch
        assert f'put "{SWORD}"' in final_patch and f'put "{PATCH}:0x1"' in final_patch
        assert 'next="0x3"' in self.export("smith-with-own-definition", "Smith")

        before_switches = self.snapshot("before-switches")
        self.editor("draft-switch-undo-redo", [
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            select(SWORD), compare(), step("set_field", key=SWORD, field="massGrams", value=817),
            step("open_picker"), step("existing", folder="Data/Mods/Late"), step("keep"),
            step("target", id=LATE, enabled=True),
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            observed(SMITH, 75, 817, draft=True), compare(),
            cell(SMITH, "damage"), value(77), step("apply_cell"),
            observed(SMITH, 77, 817), step("undo"), observed(SMITH, 75, 815),
            step("redo"), observed(SMITH, 77, 817),
            step("set_field", key=SWORD, field="massGrams", value=818),
            step("undo"), observed(SMITH, 75, 818, draft=True),
            step("apply_draft"), observed(SMITH, 75, 818),
            compare(), cell(LATE, "damage"), value(81), step("apply_cell"),
            cell(LATE, "massGrams"), value(923), step("undo"), step("apply_cell"),
            step("versions", key=SWORD, viewed=LATE, columns=[
                {"provider": "mundus.base"},
                {"provider": SMITH, "fields": {"damage": 75, "massGrams": 818}},
                {"provider": LATE, "fields": {"damage": 76, "massGrams": 923}},
                {"provider": PATCH},
            ]),
        ])
        assert self.snapshot("after-switches") == before_switches

        external_bytes = self.late.read_bytes()
        external = {}

        def change_external():
            source_path = self.root / "Projects/RecordsEditing/ExternalLate.kdl"
            text = self.export("late-before-external", "Late")
            source_path.write_text(text.replace('field "damage" 76', 'field "damage" 79', 1), encoding="utf-8")
            self.run("external-writer", self.cook, "records-compile", self.root, "Data/Mods/Late",
                     source_path.relative_to(self.root))
            assert self.late.read_bytes() != external_bytes
            external.update(self.snapshot("external-writer"))

        self.editor("external-predecessor", [
            step("open_picker"), step("existing", folder="Data/Mods/Smith"),
            select(SWORD), compare(), cell(LATE, "damage"), value(80), step("apply_cell"),
            step("apply", key=SWORD, field="massGrams", value=819),
            step("pause", name="external"), *save(SMITH, LATE),
            step("save_outcome", package=SMITH, error="change"),
            step("save_outcome", package=LATE, error="change"),
            observed(SMITH, 75, 819),
            step("view_version", provider=LATE),
            step("versions", key=SWORD, viewed=LATE, columns=[
                {"provider": "mundus.base"},
                {"provider": SMITH, "fields": {"massGrams": 819}},
                {"provider": LATE, "fields": {"damage": 80}},
                {"provider": PATCH},
            ]),
        ], [("external", change_external)])
        assert self.snapshot("external-protected") == external
        self.lookup("lookup-external-protected", PATCH, 75, 815)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--setup-only", action="store_true")
    parser.add_argument("--reuse-fresh-installation", action="store_true")
    args = parser.parse_args()
    verifier = Verification(args.output.resolve(), args.binaries.resolve(), args.reuse_fresh_installation)
    if not args.setup_only:
        verifier.verify()


if __name__ == "__main__":
    main()
