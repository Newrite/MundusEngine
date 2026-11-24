# Forest CPU packets in game startup

The optional packed `settings/forest-node-packets.json` version 1 record selects a world, space and profile, explicit rigid base IDs, one authored mesh LOD and signed 256 m `startup_parents`. Each parent packet shares rows with its four 128 m children. The limits cover source placement reads, decoded row and working memory, product and staging bytes, publication writes, metadata and jobs per window. An empty parent list disables startup work for that profile.

The game uses the same sealed placement source for the worker and ordinary room streaming. The worker verifies a warm packet or cooks a missing packet in the private store. It publishes changed parents together. The game reports `forest CPU node packets ready` after the room has mounted the exact accepted source. Ordinary rendering continues through the existing path.

The optional `deferred_singletons_parent` field selects one signed 256 m parent from `startup_parents`. With `static_mesh_batch_deferred` enabled, stock placement publication uses its shared deferred PBR material for unmarked, rigid opaque and alpha-masked mesh singletons in that parent's sealed pages whose base is in `bases`. The stock mesh, pose, opacity parameters, room layers and shadow ownership continue to come from the same placement. Keep this field equal in both arms when comparing source ownership with optional `main_view` packet replacement. A pair with and without this field and with `main_view` absent isolates the source raster change for main, mirror and shadow comparisons.

## Coastal smoke

Run the viewer built from this source. Use a fresh private cache path for the cold run, keep that path for the warm and mod runs, and close each viewer after its readiness line.

```powershell
$project = 'F:/MundusEngine'
$viewer = 'F:/path/to/mundus-viewer.exe'
$inputs = "$project/artifacts/lighting/recovery/resume-v2/main-lod-census/forest-cec9d88/forest-startup-inputs"
$placementPolicy = "$project/.worktrees/lighting-hlod-modern-verify/artifacts/lighting/recovery/packed-placement-water-off-f2da910/fixture/policy-pack"
$cache = "$project/artifacts/forest-packet-startup-smoke-private"
$game = @(
    '--pack', "$project/target/cooked-placement-pages/coastal-pack",
    '--pack', "$project/artifacts/rtgi-120/far-sun-runtime/spawn-pack",
    '--pack', "$project/artifacts/rtgi-120/sun-horizon-wide/union-pack",
    '--pack', $placementPolicy,
    '--config', "$inputs/viewer-config.json"
)

# Cold, then repeat the same command for warm.
& $viewer @game --pack "$inputs/policy-pack" --hlod-cache $cache

# Modded startup in the same cache.
& $viewer @game --pack "$inputs/policy-pack" --pack "$inputs/mod-pack" --hlod-cache $cache

# Policy-absent control.
& $viewer @game --hlod-cache $cache
```

The cold run expects three products with rows `[1302, 1702, 310]` in parent order `[32,19]`, `[33,19]`, `[37,20]`. The warm run expects three warm nodes, zero source placement bytes and zero catalog bytes. The mod moves the real valley oak crown and trunk into `[32,19]`. That run expects one warm node, two dirty nodes, five written entries and rows `[1304, 1700, 310]`. Repeating the modded run expects zero source placement or catalog bytes. The control expects ordinary room startup without a forest readiness line.

## Editor smoke

Use the same forest policy in `settings/forest-node-packets.json` under the loose world or the `--hlod-recipe-root` overlay. For a forest-only session, add the existing editor source grants under `limits.editor_source`. A compact HLOD recipe may share the verified source when both target the same world and room.

```powershell
mundus-cook --placement-pages --authoring-provenance <loose-world> <editor-base-pack>
mundus-viewer --loose <loose-world> --editor <user-layer-directory> --hlod-editor-base <editor-base-pack> --hlod-cache <private-cache> --hlod-recipe-root <loose-policy-root>
cargo test -p mundus-viewer forest_editor_reconciles_exact_move_undo_and_rejects_expired_publication
```

The test uses a provenance-backed Portal Lab baseline and a rigid placement. It moves that placement across the 256 m boundary, checks the old and new products and an unchanged control packet, then undoes the move. It also holds the product catalog lock during a superseded move and checks that no stale publication or ready receipt survives. The editor reports `editor forest CPU node packets ready` for the current request.

Pass the same explicit `--hlod-cache` to both modes. The canonical first cooked game pack and the canonical `--hlod-editor-base` choose the forest store namespace. When those paths match, both use the same private `forest-node-packets` store and can reuse packets with matching placement and donor receipts. A baseline at a different canonical path gets its own namespace. Compact editor products continue to use the editor cache root. The test seeds game packets, verifies a warm editor reopen, and verifies a warm game reopen after the editor undoes its move.

