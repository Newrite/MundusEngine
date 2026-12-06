# Terrain streaming and edits

[terrain.rs](../terrain.rs) owns fine terrain jobs, active bindings, and
pressure retirement. The current room and source revision govern both active
and retained products. Coarse and fine coverage cooperate during startup,
motion, and edits.

Installed terrain resolves the room's TerrainLayer palette through the prepared
native Material catalogue. Fine, coarse, overview and editor pages all use the
same linear Wilderness sample colors. Diagnostic routes can retain the bound
sample image to inspect its exact position, normal and albedo.
[Room ownership](../stream/README.md) · [Shared memory](../memory/README.md)

- [bootstrap.rs](bootstrap.rs) tracks initial coarse publication.
  [cover.rs](cover.rs) chooses a coarse overview cut and its transitions.
- [page.rs](page.rs) reads terrain inputs and builds page data, patch meshes,
  and sample images. [samples.rs](samples.rs) owns sample-image leases and
  preparation certificates for page cohorts.
- [overview.rs](overview.rs) owns coarse jobs, cuts, and render acknowledgement.
  [Overview publication](overview/README.md)
- [edit.rs](edit.rs) defines live edit state and phases. [live.rs](live.rs)
  captures current editor input and prepares replacement page groups.
- [diagnostics.rs](diagnostics.rs) observes admitted near and overview allocations
  for a requested frame. The draw join uses the current page entity and mesh
  handle, since multiple pages can share a patch topology.
- [retention.rs](retention.rs) parks prepared near pages with their reusable
  grass fields. [recovery.rs](recovery.rs) revokes device-specific readiness
  and readmits the current source after device replacement. Overview proposal
  sizing waits for extraction to report the replacement device's limit.
- [ray.rs](ray.rs) exposes confirmed terrain samples and geometry to ray
  consumers.
- [tests.rs](tests.rs) exercises progressive coverage, pressure, shared
  publication time, and edit replacement.
