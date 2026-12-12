param(
    [int]$Port = 8766
)

$ErrorActionPreference = "SilentlyContinue"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path.ToLowerInvariant()

$procs = Get-CimInstance Win32_Process | Where-Object {
    $_.CommandLine -and
    $_.CommandLine.ToLowerInvariant().Contains("server.app") -and
    ($_.CommandLine.ToLowerInvariant().Contains($RepoRoot) -or $_.CommandLine.ToLowerInvariant().Contains("--port $Port"))
}

$stopped = 0
foreach ($p in $procs) {
    try {
        Stop-Process -Id $p.ProcessId -Force -ErrorAction Stop
        $stopped++
    } catch {}
}

Write-Host "[Parley] Stopped $stopped backend process(es)."
