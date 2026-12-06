# Viewer rendering

[render.rs](../render.rs) sets up main and portal cameras, portal aperture and target, and render-world readiness observers. It owns portal clipping and feature-gated DLAA history cuts. Water has its own camera and target lifecycle.

- [lighting.rs](lighting.rs) translates viewer lighting settings and device support into main-eye components and screen-space probes. [Lighting modules](lighting/README.md).
- [water.rs](water.rs) owns horizontal water and its linked mirror, including target retirement. [Planar reflection](water/README.md).
- [shadow_lod.rs](shadow_lod.rs) selects rigid caster geometry per physical view. [Shadow LODs and tiles](shadow_lod/README.md).
- [local_spot_shadows.rs](local_spot_shadows.rs) leases spot shadow slices and coordinates fades for the selected lights.
- [scene_probe.rs](scene_probe.rs) captures local reflection cubemaps for fully resident forward opaque or masked primitive rooms. Packed rooms use their current, render-ready stock pages, including pages outside the main frustum. Partial residency, alpha blending, streamed meshes and textures, and replacement donors retain the environment fallback. Probe residency follows the ordinary stream and never expands its demand.
- [viewport_depth.rs](viewport_depth.rs) reads opaque main-eye depth asynchronously. [Viewport readbacks](viewport_depth/README.md).
- [Frame diagnostics](diagnostics/README.md) captures selected channels from one rendered main-eye frame when the `render-debug` feature and a request are present.
- [gpu_frame_timing.rs](gpu_frame_timing.rs) coordinates opt-in terrain-flight profiling. [Timing and receipts](gpu_frame_timing/README.md).
- [alpha_mask_proof.rs](alpha_mask_proof.rs) samples the primary deferred alpha-mask pass and reduces its output on the GPU.
- [atmosphere_proof.rs](atmosphere_proof.rs) samples environment filter outputs for a requested flight row.
- [shadow_fragment_proof.rs](shadow_fragment_proof.rs) samples Vulkan fragment statistics for a physical directional map.
- [turn_probe.rs](turn_probe.rs) samples main-camera pipeline specialization around turns with Tracy enabled.

## Selection outline

The Editor main eye replays the selected object's resident geometry into
private single-sample depth, drawing one row of each model part. The replay
uses the view's active geometry tier, model binding and material alpha test.
All parts share the depth surface, so material boundaries inside the
silhouette produce no edges. The render path follows current physical draw
owners, including a live placement preview and selectable per-tree models.

After scene post-processing, a fullscreen triangle expands the outside edge
by one physical-pixel sample and blends amber below egui. It compares
selected and scene depth at each covered neighbor to attenuate the line
behind opaque geometry. Game and the Editor without a resident selection
skip both passes. The selection depth and composite touch neither the scene
depth nor the placement-ID attachment.

In the headless Editor, enable `mundus_selection_outline=debug` to see actual
depth draws, index and vertex references, private depth dimensions and
composite passes by render frame. `row_uploads` counts changes to the small
input stream used on devices that render a selected static color LOD
without its direct immediate variant.

## Static GPU scene

Ordinary rigid opaque and alpha-masked placement batches keep stable row
addresses for the lifetime of their published page plan. The page pool
suballocates the standard PBR model rows from budgeted storage slabs.
The direct and indirect passes use the same transforms, model flags and
material slots. Pose and range changes upload the affected model rows. On
supported devices, changes confined to material slots or decode metadata
update those fields in place before any camera or shadow pass reads the
page. The placement page owns the range, and the range returns to the slab
after the last GPU reader. Authored HLOD owners can reserve dedicated backing
for independently reclaimable products. Under pressure, placement eviction
chooses dormant page cohorts that release complete slabs. [Page storage](../../../../vendor/bevy_pbr/src/render/mesh/static_instances.rs) · [Page pool](../../../../vendor/bevy_pbr/src/render/mesh/static_instances/page_pool.rs)

Bevy's stock GPU preprocessing takes one extracted mesh input per entity.
Batching assigns per-view work items, compacts output model rows and generates
arguments for that input's mesh allocation and material slab. A Mundus static
group instead owns many persistent model rows. Its representative can select
different authored geometry for the main eye, borrow a partition's rows, or
participate in a coverage transaction. The stock draw also binds a local
vertex stream and a separate model group. Enabling Bevy's indirect mode on
the camera would feed representative entities to preprocessing and bypass the
direct row, LOD and coverage contracts. `NoIndirectDrawing` keeps those
contracts active for stock passes. The main deferred queue sends eligible
static groups to a separate model-owned lane after layer, inherited visibility,
forest coverage and pipeline checks. That lane has no stock preprocessing
rows. On a supported main view its roster remains admitted across camera
frustum changes. The queue feeds eligibility changes directly to the
submission owner. Material, geometry, coverage and view pipeline changes
refresh the affected entries through the same queue.
[Stock preprocessing](../../../../vendor/bevy_pbr/src/render/mesh_preprocess.wesl) · [Stock arguments](../../../../vendor/bevy_pbr/src/render/build_indirect_params.wesl)

Extending Bevy's preprocessing could reuse its visibility and depth pyramid
infrastructure. It would need persistent page inputs, indexed mesh
representations decoupled from extracted entities, and shared model and metadata
bindings. Reusing Mundus's page storage avoids expanding each placement into
an extracted Bevy entity and copying complete model rows per view. Its main
G-buffer reads compact visible row indices through an instance vertex stream.
Compute first rejects conservative batch bounds and then tests the selected
representation's rows against the raster view. It emits nonempty indexed
commands into runs that share the pipeline, material group, model and metadata
binding, vertex slab, index slab and index format. Each run uses one counted
multidraw call. Jobs keep their slots while their model and geometry
dependencies stay valid.
Each view keeps a dense dispatch list of active job slots. Hiding or revealing
a job updates the list without moving persistent job or model rows. Compute
dispatches only listed jobs. Hidden slots can be released when a dependency
changes or the shared memory budget needs space. Buffer growth preserves mesh slab
identity and element offsets. Draw groups resolve the current backing at
recording time. Model-row changes and mesh publication update affected
members. Main-color LOD changes use the view's submission state and reuse
the existing model rows.
The view shares its visible-row output across groups that read the same
model slab. Material descriptors are resolved by the group's current slab ID.

