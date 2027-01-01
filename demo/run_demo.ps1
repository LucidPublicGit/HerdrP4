# End-to-end walkthrough of every px feature against the live local Helix Core 2026.2 server on Windows.
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Runtime  = Join-Path $RepoRoot ".demo-runtime"
$EnvJson  = Join-Path $Runtime "demo_env.json"

$needSetup = -not (Test-Path $EnvJson)
if (-not $needSetup) {
    $pidFile = Join-Path $Runtime "p4d.pid"
    if (-not (Test-Path $pidFile)) {
        $needSetup = $true
    } else {
        $pidText = (Get-Content -Raw $pidFile -ErrorAction SilentlyContinue)
        if (-not $pidText -or -not ($pidText.Trim() -match '^\d+$')) {
            $needSetup = $true
        } else {
            $proc = Get-Process -Id ([int]$pidText.Trim()) -ErrorAction SilentlyContinue
            if (-not $proc -or $proc.ProcessName -notlike "p4d*") {
                $needSetup = $true
            }
        }
    }
}

if ($needSetup) {
    & (Join-Path $PSScriptRoot "setup_demo.ps1")
}

$Meta = Get-Content -Raw $EnvJson | ConvertFrom-Json
$env:P4PORT    = $Meta.PX_DEMO_PORT
$env:P4TICKETS = $Meta.P4TICKETS
$env:PX_P4_BIN = $Meta.PX_P4_BIN
$env:PX_DB     = $Meta.PX_DB
Remove-Item Env:P4CLIENT -ErrorAction SilentlyContinue
Remove-Item Env:P4USER   -ErrorAction SilentlyContinue

$PxBin       = $Meta.PX_BIN
$PxDb        = $Meta.PX_DB
$DemoRuntime = $Meta.DEMO_RUNTIME
$ClCombat    = $Meta.CL_COMBAT
$ClWeapons   = $Meta.CL_WEAPONS
$TurnCombat1 = $Meta.TURN_COMBAT_1
$TurnCombat2 = $Meta.TURN_COMBAT_2

$WsCombat  = Join-Path $DemoRuntime "workspaces\agent-combat"
$WsWeapons = Join-Path $DemoRuntime "workspaces\agent-weapons"

function Show-Banner {
    param([string]$Title)
    Write-Host ""
    Write-Host "=================================================================="
    Write-Host " $Title"
    Write-Host "=================================================================="
}

function Invoke-PxStep {
    param(
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [string]$WorkingDirectory = $RepoRoot,
        [hashtable]$ExtraEnv = @{},
        [switch]$AllowNonZero
    )
    $savedEnv = @{}
    foreach ($k in $ExtraEnv.Keys) {
        $savedEnv[$k] = [Environment]::GetEnvironmentVariable($k, "Process")
        [Environment]::SetEnvironmentVariable($k, $ExtraEnv[$k], "Process")
    }
    Push-Location $WorkingDirectory
    try {
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            & $PxBin @Arguments | Out-Host
            $code = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevPref
        }
        if (-not $AllowNonZero -and $code -ne 0) {
            throw "px failed (exit $code): $PxBin $($Arguments -join ' ')"
        }
        return $code
    } finally {
        Pop-Location
        foreach ($k in $ExtraEnv.Keys) {
            [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process")
        }
    }
}

Show-Banner "1. Workspace & Env Guard (px env --verify-server)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "env", "--verify-server"))

Show-Banner "2. Env Drift Fast-Fail Check (simulated wrong P4CLIENT)"
$exitEnv = Invoke-PxStep -WorkingDirectory $WsCombat -ExtraEnv @{ P4CLIENT = "wrong_client_name" } -Arguments @("--db", $PxDb, "env") -AllowNonZero
Write-Host "   -> exit code: $exitEnv (expected 2)"

Show-Banner "3. Idempotent Changelist Claiming (re-running claim-cl reuses CL #$ClCombat)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -ExtraEnv @{ HC_TERMINAL_ID = "t1"; HC_SESSION = "game-dev" } -Arguments @("--db", $PxDb, "claim-cl", "--task", "feat-dash-ability"))

Show-Banner "4. Cross-Workspace Lock & Overlap Check (px check-locks)"
$exitLocks = Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "check-locks", "//depot/Game/Source/Weapons/Weapon.cpp", "//depot/Game/Content/Maps/Arena.umap") -AllowNonZero
Write-Host "   -> exit code: $exitLocks (expected 3: lock/overlap detected)"

