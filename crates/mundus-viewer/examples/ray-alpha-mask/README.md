# Ray queries on a streamed Coastal foliage mask

Run from the workspace with an existing cooked Coastal Highlands pack. The first command exercises the VFS, real geometry LOD and texture-tail decoding. The second additionally runs the seven headless Vulkan ray-query states.

```powershell
cargo run --locked -p mundus-viewer --example ray-alpha-mask -- F:/MundusEngine/local-data/coastal-highlands/pack-continental-grounded coast-spruce-crown --inputs-only
cargo run --locked -p mundus-viewer --example ray-alpha-mask -- F:/MundusEngine/local-data/coastal-highlands/pack-continental-grounded coast-spruce-crown
```

The example selects four points inside a real spruce-crown triangle from mesh LOD 0. They cover every combination of open and solid at world mips 0 and 2. Both runs print the selected asset keys, source primitive IDs and indices, interpolated UVs and independent bilinear CPU alpha. Only the native run checks hardware intersections, texture filtering, and readiness.

## Traversal and residency

The nonopaque indexed BLAS contains two faces in a different order from the authored mesh. A second opaque instance places the chosen face 0.02 local units behind the first. Each ray traverses real triangles and reconstructs UV0 using the candidate primitive's indices and barycentrics. Mask materials in the viewer use a base alpha of 1 and the authored cutoff. A passing sample commits the candidate. An aperture continues through to the solid blocker. A reverse ray reaches the blocker first.

The shared raster texture constructor takes the VFS RGBA8 mip-tail bytes and produces an sRGB image. The ray shader reads alpha from its existing render-ready texture view with its existing sampler. Its explicit mip 0 is the finest available in the chosen tail. The CPU comparison uses bilinear clamp-to-edge, including an out-of-bounds offset as an addressing control. Raster screen derivatives can choose a different mip from an explicit ray sample.

One real upload is withheld while the first native queries run. A request for the new generation then makes the prior binding unknown, even when its old physical texture is available. After the upload, queries use the coarse texture. Two independent controls submit a wrong image at the expected revision and the correct image at a stale revision. The example finally republishes the retained fine handle under a fresh generation. Unknown mask candidates temporarily commit so a closer opaque hit can supersede them. A winning unknown hit yields zero validity. Both acceleration structures remain resident across these transitions.

## Inputs for the viewer producer

Use the instance/geometry identity to select a material and the triangle's local index base, vertex base and UV0 buffer. Share the same position/index ordering used to build the BLAS, including the geometry's first-index offset. A material needs its base alpha, cutoff, texture handle, requested generation and render-ready generation. Bind a texture only while the resident identity matches. Keep the existing streamer responsible for resident bytes and retirement. Schedule BLAS build inputs, UV/index storage, acceleration structures and scratch by bytes.

This single-material dispatch binds one texture view and sampler. A dispatch that indexes different D2 views per ray requires `TEXTURE_BINDING_ARRAY` and `SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING` and sufficient requested `max_binding_array_elements_per_shader_stage`. Unfilled bindings also require `PARTIALLY_BOUND_BINDING_ARRAY` or valid filler views. One scalar sampler suffices for materials with the same sampling policy. Distinct sampler arrays also consume `max_binding_array_sampler_elements_per_shader_stage`. Query and request actual device limits when sizing tables. These descriptor limits constrain dispatch construction independently of texture and geometry byte budgets.

The fixture owns its two small BLASes, TLAS, geometry inputs, query and readback buffers. It prints logical buffer sizes and allocator-reported resources where available. Two retained raster tails permit the return transition. The RT dispatch allocates no second copy of their texels. Scene-wide material tables, ray footprints and viewer scheduling are outside this fixture's measurement.

## Observed Coastal result

On an RTX 4070 with NVIDIA 621.14 and Vulkan, all 35 readbacks passed. Source faces 22 and 0 mapped to BLAS primitive 0 and 1, respectively. At cutoff 0.45 the four fine/coarse GPU alpha pairs were 0/0, 0.050782/0.534463, 0.785153/0.198505 and 0.785153/0.537957. The largest difference from the CPU bilinear reference was 0.001455. A one-period offset on both axes returned clamped corner alpha 0 for every sample. The front mask and rear blocker returned local hit distances 0.01 and 0.03. Every reverse-side control returned a valid opaque hit at 0.01, including while the requested mip had no render asset.

The raster allocator reported 1,400,320 bytes for the fine tail and 89,968 for the coarse tail. The two mask/blocker BLASes used 2,560 bytes each and the TLAS used 2,304. Full LOD0 position and UV0 buffer allocations were 43,472 and 28,800 bytes. The six-index subset allocated 384 bytes. These are retained labeled resources in this fixture, excluding driver reservations, unnamed allocations and transient build scratch. Concurrent CPU compilation was present during the correctness run.
