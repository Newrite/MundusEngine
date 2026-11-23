# Coastal primary water visibility

This opt-in diagnostic replays the current prepared authored planar-water draws on the primary eye. Both queries use the stock water draw tuple, current shader and material bindings, physical viewport, jitter and draw order. One pass loads and stores the primary opaque D32 with depth writes disabled. The other uses a private D32 clear of zero, which is equivalent to turning off the current reverse-Z `GreaterEqual` test for clipped geometry. Both use a private color attachment. No world or renderer policy changes.

Set `MUNDUS_PLANAR_WATER_VISIBILITY` to the earliest app frame to sample. The probe waits for the mesh, texture and terrain streams and current reciprocal camera link, checks that the prepared command roster closes, and records once. It declines displaced water, missing or changed commands, multisampled/scaled depth, and transmissive work that may have changed opaque D32. An unavailable status is separate from a query result. The receipt includes the app frame, exact eye/mirror/generation, depth texture, physical extent, recorded view/projection/jitter and mesh/material/pipeline identities. Preserve the log and its binary/source and mount pins.

## Native arms

Build and freeze this branch's viewer and adjacent DLAA DLL. Use the three original Coastal catalogs and the hybrid profile at 3440 × 1440 native DLAA. Verify hashes against the existing package manifest.

```powershell
$root = 'F:/MundusEngine'
$coastal = "$root/artifacts/lighting/recovery/package-baselines-ed06805"
$pins = Get-Content "$coastal/manifest.json" -Raw | ConvertFrom-Json
$harness = Join-Path $root $pins.tools.harness.path
$mounts = @($pins.mounts_in_cli_order | ForEach-Object { Join-Path $root $_.directory })
$config = "$coastal/hybrid-candidate.json"
$scout = "$root/artifacts/lighting/recovery/architecture-native-verifier/optics-scout-50d8"
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$env:MUNDUS_ROUTE_TRACY = '0'
$env:MUNDUS_PLANAR_WATER_VISIBILITY = '238'
& $harness -Mount $mounts[0] -AdditionalPackedMount $mounts[1..2] -Backend pack `
  -SourceCommit $source -Viewer $viewer -Config $config -Profile valley-still `
  -Pitch -4 -Altitude 250 -TimeoutSeconds 180 -Evidence "$evidence/west"
$env:MUNDUS_PLANAR_WATER_VISIBILITY = '0'
$argsForMounts = @($mounts | ForEach-Object { '--pack'; $_ })
& $viewer @argsForMounts --pack "$scout/spawn-pack" --config $config `
  --capture-spawn "$evidence/shore.png" --capture-spawn-wait-terrain `
  --capture-spawn-fixed-environment --capture-spawn-fixture "$scout/presentation-only.json" `
  1> "$evidence/shore.stdout.log" 2> "$evidence/shore.stderr.log"
Remove-Item Env:MUNDUS_PLANAR_WATER_VISIBILITY -ErrorAction SilentlyContinue
```

Join west's `planar water visibility submitted` app frame to the actual held west row and graphics submission. The shore overlay changes only the authored spawn, to [9630, 8, 5080.7393] looking west at −20°. Confirm its actual pose from the receipt. Require positive `raw_depth_test` and `raw_clear_depth` there. For west, positive clear-depth and zero primary-depth query results establish depth rejection at that sampled view. Two zeros leave the depth-rejection experiment unqualified. A closed empty prepared roster identifies a separate upstream visibility case. Keep the raw backend query results and interpret them as zero/nonzero, not as unique viewport pixels.

This diagnosis does not identify the reflected donor, establish the color contribution of either water tap, or measure steady frame cost. The diagnostic submits two extra water passes and allocates private color/depth for that frame.
