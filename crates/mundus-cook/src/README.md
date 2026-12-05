# Cooker implementation

- [main.rs](main.rs) owns CLI dispatch, temporary staging, validated payload copies, and loose or packed publication. [lib.rs](lib.rs) exposes reusable native compilers and staging, and rejects obsolete recipe versions before decoding the current schema.
- [records.rs](records.rs) opens the shared package profile. [records/surfaces.rs](records/surfaces.rs) prepares the native catalogue from WorldIndex v10 bindings, typed authoring inputs and checked resource backing. The ordinary cook and installer resolve the Records profile before reading scenes. The pack carries the canonical header and the MSF7 catalogue as separate resources.
- [cache.rs](cache.rs) stores verified products under source-content keys. The [world cook](../../mundus-world/src/authoring/README.md) owns source validation and the keys for scene and terrain products.
- [resources.rs](resources.rs) resolves independent Model and Image exports against the accepted package mounts. Private GLB image references stay in the winning model's physical mount. [resource_import.rs](resource_import.rs) prepares static GLB meshes by material slot and builds PNG mip chains within the startup host-memory grant. The packed cache checks metadata, each slot's geometry, and mip receipts before projecting descriptors into the runtime catalogue. Model bounds enclose the slot meshes.
- [source_provenance.rs](source_provenance.rs) records source identities as the cooker reads them for later editor validation.
- [texture.rs](texture.rs) cooks base color with linear-light, alpha-weighted filtering, normal XY with vector renormalization, and metallic/roughness as linear channels. The [world layout](../../mundus-world/src/texture.rs) supplies exact byte ranges.
- [mesh.rs](mesh.rs) converts source meshes, derives LODs and writes checked binary assets. [Mesh compilers](mesh/README.md)
- [forest_world.rs](forest_world.rs) assembles and verifies forest-enabled placement packs from the effective source.
- [hlod.rs](hlod.rs) builds and verifies native HLOD products. [Forest and HLOD compilers](hlod/README.md)
- [hlod_command.rs](hlod_command.rs) loads a recipe and dispatches HLOD publishing. [forest_canopy_command.rs](forest_canopy_command.rs) prepares inputs for canopy products and can limit the request to one node.
- [sun_horizon.rs](sun_horizon.rs) stages independent terrain-cell certificates, either for one cell or a batch. Bake correctness and source keys belong to [mundus-world](../../mundus-world/src/sun_horizon/README.md).
