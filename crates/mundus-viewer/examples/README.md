# Viewer graphics fixtures

Run examples from the workspace root using
`cargo run --locked -p mundus-viewer --example NAME -- ARGS`. Inspect the
linked source for required inputs. GPU examples require an appropriate wgpu
adapter. Keep generated captures and reports under the ignored `artifacts/`.

## Lighting, reflections, and skinning

- [raster-irradiance](raster-irradiance/README.md) writes hardware-ray
  irradiance into the volume consumed by stock PBR and streamed terrain.
- [rtgi-reference.rs](rtgi-reference.rs) captures the Solari and DLAA
  reference. It requires the `rtgi-reference` Cargo feature.
- [scene-probe.rs](scene-probe.rs) checks publication and replacement of a
  scene cubemap.
- [ssr-history.rs](ssr-history.rs) checks reflection-history rejection using a
  [controlled donor shader](ssr_history/donor.wesl).
- [water-reflection.rs](water-reflection.rs) exercises screen-space, planar,
  and hybrid reflection rendering. [Run guide](water-reflection.md) ·
  [Validation helpers](water-reflection/README.md)
- [skinned_load.rs](skinned_load.rs) compares native skinned draw preparation
  across populations. [Run guide](skinned_load.md)

## Directional shadow validation

- [c3_tile_footprint.rs](c3_tile_footprint.rs) computes receiver footprint
  movement using flight records. [Coverage math](shadow_tile_replay/README.md)
- [c3_tile_pages.rs](c3_tile_pages.rs) replays page and texture receipts at a
  fixed Coastal pose. It requires the packed Coastal scene and the exact
  `placement-pages.csv` and `textures.csv` headers checked by the program.
  The replay counts observations and pending work. Use current flight
  verifiers for submission-correlated checks.
- [c3_tile_payload.rs](c3_tile_payload.rs) checks packed Coastal caster payload
  ranges for that same receiver footprint. Its cascade, grid and admission
  grants belong to the fixture.
- [c3_tile_lookup.rs](c3_tile_lookup.rs) checks atlas lookup and sampling
  against known depth values.
- [c3_tile_stage.rs](c3_tile_stage.rs) stages stock draw data and compares a
  cropped shadow tile against stock depth. [Stage fixture](tile_stage/README.md)
- [c3_tile_compact.rs](c3_tile_compact.rs) checks GPU compaction and depth
  replay from a cooked pack. [Compaction fixture](tile_compaction/README.md)
- [c3_tile_mixed.rs](c3_tile_mixed.rs) compares effective stock geometry with
  packed raster across mixed tiers. [Mixed-tier fixture](tile_mixed/README.md)
- [static_sun_overlay.rs](static_sun_overlay.rs) compares retained static
  command encoding with the stock C2 and C3 shadow path.

## Static G-buffer validation

- [static_color_lod.rs](static_color_lod.rs) verifies a resident mesh and
  material swap across deferred phases without changing the static scene owner.
  Run `static_color_lod opaque` and `static_color_lod mask`, then repeat with
  `MUNDUS_STATIC_GPU_SCENE=direct`. The fixture requires a Vulkan adapter with
  pipeline statistics. Camera pixels check geometry, color and alpha coverage.
  A hardware query identifies the phase that issued the masked fragments.
