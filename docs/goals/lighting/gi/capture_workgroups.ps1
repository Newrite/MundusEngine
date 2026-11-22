# Run in the exclusive native lane. Each series preserves the original per-fixture ABBA.
param(
    [Parameter(Mandatory)][string]$Viewer,
    [Parameter(Mandatory)][string]$Cook,
    [Parameter(Mandatory)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Use a fresh output directory.' }
$out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
foreach ($mode in @('lane','group')) { $null = New-Item -ItemType Directory -Path (Join-Path $out $mode) }
foreach ($run in @('lane/wall','group/wall','group/cut','lane/cut')) {
    $mode,$fixture = $run.Split('/')
    $trial = if ($mode -eq 'group') { 'RayGroup' } else { 'Lane' }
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
python -B (Join-Path $PSScriptRoot 'compare_workgroups.py') $out |
    Tee-Object -FilePath (Join-Path $out 'comparison.json')
exit $LASTEXITCODE
