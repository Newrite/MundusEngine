param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
python -B (Join-Path $PSScriptRoot 'prepare_editor.py') $OutputDirectory
if ($LASTEXITCODE -ne 0) { throw 'Editor fixture preflight failed.' }
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$source = Join-Path $out 'source'
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR = '1'
$inputs = @($exe, (Join-Path (Split-Path $exe) 'nvngx_dlss.dll'),
    (Join-Path $out 'normal.json'), (Join-Path $out 'muted.json'))
$inputs += @(Get-ChildItem -LiteralPath $source -File -Recurse | Select-Object -ExpandProperty FullName)
foreach ($arm in @('a1','b1','b2','a2')) {
    $cfg = if ($arm.StartsWith('a')) { 'muted.json' } else { 'normal.json' }
    $dir = Join-Path $out $arm
    $user = Join-Path $dir 'user'
    & $exe --loose $source --editor $user --config (Join-Path $out $cfg) --ray-editor-route $dir *> (Join-Path $out "$arm.log")
    if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $arm. Read $out/$arm.log." }
    $inputs += @((Join-Path $user 'world/portal-lab/edits.json'), (Join-Path $dir 'saved-layer-pack/active.idx'))
}
Get-FileHash -LiteralPath $inputs | Select-Object Path,Hash | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'hashes.json')
python -B (Join-Path $PSScriptRoot 'compare_editor.py') $out | Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
