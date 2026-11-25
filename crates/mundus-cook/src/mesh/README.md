# Mesh compilation

[mesh.rs](../mesh.rs) imports source mesh geometry, applies vertex ordering and LOD simplification, and writes the layout defined by [world mesh records](../../../mundus-world/src/mesh.rs). Skin influences follow the same vertex reorder. The cooker derives an outward-rounded animated pose envelope and uses the shared rig checks.

- [tangents.rs](tangents.rs) builds MikkTSpace frames from final LOD corners and splits incompatible mirrored frames without dropping attributes.
- [forest_lods.rs](forest_lods.rs) cooks reusable far geometry recipes for effective forest donors. [Forest LODs](forest_lods/README.md)
- [shadow.rs](shadow.rs) compiles exact and optional alternate rigid caster streams. [Caster compilation](shadow/README.md)
