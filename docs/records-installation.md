# Installing Portal Lab with Records

Build the game host and tools together with the workspace toolchain.

```powershell
cargo build --release --locked -j 2 -p mundus-viewer -p mundus-cook
$source = (Resolve-Path data/portal-lab).Path
$mod = (Resolve-Path data/portal-lab-records-mod).Path
$root = Join-Path (Get-Location) 'local-data/portal-records'
target/release/mundus-cook records-install $root $source $mod
& "$root/Game.exe" --lookup-weapon mundus.base:0x2
& "$root/Game.exe" --editor Data/Mods/Editor
```

The example installation on Windows has the following paths. Raw shard names depend on the cooked content. The installer generates the profile and copies the compiled host and tool.

```text
Game.exe
Tools/mundus-cook.exe
Profiles/Default/Profile.json
Profiles/Default/Viewer.json
Data/Core/Manifest.json
Data/Core/Core.mrec
Data/Core/Schemas/core.kdl
Data/Game/Manifest.json
Data/Game/Game.mrec
Data/Game/Schemas/game.kdl
Data/Game/Assets/active.idx
Data/Game/Assets/catalog.lock
Data/Game/Assets/publish.lock
Data/Game/Assets/47fd0a0c6eed654a40e8d8ffdcd5170ea1b7757432a73ca51b78e0ceda002334.raw
Data/Mods/ExampleWeapons/Manifest.json
Data/Mods/ExampleWeapons/ExampleWeapons.mrec
Cache/Cook/
```

The example mod overrides Core and Game types and publishes no schema of its own. A mod with its own schemas lists KDL files under its `Schemas/` directory. Mod asset mounts use the same VFS index and shard format as the Game asset mount. The names of schema sidecars and `.mrec` files are paths selected by the manifest. The package ID comes from the manifest and must match the embedded package ID.

`Profiles/Default/Profile.json` selects package folders in proposed order. Core and Game are required. The same dependency-adjusted order resolves Records and mounts assets. Each asset mount belongs to the package whose manifest lists it. Later successfully mounted candidates win a VFS resource key. An override may retain a reference to a resource from an earlier package. Record provenance reports the provider of the complete operation, while the VFS resolves the provider of the referenced asset independently.

The executable directory is the default GameRoot, even when the working directory is somewhere else. Use `--game-root C:\path\to\install` to select an installation explicitly and `--profile Name` to select `Profiles/Name/Profile.json`. Its optional config is a GameRoot-relative path. Cache products are derived under `Cache/`. Explicit output paths in installed mode, including captures under `Screenshots/` and receipts under `Logs/`, are resolved inside GameRoot. Tools take a GameRoot argument. Authoring inputs can live under `Projects/<Project>/`. Saves will be owned by the save subsystem when it is implemented.

## Publish and inspect a mod

A package manifest may omit `requires` and `imports` when the `.mrec` supplies dependencies and schema pins. If supplied, these declarations must agree with the binary. The compiler uses explicit KDL imports when supplied. For references in its schemas and record operations it can also pin the exact descriptors from the selected installed dependencies. The source package declares the release of each package it uses. Tools accept paths inside GameRoot. Compile against the `Default` profile, keeping a new package disabled in the profile until its first build succeeds. Insert the package folder into the profile to enable it.

```powershell
& "$root/Tools/mundus-cook.exe" records-compile $root Data/Mods/Example Projects/Example/Package.kdl
& "$root/Tools/mundus-cook.exe" records-inspect $root Data/Mods/Example
& "$root/Tools/mundus-cook.exe" records-verify $root Data/Mods/Example
& "$root/Tools/mundus-cook.exe" records-schemas $root Data/Mods/Example Projects/Example/CompiledSchemas.kdl
& "$root/Tools/mundus-cook.exe" records-export $root Data/Mods/Example Projects/Example/Exported.kdl
```

Keep comments and formatting in the author's source files. Export reconstructs schema and operation semantics from compiled descriptors and values, including optional fields, component bodies and qualified references. Runtime uses the compiled descriptors only. Compile, verification and inspection diagnose bad dependency and schema constraints. Compile validates the candidate package in the installed profile before replacing its `.mrec` in a single-file publication.

The same Game host opens a packed Records workspace with the normal scene streamer. To follow an admitted mesh to its Material, enter its placement ID in the Records panel. Save publishes `Data/Mods/Editor/Records.mrec` under the identity `mundus.editor`. The workspace can edit an external record by writing a full override into this package. To use the result in Game, add its folder to the profile. When the writable package is already selected, Editor preserves its profile position, its asset mounts and the precedence of later overrides. Otherwise the workspace adds the writable layer for that editing session.

Open the separate authored-world workflow to edit placement, pose or terrain data and save the world layer. An optional authoring world layer can be supplied separately when rebuilding cooked assets.

```powershell
& "$root/Tools/mundus-cook.exe" records-cook $root $source
& "$root/Tools/mundus-cook.exe" records-import-v1 $root C:\old\package.json Projects/Example/Imported.kdl
```

The importer converts old prototype source JSON to KDL and rejects invalid identities through the current key parser. Pair migrated source with a KDL schema and manifest, then compile it. Cooked caches are regenerated from effective definitions and assets.
