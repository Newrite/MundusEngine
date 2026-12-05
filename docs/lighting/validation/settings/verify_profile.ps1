param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Cook,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$Source = (Join-Path $PSScriptRoot '../../../../data/portal-lab'),
    [string]$Resolution = '1280x720',
    [switch]$AuthoredSun
)
$ErrorActionPreference = 'Stop'
$viewerPath = (Resolve-Path -LiteralPath $Viewer).Path
$cookPath = (Resolve-Path -LiteralPath $Cook).Path
$sourcePath = (Resolve-Path -LiteralPath $Source).Path
$capture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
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
    python -B $capture --inherit-render-environment $log -- $viewerPath @Arguments --resolution $Resolution --lighting-profile-route $directory
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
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

function Invoke-AuthoredSunProof {
    $seed = Invoke-Proof 'prepare-quality-profile' @('--loose', $sourcePath, '--editor', $user, '--lighting-profile-edit')
    if ($seed.frames.Count -ne 3 -or !$seed.frames[1].state.custom) {
        throw 'The real editor quality save did not produce the independent custom profile.'
    }
    $savedQuality = (Get-FileHash -LiteralPath $profile).Hash
    $qualityOverride = Join-Path $output 'quality-override'
    $qualitySettings = Join-Path $qualityOverride 'settings'
    New-Item -ItemType Directory -Path $qualitySettings -Force | Out-Null
    $qualityCopy = Join-Path $qualitySettings 'lighting-quality.json'
    Copy-Item -LiteralPath $profile -Destination $qualityCopy

    $edited = Invoke-Proof 'sun-edit-undo-redo' @('--loose', $sourcePath, '--editor', $user, '--authored-sun-edit')
    if ($edited.frames.Count -ne 4 -or !$edited.world_edits_saved) {
        throw 'Missing the four native sun stages or completed world save.'
    }
    $original, $applied, $undone, $redone = $edited.frames
    $expectedDirection = @(0.2, -0.9, -0.35)
    $length = [Math]::Sqrt(0.2 * 0.2 + 0.9 * 0.9 + 0.35 * 0.35)
    for ($axis = 0; $axis -lt 3; $axis++) {
        if ([Math]::Abs($applied.state.sun.direction[$axis] - $expectedDirection[$axis] / $length) -gt 0.000001) {
            throw 'The submitted sun does not have the normalized edited direction.'
        }
    }
    if ($applied.state.sun.lux -ne 73000 -or
        ($original.state.sun.direction | ConvertTo-Json -Compress) -ceq ($applied.state.sun.direction | ConvertTo-Json -Compress) -or
        $original.state.sun.lux -eq $applied.state.sun.lux) {
        throw 'The submitted scene did not change both sun inputs.'
    }
    Assert-Same $original.state $undone.state 'undone native state'
    Assert-Same $applied.state $redone.state 'redone native state'
    foreach ($field in @('srgb', 'authored_shadows', 'raster_shadows', 'cascade_bounds_meters')) {
        Assert-Same $original.state.sun[$field] $redone.state.sun[$field] "preserved sun field $field"
    }
    $lastRequest = 0
    $lastFrame = 0
    $lastSunRevision = -1
    foreach ($frame in $edited.frames) {
        if ($frame.request -le $lastRequest -or $frame.submitted_render_frame -le $lastFrame -or
            $frame.sun_revision -le $lastSunRevision -or
            $frame.submitted_render_frame -lt $frame.requested_main_frame -or
            $frame.submitted_render_frame -gt $frame.completed_main_frame -or
            !$frame.camera_entity -or !$frame.sun_entity -or !$frame.room_root -or
            $frame.floor_world.Count -ne 3 -or [Math]::Abs($frame.floor_world[1]) -gt 0.2) {
            throw 'A sun stage lacks a new submitted main-eye floor sample or resident revision.'
        }
        $lastRequest = $frame.request
        $lastFrame = $frame.submitted_render_frame
        $lastSunRevision = $frame.sun_revision
        foreach ($field in @('camera_entity', 'sun_entity', 'room_root', 'placement_revision', 'opaque_depth', 'floor_world')) {
            Assert-Same $original[$field] $frame[$field] "live edit field $field"
        }
        Assert-Same $seed.frames[1].state.requested $frame.state.requested 'independent requested quality'
        Assert-Same $seed.frames[1].state.applied $frame.state.applied 'independent applied quality'
    }

    $editsPath = Join-Path $user 'world/portal-lab/edits.json'
    $savedEdits = (Get-FileHash -LiteralPath $editsPath).Hash
    $edits = Read-Json $editsPath
    if ($edits.version -ne 9 -or $edits.world -cne 'portal-lab' -or $edits.suns.Count -ne 1 -or
        $edits.portals.Count -or $edits.placements.Count -or $edits.terrain_heights.Count -or $edits.terrain_paint.Count) {
        throw 'The world writer did not produce one isolated current-version sun override.'
    }
    $sun = $edits.suns[0]
    Assert-Same 'courtyard' $sun.space 'journal space'
    Assert-Same $expectedDirection $sun.direction 'journal direction'
    if ($sun.illuminance -ne 73000) { throw 'Different journal illuminance.' }

    $cookedLoose = Join-Path $output 'cooked-loose-world'
    & $cookPath $sourcePath $pack $user *> (Join-Path $output 'cook-pack.log')
    if ($LASTEXITCODE -ne 0) { throw 'Packed cook failed. Read cook-pack.log.' }
    & $cookPath --loose $sourcePath $cookedLoose $user *> (Join-Path $output 'cook-loose.log')
    if ($LASTEXITCODE -ne 0) { throw 'Loose cook failed. Read cook-loose.log.' }
    $catalogBefore = (Get-FileHash -LiteralPath $catalog).Hash
    $packed = Invoke-Proof 'reopen-packed-world' @('--pack', $pack, '--loose', $qualityOverride)
    $loose = Invoke-Proof 'reopen-cooked-loose-world' @('--loose', $cookedLoose, '--loose', $qualityOverride)
    foreach ($arm in @($packed, $loose)) {
        if ($arm.frames.Count -ne 1 -or !$arm.frames[0].submitted_render_frame -or $arm.world_edits_saved) {
            throw 'A cooked restart did not observe its submitted native frame.'
        }
        foreach ($field in @('adapter', 'backend', 'driver', 'vendor', 'device')) {
            Assert-Same $edited[$field] $arm[$field] "restart adapter field $field"
        }
        Assert-Same $redone.state $arm.frames[0].state 'reopened submitted native state'
        Assert-Same $redone.opaque_depth $arm.frames[0].opaque_depth 'reopened main-eye floor depth'
        Assert-Same $redone.floor_world $arm.frames[0].floor_world 'reopened floor position'
    }
    Assert-Same $savedQuality (Get-FileHash -LiteralPath $profile).Hash 'original saved quality'
    Assert-Same $savedQuality (Get-FileHash -LiteralPath $qualityCopy).Hash 'separate cooked quality override'
    Assert-Same $savedEdits (Get-FileHash -LiteralPath $editsPath).Hash 'saved world edits'
    Assert-Same $catalogBefore (Get-FileHash -LiteralPath $catalog).Hash 'packed catalog after restart'
    Assert-Same $sourceBefore @(Get-SourceHashes) 'original authoring files'
    $binaryInputs = @($viewerPath, $cookPath, $PSCommandPath)
    $dll = Join-Path (Split-Path $viewerPath) 'nvngx_dlss.dll'
    if (Test-Path -LiteralPath $dll) { $binaryInputs += $dll }
    [ordered]@{
        accepted = $true
        mode = 'authored-sun'
        resolution = $Resolution
        inputs = @(Get-FileHash -LiteralPath $binaryInputs | Select-Object Path, Hash)
        source = $sourceBefore
        cooked_catalog_sha256 = $catalogBefore
        saved_profile_sha256 = $savedQuality
        saved_world_edits_sha256 = $savedEdits
        process_ids = @($seed.pid, $edited.pid, $packed.pid, $loose.pid)
        submitted_edit_frames = @($edited.frames | ForEach-Object { $_.submitted_render_frame })
    } | ConvertTo-Json -Depth 24 | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $output 'comparison.json')
}