The editor journal supports pose edits to existing placement IDs, including undo and redo. Packed game mods can add and remove placements through `PlacementOverride`. The editor currently has no add or delete authoring command. Reopen with a current cooked baseline after replacing an authored source file or editing terrain.

## Bounded coarser tier cook

`ForestTierPolicy` reads version 1 `settings/forest-tiers.json` and resolves its authored category and far geometry profile through the same packed world as the canonical LOD2 packets. `ForestTierWork` expands the requested nodes into a local dependency window, then waits for a verified slab for each required 256 m cell. A slab can prove an empty cell. Work proceeds from finer to coarser nodes under the authored job and row grants. The caller supplies the current placement-generation fence and publishes the completed window to the ordinary forest cache. A fresh snapshot verifies its receipts before the service returns the plans. Consumers can share the same plans and canonical pose data.

The Coastal policy requests `[33,19]` at 256 m, `[16,9]` at 512 m and `[8,4]` at 1024 m. This closure contains sixteen canonical slabs, four 512 m tiers and one 1024 m tier. Fill missing canonical slabs in windows permitted by the existing lower-packet grants. The tier policy supplies separate metadata and publication grants for the same target and cache. Use the existing placement owner's exact old/new changed cells with `ForestTierPolicy::affected_tiers` and coalesce shared ancestors before scheduling their windows. [Coastal policy](../../../data/coastal-forest-tiers/settings/forest-tiers.json).

The packed CPU integration case takes the existing Coastal inputs and the current far geometry pack. It checks cold publication, warm reuse, matching row totals and a cancelled request. [Far geometry pack](FOREST_FAR_GEOMETRY.md).

```powershell
$env:MUNDUS_COASTAL_INPUTS = 'F:/MundusEngine'
$env:MUNDUS_FOREST_FAR_PACK = 'F:/MundusEngine/artifacts/lighting/recovery/coastal-forest-far-lods-native-v1/final-pack'
cargo test --locked -p mundus-cook --lib coastal_tiers_cook_once_and_reopen_from_the_canonical_store -- --ignored --nocapture
```

## Packed game tier startup

Mount a pack made from `data/coastal-forest-tiers` with the Coastal category, recipe and verified far-geometry packs above. Keep the canonical `settings/forest-node-packets.json` policy and the packed placement startup record mounted. The canonical policy supplies the room, membership and cache target. Its `startup_parents` may be empty when starting only the tier worker. Omit the tier policy to use the canonical startup route alone.

The game starts the tier job on a background worker after any canonical startup writer has finished. A warm slab opens from the same private `forest-node-packets` store. Each missing slab is reconciled in a separate canonical source-read window. After publishing and reading back the tier plans, the game offers the complete local closure when the exact selected placement source has mounted. The Coastal configuration charges 32 MiB for the sixteen retained slabs under the canonical decoder grants. The `forest CPU tiers ready` log records the slab and plan counts, source bytes, warm tiers and tier write bytes.

The CPU handoff carries the original authored VFS and world identity, the mounted room tree, the current source authority and the verified geometry manifest fingerprint. The caller can match it to the shared mesh registry. This startup record schedules the named closure only. Other areas and the rendering passes continue through their current source paths until a consumer requests and applies a replacement frontier. The editor uses its existing canonical path and can call the same tier service for dirty nodes.

The same Coastal tier pack supplies `settings/forest-spatial-bands.json` for the CPU spatial selector. Its 512 m and 1024 m entry distances are 1,500 m and 4,000 m from the nearest point of each node's conservative bounds. Leaving each proxy uses the lower exit threshold and requires a complete current child cut. Prefetch hints identify one adjacent node or its four aligned children. Every nonempty receipt carries the consumer's prepared frontier identity against the current room, source, request and geometry manifest. Empty children come from the authenticated plans.

The prepared proxy uses canonical slab handles and ordered authored draw runs. A grazing view refines the aggregate visibility decision through up to sixteen occupied slab bounds and then through runs in partial slabs. Footprint culling does not change ownership or prefetch readiness. Compare the full logical bindings and index totals over equal footprints using the authored cost and the admitted run cost against actual renderer commands. The selector uses authored bands for transitions. When ordinary 256 m startup retains a slab in this closure, the tier worker reuses its same packet allocation after checking the exact layout receipt. The 32 MiB decoder charge covers the sixteen canonical slabs once.
