param(
    [Parameter(Mandatory)] [string] $Fixture,
    [Parameter(Mandatory)] [string] $BinaryPin,
    [switch] $Interactive,
    [switch] $CheckOnly
)
$ErrorActionPreference = 'Stop'
$Fixture = (Resolve-Path -LiteralPath $Fixture).Path
$BinaryPin = (Resolve-Path -LiteralPath $BinaryPin).Path
$inputs = Get-Content -Raw -LiteralPath (Join-Path $Fixture 'inputs.json') | ConvertFrom-Json
$binary = Get-Content -Raw -LiteralPath $BinaryPin | ConvertFrom-Json

function Confirm-Hash($Path, $Hash) {
    if ((Get-FileHash -LiteralPath $Path).Hash -ine $Hash) { throw "Pin mismatch for $Path" }
}

foreach ($pin in $inputs.sha256.PSObject.Properties) {
    Confirm-Hash (Join-Path $Fixture $pin.Name) $pin.Value
}
Confirm-Hash $binary.viewer.path $binary.viewer.sha256
Confirm-Hash $binary.dll.path $binary.dll.sha256
$viewer = (Resolve-Path -LiteralPath $binary.viewer.path).Path
$dll = (Resolve-Path -LiteralPath $binary.dll.path).Path
if ((Split-Path -Parent $viewer) -ine (Split-Path -Parent $dll)) { throw 'Pinned DLSS runtime must sit beside the viewer' }
if ($CheckOnly) { Write-Output "Verified witness fixture and native binary $($binary.source)"; return }

$busy = @(Get-Process -Name 'mundus-viewer*','PresentMon*','tracy-capture*','cargo','rustc','link','lld-link','mundus-cook','Wow*' -ErrorAction SilentlyContinue)
if ($busy.Count) { throw "Native capture host occupied: $($busy.ProcessName -join ', ')" }
$captures = Join-Path $Fixture 'captures'
if (Test-Path -LiteralPath $captures) { throw "Capture directory already exists: $captures" }
$null = New-Item -ItemType Directory -Path $captures
Copy-Item -LiteralPath $BinaryPin -Destination (Join-Path $captures 'binary.json')
$manifestHash = (Get-FileHash -LiteralPath $BinaryPin).Hash.ToLowerInvariant()
$fixtureHash = (Get-FileHash -LiteralPath (Join-Path $Fixture 'inputs.json')).Hash.ToLowerInvariant()

$names = @('WGPU_BACKEND','RUST_LOG','MUNDUS_ROUTE_TRACY','MUNDUS_C3_DEPTH_PROBE','MUNDUS_C3_VALLEY_STILL_PNG')
$saved = @{}
foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
try {
    $env:WGPU_BACKEND = 'vulkan'
    $env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
    $env:MUNDUS_ROUTE_TRACY = '0'
    Remove-Item Env:MUNDUS_C3_DEPTH_PROBE,Env:MUNDUS_C3_VALLEY_STILL_PNG -ErrorAction SilentlyContinue
    foreach ($case in 'smooth','blockers','edge') {
        $caseDir = Join-Path $captures $case
        $null = New-Item -ItemType Directory -Path $caseDir
        $world = Join-Path $Fixture "worlds/$case"
        foreach ($arm in 'off','off-repeat','contact') {
            $isContact = $arm -eq 'contact'
            $configName = if ($isContact) { 'contact.json' } else { 'off.json' }
            $config = Join-Path $Fixture $configName
            $image = Join-Path $caseDir "$arm.png"
            $stderr = Join-Path $caseDir "$arm.stderr.log"
            $stdout = Join-Path $caseDir "$arm.stdout.log"
            $argv = @('--loose', $world, '--config', $config, '--capture-spawn', $image, '--capture-spawn-wait-terrain')
            $target = 'window'
            if ($Interactive) {
                & $viewer @argv 1> $stdout 2> $stderr
            } else {
                $target = 'image'
                $argv = @('--headless') + $argv
                & python -B (Join-Path $PSScriptRoot 'gpu_capture.py') $stderr -- $viewer @argv
            }
            if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $image -PathType Leaf)) {
                throw "Viewer failed to capture $case/$arm; see $stderr"
            }
            $log = Get-Content -Raw -LiteralPath $stderr
            $effective = ($log -split '\r?\n' | Where-Object { $_ -match 'main view lighting settings' } | Select-Object -First 1)
            $expected = if ($isContact) { 'contact_shadows: (Some|Enabled)\(' } else { 'contact_shadows: (None|Disabled)' }
            if ($log -match '\bERROR\b|Validation Error|panicked at' -or
                $log -notmatch 'backend: Vulkan,' -or $log -notmatch 'mode=DLAA render=960x720 output=960x720' -or
                $log -notmatch 'spawn capture terrain ready space=witness' -or $log -notmatch 'spawn capture saved:' -or
                $effective -notmatch $expected -or $effective -notmatch 'ambient_occlusion: Disabled') {
                throw "Invalid native witness at $case/$arm; see $stderr"
            }
            [ordered]@{
                source = $binary.source
                tree = $binary.tree
                viewer_sha256 = $binary.viewer.sha256.ToLowerInvariant()
                binary_pin_sha256 = $manifestHash
                fixture_sha256 = $fixtureHash
                case = $case
                arm = $arm
                command_arguments = $argv
                process_exit = 0
                render_target = $target
                config_sha256 = $inputs.sha256.$configName
                image_sha256 = (Get-FileHash -LiteralPath $image).Hash.ToLowerInvariant()
            } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $caseDir "$arm.json") -Encoding utf8NoBOM
            Write-Output "$case/$arm $image"
        }
    }
} finally {
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
}
