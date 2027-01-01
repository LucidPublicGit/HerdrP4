# Spins up a real local Helix Core (p4d 2026.2) demo environment on Windows with 4 workspaces,
# seed game code + binary (+l) map asset, pending CLs, cross-workspace overlaps,
# exclusive locks, shelved handoff, tracked multi-turn agent checkpoints/edits,
# generated build artifacts, and px SQLite state.
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$P4Bin    = if ($env:PX_P4_BIN)    { $env:PX_P4_BIN }    else { Join-Path $RepoRoot ".tools\perforce\p4.exe" }
$P4dBin   = if ($env:PX_P4D_BIN)   { $env:PX_P4D_BIN }   else { Join-Path $RepoRoot ".tools\perforce\p4d.exe" }
$PxBin    = if ($env:PX_BIN) {
    $env:PX_BIN
} elseif (Test-Path (Join-Path $RepoRoot "target\release\px.exe")) {
    Join-Path $RepoRoot "target\release\px.exe"
} else {
    Join-Path $RepoRoot "target\debug\px.exe"
}
$Runtime  = Join-Path $RepoRoot ".demo-runtime"
$Port     = if ($env:PX_DEMO_PORT) { $env:PX_DEMO_PORT } else { "127.0.0.1:16667" }
$DbPath   = Join-Path $Runtime "px-state.db"
# Ephemeral localhost-only (127.0.0.1) demo credential; override via PX_DEMO_PASS if desired
$DemoPass = if ($env:PX_DEMO_PASS) { $env:PX_DEMO_PASS } else { "LocalDemo#2026!" }

$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Write-Utf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    [System.IO.File]::WriteAllText($Path, $Content, $Utf8NoBom)
}

function Append-Utf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    [System.IO.File]::AppendAllText($Path, $Content, $Utf8NoBom)
}

# Write native Windows CRLF text matching Perforce `LineEnd: local` so diffs show clean inline hunks.
function Write-WorkspaceText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    $crlf = ($Content -replace "`r`n", "`n" -replace "`n", "`r`n")
    if (-not $crlf.EndsWith("`r`n")) { $crlf += "`r`n" }
    Write-Utf8NoBom -Path $Path -Content $crlf
}

function Append-WorkspaceText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    $crlf = ($Content -replace "`r`n", "`n" -replace "`n", "`r`n")
    if (-not $crlf.EndsWith("`r`n")) { $crlf += "`r`n" }
    Append-Utf8NoBom -Path $Path -Content $crlf
}

function Clear-DirGracefully {
    param([Parameter(Mandatory = $true)][string]$DirPath)
    if (-not (Test-Path $DirPath)) { return }
    Get-ChildItem -Path $DirPath -Force -ErrorAction SilentlyContinue | ForEach-Object {
        try {
            Remove-Item -LiteralPath $_.FullName -Recurse -Force -ErrorAction Stop
        } catch {
            if ($_.PSIsContainer) {
                Clear-DirGracefully -DirPath $_.FullName
            }
        }
    }
}

