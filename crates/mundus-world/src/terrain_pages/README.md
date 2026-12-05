# Terrain pages and overview tiles

[terrain_pages.rs](../terrain_pages.rs) defines page keys, layout, codecs and source hashes. [terrain.rs](../terrain.rs) provides the canonical authoring grid. A page covers at most 16×16 cells. Fine pages keep the original triangles and coarse pages reduce their interiors while retaining the fine perimeter. Boundary normals sample the canonical neighboring heights across pages.

- [topology.rs](topology.rs) owns triangulation and the stitch strips between resolutions.
- [overview.rs](overview.rs) navigates the overview address hierarchy, clipping partial tiles to the terrain extent.
- [tiles.rs](tiles.rs) builds and checks overview payloads. A stitch mask changes indices while all masks share one vertex payload and VFS key.
- [products.rs](products.rs) maps each runtime product to independent height and paint inputs. The geometry proof includes the neighboring heights and coordinate spans used for normals. The paint proof uses the categorical values at retained vertices.
- [snapshot.rs](snapshot.rs) exposes bounded terrain geometry to derived product builders.
- [tests.rs](tests.rs) checks page geometry, seams, source hashes, and codec rejection. [Tile tests](tests/README.md)

Pages and tiles encode height, XYZ normal, and material in little-endian form. The checked layout supplies XZ positions and valid topology.

[Installed terrain preparation](../../../mundus-cook/src/terrain_prepare.rs) compares height and paint source partitions before resolving exact product dependencies. It reuses unchanged channel data and publishes a new combined page body only when its bytes change. Game and Editor mount this private cache for the selected World before streaming. The offline cook checks its combined page cache first and uses the same component recipe on a miss.
