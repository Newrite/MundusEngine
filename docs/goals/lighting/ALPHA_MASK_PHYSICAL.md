# Main-eye alpha-mask cost

The viewer can sample hardware fragment shader invocations in the actual primary early deferred `AlphaMask3dDeferred` commands. The query surrounds the phase after opaque rendering and observes the commands that execute, including eligible ordinary and forest packet draws. The result reports the full main-eye deferred mask phase. Other alpha paths and secondary cameras have separate costs.

In the same command encoder, a reduction counts unique visible masked pixels in the cleared deferred buffer and copied reverse-Z depth. Stock PBR writes a diagnostic bit after its usual alpha test. The reduction counts a pixel once when its final G-buffer entry carries that bit and its depth is positive. The intended mode is native Vulkan with a single-sampled, native-sized primary viewport and the entire deferred phase in the early pass.

The prepared-cohort check records verified ordinary and packet items separately. For a leased packet, the current render eye, callback, pipeline, mesh bin and retained material must all match. The check covers opaque trunks and masked crowns. With a verified whole cohort and positive coverage, the receipt reports fragment invocations per visible mask pixel. Hardware counts can include helper invocations and work that never writes final color. This ratio measures fragment shader work per surviving masked pixel. An unverified masked draw can leave a marked subset, in which case the receipt omits the ratio. An unverified opaque writer disqualifies the coverage count while keeping the hardware phase count. The sample records the actual status for each field.

## Matched runs

Build the same viewer revision, keep the native backend, resolution, assets, authored route, exposure and lighting fixed, and use separate evidence directories for A, B and A again. For held views, request the same settled app frames in each run. For motion, request the same positive recorded flight rows through and between band transitions. Check that `world_from_view` and `clip_from_view` match and join each sample to the branch's actual coverage and geometry receipt using the app frame or flight row. The JSON includes both clocks when a terrain route is active.

```powershell
# Hold. Sample selection is independent of the spawn capture.
$env:MUNDUS_ALPHA_MASK_SAMPLES = 'app:280,320,360'
# Motion. Use the exact rows from the authored route under test.
$env:MUNDUS_ALPHA_MASK_SAMPLES = 'flight:120,160,200,240'
# Add the normal viewer scene, route and evidence arguments to each run.
```

With `--capture-spawn`, use the `app` clock. The viewer writes `main-alpha-mask-proof.json` beside the captured PNG. For terrain flight it writes the same report in the route evidence directory. Use a separate output directory for each arm. Leave enough frames after the last sample for its queue callback. A busy slot, missed phase, unsupported layout, or unsubmitted readback reports its status in place of a count. Use sparse sample lists so the previous observation can finish. The observer uses one bounded query/readback slot and never waits for results in the render pass.

For timing runs, remove `MUNDUS_ALPHA_MASK_SAMPLES`. The proof mode rejects GPU frame timing and raw pass-row capture, and only proof mode specializes the diagnostic mask bit.

## Earlier RTX baseline

On RTX 4070 Vulkan, revision `34bdaba1` measured 23,049,177 → 22,987,017 → 23,048,433 fragment invocations in the previous ordinary asset-LOD A/B/A at app frame 280. Unique mask pixels were 1,550,839 → 1,550,830 → 1,550,839. Those runs used the earlier raw timestamp observer and contained ordinary asset-LOD changes. This fixture is a comparison reference for the measurement path. [Archived receipts](../../../artifacts/lighting/recovery/resume-v2/main-lod-census/visual-34bdaba/comparison.json)