function Invoke-P4 {
    param(
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [string]$StdinText = $null,
        [string]$WorkingDirectory = $RepoRoot
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $P4Bin
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = ($null -ne $StdinText)
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true

    $escaped = $Arguments | ForEach-Object {
        if ($_ -match '[\s"]') {
            '"' + ($_ -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
        } else {
            $_
        }
    }
    $psi.Arguments = $escaped -join ' '

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()

    if ($null -ne $StdinText) {
        $bytes = $Utf8NoBom.GetBytes($StdinText)
        $proc.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
        $proc.StandardInput.BaseStream.Flush()
        $proc.StandardInput.Close()
    }

    $proc.WaitForExit()
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()

    if ($proc.ExitCode -ne 0) {
        throw "p4 command failed (exit $($proc.ExitCode)): p4 $($psi.Arguments)`nSTDOUT: $stdout`nSTDERR: $stderr"
    }
    return $stdout
}

function Invoke-Px {
    param(
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [string]$WorkingDirectory = $RepoRoot,
        [hashtable]$ExtraEnv = @{},
        [switch]$CaptureOutput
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
            if ($CaptureOutput) {
                $out = & $PxBin @Arguments 2>&1
                $code = $LASTEXITCODE
            } else {
                & $PxBin @Arguments | Out-Host
                $code = $LASTEXITCODE
            }
        } finally {
            $ErrorActionPreference = $prevPref
        }
        if ($code -ne 0) {
            if ($CaptureOutput) {
                throw "px failed (exit $code): $PxBin $($Arguments -join ' ')`n$($out -join "`n")"
            }
            throw "px failed (exit $code): $PxBin $($Arguments -join ' ')"
        }
        if ($CaptureOutput) {
            return ($out | Out-String)
        }
    } finally {
        Pop-Location
        foreach ($k in $ExtraEnv.Keys) {
            [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process")
        }
    }
}

if (-not (Test-Path $P4Bin) -or -not (Test-Path $P4dBin)) {
    Write-Error "Missing p4.exe/p4d.exe in $RepoRoot\.tools\perforce\. Download Helix Core binaries first."
    exit 1
}

if (-not (Test-Path $PxBin)) {
    Write-Host "==> Building px.exe (cargo build --release)"
    Push-Location $RepoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed with exit code $LASTEXITCODE" }
    } finally {
        Pop-Location
    }
    $PxBin = Join-Path $RepoRoot "target\release\px.exe"
}

# Clean any prior demo server
$PidFile = Join-Path $Runtime "p4d.pid"
if (Test-Path $PidFile) {
    $OldPidText = (Get-Content -Raw $PidFile -ErrorAction SilentlyContinue)
    if ($OldPidText) {
        $OldPid = $OldPidText.Trim()
        if ($OldPid -match '^\d+$') {
            $oldProc = Get-Process -Id ([int]$OldPid) -ErrorAction SilentlyContinue
            if ($oldProc -and $oldProc.ProcessName -like "p4d*") {
                Stop-Process -Id $oldProc.Id -Force -ErrorAction SilentlyContinue
                Start-Sleep -Milliseconds 600
            }
        }
    }
}

if (Test-Path $Runtime) {
    $removed = $false
    for ($attempt = 0; $attempt -lt 4; $attempt++) {
        try {
            Remove-Item -Recurse -Force $Runtime -ErrorAction Stop
            $removed = $true
            break
        } catch {
            Start-Sleep -Milliseconds 250
        }
    }
    if (-not $removed) {
        Write-Host "==> Cleaning .demo-runtime in-place (keeping open terminal directories intact)..."
        Clear-DirGracefully -DirPath $Runtime
    }
}

$P4Root    = Join-Path $Runtime "p4root"
$WsCombat  = Join-Path $Runtime "workspaces\agent-combat"
$WsWeapons = Join-Path $Runtime "workspaces\agent-weapons"
$WsLight   = Join-Path $Runtime "workspaces\lighting"
$WsReview  = Join-Path $Runtime "workspaces\review-lead"

foreach ($dir in @($P4Root, $WsCombat, $WsWeapons, $WsLight, $WsReview)) {
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
}

Write-Host "==> Starting local Helix Core p4d 2026.2 on $Port (real security=4 ticket auth)"
$P4dLog = Join-Path $Runtime "p4d.log"
$p4dProc = Start-Process -FilePath $P4dBin `
    -ArgumentList @("-r", $P4Root, "-p", $Port, "-L", $P4dLog) `
    -WindowStyle Hidden `
    -PassThru

Write-Utf8NoBom -Path $PidFile -Content "$($p4dProc.Id)"

# Wait until p4d is accepting TCP connections
$portParts = $Port.Split(":")
$bindHost = if ($portParts.Length -ge 2) { $portParts[0] } else { "127.0.0.1" }
$bindPort = [int]$portParts[-1]
$ready = $false
for ($i = 0; $i -lt 50; $i++) {
    if ($p4dProc.HasExited) {
        throw "p4d.exe exited prematurely with code $($p4dProc.ExitCode). Check $P4dLog"
    }
    try {
        $tcp = New-Object System.Net.Sockets.TcpClient
        $tcp.Connect($bindHost, $bindPort)
        $tcp.Close()
        $ready = $true
        break
    } catch {
        Start-Sleep -Milliseconds 200
    }
}
if (-not $ready) {
    throw "Timed out waiting for p4d.exe to listen on $Port. Check $P4dLog"
}

$TicketsPath = Join-Path $Runtime "p4tickets"
$env:P4PORT    = $Port
$env:P4TICKETS = $TicketsPath
$env:PX_P4_BIN = $P4Bin
$env:PX_DB     = $DbPath
Remove-Item Env:P4CLIENT -ErrorAction SilentlyContinue
Remove-Item Env:P4USER   -ErrorAction SilentlyContinue

Write-Host "==> Bootstrapping Helix 2026.2 superuser (alex) and collaborator (maya)"
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "alex", "passwd") -StdinText "$DemoPass`n$DemoPass`n")
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "alex", "login")  -StdinText "$DemoPass`n")
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "alex", "configure", "set", "dm.user.resetpassword=0"))

