# Forest packet batches and canopy

[batch.rs](batch.rs) stages and publishes node packets with their enclosing manifest. [canopy.rs](canopy.rs) checks and publishes canopy products through the same store. Derived receipts tie each product to its authenticated source and applicability. [Store](../node_packet.rs) · [Canopy schema](../../forest_canopy.rs)

Each publication reserves its window's new bodies and catalog growth. VFS checks the current predecessor under the writer lock and reports the full bytes written, including its retained catalog entries. This lets the viewer update a fully prewarmed store using the same window budget as a fresh store.

The forest cooker can export the current slab bodies, source receipts and tier
records into a shipped pack. Preprocessing checks winning shard fingerprints,
donor selection, and the tier plan against its canonical slabs and geometry.
Its completed inventory pins the exact marker and product fingerprints for
the selected immutable reader. A warm seal checks that their backing ranges
still exist. The read-only acquisition path shares a prepared donor table,
decodes demanded slab poses and tier runs, and checks their structural
coverage against the sealed identities.
