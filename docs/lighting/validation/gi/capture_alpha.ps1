param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Inputs,
    [Parameter(Mandatory)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
$usage = & $exe --help
if ($LASTEXITCODE -ne 0 -or ($usage -join "`n") -notmatch '--texture-gpu-bytes(?:[\s,]|$)') {
    throw 'Use the archived viewer from revision 4d1b55bd for the coarse-tail control.'
}
$fixture = (Resolve-Path -LiteralPath $Inputs).Path
$reduce = Join-Path $PSScriptRoot 'compare_alpha.py'
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Use a fresh native output directory.' }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$files = @($exe, (Join-Path (Split-Path $exe) 'nvngx_dlss.dll'), $PSCommandPath, $reduce)
$files += @('compare_hdr.py', 'compare_wall.py', 'wall_geometry.py', 'prepare_alpha.py') | ForEach-Object { Join-Path $PSScriptRoot $_ }
$hashes = Get-FileHash -LiteralPath $files | Select-Object Path, Hash | ConvertTo-Json
$hashes | Set-Content -Encoding utf8NoBOM -LiteralPath "$out/native-input-hashes.json"
python -B $reduce $fixture | Set-Content -Encoding utf8NoBOM -LiteralPath "$out/pinned-inputs.json"
if ($LASTEXITCODE -ne 0) { throw "Input verification failed. Read $out/pinned-inputs.json." }
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,mundus_viewer::rtgi::receiver=debug,wgpu_core=warn,wgpu_hal=error'
$env:MUNDUS_ROUTE_TRACY = '0'
$env:NO_COLOR = '1'
foreach ($mode in @('opaque', 'covered', 'holes', 'ambiguous', 'batched', 'coarse')) {
    $pack = if ($mode -eq 'coarse') { 'covered' } else { $mode }
    $extra = if ($mode -eq 'coarse') { @('--texture-gpu-bytes','100') } else { @() }
    $run = (New-Item -ItemType Directory -Path "$out/$mode").FullName
    foreach ($arm in @('a1', 'b1', 'b2', 'a2')) {
        $busy = @(Get-Process -Name 'Wow*','WorldOfWarcraft*','mundus-viewer*','PresentMon*',
            'tracy-capture*','cargo','rustc','link','lld-link','mundus-cook' -ErrorAction SilentlyContinue)
        if ($busy.Count) { throw "Native host occupied: $($busy.ProcessName -join ', ')" }
        $stage = if ($arm.StartsWith('a')) { 'muted' } else { 'normal' }
        & $exe --pack "$fixture/$pack/pack" --config "$fixture/$stage.json" @extra --capture-spawn "$run/$arm.png" --capture-spawn-wait-ray-volume *> "$run/$arm.log"
        if ($LASTEXITCODE -ne 0) { throw "Viewer failed. Read $run/$arm.log." }
    }
}
if ((Get-FileHash -LiteralPath $files | Select-Object Path, Hash | ConvertTo-Json) -ne $hashes) {
    throw 'Viewer, DLSS library, or capture scripts changed during the run.'
}
python -B $reduce $fixture $out | Tee-Object -FilePath "$out/comparison.json"
exit $LASTEXITCODE
