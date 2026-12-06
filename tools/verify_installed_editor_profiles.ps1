param(
    [Parameter(Mandatory)] [string] $Checkout,
    [Parameter(Mandatory)] [string] $Binaries,
    [Parameter(Mandatory)] [string] $Output
)

$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $Output) { throw "Choose a new output directory: $Output" }
New-Item -ItemType Directory -Path $Output | Out-Null
$outPath = (Resolve-Path -LiteralPath $Output).Path
$install = Join-Path $outPath 'PortalLab'
$source = Join-Path $Checkout 'data/portal-lab'
$cook = Join-Path $Binaries 'mundus-cook.exe'
$gpuAudit = Join-Path $PSScriptRoot 'gpu_capture.py'
$python = (Get-Command python -CommandType Application | Select-Object -First 1).Source
$worldKey = 'mundus.base:0xa0'
$objectKey = 'mundus.base:0x10'
$weaponKey = 'mundus.base:0x2'
$folderA = 'Data/Mods/OverrideA'
$folderB = 'Data/Mods/OverrideB'
$assetFolder = 'Data/Mods/AssetsOnly'

function Invoke-Logged {
    param([string] $Name, [string] $Executable, [string[]] $ArgList)
    $log = Join-Path $outPath "$Name.log"
    if ($Executable -eq $game) {
        $flags = @($ArgList | Where-Object { $_ -ne '--headless' })
        & $python -B $gpuAudit $log $Executable @flags
    } else {
        & $Executable @ArgList *> $log
    }
    if ($LASTEXITCODE -ne 0) {
        Get-Content -LiteralPath (Join-Path $outPath "$Name.log") -Tail 30
        throw "$Name failed with exit code $LASTEXITCODE"
    }
}

function Set-Utf8 {
    param([string] $Path, [string] $Text)
    [IO.File]::WriteAllText($Path, $Text, [Text.UTF8Encoding]::new($false))
}

function Set-Json {
    param([string] $Path, $Value)
    Set-Utf8 $Path (($Value | ConvertTo-Json -Depth 10) + [Environment]::NewLine)
}

function Write-Plan {
    param([string] $Name, [object[]] $Steps)
    $relative = "Screenshots/$Name.json"
    Set-Utf8 (Join-Path $install $relative) (ConvertTo-Json -InputObject $Steps -Depth 10)
    return $relative
}

function Invoke-EditorProof {
    param([string] $Name, [object[]] $Steps, [switch] $Lookup)
    $relative = Write-Plan $Name $Steps
    $flags = @('--editor-browse', '--headless', '--editor-profile-proof', $relative)
    if ($Lookup) { $flags += @('--lookup-object', $objectKey) }
    Invoke-Logged $Name $game $flags
}

function Start-Logged {
    param([string] $Name, [string[]] $ArgList)
    $info = [Diagnostics.ProcessStartInfo]::new($python)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.WorkingDirectory = $install
    $flags = @($ArgList | Where-Object { $_ -ne '--headless' })
    $auditArgs = @(
        '-B', $gpuAudit, '--stderr-log', (Join-Path $outPath "$Name.stderr.log"),
        '--audit', (Join-Path $outPath "$Name.audit.json"),
        (Join-Path $outPath "$Name.stdout.log"), $game
    ) + $flags
    foreach ($arg in $auditArgs) {
        $info.ArgumentList.Add($arg)
    }
    return [Diagnostics.Process]::Start($info)
}

function Wait-LoggedMarker {
    param($Process, [string] $File, [string] $Marker)
    $filePath = Join-Path $outPath $File
    $deadline = [DateTime]::UtcNow.AddSeconds(80)
    do {
        if ($Process.HasExited -or [DateTime]::UtcNow -gt $deadline) {
            throw "Selector did not reach '$Marker' in $File"
        }
        Start-Sleep -Milliseconds 100
        $ready = (Test-Path -LiteralPath $filePath) -and ((Get-Content -Raw -LiteralPath $filePath) -match $Marker)
    } until ($ready)
}

