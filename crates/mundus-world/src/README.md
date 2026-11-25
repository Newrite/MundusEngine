# World implementation

- [lib.rs](lib.rs) exposes shared types and checked versioned JSON encoding. The index and scene formats live in [records.rs](records.rs), including asset reference validation and bounds.
- [authoring.rs](authoring.rs) owns the editable view, undo and redo, and sparse user-layer application shared with [world cooking](authoring/README.md).
- [portal.rs](portal.rs) owns portal poses and intersections. Endpoints face +Z into their own spaces. Mapping applies destination × Y half-turn × inverse(source). A segment ending exactly on the plane crosses on the next movement into −Z. Traversal readiness and frequency belong to the caller.
- [terrain.rs](terrain.rs) owns the canonical XZ grid and brush edits. Surface queries interpolate the authored triangles on published coordinates, with the first winding vertex winning tied material weights. [Terrain pages](terrain_pages/README.md) derive bounded geometry and serve the same queries from cooked data.
- [placement_pages.rs](placement_pages.rs) reads and writes independently addressable placement pages. [Placement pages](placement_pages/README.md) explains packed startup, lookup and editor-local publication. [placement_overrides.rs](placement_overrides.rs) reconciles winning per-placement mod records before page or HLOD consumers use them.
- [mesh.rs](mesh.rs) defines rigid and skinned mesh ranges. The fixed vertex prefix is position, normal, and UV. Tangent data, when present, precedes skin influences. [skin.rs](skin.rs) owns rig and rest/animated palette contracts. [Rig decoding](skin/README.md)
- [texture.rs](texture.rs) defines tight mip-chain layout and mip-tail ranges by format. Image interpretation during import belongs to the [cooker](../../mundus-cook/src/README.md).
- [environment.rs](environment.rs) checks sun, water, and grass records in space-local coordinates. Sun direction describes light travel. [grass_patch_index.rs](grass_patch_index.rs) provides indexed overlap queries. [local_lights.rs](local_lights.rs) owns the optional authored point and spot light record.
- [lod_categories.rs](lod_categories.rs) checks authored classification of base assets. [HLOD](hlod/README.md) owns shared spatial hierarchy, source proof, and product bindings.
- [shadow_atlas.rs](shadow_atlas.rs) defines derived fixed-sun depth tile catalogs and verifies their input and policy identity. [Atlas tests](shadow_atlas/README.md)
- [shadow_geometry.rs](shadow_geometry.rs) owns light-independent rigid caster layouts and source checks against packed mesh data. [Caster sources](shadow_geometry/README.md)
- [sun_horizon.rs](sun_horizon.rs) owns the packed-room remote solar visibility certificate and its invalidation inputs. [Horizon bake](sun_horizon/README.md)
