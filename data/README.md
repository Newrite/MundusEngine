# Authored data and fixture mounts

A mount root contains logical VFS keys such as `world/portal-lab/index.json` and `settings/*.json`. The world index key is shared across fixture worlds. Mount the intended world source, then its overrides. The cooker validates records and publishes derived products into a separate destination. [World formats](../crates/mundus-world/README.md) · [Cooker](../crates/mundus-cook/README.md)

| Directories | Purpose |
| --- | --- |
| `portal-lab` and `portal-lab-{mesh,texture}-sources` | Two-room traversal and editing fixture. Adjacent JSON and PNG sources produce the shipped mesh and mip payloads. |
| `portal-lab/records` and `portal-lab-records-mod` | The base package defines every placeable object, their materials and texture references. The mod supplies complete overrides for the shared sculpture/obelisk surface and a game-owned weapon definition. [Base package](portal-lab/records/package.kdl) · [Mod](portal-lab-records-mod/records/package.kdl) |
| `portal-lab-interior-mod` | Installed Records and placement section for Gallery Annex, a room linked to Portal Lab's courtyard with a two-way portal. The package moves the original obelisk into the annex, and supplies Gallery Study as a separate world with its own technical header. [Package](portal-lab-interior-mod/records/package.kdl) · [Verifier](../tools/verify_installed_portal_graph.py) |
| `portal-lab-terrain-mods` | Independent package declarations for courtyard height and paint edits. The verifier publishes the actual brush operations through installed Editor and repackages the saved sections for loose and packed replay. [Verifier](../tools/verify_installed_terrain_mods.py) |
| `records-extensions` | Three mods exercise external KDL schemas, exact imports, typed references and a whole-record override that omits an inline component. [Cross-package example](../docs/records-authoring.md#cross-package-example) |
| `alpha-lab`, `alpha-lab-texture-sources` | Masked lattice and blended panels at different depths. A spawn capture shows holes, ordering and blending. Authored definitions are in its [Records package](alpha-lab/records/package.kdl). |
| `rtgi-wall`, `scene-probe`, `volumetric-fog-lab`, `volumetric-spot-lab` | Witness scenes for indirect lighting, reflection, fog and local spotlights. Each has a separate Records origin and references it by stable keys from the world index. [Lighting verification](../docs/lighting/README.md) |
| `exterior-stress-mesh-sources` | Source for the animated branch in the exterior stress corpus. |
| `coastal-forest`, `coastal-forest-canopy`, `coastal-forest-lods`, `coastal-forest-tiers` | Node and tier descriptions, canopy and far-view policies used by the Coastal generator or mounted for specific tests. Some supply alternative values for the same VFS key. |
| `coastal-lod-categories`, `coastal-packed-placements` | LOD categories and packed-placement startup policy for Coastal worlds. |
| `viewer-quality` | Built-in lighting preset catalog, also usable as a VFS mount. |

A cooked loose directory and a pack can represent the same world. Use a fresh destination for loose output. Source converters run through `mundus-cook mesh` and `mundus-cook texture`. Generated corpora, editor layers and derived packs belong under `local-data/`. [Build and run](../README.md) · [Larger workloads](../docs/benchmarks.md)

## Opt-in Coastal regression inputs

Point `MUNDUS_COASTAL_INPUTS` at a writable fixture directory such as
`local-data/fixtures/coastal`. Cook the original Coastal authoring fixture as
`world-pack` using `mundus-cook --placement-pages --authoring-provenance`.
World, cooker and viewer regressions open that pack through the ordinary VFS.
These cases check specific placements within the original corpus. The shore
donor test uses the checked-in Continental terrain palette. [Generate Coastal Highlands](../docs/benchmarks.md#coastal-highlands) · [Continental viewer settings](../config/viewer-coastal-continental.json)

The forest-geometry regression takes `source-pack`, `recipe-pack` and
`far-pack` from the directory at `MUNDUS_FOREST_FAR_PACKS`. Cook a private
copy of the original authoring fixture with `--placement-pages` as `source-pack`, leaving out
`settings/forest-tiers.json` to disable automatic far-geometry publication.
Build `recipe-pack` with `mundus-pack pack data/coastal-forest-lods RECIPE_PACK`.
Build `far-pack` with
`mundus-cook forest-lods FAR_PACK settings/forest-far-lods.json SOURCE_PACK RECIPE_PACK`.
The regression checks that far geometry remains unavailable until the last pack
is mounted and rejects altered donor data.