function Wait-LoggedExit {
    param($Process, [string] $Name)
    if (-not $Process.WaitForExit(80000) -or $Process.ExitCode -ne 0) {
        throw "$Name failed ($($Process.ExitCode))"
    }
}

function Assert-Winner {
    param([string] $Name, [string] $Provider, [double] $Height)
    $receipt = Get-Content -LiteralPath (Join-Path $outPath "$Name.log") |
        Where-Object { $_ -like 'OBJECT_RECEIPT *' } |
        ForEach-Object { $_.Substring('OBJECT_RECEIPT '.Length) | ConvertFrom-Json }
    if ($receipt.provider -ne $Provider -or [math]::Abs($receipt.geometry.heightMeters - $Height) -gt 1e-6) {
        throw "$Name expected $Provider and height $Height but got $($receipt | ConvertTo-Json -Depth 8 -Compress)"
    }
}

function Get-ProfileHash {
    return (Get-FileHash -LiteralPath $profile -Algorithm SHA256).Hash
}

function Get-PackageHashes {
    $mods = Join-Path $install 'Data/Mods'
    Get-ChildItem -LiteralPath $mods -File -Recurse | Sort-Object FullName | ForEach-Object {
        "$([IO.Path]::GetRelativePath($mods, $_.FullName)) $((Get-FileHash -LiteralPath $_.FullName).Hash)"
    }
}

Invoke-Logged 'install' $cook @('records-install', $install, $source)
$game = Join-Path $install 'Game.exe'
$installedCook = Join-Path $install 'Tools/mundus-cook.exe'
$profile = Join-Path $install 'Profiles/Default/Profile.json'
$initial = Get-Content -Raw -LiteralPath $profile | ConvertFrom-Json
New-Item -ItemType Directory -Path (Join-Path $install 'Screenshots') -Force | Out-Null
$project = Join-Path $install 'Projects/EditorProfileProof'
New-Item -ItemType Directory -Path $project | Out-Null
foreach ($name in 'OverrideA', 'OverrideB') {
    $id = if ($name -eq 'OverrideA') { 'proof.editor-a' } else { 'proof.editor-b' }
    $height = if ($name -eq 'OverrideA') { '0.60' } else { '0.85' }
    $damage = if ($name -eq 'OverrideA') { 17 } else { 23 }
    $folder = "Data/Mods/$name"
    $packageDir = Join-Path $install $folder
    New-Item -ItemType Directory -Path $packageDir | Out-Null
    Set-Json (Join-Path $packageDir 'Manifest.json') @{
        version = 2; id = $id; release = 1; records = 'Records.mrec'
    }
    Set-Utf8 (Join-Path $project "$name.kdl") @"
package "$id" version=1 release=1 next="0x1" {
    requires "mundus.base" 1
    requires "mundus.core" 1
    put "$weaponKey" "mundus.game.weapon-definition" version=1 {
        field "visualBase" "$objectKey"
        field "damage" $damage
        field "massGrams" 800
    }
    put "$objectKey" "mundus.native.base-object" version=4 {
        struct "visual" {
            struct "geometry" {
                field "kind" "cylinder"
                field "radiusMeters" 0.3
                field "heightMeters" $height
            }
            field "material" "mundus.base:0x1"
        }
    }
}
"@
    Invoke-Logged "compile-$name" $installedCook @('records-compile', $install, $folder, "Projects/EditorProfileProof/$name.kdl")
}
$invalidResourcePackages = @(
    @{
        Folder = 'Data/Mods/ChangedImagePath'
        Id = 'proof.editor-public-path'
        Error = 'public path changed between "textures/replacement-mosaic.png" and "world/portal-lab/textures/mosaic.rgba8" (provided by proof.editor-public-path and mundus.base, respectively)'
        Kdl = @"
package "proof.editor-public-path" version=1 release=1 next="0x1" {
    requires "mundus.base" 1
    requires "mundus.core" 1
    put "mundus.base:0x9c" "mundus.native.image" version=1 {
        field "payload" "textures/replacement-mosaic.png"
        field "interpretation" "base_color_srgb"
        field "prepared" #false
    }
}
"@
    },
    @{
        Folder = 'Data/Mods/MissingModel'
        Id = 'proof.editor-missing-source'
        Error = 'missing winning source "models/missing.glb"'
        Kdl = @"
package "proof.editor-missing-source" version=1 release=1 next="0x2" {
    requires "mundus.core" 1
    put "proof.editor-missing-source:0x1" "mundus.native.model" version=1 {
        field "payload" "models/missing.glb"
    }
}
"@
    }
)
foreach ($package in $invalidResourcePackages) {
    $packageDir = Join-Path $install $package.Folder
    $sourceName = "$(Split-Path -Leaf $package.Folder).kdl"
    New-Item -ItemType Directory -Path (Join-Path $packageDir 'Assets') -Force | Out-Null
    Set-Json (Join-Path $packageDir 'Manifest.json') @{
        version = 2; id = $package.Id; release = 1; records = 'Records.mrec'; assets = @('Assets')
    }
    Set-Utf8 (Join-Path $project $sourceName) $package.Kdl
    Invoke-Logged "compile-$($package.Id)" $installedCook @(
        'records-compile', $install, $package.Folder, "Projects/EditorProfileProof/$sourceName"
    )
}

