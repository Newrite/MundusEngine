# Room and placement streaming

[stream.rs](../stream.rs) owns resident rooms, draw groups, and publication.
Packed placement pages and editor-authored placements use the same draw and
asset owners. A room or placement revision invalidates readiness tied to its
old root or prepared bindings.
[Mesh bindings](../geometry/README.md) · [Texture bindings](../texture/README.md)

- [authoring.rs](authoring.rs) refreshes current authored placements, terrain
  references, and local environment. [Editor runtime tests](authoring/README.md)
- [placement_pages.rs](placement_pages.rs) schedules cooked or authored
  placement pages and publishes prepared draws. [Page coverage](placement_pages/README.md)
  [placement_page_tests.rs](placement_page_tests.rs) covers packed admission,
  accepted coverage, and stale ray acknowledgements.
- [batches.rs](batches.rs) groups compatible static draws into spatial batches.
  [draw_lod.rs](draw_lod.rs) tracks bound mesh tiers and reports their receipts.
  [lod_materials.rs](lod_materials.rs) prepares complete material replacements
  in the shared texture stream and binds each selected mesh and material
  together. Equivalent profiles share prepared material state across pages.
  Ordinary batches require matching surfaces at each LOD, and forest batches
  also preserve per-base spatial recipe ownership. Forest distance bands can
  select a replacement whose value comes from reduced fragment work.
- [spatial.rs](spatial.rs) indexes placements for culling and picking.
  [Spatial index tests](spatial/README.md)
  [demand.rs](demand.rs) projects main, portal, and reflection demand into
  shared mesh and texture requests, with the current forest coverage cut.
  At a held view, page admissions add to the existing per-resource maxima.
  Forest coverage changes combine the cached demand of unaffected pages with
  the current residual or restored demand of the pages that can be covered.
  A new view, removal, edit or the first cut through a new page rebuilds the
  unaffected projection. Bindings track each page's residual identity and
  each material group's readiness dependencies independently.
- [forest_source.rs](forest_source.rs) identifies source draws and residual
  coverage from current placement pages. [Source tests](forest_source/README.md)
  [forest_projection.rs](forest_projection.rs) coordinates forest coverage,
  source standby, and per-pass replacement. [Scoped projection](forest_projection/README.md)
- [material_textures.rs](material_textures.rs) maps texture roles onto Bevy
  material bindings. [deferred.rs](deferred.rs) reports camera readiness for
  deferred publication.
- [local_lights.rs](local_lights.rs) publishes local-light bounds and coverage.
  [sun.rs](sun.rs) applies authored sun updates to the resident room.
- [ray_draws.rs](ray_draws.rs) checks extracted draw identity and prepared GPU
  bindings before publishing raster-backed ray sources.
