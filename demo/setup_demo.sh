#!/usr/bin/env bash
# Spins up a real local Helix Core (p4d 2026.2) demo environment with 4 workspaces,
# seed game code + binary (+l) map asset, pending CLs, cross-workspace overlaps,
# exclusive locks, shelved handoff, tracked multi-turn agent checkpoints/edits,
# generated build artifacts, and px SQLite state.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
P4_BIN="${PX_P4_BIN:-$REPO_ROOT/.tools/perforce/p4}"
P4D_BIN="${PX_P4D_BIN:-$REPO_ROOT/.tools/perforce/p4d}"
if [[ -n "${PX_BIN:-}" ]]; then
  PX_BIN="$PX_BIN"
elif [[ -x "$REPO_ROOT/target/release/px" ]]; then
  PX_BIN="$REPO_ROOT/target/release/px"
else
  PX_BIN="$REPO_ROOT/target/debug/px"
fi
RUNTIME="$REPO_ROOT/.demo-runtime"
PORT="${PX_DEMO_PORT:-127.0.0.1:16667}"
DB_PATH="$RUNTIME/px-state.db"

if [[ ! -x "$P4_BIN" || ! -x "$P4D_BIN" ]]; then
  echo "Missing p4/p4d in $REPO_ROOT/.tools/perforce/. Download Helix Core binaries first." >&2
  exit 1
fi
if [[ ! -x "$PX_BIN" ]]; then
  (cd "$REPO_ROOT" && cargo build)
fi

# Clean any prior demo server
if [[ -f "$RUNTIME/p4d.pid" ]]; then
  OLD_PID="$(cat "$RUNTIME/p4d.pid" || true)"
  if [[ -n "$OLD_PID" ]] && kill -0 "$OLD_PID" 2>/dev/null; then
    kill "$OLD_PID" 2>/dev/null || true
    sleep 1
  fi
fi
rm -rf "$RUNTIME"
mkdir -p "$RUNTIME/p4root" "$RUNTIME/workspaces/agent-combat" \
         "$RUNTIME/workspaces/agent-weapons" \
         "$RUNTIME/workspaces/lighting" \
         "$RUNTIME/workspaces/review-lead"

echo "==> Starting local Helix Core p4d 2026.2 on $PORT (real security=4 ticket auth)"
"$P4D_BIN" -r "$RUNTIME/p4root" -p "$PORT" -L "$RUNTIME/p4d.log" -d
sleep 1
pgrep -f "$RUNTIME/p4root" > "$RUNTIME/p4d.pid" || true

export P4PORT="$PORT"
export P4TICKETS="$RUNTIME/p4tickets"
export PX_P4_BIN="$P4_BIN"
export PX_DB="$DB_PATH"
# Ephemeral localhost-only (127.0.0.1) demo credential; override via PX_DEMO_PASS if desired
DEMO_PASS="${PX_DEMO_PASS:-LocalDemo#2026!}"

echo "==> Bootstrapping Helix 2026.2 superuser (alex) and collaborator (maya)"
printf '%s\n%s\n' "$DEMO_PASS" "$DEMO_PASS" | "$P4_BIN" -p "$PORT" -u alex passwd >/dev/null
printf '%s\n' "$DEMO_PASS" | "$P4_BIN" -p "$PORT" -u alex login >/dev/null
"$P4_BIN" -p "$PORT" -u alex configure set dm.user.resetpassword=0 >/dev/null
"$P4_BIN" -p "$PORT" -u alex user -f -i <<'EOF' >/dev/null
User: maya
Email: maya@studio.local
FullName: Maya Lighting
EOF
printf '%s\n%s\n' "$DEMO_PASS" "$DEMO_PASS" | "$P4_BIN" -p "$PORT" -u alex passwd maya >/dev/null
printf '%s\n' "$DEMO_PASS" | "$P4_BIN" -p "$PORT" -u maya login >/dev/null

create_client() {
  local user="$1"
  local client="$2"
  local root="$3"
  "$P4_BIN" -p "$PORT" -u "$user" client -i <<EOF >/dev/null
Client: $client
Owner: $user
Root: $root
Options: noallwrite noclobber nocompress unlocked nomodtime normdir
SubmitOptions: submitunchanged
LineEnd: local
View:
	//depot/Game/... //$client/Game/...
EOF
  cat > "$root/.p4config" <<EOF
P4PORT=$PORT
P4USER=$user
P4CLIENT=$client
P4TICKETS=$RUNTIME/p4tickets
EOF
}

