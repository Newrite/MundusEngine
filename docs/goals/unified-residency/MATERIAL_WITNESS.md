# Coastal material draw witness

The receiver fixture targets one opaque placement in the packed V8 Coastal streaming corpus. It resolves the placement through its cooked page and observes its ordinary draw. The renderer verifies the queued main-view mesh and tangent layout, the material instance, and the three prepared texture view and sampler bindings.

Set `MUNDUS_C3_RECEIVER_FIXTURE` to the [receiver fixture](coastal-v8-material-witness.json). Use the expanded pack and a Coastal viewer configuration with `profiling.startup_coverage` enabled. Run the terrain-flight route with `--flight-profile valley-still` and `--resolution 1280x720`. Clear the fixture environment variable before running other routes.

A complete run writes `startup-target.png` and `startup_coverage.json`. The `material_witness` entry identifies the placement, draw, material and mesh. Its three texture entries must have distinct GPU image IDs, sufficient resident mips, and both `cpu_matches` and `render_matches` set. The scoped generation must match the ready `target_capture` receipt for the screenshot.

The scoped proof waits for the nearby terrain and the named draw. Room-wide coverage and traversal have their own acceptance runs.
