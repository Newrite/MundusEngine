# Viewport readbacks

[viewport_depth.rs](../viewport_depth.rs) schedules an asynchronous opaque depth sample from the main camera after its main pass.

An [Editor placement pick](../../editor/viewport_pick/README.md) reads one
`R32Uint` tag alongside the composited and source prepass depths in a
single workgroup. The staging buffer returns three 32-bit words. Its memory
mapping completes asynchronously on submission. The ID attachment follows
the main-pass resolution and is shared by the forward and deferred prepasses.

- [hdr.rs](hdr.rs) reads optional paired linear HDR and deferred data from the selected view before DLAA.
- [phases.rs](phases.rs) collects phase-indexed samples for controlled comparisons.
