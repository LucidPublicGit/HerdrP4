# One-command installer/updater for px.exe + the zero-fork Herdr App `perforce-sidecar` GPUI mod on Windows.
param(
    [switch]$Rebuild,
    [switch]$SkipPath,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$ModSrc   = Join-Path $RepoRoot "herdr-mod\mods\perforce-sidecar"
# Herdr App reads from %USERPROFILE%\.config\herdr-app on Windows (also mirror to %APPDATA%\herdr-app if it exists)
$PrimaryConfigDir = Join-Path $env:USERPROFILE ".config\herdr-app"
$RoamingConfigDir = Join-Path $env:APPDATA "herdr-app"
$ModDest  = Join-Path $PrimaryConfigDir "mods\perforce-sidecar"
$BinDir   = Join-Path $env:LOCALAPPDATA "px\bin"
$PxBuilt  = Join-Path $RepoRoot "target\release\px.exe"
$PxDest   = Join-Path $BinDir "px.exe"

if (-not (Test-Path $ModSrc)) {
    throw "Missing sidecar mod source directory: $ModSrc"
}

$needBuild = $Rebuild -or (-not (Test-Path $PxBuilt))
if (-not $needBuild -and -not $SkipBuild) {
    $builtTime = (Get-Item $PxBuilt).LastWriteTimeUtc
    $newerSrc = Get-ChildItem -Path (Join-Path $RepoRoot "src") -Recurse -File |
        Where-Object { $_.LastWriteTimeUtc -gt $builtTime } |
        Select-Object -First 1
    if ($newerSrc) { $needBuild = $true }
}

if ($needBuild -and -not $SkipBuild) {
    Write-Host "==> Building px.exe (cargo build --release)..."
    Push-Location $RepoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed (exit $LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
}

if (Test-Path $PxBuilt) {
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    Copy-Item -Force $PxBuilt $PxDest
    Write-Host "==> Installed px.exe -> $PxDest"

    $cargoPx = Join-Path $env:USERPROFILE ".cargo\bin\px.exe"
    if (Test-Path $cargoPx) {
        Copy-Item -Force $PxBuilt $cargoPx
        Write-Host "    Also updated $cargoPx"
    }

    if (-not $SkipPath) {
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $parts = @()
        if ($userPath) { $parts = $userPath -split ';' | Where-Object { $_ } }
        $alreadyOnUserPath = $parts | Where-Object { $_.TrimEnd('\') -ieq $BinDir.TrimEnd('\') }
        if (-not $alreadyOnUserPath) {
            $newPath = ($parts + $BinDir) -join ';'
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            Write-Host "==> Added $BinDir to User PATH (new terminals & Herdr sessions will find px automatically)"
        }
        if (($env:Path -split ';') -notcontains $BinDir) {
            $env:Path = "$BinDir;$env:Path"
        }
    }
}

function Sync-ModFiles {
    param([string]$TargetDir)
    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    # Preserve existing IDE helpers like gpui-kit.d.ts / jsconfig.json while refreshing all mod assets
    Get-ChildItem -Path $TargetDir -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -in @(".js", ".svg") -or $_.Name -eq "mod.json" } |
        Remove-Item -Force -ErrorAction SilentlyContinue
    Get-ChildItem -Path $ModSrc -File | Copy-Item -Destination $TargetDir -Force
}

Write-Host "==> Installing Herdr GPUI mod (real files, no symlinks) -> $ModDest"
Sync-ModFiles -TargetDir $ModDest

if ((Test-Path $RoamingConfigDir) -and ($RoamingConfigDir -ine $PrimaryConfigDir)) {
    $roamingModDest = Join-Path $RoamingConfigDir "mods\perforce-sidecar"
    if (Test-Path $roamingModDest) {
        Sync-ModFiles -TargetDir $roamingModDest
        Write-Host "    Also synced secondary folder -> $roamingModDest"
    }
}

$jsCount  = (Get-ChildItem -Path $ModDest -Filter "*.js").Count
$svgCount = (Get-ChildItem -Path $ModDest -Filter "*.svg").Count
Write-Host "    Copied $jsCount JS module(s), $svgCount SVG icon(s), and mod.json"

$herdrExe = $null
$herdrCmd = Get-Command "herdr-app" -ErrorAction SilentlyContinue
if ($herdrCmd) {
    $herdrExe = $herdrCmd.Source
} else {
    $defaultHerdrExe = Join-Path $env:LOCALAPPDATA "Programs\herdr-app\herdr-app.exe"
    if (Test-Path $defaultHerdrExe) { $herdrExe = $defaultHerdrExe }
}

if ($herdrExe) {
    Write-Host "==> Validating mod with $herdrExe check..."
    & $herdrExe check $ModDest
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "herdr-app check returned exit $LASTEXITCODE"
    }
} else {
    Write-Host "    (herdr-app CLI not found on PATH or %LOCALAPPDATA%\Programs\herdr-app; skipped check)"
}

$layoutFile = Join-Path $PrimaryConfigDir "layouts\main-p4-sidecar.json"
if (Test-Path $layoutFile) {
    Write-Host "==> Layout 'main-p4-sidecar' detected — Herdr hot-reloads the updated mod automatically!"
} else {
    Write-Host ""
    Write-Host "First-time Herdr App layout setup (one-time only):"
    Write-Host '  herdr-app do mod.clone ''{"name":"tabs","as":"tabs-p4-sidecar"}'''
    Write-Host '  herdr-app do layout.clone ''{"name":"main","as":"main-p4-sidecar"}'''
    Write-Host "  Add 'perforce-sidecar' to tabs-p4-sidecar\main.js and panel-body in layouts\main-p4-sidecar.json"
    Write-Host '  herdr-app do layout.switch ''{"name":"main-p4-sidecar"}'''
    Write-Host "  Full recipe: $RepoRoot\herdr-mod\RECIPE.md"
}