$mayaSpec = @"
User: maya
Email: maya@studio.local
FullName: Maya Lighting
"@ -replace "`r`n", "`n"
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "alex", "user", "-f", "-i") -StdinText ($mayaSpec + "`n"))
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "alex", "passwd", "maya") -StdinText "$DemoPass`n$DemoPass`n")
[void](Invoke-P4 -Arguments @("-p", $Port, "-u", "maya", "login") -StdinText "$DemoPass`n")

function New-DemoClient {
    param(
        [string]$User,
        [string]$Client,
        [string]$Root
    )
    $clientSpec = @"
Client: $Client
Owner: $User
Root: $Root
Options: noallwrite noclobber nocompress unlocked nomodtime normdir
SubmitOptions: submitunchanged
LineEnd: local
View:
	//depot/Game/... //$Client/Game/...
"@ -replace "`r`n", "`n"
    [void](Invoke-P4 -Arguments @("-p", $Port, "-u", $User, "client", "-i") -StdinText ($clientSpec + "`n"))

    $p4config = @"
P4PORT=$Port
P4USER=$User
P4CLIENT=$Client
P4TICKETS=$TicketsPath
"@ -replace "`r`n", "`n"
    Write-Utf8NoBom -Path (Join-Path $Root ".p4config") -Content ($p4config + "`n")
}

Write-Host "==> Creating 4 Perforce client workspaces"
New-DemoClient -User "alex" -Client "dev_game_agent_combat"  -Root $WsCombat
New-DemoClient -User "alex" -Client "dev_game_agent_weapons" -Root $WsWeapons
New-DemoClient -User "maya" -Client "dev_game_lighting"      -Root $WsLight
New-DemoClient -User "alex" -Client "dev_game_review_lead"   -Root $WsReview

Write-Host "==> Seeding initial Game depot files (C++ source, INI configs, binary+l map asset)"
foreach ($sub in @(
    "Game\Source\Player\Abilities",
    "Game\Source\Weapons",
    "Game\Config",
    "Game\Content\Maps"
)) {
    New-Item -ItemType Directory -Force -Path (Join-Path $WsCombat $sub) | Out-Null
}

Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\PlayerCharacter.h") -Content @"
#pragma once
class APlayerCharacter {
public:
    virtual void SetupPlayerInputComponent();
    void StartSprint();
    void StopSprint();

    float WalkSpeed = 600.f;
    float SprintSpeed = 950.f;
    float MaxHealth = 100.f;
    float Health = 100.f;
};
"@

Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\PlayerCharacter.cpp") -Content @"
#include "PlayerCharacter.h"

void APlayerCharacter::SetupPlayerInputComponent() {
    // Bind movement actions
}
void APlayerCharacter::StartSprint() { WalkSpeed = SprintSpeed; }
void APlayerCharacter::StopSprint()  { WalkSpeed = 600.f; }
"@

Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Weapons\Weapon.cpp") -Content @"
#include <algorithm>

struct FWeaponState {
    int32_t MagazineAmmo = 30;
    int32_t MaxMagazine = 30;
    int32_t ReserveAmmo = 120;

