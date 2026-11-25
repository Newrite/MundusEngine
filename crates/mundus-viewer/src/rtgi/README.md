# Ray irradiance

This subsystem publishes a room-owned diffuse bounce field from admitted mounted or editor geometry. [mod.rs](mod.rs) owns device negotiation, configuration, and orchestration. Physical atlas publication requires current room and trace generations. Raster fallback and optional direct-light paths have their own admission.

- [scene.rs](scene.rs) assembles ray scene geometry, instances, and hit metadata from mounted and editor sources.
- [authored.rs](authored.rs) defines the compact editor manifest produced by streaming after applying authored edits.
- [exterior.rs](exterior.rs) selects a local prism from admitted placement and terrain coverage and bounds the trace to certified terrain.
- [environment.rs](environment.rs) supplies bounds for environment geometry of uncertain ray eligibility.
- [raster_binding.rs](raster_binding.rs) matches the live prepared raster geometry and material pair.
- [albedo.rs](albedo.rs) borrows the selected raster material's mip tail and mask inputs.
- [deformed_skin.rs](deformed_skin.rs) leases a matching raster pose and drives optional controls. [Pose binding](deformed_skin/README.md).
- [grass.rs](grass.rs) checks the trace domain against current grass blade producers.
- [horizon.rs](horizon.rs) reads optional certified continuation data for terrain sun rays beyond the local cell.
- [spot.rs](spot.rs) follows one selected authored spot and verifies its extracted identity.
- [gpu.rs](gpu.rs) builds acceleration structures and dispatches trace compute work. [Batch sizing](gpu/README.md).
- [atlas.rs](atlas.rs) manages the six-lobe texture and its physical publication identity. [Atlas tests](atlas/README.md).
- [retire.rs](retire.rs) clears invalidated physical coverage before raster consumers can sample it.
- [receiver.rs](receiver.rs) validates raster scheduling hints against page and ray generations before lighting publication.
- [view.rs](view.rs) attaches and observes the field at raster consumers and records flight receipts.
- [direct_sun.rs](direct_sun.rs) optionally reuses the GI acceleration structure and hit metadata for exact opaque direct-sun visibility. [Native proofs](direct_sun/README.md).
- [timing.rs](timing.rs) records actual render-world trace work and timing.
- [editor_route.rs](editor_route.rs) drives the native editor regression through ordinary editor and stream commands. [Cut observation](editor_route/README.md).
