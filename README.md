# Mundus Engine

Mundus is a Rust and Bevy engine for streaming and editing large, moddable worlds. The cooker, viewer and editor use the same world records and virtual filesystem. The included Portal Lab has two connected spaces and runs from a fresh checkout. [Long-term requirements](docs/requirements.md) · [Current implementation and limits](docs/STATE.md)

## Build and run

Use the Rust version in [rust-toolchain.toml](rust-toolchain.toml). Run from the workspace root. On x64 Windows, Cargo uses the bundled LLVM linker alongside the MSVC libraries and Windows SDK. Interactive rendering requires a working wgpu adapter. [Cargo configuration](.cargo/config.toml)

```powershell
cargo build --locked --workspace
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked -p mundus-viewer -- --config config/viewer.json --pack local-data/portal-lab
```

To edit, open the authored source and give the editor a writable overlay. Right-drag to look, WASD to move, Q/E for height, Shift to sprint and O to toggle the portal. Alt-click selects a placement. After saving, include the overlay in the next cook.

```powershell
cargo run --locked -p mundus-viewer -- --loose data/portal-lab --editor local-data/portal-lab-edits
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab local-data/portal-lab-edits
```

Portal Lab also publishes a shared Material and a game-owned WeaponDefinition. Open the **Records** panel in the Editor to inspect their fields, follow a reference or save a full override. In Game, F10 opens the definition card. To mount the example mod over a cooked world and print the weapon lookup before the first room request, run:

```powershell
cargo run --locked -p mundus-cook -- records-pack data/portal-lab-records-mod local-data/records-mod
cargo run --locked -p mundus-viewer -- --config config/viewer.json --pack local-data/portal-lab --records-overlay local-data/records-mod --lookup-weapon mundus.base:0x2
```

## Find your subsystem

| Start here | What it covers |
| --- | --- |
| [Crates](crates/README.md) · [Architecture](docs/architecture.md) | VFS, world records, cooking, streaming, rendering and editing. Each crate links to its source map. |
| [Data](data/README.md) · [Viewer configuration](config/README.md) | Authored fixtures, policy mounts, launch presets and optional features. |
| [Residency](docs/residency.md) · [Lighting and shadows](docs/lighting/README.md) | Allocation owners, publication rules, renderer contracts and limitations. |
| [Benchmarks](docs/benchmarks.md) · [Performance](docs/performance.md) · [Tools](tools/README.md) | Workloads, comparable measurements and validators. |
| [Local references](docs/references/INDEX.md) · [Dependency forks](vendor/README.md) | Research, reference checkouts, patch contracts and attribution. |
| [Engineering instructions](AGENTS.md) | Repository-wide engineering conventions. |

## Verify

Choose checks for the affected crates and tools. The commands below cover the workspace. For full-world acceptance, use the [milestone targets and workloads](docs/requirements.md#world-milestone-acceptance).

```powershell
cargo fmt -p mundus-vfs -p mundus-records -p mundus-world -p mundus-game -p mundus-cook -p mundus-viewer -- --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets
python -B -m unittest discover -s tools
```

Use fresh output directories for captures and benchmark runs. Local packs, proprietary inputs, SDKs and captures stay outside version control.
