# Terrain-flight timing

[gpu_frame_timing.rs](../gpu_frame_timing.rs) carries an extracted route-row ID through timestamp admission, render submission, and readback. CPU and GPU clocks use separate timebases. Correlate them by route row and inspect gap statuses.

- [timeline.rs](timeline.rs) records game and render CPU boundaries on a common monotonic clock.
- [writer.rs](writer.rs) drains bounded readback jobs and writes timestamp rows.
- [camera_geometry.rs](camera_geometry.rs) records sampled successful stock camera draws after their readiness gates.
- [shadows.rs](shadows.rs) counts prepared direct static mesh memberships and index workloads per shadow view.
- [c3_reuse.rs](c3_reuse.rs) observes hypothetical C3 reuse while the native pass supplies the reference. [C3 observers](c3_reuse/README.md).
- [pass_rows.rs](pass_rows.rs) joins raw recorder spans and workload observations with extracted flight rows. [Pass observations](pass_rows/README.md).
