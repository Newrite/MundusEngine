# Fixed-camera optical gate. Run only in the coordinator's native GPU slot.
param(
    [Parameter(Mandatory)][string] $Viewer,
    [Parameter(Mandatory)][string] $DataRoot,
    [Parameter(Mandatory)][string] $OutputDirectory
)

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
$root = (Resolve-Path -LiteralPath $DataRoot).Path
$packs = @(
    @('target/cooked-placement-pages/coastal-pack', '500f373c0d615da0a9597efef217ea2592c4f1028777e391310f17c78047fa02'),
    @('artifacts/rtgi-120/high-flight/a5c399a/donor-controls/11-67/spawn-pack', 'de058a595d22ffe63f62ddab7c155a421e6aa6ca93ec72f2da4bc1811b12f6bf'),
    @('artifacts/rtgi-120/high-flight/a5c399a/donor-controls/11-67/sun-pack', '659a4d834f92067c29a04c9c6c4bd93c9f7d478007fdef7c499299b7c56de244')
)
$packArgs = @()
foreach ($pack in $packs) {
    $packDir = Join-Path $root $pack[0]
    if ((Get-FileHash -LiteralPath (Join-Path $packDir 'active.idx')).Hash -ne $pack[1]) {
        throw "Optical fixture index changed in $packDir"
    }
    $packArgs += @('--pack', $packDir)
}
if (Test-Path -LiteralPath $OutputDirectory) { throw "Use a fresh output directory." }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$normal = Join-Path $out 'normal.json'
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'coastal-hdr.json') -Destination $normal
$config = Get-Content -Raw -LiteralPath $normal | ConvertFrom-Json -AsHashtable
$config.ray_irradiance.receiver.hdr_mute_probe_rgb = $true
$muted = Join-Path $out 'muted.json'
$config | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $muted

$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,mundus_viewer::rtgi::receiver=debug,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR = '1'
Get-FileHash -LiteralPath $normal,$muted,$exe,(Join-Path (Split-Path $exe) 'nvngx_dlss.dll') |
    Select-Object Path,Hash | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'hashes.json')
$logs = @()
foreach ($arm in @('a1','b1','b2','a2')) {
    $file = if ($arm.StartsWith('a')) { $muted } else { $normal }
    $log = Join-Path $out "$arm.log"
    & $exe @packArgs --config $file --capture-spawn (Join-Path $out "$arm.png") --capture-spawn-wait-terrain --capture-spawn-wait-ray-volume *> $log
    if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $arm. See $log." }
    $logs += $log
}
python (Join-Path $PSScriptRoot 'compare_hdr.py') @logs | Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
