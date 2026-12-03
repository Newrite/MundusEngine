#!/usr/bin/env python3
"""Verify post-build schema extension, packed-only Game, and Editor publication."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time


ROOT = Path(__file__).resolve().parents[1]
PACKAGES = (
    ("ModA", "example.extension"),
    ("ModB", "example.loadout"),
    ("Overlay", "example.overlay"),
)
LOOKUP = "example.loadout:0x1"
COMPONENT = "/$components/example.extension.gate/threshold"
REMOVED = "/$components/example.extension.note"


def dump(path, public):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(public, indent=2) + "\n", encoding="utf-8")


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


class Proof:
    def __init__(self, output):
        self.output = output
        self.cwd = output / "ForeignCwd"
        self.root = output / "Installation"
        self.cwd.mkdir()

    def run(self, label, args, window=False, expect_failure=False):
        args = [str(arg) for arg in args]
        log = self.output / f"{label}.log"
        start = time.monotonic()
        focus = []
        with log.open("wb") as stream:
            env = dict(os.environ)
            if window:
                from capture_editor_picking import Desktop

                desktop = Desktop()
                env.update(WGPU_BACKEND="vulkan", RUST_LOG="info,wgpu_core=warn,wgpu_hal=error",
                           NO_COLOR="1")
            process = subprocess.Popen(args, cwd=self.cwd, env=env, stdout=stream,
                                       stderr=subprocess.STDOUT)
            try:
                if window:
                    pinned = False
                    while process.poll() is None and time.monotonic() - start < 180:
                        handle = desktop.primary(process.pid)
                        if handle is not None:
                            if not pinned:
                                desktop.place_on_primary(handle)
                                pinned = True
                            if desktop.user.GetForegroundWindow() != handle:
                                desktop.focus(handle)
                            focus.append([round(time.monotonic() - start, 3),
                                          desktop.user.GetForegroundWindow() == handle])
                        time.sleep(0.2)
                process.wait(timeout=max(1, 180 - (time.monotonic() - start)))
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                dump(self.output / f"{label}.json", {
                    "argv": args,
                    "cwd": str(self.cwd),
                    "exit": process.returncode,
                    "seconds": time.monotonic() - start,
                    "binary_sha256": sha256(Path(args[0])),
                    "focus": focus,
                })
        if (process.returncode != 0) != expect_failure:
            raise RuntimeError(f"{label} exited with {process.returncode}; see {log}")
        return log.read_text(encoding="utf-8")

    def check(self, binaries, prepare_only):
        extension = ".exe" if os.name == "nt" else ""
        tool = binaries / f"mundus-cook{extension}"
        host = binaries / f"mundus-viewer{extension}"
        game = self.root / f"Game{extension}"
        installed_tool = self.root / f"Tools/mundus-cook{extension}"
        hashes = {"Game and Editor host": sha256(host), "Tools": sha256(tool)}
        dump(self.output / "before-external-authoring.json", hashes)

        self.run("install", [tool, "records-install", self.root, ROOT / "data/portal-lab"])
        assert sha256(game) == hashes["Game and Editor host"]
        assert sha256(installed_tool) == hashes["Tools"]
        profile_path = self.root / "Profiles/Default/Profile.json"
        profile = read(profile_path)
        for folder, identity in PACKAGES:
            relative = Path("Data/Mods") / folder
            package = self.root / relative
            source = self.root / "Projects/Extensions" / f"{folder}.kdl"
            source.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(ROOT / "data/records-extensions" / folder, package,
                            ignore=shutil.ignore_patterns("package.kdl"))
            shutil.copyfile(ROOT / "data/records-extensions" / folder / "package.kdl", source)
            if folder == "ModB":
                # First compile using dependency inference. Then compile the shipped explicit pins.
                explicit = read(package / "Manifest.json")
                dump(package / "Manifest.json", dict(explicit, schemas=[]))
            self.run(f"compile-{folder}", [
                installed_tool, "records-compile", self.root, relative, source,
            ])
            profile["packages"].append(relative.as_posix())
            dump(profile_path, profile)
            output = self.run(f"inspect-{folder}", [
                installed_tool, "records-inspect", self.root, relative,
            ])
            assert identity in output
            self.run(f"verify-{folder}", [installed_tool, "records-verify", self.root, relative])
            if folder == "ModB":
                packed = package / "Records.mrec"
                implicit = sha256(packed)
                pins = package / "Schemas/imports.kdl"
                supplied = pins.read_text(encoding="utf-8")
                self.run("export-ModB-schema-imports", [
                    installed_tool, "records-schemas", self.root, relative, pins,
                ])
                assert pins.read_text(encoding="utf-8") == supplied
                dump(package / "Manifest.json", explicit)
                self.run("compile-ModB-with-exact-imports", [
                    installed_tool, "records-compile", self.root, relative, source,
                ])
                assert sha256(packed) == implicit
                self.run("verify-ModB-with-exact-imports", [
                    installed_tool, "records-verify", self.root, relative,
                ])
                previous = pins.read_text(encoding="utf-8")
                damaged, count = re.subn(r'fingerprint="[0-9a-f]{64}"',
                                         'fingerprint="' + "0" * 64 + '"', previous, count=1)
                assert count == 1
                try:
                    pins.write_text(damaged, encoding="utf-8")
                    diagnosis = self.run("reject-ModB-import-change", [
                        installed_tool, "records-compile", self.root, relative, source,
                    ], expect_failure=True)
                    assert "fingerprint" in diagnosis and sha256(packed) == implicit
                finally:
                    pins.write_text(previous, encoding="utf-8")
        self.run("independent-reader", [
            sys.executable, "-B", ROOT / "tools/read_mrec.py", "--check-extension-fixture",
            *(self.root / "Data/Mods" / folder / "Records.mrec" for folder, _ in PACKAGES),
        ])
        dump(self.output / "installed-files.json", [
            {"path": str(path.relative_to(self.root)), "bytes": path.stat().st_size}
            for path in sorted(self.root.rglob("*")) if path.is_file()
        ])
        assert 'component "example.extension.note"' in (
            self.output / "inspect-ModB.log").read_text(encoding="utf-8")
        overlay = (self.output / "inspect-Overlay.log").read_text(encoding="utf-8")
        assert 'component "example.extension.note"' not in overlay and LOOKUP in overlay
        if prepare_only:
            return

        # Sidecars and authoring are entirely outside the installation during runtime.
        shutil.move(self.root / "Projects", self.output / "Detached-Projects")
        for sidecars in sorted(self.root.glob("Data/**/Schemas")):
            detached = self.output / "Detached-Schemas" / sidecars.relative_to(self.root)
            detached.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(sidecars, detached)
        assert not list((self.root / "Data").rglob("*.kdl"))
        capture = self.root / "Screenshots/packed.png"
        capture.parent.mkdir(parents=True, exist_ok=True)
        launch = self.run("packed-game", [game, "--capture-spawn", capture, "--lookup-weapon",
                                          "mundus.base:0x2"], window=True)
        assert capture.stat().st_size > 0 and "mundus.base:0x2" in launch

        edit = [{
            "key": LOOKUP, "field": COMPONENT, "before": 40, "value": 55,
        }]
        observations = {
            "space": "courtyard", "placement": "sculpture-west",
            "material": "mundus.base:0x1", "edits": edit,
            "observe_bases": ["sculpture", "obelisk"],
            "absent": [{"key": LOOKUP, "pointer": REMOVED}],
        }
        workspace = "Data/Mods/Editor"
        preview = self.root / "Screenshots/edit"
        reopen = self.root / "Screenshots/reopen"
        for directory in (preview, reopen):
            dump(directory / "recipe.json", {**observations, "reopen": directory == reopen})
            self.run(directory.name, [game, "--editor", workspace, "--records-editor-proof",
                                      directory], window=True)
        first = read(preview / "proof.json")
        second = read(reopen / "proof.json")
        assert first["error"] is None and second["error"] is None
        assert [(row["value"], row["provider"]) for row in first["records"]] == [
            (40, "example.overlay"), (55, "mundus.editor"),
            (40, "example.overlay"), (55, "mundus.editor"),
        ]
        assert [(row["value"], row["provider"]) for row in second["records"]] == [
            (55, "mundus.editor"),
        ]
        saved = self.run("inspect-editor", [installed_tool, "records-inspect", self.root, workspace])
        assert 'field "threshold" 55' in saved and LOOKUP in saved
        assert 'component "example.extension.note"' not in saved
        # A scalar edit materializes the complete record from the resident views.
        # Check that unrelated nested values and typed cross-package links survive it.
        assert 'field "shared" "example.extension:0x1"' in saved
        assert 'field "target" "example.extension:0x1"' in saved
        assert 'list "steps"' in saved and 'field "kind" "unlock"' in saved
        assert 'field "enabled" #false' in saved and 'field "enabled" #true' not in saved
        assert sha256(game) == hashes["Game and Editor host"]
        assert sha256(installed_tool) == hashes["Tools"]
        dump(self.output / "result.json", {
            "packed_only": True, "game_and_editor_sha256": sha256(game),
            "tools_sha256": sha256(installed_tool), "key": LOOKUP, "field": COMPONENT,
            "base_winner": "example.overlay", "saved_winner": "mundus.editor",
            "optional_component_inherited": False,
        })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--prepare-only", action="store_true", help="Compile and verify without launching GPU windows")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    Proof(output).check(args.binaries.resolve(), args.prepare_only)


if __name__ == "__main__":
    main()
