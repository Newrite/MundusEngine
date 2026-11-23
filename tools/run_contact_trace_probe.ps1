param(
    [Parameter(Mandatory)] [string] $BinaryPin,
    [Parameter(Mandatory)] [string] $Config,
    [Parameter(Mandatory)] [string] $FixedInputs,
    [Parameter(Mandatory)] [string] $Evidence,
    [switch] $Forward,
    [switch] $AmbientOcclusion,
    [switch] $NormalPrepass,
    [switch] $InclusiveAo,
    [switch] $DepthNormals,
    [switch] $AoReplayControl,
    [switch] $CheckOnly
)
$ErrorActionPreference = 'Stop'
$BinaryPin = (Resolve-Path -LiteralPath $BinaryPin).Path
$Config = (Resolve-Path -LiteralPath $Config).Path
$FixedInputs = (Resolve-Path -LiteralPath $FixedInputs).Path
$Evidence = [IO.Path]::GetFullPath($Evidence)
$binary = Get-Content -Raw -LiteralPath $BinaryPin | ConvertFrom-Json
$fixed = Get-Content -Raw -LiteralPath $FixedInputs | ConvertFrom-Json
$settings = Get-Content -Raw -LiteralPath $Config | ConvertFrom-Json
function Confirm-Hash($Path, $Hash) {
    if ((Get-FileHash -LiteralPath $Path).Hash -ine $Hash) { throw "Pin mismatch: $Path" }
}
Confirm-Hash $binary.viewer.path $binary.viewer.sha256
Confirm-Hash $binary.dll.path $fixed.dll_sha256
Confirm-Hash $fixed.harness $fixed.harness_sha256
foreach ($mount in $fixed.mounts) { Confirm-Hash $mount.path $mount.sha256 }
if ($binary.source -cnotmatch '^[0-9a-f]{40}$' -or $binary.tree -cnotmatch '^[0-9a-f]{40}$' -or
    $binary.dll.sha256 -ine $fixed.dll_sha256) { throw 'Wrong release or DLAA pin' }
