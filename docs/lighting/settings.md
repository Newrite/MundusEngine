# Lighting settings

The viewer resolves Lighting quality on the main camera using the explicit `lighting` config first, then the editor user profile, then the winning VFS profile. The fallback preset is Low. The catalog is `settings/lighting-presets.json`, with defaults also built into the viewer. The editor exposes Low, Balanced, High and Custom. It applies supported edits immediately and saves a version 1 profile to `settings/lighting-quality.json`. A custom profile records its base and complete custom values. Reload evaluates capabilities again, including when an earlier profile records `last_applied`. Sun pose, radiometry, terrain, materials and local emitters remain authored world data. [Preset catalog](../../data/viewer-quality/settings/lighting-presets.json) · [Lighting block in a GI fixture](validation/gi/wall-hdr.json)

## Surface and volume controls

- **VBAO.** `lighting.ambient_occlusion` selects `low`, `medium`, `high` or `ultra` plus positive metric radius and thickness. Full resolution is default. Half resolution reconstructs using full-resolution depth and normals. It needs single-sample depth and at least five storage textures per shader stage. Inspect applied normal source, viewport, sample counts and rejection reason in editor or logs. Terrain uses the effect on ambient diffuse and sky terms, alongside independent material AO.
- **Contact shadows.** `lighting.contact_shadows` traces for participating lights using camera depth. The ray length is in (0, 2] m, thickness is positive and step count is 2–64. The result modulates direct light visibility.
- **Raster filtering.** An explicit `lighting.raster_shadow_filter` selects `gaussian` or `hardware_2x2`. The viewer exterior default applies when the field is absent. The editor reports the effective value. Use the held receiver/settings comparison when changing the policy. [Raster filter fixture](validation/settings/RASTER_FILTER.md)
- **Fog.** `lighting.volumetric_fog` is opt-in. Its main-eye sunlight path needs HDR perspective, disabled MSAA and an eligible shadowed sun or opted-in volumetric spotlight. It supports full, half and quarter internal resolution, 1–64 steps, metric distance, extinction, scattering albedo, anisotropy and a bounded local spotlight selection. Transparent water requires its explicit option. See the native fixture for effect combinations and fallback. [Fog validation](validation/volumetric-fog.md)
- **Point and spot lights.** The current VFS record `local-lights/<space>.json` version 2 supplies both arrays. IDs are unique within a space across both arrays. Lights author color, pose, intensity, range and shadow intent. Spots also supply cone angles and volumetric intent. An optional `local_spot_shadows` selector contains a depth allowance, ranking allowance, minimum residency, priority margin and fade policy. The optional fade waits for successful current physical map production before increasing visibility. [Spot fixture and controls](validation/local-spot.md)

## Ray and reflection paths

`ray_irradiance` enables bounded GPU probe-field GI and requires Vulkan ray queries and GPU timestamps. Paged and editor inputs have distinct coverage receipts. Unknown geometry and unsupported material or deformation states retain explicit unknown coverage. The six-lobe field is generation-scoped, and scene-linear receiver controls verify its contribution independently of environment fallback. The optional `ray_irradiance.direct_sun` pilot shares the authenticated AS and surface data for bounded main-eye opaque receivers. Loss of source, ray segment coverage or capability returns to raster shadow visibility. [GI fixtures](validation/gi/README.md) · [RT sun pilot](validation/rt-sun/README.md)

SSR and water use the renderer's effective view and compatible inputs. Water's planar view has independent demand, visibility and producer matrices. Its fallback remains available while a new view or allocation is pending. The optional scene cubemap probe consumes the authored `world/portal-lab/reflection-probe.json` and `settings/scene-reflections.json`. The current producer targets supported forward resident rooms, accumulates all six faces, filters the complete generation before publication, and withdraws on loss of owner, validity or age. When withdrawn, the view environment supplies fallback. Test with `cargo run --locked --release -p mundus-viewer --example scene-probe -- artifacts/scene-probe-control` on Vulkan, using a fresh output directory. [Scene probe fixture](../../data/scene-probe)

Native DLAA for the main eye uses `--features dlaa` and `"dlaa": true`. It requires supported RTX hardware, Vulkan, the NVIDIA headers/SDK, bindgen tooling and the matching runtime. Prefer the pinned dependency setup documented with the viewer build. Portal crossings reset main-eye history.


## Compact planar products

The optional compact planar donor uses `settings/compact-planar.json` and a matching `settings/compact-planar-hlod.json` recipe. In packed game the same derived cache service resolves effective placements under the ordered VFS mounts. Use a separate writable cache outside mounted sources. The ordinary SSR/environment fallback remains available while the donor is pending. `reuse_held_image` defaults false and reuses only a completed compatible producer generation.

```text
mundus-cook --placement-pages --authoring-provenance AUTHORING_DIR BASE_PACK
mundus-viewer --loose AUTHORING_DIR --editor EDITS_DIR --hlod-editor-base BASE_PACK --hlod-cache CACHE_DIR
mundus-viewer --pack BASE_PACK --pack MOD_PACK --hlod-cache CACHE_DIR
```

`--hlod-recipe-root RECIPE_DIR` supplies a separate development recipe layer. Use a current packed baseline from the same loose source for editor builds. The editor invalidates derived output from its placement journal and reports build/publication state. Compact planar's current donor is narrower than general multi-view forest HLOD. [Derived asset contract](acceptance.md#spatial-hlod-and-derived-asset-contract)
