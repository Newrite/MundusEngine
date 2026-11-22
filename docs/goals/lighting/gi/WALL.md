# Offscreen wall transfer

The fixed camera looks along −Z from (18.5, 3, 12). The two neutral panels share a deferred opaque material. At 1280×720 the receiver pixel (640, 360) lies inside the volume and (160, 360) lands on the adjoining panel outside. The donor wall lies entirely to the right of the frustum. An opaque black slab intersects the receiver-to-sun segment. The wall faces the sun and can illuminate the receiver across an unobstructed segment.

The pack cooker builds each variant from the same world and changes only the donor material from sRGB (0.85, 0.85, 0.85) to (0, 0, 0). Sun illuminance is 24,000 lx. Camera exposure is EV100 11. Each material has its own muted/normal/normal/muted series. The probe intensity is exactly zero or one, and both arms retain identical coverage and environment fallback. The runner interleaves the two materials and records pack indexes, configs, layer sources, viewer, DLAA DLL and cooker hashes. The Coastal test keeps its own gate.

From the checkout root, use PowerShell 7 in the exclusive native GPU slot. Supply a release viewer built with DLAA, the matching DLL beside it, a placement-page-capable cooker, and a fresh result directory.

```powershell
python docs/goals/lighting/gi/wall_geometry.py
python docs/goals/lighting/gi/test_wall.py
./docs/goals/lighting/gi/capture_wall.ps1 -Viewer $Viewer -Cook $Cook -OutputDirectory $OutputDirectory
python docs/goals/lighting/gi/compare_wall.py $OutputDirectory
```

The receiver proof requests the deferred path with `ray_irradiance.receiver.hdr_deferred_probe`. At the existing pre-DLAA HDR checkpoint, a two-pixel compute pass reads the depth pair, scene color, RGBA32Uint G-buffer, R8Uint lighting pass ID, active 3D atlas, its sampler, and the prepared camera light-probe uniform at its actual offset. It requires one runtime coverage volume at texture slot zero and standard deferred pass ID one. Each receipt includes the packed material, decoded raster normal, GPU boundary weight, three trilinearly filtered signed lobes, and GPU intensity. The Rust path retains the ordinary HDR readback for configurations without this diagnostic. The extra pass configuration uses 96 input bytes and returns 224 bytes for both pixels. It consumes the existing asynchronous depth request slot.

The two receivers instance one 24-vertex opaque mesh from the same placement page. The analytic check reads its actual streamed vertices and triangle indices, certifies all six outward-facing rectangular faces, verifies the receiver shadow and offscreen donor visibility, and evaluates the production Fibonacci rays at the eight trilinear neighbours. It predicts about 147 incident units of white-minus-black +Z irradiance at the centre pixel. The GPU gate requires all eight matched DLAA phases. Every phase must pass these checks.

- The normal and muted repeats match bitwise within each donor variant. The outside color stays equal. The main and prepass depths agree, the raster view binds the published generation, and its completed 32,768-ray job includes rigid donors and confirmed occlusion.
- Muting keeps the G-buffer, atlas lobes and coverage equal. The observed in-field HDR change agrees with the reconstructed exposure-scaled diffuse term within the larger of three baseline FP16 steps and 10% of the predicted change.
- At unit intensity the white wall adds more than 0.002 scene-linear HDR, 1% of baseline, and eight baseline FP16 steps in each color channel. The black wall retains at most 25% of that change. Across the variants the masked-out receiver baseline, outside color and receiver coverage remain equal.
- The measured white-minus-black directional atlas term falls within 25% of the analytic box-scene estimate. This check captures sign inversions, wrong signed lobes and unit mistakes that aggregate lit-lobe counts can conceal.

`comparison.json` records the observed deltas and reconstructed terms. The synthetic reducer test exercises log joins and rejection of a wrong deferred lighting pass. A native result is required for optical acceptance.

The Vulkan/DLAA capture `artifacts/lighting/gi/wall-mesh-57e7a4a-261123-035754-353` passed the strict reducer using viewer `57e7a4a` and fixture `6b9ed40`. Across eight phases the white wall added 0.022217–0.022888 scene-linear HDR per channel. Its sampled directional irradiance ranged from 146.875 to 148.375. The black donor added zero HDR in every phase, and the outside pixel retained its original HDR value. The earlier primitive-only capture `wall-57e7a4a-261123-035208-817` drew the receivers in the forward pass, so its deferred pass ID was zero and the same reducer rejected it.

## Cooperative probe trace trial

The opt-in `ray_irradiance.ray_workgroups` layout assigns 64 invocation lanes to each probe. Two 64-element workgroup arrays occupy 2 KiB. Rays retain their original Fibonacci index. Six lanes independently accumulate the signed cosine lobes in ascending index order, including partial final blocks. The original pipeline remains the default. The per-frame batch controller continues to count probes and constrain dispatches by the device limit in both arms.

