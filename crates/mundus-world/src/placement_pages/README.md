# Placement page publication and startup

[placement_pages.rs](../placement_pages.rs) owns the layout, descriptors and checks for cooked placement pages. A page belongs to a home cell and shard. Spatial overlap uses conservative geometry bounds, so page bounds can overlap adjacent cells. The V2 index records the placement-bound inputs of the bases used in that room. Material and resolved mesh LODs are independent of this proof. Individual reads check identity, extent, digest, cell membership and dependencies before exposing placements.

- [startup.rs](startup.rs) reads the packed startup settings and grants for placement discovery.
- [local_publish.rs](local_publish.rs) reconciles effective placement sources and publishes private per-space pages for editing and nearby runtime demand. [Private publication](local_publish/README.md)

The original scene and its shared mesh, skin and texture descriptors remain addressable. The pages add a separately readable representation for demand-driven placement loads.

## Addressing a placement by ID

Installed packages can register a stable `PlacementKey`. At startup [placement_projection.rs](../../../mundus-cook/src/placement_projection.rs) translates its winning operation into changes to the existing per-space publisher. Moving an adopted row removes its original address and inserts one target row. The [keyed locator](../keyed_placement_locator.rs) binds that key and its provider to the accepted page reader, physical row and row digest. Each locator bucket covers at most 128 local numbers from one origin package. Lookup reads at most one bucket and one placement page. Repacking a page also updates the locator entries of registered neighbors whose addresses shift. Readers keep the page and locator generations they opened. [Package declarations and commands](../../../../docs/records-installation.md#move-an-installed-placement-between-spaces)

The following room-local lookup also serves authored scene IDs that have no package key.

A prepared packed reader resolves the world's authored space and placement ID against the same effective content as the page stream. A found result includes the pose, base and bounds from its accepted geometry generation. A cell, shard, row ordinal or room entity can change while this key continues to identify the same placement.

The private publisher's locator refers to canonical pages. A per-ID mod can replace, move, add or remove a placement, and editing one member can shift its neighbors between effective shards. The reader therefore uses the checked winning override when present. Otherwise it reads one locator bucket and, on a hit, the canonical body named by that bucket. Publication of a successor catalogue leaves existing readers attached to their opened packed mounts. Loose and mixed stacks cannot supply this immutable authority.

Lookup preparation belongs to startup. A packed World with record bases checks each room's proof against the accepted native definitions. A geometry mismatch or missing cooked page index selects that room for preparation. The private key binds the room's canonical scene and effective placement-bound inputs. A change to RGB or world-local binding provenance reuses the same spatial authority, pages and locator. Mesh and texture backing are independently validated by the consumers whose products use them. Per-request disk access and decoding belong on a worker under a read grant. A missing ID and a winning removal are distinct successful answers. An unavailable index, failed read, or denied grant must be reported to the caller. The CLI probe prints discovery metadata counts and room proof and backing identities with canonical read and publication receipts. [Reproducible lookup probe](../../examples/README.md#stable-placement-id-lookup)
