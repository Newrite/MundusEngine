# Forest source coverage

[tests.rs](tests.rs) verifies [forest source projection](../forest_source.rs)
over whole batches, singletons, and partial sections. It checks that source
receipts change with the effective placement page, mesh binding, and accepted
residual coverage.

A packed slab enrolled for deferred forest draws keeps its canonical source
authority while stock shards stream. The stock partition records present and
absent shards separately. Present stock is reconciled against exact placement
IDs, bases and poses using CPU records. Publishing or retiring a shard changes
that physical partition before extraction. The packed source and its exact
shard fingerprints continue to own the canonical rows.

A renewed packed proof reuses page routing with the same canonical packet,
effective source authority and published draw root. Changed pages repeat the
record audit. Unchanged pages share their routing allocation and host reservation
across the old and new proofs. Binding readiness remains a separate live check.
