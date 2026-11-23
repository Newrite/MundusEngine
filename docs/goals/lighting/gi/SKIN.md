# Conservative skinned coverage

The whole-room GI worker uses the placements from the admitted raster room when that room contains weighted draws. The worker uses the same translation-padded, rotated animation envelope as raster placement preparation. Placement and sun revisions, the raster room root and the main eye govern publication. Extraction rechecks the propagated room root and sun. The immutable placement snapshot is charged against the existing geometry metadata budget. The mounted scene byte limit and the existing restrictions on whole-room terrain, grass and water still apply.

Skinned geometry contributes one unknown box per admitted placement and has no triangles in the GI acceleration structure. The paged worker already derives these boxes from the placement index. A primary or lighting segment crossing an envelope before its relevant hit loses coverage and retains environment diffuse there. Unrelated opaque primitives and single-LOD rigid mesh triangles retain their ordinary transfer. In this whole-room path, meshes with selectable raster LODs and materials with unverified opacity also use their draw bounds. The animated vertices and shadows remain in the ordinary raster pipeline. Skin seeding, time updates and buffers follow existing viewer settings. The envelope gives pose-independent GI coverage and does not model intersections against the deformed mesh.

## Production reading invariant

```powershell
cargo test --locked -p mundus-viewer mounted_skin_bounds_keep_unrelated_triangles_in_loose_and_packed_rooms
```

The test uses the mounted VFS and runtime room preparation, checks a translated and rotated padded skin envelope exactly, and compares the remaining triangle payloads, material table and transforms against the original room. A changed loose record affects a new preparation. Assembly from the previous preparation still uses its own snapshot. A missing actor payload makes any attempted fallback to rest triangles fail, while the geometry metadata and scene byte limits remain enforced.

## Native receiver check

Use the production cooker, a release viewer with DLAA, and the exclusive native GPU slot. From the checkout root, point `$Branch` at the verified `converted-branch` product under `local-data/streamed-skin-corpus-82dde34`. Set `$Out` to a fresh directory and supply the matching viewer and cooker as `$Viewer` and `$Cook`.

```powershell
python -B docs/goals/lighting/gi/prepare_skin.py $Branch $Out
$paged = Get-Content -Raw docs/goals/lighting/gi/wall-hdr.json | ConvertFrom-Json -AsHashtable
$whole = Get-Content -Raw docs/goals/lighting/gi/wall-hdr.json | ConvertFrom-Json -AsHashtable
$whole.ray_irradiance.receiver.Remove('hdr_capture_phase_count')
foreach ($stage in @('normal', 'muted')) {
    foreach ($pair in @(@('paged', $paged), @('whole', $whole))) {
        $pair[1].ray_irradiance.receiver.hdr_mute_probe_rgb = $stage -eq 'muted'
        $pair[1] | ConvertTo-Json -Depth 24 | Set-Content -Encoding utf8NoBOM "$Out/$($pair[0])-$stage.json"
    }
}
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,mundus_viewer::rtgi::receiver=debug,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR = '1'
foreach ($variant in @('original', 'clear', 'crossing')) {
    $arm = Join-Path $Out $variant
    & $Cook --loose "$arm/source" "$arm/loose"
    & $Cook "$arm/source" "$arm/pack"
    & $Cook --placement-pages "$arm/source" "$arm/paged"
    foreach ($mode in @('loose','pack','paged')) {
        $mount = if ($mode -eq 'loose') { '--loose' } else { '--pack' }
        $config = if ($mode -eq 'paged') { 'paged' } else { 'whole' }
        foreach ($run in @('muted-1','normal-1','normal-2','muted-2')) {
            $stage = $run.Split('-')[0]
            & $Viewer $mount "$arm/$mode" --config "$Out/$config-$stage.json" --capture-spawn "$arm/$mode-$run.png" --capture-spawn-wait-ray-volume *> "$arm/$mode-$run.log"
            if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $variant/$mode/$run" }
        }
    }
}
```

The clear branch is outside the useful centre receiver segments. The crossing branch intersects ten of those segments in both field layouts, while other rays continue to receive the donor. `geometry.json` reports the independent +Z prediction for the centre pixel. The clear value is about 126 incident units for the whole-room field and 147 for the paged field. The crossing value remains positive at about 30 and 35 units respectively. These are nominal-camera predictions derived from the donor geometry. The raster frame verifies the actual pixel.

- In all branches require the current `ray_irradiance` source, completed trace, publication and raster-ready receipt. In the skinned arms require `skin_gpu_ready`, the expected box count and no actor BLAS product. In the crossing arm require both `region_unknown > 0` and remaining lit rays. Within each field layout compare normal and muted runs with identical camera, source, triangles and matching pose-independent ray counters.
- For whole-room loose and pack, inspect the centre receiver region of the ordinary paired images. Require a repeated positive normal-minus-muted change in the original and clear arms and a smaller positive change in the crossing arm. The same two cooked whole-room mounts should reproduce the paired result. The output is display RGB. The whole-room path has no out-of-field opaque witness for the deferred HDR phase gate.
- For the paged pack, use the eight matched deferred `viewport_hdr` phases and exact bound generation, G-buffer and atlas lobe records. Require a positive centre HDR response within the independent +Z prediction tolerance used by the wall gate, with invariant outside-control HDR within each arm. Paged and whole-room probe lattices differ, so compare each against its own prediction.

The fixture generator and all nine cook commands run without the viewer. The native viewer receipts and optical comparisons require a candidate executable.