if ($InclusiveAo) { $NormalPrepass = $true }
if ($DepthNormals -and $NormalPrepass) { throw 'Depth normals do not own a normal pass to replay' }
if ($AoReplayControl -and -not $DepthNormals) { throw 'AO replay control requires native depth normals' }
if ($DepthNormals) { $AmbientOcclusion = $true }
if ($NormalPrepass) { $AmbientOcclusion = $true }
if ($Forward -and $AmbientOcclusion) { throw 'Select one replay effect' }
if (-not ($settings.static_mesh_batch_deferred -and
    $settings.dlaa -and $settings.profiling.gpu_frame_timing -and $settings.profiling.gpu_pass_rows -and
    ($settings.window.resolution -join 'x') -eq '3440x1440')) {
    throw 'Fixture requires 3440x1440 native DLAA, deferred scenery and GPU rows'
}
if ($AmbientOcclusion) {
    $ao = $settings.lighting.ambient_occlusion
    if (-not $ao.enabled -or $ao.quality -ne 'low' -or $ao.resolution -ne 'half' -or
        $settings.lighting.contact_shadows.enabled) {
        throw 'AO application fixture requires low half VBAO with contact disabled'
    }
} elseif (-not $settings.lighting.contact_shadows.enabled) {
    throw 'Contact probe fixture requires contact shadows'
}
if ($CheckOnly) { Write-Output "Verified probe launch inputs for $($binary.source)"; return }
if (Test-Path -LiteralPath $Evidence) { throw "Evidence already exists: $Evidence" }
$busy = @(Get-Process -Name 'Wow*','mundus-viewer*','PresentMon*','tracy-capture*','cargo','rustc','link','lld-link','mundus-cook' -ErrorAction SilentlyContinue)
if ($busy.Count) { throw "Native host occupied: $($busy.ProcessName -join ', ')" }
$display = Get-CimInstance Win32_VideoController | Where-Object Name -like '*RTX 4070*'
if ($display.CurrentHorizontalResolution -ne 3440 -or $display.CurrentVerticalResolution -ne 1440 -or $display.CurrentRefreshRate -ne 120) {
    throw 'Expected RTX 4070 display mode 3440x1440 120 Hz'
}
$probes = @('MUNDUS_CONTACT_TIMING_PROBE','MUNDUS_CONTACT_FORWARD_TIMING_PROBE','MUNDUS_AO_SHADING_TIMING_PROBE','MUNDUS_CAPTURE_AO_GUIDES','MUNDUS_AO_NORMAL_PREPASS_TIMING_PROBE','MUNDUS_AO_INCLUSIVE_TIMING_PROBE','MUNDUS_AO_DEPTH_NORMALS','MUNDUS_AO_REPLAY_CONTROL','MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS')
$names = $probes + @('WGPU_BACKEND','MUNDUS_ROUTE_TRACY','RUST_LOG','MUNDUS_C3_DEPTH_PROBE','MUNDUS_C3_VALLEY_STILL_PNG')
$saved = @{}
foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
try {
    foreach ($name in $probes) { [Environment]::SetEnvironmentVariable($name, $null, 'Process') }
    if ($InclusiveAo) { $env:MUNDUS_AO_INCLUSIVE_TIMING_PROBE = '1' }
    elseif ($AmbientOcclusion) { $env:MUNDUS_AO_SHADING_TIMING_PROBE = '1' }
    elseif ($Forward) { $env:MUNDUS_CONTACT_FORWARD_TIMING_PROBE = '1' }
    else { $env:MUNDUS_CONTACT_TIMING_PROBE = '1' }
    if ($DepthNormals) { $env:MUNDUS_AO_DEPTH_NORMALS = '1' }
    if ($AoReplayControl) { $env:MUNDUS_AO_REPLAY_CONTROL = '1' }
    if ($NormalPrepass) {
        $env:MUNDUS_AO_NORMAL_PREPASS_TIMING_PROBE = '1'
    }
    if ($NormalPrepass -or $DepthNormals) {
        $env:MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS = '32'
    }
    $env:WGPU_BACKEND = 'vulkan'
    $env:MUNDUS_ROUTE_TRACY = '0'
    $env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
    Remove-Item Env:MUNDUS_C3_DEPTH_PROBE,Env:MUNDUS_C3_VALLEY_STILL_PNG -ErrorAction SilentlyContinue
    & $fixed.harness -Mount $fixed.mounts[0].mount -AdditionalPackedMount @($fixed.mounts[1].mount,$fixed.mounts[2].mount) `
        -Backend pack -SourceCommit $binary.source -Config $Config -Profile valley-still -Pitch -4 -Altitude 250 `
        -TimeoutSeconds 145 -Viewer $binary.viewer.path -Evidence $Evidence | Out-Host
    Copy-Item -LiteralPath $BinaryPin -Destination "$Evidence/binary.json"
} finally {
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
}
$reducerArgs = @('-B', "$PSScriptRoot/verify_contact_trace_probe.py", $Evidence,
    '--binary-pin', $BinaryPin, '--config', $Config, '--fixed-inputs', $FixedInputs)
if ($InclusiveAo) { $reducerArgs += '--inclusive-ao' }
elseif ($DepthNormals) { $reducerArgs += '--depth-normals' }
elseif ($NormalPrepass) { $reducerArgs += '--normal-prepass' }
elseif ($AmbientOcclusion) { $reducerArgs += '--ao' }
elseif ($Forward) { $reducerArgs += '--forward' }
if ($AoReplayControl) { $reducerArgs += '--ao-replay-control' }
python @reducerArgs
if ($LASTEXITCODE -ne 0) { throw "Lighting replay reduction failed at $Evidence" }
