# Native lighting fixtures

Run commands from the workspace root unless a runbook specifies a script-local directory. Build the candidate release viewer and cooker with the features expected by the selected fixture. Use fresh output paths and GPU headless mode for automated captures. DLAA fixtures need the matching Vulkan SDK and runtime described in the viewer build instructions. Use quiet ordinary runs for timing and independent readback runs for receiver quality. [Measurement contract](../acceptance.md#measurement)

| Area | Entry point |
| --- | --- |
| Point/spot motion, grouped and compact casters, static seed crossover in game and editor | [Local shadow motion](local-shadow-motion.md) |
| Spot shadow capacity, portal identity, fade and spotlight-driven fog | [Local spot shadow admission](local-spot.md) |
| In-volume shadowing, reconstruction, water prefix and Coastal timing | [Volumetric fog](volumetric-fog.md) |
| Runtime/editor shadow filter and saved profile | [Raster filter](settings/RASTER_FILTER.md) |
| Main-eye deferred masked fragments and coverage | [Alpha mask](alpha-mask.md) |
| Independent Asset LOD and low-sun receiver comparisons | [Directional LOD](directional/directional-resident-lod.md) · [Receiver refinement](directional/receiver-refinement.md) · [Masked fragment statistics](directional/shadow-mask-fragments.md) |
| Native nested LOD/HLOD, alpha and physical roster controls | [Nested forest capture](forest/forest-nested-capture.md) · [Opaque packet](forest/forest-shadow-packet.md) |
| Cooked or incrementally proven C3 draw omission | [Terrain/opaque omission](c3-terrain-omission/README.md) · [Selected opaque cohort](selected-opaque-cohort/README.md) |
| Planar donor, reciprocal camera and physical depth receipts | [Water example](../../../crates/mundus-viewer/examples/water-reflection.md) |
| Ray field sampling, editor changes, source motion and RT sun | [GI and field lifetime](gi/README.md) · [RT sun](rt-sun/README.md) |

The checked-in fixture coordinates, thresholds and scopes define their individual controls. Some capture helpers require a compatible local pack, configuration and command receipt. Confirm input schema and view identity before reusing such a helper. Generate a fresh stock receipt when qualifying a current configuration. Keep captures under the ignored output directory and use quiet release runs for timing.

Use the [tools index](../../../tools/README.md) for the package, memory and physical GPU work reducers. The package ledger needs attributed intervals for every active effect before yielding a full acceptance verdict.

## VBAO and retained C2/C3 controls

Use [run_half_vbao_native.ps1](../../../tools/run_half_vbao_native.ps1), [verify_vbao_depth_normals.py](../../../tools/verify_vbao_depth_normals.py) and [verify_vbao_tiled_guides.py](../../../tools/verify_vbao_tiled_guides.py) for matched VBAO controls. Charge normal or depth preparation, evaluation, reconstruction and surface application once. [analyze_vbao_timing.py](../../../tools/analyze_vbao_timing.py) compares the matched guide and prepass intervals. Replays have their own graph workload.

Run the static sun overlay example with a fresh receipt path.

```powershell
cargo run --locked --release -p mundus-viewer --example static_sun_overlay -- artifacts/c3-retained.json 3
```

Repeat with cascade argument 2 and a distinct result path. Compare each physical cascade with **MUNDUS_STATIC_SUN_RESOLVE_RIGID** unset and set to **1**. Verify registered stock and resolved rigid draws, D32, stale generation refusal and full fallback after forced deadline failure. Quiet matched Coastal timings must include preflight, failed attempts and physically omitted stock draws.
