# Placement page publication and startup

[placement_pages.rs](../placement_pages.rs) owns the layout, descriptors and checks for cooked placement pages. A page belongs to a home cell and shard. Spatial overlap uses conservative geometry bounds, so page bounds can overlap adjacent cells. Individual reads check identity, extent, digest, cell membership and dependencies before exposing placements.

- [startup.rs](startup.rs) reads the packed startup settings and grants for placement discovery.
- [local_publish.rs](local_publish.rs) reconciles effective placement sources and publishes private per-space pages for editing and nearby runtime demand. [Private publication](local_publish/README.md)

The original scene and its shared mesh, skin and texture descriptors remain addressable. The pages add a separately readable representation for demand-driven placement loads.

## Addressing a placement by ID

A prepared packed reader resolves the world's authored space and placement ID against the same effective content as the page stream. The returned record contains the current pose and base. A cell, shard, row ordinal or room entity can change while this key continues to identify the same placement.

The private publisher's locator refers to canonical pages. A per-ID mod can replace, move, add or remove a placement, and editing one member can shift its neighbors between effective shards. The reader therefore uses the checked winning override when present. Otherwise it reads one locator bucket and, on a hit, the canonical body named by that bucket. Publication of a successor catalogue leaves existing readers attached to their opened packed mounts. Loose and mixed stacks cannot supply this immutable authority.

Lookup preparation belongs to startup. Per-request disk access and decoding belong on a worker under a read grant. A missing ID and a winning removal are distinct successful answers. An unavailable index, failed read, or denied grant must be reported to the caller. [Reproducible lookup probe](../../examples/README.md#stable-placement-id-lookup)
