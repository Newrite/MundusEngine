# Moving a first-slice package to MREC

The first production slice at `ae8bc032` bundled all bodies from a provider in one VFS blob and indexed them with a JSON catalogue. The blob held JSON values. The package's keys, operation order, tombstones, typed record links, EditorIDs and allocation ledger describe authored content. The old catalogue, byte offsets and body hashes were products of that encoding.

Packages already published as MREC v1, including those used at `c2dbba28`, open directly in the current store. That revision materialized each winning body as a JSON value in memory. The current reader decodes the same bytes into schema-indexed cells and numeric links. [Resident layout and API](../crates/mundus-records/src/resident.md)

Portal Lab now supplies its operations as [Game KDL](../data/portal-lab/records/package.kdl), its [mod operations](../data/portal-lab-records-mod/records/package.kdl) and its [Core](../data/portal-lab/schemas/core.kdl) and [Game](../data/portal-lab/schemas/game.kdl) schema sources. The manifest ties the package ID to an MREC and its asset mounts. Installing the example produces a packed profile. Game reads compiled descriptors even when the schema sources have been removed. [Installation and commands](records-installation.md)

To convert a first-slice authored JSON package, export its single package document from your source or writable mount. Use the migration tool to write KDL under the chosen installation, inspect the package ID, ledger and direct dependencies, then compile it into the target package with the installed descriptor suppliers present.

```powershell
& "$root/Tools/mundus-cook.exe" records-import-v1 $root F:/Archive/records/package.json Projects/Import/Package.kdl
& "$root/Tools/mundus-cook.exe" records-compile $root Data/Mods/Example Projects/Import/Package.kdl
& "$root/Tools/mundus-cook.exe" records-verify $root Data/Mods/Example
```

The published address remains the origin package plus the local number. The new nonzero u32 parser rejects out-of-range values in keys, links and ledger metadata. The checked-in Portal Lab retains keys 0x1, 0x2, 0x10, 0x11, 0x20 and 0x21. Its next available ID remains 0x22. The separate schema-export package `mundus.core` now owns native descriptors. Game owns `mundus.game.weapon-definition`. Third-party types and inline components use the same schema format. Cross-package schema pins preserve supplier, qualified ID, version and structural fingerprint. [Schema syntax](../crates/mundus-records/src/schema/README.md)

Rebuild old packed Records from the authored operations. If only a historical binary remains, use the matching old revision to recover its authoring document. Rebuild derived surface products using current recipes. The placement authority and its World V8 identifiers remain usable without converting individual locations into ordinary definitions. Heavy resource packs continue to use the established VFS. Existing world-edit layers and Records authoring have separate writers. Previous measurements and receipts remain associated with their original revision. [Placement authority](../crates/mundus-world/src/placement_pages/README.md) · [Authoring](records-authoring.md) · [Format](records-binary.md)