$assetDir = Join-Path $install $assetFolder
New-Item -ItemType Directory -Path (Join-Path $assetDir 'Assets') -Force | Out-Null
Set-Json (Join-Path $assetDir 'Manifest.json') @{
    version = 2; id = 'proof.editor-assets'; release = 1; assets = @('Assets')
    requires = @{ 'proof.editor-a' = 1 }
}
Set-Utf8 (Join-Path $assetDir 'Assets/profile-proof.txt') 'Asset-only package'

# Establish the initial installation. All subsequent composition changes use selector handlers.
$initial.packages = @('Data/Core', 'Data/Game', $folderA, $folderB)
Set-Json $profile $initial
$spare = Join-Path $install 'Profiles/Spare'
New-Item -ItemType Directory -Path $spare | Out-Null
Set-Json (Join-Path $spare 'Profile.json') @{
    version = $initial.version; world = $initial.world; config = $initial.config
    packages = @('Data/Core', 'Data/Game', $folderB, $folderA)
}
$baseline = Get-ProfileHash
Copy-Item -LiteralPath $profile -Destination (Join-Path $outPath 'profile-baseline.json')
$packagesBefore = @(Get-PackageHashes)

Invoke-Logged 'game-before' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-before' 'proof.editor-b' 0.85
Invoke-EditorProof 'editor-temporary' @(
    @{action='select'; name='Spare'},
    @{action='select'; name='Default'},
    @{action='move_up'; folder=$folderB},
    @{action='move_down'; folder=$folderB},
    @{action='move_down'; folder=$folderA},
    @{capture='Screenshots/editor-selector.png'},
    @{action='open'}
) -Lookup
Assert-Winner 'editor-temporary' 'proof.editor-a' 0.60
Invoke-Logged 'game-while-profile-unchanged' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-while-profile-unchanged' 'proof.editor-b' 0.85
if ((Get-ProfileHash) -ne $baseline) { throw 'Temporary open changed the profile bytes' }

$livePlan = Write-Plan 'editor-temporary-live' @(
    @{action='move_up'; folder=$folderB},
    @{action='open'}
)
$live = Start-Logged 'editor-temporary-live' @(
    '--editor-browse', '--headless', '--editor-profile-proof', $livePlan,
    '--lookup-weapon', $weaponKey, '--capture-spawn', 'Screenshots/editor-temporary-world.png',
    '--load-delay-ms', '250', '--resolution', '1080x720'
)
Wait-LoggedMarker $live 'editor-temporary-live.stdout.log' 'RECORDS_RECEIPT '
$liveReceipt = Get-Content -LiteralPath (Join-Path $outPath 'editor-temporary-live.stdout.log') |
    Where-Object { $_ -like 'RECORDS_RECEIPT *' } |
    ForEach-Object { $_.Substring('RECORDS_RECEIPT '.Length) | ConvertFrom-Json }