    void Reload() {
        int32_t Needed = MaxMagazine - MagazineAmmo;
        int32_t Taken = std::min(Needed, ReserveAmmo);
        MagazineAmmo += Taken;
        ReserveAmmo -= Taken;
    }
};
"@

Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Config\DefaultGame.ini") -Content @"
[/Script/Game.MovementSettings]
BaseWalkSpeed=600.0
SprintMultiplier=1.58
"@

$arenaV1 = [byte[]]@(0x89) + $Utf8NoBom.GetBytes("UMAP") + [byte[]]@(0x00, 0x01) + $Utf8NoBom.GetBytes("ARENA_BASE_LIGHTING_V1`n")
[System.IO.File]::WriteAllBytes((Join-Path $WsCombat "Game\Content\Maps\Arena.umap"), $arenaV1)

[void](Invoke-P4 -WorkingDirectory $WsCombat -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_combat", "add",
    "Game/Source/Player/PlayerCharacter.h",
    "Game/Source/Player/PlayerCharacter.cpp",
    "Game/Source/Weapons/Weapon.cpp",
    "Game/Config/DefaultGame.ini"
))
[void](Invoke-P4 -WorkingDirectory $WsCombat -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_combat", "add", "-t", "binary+l",
    "Game/Content/Maps/Arena.umap"
))
[void](Invoke-P4 -WorkingDirectory $WsCombat -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_combat", "submit", "-d", "Initial Game baseline (CL 1)"
))

Write-Host "==> Syncing all 4 workspaces to baseline"
[void](Invoke-P4 -WorkingDirectory $WsWeapons -Arguments @("-p", $Port, "-u", "alex", "-c", "dev_game_agent_weapons", "sync"))
[void](Invoke-P4 -WorkingDirectory $WsLight   -Arguments @("-p", $Port, "-u", "maya", "-c", "dev_game_lighting",      "sync"))
[void](Invoke-P4 -WorkingDirectory $WsReview  -Arguments @("-p", $Port, "-u", "alex", "-c", "dev_game_review_lead",   "sync"))

Write-Host "==> Registering all 4 workspaces in px SQLite store ($DbPath)"
Invoke-Px -Arguments @("--db", $DbPath, "init", "--id", "ws-agent-combat",  "--name", "agent-combat",  "--root", $WsCombat,  "--client", "dev_game_agent_combat",  "--port", $Port, "--user", "alex", "--stream", "//depot/Game", "--role", "worker")
Invoke-Px -Arguments @("--db", $DbPath, "init", "--id", "ws-agent-weapons", "--name", "agent-weapons", "--root", $WsWeapons, "--client", "dev_game_agent_weapons", "--port", $Port, "--user", "alex", "--stream", "//depot/Game", "--role", "worker")
Invoke-Px -Arguments @("--db", $DbPath, "init", "--id", "ws-lighting",      "--name", "lighting",      "--root", $WsLight,   "--client", "dev_game_lighting",      "--port", $Port, "--user", "maya", "--stream", "//depot/Game", "--role", "worker")
Invoke-Px -Arguments @("--db", $DbPath, "init", "--id", "ws-review-lead",   "--name", "review-lead",   "--root", $WsReview,  "--client", "dev_game_review_lead",   "--port", $Port, "--user", "alex", "--stream", "//depot/Game", "--role", "reviewer")

Write-Host "==> Simulating parallel Herdr agents claiming numbered pending CLs"
$combatJson = Invoke-Px -WorkingDirectory $WsCombat `
    -ExtraEnv @{ HC_TERMINAL_ID = "t1"; HC_SESSION = "game-dev"; PX_AGENT_NAME = "claude-code" } `
    -Arguments @("--db", $DbPath, "claim-cl", "--task", "feat-dash-ability", "--description", "Add dash ability to player character", "--json") `
    -CaptureOutput
$ClCombat = ($combatJson | ConvertFrom-Json).cl_number

$weaponsJson = Invoke-Px -WorkingDirectory $WsWeapons `
    -ExtraEnv @{ HC_TERMINAL_ID = "t2"; HC_SESSION = "game-dev"; PX_AGENT_NAME = "codex" } `
    -Arguments @("--db", $DbPath, "claim-cl", "--task", "fix-partial-reload", "--description", "Fix weapon reload keeping partial magazine", "--json") `
    -CaptureOutput
