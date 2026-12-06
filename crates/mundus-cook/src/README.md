# Cooker implementation

- [main.rs](main.rs) owns CLI dispatch, temporary staging, validated payload copies, and loose or packed publication. [lib.rs](lib.rs) exposes reusable native compilers and staging, and rejects obsolete recipe versions before decoding the current schema.
- [records.rs](records.rs) opens the shared package profile. [records/surfaces.rs](records/surfaces.rs) prepares the native catalogue from WorldIndex v10 bindings, typed authoring inputs and checked resource backing. The ordinary cook and installer resolve the Records profile before reading scenes. The pack carries the canonical header and the MSF8 catalogue as separate resources.
- [spatial_graph.rs](spatial_graph.rs) pins the installed WorldKey's asset header in its origin package and projects accepted Space, Portal and environment definitions. New rooms keep key-derived addresses. Their optional scene payload stays at a scoped source address until the page writer needs it. The raw header's existing mesh, texture and base descriptors keep their order and content.
- [placement_input.rs](placement_input.rs) resolves installed package placement sections in Records load order. Each manifest selects its own mount and key. The loader bounds the input and decodes one full operation at a time, checking shared ID allocation, origin dependencies, and winning ObjectDefinition links. The installed Editor can retain an index of all accepted operations from this same traversal. The
  [installed writer](records/installation/authoring/placements.rs) validates
  a replacement against the accepted package receipts and uses the same
  resolver, checking edited references even under a later winner. It stages
  one row change in the declared section and commits it atomically under the
  package writer lock.
- [terrain_input.rs](terrain_input.rs) resolves signed cells, height samples and paint samples independently in Records load order. It feeds checked terrain fields to [terrain_prepare.rs](terrain_prepare.rs) and retains the writable package's exact contributions for editor saves.
- [cache.rs](cache.rs) stores verified products under source-content keys. The [world cook](../../mundus-world/src/authoring/README.md) owns source validation and the keys for scene and terrain products.
- [resources.rs](resources.rs) resolves independent Model and Image exports against the accepted package mounts. Private GLB image references stay in the winning model's physical mount. [resource_import.rs](resource_import.rs) prepares static GLB meshes by material slot and builds PNG mip chains within the startup host-memory grant. The packed cache checks metadata, each slot's geometry, and mip receipts before projecting descriptors into the runtime catalogue. Model bounds enclose the slot meshes.
- [source_provenance.rs](source_provenance.rs) records source identities as the cooker reads them for later editor validation.
- [texture.rs](texture.rs) cooks base color with linear-light, alpha-weighted filtering, normal XY with vector renormalization, and metallic/roughness as linear channels. The [world layout](../../mundus-world/src/texture.rs) supplies exact byte ranges.
- [mesh.rs](mesh.rs) converts source meshes, derives LODs and writes checked binary assets. [Mesh compilers](mesh/README.md)
- [forest_world.rs](forest_world.rs) assembles and verifies forest-enabled placement packs from the effective source.
- [hlod.rs](hlod.rs) builds and verifies native HLOD products. [Forest and HLOD compilers](hlod/README.md)
- [hlod_command.rs](hlod_command.rs) loads a recipe and dispatches HLOD publishing. [forest_canopy_command.rs](forest_canopy_command.rs) prepares inputs for canopy products and can limit the request to one node.
- [sun_horizon.rs](sun_horizon.rs) stages independent terrain-cell certificates, either for one cell or a batch. Bake correctness and source keys belong to [mundus-world](../../mundus-world/src/sun_horizon/README.md).