if ($liveReceipt.provider -ne 'proof.editor-a' -or $liveReceipt.result.damage -ne 17 -or $live.HasExited) {
    throw 'The temporary Editor did not expose A while its startup was running'
}
Invoke-Logged 'game-during-editor' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-during-editor' 'proof.editor-b' 0.85
Wait-LoggedExit $live 'Temporary Editor world'
if ((Get-ProfileHash) -ne $baseline) { throw 'Temporary Editor world changed the profile bytes' }


Invoke-EditorProof 'editor-cancel' @(
    @{action='move_up'; folder=$folderB},
    @{action='cancel'},
    @{action='open'}
) -Lookup
Assert-Winner 'editor-cancel' 'proof.editor-b' 0.85
if ((Get-ProfileHash) -ne $baseline) { throw 'Cancel changed the profile bytes' }

Invoke-EditorProof 'editor-save' @(
    @{action='move_up'; folder=$folderB},
    @{action='save'},
    @{finish=$true}
)
$saved = Get-ProfileHash
if ($saved -eq $baseline) { throw 'The profile hash did not change after Save' }
$after = Get-Content -Raw -LiteralPath $profile | ConvertFrom-Json
if (($after.packages -join '|') -cne ("Data/Core|Data/Game|$folderB|$folderA") -or
    $after.world -ne $worldKey -or $after.config -ne $initial.config -or $after.version -ne $initial.version) {
    throw 'Save did not preserve the profile fields and publish the selected order'
}
Copy-Item -LiteralPath $profile -Destination (Join-Path $outPath 'profile-saved.json')
Invoke-Logged 'game-after-save' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-after-save' 'proof.editor-a' 0.60
Invoke-EditorProof 'editor-after-save' @(@{action='open'}) -Lookup
Assert-Winner 'editor-after-save' 'proof.editor-a' 0.60

Invoke-EditorProof 'editor-assets-order' @(
    @{action='enable'; folder=$assetFolder},
    @{action='move_up'; folder=$assetFolder},
    @{capture='Screenshots/editor-selector-assets.png'},
    @{action='open'}
) -Lookup
Assert-Winner 'editor-assets-order' 'proof.editor-a' 0.60
if ((Get-ProfileHash) -ne $saved) { throw 'Temporary assets-only package changed profile bytes' }
$assetLog = Get-Content -Raw -LiteralPath (Join-Path $outPath 'editor-assets-order.log')
if ($assetLog -notmatch 'requested=.*AssetsOnly.*OverrideA.*effective=.*proof\.editor-a.*proof\.editor-assets') {
    throw 'Game resolver did not move the required package before the assets-only package'
}

Invoke-EditorProof 'editor-invalid-dependency' @(
    @{action='enable'; folder=$assetFolder},
    @{action='disable'; folder=$folderA},
    @{action='open'},
    @{expect_error='proof.editor-assets requires missing package proof.editor-a'},
    @{action='save'},
    @{expect_error='proof.editor-assets requires missing package proof.editor-a'},
    @{action='disable'; folder=$assetFolder},
    @{action='open'}
) -Lookup
Assert-Winner 'editor-invalid-dependency' 'proof.editor-b' 0.85
if ((Get-ProfileHash) -ne $saved) { throw 'The invalid package set changed the profile' }

foreach ($package in $invalidResourcePackages) {
    $name = "editor-invalid-$($package.Id)"
    Invoke-EditorProof $name @(
        @{action='enable'; folder=$package.Folder},
        @{action='open'},
        @{expect_error=$package.Error},
        @{action='save'},
        @{expect_error=$package.Error},
        @{action='disable'; folder=$package.Folder},
        @{action='open'}
    ) -Lookup
    Assert-Winner $name 'proof.editor-a' 0.60
    if ((Get-ProfileHash) -ne $saved) {
        throw "$($package.Id) changed the profile despite failing resource preparation"
    }
}
Invoke-Logged 'game-after-invalid-resources' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-after-invalid-resources' 'proof.editor-a' 0.60