if ($AuthoredSun) {
    Invoke-AuthoredSunProof
    return
}

& $cookPath $sourcePath $pack *> (Join-Path $output 'cook.log')
if ($LASTEXITCODE -ne 0) { throw 'Cook failed. Read cook.log.' }
$catalogBefore = (Get-FileHash -LiteralPath $catalog).Hash

$edited = Invoke-Proof 'edit-and-save' @('--loose', $sourcePath, '--editor', $user, '--lighting-profile-edit')
$savedHash = (Get-FileHash -LiteralPath $profile).Hash
$reopened = Invoke-Proof 'restart-editor' @('--loose', $sourcePath, '--editor', $user)
$baseline = Invoke-Proof 'pack-baseline' @('--pack', $pack)
$override = Invoke-Proof 'pack-with-saved-override' @('--pack', $pack, '--loose', $user)

if ($edited.frames.Count -ne 3 -or !$edited.stale_observation_omitted -or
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
$reset = $edited.frames[2].state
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
Assert-Same 'gaussian' $low.applied.camera.raster_shadow_filter 'initial raster filter'
Assert-Same 'hardware_2x2' $custom.requested.raster_shadow_filter 'requested custom raster filter'
Assert-Same 'hardware_2x2' $custom.applied.camera.raster_shadow_filter 'applied custom raster filter'
if ($reset.custom -or $reset.base -cne 'balanced' -or $null -ne $reset.requested.raster_shadow_filter) {
    throw 'Reset did not restore the inherited preset filter.'
}
Assert-Same 'gaussian' $reset.applied.camera.raster_shadow_filter 'reset raster filter'
foreach ($frame in @($edited.frames) + @($reopened.frames) + @($baseline.frames) + @($override.frames)) {
    Assert-Same $frame.state.applied.camera.raster_shadow_filter $frame.rendered_raster_shadow_filter 'submitted main-eye raster filter'
}
foreach ($field in @('camera_entity', 'sun_entity', 'room_root', 'placement_revision', 'sun_revision', 'opaque_depth', 'floor_world')) {
    Assert-Same $edited.frames[0][$field] $edited.frames[1][$field] "quality edit preserved $field"
    Assert-Same $edited.frames[0][$field] $edited.frames[2][$field] "quality reset preserved $field"
}
Assert-Same $low.sun $custom.sun 'authored sun after quality change'
Assert-Same $low.sun $reset.sun 'authored sun after quality reset'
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
