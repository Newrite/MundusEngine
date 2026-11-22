# Run in the exclusive native lane. Each series preserves the original per-fixture ABBA.
param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Cook,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [switch]$Adaptive
)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Use a fresh output directory.' }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$baseline,$candidate = if ($Adaptive) { 'group','adaptive' } else { 'lane','group' }
foreach ($mode in @($baseline,$candidate)) { $null = New-Item -ItemType Directory -Path (Join-Path $out $mode) }
foreach ($run in @("$baseline/wall","$candidate/wall","$candidate/cut","$baseline/cut")) {
    $mode,$fixture = $run.Split('/')
    $trial = switch ($mode) { 'group' { 'RayGroup' } 'adaptive' { 'RayGroupAdaptive' } 'lane' { 'Lane' } }
    $dest = Join-Path $out $run
    $opts = @('-Viewer',$Viewer,'-OutputDirectory',$dest,'-TraceTrial',$trial)
    if ($fixture -eq 'wall') {
        & pwsh -NoProfile -File (Join-Path $PSScriptRoot 'capture_wall.ps1') @opts -Cook $Cook
        if ($LASTEXITCODE -ne 0) { throw "Wall capture failed in $dest." }
    } else {
        & pwsh -NoProfile -File (Join-Path $PSScriptRoot 'capture_editor.ps1') @opts -Cut
        if ($LASTEXITCODE -ne 0) {
            $report = Join-Path $dest 'comparison.json'
            if (!(Test-Path -LiteralPath $report -PathType Leaf)) {
                throw "Cut capture failed before the comparison in $dest."
            }
            $result = Get-Content -Raw -LiteralPath $report | ConvertFrom-Json
            if ($result.editor_wall_transfer -ne $true) { throw "Cut registration or optical controls failed in $dest." }
        }
    }
}
[string[]]$flags = @()
if ($Adaptive) { $flags += '--adaptive' }
python -B (Join-Path $PSScriptRoot 'compare_workgroups.py') $out @flags |
    Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
