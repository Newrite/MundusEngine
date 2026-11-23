# Serial native pilot. The only viewer setting added to the recorded arm is tile envelope calibration.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('pooled-500', 'split-500', 'pooled-170')][string] $Case,
    [Parameter(Mandatory)][string] $Reference,
    [Parameter(Mandatory)][string] $BinaryManifest,
    [string] $Output,
    [switch] $VerifyOnly
)

$ErrorActionPreference = 'Stop'
function Read-Json([string] $Path) {
    Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json -AsHashtable
}
function Assert-Hash([string] $Path, [string] $Expected) {
    if ((Get-FileHash -LiteralPath $Path).Hash -ine $Expected) { throw "Input changed: $Path" }
}

$run = @{
    'pooled-500' = 'pooled-trunks-500-b1'
    'split-500' = 'split-trunks-500-a1'
    'pooled-170' = 'pooled-trunks-exclusive-170'
}[$Case]
$source = Join-Path $Reference "runs/$run"
$original = Read-Json (Join-Path $source 'measurement.json')
$inputs = Join-Path $Reference 'inputs.json'
Assert-Hash $inputs $original.inputs_sha256
$pins = Read-Json $inputs
foreach ($entry in $pins.pack_and_base_config_sha256.GetEnumerator()) {
    Assert-Hash $entry.Key $entry.Value
}
$configPath = Join-Path $source 'viewer-config.json'
Assert-Hash $configPath $original.config_sha256
$config = Read-Json $configPath
$budget = $config.lighting_update_budget
$allowance = $budget.steady.envelope_us - $budget.steady.mandatory_reserve_us
if ($Case -ne "$($budget.mode)-$allowance" -or !$config.profiling.gpu_pass_rows) {
    throw 'Unexpected recorded mode, allowance, or pass-row setting.'
}
$budget.tile_envelope_calibration = $true

$binary = Read-Json $BinaryManifest
Assert-Hash $binary.viewer.path $binary.viewer.sha256
Assert-Hash $binary.dll.path $binary.dll.sha256
if ($VerifyOnly) {
    Write-Output "$Case verified, original allowance $allowance microseconds."
    return
}
if ($binary.source -eq $original.commit) { throw 'Use the calibration build for a native run.' }
if (!$Output -or (Test-Path -LiteralPath $Output)) { throw 'Supply a fresh -Output path.' }
$out = (New-Item -ItemType Directory -Path $Output).FullName
$configPath = Join-Path $out 'viewer-config.json'
$config | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $configPath
$argv = @($original.command_arguments)
$argv[[array]::IndexOf($argv, '--config') + 1] = $configPath
$argv[[array]::IndexOf($argv, '--terrain-flight-route') + 1] = Join-Path $out 'route'
$log = Join-Path $out 'viewer.log'
[ordered]@{
    case = $Case
    original_measurement = Join-Path $source 'measurement.json'
    binary = $binary
    config_sha256 = (Get-FileHash -LiteralPath $configPath).Hash.ToLowerInvariant()
    command_arguments = $argv
    environment = $original.environment
} | ConvertTo-Json -Depth 16 | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $out 'measurement.json')

$previous = @{}
try {
    foreach ($entry in $original.environment.GetEnumerator()) {
        $previous[$entry.Key] = [Environment]::GetEnvironmentVariable($entry.Key, 'Process')
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
    }
    & $binary.viewer.path @argv *> $log
    $result = $LASTEXITCODE
} finally {
    foreach ($entry in $previous.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
    }
}
Select-String -LiteralPath $log -Pattern 'lighting tile encoder receipt|lighting tile headroom below measured encoder floor|lighting tile completion|ray_irradiance (publish|raster)' |
    ForEach-Object { '{0}: {1}' -f $_.LineNumber, $_.Line } |
    Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $out 'receipts.log')
exit $result
