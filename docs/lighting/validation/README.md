# Native lighting fixtures

Run commands from the workspace root unless a runbook specifies a script-local directory. Build the candidate release viewer and cooker with the features expected by the selected fixture. Use fresh output paths. DLAA fixtures need the matching Vulkan SDK and runtime described in the viewer build instructions. Use quiet ordinary runs for timing and independent readback runs for receiver quality. [Measurement contract](../acceptance.md#measurement)

| Area | Entry point |
| --- | --- |
| Point/spot motion, grouped and compact casters, static seed crossover in game and editor | [Local shadow motion](local-shadow-motion.md) |
| Spot shadow capacity, portal identity, fade and spotlight-driven fog | [Local spot shadow admission](local-spot.md) |
| In-volume shadowing, reconstruction, water prefix and Coastal timing | [Volumetric fog](volumetric-fog.md) |
| Runtime/editor shadow filter and saved profile | [Raster filter](settings/RASTER_FILTER.md) |
| Exact masked shadow draws and physical D32 controls | [Alpha mask](alpha-mask.md) |
| Independent Asset LOD and low-sun receiver comparisons | [Directional LOD](directional/directional-resident-lod.md) · [Receiver refinement](directional/receiver-refinement.md) · [Masked fragment statistics](directional/shadow-mask-fragments.md) |
| Native nested LOD/HLOD, alpha and physical roster controls | [Nested forest capture](forest/forest-nested-capture.md) · [Opaque packet](forest/forest-shadow-packet.md) |
| Cooked or incrementally proven C3 draw omission | [Terrain/opaque omission](c3-terrain-omission/README.md) · [Selected opaque cohort](selected-opaque-cohort/README.md) |
| Planar donor, reciprocal camera and physical depth receipts | [Water example](../../../crates/mundus-viewer/examples/water-reflection.md) |
| Ray field sampling, editor changes, source motion and RT sun | [GI and field lifetime](gi/README.md) · [RT sun](rt-sun/README.md) |

The forest and directional replay scripts require local archived Coastal launches and packs. The checked-in fixture coordinates and limits describe the individual controls. Recook the current receipt formats or run the exact archived binary if replaying historical data. No local captures or external source assets are included here.

Use the [tools index](../../../tools/) for whole-frame package, memory and physical GPU work reducers. The package ledger needs attributed intervals for every active effect before yielding a full acceptance verdict.


## VBAO and retained C2/C3 controls

Use `tools/run_half_vbao_native.ps1`, `tools/verify_vbao_depth_normals.py` and `tools/verify_vbao_tiled_guides.py` for matched VBAO controls. Charge normal or depth preparation, evaluation, reconstruction and surface application once. The native `83fa808` depth-normal fixture passed its 960×720 and 3440×1440 visual comparisons. Its 3440×1440 Coastal hold still measured 0.587 and 0.680 ms inclusive AO p95 in the two replay orders. That exceeds the AO allocation. The original reports and separate interval-slot comparisons are in `artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/ao-cost`. Use `tools/analyze_vbao_timing.py` with the legacy normal-prepass and depth-normal reports to compare the archived replay orders. Replays have their own graph workload.

Run `cargo run --locked --release -p mundus-viewer --example static_sun_overlay -- artifacts/c3-retained.json 3` with a fresh receipt path. Repeat with cascade argument `2`. Compare each physical cascade with `MUNDUS_STATIC_SUN_RESOLVE_RIGID` disabled and set to `1`. Verify registered stock and resolved rigid draws, D32, stale generation refusal and full fallback after forced deadline failure. Run quiet matched Coastal timings separately and include preflight, failed attempts and physical omission. The legacy `ceb6740` optical replay recorded 367 confirmed private-pair discards, one pending attempt and zero armed selections at the 3.5 ms encoding deadline. Its path is `artifacts/lighting/shadows/optical-c2c3/B-261123-110239-222`. Tracked occupancy or faster preparation without a valid full submission does not count as saved raster work.