$ClWeapons = ($weaponsJson | ConvertFrom-Json).cl_number

$lightingJson = Invoke-Px -WorkingDirectory $WsLight `
    -ExtraEnv @{ HC_TERMINAL_ID = "t3"; HC_SESSION = "game-dev"; PX_AGENT_NAME = "lighting-agent" } `
    -Arguments @("--db", $DbPath, "claim-cl", "--task", "arena-lighting-pass", "--description", "Arena lighting pass (shelved for review)", "--json") `
    -CaptureOutput
$ClLighting = ($lightingJson | ConvertFrom-Json).cl_number

Write-Host "   Claimed CLs: combat=#$ClCombat, weapons=#$ClWeapons, lighting=#$ClLighting"

Write-Host "==> Recording tracked multi-turn agent edits (px checkpoint + px record-edit)"

# 1) agent-combat: Turn 1 (initial dash scaffold) + Turn 2 (cooldown/stamina polish + unopened DashTuning.h)
#    Inside the same long-lived CL ($ClCombat) to showcase isolated per-turn diffs vs full P4 Have diffs.
$turnCombat1Json = Invoke-Px -WorkingDirectory $WsCombat `
    -Arguments @("--db", $DbPath, "checkpoint", "--event", "start", "--turn", "1", "--terminal", "t1", "--agent", "claude-code", "--json") `
    -CaptureOutput
$TurnCombat1 = ($turnCombat1Json | ConvertFrom-Json).turn.id

[void](Invoke-P4 -WorkingDirectory $WsCombat -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_combat", "edit", "-c", "$ClCombat",
    "Game/Source/Player/PlayerCharacter.h",
    "Game/Source/Weapons/Weapon.cpp",
    "Game/Source/Player/PlayerCharacter.cpp"
))

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Player/PlayerCharacter.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)
Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\PlayerCharacter.h") -Content @"
#pragma once
class APlayerCharacter {
public:
    virtual void SetupPlayerInputComponent();
    void StartSprint();
    void StopSprint();
    void Dash();

    float WalkSpeed = 600.f;
    float SprintSpeed = 950.f;
    float MaxHealth = 100.f;
    float DashStrength = 1400.f;
    float DashCooldown = 1.50f;
    float Health = 100.f;
    float LastDashTime = -10.f;
};
"@
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Player/PlayerCharacter.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Player/Abilities/DashAbility.cpp", "--terminal", "t1", "--agent", "claude-code", "--tool", "Write") -CaptureOutput)
Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\Abilities\DashAbility.cpp") -Content @"
#include "../PlayerCharacter.h"
void APlayerCharacter::Dash() {
    // Initial dash impulse
    LastDashTime = 0.f;
}
"@
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Player/Abilities/DashAbility.cpp", "--terminal", "t1", "--agent", "claude-code", "--tool", "Write") -CaptureOutput)

[void](Invoke-P4 -WorkingDirectory $WsCombat -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_combat", "add", "-c", "$ClCombat",
    "Game/Source/Player/Abilities/DashAbility.cpp"
))

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "checkpoint", "--event", "end", "--turn", "1", "--terminal", "t1", "--agent", "claude-code", "--state", "done") -CaptureOutput)

$turnCombat2Json = Invoke-Px -WorkingDirectory $WsCombat `
    -Arguments @("--db", $DbPath, "checkpoint", "--event", "start", "--turn", "2", "--terminal", "t1", "--agent", "claude-code", "--json") `
    -CaptureOutput
$TurnCombat2 = ($turnCombat2Json | ConvertFrom-Json).turn.id

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Player/PlayerCharacter.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)
Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\PlayerCharacter.h") -Content @"
#pragma once
class APlayerCharacter {
public:
    virtual void SetupPlayerInputComponent();
    void StartSprint();
    void StopSprint();
    void Dash();
    bool CanDash(float CurrentTime) const;

    float WalkSpeed = 600.f;
    float SprintSpeed = 950.f;
    float MaxHealth = 100.f;
    float DashStrength = 1400.f;
    float DashCooldown = 1.25f;
    float DashStaminaCost = 25.f;
    float Health = 100.f;
    float LastDashTime = -10.f;
};
"@
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Player/PlayerCharacter.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Player/Abilities/DashAbility.cpp", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)
Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\Abilities\DashAbility.cpp") -Content @"
#include "../PlayerCharacter.h"

bool APlayerCharacter::CanDash(float CurrentTime) const {
    return (CurrentTime - LastDashTime) >= DashCooldown;
}

void APlayerCharacter::Dash() {
    // Impulse burst with cooldown guard
    LastDashTime = 0.f;
}
"@
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Player/Abilities/DashAbility.cpp", "--terminal", "t1", "--agent", "claude-code", "--tool", "Edit") -CaptureOutput)

# Untracked source (tracked via record-edit even before p4 add!) + generated build artifacts for reconcile-preview demo
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Player/DashTuning.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Write") -CaptureOutput)
Write-WorkspaceText -Path (Join-Path $WsCombat "Game\Source\Player\DashTuning.h") -Content @"
#pragma once
constexpr float kDashStaminaCost = 25.f;
constexpr float kDashCooldownSeconds = 1.25f;
"@
[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Player/DashTuning.h", "--terminal", "t1", "--agent", "claude-code", "--tool", "Write") -CaptureOutput)

Write-Utf8NoBom -Path (Join-Path $WsCombat "Game\Intermediate\Build\Win64\Game.obj") -Content "obj-bytes`n"
Write-Utf8NoBom -Path (Join-Path $WsCombat "Game\Binaries\Win64\GameEditor.pdb")     -Content "pdb-bytes`n"
Write-Utf8NoBom -Path (Join-Path $WsCombat "Game\Saved\Logs\Game.log")               -Content "runtime-log`n"

