# Installing Portal Lab with Records

Build the game host and tools together with the workspace toolchain.

```powershell
cargo build --release --locked -j 2 -p mundus-viewer -p mundus-cook
$source = (Resolve-Path data/portal-lab).Path
$mod = (Resolve-Path data/portal-lab-records-mod).Path
$root = Join-Path (Get-Location) 'local-data/portal-records'
target/release/mundus-cook records-install $root $source $mod
& "$root/Game.exe" --lookup-weapon mundus.base:0x2
& "$root/Game.exe" --editor-browse
& "$root/Game.exe" --editor Data/Mods/Editor
```

The installer generates the profile and copies the compiled host and tool. The example uses these paths relative to GameRoot. Raw shard names depend on the cooked content.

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
Data/Game/Assets/<content-hash>.raw
Data/Mods/ExampleWeapons/Manifest.json
Data/Mods/ExampleWeapons/ExampleWeapons.mrec
Cache/Cook/
```

The example mod overrides Core and Game types. Mods that export their own types list their KDL descriptors under `Schemas/` in their package manifest. Game and the installed Editor read the accepted descriptors from MREC and can open the same profile without the KDL sidecars or authoring projects. Manifest v2 accepts both loose asset directories and indexed packs. GameRoot caches immutable snapshots of installed loose mounts so the selected content stays consistent while the world is running. A records package names its MREC, optional schema sidecars and asset mounts using package-relative paths. Its ID must match the embedded package ID. An asset-only mod omits the `records` field and declares its asset mounts. It can replace a registered GLB or PNG by placing a file at its public path.

`Profiles/Default/Profile.json` version 2 selects the World by its stable key in `world` and lists `Data/Core`, `Data/Game` and enabled mod folders in `packages`. Portal Lab uses `"world": "mundus.base:0xa0"`. The same dependency-adjusted order resolves Records and mounts each package's assets. For a live Model or Image, the winning Put supplies its source in that package's asset mounts. A later package may replace it at the registered public path. Missing or invalid winning sources fail profile preparation. A file cannot restore a removed definition. Unbound relative GLB images resolve inside the actual model provider's mount.

The executable directory is the default GameRoot, even when the working directory is somewhere else. Use `--game-root C:\path\to\install` to select an installation explicitly and `--profile Name` to select `Profiles/Name/Profile.json`. Its optional config is a GameRoot-relative path. Cache products are derived under `Cache/`. Explicit output paths in installed mode, including captures under `Screenshots/` and receipts under `Logs/`, are resolved inside GameRoot. Tools take a GameRoot argument. Authoring inputs can live under `Projects/<Project>/`. Saves will be owned by the save subsystem when it is implemented.

## Choose packages in the installed Editor

Launch `Game.exe --editor-browse` to choose a profile before opening its World. The list includes Core, Game, installed mods, and asset-only packages. Check packages to enable them and use **Up** and **Down** to set their requested priority. Core and Game stay enabled. The effective order reflects package dependencies and ordering constraints, with higher-priority packages shown later.

**Open session** uses the draft for this Editor session. **Save profile** publishes the package selection and order in the chosen `Profiles/<name>/Profile.json` while keeping the profile's World, config, and version. Package paths use `/` separators. If the file changed on disk, **Reload from disk** takes a new baseline. **Cancel changes** restores the last accepted profile in the selector. Browsing and opening a session need no writable mod directory.

`Game.exe` uses the saved profile. `--editor-browse --profile Name` and `--editor-browse --headless` open the specified or default saved profile directly. Scripts that already use `--editor Data/Mods/<name>` can still go directly to their writable package.

The world opens in read-only mode. **Choose active mod** in the top bar selects an installed package under `Data/Mods` or creates one with a new folder and PackageId. Applying a field edit or terrain brush opens the same picker if the world is read-only. Cancel returns to the selected record or Space. A package already in the Editor draft keeps its position. The Editor appends a package missing from the draft while it is active and resolves the resulting order normally. The bar shows the active mod's effective position and whether the named Game profile enables it. A switch carries the selected record and camera into the newly prepared world. The picker can carry Records drafts through a switch. Terrain changes retain their own save and discard controls.

Use **Changes** or **Review & save packages** in Records to see what the selected packages will publish to their declared MREC paths. For an asset-only or Terrain package, the panel shows the path before the first Records publication. **Save terrain** publishes the active package's terrain section. Use **Save profile** in the profile browser to enable packages for Game or change their priority. If the order has unsaved changes when you switch profiles or reload the browser, choose **Keep editing**, **Save profile and continue**, or **Discard and continue**. **Reload active mod from disk** refreshes that package and carries the current Editor session order. The Editor checks the opened session and the package's original file receipts before publishing. If a save of Records and its manifest was interrupted, package loading completes a matching publication or reports a conflict if another writer changed either file. [Records Editor commands](../crates/mundus-viewer/src/editor/records/README.md)

## Publish and inspect a mod

A package manifest may omit `requires` and `imports` when the `.mrec` supplies dependencies and schema pins. If supplied, these declarations must agree with the binary. The compiler uses explicit KDL imports when supplied. For references in its schemas and record operations it can also pin the exact descriptors from the selected installed dependencies. The source package declares the release of each package it uses. Tools accept paths inside GameRoot. Compile against the `Default` profile, keeping a new package disabled in the profile until its first build succeeds. Insert the package folder into the profile to enable it.

```powershell
& "$root/Tools/mundus-cook.exe" records-compile $root Data/Mods/Example Projects/Example/Package.kdl
& "$root/Tools/mundus-cook.exe" records-inspect $root Data/Mods/Example
& "$root/Tools/mundus-cook.exe" records-verify $root Data/Mods/Example
& "$root/Tools/mundus-cook.exe" records-schemas $root Data/Mods/Example Projects/Example/CompiledSchemas.kdl
& "$root/Tools/mundus-cook.exe" records-export $root Data/Mods/Example Projects/Example/Exported.kdl
& "$root/Game.exe" --lookup-resource example.mod:0x1
```

Resource lookup prints the selected Record and file providers, authored path and prepared payload for supported Model and Image definitions. It runs before the world opens.

Keep comments and formatting in the author's source files. `records-verify` compares the manifest's KDL sidecars and inferred or explicit imports with the packed descriptors. `records-inspect` and `records-export` read the packed data using the compiled dependencies from the `Default` profile. `records-schemas` exports the compiled descriptors and import pins. Export preserves authored field presence, component bodies and qualified references. Compile validates the candidate package in the installed profile before replacing its `.mrec` in a single-file publication.

To inspect an admitted mesh's Material, enter its ID in the Records panel's **Visible placement ID** field. In the authored-world Editor, Alt-click a placement and use **Inspect selected placement material**. The inspector uses the active package's own Put, or the effective version as the starting point for its first override. The comparison shows the profile winner and the independent versions in load order.

In an installed profile, the Terrain panel edits the field in the current Space. Height and Smooth write H at signed grid vertices. Paint writes P referencing a TerrainLayer key. Undo and redo retain the presence of the package's own value. Save publishes the terrain section and its manifest mount. A brush can add dependencies on the terrain or layer owners that precede the active package. The independent Height and Paint example packages both require only `mundus.base`. [Portal Lab terrain example](../data/portal-lab-terrain-mods/)

The manifest's `terrain` list names sections by package asset mount and virtual key. Each section identifies the Terrain record and repeats its grid contract. For each channel and coordinate the last enabled package defining that address wins. C describes cell coverage. The current surface accepts filled rectangles and one opaque TerrainLayer per paint sample. The layer references a Material which may be used exclusively by terrain. A Terrain record's optional `paintLayers` list makes unpainted layers available in that field. In the Editor, a writable mod can also use its own compatible TerrainLayer records. Game and Editor validate and cook the effective field before initial streaming. Fine, coarse and overview bodies combine height, normal and paint for runtime consumption. Separate geometry and paint dependencies permit reuse of geometry on recoloring.

The separate authored-world workflow saves placement, pose and terrain edits into a world layer, which can be supplied when rebuilding authored worlds.

```powershell
& "$root/Tools/mundus-cook.exe" records-cook $root $source
```

Use current KDL schemas and package sources to rebuild the installed definitions. Cooked caches are regenerated from effective definitions and assets.

## Add a space to an installed world

A World record names its source header, start Space and start pose. Each Space references its World and SpaceEnvironment, and supplies its local bounds. A Portal record supplies the two Space keys, a local endpoint pose on each side, the opening, the frame and an optional priority. Game and Editor use the accepted records to build both directions of the connection. When equally eligible portals compete for the view, lower priority values win, with PortalKey breaking ties.

The [gallery package](../data/portal-lab-interior-mod) adds a furnished room to the existing courtyard. Its manifest declares the MREC and placement section. Its Space references the base World, its Portal references the courtyard and gallery, and its own environment sets the gallery sunlight. A room populated entirely through placement sections can omit its source scene. The World header and any additional package-owned scene resolve within the key owner's mounts. Rooms adopted from that header retain their canonical scene and support VFS scene replacements. Explicit cooked pages must match the effective scene. The same package includes a second World with a distinct header and start pose.

Install the compiled package and enable its folder in the profile. Reopening Game or Editor accepts the resulting graph. Disabling the package restores the earlier graph and placement winners. `Game.exe --lookup-world` reports the selected World, rooms, environments, portal keys and endpoints before streaming. [Authoring example](../data/portal-lab-interior-mod/records/package.kdl) · [Loose and packed verification](../tools/verify_installed_portal_graph.py)

## Move an installed placement between spaces

A package can declare placement sections in its manifest. Each section selects a zero-based index in that package's `assets` and a VFS key within that mount. Several packages can use the same section filename. Game and Editor read each declaration from its owner and apply full Put or Remove operations in the profile's resolved order.

```json
"placements": [{ "mount": 0, "key": "records/placements.json" }]
```

In Portal Lab the base package reserves `mundus.base:0x4` for the courtyard obelisk. Its origin Put adopts the existing scene row through `source`. A mod depending on `mundus.base` can move that placement to the observatory with this section. The key stays with the placement. Its Space, physical page, row ID and winning provider can change.

```json
{
  "version": 2,
  "operations": [{
    "op": "put", "key": "mundus.base:0x4", "space": "mundus.base:0xa2",
    "definition": "mundus.base:0x11", "baseAlias": "obelisk",
    "pose": { "translation": [-3.95, 1.65, -2.1], "rotation": [0, 0, 0, 1] }
  }]
}
```

A later Put can move the same key back to the courtyard. A winning `{"op":"remove","key":"mundus.base:0x4"}` in the operations array resolves to `Removed` with that mod's package ID. Disabling the mod restores the previous winner. An undeclared key resolves to `Missing`. The destination and optional source anchor use package-qualified Space keys. A lookup is scoped to the World selected by the profile. The definition must resolve to an ObjectDefinition. A newly placed definition gets a world-local binding during preparation. Supply `baseAlias` to select among existing aliases for the same definition.

An adopted row has one address in the source scene. The origin Space and the most recent destination must resolve in the profile, including when a placement Remove wins. If a legacy room-local operation and a package section both target that address, profile preparation reports the conflict. Port the legacy operation to a Put or Remove for the registered key to give both packages the same ordering rules.

Use the installed host to look up a key before any room request. In
`--editor-browse`, select a registered placement by Alt-click, stable key, or
the placement list to compare its published operations. The active-mod filter
includes overwritten and removed placements. The Placement inspector uses the
world-scoped lookup, and each authored Put links to its base ObjectDefinition.
[Placement history](../crates/mundus-viewer/src/editor/records/README.md#placement-history)

The reproducible [G:4 verification](../tools/verify_stable_placement_move.py) exercises load order, removal, lookup after eviction, physical selection, and product reuse.

```powershell
& "$root/Game.exe" --lookup-placement-key mundus.base:0x4
& "$root/Game.exe" --editor Data/Mods/Editor --lookup-placement-key mundus.base:0x4
```

### Edit placement poses in the installed Editor

In `Game.exe --editor-browse`, choose an active mod and Alt-click an instance, enter its PlacementKey, or choose it from Browse placements. **Show [mod] in scene** opens that mod's Put in its own room. If the mod has no operation, choose which published Put supplies the first override. The preview labels the target, key and room. Drag the circular handle to translate in the camera plane. Use the inspector's XYZ and XYZW controls for exact translation and rotation, then choose **Apply pose**. Escape cancels a drag. **Undo placement** and **Redo placement** work on completed changes.

**Save placement** writes the displayed draft to the active package, preserving its section slot and other operations. The Editor reopens the accepted projection and keeps its selection and Records drafts. **Return to profile view** restores the previous camera and load-order result. If the package changes externally, **Reload Placement, keep drafts** rereads the published revision so you can review and retry. A Remove has no pose. **Remove from world** authors a Remove for a foreign key. **Drop override from active mod** removes that package's operation and reveals whichever remaining version wins. The origin package must retain its Put.
