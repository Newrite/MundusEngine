# Rigid shadow geometry

The [world format](../../crates/mundus-world/src/shadow_geometry.rs) owns validation and the [cooker compiler](../../crates/mundus-cook/src/mesh/shadow.rs) owns derived products. See [shadow status](../lighting/shadows.md) for deployment and native measurements.

An ordinary packed world cook also prewarms a sibling pack named `<base-pack>.shadow-geometry-v2`. The base world commits first. The optional prewarm uses independent atomic VFS transactions. A prewarm failure is reported separately. A cold reader can draw the source mesh immediately and can recover missing acceleration data on a worker. The loose authoring export emits editable source records.

The standalone command prewarms or retries the same compiler against a packed base and its current overlays.

```text
mundus-cook shadow-geometry <private-pack> <base-pack> [overlay-pack ...]
```

Later overlays win. Keep the private output in its own directory. Share it between application owners using the same source stack. Discover products by recipe key and retain the authored mount identity for other systems. A packaged product at its content key in the effective authored VFS takes precedence. A different source winner selects a new key automatically.

## Stream and identity

`mundus_world::shadow_geometry::ShadowLayout` classifies standard opaque and texture-masked base objects. The compiler projects every rigid authored Asset LOD into a compact stream. Every triangle retains its original order and winding. Vertices referenced by multiple indices share a slot when their consumed attribute bits match. Opaque vertices contain three little-endian position floats. Texture-masked vertices additionally contain both UV0 floats. Every level has a separate u32 triangle index array. Alpha textures, coverage cutoff, sampling, culling, and placement transforms continue to come from the current draw material and instance. Custom vertex displacement, wind, skinning, primitives and unsupported alpha shaders require the owning renderer's source raster path.

The current binary starts with the eight bytes `MCAST002`, the 32-byte BLAKE3 recipe digest, and one little-endian u32 compact vertex count per source LOD. A 12-byte generated record follows with u32 vertex and index counts and an f32 certified surface error in local metres. All-zero generated fields record a completed recipe with only exact tiers. The compact exact tiers follow in source order, then the generated tier when present. Every tier stores interleaved vertices followed by u32 indices. The source descriptor supplies index counts and errors for the exact tiers.

The product key `shadow-geometry/v2/<recipe-hex>.caster` covers the winning mesh payload digest, stride/layout, bounds, and all source tier counts and errors. The packed catalog authenticates product payload blocks during range reads. GPU backing can share the fingerprint of the effective product payload across source handles, with a separate binding for each tier and layout. This includes overrides that supply different bytes under the same recipe key. A checked source-body change conservatively changes the recipe for the whole mesh, including changes confined to an unused interleaved attribute. The recipe is independent of materials, cameras, lights, placement and residency. Old product stores require regeneration with the current compiler.

## Worker ownership

Open one `mundus_cook::mesh::shadow::ShadowCompiler` for an immutable packed source revision. The compiler reads and validates that snapshot's world index. `ShadowRecipe::resolve` is also available to an existing owner of the matching validated mesh descriptors. Use `ShadowCache::beside` for ordinary output discovery, and `ShadowCache::open` with every authored root for private output isolation. Request only the mesh and layout combinations a consumer needs. Multiple references to a variant coalesce by recipe within a batch.

A worker with a live mesh descriptor can call `ShadowMeshSource::capture` with the effective VFS and an owned descriptor. Packed stacks pin the catalogs with zero mesh payload reads. Loose and mixed stacks read the one winning mesh into an immutable buffer, using a separate byte grant for capture. Both produce the same recipe key for identical source content. `ShadowCache::lookup_asset` and `reconcile_asset` share the bulk compiler's lookup and publication. The capture grant covers mesh payload bytes and the retained buffer. Budget packed verification scratch separately for mixed stacks. A later edit can leave a historical capture valid in the cache. Before installing it, compare the source revision and raw stock-tier fingerprint with `captured_tier_fingerprint`; a new capture of changed bytes selects the new key. A warm product can still require one loose source read to establish identity.

`ShadowCompiler::lookup` reads the header of an existing effective product. `ShadowProduct` retains its packed snapshot and exposes costed range reads per tier. `ShadowWork::for_asset` supplies source, header, staging and compiler scratch bounds for a recipe. Capture buffers and the VFS publication grant are supplied by the caller. Keep revocation sticky and check source generation before installing the result. Independent writers publish under the VFS lock. A superseded transaction may report `WouldBlock`, at which point the owner can reopen the store and retry. Previous content keys remain available for other immutable snapshots. A stopped worker can leave unreferenced physical shards, as in other VFS delta publications. The private cache may be rebuilt from its effective inputs.

## Generated rigid tier

An opaque rigid asset with one Asset LOD may receive a generated position stream. Meshoptimizer 0.6.2 proposes a half-triangle alternate from the exact welded LOD0, with open borders locked. The compiler requires a reduction of at least one quarter of the source triangles and fewer backing bytes. It verifies both surface directions with a bounded triangle BVH query. Each accepted triangle patch has distances bounded to one similarly oriented target triangle, including throughout the patch interior. Exceeding the quality or work bound keeps the exact tiers. Header reuse covers both outcomes.

The cooker reports source and generated triangles, the certified upper surface error, and the meshoptimizer metric separately. View selection interprets the upper bound through the current light projection and caster transform. Receiver depth and images remain the evidence for holes, thickness and grazing-light stability. Masked rigid assets maintain exact position and UV streams for authored tiers, with stock mask sampling and culling.

The viewer has separate `exterior_shadows` error allowances for directional and local geometry, `directional_lod_error_texels` and `local_lod_error_texels`. Both default to 0.5 texels. The current physical projection and the placement group's maximum scale convert the certificate to the allowed error. A compatible ready stream is shared across consumers. During preparation, each pass retains its current compatible geometry. A committed exact depth seed keeps its exact raster contract. Other exact witnesses check whether the live draw has a generated tier before consuming a stock-geometry certificate.

## Historical Coastal V1 verification

The V1 compiler recorded two consecutive standalone runs against each then-pinned World V8 source. Treat these as V1 I/O controls. See `git show 759490e1:docs/references/rigid-shadow-geometry.md`. Cold staging includes the private store marker. Packed source reads include integrity blocks that intersect a tier. Warm runs still inspect product headers.

| Packed Coastal source | Cold products | Cold source bytes | Cold staged bytes | Warm hits | Warm source / staged bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Original V8 | 22 | 5,849,424 | 698,436 | 22 | 0 / 0 |
| Expanded V8 | 3,125 | 737,844,432 | 290,809,688 | 3,125 | 0 / 0 |
