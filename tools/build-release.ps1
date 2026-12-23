<#
.SYNOPSIS
    Build Parley Windows x64 release artifacts (NSIS setup installer, standalone portable desktop exe,
    and SHA256SUMS.txt) into dist\release-<version>\.
#>
[CmdletBinding()]
param(
    [switch]$Offline,
    [switch]$UseRsproxy,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

# Read workspace version from Cargo.toml
$cargoToml = Get-Content (Join-Path $RepoRoot 'Cargo.toml') -Raw
$verMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $verMatch.Success) {
    throw "Could not determine workspace version from Cargo.toml"
}
$Version = $verMatch.Groups[1].Value
Write-Host "[parley] Building release v$Version ..."

# The default font is not in the repository (licence); a release must not go out without it.
if (-not (Test-Path (Join-Path $RepoRoot 'crates\parley-app\assets\fonts\MiSans.lz'))) {
    throw "MiSans.lz is missing. Get MiSans from https://hyperos.mi.com/font/ and run tools\pack-fonts.ps1."
}

# Old build output is never deleted by Cargo itself; keep it below 5 GB, before and after.
& (Join-Path $PSScriptRoot 'trim-target.ps1')

if (-not $SkipBuild) {
    Push-Location $RepoRoot
    try {
        $argsList = @('build', '--release', '--workspace')
        if ($Offline) { $argsList += '--offline' }
        if ($UseRsproxy) {
            $argsList += @('--config', "source.crates-io.replace-with='rsproxy'")
            $argsList += @('--config', "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'")
        }
        & cargo @argsList
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$ReleaseBinDir = Join-Path $RepoRoot 'target\release'
$DesktopExe = Join-Path $ReleaseBinDir 'Parley.exe'
$CliExe = Join-Path $ReleaseBinDir 'parley-cli.exe'
if (-not (Test-Path $DesktopExe)) { throw "Missing $DesktopExe" }
if (-not (Test-Path $CliExe)) { throw "Missing $CliExe" }

$OutDir = Join-Path $RepoRoot "dist\release-$Version"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$SetupExe = Join-Path $OutDir "Parley-$Version-x64-setup.exe"
$PortableExe = Join-Path $OutDir "Parley-$Version-x64-portable.exe"

Copy-Item $DesktopExe $PortableExe -Force

# Locate NSIS makensis.exe (PATH, standard installs, or cached Tauri NSIS)
function Find-MakeNsis {
    $cmd = Get-Command makensis -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $candidates = @(
        (Join-Path $env:LOCALAPPDATA 'tauri\NSIS\makensis.exe'),
        'C:\Program Files (x86)\NSIS\makensis.exe',
        'C:\Program Files\NSIS\makensis.exe'
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path $c)) { return $c }
    }
    return $null
}

$MakeNsis = Find-MakeNsis
if (-not $MakeNsis) {
    throw "NSIS makensis.exe not found. Install NSIS or pass its location in PATH."
}
Write-Host "[parley] Using NSIS: $MakeNsis"

$NsiScript = Join-Path $RepoRoot 'tools\installer\parley.nsi'
$IconFile = Join-Path $RepoRoot 'crates\parley-app\assets\parley.ico'

& $MakeNsis `
    "/DPRODUCT_VERSION=$Version" `
    "/DBINARY_DIR=$ReleaseBinDir" `
    "/DICON_FILE=$IconFile" `
    "/DOUT_FILE=$SetupExe" `
    $NsiScript
if ($LASTEXITCODE -ne 0) {
    throw "makensis failed with exit code $LASTEXITCODE"
}

$ShaPath = Join-Path $OutDir 'SHA256SUMS.txt'
$shaLines = @()
foreach ($file in @($SetupExe, $PortableExe)) {
    $hash = (Get-FileHash -Algorithm SHA256 -Path $file).Hash.ToLower()
    $name = Split-Path $file -Leaf
    $shaLines += "$hash  $name"
}
[System.IO.File]::WriteAllText($ShaPath, ($shaLines -join "`n") + "`n", [System.Text.UTF8Encoding]::new($false))

& (Join-Path $PSScriptRoot 'trim-target.ps1')

Write-Host "[parley] Release artifacts ready in ${OutDir}:"
Get-Item $SetupExe, $PortableExe, $ShaPath |
    Select-Object Name, @{N='SizeMB';E={[math]::Round($_.Length/1MB,2)}} |
    Format-Table -AutoSize
