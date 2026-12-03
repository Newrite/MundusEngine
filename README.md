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

Portal Lab binds its sculpture, obelisk and courtyard floor to Core ObjectDefinition records. Their mesh or primitive geometry and Material links are compiled into MREC. The game-owned WeaponDefinition references the sculpture by the same numeric key. The installed profile selects `Data/Core`, `Data/Game` and enabled packages under `Data/Mods`, relative to the game executable. Game and the Records Editor read the compiled MREC packages. Mods can publish their own KDL schemas and use components exported by other packages. F10 opens the weapon card. [Installation and profiles](docs/records-installation.md) · [Cross-package authoring example](docs/records-authoring.md#cross-package-example) · [Records API](crates/mundus-records/src/resident.md)

```powershell
cargo build --release --locked -j 2 -p mundus-cook -p mundus-viewer
$gameRoot = Join-Path (Get-Location) 'local-data/portal-records'
target/release/mundus-cook records-install $gameRoot data/portal-lab data/portal-lab-records-mod
& "$gameRoot/Game.exe" --lookup-weapon mundus.base:0x2
& "$gameRoot/Game.exe" --editor Data/Mods/Editor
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
