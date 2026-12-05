# Each invocation edits the same real raster source on, off and restored.
param([Parameter(Mandatory)][string]$Viewer,[Parameter(Mandatory)][string]$Cook,[Parameter(Mandatory)][string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
$gpuCapture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
$exe=(Resolve-Path -LiteralPath $Viewer).Path
$cooker=(Resolve-Path -LiteralPath $Cook).Path
$env:MUNDUS_DIAGNOSTIC_VIEWER = $exe
python -B (Join-Path $PSScriptRoot 'spot_fixture.py') $OutputDirectory --cooker $cooker
if ($LASTEXITCODE -ne 0) { throw 'Spot fixture preparation failed.' }
$out=(Resolve-Path -LiteralPath $OutputDirectory).Path
$inputs=@($exe,$cooker,(Join-Path (Split-Path $exe) 'nvngx_dlss.dll'),(Join-Path $out 'normal.json'),(Join-Path $out 'muted.json'),$PSCommandPath)
foreach ($variant in @('open','blocked','offcone')) {
    $directory=Join-Path $out $variant
    $source=Join-Path $directory 'source'
    $pack=Join-Path $directory 'pack'
    & $cooker --placement-pages $source $pack *> (Join-Path $directory 'cook.log')
    if ($LASTEXITCODE -ne 0) { throw "Cook failed in $directory." }
    $inputs+=@(Get-ChildItem $source -File -Recurse | Select-Object -ExpandProperty FullName)
    $inputs+=@(Join-Path $pack 'active.idx')
}
$inputs+=@('spot_fixture.py','compare_spot.py','wall_geometry.py','compare_wall.py','compare_workgroups.py','compare_hdr.py','compare_editor.py' | ForEach-Object {Join-Path $PSScriptRoot $_})
Get-FileHash -LiteralPath $inputs | Select-Object Path,Hash | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'hashes.json')
$env:WGPU_BACKEND='vulkan'
$env:RUST_LOG='info,mundus_viewer::rtgi::receiver=debug,mundus_viewer::rtgi::gpu::batches=debug,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR='1'
foreach ($arm in @('a1','b1','b2','a2')) {
    $order=if ($arm -in @('b1','a2')) { 'offcone','blocked','open' } else { 'open','blocked','offcone' }
    $cfg=if ($arm.StartsWith('a')) { 'muted.json' } else { 'normal.json' }
    foreach ($variant in $order) {
        $directory=Join-Path $out $variant
        python -B $gpuCapture --inherit-render-environment (Join-Path $directory "$arm.log") -- $exe --pack (Join-Path $directory 'pack') --config (Join-Path $out $cfg)
        if ($LASTEXITCODE -ne 0) { throw "Spot proof failed in $directory/$arm.log." }
    }
}
python -B (Join-Path $PSScriptRoot 'compare_spot.py') $out | Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
