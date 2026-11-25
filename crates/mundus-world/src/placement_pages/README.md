# Placement page publication and startup

[placement_pages.rs](../placement_pages.rs) owns the layout, descriptors and checks for cooked placement pages. A page belongs to a home cell and shard. Spatial overlap uses conservative geometry bounds, so page bounds can overlap adjacent cells. Individual reads check identity, extent, digest, cell membership and dependencies before exposing placements.

- [startup.rs](startup.rs) reads the packed startup settings and grants for placement discovery.
- [local_publish.rs](local_publish.rs) reconciles effective placement sources and publishes private per-space pages for editing and nearby runtime demand. [Private publication](local_publish/README.md)

The original scene and its shared mesh, skin and texture descriptors remain addressable. The pages add a separately readable representation for demand-driven placement loads.
