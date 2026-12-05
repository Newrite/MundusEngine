# Native fixed-camera fixture. Run in the coordinator's exclusive GPU lane.
param(
    [ValidateSet('Lane','RayGroup','RayGroupAdaptive')][string]$TraceTrial,
    [Parameter(Mandatory)][string] $Viewer,
    [Parameter(Mandatory)][string] $Cook,
    [Parameter(Mandatory)][string] $OutputDirectory
)
$ErrorActionPreference = 'Stop'
$gpuCapture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
$cooker = (Resolve-Path -LiteralPath $Cook).Path
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../../../data/rtgi-wall')).Path
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Use a fresh output directory.' }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$env:MUNDUS_DIAGNOSTIC_VIEWER = $exe
python -B (Join-Path $PSScriptRoot 'wall_geometry.py') --viewer $exe | Tee-Object -FilePath (Join-Path $out 'geometry.json')
if ($LASTEXITCODE -ne 0) { throw 'Fixture geometry check failed.' }
$cfgNormal = Join-Path $out 'normal.json'
$cfgMuted = Join-Path $out 'muted.json'
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'wall-hdr.json') -Destination $cfgNormal
$cfg = Get-Content -Raw -LiteralPath $cfgNormal | ConvertFrom-Json -AsHashtable
if ($TraceTrial) {
    $cfg.ray_irradiance.ray_workgroups = $TraceTrial -ne 'Lane'
    $cfg.ray_irradiance.adaptive_trace_batches = $TraceTrial -eq 'RayGroupAdaptive'
    $cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $cfgNormal
}
$cfg.ray_irradiance.receiver.hdr_mute_probe_rgb = $true
$cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $cfgMuted

$hashInputs = @($exe,$cooker,(Join-Path (Split-Path $exe) 'nvngx_dlss.dll'),$cfgNormal,$cfgMuted)
foreach ($variant in @('white','black')) {
    $directory = (New-Item -ItemType Directory -Path (Join-Path $out $variant)).FullName
    $authored = Join-Path $directory 'source'
    Copy-Item -LiteralPath $source -Destination $authored -Recurse
    $index = Join-Path $authored 'world/portal-lab/index.json'
    if ($variant -eq 'black') {
        $author = Join-Path $PSScriptRoot '../../../../tools/native_record_authoring.py'
        python -B $author $authored mundus.rtgi-wall donor 0 0 0 --cooker $cooker
        if ($LASTEXITCODE -ne 0) { throw 'Failed to author the black donor material.' }
    }
    $pack = Join-Path $directory 'pack'
    & $cooker --placement-pages $authored $pack *> (Join-Path $directory 'cook.log')
    if ($LASTEXITCODE -ne 0) { throw "Fixture cook failed in $directory." }
    $hashInputs += @($index,(Join-Path $authored 'records/package.kdl'),(Join-Path $authored 'world/portal-lab/wall.json'),(Join-Path $authored 'world/portal-lab/meshes/receiver.mesh'),(Join-Path $pack 'active.idx'))
}
Get-FileHash -LiteralPath $hashInputs | Select-Object Path,Hash | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'hashes.json')
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,mundus_viewer::rtgi::receiver=debug,wgpu_core=warn,wgpu_hal=error'
if ($TraceTrial) { $env:RUST_LOG += ',mundus_viewer::rtgi::gpu::batches=debug' }
$env:NO_COLOR = '1'
foreach ($run in @('white/a1','black/a1','black/b1','white/b1','white/b2','black/b2','black/a2','white/a2')) {
    $variant,$arm = $run.Split('/')
    $directory = Join-Path $out $variant
    $settings = if ($arm.StartsWith('a')) { $cfgMuted } else { $cfgNormal }
    python -B $gpuCapture --inherit-render-environment (Join-Path $directory "$arm.log") -- $exe --pack (Join-Path $directory 'pack') --config $settings --capture-spawn (Join-Path $directory "$arm.png") --capture-spawn-wait-ray-volume
    if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $run. Read $directory/$arm.log." }
}
python (Join-Path $PSScriptRoot 'compare_wall.py') $out | Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
