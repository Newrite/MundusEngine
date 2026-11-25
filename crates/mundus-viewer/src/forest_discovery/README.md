# Forest discovery

[forest_discovery.rs](../forest_discovery.rs) traverses category-bearing shards of the current placement index with bounded visits. Canonical slab ranges stay in the index for directional page readiness. Discovery emits bounded preparation requests. Draw readiness comes from each consumer.

- [dispatch.rs](dispatch.rs) combines main and reflected color demand with directional cascade demand into one tier preparation window.
- [tests.rs](tests.rs) covers canonical ordering, negative coordinates, budgeted traversal, and directional discovery outside the color eye.
