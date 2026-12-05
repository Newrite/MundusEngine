# Room and placement streaming

[stream.rs](../stream.rs) owns resident rooms, draw groups, and publication.
Packed placement pages and editor-authored placements use the same draw and
asset owners. A room or placement revision invalidates readiness tied to its
old root or prepared bindings.
[Mesh bindings](../geometry/README.md) · [Texture bindings](../texture/README.md)

Page and room workers expand named mesh slots into draw subjects. Each subject
provides bounds and mesh and texture demand for its slot. Draws reuse compatible
mesh and surface resources. All parts keep the same authored placement ordinal
for picking and pose updates.

Main-view startup keeps the terrain preview and room light visible while
coverage streams. Once published, room visibility persists as the camera
moves between near-terrain windows. Regular terrain publication still requires
confirmed near coverage and the current render bindings.

- [authoring.rs](authoring.rs) refreshes current authored placements, terrain
  references, and local environment. [Editor runtime tests](authoring/README.md)
- [placement_pages.rs](placement_pages.rs) schedules cooked or authored
  placement pages and publishes prepared draws. [Page coverage](placement_pages/README.md)
  [placement_page_tests.rs](placement_page_tests.rs) covers packed admission,
  accepted coverage, and stale ray acknowledgements.
- [placement_lookup.rs](placement_lookup.rs) resolves a world, source space,
  and local placement ID through the Game startup snapshot. It uses metadata
  prepared for selected private-authority packed rooms. Callers hold a ticket
  and poll it against the current stream session. Reads and decoding run on
  the I/O pool. The shared host lease and bounded job slot cover queued,
  running, and uncollected work. A different session rejects the old ticket
  even when both were started with the same content. Lookup can return a
  record without loading a room or any representation. Runtime and authoring
  modifications outside this prepared packed snapshot have no lookup path.
- [batches.rs](batches.rs) groups compatible static draws into spatial batches.
  [draw_lod.rs](draw_lod.rs) tracks bound mesh tiers and reports their receipts.
  [lod_materials.rs](lod_materials.rs) prepares complete material replacements
  in the shared texture stream. Ready deferred batches select a mesh and
  material pair for main color through the submission owner. The shared stock
  binding serves casters and secondary views. An authored forest distance band
  supplies the stock surface for directional coverage proofs. Equivalent
  profiles share prepared material state across pages.
  Ordinary batches require matching surfaces at each LOD, and forest batches
  also preserve per-base spatial recipe ownership. Forest distance bands can
  select a replacement whose value comes from reduced fragment work.
  [Static GPU scene](../render/README.md#static-gpu-scene)
- [records_materials.rs](records_materials.rs) replaces effective surface inputs
  after Editor validation. Authored pages use their reverse base-slot index and
  full rooms use a distinct-base summary from their preparation worker. A
  changed surface supersedes dependent work. A room job checks the changed
  slots since dispatch against its result before publication, and retries when
  the source cannot prove independence. Ordinary draw owners prepare and
  retire the replacements. The canonical packed placement snapshot remains
  the authority for placement reads.
- [spatial.rs](spatial.rs) indexes placements for spatial resource demand.
  [Spatial index tests](spatial/README.md)
  [demand.rs](demand.rs) projects main, portal, and reflection demand into
  shared mesh and texture requests, with the current forest coverage cut.
  After initial coverage, [page demand samples](demand/samples.rs) estimate
  resource footprints using a centered perspective estimate from distance
  and focal length. Each eye uses cumulative translation to wake pages whose
  estimates may have left their valid neighborhoods. Admission, retirement,
  edits, readiness, and forest coverage changes also wake affected pages.
  Each section contributes to the corresponding view's resource maxima until
  its sample changes or the section retires. A new view or an untracked source
  revision reconciles the resident pages. Expensive texture refinements use a sparse
  list of sampled groups to resolve the live color footprint alongside a
  coarser heading-independent coverage request. Initial coverage, portals, overlapping
  rooms, and footprint traces use view-exact projection. Streaming demand
  prioritizes residency. The live render views determine visible coverage
  and authored detail.
- [binding.rs](binding.rs) wakes page binding work when the camera leaves its
  neighborhood, an input mesh or material changes, or the source or forest
  coverage changes. The warm single-room path indexes mesh and material
  dependencies by current section root. Publication, retirement, editing
  and readiness changes wake the affected pages. Moving views use cumulative
  translation and turn bounds to find expired samples before checking the
  original view neighborhood. At an unchanged position and lens, a new heading replays
  only mesh groups whose current selection depends on a projected footprint.
  Geometry-only color batches with a separate stock owner use a centered
  distance footprint. Eligible radial mesh groups keep their stock and color
  choices and optional detail offers until camera motion can reach a tier
  boundary. The bound accounts for the lens, page margin, integer-pixel
  policy, and authored forest distance bands. This preserves selection across
  turns. Reflection, portal, and authored material choices retain their own
  projection and ownership rules.
  Each section owns its detail offers until a later bind or retirement.
  Resource selection
  uses conservative bounds with a tighter neighborhood than streaming demand.
  Actual visibility uses the live render views.
  Tracy emits one placement draw-set scope per ordinary geometry binding pass.
  The debug target `mundus_viewer::stream::binding_work` adds aggregate
  page visitation, candidate eligibility, selection, and offer counts. Its spatial candidate
  and material-check counts show how many draw lookups the published group
  roster avoids. Set `MUNDUS_BINDING_SPATIAL_TRACY=1` in a Tracy build to restore
  individual spatial group zones for detailed captures.
- [forest_source.rs](forest_source.rs) identifies source draws and residual
  coverage from current placement pages. Editor packets authenticate against the
  current verified packed projection. The authored page catalogue narrows the
  search by placement ID, including moves across cells. The partition checks
  the exact live ID, base and pose before granting ownership of a whole draw.
  [Source tests](forest_source/README.md)
  [forest_projection.rs](forest_projection.rs) coordinates forest coverage,
  source standby, and per-pass replacement. [Scoped projection](forest_projection/README.md)
- [material_textures.rs](material_textures.rs) maps texture roles onto Bevy
  material bindings. [deferred.rs](deferred.rs) reports camera readiness for
  deferred publication.
- [local_lights.rs](local_lights.rs) publishes local-light bounds and coverage.
  [sun.rs](sun.rs) applies authored sun updates to the resident room.
- [ray_draws.rs](ray_draws.rs) checks extracted draw identity and prepared GPU
  bindings before publishing raster-backed ray sources.
