# Mesh streaming

[geometry.rs](../geometry.rs) owns mesh LOD admission, preparation, publication,
and reclamation. Placement draws hold prepared bindings for the relevant view.
The mesh owner validates current source and render readiness before reuse.
[Placement draws](../stream/README.md) · [Shared memory](../memory/README.md)

Visible coarse coverage gets first use of mesh intake. The CPU and renderer
queues overlap under shared memory leases, with time allowances for read
submission and ready handoffs. A worker can prepare multiple small meshes
between updates.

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
