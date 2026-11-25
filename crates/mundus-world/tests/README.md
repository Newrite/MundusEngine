# World integration tests

- [portal_lab.rs](portal_lab.rs) covers world and scene validation, traversal geometry, editor transactions, and cooking with the original demo.
- [placement_overrides.rs](placement_overrides.rs) checks mod precedence and validated source changes against loose and packed layers.
- [environment.rs](environment.rs) checks environment validation and authoring.
- [grass_patch_index.rs](grass_patch_index.rs) checks indexed overlap against direct scanning.
- [mesh.rs](mesh.rs), [skin.rs](skin.rs), and [texture.rs](texture.rs) verify binary layouts, checked ranges, and rig or mip validation.

Unit tests close to [source modules](../src/README.md) cover internal formats and algorithms.
