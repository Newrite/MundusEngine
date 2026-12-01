# Mesh streaming

[geometry.rs](../geometry.rs) owns mesh LOD admission, preparation, publication,
and reclamation. Placement draws hold prepared bindings for the relevant view.
The mesh owner validates current source and render readiness before reuse.
[Placement draws](../stream/README.md) · [Shared memory](../memory/README.md)

Visible coarse coverage gets first use of mesh intake. The CPU and renderer
queues overlap under shared memory leases, with time allowances for read
submission and ready handoffs. A worker can prepare multiple small meshes
between updates. A static LOD of up to 64 KiB with no paired-index
certificate decodes on its reading worker to avoid a second queue hop. Larger
LODs, skinned LODs, and certificate work yield to the compute pool where
available.
When unified memory defers allocation and younger uploads fill the renderer
window, the owner can drain their unallocated staging so the oldest decoded
mesh can reach the allocator. Already allocated uploads retain their leases.

Spatial draws can keep an already bound, confirmed tier while their color
footprints are hidden. Stock casters can step down when their radial footprint
comfortably fits a coarser tier. A shadow view with its own LOD selector also
sees retained source tiers. Current color demand selects at full speed when the
draw returns, and a retired tier is removed from eligible bindings. A binding
pass shares the current tier choices by mesh slot across placement pages.
Sampled demand publishes changed slots when the mesh owner has the preceding
revision. Initial, exact and skipped revisions rebuild from the full aggregate.
Demand changes, mesh publication, withdrawal and authored mesh edits refresh
only the affected slot signatures. Warm page binding resolves these changes
through current section dependencies and maintains detail offers across updates.
Ordinary mesh scheduling revisits slots with incomplete demand and held requests
while shadow and main-detail work continue under their own demand.
When shared bindings invalidate a scoped forest standby late in the update,
the released main pages restore ordinary bindings before extraction and
replace their detail offers. Reflection demand can recover independently.

Material-bearing tiers select confirmed geometry and a prepared surface as
one pair. Packed draw groups share a material profile when their authored
surfaces agree across the tiers. The texture owner tracks the required
channels and shares resident mips with ordinary materials. [Tier material binding](../stream/lod_materials.rs)

- [pipeline.rs](pipeline.rs) stages VFS reads, decode, and upload jobs.
- [retention.rs](retention.rs) holds prepared dormant meshes and identifies
  safe candidates for pressure reclamation.
- [main_detail.rs](main_detail.rs) applies the main-view detail and forest
  distance settings. [visual_tier.rs](visual_tier.rs) ranks candidate LODs.
- [forest.rs](forest.rs) registers forest mesh products and matches them to the
  current mesh registry.
- [shadow.rs](shadow.rs) owns cooked caster bounds, shadow requests, and
  shadow-specific mesh eligibility. [compact_shadow_sources.rs](compact_shadow_sources.rs)
  identifies resident stock bytes and tiers for compact shadow work.
- [paired_cards.rs](paired_cards.rs) derives paired-card index order and its
  identity.
- [tests.rs](tests.rs) covers source invalidation, retained meshes, per-view
  selection, and prepared binding evidence.
