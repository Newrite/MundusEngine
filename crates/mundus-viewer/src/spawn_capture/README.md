# Spawn capture fixture

[fixture.rs](fixture.rs) loads optional deterministic camera legs and HDR
capture controls. [spawn_capture.rs](../spawn_capture.rs) applies the selected
readiness requirements before saving the GPU frame.
[gpu_timing.rs](gpu_timing.rs) reads a measured GPU duration from Bevy diagnostics for the viewer and native reference captures.

The optional `material_placements` array requests draw evidence in the
captured room. Use `{"placement":"sculpture-west"}` for a placed mesh or
`{"primitive_base":"courtyard-portal-wall-west"}` for a generated primitive.
The [witness](material_witness.rs) waits for the selected draws and their
current base-color textures, then prints `RECORDS_MATERIAL_RECEIPT` with the
capture frame, draw and material handles, linear color, and confirmed texture
identities. The matching screenshot verifies the final frame.
