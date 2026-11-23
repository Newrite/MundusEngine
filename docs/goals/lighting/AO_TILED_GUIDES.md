# Shared guide loading for half VBAO

The depth-normal Coastal capture measured 0.28570 ms dedicated p95 in both orders at 3440 × 1440 native DLAA. Its reconstruction p95 was 0.14131/0.14029 ms. The inclusive p95 was 0.58726/0.68045 ms against 0.45 ms, with unresolved repeat spread. This experiment targets the existing reconstruction pass. [Pinned depth-normal report](../../../artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/ao-cost/ao-depth-normals-report.json)

An 8 × 8 group covers a 4 × 4 block of half-resolution guides. Every reconstruction tap is in that block or one guide outside it on one axis. The first 36 lanes load and decode a 6 × 6 region, including the halo, into 576 bytes of workgroup storage. All lanes reach one barrier before the existing viewport and sky exits. Partial groups use the same coordinate clamp as the direct loads, including repeated guides on the viewport edge. Reconstruction consumes the same four donors in the same order, with the same decoded float32 RGB10 normal, original packed depth and visibility, weights, accumulation, fallback and output format. The D32 geometric and receiver normal calculations are shared by both variants.

The implementation uses the same texture bindings, storage output, dispatch dimensions and `ssao_reconstruct_half` interval. `MUNDUS_AO_TILED_RECONSTRUCTION=1` selects the variant only when the half-resolution view already uses depth-derived normals. The existing depth bind receipt logs `tiled_guides=true` for that case. The normal-prepass pipeline and full-resolution VBAO remain on the direct path.

XeGTAO uses workgroup storage in its depth-mip producer and shares gathers across two outputs in its denoiser. CACAO keeps a separate bilateral upsample for downsampled AO, using a 5 × 5 depth/value filter. This experiment adopts local data reuse within the existing VBAO filter. [XeGTAO source](../../../materials/lighting-2026-11-23/offline/XeGTAO/Source/Rendering/Shaders/XeGTAO.hlsli) · [CACAO offline technique](../../../materials/lighting-2026-11-23/offline/FidelityFX-SDK-v1.1.4/docs/techniques/combined-adaptive-compute-ambient-occlusion.md)

## Fidelity

```powershell
$fixtures = 'F:/MundusEngine/artifacts/lighting/ao-contact'
python -B tools/verify_vbao_tiled_guides.py "$fixtures/ao-depth-normals-960" "$fixtures/ao-depth-normals-3440"
python -B tools/verify_vbao_depth_normals.py
```

The CPU check covers all four donor words at every pixel in the six archived guide captures, plus distinct per-texel guide words at every width and height from 1 through 17. The three existing CPU normal tests still apply. At the 3440 × 1440 center pose the direct resolve logically issues 16,183,168 guide texture fetches and decodes. The staged variant issues 2,786,400, including workgroups that cover only sky pixels. At 960 × 720 those counts are 2,327,040 and 388,800. These counts are derived from fixture coverage and shader work assignment. The GPU texture cache can already reuse direct reads, while the staged variant pays shared-memory traffic and a barrier. The CPU check does not measure DRAM or pass duration.

Use fresh copies of the two pinned fixtures, preserving their original manifests, world assets and configs. Capture guide sidecars with `MUNDUS_CAPTURE_AO_GUIDES=1`, the tiled flag set, and the original `run_half_vbao_native.ps1 -DepthNormals` launcher in `depth-vbao-quality-tools`. Require `tiled_guides=true` on the half-low bind receipts. Run the unchanged native visibility, alternating-cross guide replay and guide geometry verifiers. The raw captures intentionally use the fixed spatial phase without DLAA. The Coastal timing run separately exercises the real native DLAA path. For a raw AO comparison under DLAA, capture the same fixture with DLAA enabled in separate A and B configs and use only matching physical jitter phases from their render-frame IDs. Verify matching guide inputs before comparing output. Keep these additional captures separate from the original pinned matrix.

## Timing on the same release

Use the unchanged Coastal config and fixed mounts, with the guide probe disabled. Run A1, B and A2 in new evidence directories to bracket the candidate with baseline repeats.

```powershell
$artifacts = 'F:/MundusEngine/artifacts'
$config = "$artifacts/lighting/ao-contact/budget-alternating-b074949/half.json"
$fixed = "$artifacts/rtgi-120/fixed-c3-placement-proof/inputs.json"
$pin = '<pinned release containing the variant>/binary.json'
$runs = '<new evidence parent>'
$flag = 'MUNDUS_AO_TILED_RECONSTRUCTION'
$saved = [Environment]::GetEnvironmentVariable($flag, 'Process')
try {
    foreach ($arm in 'A1','B','A2') {
        [Environment]::SetEnvironmentVariable($flag, $(if ($arm -eq 'B') { '1' } else { $null }), 'Process')
        & tools/run_contact_trace_probe.ps1 -DepthNormals -AoReplayControl -BinaryPin $pin -Config $config -FixedInputs $fixed -Evidence "$runs/$arm"
    }
} finally {
    [Environment]::SetEnvironmentVariable($flag, $saved, 'Process')
}
```

Verify `tiled_guides=false` in both A logs and `tiled_guides=true` in B. Keep both replay orders and their original jitter and placebo checks. Compare reconstruction and dedicated AO p50, p95 and p99 against both A runs. An improvement inside the A-to-A range is unresolved. The dedicated pass must demonstrate a change before claiming dedicated savings, and the unchanged 0.45 ms inclusive gate with repeat spread still decides the budget. Keep the direct variant when B shows no resolved benefit. [Replay control protocol](AO_TIMING_FOLLOWUP.md)
