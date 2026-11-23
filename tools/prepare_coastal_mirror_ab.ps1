[CmdletBinding()]
param(
    [Parameter(Mandatory)] [ValidatePattern('^[a-fA-F0-9]{40}$')] [string] $SourceCommit,
    [Parameter(Mandatory)] [string] $Evidence,
    [string] $ReferenceRoot = 'F:/MundusEngine'
)

$ErrorActionPreference = 'Stop'
$source = Join-Path $ReferenceRoot 'artifacts/lighting/reflections/donor-bounds-ab/261123-054749-909-70ae2d0'
$manifest = Join-Path $source 'inputs.json'
$baseline = Join-Path $source 'reflection-planar-donor.json'
$runner = Join-Path $source 'invoke-standing.ps1'
$presentMon = Join-Path $ReferenceRoot 'artifacts/terrain-flight-preflight/PresentMon-2.6.0-x64.exe'

function Assert-Hash([string] $Path, [string] $Hash) {
    if ((Get-FileHash -LiteralPath $Path).Hash -ine $Hash) {
        throw "Changed Coastal input at $Path"
    }
}

Assert-Hash $manifest '1FC5BEDB48B6A3F204530DD1221269053CF27FFAA13DB03A87CE9B36458AD466'
Assert-Hash $baseline '4B6C5AFBDE1AE34ADBAC457D7D4B72977BAF596CE71A8B96D429A6108B57F2DA'
Assert-Hash $runner 'FF1DEFD24566E8CC4E496E106714F1AD7FAEEA07BF9AF87058C1CD856B467A84'
Assert-Hash $presentMon 'B2A706BC6AD475749E3B7E3409263AA1E6906D45BDCF993F6DBC0F660188F1AF'
$inputs = Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json -AsHashtable
Assert-Hash $inputs.harness.path $inputs.harness.sha256
Assert-Hash $inputs.standing_input.path $inputs.standing_input.sha256
foreach ($mount in $inputs.mounts) { Assert-Hash $mount.path $mount.sha256 }

$run = (New-Item -ItemType Directory -Path $Evidence).FullName
Copy-Item -LiteralPath $runner -Destination $run
$inputs.revision_prefix = $SourceCommit.ToLowerInvariant()
$inputs.variants = [ordered]@{}
$inputs.presentmon = @{ path = $presentMon; sha256 = (Get-FileHash -LiteralPath $presentMon).Hash }

function Save-Arm([string] $Name, [string] $Profile, [System.Collections.IDictionary] $Config) {
    $path = Join-Path $run "$Name.json"
    if ($null -eq $Config) {
        Copy-Item -LiteralPath $baseline -Destination $path
    } else {
        $Config | ConvertTo-Json -Depth 32 | Set-Content -LiteralPath $path -Encoding utf8NoBOM
    }
    $inputs.variants[$Name] = @{
        profile = $Profile
        config = @{ path = $path; sha256 = (Get-FileHash -LiteralPath $path).Hash }
    }
}

function New-Arm {
    Get-Content -LiteralPath $baseline -Raw | ConvertFrom-Json -AsHashtable
}

function Add-Retention([System.Collections.IDictionary] $Config, [int] $CopyBudget) {
    $Config.exterior_water.planar_shadow_retention = @{
        max_bytes = 33554432
        max_copy_us = $CopyBudget
        estimated_copy_ns_per_kib = 8
    }
}

Save-Arm 'coastal-stock' 'sea-still' $null
$retained = New-Arm
Add-Retention $retained 300
Save-Arm 'coastal-retained' 'sea-still' $retained

$census = New-Arm
# A 2048-square D32 layer exceeds this copy allowance. This arm records stock draws.
Add-Retention $census 1
$census.exterior_water.planar_shadow_census = @{ delay_ms = 8000; max_cpu_us = 10000 }
Save-Arm 'coastal-census' 'sea-still' $census
$census.exterior_water.planar_sealed_terrain_bounds = $true
Save-Arm 'coastal-sealed-census' 'sea-still' $census
$sealed = New-Arm
$sealed.exterior_water.planar_sealed_terrain_bounds = $true
Save-Arm 'coastal-sealed' 'sea-still' $sealed

$cutStock = New-Arm
$cutStock.exterior_water.screen_reflections = $true
Save-Arm 'cut-stock' 'snap-turn' $cutStock
$cutRetained = New-Arm
$cutRetained.exterior_water.screen_reflections = $true
Add-Retention $cutRetained 300
Save-Arm 'cut-retained' 'snap-turn' $cutRetained
$cutFallback = New-Arm
$cutFallback.exterior_water = @{ roughness = $cutFallback.exterior_water.roughness; screen_reflections = $true }
Save-Arm 'cut-fallback' 'snap-turn' $cutFallback

$inputs | ConvertTo-Json -Depth 32 | Set-Content -LiteralPath (Join-Path $run 'inputs.json') -Encoding utf8NoBOM
Write-Output $run
