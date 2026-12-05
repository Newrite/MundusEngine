param(
    [Parameter(Mandatory)][string] $Viewer,
    [Parameter(Mandatory)][string] $Cook,
    [Parameter(Mandatory)][string] $OutputDirectory,
    [switch] $Cost
)
$ErrorActionPreference = 'Stop'
$viewerPath = (Resolve-Path -LiteralPath $Viewer).Path
$cookPath = (Resolve-Path -LiteralPath $Cook).Path
$capture = Join-Path $PSScriptRoot '../../../../tools/gpu_capture.py'
python -B (Join-Path $PSScriptRoot 'prepare.py') $OutputDirectory --cooker $cookPath
if ($LASTEXITCODE -ne 0) { throw 'RT sun fixture preparation failed.' }
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$pack = Join-Path $out 'pack'
$config = Join-Path $out 'config.json'
$pixels = Join-Path $out 'pixels'
& $cookPath --placement-pages (Join-Path $out 'source') $pack *> (Join-Path $out 'cook.log')
if ($LASTEXITCODE -ne 0) { throw 'Fixture cook failed.' }
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
Get-FileHash -LiteralPath $viewerPath,$cookPath,$config,(Join-Path $pack 'active.idx') |
    ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'inputs.json') -Encoding utf8
if ($Cost) {
    $reference = Get-Content -Raw -LiteralPath $config | ConvertFrom-Json -AsHashtable
    $reference.ray_irradiance.Remove('direct_sun')
    $referencePath = Join-Path $out 'reference.json'
    $reference | ConvertTo-Json -Depth 32 | Set-Content -LiteralPath $referencePath -Encoding utf8NoBOM
    foreach ($arm in @('reference', 'direct')) {
        $armConfig = if ($arm -eq 'reference') { $referencePath } else { $config }
        $armDir = Join-Path $out $arm
        python -B $capture --audit (Join-Path $out "$arm.audit.json") (Join-Path $out "$arm.log") -- $viewerPath --pack $pack --config $armConfig --ray-sun-cost-route $armDir
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    python -B (Join-Path $PSScriptRoot 'cost.py') $out
    if ($LASTEXITCODE -ne 0) { throw 'RT sun cost attribution failed.' }
    return
}
python -B $capture (Join-Path $out 'viewer.log') -- $viewerPath --pack $pack --config $config --ray-sun-route $pixels
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$receipt = Join-Path $pixels 'receiver.json'
if (!(Test-Path -LiteralPath $receipt)) {
    throw 'Hardware sun pixel proof failed. See viewer.log.'
}
Get-Content -LiteralPath $receipt