Show-Banner "5. Dry-Run Reconcile Preview with Generated-Artifact Filtering (px reconcile-preview)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "reconcile-preview", "--show-ignored"))

Show-Banner "6. Safe Revert Unchanged Dry-Run (px revert-unchanged)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "revert-unchanged", "--cl", "$ClCombat"))

Show-Banner "7. Human-Gated Policy Guard (blocking autonomous p4 submit & unguarded p4 sync)"
$exitSubmit = Invoke-PxStep -WorkingDirectory $WsWeapons `
    -ExtraEnv @{ HC_TERMINAL_ID = "t2"; HC_SESSION = "game-dev" } `
    -Arguments @("--db", $PxDb, "guard", "--actor", "codex", "--", "submit", "-c", "$ClWeapons") `
    -AllowNonZero
Write-Host "   -> p4 submit exit code: $exitSubmit (expected 4: approval required)"

$exitSync = Invoke-PxStep -WorkingDirectory $WsWeapons `
    -ExtraEnv @{ HC_TERMINAL_ID = "t2"; HC_SESSION = "game-dev" } `
    -Arguments @("--db", $PxDb, "guard", "--actor", "codex", "--", "sync") `
    -AllowNonZero
Write-Host "   -> p4 sync exit code: $exitSync (expected 4: approval required)"

[void](Invoke-PxStep -Arguments @("--db", $PxDb, "approvals", "--status", "pending"))

Show-Banner "8. Shelve & Review Workspace Handoff (non-destructive worker shelve + unshelve)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "shelve-handoff", "--cl", "$ClCombat", "--reviewer", "ws-review-lead", "--execute"))

Show-Banner "9. Unified Diff Preview (px diff --cl $ClCombat)"
[void](Invoke-PxStep -WorkingDirectory $WsCombat -Arguments @("--db", $PxDb, "diff", "--cl", "$ClCombat"))

Show-Banner "10. Active-Agent Recent & Last-Turn Changes (px recent & px file-diff --since-turn)"
[void](Invoke-PxStep -Arguments @("--db", $PxDb, "--workspace", "ws-agent-combat", "recent", "--window", "last-turn"))
if ($TurnCombat1) {
    Write-Host ""
    Write-Host "Earlier Turn (#$TurnCombat1) in agent-combat:"
    [void](Invoke-PxStep -Arguments @("--db", $PxDb, "--workspace", "ws-agent-combat", "recent", "--turn-id", "$TurnCombat1"))
}
Write-Host ""
Write-Host "Rolling 15m window across all workspaces:"
[void](Invoke-PxStep -Arguments @("--db", $PxDb, "recent", "--window", "15m"))
if ($TurnCombat2) {
    Write-Host ""
    Write-Host "Isolated Turn #$TurnCombat2 delta diff for PlayerCharacter.h (vs full P4 Have diff above):"
    [void](Invoke-PxStep -Arguments @("--db", $PxDb, "--workspace", "ws-agent-combat", "file-diff", "--rel-path", "Game/Source/Player/PlayerCharacter.h", "--since-turn", "$TurnCombat2"))
}

Show-Banner "11. Multi-Workspace Status & Prompt Segments (px status --all & px prompt)"
[void](Invoke-PxStep -Arguments @("--db", $PxDb, "status", "--all"))
Write-Host ""
Write-Host "Terminal prompt segments:"
foreach ($ws in @("agent-combat", "agent-weapons", "lighting", "review-lead")) {
    $wsPath = Join-Path $DemoRuntime "workspaces\$ws"
    Push-Location $wsPath
    try {
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $seg = (& $PxBin --db $PxDb prompt) | Out-String
        } finally {
            $ErrorActionPreference = $prevPref
        }
        Write-Host ("  {0,-15} -> {1}" -f $ws, $seg.Trim())
    } finally {
        Pop-Location
    }
}

Show-Banner "12. Generating Live Companion Dashboard HTML Snapshot"
$DashboardPath = Join-Path $DemoRuntime "dashboard.html"
[void](Invoke-PxStep -Arguments @("--db", $PxDb, "snapshot-html", "--refresh", "--diff-cl", "$ClCombat", "-o", $DashboardPath))
Write-Host "   Open: $DashboardPath"
