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

## Native indirect draw identity

Build the fixtures with `cargo build --locked --release -j 2 -p mundus-viewer --example stock_indirect_identity --example packed_indirect_identity --example packed_directional_identity`.
Run the binaries from the repository root after the build exits, with the
same physical adapter selected on DX12 and Vulkan.

- [stock_indirect_identity.rs](stock_indirect_identity.rs) reads both
  indexed and non-indexed stock Bevy argument buffers, the live count tables,
  consumed ranges, and matching offscreen identities. Run
  `stock_indirect_identity dx12 --check` and
  `stock_indirect_identity vulkan --check`. Both arms enable indirect-call
  validation.
- [packed_indirect_identity.rs](packed_indirect_identity.rs) renders two
  materials from different ranges of one shared model page through the
  main deferred path and verifies a selected mesh and material LOD on one
  of those ranges. Run `packed_indirect_identity dx12 counted` and
  `packed_indirect_identity vulkan counted`. Enable
  `bevy_core_pipeline::gbuffer_work=debug` in `RUST_LOG` to verify actual
  counted dispatch. Repeat with `MUNDUS_STATIC_GPU_SCENE=direct` and the
  `direct` argument to check the pooled-direct fallback.

- [packed_directional_identity.rs](packed_directional_identity.rs) samples
  physical C2 depth and captures the actual run commands as caster membership
  changes. Run `packed_directional_identity vulkan counted` and
  `packed_directional_identity dx12 direct-sequence`. The DX12 run also
  passes with `--validation-off`. Set `MUNDUS_STATIC_GPU_SCENE=direct` and
  use `ordinary-direct` for the same-scene direct control.

## Local shadow view reentry

- [shadow_view_reentry.rs](shadow_view_reentry.rs) audits stock GPU
  preprocessing jobs and bind groups every frame while a point or spot light
  leaves and re-enters a retained local-shadow view, with an unaffected control
  light. Build it with the other native fixtures, then run
  `shadow_view_reentry dx12|vulkan baseline|candidate|fixed [point|spot] [indirect-camera|direct-camera]`.
  `baseline` records orphaned jobs/groups and quarantines them before graph
  execution; `candidate` injects the reset in the example only; `fixed` requires
  the production reset. Acceptance requires zero nonempty orphan keys, no
  metadata index shared by two views, current resumed work from its first
  frame, and projection-derived depth for both lights. `NoIndirectDrawing`
  covers the main camera only, so `direct-camera` is not a direct-shadow
  control. Metal is unavailable on the Windows test host.

## Morph descriptor and history

- [morph_descriptor_identity.rs](morph_descriptor_identity.rs) drives storage
  morphs with GPU-built instances through real color, depth and motion-vector
  readbacks: late mesh arrival, an ordinary non-morph control, live animated
  history, forced previous-offset cases (`u32::MAX`, offset at the end of the
  previous storage, span one short), hiding and re-entry. It has no mode
  argument; run `morph_descriptor_identity dx12|vulkan` against both the
  unfixed and the fixed renderer. The previous pose after a hidden stage has no
  `HAS_PREVIOUS_MORPH` pipeline key, so its first reveal carries real morph
  motion rather than the forced-offset zero.