# Shadow LODs and directional tiles

[shadow_lod.rs](../shadow_lod.rs) selects prepared rigid caster geometry for physical shadow views and integrates with Bevy shadow queues. A packed atlas can seed a current view only after physical depth, source generation, and caster membership are verified. Consumers independently validate the current stock writers.

The main C3 pass can select authored geometry for an opaque rigid draw with one model row. The physical texel budget covers the transform-scaled error of both tiers. A compatible stock allocation can draw immediately. Packed game startup seals the compact products for the effective forest roster. The runtime reads the demanded tiers and falls back to ready stock geometry if a sealed product becomes unavailable. The compact caster owner can still compile other demanded recipes from certified source bytes. A seeded layer and the cadence depth history retain their existing authority.

Game and Editor seal supported compact layouts of package-registered models during startup. The sealed product holds its immutable pack and validated tier ranges. A view acquires the required tier from that product after the ordinary mesh generation becomes current. The caster recipe uses the mesh payload and layout selected by the effective alpha mode. RGB-only texture changes preserve the compact product. A warm product can be admitted without compiler scratch. If a cold recipe exceeds the host grant, that layout keeps stock coverage and reports `compact_registered_caster_skipped`. The startup receipt `compact_registered_casters` reports builds, reuse, and source and staged bytes. `prepared compact caster geometry` and `compact caster geometry bound` report acquisition and upload separately.

## Stock geometry and diagnostics

- [local.rs](local.rs) selects independent LODs for point faces and spot slices.
- [near_receiver.rs](near_receiver.rs) refines a bounded, current opaque roster near the primary C3 receivers.
- [products.rs](products.rs) prepares compact caster geometry for local lights and observed stock draws.
- [depth_probe.rs](depth_probe.rs) coordinates native depth observations. [Depth probe modules](depth_probe/README.md).

## Caster inputs and tile construction

- [tile_payload.rs](tile_payload.rs) resolves caster keys, alpha, and geometry from the validated placement source.
- [tile_geometry.rs](tile_geometry.rs) validates rigid vertex inputs and computes outward affine bounds.
- [tile_arena.rs](tile_arena.rs) plans shared immutable world-space caster buffers.
- [tile_upload.rs](tile_upload.rs) stages the caster arena and complete alpha chains.
- [tile_transfer.rs](tile_transfer.rs) limits copy admission and outstanding staging.
- [tile_draws.rs](tile_draws.rs) assembles tile draws from caster ranges.
- [tile_coverage.rs](tile_coverage.rs) computes conservative receiver demand and invalidation on the fixed grid. [Coverage tests](tile_coverage/README.md).
- [tile_pages.rs](tile_pages.rs) tracks source page coverage and admits tile work against the current catalog. [Catalog tests](tile_pages/README.md).
- [tile_crop.rs](tile_crop.rs) derives an integer-aligned crop for an orthographic depth projection.
- [tile_pipeline.rs](tile_pipeline.rs) creates GPU compaction and depth pipelines used by the proof and viewer.
- [tile_producer.rs](tile_producer.rs) renders admitted warmed caster ranges into an independently owned depth array.
- [tile_timing.rs](tile_timing.rs) measures GPU work for staged tile chunks.
- [tile_export.rs](tile_export.rs) exports completed D32 depth and writes native raster provenance for authentication on restore.

## Atlas, restoration, and current views

- [tile_atlas.rs](tile_atlas.rs) owns private slots and generation-checked receiver metadata. [Atlas tests](tile_atlas/README.md).
- [tile_atlas_gpu.rs](tile_atlas_gpu.rs) owns physical texture allocation and submission completion.
- [tile_receiver.rs](tile_receiver.rs) encodes fenced lookup tables for a submission.
- [tile_restore.rs](tile_restore.rs) authenticates and restores packed depth and lends the receiver binding. [tile_restore_c2.rs](tile_restore_c2.rs) maintains the independently verified C2 working set.
- [tile_runtime.rs](tile_runtime.rs) coordinates cooked caster warm-up. [tile_runtime_early.rs](tile_runtime_early.rs) offers certified fixed-sun depth before stock queueing. [tile_runtime_early_c2.rs](tile_runtime_early_c2.rs) joins valid C2 recipients to that offer.
- [tile_runtime_authority.rs](tile_runtime_authority.rs) tracks live draw authority for the packed writer domain. [tile_group_proofs.rs](tile_group_proofs.rs) builds and revalidates exact cooked membership against current draws.
- [tile_selected.rs](tile_selected.rs) defines an observed stock cohort for a private opaque tile writer. [tile_runtime_selected.rs](tile_runtime_selected.rs) coordinates that producer and its submission offer.
- [tile_runtime_optics.rs](tile_runtime_optics.rs) arms reversible comparisons only after a current overlay records. [tile_optics.rs](tile_optics.rs) computes receiver bounds and guards for those comparisons.
