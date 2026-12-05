param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Inputs,
    [Parameter(Mandatory)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$gpuCapture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
$exe = (Resolve-Path -LiteralPath $Viewer).Path
$env:MUNDUS_DIAGNOSTIC_VIEWER = $exe
$fixture = (Resolve-Path -LiteralPath $Inputs).Path
$reduce = Join-Path $PSScriptRoot 'compare_skin.py'
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Use a fresh native output directory.' }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$files = @($exe, (Join-Path (Split-Path $exe) 'nvngx_dlss.dll'), $PSCommandPath, $reduce)
$files += @('compare_hdr.py', 'compare_wall.py', 'prepare_skin.py', 'wall_geometry.py') | ForEach-Object { Join-Path $PSScriptRoot $_ }
$hashes = Get-FileHash -LiteralPath $files | Select-Object Path, Hash | ConvertTo-Json
$hashes | Set-Content -Encoding utf8NoBOM -LiteralPath "$out/native-input-hashes.json"
python -B $reduce $fixture | Set-Content -Encoding utf8NoBOM -LiteralPath "$out/pinned-inputs.json"
if ($LASTEXITCODE -ne 0) { throw "Input verification failed. Read $out/pinned-inputs.json." }
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,mundus_viewer::rtgi::receiver=debug,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR = '1'
foreach ($mode in @('loose', 'pack', 'paged')) {
    $mount = if ($mode -eq 'loose') { '--loose' } else { '--pack' }
    $layout = if ($mode -eq 'paged') { 'paged' } else { 'whole' }
    foreach ($variant in @('original', 'clear', 'crossing')) {
        $run = (New-Item -ItemType Directory -Path "$out/$variant/$mode").FullName
        foreach ($arm in @('a1', 'b1', 'b2', 'a2')) {
            $stage = if ($arm.StartsWith('a')) { 'muted' } else { 'normal' }
            $settings = "$fixture/$layout-$stage.json"
            python -B $gpuCapture --inherit-render-environment "$run/$arm.log" -- $exe $mount "$fixture/$variant/$mode" --config $settings --capture-spawn "$run/$arm.png" --capture-spawn-wait-ray-volume
            if ($LASTEXITCODE -ne 0) { throw "Viewer failed. Read $run/$arm.log." }
        }
    }
}
$finishedHashes = Get-FileHash -LiteralPath $files | Select-Object Path, Hash | ConvertTo-Json
if ($finishedHashes -ne $hashes) { throw 'Viewer, DLSS library, or capture scripts changed during the run.' }
python -B $reduce $fixture $out | Tee-Object -FilePath "$out/comparison.json"
exit $LASTEXITCODE
