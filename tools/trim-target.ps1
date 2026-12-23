<#
.SYNOPSIS
    Keep Cargo's build folder (target\) below a size limit (default 5 GB).
.DESCRIPTION
    Cargo never deletes old build output: by 2026-12-22 target\ had grown to about 200 GB and filled
    the drive. Everything in target\ can be built again. Over the limit, target\debug goes first,
    then target\release. Installers live in dist\ and are not touched.
#>
[CmdletBinding()]
param([double]$MaxGB = 5)

$ErrorActionPreference = 'Stop'
$Target = Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..')).Path 'target'
if (-not (Test-Path (Join-Path $Target 'CACHEDIR.TAG'))) { return }

function Get-TargetGB {
    $sum = (Get-ChildItem $Target -Recurse -File -Force -ErrorAction SilentlyContinue |
        Measure-Object Length -Sum).Sum
    [math]::Round($sum / 1GB, 2)
}

$size = Get-TargetGB
foreach ($name in 'debug', 'release') {
    if ($size -le $MaxGB) { break }
    $dir = Join-Path $Target $name
    if (-not (Test-Path $dir)) { continue }
    if (Get-Process cargo, rustc -ErrorAction SilentlyContinue) {
        Write-Warning "[parley] target\ is $size GB (limit $MaxGB GB), but a build is running: not cleaned."
        return
    }
    Write-Host "[parley] target\ is $size GB (limit $MaxGB GB): removing target\$name"
    cmd /c rd /s /q "$dir"
    $size = Get-TargetGB
}
Write-Host "[parley] target\ is $size GB."