echo "==> Creating 4 Perforce client workspaces"
create_client "alex" "dev_game_agent_combat"  "$RUNTIME/workspaces/agent-combat"
create_client "alex" "dev_game_agent_weapons" "$RUNTIME/workspaces/agent-weapons"
create_client "maya" "dev_game_lighting"      "$RUNTIME/workspaces/lighting"
create_client "alex" "dev_game_review_lead"   "$RUNTIME/workspaces/review-lead"

echo "==> Seeding initial Game depot files (C++ source, INI configs, binary+l map asset)"
WS_COMBAT="$RUNTIME/workspaces/agent-combat"
mkdir -p "$WS_COMBAT/Game/Source/Player/Abilities" \
         "$WS_COMBAT/Game/Source/Weapons" \
         "$WS_COMBAT/Game/Config" \
         "$WS_COMBAT/Game/Content/Maps"

cat > "$WS_COMBAT/Game/Source/Player/PlayerCharacter.h" <<'EOF'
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
EOF

cat > "$WS_COMBAT/Game/Source/Player/PlayerCharacter.cpp" <<'EOF'
#include "PlayerCharacter.h"

void APlayerCharacter::SetupPlayerInputComponent() {
    // Bind movement actions
}
void APlayerCharacter::StartSprint() { WalkSpeed = SprintSpeed; }
void APlayerCharacter::StopSprint()  { WalkSpeed = 600.f; }
EOF

cat > "$WS_COMBAT/Game/Source/Weapons/Weapon.cpp" <<'EOF'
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
EOF

cat > "$WS_COMBAT/Game/Config/DefaultGame.ini" <<'EOF'
[/Script/Game.MovementSettings]
BaseWalkSpeed=600.0
SprintMultiplier=1.58
EOF

printf '\x89UMAP\x00\x01ARENA_BASE_LIGHTING_V1\n' > "$WS_COMBAT/Game/Content/Maps/Arena.umap"

(
  cd "$WS_COMBAT"
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_combat add \
    Game/Source/Player/PlayerCharacter.h \
    Game/Source/Player/PlayerCharacter.cpp \
    Game/Source/Weapons/Weapon.cpp \
    Game/Config/DefaultGame.ini >/dev/null
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_combat add -t binary+l \
    Game/Content/Maps/Arena.umap >/dev/null
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_combat submit -d "Initial Game baseline (CL 1)" >/dev/null
)

echo "==> Syncing all 4 workspaces to baseline"
"$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_weapons sync >/dev/null
"$P4_BIN" -p "$PORT" -u maya -c dev_game_lighting sync >/dev/null
"$P4_BIN" -p "$PORT" -u alex -c dev_game_review_lead sync >/dev/null

echo "==> Registering all 4 workspaces in px SQLite store ($DB_PATH)"
"$PX_BIN" --db "$DB_PATH" init --id ws-agent-combat  --name agent-combat  --root "$RUNTIME/workspaces/agent-combat"  --client dev_game_agent_combat  --port "$PORT" --user alex --stream //depot/Game --role worker
"$PX_BIN" --db "$DB_PATH" init --id ws-agent-weapons --name agent-weapons --root "$RUNTIME/workspaces/agent-weapons" --client dev_game_agent_weapons --port "$PORT" --user alex --stream //depot/Game --role worker
"$PX_BIN" --db "$DB_PATH" init --id ws-lighting      --name lighting      --root "$RUNTIME/workspaces/lighting"      --client dev_game_lighting      --port "$PORT" --user maya --stream //depot/Game --role worker
"$PX_BIN" --db "$DB_PATH" init --id ws-review-lead   --name review-lead   --root "$RUNTIME/workspaces/review-lead"   --client dev_game_review_lead   --port "$PORT" --user alex --stream //depot/Game --role reviewer

echo "==> Simulating parallel Herdr agents claiming numbered pending CLs"
CL_COMBAT="$(
  cd "$RUNTIME/workspaces/agent-combat"
  HC_TERMINAL_ID="t1" HC_SESSION="game-dev" PX_AGENT_NAME="claude-code" \
    "$PX_BIN" --db "$DB_PATH" claim-cl --task feat-dash-ability --description "Add dash ability to player character" --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["cl_number"])'
)"
CL_WEAPONS="$(
  cd "$RUNTIME/workspaces/agent-weapons"
  HC_TERMINAL_ID="t2" HC_SESSION="game-dev" PX_AGENT_NAME="codex" \
    "$PX_BIN" --db "$DB_PATH" claim-cl --task fix-partial-reload --description "Fix weapon reload keeping partial magazine" --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["cl_number"])'
)"
CL_LIGHTING="$(
  cd "$RUNTIME/workspaces/lighting"
  HC_TERMINAL_ID="t3" HC_SESSION="game-dev" PX_AGENT_NAME="lighting-agent" \
    "$PX_BIN" --db "$DB_PATH" claim-cl --task arena-lighting-pass --description "Arena lighting pass (shelved for review)" --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["cl_number"])'
)"

