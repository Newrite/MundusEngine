# Viewport readbacks

[viewport_depth.rs](../viewport_depth.rs) schedules an asynchronous opaque depth sample from the main camera after its main pass.

- [hdr.rs](hdr.rs) reads optional paired linear HDR and deferred data from the selected view before DLAA.
- [phases.rs](phases.rs) collects phase-indexed samples for controlled comparisons.
