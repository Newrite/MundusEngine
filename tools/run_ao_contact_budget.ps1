param(
    [Parameter(Mandatory)] [string] $Fixture,
    [Parameter(Mandatory)] [string] $BinaryPin,
    [switch] $CheckOnly
)
$ErrorActionPreference = 'Stop'
$Fixture = (Resolve-Path -LiteralPath $Fixture).Path
$BinaryPin = (Resolve-Path -LiteralPath $BinaryPin).Path
$inputsPath = Join-Path $Fixture 'inputs.json'
$inputs = Get-Content -Raw -LiteralPath $inputsPath | ConvertFrom-Json
$binary = Get-Content -Raw -LiteralPath $BinaryPin | ConvertFrom-Json
function Confirm-Hash($Path, $Hash) {
    if ((Get-FileHash -LiteralPath $Path).Hash -ine $Hash) { throw "Pin mismatch: $Path" }
}
foreach ($resource in @($inputs.base, $inputs.fixed, $binary.viewer, $binary.dll) + $inputs.helpers.PSObject.Properties.Value) {
    Confirm-Hash $resource.path $resource.sha256
}
foreach ($tool in $inputs.tools.PSObject.Properties) {
    Confirm-Hash (Join-Path $PSScriptRoot $tool.Name) $tool.Value
}
foreach ($config in $inputs.config_sha256.PSObject.Properties) {
    Confirm-Hash (Join-Path $Fixture "$($config.Name).json") $config.Value
}
$pins = Get-Content -Raw -LiteralPath $inputs.fixed.path | ConvertFrom-Json
Confirm-Hash $pins.harness $pins.harness_sha256
foreach ($mount in $pins.mounts) { Confirm-Hash $mount.path $mount.sha256 }
$viewer = (Resolve-Path -LiteralPath $binary.viewer.path).Path
$dll = (Resolve-Path -LiteralPath $binary.dll.path).Path
if ($binary.source -cnotmatch '^[0-9a-f]{40}$' -or $binary.tree -cnotmatch '^[0-9a-f]{40}$' -or
    (Split-Path -Parent $viewer) -ine (Split-Path -Parent $dll) -or $binary.dll.sha256 -ine $pins.dll_sha256) {
    throw 'Invalid release identity or DLAA runtime'
}
if ($CheckOnly) { Write-Output "Verified AO/contact cost fixture with release $($binary.source)"; return }

$busy = @(Get-Process -Name 'Wow*','mundus-viewer*','PresentMon*','tracy-capture*','cargo','rustc','link','lld-link','mundus-cook' -ErrorAction SilentlyContinue)
if ($busy.Count) { throw "Native measurement host occupied: $($busy.ProcessName -join ', ')" }
$display = Get-CimInstance Win32_VideoController | Where-Object Name -like '*RTX 4070*'
if ($display.CurrentHorizontalResolution -ne 3440 -or $display.CurrentVerticalResolution -ne 1440 -or $display.CurrentRefreshRate -ne 120) {
    throw 'Expected RTX 4070 display mode 3440x1440 120 Hz'
}
$runs = Join-Path $Fixture 'runs'
$null = New-Item -ItemType Directory -Path $runs -Force
$names = @('WGPU_BACKEND','MUNDUS_ROUTE_TRACY','RUST_LOG','MUNDUS_C3_DEPTH_PROBE','MUNDUS_C3_VALLEY_STILL_PNG')
$saved = @{}
foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
try {
    $env:WGPU_BACKEND = 'vulkan'
    $env:MUNDUS_ROUTE_TRACY = '0'
    $env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
    Remove-Item Env:MUNDUS_C3_DEPTH_PROBE,Env:MUNDUS_C3_VALLEY_STILL_PNG -ErrorAction SilentlyContinue
    foreach ($entry in $inputs.series) {
        $arm = $entry.arm
        $config = Join-Path $Fixture "$arm.json"
        $run = Join-Path $runs $entry.id
        if (Test-Path -LiteralPath $run) {
            Confirm-Hash "$run/binary.json" (Get-FileHash -LiteralPath $BinaryPin).Hash
            Confirm-Hash "$run/inputs.json" (Get-FileHash -LiteralPath $inputsPath).Hash
            Confirm-Hash "$run/viewer-config.json" $inputs.config_sha256.$arm
            Write-Output "Skipping completed capture $run"
            continue
        }
        & $pins.harness -Mount $pins.mounts[0].mount -AdditionalPackedMount @($pins.mounts[1].mount,$pins.mounts[2].mount) `
            -Backend pack -SourceCommit $binary.source -Config $config -Profile valley-still -Pitch -4 -Altitude 250 `
            -TimeoutSeconds 145 -Viewer $viewer -Evidence $run | Out-Host
        $metadata = Get-Content -Raw -LiteralPath "$run/measurement.json" | ConvertFrom-Json
        if ($metadata.process_exit -ne 0 -or $metadata.collector_failure -or $null -ne $metadata.presentmon_exit -or
            $metadata.viewer_sha256 -ine $binary.viewer.sha256 -or $metadata.commit -ine $binary.source) {
            throw "Incomplete native cost capture: $run"
        }
        foreach ($file in 'process.csv','route/flight.csv','route/gpu_frame_timing.csv','route/gpu_pass_rows.csv') {
            if (!(Test-Path -LiteralPath "$run/$file" -PathType Leaf)) { throw "Missing $file in $run" }
        }
        $log = Get-Content -Raw -LiteralPath "$run/viewer.stderr.log"
        if ($log -match '\bERROR\b|Validation Error|panicked at' -or $log -notmatch 'backend: Vulkan,' -or
            $log -notmatch 'mode=DLAA render=3440x1440 output=3440x1440') { throw "Wrong native renderer: $run" }
        Confirm-Hash "$run/viewer-config.json" $inputs.config_sha256.$arm
        Copy-Item -LiteralPath $inputsPath -Destination "$run/inputs.json"
        Copy-Item -LiteralPath $BinaryPin -Destination "$run/binary.json"
        Write-Output $run
    }
} finally {
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
}