echo "   Claimed CLs: combat=#$CL_COMBAT, weapons=#$CL_WEAPONS, lighting=#$CL_LIGHTING"

echo "==> Recording tracked multi-turn agent edits (px checkpoint + px record-edit)"

# 1) agent-combat: Turn 1 (initial dash scaffold) + Turn 2 (cooldown/stamina polish + unopened DashTuning.h)
#    Inside the same long-lived CL ($CL_COMBAT) to showcase isolated per-turn diffs vs full P4 Have diffs.
TURN_COMBAT_1="$(
  cd "$RUNTIME/workspaces/agent-combat"
  "$PX_BIN" --db "$DB_PATH" checkpoint --event start --turn 1 --terminal t1 --agent claude-code --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["turn"]["id"])'
)"
(
  cd "$RUNTIME/workspaces/agent-combat"
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_combat edit -c "$CL_COMBAT" \
    Game/Source/Player/PlayerCharacter.h \
    Game/Source/Weapons/Weapon.cpp \
    Game/Source/Player/PlayerCharacter.cpp >/dev/null

  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Player/PlayerCharacter.h --terminal t1 --agent claude-code --tool Edit >/dev/null
  cat > Game/Source/Player/PlayerCharacter.h <<'EOF'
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
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Player/PlayerCharacter.h --terminal t1 --agent claude-code --tool Edit >/dev/null

  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Player/Abilities/DashAbility.cpp --terminal t1 --agent claude-code --tool Write >/dev/null
  cat > Game/Source/Player/Abilities/DashAbility.cpp <<'EOF'
#include "../PlayerCharacter.h"
void APlayerCharacter::Dash() {
    // Initial dash impulse
    LastDashTime = 0.f;
}
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Player/Abilities/DashAbility.cpp --terminal t1 --agent claude-code --tool Write >/dev/null
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_combat add -c "$CL_COMBAT" \
    Game/Source/Player/Abilities/DashAbility.cpp >/dev/null

  "$PX_BIN" --db "$DB_PATH" checkpoint --event end --turn 1 --terminal t1 --agent claude-code --state done >/dev/null
)

TURN_COMBAT_2="$(
  cd "$RUNTIME/workspaces/agent-combat"
  "$PX_BIN" --db "$DB_PATH" checkpoint --event start --turn 2 --terminal t1 --agent claude-code --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["turn"]["id"])'
)"
(
  cd "$RUNTIME/workspaces/agent-combat"
  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Player/PlayerCharacter.h --terminal t1 --agent claude-code --tool Edit >/dev/null
  cat > Game/Source/Player/PlayerCharacter.h <<'EOF'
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
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Player/PlayerCharacter.h --terminal t1 --agent claude-code --tool Edit >/dev/null

  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Player/Abilities/DashAbility.cpp --terminal t1 --agent claude-code --tool Edit >/dev/null
  cat > Game/Source/Player/Abilities/DashAbility.cpp <<'EOF'
#include "../PlayerCharacter.h"

bool APlayerCharacter::CanDash(float CurrentTime) const {
    return (CurrentTime - LastDashTime) >= DashCooldown;
}

void APlayerCharacter::Dash() {
    // Impulse burst with cooldown guard
    LastDashTime = 0.f;
}
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Player/Abilities/DashAbility.cpp --terminal t1 --agent claude-code --tool Edit >/dev/null

  # Create untracked source (tracked via record-edit even before p4 add!) + generated build artifacts for reconcile-preview demo
  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Player/DashTuning.h --terminal t1 --agent claude-code --tool Write >/dev/null
  cat > Game/Source/Player/DashTuning.h <<'EOF'
#pragma once
constexpr float kDashStaminaCost = 25.f;
constexpr float kDashCooldownSeconds = 1.25f;
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Player/DashTuning.h --terminal t1 --agent claude-code --tool Write >/dev/null

  mkdir -p Game/Intermediate/Build/Win64 Game/Binaries/Win64 Game/Saved/Logs
  echo "obj-bytes" > Game/Intermediate/Build/Win64/Game.obj
  echo "pdb-bytes" > Game/Binaries/Win64/GameEditor.pdb
  echo "runtime-log" > Game/Saved/Logs/Game.log

  "$PX_BIN" --db "$DB_PATH" checkpoint --event end --turn 2 --terminal t1 --agent claude-code --state done >/dev/null
)