$stalePlan = Write-Plan 'editor-stale-profile' @(
    @{action='move_up'; folder=$folderA},
    @{wait_for_file='Screenshots/external-write-ready'},
    @{action='save'},
    @{expect_error='changed on disk'},
    @{action='cancel'},
    @{finish=$true}
)
$process = Start-Logged 'editor-stale-profile' @(
    '--editor-browse', '--headless', '--editor-profile-proof', $stalePlan
)
Wait-LoggedMarker $process 'editor-stale-profile.stderr.log' 'waiting_for='
# A separate writer changes the predecessor bytes while preserving a valid load order.
[IO.File]::AppendAllText($profile, " " + [Environment]::NewLine)
$externallyChanged = Get-ProfileHash
Set-Utf8 (Join-Path $install 'Screenshots/external-write-ready') 'ready'
Wait-LoggedExit $process 'Stale-file proof'
if ((Get-ProfileHash) -ne $externallyChanged -or $externallyChanged -eq $saved) { throw 'Concurrent bytes were overwritten or the external write did not happen' }
Copy-Item -LiteralPath $profile -Destination (Join-Path $outPath 'profile-external.json')
Invoke-Logged 'game-after-stale-refusal' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-after-stale-refusal' 'proof.editor-a' 0.60

Invoke-EditorProof 'editor-disable-save' @(
    @{action='disable'; folder=$folderA},
    @{action='save'},
    @{finish=$true}
)
Invoke-EditorProof 'editor-disabled-reopened' @(@{action='open'}) -Lookup
Assert-Winner 'editor-disabled-reopened' 'proof.editor-b' 0.85
Invoke-Logged 'game-disabled-reopened' $game @('--headless', '--lookup-object', $objectKey)
Assert-Winner 'game-disabled-reopened' 'proof.editor-b' 0.85
Invoke-Logged 'editor-scripted-profile' $game @('--editor-browse', '--headless', '--profile', 'Spare', '--lookup-object', $objectKey)
Assert-Winner 'editor-scripted-profile' 'proof.editor-a' 0.60
Invoke-Logged 'editor-scripted-directory' $game @(
    '--headless', '--profile', 'Spare', '--editor', $assetFolder, '--lookup-object', $objectKey
)
Assert-Winner 'editor-scripted-directory' 'proof.editor-a' 0.60
$confirmed = Get-Content -Raw -LiteralPath $profile | ConvertFrom-Json
if (($confirmed.packages -join '|') -cne "Data/Core|Data/Game|$folderB") {
    throw 'Disable did not publish the remaining packages with portable paths'
}
Copy-Item -LiteralPath $profile -Destination (Join-Path $outPath 'profile-disabled.json')

$packagesAfter = @(Get-PackageHashes)
if (Compare-Object $packagesBefore $packagesAfter) { throw 'Selector created or changed a package file' }
foreach ($name in 'editor-selector.png', 'editor-selector-assets.png', 'editor-temporary-world.png') {
    Copy-Item -LiteralPath (Join-Path $install "Screenshots/$name") -Destination $outPath
}
Set-Json (Join-Path $outPath 'summary.json') @{
    baselineProfileSha256 = $baseline
    savedProfileSha256 = $saved
    externallyChangedProfileSha256 = $externallyChanged
    disabledProfileSha256 = (Get-ProfileHash)
    hostSha256 = (Get-FileHash -LiteralPath $game -Algorithm SHA256).Hash
    temporary = @{ requested = 'B -> A'; editor = 'A'; game = 'B'; checkedDuringEditor = $true }
    saved = @{ requested = 'B -> A'; editor = 'A'; game = 'A' }
    disabled = @{ requested = 'B'; editor = 'B'; game = 'B' }
    packageHashes = $packagesAfter
}
Get-Content -LiteralPath (Join-Path $outPath 'summary.json')