[void](Invoke-Px -WorkingDirectory $WsCombat -Arguments @("--db", $DbPath, "checkpoint", "--event", "end", "--turn", "2", "--terminal", "t1", "--agent", "claude-code", "--state", "done") -CaptureOutput)

# 2) agent-weapons edits Weapon.cpp (CREATES REAL CROSS-WORKSPACE OVERLAP!) & DefaultGame.ini inside Turn 1
$turnWeapons1Json = Invoke-Px -WorkingDirectory $WsWeapons `
    -Arguments @("--db", $DbPath, "checkpoint", "--event", "start", "--turn", "1", "--terminal", "t2", "--agent", "codex", "--json") `
    -CaptureOutput
$TurnWeapons1 = ($turnWeapons1Json | ConvertFrom-Json).turn.id

[void](Invoke-P4 -WorkingDirectory $WsWeapons -Arguments @(
    "-p", $Port, "-u", "alex", "-c", "dev_game_agent_weapons", "edit", "-c", "$ClWeapons",
    "Game/Source/Weapons/Weapon.cpp",
    "Game/Config/DefaultGame.ini"
))

[void](Invoke-Px -WorkingDirectory $WsWeapons -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Source/Weapons/Weapon.cpp", "--terminal", "t2", "--agent", "codex", "--tool", "Edit") -CaptureOutput)
Append-WorkspaceText -Path (Join-Path $WsWeapons "Game\Source\Weapons\Weapon.cpp") -Content @"

// Prevent wasting partial magazine when cancelling reload early
static constexpr bool kPreservePartialMag = true;
"@
[void](Invoke-Px -WorkingDirectory $WsWeapons -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Source/Weapons/Weapon.cpp", "--terminal", "t2", "--agent", "codex", "--tool", "Edit") -CaptureOutput)

[void](Invoke-Px -WorkingDirectory $WsWeapons -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Config/DefaultGame.ini", "--terminal", "t2", "--agent", "codex", "--tool", "Edit") -CaptureOutput)
Append-WorkspaceText -Path (Join-Path $WsWeapons "Game\Config\DefaultGame.ini") -Content "PreservePartialMagazine=true"
[void](Invoke-Px -WorkingDirectory $WsWeapons -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Config/DefaultGame.ini", "--terminal", "t2", "--agent", "codex", "--tool", "Edit") -CaptureOutput)

[void](Invoke-Px -WorkingDirectory $WsWeapons -Arguments @("--db", $DbPath, "checkpoint", "--event", "end", "--turn", "1", "--terminal", "t2", "--agent", "codex", "--state", "done") -CaptureOutput)

# 3) lighting checks out Arena.umap (+l EXCLUSIVE LOCK!) and shelves it inside Turn 1
$turnLighting1Json = Invoke-Px -WorkingDirectory $WsLight `
    -Arguments @("--db", $DbPath, "checkpoint", "--event", "start", "--turn", "1", "--terminal", "t3", "--agent", "lighting-agent", "--json") `
    -CaptureOutput
$TurnLighting1 = ($turnLighting1Json | ConvertFrom-Json).turn.id

[void](Invoke-P4 -WorkingDirectory $WsLight -Arguments @(
    "-p", $Port, "-u", "maya", "-c", "dev_game_lighting", "edit", "-c", "$ClLighting",
    "Game/Content/Maps/Arena.umap"
))
[void](Invoke-Px -WorkingDirectory $WsLight -Arguments @("--db", $DbPath, "record-edit", "--phase", "pre", "--path", "Game/Content/Maps/Arena.umap", "--terminal", "t3", "--agent", "lighting-agent", "--tool", "Write") -CaptureOutput)
$arenaV2 = [byte[]]@(0x89) + $Utf8NoBom.GetBytes("UMAP") + [byte[]]@(0x00, 0x02) + $Utf8NoBom.GetBytes("ARENA_BAKED_GI_LIGHTING_V2`n")
[System.IO.File]::WriteAllBytes((Join-Path $WsLight "Game\Content\Maps\Arena.umap"), $arenaV2)
[void](Invoke-Px -WorkingDirectory $WsLight -Arguments @("--db", $DbPath, "record-edit", "--phase", "post", "--path", "Game/Content/Maps/Arena.umap", "--terminal", "t3", "--agent", "lighting-agent", "--tool", "Write") -CaptureOutput)

[void](Invoke-P4 -WorkingDirectory $WsLight -Arguments @(
    "-p", $Port, "-u", "maya", "-c", "dev_game_lighting", "shelve", "-c", "$ClLighting"
))
[void](Invoke-Px -WorkingDirectory $WsLight -Arguments @("--db", $DbPath, "checkpoint", "--event", "end", "--turn", "1", "--terminal", "t3", "--agent", "lighting-agent", "--state", "done") -CaptureOutput)

Write-Host "   Recorded turns: combat=#$TurnCombat1,#$TurnCombat2, weapons=#$TurnWeapons1, lighting=#$TurnLighting1"

# Save demo metadata for run_demo.ps1
$DemoMeta = [ordered]@{
    PX_DEMO_PORT    = $Port
    P4TICKETS       = $TicketsPath
    PX_P4_BIN       = $P4Bin
    PX_DB           = $DbPath
    PX_BIN          = $PxBin
    DEMO_RUNTIME    = $Runtime
    CL_COMBAT       = [int]$ClCombat
    CL_WEAPONS      = [int]$ClWeapons
    CL_LIGHTING     = [int]$ClLighting
    TURN_COMBAT_1   = [int]$TurnCombat1
    TURN_COMBAT_2   = [int]$TurnCombat2
    TURN_WEAPONS_1  = [int]$TurnWeapons1
    TURN_LIGHTING_1 = [int]$TurnLighting1
}
Write-Utf8NoBom -Path (Join-Path $Runtime "demo_env.json") -Content (($DemoMeta | ConvertTo-Json -Depth 4) + "`n")

Write-Host "==> Running initial px watch --once to populate SQLite cache & detect overlaps"
Invoke-Px -Arguments @("--db", $DbPath, "watch", "--once", "--snapshot-out", (Join-Path $Runtime "snapshot.json"))

Write-Host ""
Write-Host "Demo environment ready! Run .\demo\run_demo.ps1 to walk through all px features."