# 2) agent-weapons edits Weapon.cpp (CREATES REAL CROSS-WORKSPACE OVERLAP!) & DefaultGame.ini inside Turn 1
TURN_WEAPONS_1="$(
  cd "$RUNTIME/workspaces/agent-weapons"
  "$PX_BIN" --db "$DB_PATH" checkpoint --event start --turn 1 --terminal t2 --agent codex --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["turn"]["id"])'
)"
(
  cd "$RUNTIME/workspaces/agent-weapons"
  "$P4_BIN" -p "$PORT" -u alex -c dev_game_agent_weapons edit -c "$CL_WEAPONS" \
    Game/Source/Weapons/Weapon.cpp \
    Game/Config/DefaultGame.ini >/dev/null
  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Source/Weapons/Weapon.cpp --terminal t2 --agent codex --tool Edit >/dev/null
  cat >> Game/Source/Weapons/Weapon.cpp <<'EOF'

// Prevent wasting partial magazine when cancelling reload early
static constexpr bool kPreservePartialMag = true;
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Source/Weapons/Weapon.cpp --terminal t2 --agent codex --tool Edit >/dev/null

  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Config/DefaultGame.ini --terminal t2 --agent codex --tool Edit >/dev/null
  cat >> Game/Config/DefaultGame.ini <<'EOF'
PreservePartialMagazine=true
EOF
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Config/DefaultGame.ini --terminal t2 --agent codex --tool Edit >/dev/null

  "$PX_BIN" --db "$DB_PATH" checkpoint --event end --turn 1 --terminal t2 --agent codex --state done >/dev/null
)

# 3) lighting checks out Arena.umap (+l EXCLUSIVE LOCK!) and shelves it inside Turn 1
TURN_LIGHTING_1="$(
  cd "$RUNTIME/workspaces/lighting"
  "$PX_BIN" --db "$DB_PATH" checkpoint --event start --turn 1 --terminal t3 --agent lighting-agent --json \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["turn"]["id"])'
)"
(
  cd "$RUNTIME/workspaces/lighting"
  "$P4_BIN" -p "$PORT" -u maya -c dev_game_lighting edit -c "$CL_LIGHTING" \
    Game/Content/Maps/Arena.umap >/dev/null
  "$PX_BIN" --db "$DB_PATH" record-edit --phase pre --path Game/Content/Maps/Arena.umap --terminal t3 --agent lighting-agent --tool Write >/dev/null
  printf '\x89UMAP\x00\x02ARENA_BAKED_GI_LIGHTING_V2\n' > Game/Content/Maps/Arena.umap
  "$PX_BIN" --db "$DB_PATH" record-edit --phase post --path Game/Content/Maps/Arena.umap --terminal t3 --agent lighting-agent --tool Write >/dev/null
  "$P4_BIN" -p "$PORT" -u maya -c dev_game_lighting shelve -c "$CL_LIGHTING" >/dev/null
  "$PX_BIN" --db "$DB_PATH" checkpoint --event end --turn 1 --terminal t3 --agent lighting-agent --state done >/dev/null
)

echo "   Recorded turns: combat=#$TURN_COMBAT_1,#$TURN_COMBAT_2, weapons=#$TURN_WEAPONS_1, lighting=#$TURN_LIGHTING_1"

# Save demo metadata for run_demo.sh
cat > "$RUNTIME/demo_env.sh" <<EOF
export PX_DEMO_PORT="$PORT"
export P4TICKETS="$RUNTIME/p4tickets"
export PX_P4_BIN="$P4_BIN"
export PX_DB="$DB_PATH"
export PX_BIN="$PX_BIN"
export DEMO_RUNTIME="$RUNTIME"
export CL_COMBAT="$CL_COMBAT"
export CL_WEAPONS="$CL_WEAPONS"
export CL_LIGHTING="$CL_LIGHTING"
export TURN_COMBAT_1="$TURN_COMBAT_1"
export TURN_COMBAT_2="$TURN_COMBAT_2"
export TURN_WEAPONS_1="$TURN_WEAPONS_1"
export TURN_LIGHTING_1="$TURN_LIGHTING_1"
EOF

echo "==> Running initial px watch --once to populate SQLite cache & detect overlaps"
"$PX_BIN" --db "$DB_PATH" watch --once --snapshot-out "$RUNTIME/snapshot.json"

echo ""
echo "Demo environment ready! Run ./demo/run_demo.sh to walk through all px features."
