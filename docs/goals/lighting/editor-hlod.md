# File-backed HLOD in the editor

Cook the ordinary, unedited packed baseline from the same loose authoring source used by the editor.

```text
mundus-cook --placement-pages --authoring-provenance AUTHORING_DIR BASE_PACK
```

To build HLOD products while editing, use a separate writable cache and user edit layer.

```text
mundus-viewer --loose AUTHORING_DIR --editor EDITS_DIR --hlod-editor-base BASE_PACK --hlod-cache CACHE_DIR
```

The recipe is `settings/compact-planar-hlod.json`. It defines the target room and groups, product budgets and the `limits.editor_source` grants. Add `--hlod-recipe-root RECIPE_DIR` to read that record from a separate loose VFS first. The cache must lie outside the authoring source, user layer, cooked pack and recipe overlay.

Pose edits and Undo rebuild from the editor's current authored placement journal. The editor shows the progress and result of resolving, building and publishing the current request. Scoped products are published atomically by a worker. An external change to the verified source requires reopening with a current ordinary cooked baseline. Unsupported terrain changes leave the build unavailable until the terrain source is current again.

These products are written to disk. The ordinary renderer continues to draw the editor's live scene.

## Packed game startup

The packed game can build and open a compact reflection donor through the same HLOD cooker. Supply version 1 `settings/packed-placements.json` for the placement read and publication grants, `settings/compact-planar-hlod.json` for the recipe, and version 1 `settings/compact-planar.json` for the explicit water mode. The water settings supply the planar height. The compact policy supplies `resolution_divisor`, `target_bytes`, and `donor_cache`, which selects one recipe group and its read, work, GPU and per-frame upload grants.

```text
mundus-viewer --pack BASE_PACK --pack MOD_PACK --hlod-cache CACHE_DIR
```

Use `--hlod-recipe-root RECIPE_DIR` for a development recipe overlay. Keep the derived cache outside the authoring sources and mounted packs. Each startup resolves the effective placement winners before opening the current product. A packed mod ships its records and assets. Addition, change and removal rebuild the affected groups, and the next clean startup reuses current products by source identity.

The compact mode keeps the reflected footprint in the shared mesh and texture demand system. It renders the selected current product through the main view and uses the normal SSR and environment fallback while its donor is unavailable. The tested route covers one Coastal group. Wider reflection coverage and its lighting and update budgets remain under verification.

The shared reflection budget covers the compact color and depth targets, optics and cutoff uniforms, donor geometry, albedo tails, and shaded instances. A temporarily inactive eye can reuse its same-sized targets. Under pressure the optional targets can yield before donor storage, and the viewer uses the existing water fallback until backing is admitted again. GPU charges remain live through the last submitted use. The authored recipe still limits target size, cooked product size, and upload work per frame.

Set `reuse_held_image` to `true` in `settings/compact-planar.json` to keep a completed donor image while its unjittered view, exposure, source, light and render pipeline stay identical. The current water pass continues to sample the image. A change requires a new completed donor render before reuse. This option defaults to `false`.

## Placement-only group recipes

Set `placement_bases` to a nonempty list of authored base IDs and omit `terrain` to prepare placement-only references. The `cell` scope uses each placement's 256 m home cell. The `parent` scope takes all four children of an aligned 512 m group. The cooker keeps placement identities, poses, the selected mesh tier, and material and alpha dependencies. Each group includes all relevant storage shards. An edit within a mixed shard can invalidate the group that owns the shard.

These recipes use the same CLI and derived cache service.

```text
mundus-cook hlod --recipe-root RECIPE_DIR CACHE_DIR settings/forest-hlod.json BASE_PACK MOD_PACK
```
