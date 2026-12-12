param(
    [switch]$Foreground,
    [switch]$Restart,
    [switch]$AllowShutdown,
    [int]$Port = 8766
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$VenvPy = Join-Path $RepoRoot ".venv\Scripts\python.exe"
$Url = "http://127.0.0.1:$Port"

if (-not (Test-Path $VenvPy)) {
    Write-Host "[Parley] Creating .venv..."
    Push-Location $RepoRoot
    try {
        if (Get-Command uv -ErrorAction SilentlyContinue) {
            uv venv .venv --python 3.11
            uv pip install --python .venv\Scripts\python.exe -e ".[dev]"
        } else {
            python -m venv .venv
            & $VenvPy -m pip install -e ".[dev]"
        }
    } finally {
        Pop-Location
    }
}

if ($Restart) {
    & (Join-Path $PSScriptRoot "stop-backend.ps1") -Port $Port
}

function Test-Healthy {
    try {
        $code = & $VenvPy -c "import urllib.request; op=urllib.request.build_opener(urllib.request.ProxyHandler({})); r=op.open('$Url/api/v1/health', timeout=2); print(r.status)" 2>$null
        return ($code -eq "200")
    } catch {
        return $false
    }
}

if (Test-Healthy) {
    Write-Host "[Parley] Backend already running at $Url"
    exit 0
}

$env:PYTHONUTF8 = "1"
$env:PYTHONIOENCODING = "utf-8"

$ArgList = @("-X", "utf8", "-m", "server.app", "--host", "127.0.0.1", "--port", "$Port")
if ($AllowShutdown) { $ArgList += "--allow-shutdown" }

if ($Foreground) {
    Write-Host "[Parley] Starting foreground backend at $Url ..."
    & $VenvPy @ArgList
    exit $LASTEXITCODE
}

$LogDir = if ($env:PARLEY_HOME) { Join-Path $env:PARLEY_HOME "data" } else { "D:\agent\parley\data" }
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
$StdOutLog = Join-Path $LogDir "backend.stdout.log"
$StdErrLog = Join-Path $LogDir "backend.stderr.log"

Start-Process -FilePath $VenvPy `
    -ArgumentList $ArgList `
    -WorkingDirectory $RepoRoot `
    -WindowStyle Hidden `
    -RedirectStandardOutput $StdOutLog `
    -RedirectStandardError $StdErrLog | Out-Null

$ready = $false
for ($i = 0; $i -lt 30; $i++) {
    Start-Sleep -Milliseconds 300
    if (Test-Healthy) {
        $ready = $true
        break
    }
}

if (-not $ready) {
    Write-Error "[Parley] Failed to start backend at $Url. Check $StdErrLog"
    exit 1
}

Write-Host "[Parley] Backend online at $Url (API docs: $Url/docs)"
