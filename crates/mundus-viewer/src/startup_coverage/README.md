# Startup rendering evidence

[material_witness.rs](material_witness.rs) samples candidate logical slots and
checks the corresponding prepared image and draw bindings in the render world.
The [startup coverage driver](../startup_coverage.rs) correlates this evidence
with the held eye and the accepted terrain and mesh cut.