Use the same release viewer, Vulkan adapter, cooker, DLAA DLL and checkout for all four series. The runner captures lane-wall, group-wall, group-cut and lane-cut in that order, preserving the material and intensity controls inside each series.

```powershell
pwsh -File docs/goals/lighting/gi/capture_workgroups.ps1 -Viewer $Viewer -Cook $Cook -OutputDirectory $Fresh
python -B docs/goals/lighting/gi/compare_workgroups.py $Fresh
```

Each `ray_irradiance batch` row identifies the generation, dispatch ordinal, first probe, probe count and actual workgroup count. GPU begin and end ticks surround the dispatch in its command encoder. Multiply their wrapping difference by `ns_per_tick` for nanoseconds of queue work. `encoded_us` and `mapped_us` are host-monotonic offsets from the first batch encoding of that job. Their difference includes queue and readback delay. The verifier reconciles every completed range and GPU interval with the aggregate receipt. It requires exact equality of registered wall samples, signed-lobe reads, G-buffer values, HDR, editor intersections and cut HDR between layouts. It retains both arms’ measured edit/transition latency, GPU budget overruns and raw batch rows in `comparison.json`. Its success exit requires the candidate to meet the 250 ms first-useful and 1 s eight-phase recovery limits. These controlled captures establish fixture behavior. The representative engine-frame GPU budget uses its own native run.


For the calibrated scheduling trial, add `-Adaptive` to the same PowerShell command and `--adaptive` to the Python verifier. Both arms use the cooperative ray kernel and the cut's single prearmed HDR request. The ordinary group baseline retains per-batch feedback. The adaptive arm merges its final timing/coverage readback and can spend one separate trace frame on a whole field after observing a complete same-device trace with twice its cost inside the configured budget (maximum 650 �s). The key limits reuse to a measured superset of up to three plain opaque boxes with identical dimensions and diffuse material, identical grid/ray count, field and domain extents, and absolute sun-direction components. Queue timing only seeds a scheduling estimate. Every ray still uses the current geometry, transforms, sun, and generation-owned image.

The verifier checks the preceding process-local full-field time for each warm single dispatch. The packed mesh wall exercises cold fallback. For each cut or edit it reports first compatible draw observation, first qualified HDR encode, and first qualified HDR map completion. The 250 ms criterion continues to use the completed same-phase optical readback. A separate matched GPU-frame capture is required for total lighting cost across all stages.

## Editor cut admission timing

The 70ae2d0 release measured all four gain-control arms with cooperative rays and adaptive scheduling. Every post-change generation traced 256 probes in one dispatch. The workload, full-grid training cost, first compatible render, qualified HDR sample and each generation’s timeline are recorded in `cut-stages-70ae2d0.csv`. The source artifact is `artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/quality-gi-cut-261123-054738-978`. The viewer SHA-256 is `7e5fe5726e7a984d4fb941c357b4ee46e3a2dd93c3caf7f901795ec5d20166b5` and the strict comparison SHA-256 is `8e1ab1ecdff21c0ea780c8198424c8958d0b8c3ae2ffbc7a83862deafad71334`. Recreate the table with `python -B docs/goals/lighting/gi/cut_stages.py <artifact>`. CPU scene, trace-encode estimate, receipt and publication columns use logger UTC elapsed from the mutation. The trace-encode estimate subtracts the mapped batch’s monotonic age. Draw observation, HDR encode, HDR completion and stability use the shared native monotonic clock. GPU trace time comes from the device timestamp pair.

The canonical holding room and donor were installed roughly 31 ms after the camera cut in the normal b1 arm. Whole-room GPU readiness delayed CPU ray scene assembly until 131 ms. The first trace encoded at 212 ms. Publication occurred at 230 ms, the first compatible draw was observed at 263 ms, and the qualified HDR readback completed at 280 ms.

The opt-in `prewarm_authored_scene` lets streaming’s current immutable editor manifest prepare one existing CPU job and its private generation-owned atlas ahead of whole-room readiness. Intersecting terrain still requires the committed geometry page for assembly. All traces, including terrain-disjoint jobs, wait for the original camera, terrain and room admission. Changes of source, root, room revision, terrain, layers or crossing discard superseded private work through normal generation withdrawal. `editor_prepared` and `editor_admitted` report the source generation on both sides of admission.

Compare two fresh editor cut ABBA series with the same binary. Each capture writes its optical and latency results even when the 250 ms criterion fails. The final reducer requires identical optics and content and checks all witnessed room transitions for private preparation, GPU admission and publication order.

```powershell
pwsh -File docs/goals/lighting/gi/capture_editor.ps1 -Cut -TraceTrial RayGroupAdaptive -Viewer $Viewer -OutputDirectory $Baseline
pwsh -File docs/goals/lighting/gi/capture_editor.ps1 -Cut -TraceTrial RayGroupPrepared -Viewer $Viewer -OutputDirectory $Candidate
python -B docs/goals/lighting/gi/cut_stages.py $Candidate --reference $Baseline
```
