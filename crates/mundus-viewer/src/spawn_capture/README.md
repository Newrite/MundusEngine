# Spawn capture fixture

[fixture.rs](fixture.rs) loads optional deterministic camera legs and HDR
capture controls. [spawn_capture.rs](../spawn_capture.rs) applies the selected
readiness requirements before saving the GPU frame.
[gpu_timing.rs](gpu_timing.rs) reads a measured GPU duration from Bevy diagnostics for the viewer and native reference captures.
