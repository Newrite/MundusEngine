# Terrain pages and overview tiles

[terrain_pages.rs](../terrain_pages.rs) defines page keys, layout, codecs and source hashes. [terrain.rs](../terrain.rs) provides the canonical authoring grid. A page covers at most 16×16 cells. Fine pages keep the original triangles and coarse pages reduce their interiors while retaining the fine perimeter. Boundary normals sample the canonical neighboring heights across pages.

- [topology.rs](topology.rs) owns triangulation and the stitch strips between resolutions.
- [overview.rs](overview.rs) navigates the overview address hierarchy, clipping partial tiles to the terrain extent.
- [tiles.rs](tiles.rs) builds and checks overview payloads. A stitch mask changes indices while all masks share one vertex payload and VFS key.
- [snapshot.rs](snapshot.rs) exposes bounded terrain geometry to derived product builders.
- [tests.rs](tests.rs) checks page geometry, seams, source hashes, and codec rejection. [Tile tests](tests/README.md)

Pages and tiles encode height, XYZ normal, and material in little-endian form. The checked layout supplies XZ positions and valid topology.
