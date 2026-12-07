# Viewport readbacks

[viewport_depth.rs](../viewport_depth.rs) schedules an asynchronous opaque depth sample from the main camera after its main pass.

An [Editor placement pick](../../editor/viewport_pick/README.md) reads one
`R32Uint` tag alongside the composited and source prepass depths in a
single workgroup. The staging buffer returns three 32-bit words. Its memory
mapping completes asynchronously on submission. The ID attachment follows
the main-pass resolution and is shared by the forward and deferred prepasses.

The installed Editor uses a separate request lane for wheel navigation and
terrain dabs. The composited depth must match the source prepass at a positive
depth before the sample can supply a world point. The controller checks the
camera, viewport, room crossing and portal state before applying the result.
A wheel request can use the current orbit plane when the pixel has no qualified
depth. A terrain dab requires a qualified point. Placement, navigation and
diagnostic requests share one in-flight GPU readback.

- [hdr.rs](hdr.rs) reads optional paired linear HDR and deferred data from the selected view before DLAA.
- [phases.rs](phases.rs) collects phase-indexed samples for controlled comparisons.
