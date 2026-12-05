param(
    [ValidateSet('Lane','RayGroup','RayGroupAdaptive','RayGroupPrepared')][string]$TraceTrial,
    [Parameter(Mandatory)][string]$Viewer,
    [string]$Cook,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [switch]$Cut
)
$ErrorActionPreference = 'Stop'
$gpuCapture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
if (!$Cook) { $Cook = Join-Path (Split-Path $exe) 'mundus-cook.exe' }
$cooker = (Resolve-Path -LiteralPath $Cook).Path
$env:MUNDUS_DIAGNOSTIC_VIEWER = $exe
$mode = @()
if ($Cut) { $mode += '--cut' }
python -B (Join-Path $PSScriptRoot 'prepare_editor.py') $OutputDirectory --cooker $cooker @mode
if ($LASTEXITCODE -ne 0) { throw 'Editor fixture preflight failed.' }
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
if ($TraceTrial) {
    foreach ($name in @('normal.json','muted.json')) {
        $path = Join-Path $out $name
        $cfg = Get-Content -Raw -LiteralPath $path | ConvertFrom-Json -AsHashtable
        $cfg.ray_irradiance.ray_workgroups = $TraceTrial -ne 'Lane'
        $cfg.ray_irradiance.adaptive_trace_batches = $TraceTrial -in @('RayGroupAdaptive','RayGroupPrepared')
        $cfg.ray_irradiance.prewarm_authored_scene = $TraceTrial -eq 'RayGroupPrepared'
        $cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $path
    }
}
$source = Join-Path $out 'source'
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
if ($TraceTrial) { $env:RUST_LOG += ',mundus_viewer::rtgi::gpu::batches=debug' }
$env:NO_COLOR = '1'
$inputs = @($exe, $cooker, (Join-Path (Split-Path $exe) 'nvngx_dlss.dll'),
    (Join-Path $out 'normal.json'), (Join-Path $out 'muted.json'))
if ($Cut) {
    $inputs += @($PSCommandPath)
    $inputs += @('prepare_editor.py','compare_editor.py','wall_geometry.py','compare_wall.py','compare_hdr.py','wall-hdr.json' |
        ForEach-Object { Join-Path $PSScriptRoot $_ })
    $manifest = Join-Path (Split-Path $exe) 'binary.json'
    if (Test-Path -LiteralPath $manifest) {
        $build = Get-Content -Raw -LiteralPath $manifest | ConvertFrom-Json
        if ($build.viewer.sha256 -ne (Get-FileHash -LiteralPath $exe).Hash) { throw 'Viewer differs from its build receipt.' }
        Copy-Item -LiteralPath $manifest -Destination (Join-Path $out 'binary.json')
    }
}
$inputs += @(Get-ChildItem -LiteralPath $source -File -Recurse | Select-Object -ExpandProperty FullName)
foreach ($arm in @('a1','b1','b2','a2')) {
    $cfg = if ($arm.StartsWith('a')) { 'muted.json' } else { 'normal.json' }
    $dir = Join-Path $out $arm
    $user = Join-Path $dir 'user'
    python -B $gpuCapture --inherit-render-environment (Join-Path $out "$arm.log") -- $exe --loose $source --editor $user --config (Join-Path $out $cfg) --ray-editor-route $dir
    if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $arm. Read $out/$arm.log." }
    $inputs += @((Join-Path $user 'world/portal-lab/edits.json'), (Join-Path $dir 'saved-layer-pack/active.idx'))
}
Get-FileHash -LiteralPath $inputs | Select-Object Path,Hash | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'hashes.json')
python -B (Join-Path $PSScriptRoot 'compare_editor.py') $out @mode | Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
