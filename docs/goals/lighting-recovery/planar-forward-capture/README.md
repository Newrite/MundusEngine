# Forward planar capture

This experiment runs the full linked Coastal mirror through ordinary forward PBR color phases and exports from that camera's HDR and physical D32 after its opaque pass. The water shader still consumes the same reciprocal color and linear-depth texture. The full current reflected visible set remains eligible, including terrain, static alpha masks, and moving geometry outside the main camera. A missing input, unsupported material or view effect, or uncompiled prospective pipeline keeps the complete stock route for that frame. The main eye keeps its own renderer and geometry.

The prototype preserves stock prepass declarations through ordinary specialization. It prepares every required forward key, then removes the current mirror's prepass phase maps and attachments before queueing and texture preparation only after the roster closes. This stage tests the cost and optics of the renderer change with original geometry. Authored lower reflected LOD is a separate experiment.

## Pinned inland A/B

Build source `999641ec24af33237c88a13cb687ef48958bc1d5`, tree `fab479f55e1c5f325e068deef4d69761779088b2`. Point `$BinaryPin` at the published `binary.json` for that release build and `$Evidence` at a fresh native suite directory before running this block. Use the same binary, config, and world mounts for all arms. Keep other optional probes off.

```powershell
$root = 'F:/MundusEngine'
$worktree = Join-Path $root '.worktrees/lighting-planar-forward-producer'
$package = Join-Path $root 'artifacts/lighting/recovery/package-baselines-ed06805'
$pins = Get-Content "$package/manifest.json" -Raw | ConvertFrom-Json
$binary = Get-Content -LiteralPath $BinaryPin -Raw | ConvertFrom-Json
if ($binary.source -ne '999641ec24af33237c88a13cb687ef48958bc1d5' -or
    $binary.tree -ne 'fab479f55e1c5f325e068deef4d69761779088b2') {
    throw 'Unexpected forward capture source or tree'
}
function Confirm-Input($entry) {
    $path = if ([IO.Path]::IsPathRooted($entry.path)) { $entry.path } else { Join-Path $root $entry.path }
    if ((Get-FileHash -LiteralPath $path).Hash -ne $entry.sha256) { throw "Changed input $path" }
    $path
}
$viewer = Confirm-Input $binary.viewer
$null = Confirm-Input $binary.dll
$harness = Confirm-Input $pins.tools.harness
$config = Confirm-Input ($pins.configs | Where-Object path -like '*/hybrid-candidate.json')
$mounts = foreach ($entry in $pins.mounts_in_cli_order) {
    $null = Confirm-Input $entry.index
    Join-Path $root $entry.directory
}
$policy = Join-Path $worktree 'docs/goals/lighting-recovery/planar-forward-capture/policy'
$packer = Join-Path $root 'target/release/mundus-pack.exe'
$null = New-Item -ItemType Directory -Path $Evidence
Copy-Item -LiteralPath $BinaryPin -Destination "$Evidence/binary.json"
Copy-Item -LiteralPath "$policy/settings/planar-forward-capture.json" -Destination "$Evidence/policy.json"
& $packer pack $policy "$Evidence/policy-pack"
if ($LASTEXITCODE -ne 0) { throw 'Failed to pack the isolated reflection policy' }
$policyPack = (Resolve-Path -LiteralPath "$Evidence/policy-pack").Path
$env:MUNDUS_ROUTE_TRACY = '0'
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$common = @{
    Mount = $mounts[0]; AdditionalPackedMount = $mounts[1..2]; Backend = 'pack'
    SourceCommit = $binary.source; Config = $config; Viewer = $viewer
    Profile = 'valley-still'; Pitch = -4; Altitude = 250; TimeoutSeconds = 180
}
foreach ($arm in 'A1','B1','B2','A2') {
    if ($arm.StartsWith('B')) { $env:MUNDUS_PLANAR_FORWARD_POLICY_PACK = $policyPack }
    else { Remove-Item Env:MUNDUS_PLANAR_FORWARD_POLICY_PACK -ErrorAction SilentlyContinue }
    & $harness @common -Evidence "$Evidence/$arm"
}
Remove-Item Env:MUNDUS_PLANAR_FORWARD_POLICY_PACK -ErrorAction SilentlyContinue
```

