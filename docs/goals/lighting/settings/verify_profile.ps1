param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Cook,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$Source = (Join-Path $PSScriptRoot '../../../../data/portal-lab'),
    [string]$Resolution = '1280x720'
)
$ErrorActionPreference = 'Stop'
$viewerPath = (Resolve-Path -LiteralPath $Viewer).Path
$cookPath = (Resolve-Path -LiteralPath $Cook).Path
$sourcePath = (Resolve-Path -LiteralPath $Source).Path
if (Test-Path -LiteralPath $OutputDirectory) {
    throw 'Use a new output directory for the lighting profile proof.'
}
$output = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$pack = Join-Path $output 'packed-world'
$user = Join-Path $output 'user'
$profile = Join-Path $user 'settings/lighting-quality.json'
$catalog = Join-Path $pack 'active.idx'

function Read-Json([string]$Path) {
    Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json -AsHashtable
}

function Assert-Same([object]$Expected, [object]$Actual, [string]$Label) {
    if ((ConvertTo-Json -InputObject $Expected -Depth 20 -Compress) -cne
        (ConvertTo-Json -InputObject $Actual -Depth 20 -Compress)) {
        throw "Different $Label."
    }
}

function Get-SourceHashes {
    @(Get-ChildItem -LiteralPath $sourcePath -Recurse -File |
        Sort-Object FullName | Get-FileHash | Select-Object Path, Hash)
}

function Invoke-Proof([string]$Name, [string[]]$Arguments) {
    $directory = Join-Path $output $Name
    $log = Join-Path $output "$Name.log"
    & $viewerPath @Arguments --resolution $Resolution --lighting-profile-route $directory *> $log
    if ($LASTEXITCODE -ne 0) { throw "Viewer failed in $Name. Read $log." }
    $proof = Read-Json (Join-Path $directory 'lighting-profile-proof.json')
    if ($proof.backend -ne 'Vulkan' -or !$proof.adapter -or !$proof.pid) {
        throw "Missing Vulkan adapter or process identity in $Name."
    }
    foreach ($frame in $proof.frames) {
        if ($frame.opaque_depth -le 0 -or $frame.completed_main_frame -le $frame.requested_main_frame) {
            throw "Missing submitted main-eye frame in $Name."
        }
        if ($frame.state.applied.msaa_samples -ne 1 -or !$frame.state.applied.viewport_pixels) {
            throw "Missing camera capability state in $Name."
        }
        if (!$frame.state.sun.authored_shadows -or !$frame.state.sun.raster_shadows) {
            throw "Missing the original shadowed sun in $Name."
        }
    }
    $proof
}

$sourceBefore = @(Get-SourceHashes)
& $cookPath $sourcePath $pack *> (Join-Path $output 'cook.log')
if ($LASTEXITCODE -ne 0) { throw 'Cook failed. Read cook.log.' }
$catalogBefore = (Get-FileHash -LiteralPath $catalog).Hash

$edited = Invoke-Proof 'edit-and-save' @('--loose', $sourcePath, '--editor', $user, '--lighting-profile-edit')
$savedHash = (Get-FileHash -LiteralPath $profile).Hash
$reopened = Invoke-Proof 'restart-editor' @('--loose', $sourcePath, '--editor', $user)
$baseline = Invoke-Proof 'pack-baseline' @('--pack', $pack)
$override = Invoke-Proof 'pack-with-saved-override' @('--pack', $pack, '--loose', $user)

if ($edited.frames.Count -ne 2 -or !$edited.stale_observation_omitted -or
    $reopened.frames.Count -ne 1 -or $baseline.frames.Count -ne 1 -or $override.frames.Count -ne 1) {
    throw 'Incomplete edit, stale observation control, or restart receipts.'
}
foreach ($arm in @($reopened, $baseline, $override)) {
    foreach ($field in @('adapter', 'backend', 'driver', 'vendor', 'device', 'ambient_occlusion_supported')) {
        Assert-Same $edited[$field] $arm[$field] "adapter field $field"
    }
}

$low = $edited.frames[0].state
$custom = $edited.frames[1].state
if ($low.base -cne 'low' -or $low.custom -or $low.requested.ambient_occlusion.enabled -or
    $low.requested.contact_shadows.enabled -or $low.contact_shadow_light) {
    throw 'Unexpected initial Low preset.'
}
if ($custom.base -cne 'balanced' -or !$custom.custom -or !$custom.requested.ambient_occlusion.enabled -or
    !$custom.requested.contact_shadows.enabled -or !$custom.contact_shadow_light -or
    $custom.requested.contact_shadows.linear_steps -ne 21 -or
    $custom.applied.camera.contact_shadows.enabled.linear_steps -ne 21) {
    throw 'Balanced plus the custom contact step edit was not applied.'
}
if ($edited.ambient_occlusion_supported) {
    Assert-Same $custom.requested.ambient_occlusion $custom.applied.camera.ambient_occlusion.vbao 'applied VBAO'
} else {
    Assert-Same 'unsupported_device' $custom.applied.camera.ambient_occlusion 'AO fallback reason'
}
Assert-Same $low.sun $custom.sun 'authored sun after quality change'
Assert-Same $low $baseline.frames[0].state 'packed baseline'
Assert-Same $custom $reopened.frames[0].state 'editor restart observed settings'
Assert-Same $custom $override.frames[0].state 'packed runtime with saved loose override'

$record = Read-Json $profile
Assert-Same 1 $record.version 'saved profile version'
Assert-Same $custom.base $record.base 'saved base preset'
Assert-Same $custom.requested $record.custom 'saved requested settings'
Assert-Same $custom.applied $record.last_applied 'saved applied observation'
Assert-Same $savedHash (Get-FileHash -LiteralPath $profile).Hash 'saved profile after restarts'
Assert-Same $catalogBefore (Get-FileHash -LiteralPath $catalog).Hash 'immutable pack catalog after restarts'
Assert-Same $sourceBefore @(Get-SourceHashes) 'source hashes after settings save and restarts'
$userFiles = @(Get-ChildItem -LiteralPath $user -Recurse -File | Select-Object -ExpandProperty FullName)
Assert-Same @($profile) $userFiles 'quality-only editor output'

$binaryInputs = @($viewerPath, $cookPath, $PSCommandPath)
$dll = Join-Path (Split-Path $viewerPath) 'nvngx_dlss.dll'
if (Test-Path -LiteralPath $dll) { $binaryInputs += $dll }
[ordered]@{
    accepted = $true
    resolution = $Resolution
    inputs = @(Get-FileHash -LiteralPath $binaryInputs | Select-Object Path, Hash)
    source = $sourceBefore
    cooked_catalog_sha256 = $catalogBefore
    saved_profile_sha256 = $savedHash
    process_ids = @($edited.pid, $reopened.pid, $baseline.pid, $override.pid)
    stale_observation_omitted = $true
} | ConvertTo-Json -Depth 24 | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $output 'comparison.json')
