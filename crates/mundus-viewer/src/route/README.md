# Scripted routes

[route.rs](../route.rs) drives Portal Lab traversal with timing and readiness
checkpoints. Routes use the ordinary viewer and save receipts for tool-side
verification. [Viewer launch flags](../launch.rs)

- [authoring_residency.rs](authoring_residency.rs) exercises room activation
  and reopening authored edits.
- [geometry.rs](geometry.rs) observes mesh bindings and LOD coverage.
  [batch.rs](batch.rs) verifies prepared static instance membership and phases.
- [terrain.rs](terrain.rs) observes visible terrain bindings.
  [terrain_edit.rs](terrain_edit.rs) verifies live seam publication and stable
  resident placement bindings, including authored placement pages and static batches.
  [large_terrain_edit.rs](large_terrain_edit.rs) drives the large-world edit
  and capture modes.
- [terrain_flight.rs](terrain_flight.rs) drives moving and standing exterior
  paths and records startup, frame timing, and coverage. [Sun motion](terrain_flight/README.md)
