# Skinned branch load

This headless Bevy example generates an original low-poly branch and poses one independent four-joint hierarchy per instance. All branches share one indexed mesh, material and inverse-bind asset. Fixed-step wind advances at different phases across rigs. The camera, light, target extent and pose checkpoints are deterministic for a given population. Camera framing fits the population, so the 1, 512 and 5,000 cases differ in pixel coverage as well as instance count.

Run from the repository root with a Vulkan adapter that supports storage-backed skinning. Create the output parent first and give each run a fresh directory.

~~~powershell
cargo test --locked -p mundus-viewer --example skinned_load
$env:WGPU_BACKEND = 'vulkan'
cargo run --locked --release -p mundus-viewer --example skinned_load -- 512 180 artifacts/skinned-gpu
cargo run --locked --release -p mundus-viewer --example skinned_load -- 512 180 artifacts/skinned-cpu --cpu-preprocess
~~~

Use a positive rig count and at least 32 frames. Run cases serially on an idle GPU when comparing timings.

The fixture checks that the requested rigs occupy one direct main opaque bin, a directional shadow cascade contains draws, pipelines are ready, skin offsets are unique, and staged rotations differ. It captures two frozen poses and disables shadows at the second pose to check that shadowing changes independently of the branch pose. These checks apply to the fixture's shared mesh and material. CPU preprocessing still uses shared GPU skin buffers. The fixture verifies the active mode and checks current and previous buffers against the device binding limit.

`frames.csv` records CPU update and wind timings. `report.json` summarizes those timings, queued phase and pipeline receipts, and asynchronous main opaque and early shadow GPU samples. Both shadow passes publish under `render/per_view_shadow_pass/elapsed_gpu`. The first sample contains this fixture's shadow draw. GPU samples share a diagnostic publication stamp. Collect whole-frame GPU time and display cadence separately.

The example uses the workspace Bevy skin allocator and shaders. Flax documents another shared-storage implementation. [Flax Facts #34](https://flaxengine.com/blog/flax-facts-34/)