Pending, unsupported or budget-refused groups use their registered draw
commands with the same resident model rows. Direct fallbacks for the resident
roster test the batch bounds on the CPU. Forest coverage transactions retain
their direct witnesses and physical receipts. Portals and reflections keep
their own color queues. Set `MUNDUS_STATIC_GPU_SCENE=cpu-visibility` to use
the CPU frustum with counted indirect submission. Set it to `direct` for the
pooled-direct G-buffer and directional shadow control.

### Material phase preparation

The surface specialization records whether a mesh has a stock surface draw.
Deferred opaque and masked meshes stop there, before resolving surface mesh
slabs or creating placeholder bin entries. Prepass specialization identifies
the opaque or masked lane for the view. A direct view reuses the lane's prepared
bin on visibility re-entry and supplies the current instance input. The bin
holds resource IDs. The mesh and material owners control allocation lifetimes.
Material, mesh, view policy and primary coverage changes follow the existing
invalidation and retry paths.
Sorted surfaces still use their stock sorting and queueing.

### Directional submission

Each physical cascade queues eligible rigid casters using its own fitted
visibility and the current forest coverage transaction. The queue sends
ordinary model owners directly to the external lane. That lane uses the
existing model rows and bypasses stock phase preprocessing. Directional
arguments address the selected mesh allocation and original model range.
The stream identity includes the pipeline, material and model bindings,
and vertex and index backing. Mesh slab growth preserves element offsets.
Authored LODs, compact products and paired-card indices use the same
geometry selector as the direct command. The fitted CPU crop reactivates
prepared external and ordinary mesh bins when casters return. Source,
model-role and pipeline changes invalidate the saved bin. Ordinary casters
use the current Bevy input row on re-entry because it can be recycled while
the source is invisible. They still use stock per-view instance preparation.
The argument cache updates from queue, model, mesh and representation changes.
Compatible contiguous ranges can share an argument. The renderer uses a
direct indexed command for a single range. On DX12 it records each coalesced
range with the run's shared bindings because the counted command signature
cannot supply the model-row base instance to the shadow shader. Other eligible
backends issue multi-range runs through counted multidraw.

Regional canopy, prepared forest carriers and terrain retain their existing
ownership. Shared eyes address the same physical cascade. The direct fallback
uses the queue's original draw functions, including for probes that require
per-item receipts, pending resources and memory pressure. The native encoder control can submit separate
cascade encoders for parallel finalization in graph order.

Set `MUNDUS_STATIC_SHADOW_QUEUE=stock` to measure stock queue admission with
the same CPU shadow crop and indirect submission, or `external` to retain
only the model-owned bins for comparison.

When placement admission uses the radial estimate, an ordinary opaque
single-instance draw can select coarser resident geometry for C3. The stock
transform supplies a conservative scale bound. The selector checks the
combined authored tier error against the physical cascade's texel allowance
and reuses the prepared stock pipeline only for compatible geometry. Mesh
publication refreshes the resident family roster. Regional coverage and
authored material cohorts retain their own proofs.
[Directional arguments](../../../../vendor/bevy_pbr/src/render/directional_scene.rs)
[Preparation and submission](../../../../vendor/bevy_pbr/src/render/mesh/deferred_static/gpu_scene.rs)

Ghost of Tsushima publishes compact placement data sparsely and lets the
renderer choose among shared representations. GPU-Driven Rendering Pipelines
retains static inputs and compacts results after view-specific filtering.
Mundus keeps the existing PBR page format and streams view-local row indices
instead of rewriting model rows on camera motion.

Flax uses a per-instance vertex stream of object indices into a shared object
buffer. Mundus generates the indices in compute. Godot's MultiMesh owns
persistent instance backing and optional indirect arguments, while the Forward+
render list selects mesh surface LOD on the CPU. [Flax render list](../../../../examples/flaxengine/Source/Engine/Renderer/RenderList.cpp) · [Godot mesh storage](../../../../examples/godot/servers/rendering/renderer_rd/storage_rd/mesh_storage.cpp) · [Godot Forward+](../../../../examples/godot/servers/rendering/renderer_rd/forward_clustered/render_forward_clustered.cpp)

For ready rigid deferred batches, the CPU chooses main-color detail from the
resident mesh tiers and the authored material profile. The stock source
retains the secondary-view and caster bindings. A changed main-color choice
passes the source identity and the selected mesh and material IDs to the
renderer. Preparation resolves the selected allocation, bounds, prepass
pipeline, material slot and vertex decode metadata. The selected surface
determines the opaque or masked draw lane. Indirect draws carry the model row
index and selected bindings through compaction. The pooled direct variant
supplies the same selected bindings at draw time. A pending alternative can
draw the prepared stock source until its pipeline is ready.
[Color LOD selection](../../../../vendor/bevy_pbr/src/render/mesh/deferred_static/color_lods.rs)

The current compute pass uses frustum visibility. A future GPU selector can
consume the resident representation descriptors while sharing the same
static model backing and view-local compaction. Temporal occlusion also
needs the depth producer's exact view and a current-depth recovery step for
newly visible geometry. [Reference index](../../../../docs/references/INDEX.md)
