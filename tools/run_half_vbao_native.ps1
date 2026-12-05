param(
    [Parameter(Mandatory)] [string] $Fixture,
    [Parameter(Mandatory)] [string] $BinaryPin,
    [switch] $DepthNormals,
    [switch] $Interactive,
    [switch] $CheckOnly
)
$ErrorActionPreference = 'Stop'
$Fixture = (Resolve-Path -LiteralPath $Fixture).Path
$BinaryPin = (Resolve-Path -LiteralPath $BinaryPin).Path
$inputsPath = Join-Path $Fixture 'inputs.json'
$inputs = Get-Content -Raw -LiteralPath $inputsPath | ConvertFrom-Json
$binary = Get-Content -Raw -LiteralPath $BinaryPin | ConvertFrom-Json
$extent = $inputs.resolution -join 'x'
if ($extent -notin '960x720','3440x1440') { throw "Unexpected AO witness extent: $extent" }
function Read-Hash($Path) { (Get-FileHash -LiteralPath $Path).Hash.ToLowerInvariant() }
foreach ($pin in $inputs.sha256.PSObject.Properties) {
    if ((Read-Hash (Join-Path $Fixture $pin.Name)) -ine $pin.Value) { throw "Fixture pin mismatch: $($pin.Name)" }
}
foreach ($pin in $inputs.tools_sha256.PSObject.Properties) {
    if ((Read-Hash (Join-Path $PSScriptRoot $pin.Name)) -ine $pin.Value) { throw "Fixture tool pin mismatch: $($pin.Name)" }
}
foreach ($file in $binary.viewer, $binary.dll) {
    if ((Read-Hash $file.path) -ine $file.sha256) { throw "Release pin mismatch: $($file.path)" }
}
$viewer = (Resolve-Path -LiteralPath $binary.viewer.path).Path
if ((Split-Path -Parent $viewer) -ine (Split-Path -Parent (Resolve-Path -LiteralPath $binary.dll.path).Path)) {
    throw 'Pinned native DLL must sit beside the viewer'
}
if ($CheckOnly) { Write-Output "Verified AO witness and release $($binary.source)"; return }

$busy = @(Get-Process -Name 'mundus-viewer*','PresentMon*','tracy-capture*','cargo','rustc','link','lld-link','mundus-cook','Wow*' -ErrorAction SilentlyContinue)
if ($busy.Count) { throw "Native capture host occupied: $($busy.ProcessName -join ', ')" }
$captures = Join-Path $Fixture 'captures'
if (Test-Path -LiteralPath $captures) { throw "Capture directory already exists: $captures" }
$null = New-Item -ItemType Directory -Path $captures
Copy-Item -LiteralPath $BinaryPin -Destination (Join-Path $captures 'binary.json')
$manifestHash = Read-Hash $BinaryPin
$fixtureHash = Read-Hash $inputsPath
$saved = @{}
$envNames = @('WGPU_BACKEND','RUST_LOG','MUNDUS_ROUTE_TRACY','MUNDUS_C3_DEPTH_PROBE','MUNDUS_C3_VALLEY_STILL_PNG','MUNDUS_AO_DEPTH_NORMALS')
foreach ($name in $envNames) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
try {
    $env:WGPU_BACKEND = 'vulkan'
    $env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
    $env:MUNDUS_ROUTE_TRACY = '0'
    Remove-Item Env:MUNDUS_C3_DEPTH_PROBE,Env:MUNDUS_C3_VALLEY_STILL_PNG -ErrorAction SilentlyContinue
    [Environment]::SetEnvironmentVariable('MUNDUS_AO_DEPTH_NORMALS', $null, 'Process')
    if ($DepthNormals) { $env:MUNDUS_AO_DEPTH_NORMALS = '1' }
    foreach ($pose in $inputs.arms.PSObject.Properties) {
        $poseDir = Join-Path $captures $pose.Name
        $null = New-Item -ItemType Directory -Path $poseDir
        $world = Join-Path $Fixture "worlds/$($pose.Name)"
        foreach ($arm in $pose.Value) {
            $configName = "$arm.json"
            $config = Join-Path $Fixture $configName
            $image = Join-Path $poseDir "$arm.ao"
            $stderr = Join-Path $poseDir "$arm.stderr.log"
            $stdout = Join-Path $poseDir "$arm.stdout.log"
            $argv = @('--loose', $world, '--config', $config, '--capture-spawn-ao', $image, '--capture-spawn-wait-terrain')
            $target = 'window'
            if ($Interactive) {
                & $viewer @argv 1> $stdout 2> $stderr
            } else {
                $target = 'image'
                $argv = @('--headless') + $argv
                & python -B (Join-Path $PSScriptRoot 'gpu_capture.py') $stderr -- $viewer @argv
            }
            if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $image -PathType Leaf)) {
                throw "Viewer failed at $($pose.Name)/$arm, see $stderr"
            }
            $log = Get-Content -Raw -LiteralPath $stderr
            $effective = $log -split '\r?\n' | Where-Object { $_ -match 'main view lighting settings' } | Select-Object -First 1
            $resolution, $quality = $arm -split '-'
            $grass = if ($pose.Name -eq 'no-grass') { 'grass_fields=0\b' } else { 'grass_fields=[1-9]\d*\b' }
            $metadata = [regex]::Match($log, "spawn AO visibility saved mesh_frame=(\d+) render_frame=(\d+) size=$extent bytes_per_texel=([24])")
            if ($log -match '\bERROR\b|Validation Error|panicked at|mode=DLAA' -or $log -notmatch 'backend: Vulkan,' -or
                $log -notmatch "spawn capture terrain ready space=witness .* $grass" -or -not $metadata.Success -or
                $effective -notmatch "ambient_occlusion: Vbao\(.*quality: $quality, resolution: $resolution," -or
                $effective -notmatch 'contact_shadows: (None|Disabled)') {
                throw "Invalid native AO witness at $($pose.Name)/$arm, see $stderr"
            }
            if ($DepthNormals) {
                $depthState = if ($arm -eq 'half-low') {
                    'added_normal_prepass: false, depth_normals: true'
                } else { 'added_normal_prepass: true, depth_normals: false' }
                if ($effective -notmatch $depthState) {
                    throw "Wrong effective normal source at $($pose.Name)/$arm, see $stderr"
                }
                if ($arm -eq 'half-low' -and $log -notmatch 'VBAO geometry bound from native depth .*normal_attachment=false') {
                    throw "Native depth geometry was unavailable at $($pose.Name)/$arm, see $stderr"
                }
            }
            [ordered]@{
                source = $binary.source
                tree = $binary.tree
                viewer_sha256 = $binary.viewer.sha256.ToLowerInvariant()
                binary_pin_sha256 = $manifestHash
                fixture_sha256 = $fixtureHash
                pose = $pose.Name
                arm = $arm
                command_arguments = $argv
                process_exit = 0
                render_target = $target
                config_sha256 = $inputs.sha256.$configName
                image_sha256 = Read-Hash $image
                log_sha256 = Read-Hash $stderr
                mesh_frame = [uint64] $metadata.Groups[1].Value
                render_frame = [uint32] $metadata.Groups[2].Value
                bytes_per_texel = [int] $metadata.Groups[3].Value
            } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $poseDir "$arm.json") -Encoding utf8NoBOM
            Write-Output "$($pose.Name)/$arm $image"
        }
    }
} finally {
    foreach ($name in $envNames) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
}
