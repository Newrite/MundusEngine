# Skinned branch load

This headless Bevy example generates an original low-poly branch and poses one independent four-joint hierarchy per instance. All branches share one indexed mesh, material and inverse-bind asset. Fixed-step wind advances at different phases across rigs. The camera, light, target extent and pose checkpoints are deterministic for a given population. Camera framing fits the population, so the 1, 512 and 5,000 cases differ in pixel coverage as well as instance count.

Run from the repository root on the test host.

~~~powershell
$env:CARGO_TARGET_DIR = 'F:/MundusEngine/target'
cargo +1.99.1 test --locked --offline -j 1 -p mundus-viewer --example skinned_load
cargo +1.99.1 build --locked --offline --release -j 1 -p mundus-viewer --example skinned_load
$env:WGPU_BACKEND = 'vulkan'
& "$env:CARGO_TARGET_DIR/release/examples/skinned_load.exe" 1 180 artifacts/skinned-load/gpu-1
& "$env:CARGO_TARGET_DIR/release/examples/skinned_load.exe" 512 180 artifacts/skinned-load/gpu-512
& "$env:CARGO_TARGET_DIR/release/examples/skinned_load.exe" 5000 180 artifacts/skinned-load/gpu-5000
& "$env:CARGO_TARGET_DIR/release/examples/skinned_load.exe" 512 180 artifacts/skinned-load/cpu-512 --cpu-preprocess
~~~

Create the parent output directory first. Each case creates a fresh child directory. Run the cases serially on an otherwise idle GPU.

Acceptance requires all requested rigs in one prepared main opaque batch, a positive directional shadow cascade batch, unique registered skin offsets, and distinct staged rotation signatures. Proof snapshots use two frozen poses and a shadow-disabled control at the second pose. The latter must preserve the branch pose and change the ground image. The renderer uses Bevy's direct drawing mode so its public phase bins expose the requested instances and prepared draw items. CPU preprocessing is an explicit control and still uses native shared GPU skin buffers. The example rejects a silent fallback from GPU preprocessing or a uniform-only skinning device; it validates current and previous buffer sizes against the active binding limit.

The file frames.csv records app update wall intervals and the wind update system. report.json provides those distributions, asynchronous main-opaque and shadow GPU pass samples, and the prepared phase receipts. The GPU samples arrive asynchronously, lack an exact app-row join, and cover each named pass only. Whole-frame GPU time, driver calls, motion history and physical display cadence require separate measurements. Startup, repeated proof probes and image readbacks are excluded from the steady CPU sample window.

The shared-storage design is also documented in [Flax Facts #34](https://flaxengine.com/blog/flax-facts-34/). The local Flax checkout at 533d9332f34a98f1e858203cfca390ac94538c45 implements it in AnimatedModelRenderListExtension, SkinnedMesh::Draw and ShaderObjectData::Store. The Flax example used 5,000 simple characters on a different engine and workload. This fixture uses the pinned Bevy skin allocator and shaders with independently generated geometry and poses.
