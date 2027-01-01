# One-command Windows launcher for the HerdrP4 live demo:
#   1. Builds px.exe (if missing or source changed) and syncs the Herdr GPUI sidecar mod
#   2. Starts/refreshes the local Helix Core 2026.2 4-workspace demo environment
#   3. Generates and opens the interactive HTML Companion Workbench in your browser
#   4. Prints the 2-line snippet to inspect the same live demo inside Herdr App
param(
    [switch]$RefreshOnly,
    [switch]$Rebuild,
    [switch]$NoBrowser,
    [switch]$SkipModInstall
)

$ErrorActionPreference = "Stop"

$RepoRoot  = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Runtime   = Join-Path $RepoRoot ".demo-runtime"
$DbPath    = Join-Path $Runtime "px-state.db"
$EnvJson   = Join-Path $Runtime "demo_env.json"
$Dashboard = Join-Path $Runtime "dashboard.html"

# 1. Build px.exe & update Herdr GPUI mod (if Herdr App folder or mod install enabled)
$installArgs = @{}
if ($Rebuild) { $installArgs["Rebuild"] = $true }
if (-not $SkipModInstall) {
    & (Join-Path $RepoRoot "scripts\install_herdr_mod.ps1") @installArgs
} else {
    $pxBuilt = Join-Path $RepoRoot "target\release\px.exe"
    if ($Rebuild -or -not (Test-Path $pxBuilt)) {
        Write-Host "==> Building px.exe (cargo build --release)..."
        Push-Location $RepoRoot
        try {
            & cargo build --release
            if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed (exit $LASTEXITCODE)" }
        } finally {
            Pop-Location
        }
    }
}

$PxBin = Join-Path $RepoRoot "target\release\px.exe"
$p4dRunning = $false
if (Test-Path (Join-Path $Runtime "p4d.pid")) {
    $pidText = (Get-Content -Raw (Join-Path $Runtime "p4d.pid") -ErrorAction SilentlyContinue)
    if ($pidText -and ($pidText.Trim() -match '^\d+$')) {
        $proc = Get-Process -Id ([int]$pidText.Trim()) -ErrorAction SilentlyContinue
        if ($proc -and $proc.ProcessName -like "p4d*") { $p4dRunning = $true }
    }
}

# 2. Run full demo setup/walkthrough OR fast-refresh an already-running demo
if ($RefreshOnly -and $p4dRunning -and (Test-Path $EnvJson) -and (Test-Path $DbPath)) {
    $Meta = Get-Content -Raw $EnvJson | ConvertFrom-Json
    $env:P4PORT    = $Meta.PX_DEMO_PORT
    $env:P4TICKETS = $Meta.P4TICKETS
    $env:PX_P4_BIN = $Meta.PX_P4_BIN
    $env:PX_DB     = $Meta.PX_DB
    Write-Host "==> Fast-refreshing live HTML Workbench from running demo..."
    & $PxBin --db $DbPath snapshot-html --refresh --diff-cl "$($Meta.CL_COMBAT)" -o $Dashboard
    if ($LASTEXITCODE -ne 0) { throw "px snapshot-html failed (exit $LASTEXITCODE)" }
} else {
    Write-Host "==> Running live Helix Core demo..."
    & (Join-Path $PSScriptRoot "run_demo.ps1")
}

# 3. Open the Interactive HTML Companion Workbench in the default browser
if (-not $NoBrowser -and (Test-Path $Dashboard)) {
    Write-Host "==> Opening HTML Companion Workbench: $Dashboard"
    Start-Process $Dashboard
}

Write-Host ""
Write-Host "=================================================================="
Write-Host " HerdrP4 Demo Ready!"
Write-Host "=================================================================="
Write-Host " HTML Workbench : $Dashboard"
Write-Host ""
Write-Host " To inspect this live demo inside Herdr App (P4 Sidecar panel):"
Write-Host "   `$env:PX_DB = `"$DbPath`""
Write-Host "   cd `"$Runtime\workspaces\agent-combat`""
Write-Host ""
Write-Host " Shortcuts (HTML & Herdr): / search | j/k or Up/Down navigate | u/s Unified/Split | [ ] hunks | c CVD-safe"
Write-Host " Herdr turn shortcuts    : t Last Turn | , . step turns | d delta Turn vs P4 Have"
Write-Host " Clean up when done     : .\demo\cleanup_demo.ps1"
