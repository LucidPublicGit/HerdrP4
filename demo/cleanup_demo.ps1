# Stops the local demo p4d.exe server and removes .demo-runtime.
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Runtime  = Join-Path $RepoRoot ".demo-runtime"
$PidFile  = Join-Path $Runtime "p4d.pid"

if (Test-Path $PidFile) {
    $pidText = Get-Content -Raw $PidFile -ErrorAction SilentlyContinue
    if ($pidText -and ($pidText.Trim() -match '^\d+$')) {
        $p4dPid = [int]$pidText.Trim()
        $proc = Get-Process -Id $p4dPid -ErrorAction SilentlyContinue
        if ($proc -and $proc.ProcessName -like "p4d*") {
            Stop-Process -Id $p4dPid -Force -ErrorAction SilentlyContinue
            for ($i = 0; $i -lt 25; $i++) {
                if (-not (Get-Process -Id $p4dPid -ErrorAction SilentlyContinue)) { break }
                Start-Sleep -Milliseconds 200
            }
            Write-Host "Stopped demo p4d (PID $p4dPid)."
        }
    }
}

if (Test-Path $Runtime) {
    for ($attempt = 0; $attempt -lt 10; $attempt++) {
        try {
            Remove-Item -Recurse -Force $Runtime -ErrorAction Stop
            break
        } catch {
            if ($attempt -eq 9) { throw }
            Start-Sleep -Milliseconds 300
        }
    }
}

Write-Host "Cleaned $Runtime."
