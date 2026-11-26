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
material slots. Pose or asset binding changes rewrite the affected group
ranges. The placement page owns the range, and the range returns to the slab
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
contracts active for stock passes. The G-buffer's static submission consumes
queued view bins and uses its own indirect arguments inside that view.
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
run uses one counted multidraw call. The view retains its submission plan
while phase membership, model and mesh publication, authored LOD and bound
materials agree. Stock phase draws cover pending or
unsupported sources, forest coverage transactions and secondary views.
[Preparation and submission](../../../../vendor/bevy_pbr/src/render/mesh/deferred_static/gpu_scene.rs)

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