The isolated policy pack is only a settings input. Keep it out of `Mount` and `AdditionalPackedMount`, so the three existing world mounts retain their input stamp.

For the first gate, use steady west rows where `standing_events.csv` and `flight.csv` prove the hold. Match the `planar forward HDR and depth export submitted` receipt by app frame, reciprocal camera/eye IDs and link generation to `gpu_pass_rows.csv` and `gpu_view_rows.csv`. The actual `main_opaque_pass_3d` span must precede its `planar_water_export`, and the mirror camera schedule must finish before its receiving eye in the same confirmed submission. A must show a nonempty physical `early deferred prepass`. B must show no early or late mirror prepass, `copy_deferred_lighting_id`, or mirror deferred lighting in the matched forward submission. B must have a positive `visible_material_draws` count and a stable run of at least four confirmed frames. The main eye's deferred route must still be present. When B reports a fallback, require the stock phase and export on that frame. Keep those rows in full-camera and cut measurements.

Record physical mirror camera, shadow, forward opaque and export GPU times separately. Use held and cut samples to report p95/max and time to first forward export. The experiment requires a measured 6 ms update to qualify against that budget. A G-buffer omission alone does not qualify as a speed or optics result.

## Reflection quality and movement

Run matched same-pose stock/forward controls with fixed exposure and water phase. Read actual mirror D32 and HDR/linear-depth export before the receiving water shades. Require a visible mixed alpha, terrain, and offscreen moving donor witness in the water. Inspect the water result before DLAA. Compare a stock repeat first and retain an outside-donor control. Repeat across a cut or change of room/link and include the first submitted fallback frame. The stable color-only experiment carries no retained image or cadence policy.

## Authored mesh LOD control

Use the same binary and mounts for four registered west holds. Pack the `policy` directory for A and the `lod-policy` directory for B. Both request the verified forward producer. Only B selects coarser authored geometry. Register the east hold and the cut/restore before comparing images. The separate stock producer run measures the forward conversion cost.

The mirror computes an uncropped screen-space displacement bound from the nearest positive camera depth of the batch, its maximum off-axis projection and the actual pose matrices. It sums the source and target cooked errors relative to LOD0 and accepts at most one projected pixel. Offscreen, near-plane and water-plane crossing groups keep their current geometry. The geometric error does not bound masked color or alpha coverage; evaluate those in the registered material and water regions.

Each exported receipt reports `authored_lod_opaque_mask` in opaque, then alpha-mask order. For each source/selected tier pair it contains physical group draws, placed instances, original index references and submitted index references. The recorded command must match the selected vertex/index buffers, draw arguments, pipeline and bindings. Compare the total references saved to the full-geometry A receipt for that same held cohort. Record checksum/size, generation, cold and warm counts, declined candidates, CPU busy, uploads, residency, whole mirror and reflection-package GPU intervals including updates. Check main depth and off-water color, reflected silhouette, card holes and cut/restore stability against preregistered A/A and B/B water regions. A numerically smaller index count alone does not establish optical or budget acceptance.

## Stock planar authored geometry

For the stock producer comparison, pack the adjacent `stock-control` and `stock-lod` directories separately with the same pack command above and set `MUNDUS_PLANAR_FORWARD_POLICY_PACK` for each arm. Both use the ordinary planar depth, deferred and forward color phases, the same cook error rule and the same current nominations. A retains the current geometry. B selects a prepared alternative only for the exact reflected static model, material slot, pose and matching physical allocations. A lost nomination or unavailable alternative takes the ordinary source geometry in every affected phase on that frame.

The `stock planar static indexed draws recorded` event reports frame, linked eye, mirror, revision, accepted groups and preparation CPU microseconds. Each phase row contains actual static draw count, placed instances, source index references and emitted index references. The tier rows group actual replacements by source tier, selected tier and phase. Use the existing complete per-pass GPU timings and draw census for all ordinary, terrain and dynamic draws.

Use the fixed west, east and cut/withdrawal poses with one binary and identical mounts. Compare stock A/A before stock B/B, including physical D32, exported HDR/linear depth, mask holes and the pre-DLAA water regions. Require matching per-phase static draw and instance coverage, equal current source references, reduced emitted references on qualified B frames and full current geometry for withdrawn groups. Report depth/deferred, color, export and complete reflection GPU time, plus CPU, uploads and residency on the same poses.
