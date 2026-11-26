# Viewer rendering

[render.rs](../render.rs) sets up main and portal cameras, portal aperture and target, and render-world readiness observers. It owns portal clipping and feature-gated DLAA history cuts. Water has its own camera and target lifecycle.

- [lighting.rs](lighting.rs) translates viewer lighting settings and device support into main-eye components and screen-space probes. [Lighting modules](lighting/README.md).
- [water.rs](water.rs) owns horizontal water and its linked mirror, including target retirement. [Planar reflection](water/README.md).
- [shadow_lod.rs](shadow_lod.rs) selects rigid caster geometry per physical view. [Shadow LODs and tiles](shadow_lod/README.md).
- [local_spot_shadows.rs](local_spot_shadows.rs) leases spot shadow slices and coordinates fades for the selected lights.
- [scene_probe.rs](scene_probe.rs) captures local reflection cubemaps for eligible resident rooms.
- [viewport_depth.rs](viewport_depth.rs) reads opaque main-eye depth asynchronously. [Viewport readbacks](viewport_depth/README.md).
- [gpu_frame_timing.rs](gpu_frame_timing.rs) coordinates opt-in terrain-flight profiling. [Timing and receipts](gpu_frame_timing/README.md).
- [alpha_mask_proof.rs](alpha_mask_proof.rs) samples the primary deferred alpha-mask pass and reduces its output on the GPU.
- [atmosphere_proof.rs](atmosphere_proof.rs) samples environment filter outputs for a requested flight row.
- [shadow_fragment_proof.rs](shadow_fragment_proof.rs) samples Vulkan fragment statistics for a physical directional map.
- [turn_probe.rs](turn_probe.rs) samples main-camera pipeline specialization around turns with Tracy enabled.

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
contracts active for stock passes. The main deferred queue sends ordinary
static groups to a separate model-owned lane after coarse view visibility and
pipeline specialization. That lane has no stock preprocessing rows. The queue
feeds membership changes directly to the submission owner.
[Stock preprocessing](../../../../vendor/bevy_pbr/src/render/mesh_preprocess.wesl) · [Stock arguments](../../../../vendor/bevy_pbr/src/render/build_indirect_params.wesl)

Extending Bevy's preprocessing could reuse its visibility and depth pyramid
infrastructure. It would need persistent page inputs, indexed mesh
representations decoupled from extracted entities, and shared model and metadata
bindings. Reusing Mundus's page storage avoids expanding each placement into
an extracted Bevy entity and copying complete model rows per view. Its main
G-buffer reads compact visible row indices through an instance vertex stream.
Compute tests resident geometry bounds against the raster view and emits
nonempty indexed commands into runs with compatible pipeline, material group,
model and metadata binding, vertex slab, index slab and index format. Each
group uses one counted multidraw call. Jobs keep their slots across view
visibility changes while their model and geometry dependencies stay valid.
A per-view bitset enables jobs for culling independently of their geometry
and instance ranges. Hidden slots can be released when a dependency changes
or the shared memory budget needs space. Buffer growth preserves mesh slab
identity and element offsets. Draw groups resolve the current backing at
recording time. Model-row
changes, mesh publication and authored LOD changes update affected members.
The view shares its visible-row output across groups that read the same
model slab. Material descriptors are resolved by the group's current slab ID.

Pending, unsupported or budget-refused groups use their registered draw
commands with the same resident model rows. Forest coverage transactions
retain their direct witnesses and physical receipts. Shadows, portals and
reflections keep their own view queues. Set `MUNDUS_STATIC_GPU_SCENE=direct`
before launch to compare pooled direct G-buffer delivery with indirect
submission on the same content.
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

The CPU chooses the currently published authored mesh and material. Moving
that choice to the GPU requires a table of resident alternatives with
compatible layouts, decode metadata, material slots and the authored
selection policy. Compaction is view-specific, while future views can reuse
the backing and resident alternatives. Temporal occlusion also needs the depth
producer's exact view and a current-depth recovery step for newly visible
geometry after motion, turns and residency changes. The current compute pass
uses frustum visibility. [Reference index](../../../../docs/references/INDEX.md)
