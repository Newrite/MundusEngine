# Startup rendering evidence

[material_witness.rs](material_witness.rs) samples candidate logical slots and
checks the corresponding prepared image and draw bindings in the render world.
The [startup coverage driver](../startup_coverage.rs) correlates this evidence
with the held eye and the accepted terrain and mesh cut.
The general report records when coarse geometry is prepared, when all demanded
base-color slots have render-prepared bindings at any mip, and when the
requested mesh LODs and texture mips are confirmed for the target readback.
For static deferred batches it checks the resident stock owner and the
view's prepared color choice separately. For the current raster scope, the
color check joins the selected geometry and material against the active
G-buffer run and requires the requested authored material detail. Outside
that scope, the stock owner can serve its other consumers without upgrading
the held eye's color choice.

Game startup waits for the resident prerequisites before building the physical
draw and material proof. The renderer checks the current extracted requirements
after its binding and G-buffer preparation and approves the primary output for
that render frame. The windowed Game confirms swapchain handoff. The
headless Game confirms GPU completion of the final draw to the main Image for
that camera, frame, and readiness generation. Diagnostic readbacks retain their generation acknowledgement.
