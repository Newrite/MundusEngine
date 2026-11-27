# Forest discovery

[forest_discovery.rs](../forest_discovery.rs) traverses category-bearing shards of the current placement index with bounded visits. Canonical slab ranges stay in the index for directional page readiness. Discovery emits bounded preparation requests. Draw readiness comes from each consumer.

- [dispatch.rs](dispatch.rs) combines main and reflected color demand with directional cascade demand into one tier preparation window. The main eye's acquisition scan uses distance to the camera's reachable bounds. Coarse products can warm outside the frustum, while visible candidates take priority within each tier. Mirror and shadow scans follow their own view bounds. New directional waves reserve the dependency closure of the next primary color candidate and can share that closure.
- [tests.rs](tests.rs) covers canonical ordering, negative coordinates, budgeted traversal, and directional discovery outside the color eye.
