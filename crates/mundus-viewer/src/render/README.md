# Viewer rendering

[render.rs](../render.rs) sets up main and portal cameras, portal aperture and target, and render-world readiness observers. It owns portal clipping and feature-gated DLAA history cuts. Water has its own camera and target lifecycle.

- [lighting.rs](lighting.rs) translates viewer lighting settings and device support into main-eye components and screen-space probes. [Lighting modules](lighting/README.md).
- [water.rs](water.rs) owns horizontal water and its linked mirror, including target retirement. [Planar reflection](water/README.md).
- [shadow_lod.rs](shadow_lod.rs) selects rigid caster geometry per physical view. [Shadow LODs and tiles](shadow_lod/README.md).
- [local_spot_shadows.rs](local_spot_shadows.rs) leases spot shadow slices and coordinates fades for the selected lights.
- [scene_probe.rs](scene_probe.rs) captures local reflection cubemaps for eligible resident rooms.
- [viewport_depth.rs](viewport_depth.rs) reads opaque main-eye depth asynchronously. [Viewport readbacks](viewport_depth/README.md).
- [gpu_frame_timing.rs](gpu_frame_timing.rs) coordinates opt-in terrain-flight profiling. [Timing and receipts](gpu_frame_timing/README.md).
- [alpha_mask_proof.rs](alpha_mask_proof.rs) samples the primary deferred alpha-mask pass and reduces its output on the GPU.
- [atmosphere_proof.rs](atmosphere_proof.rs) samples environment filter outputs for a requested flight row.
- [shadow_fragment_proof.rs](shadow_fragment_proof.rs) samples Vulkan fragment statistics for a physical directional map.
- [turn_probe.rs](turn_probe.rs) samples main-camera pipeline specialization around turns with Tracy enabled.
