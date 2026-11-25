# Planar reflection

[water.rs](../water.rs) owns one horizontal plane per main eye and the linked mirror target. The ordinary water receiver samples an opaque export written earlier in the same render graph. Old targets retire after extraction and GPU asset removal.

`exterior_water.screen_reflections` and `exterior_water.planar_height_meters`
enable independent sources for an HDR camera with `exterior_atmosphere`.
Screen-space confidence takes priority, passing the remaining weight to the
planar sample and the environment. A planar view is scoped to its room and
clips below the water plane. An opaque export must match the current camera,
target and generation. Its positive depth distinguishes a black donor from a
missing sample. [Viewer settings](../../config.rs)

`screen_history` filters opaque hit radiance using the previous valid export.
Depth, color and projection checks reject stale history. Frame discontinuity,
incompatible camera state or a denied reservation leaves the current export
available for SSR. Object motion vectors are unavailable to this path.

`planar_surface_shadows` bounds directional shadow raster to the mirror's
receiver footprint. `planar_donor_bounds_us` optionally narrows this using
prepared opaque and masked mesh receivers. Unknown draw bounds, incompatible
shadow modes and an exhausted time budget fall back to broader coverage.
`planar_mesh_lods` allows prepared resident LODs for the reflected view, using
projected error and current draw bindings across depth, G-buffer and color.
An explicit viewer setting takes precedence over `settings/planar-mesh-lods.json`.

- [view_lods.rs](view_lods.rs) publishes prepared geometry LOD choices for the mirror and revokes obsolete assets.
- [cache.rs](cache.rs) reads the compact donor recipe and prepares a disk-backed donor for the configured placement group.
- [compact.rs](compact.rs) owns compact donor eligibility and sun inputs for the main eye. SSR and probe fallback live in the water shader. [Compact donor upload](compact/README.md).

[Water reflection fixtures](../../../examples/water-reflection.md) · [Coastal fixture inputs](../../../../../data/README.md#opt-in-coastal-regression-inputs)
