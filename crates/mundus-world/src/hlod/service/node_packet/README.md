# Forest packet batches and canopy

[batch.rs](batch.rs) stages and publishes node packets with their enclosing manifest. [canopy.rs](canopy.rs) checks and publishes canopy products through the same store. Derived receipts tie each product to its authenticated source and applicability. [Store](../node_packet.rs) · [Canopy schema](../../forest_canopy.rs)

Each publication reserves its window's new bodies and catalog growth. VFS checks the current predecessor under the writer lock and reports the full bytes written, including its retained catalog entries. This lets the viewer update a fully prewarmed store using the same window budget as a fresh store.

The visual forest cooker can export the current slab bodies, source receipts
and tier records into a shipped pack. The read-only VFS reader checks the
winning placement shard fingerprints and donor selection before accepting a
slab. A mounted tier still has to match the plan validated from those slabs
and the current geometry. The viewer uses one such closure as a bootstrap
while its ordinary rolling tier window prepares.
