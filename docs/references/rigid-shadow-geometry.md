# Rigid shadow geometry

An ordinary packed world cook also prewarms a sibling pack named `<base-pack>.shadow-geometry-v1`. The base world commits first. The optional prewarm uses independent atomic VFS transactions. A prewarm failure is reported separately. A cold reader can draw the source mesh immediately and can recover missing acceleration data on a worker. The loose authoring export emits editable source records.

The standalone command prewarms or retries the same compiler against a packed base and its current overlays.

```text
mundus-cook shadow-geometry <private-pack> <base-pack> [overlay-pack ...]
```

Later overlays win. Keep the private output in its own directory. Share it between application owners using the same source stack. Discover products by recipe key and retain the authored mount identity for other systems. A packaged product at its content key in the effective authored VFS takes precedence. A different source winner selects a new key automatically.

## Stream and identity

`mundus_world::shadow_geometry::ShadowLayout` classifies standard opaque and texture-masked base objects. The compiler projects every rigid authored Asset LOD into a compact stream. Every triangle retains its original order and winding. Vertices referenced by multiple indices share a slot when their consumed attribute bits match. Opaque vertices contain three little-endian position floats. Texture-masked vertices additionally contain both UV0 floats. Every level has a separate u32 triangle index array. Alpha textures, coverage cutoff, sampling, culling, and placement transforms continue to come from the current draw material and instance. Custom vertex displacement, wind, skinning, primitives and unsupported alpha shaders require the owning renderer's source raster path.

The v1 binary starts with the eight bytes `MCAST001`, the 32-byte BLAKE3 recipe digest, and one little-endian u32 compact vertex count per source LOD. Each tier follows in order, with interleaved vertices and then u32 indices. The source descriptor supplies index counts and geometric errors in local meters. The product key is `shadow-geometry/v1/<recipe-hex>.caster`. It covers the winning mesh payload digest, stride/layout, bounds, and all source tier counts and errors. The packed catalog authenticates product payload blocks during range reads. A checked source-body change conservatively changes the recipe for the whole mesh, including changes confined to an unused interleaved attribute. Maps used by stock PBR shading, current mask samples, camera, lights, placements, and GPU residency do not participate. A change to the compiler's output contract requires a new recipe/version and product regeneration.

## Worker ownership

Open one `mundus_cook::mesh::shadow::ShadowCompiler` for an immutable packed source revision. The compiler reads and validates that snapshot's world index. `ShadowRecipe::resolve` is also available to an existing owner of the matching validated mesh descriptors. Use `ShadowCache::beside` for ordinary output discovery, and `ShadowCache::open` with every authored root for private output isolation. Request only the mesh and layout combinations a consumer needs. Multiple references to a variant coalesce by recipe within a batch.

A worker with a live mesh descriptor can call `ShadowMeshSource::capture` with the effective VFS and an owned descriptor. Packed stacks pin the catalogs with zero mesh payload reads. Loose and mixed stacks read the one winning mesh into an immutable buffer, using a separate byte grant for capture. Both produce the same recipe key for identical source content. `ShadowCache::lookup_asset` and `reconcile_asset` share the bulk compiler's lookup and publication. The capture grant covers mesh payload bytes and the retained buffer. Budget packed verification scratch separately for mixed stacks. A later edit can leave a historical capture valid in the cache. Before installing it, compare the source revision and raw stock-tier fingerprint with `captured_tier_fingerprint`; a new capture of changed bytes selects the new key. A warm product can still require one loose source read to establish identity.

`ShadowCompiler::lookup` reads the header of an existing effective product. `ShadowProduct` retains its packed snapshot and exposes costed range reads per tier. `ShadowCompiler::reconcile` generates missing products within caller-provided aggregate source, header, staging and publication grants. Keep revocation sticky and check source generation before installing the result. Independent writers publish under the VFS lock. A superseded transaction may report `WouldBlock`, at which point the owner can reopen the store and retry. Previous content keys remain available for other immutable snapshots. A stopped worker can leave unreferenced physical shards, as in other VFS delta publications. The private cache may be rebuilt from its effective inputs.

This compiler reproduces the exact triangles of available source tiers. Further silhouette simplification, spatial aggregation, and the choice of a tier for a shadow view belong to their respective compilers and renderer consumers.

## Coastal offline verification

Two consecutive standalone runs against each pinned V8 source produced these receipts. Cold staging includes the private store marker. Packed source reads include integrity blocks that intersect a tier. Warm runs still inspect product headers.

| Packed Coastal source | Cold products | Cold source bytes | Cold staged bytes | Warm hits | Warm source / staged bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Original V8 | 22 | 5,849,424 | 698,436 | 22 | 0 / 0 |
| Expanded V8 | 3,125 | 737,844,432 | 290,809,688 | 3,125 | 0 / 0 |
