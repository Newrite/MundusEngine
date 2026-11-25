param(
    [Parameter(Mandatory)][string]$BinaryPin,
    [Parameter(Mandatory)][string]$Fixtures,
    [Parameter(Mandatory)][string]$Output,
    [switch]$PrepareOnly,
    [switch]$FogOnly
)
$ErrorActionPreference = 'Stop'
$pin = (Resolve-Path -LiteralPath $BinaryPin).Path
$fixtures = (Resolve-Path -LiteralPath $Fixtures).Path
$check = Join-Path (Split-Path -Parent $fixtures) 'run-native-selection.ps1'
& $check -BinaryPin $pin -Fixtures $fixtures -Output $Output -CheckOnly
$binary = Get-Content -Raw -LiteralPath $pin | ConvertFrom-Json
if (Test-Path -LiteralPath $Output) { throw "Evidence already exists: $Output" }
$out = (New-Item -ItemType Directory -Path $Output).FullName
Copy-Item -LiteralPath $pin -Destination "$out/binary.json"

function Save-Json($Value, [string]$Name) {
    $Value | ConvertTo-Json -Depth 12 | Set-Content -Encoding utf8NoBOM -LiteralPath "$out/$Name.json"
}
foreach ($name in 'stock','zero-plane','one-plane','two-planes','one-plane-fog') {
    $config = Get-Content -Raw -LiteralPath "$fixtures/$name.json" | ConvertFrom-Json -AsHashtable
    $config.exterior_atmosphere.exposure_ev100 = 2.0
    Save-Json $config $name
    if ($name -in @('one-plane','one-plane-fog')) {
        $config.local_spot_shadows.fade_ms = 250
        Save-Json $config "$name-fade"
    }
}
Save-Json @{
    version=1; settle_ms=2000
    hdr_pairs=@(
        @( @(-4,1.7,-11.9), @(-5.65,1.7,-11.9) ),
        @( @(4,1.7,-11.9), @(5.65,1.7,-11.9) ),
        @( @(0,1.7,-11.9), @(-5.65,1.7,-11.9) )
    )
} 'optical-fixture'

function Step([int]$Duration, [double]$X, [double]$YRotation, [double]$WRotation, [double]$Z = 0) {
    @{duration_ms=$Duration; translation=@($X,1.7,$Z); rotation=@(0,$YRotation,0,$WRotation)}
}
$handoff = @(
    (Step 1700 2.8 0 1), (Step 1200 2.8 0 1),
    (Step 1700 -2.8 0 1), (Step 1200 -2.8 0 1),
    (Step 1000 -2.8 1 0), (Step 1200 -2.8 1 0)
)
Save-Json @{version=1; settle_ms=2000; motion=$handoff} 'handoff-fixture'
$leaveFog = @(
    (Step 1700 2.8 0 1), (Step 1200 2.8 0 1),
    (Step 1700 -2.8 0 1), (Step 1200 -2.8 0 1),
    (Step 1600 11.5 0 1 -10.8), (Step 1200 11.5 0 1 -10.8)
)
Save-Json @{version=1; settle_ms=2000; motion=$leaveFog} 'fog-fixture'
Save-Json ([ordered]@{
    source=$binary.source; viewer=$binary.viewer.sha256; pinned_pack_root=$fixtures
    packs=@('left','right','backwards','portal','fog' | ForEach-Object {
        Get-FileHash -LiteralPath "$fixtures/$_-pack/active.idx" | Select-Object Path,Hash
    })
    generated_inputs=@(Get-ChildItem -LiteralPath $out -Filter '*.json' | Get-FileHash | Select-Object Path,Hash)
}) 'inputs'
if ($PrepareOnly) {
    Write-Output "Prepared native controls at $out"
    return
}

$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$env:MUNDUS_ROUTE_TRACY = '0'
$env:NO_COLOR = '1'
function Capture([string]$Pack, [string]$Policy, [string]$Cue, [string]$Label, [switch]$Fog) {
    $busy = @(Get-Process -Name 'Wow*','WorldOfWarcraft*','mundus-viewer*','PresentMon*',
        'tracy-capture*','cargo','rustc','link','lld-link','mundus-cook' -ErrorAction SilentlyContinue)
    if ($busy.Count) { throw "Native host occupied: $($busy.ProcessName -join ', ')" }
    $flags = @('--capture-spawn', "$out/$Label.png",
               '--capture-spawn-fixture', "$out/$Cue.json")
    if ($Fog) { $flags += '--capture-spawn-wait-sun-fog' }
    & $binary.viewer.path --pack "$fixtures/$Pack-pack" --config "$out/$Policy.json" @flags *> "$out/$Label.log"
    if ($LASTEXITCODE) { throw "$Label exited $LASTEXITCODE" }
}
if (!$FogOnly) {
    foreach ($side in 'left','right') {
        Capture $side 'stock' 'optical-fixture' "$side-stock"
        Capture $side 'zero-plane' 'optical-fixture' "$side-zero"
        Capture $side 'one-plane' 'optical-fixture' "$side-one"
        Capture $side 'two-planes' 'optical-fixture' "$side-two"
    }
    Capture 'left' 'one-plane-fade' 'handoff-fixture' 'handoff'
}
Capture 'fog' 'one-plane-fog-fade' 'fog-fixture' 'fog' -Fog
$verify = Join-Path $PSScriptRoot 'validate_local_spot_fixture.py'
$checks = [ordered]@{}
if (!$FogOnly) {
    python $verify $out *> "$out/visible-report.json"
    $checks.visible = $LASTEXITCODE
    python $verify $out --optical *> "$out/optical-report.json"
    $checks.optical = $LASTEXITCODE
    python $verify --fade-log "$out/handoff.log" --round-trip *> "$out/handoff-report.json"
    $checks.handoff = $LASTEXITCODE
}
python $verify --fog-log "$out/fog.log" *> "$out/fog-report.json"
$checks.fog = $LASTEXITCODE
Save-Json $checks 'validation-exits'
if (@($checks.Values | Where-Object { $_ -ne 0 }).Count) { exit 1 }
