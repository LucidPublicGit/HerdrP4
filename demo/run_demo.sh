#!/usr/bin/env bash
# End-to-end walkthrough of every px feature against the live local Helix Core 2026.2 server.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNTIME="$REPO_ROOT/.demo-runtime"
if [[ ! -f "$RUNTIME/demo_env.sh" ]]; then
  "$REPO_ROOT/demo/setup_demo.sh"
fi
source "$RUNTIME/demo_env.sh"

banner() {
  echo ""
  echo "=================================================================="
  echo " $1"
  echo "=================================================================="
}

banner "1. Workspace & Env Guard (px env --verify-server)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" env --verify-server)

banner "2. Env Drift Fast-Fail Check (simulated wrong P4CLIENT)"
set +e
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && P4CLIENT="wrong_client_name" "$PX_BIN" --db "$PX_DB" env)
echo "   -> exit code: $? (expected 2)"
set -e

banner "3. Idempotent Changelist Claiming (re-running claim-cl reuses CL #$CL_COMBAT)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && HC_TERMINAL_ID="t1" HC_SESSION="game-dev" "$PX_BIN" --db "$PX_DB" claim-cl --task feat-dash-ability)

banner "4. Cross-Workspace Lock & Overlap Check (px check-locks)"
set +e
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" check-locks //depot/Game/Source/Weapons/Weapon.cpp //depot/Game/Content/Maps/Arena.umap)
echo "   -> exit code: $? (expected 3: lock/overlap detected)"
set -e

banner "5. Dry-Run Reconcile Preview with Generated-Artifact Filtering (px reconcile-preview)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" reconcile-preview --show-ignored)

banner "6. Safe Revert Unchanged Dry-Run (px revert-unchanged)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" revert-unchanged --cl "$CL_COMBAT")

banner "7. Human-Gated Policy Guard (blocking autonomous p4 submit & unguarded p4 sync)"
set +e
(cd "$DEMO_RUNTIME/workspaces/agent-weapons" && HC_TERMINAL_ID="t2" HC_SESSION="game-dev" "$PX_BIN" --db "$PX_DB" guard --actor codex -- submit -c "$CL_WEAPONS")
echo "   -> p4 submit exit code: $? (expected 4: approval required)"
(cd "$DEMO_RUNTIME/workspaces/agent-weapons" && HC_TERMINAL_ID="t2" HC_SESSION="game-dev" "$PX_BIN" --db "$PX_DB" guard --actor codex -- sync)
echo "   -> p4 sync exit code: $? (expected 4: approval required)"
set -e
"$PX_BIN" --db "$PX_DB" approvals --status pending

banner "8. Shelve & Review Workspace Handoff (non-destructive worker shelve + unshelve)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" shelve-handoff --cl "$CL_COMBAT" --reviewer ws-review-lead --execute)

banner "9. Unified Diff Preview (px diff --cl $CL_COMBAT)"
(cd "$DEMO_RUNTIME/workspaces/agent-combat" && "$PX_BIN" --db "$PX_DB" diff --cl "$CL_COMBAT")

banner "10. Active-Agent Recent & Last-Turn Changes (px recent & px file-diff --since-turn)"
"$PX_BIN" --db "$PX_DB" --workspace ws-agent-combat recent --window last-turn
if [[ -n "${TURN_COMBAT_1:-}" ]]; then
  echo ""
  echo "Earlier Turn (#$TURN_COMBAT_1) in agent-combat:"
  "$PX_BIN" --db "$PX_DB" --workspace ws-agent-combat recent --turn-id "$TURN_COMBAT_1"
fi
echo ""
echo "Rolling 15m window across all workspaces:"
"$PX_BIN" --db "$PX_DB" recent --window 15m
if [[ -n "${TURN_COMBAT_2:-}" ]]; then
  echo ""
  echo "Isolated Turn #$TURN_COMBAT_2 delta diff for PlayerCharacter.h (vs full P4 Have diff above):"
  "$PX_BIN" --db "$PX_DB" --workspace ws-agent-combat file-diff --rel-path Game/Source/Player/PlayerCharacter.h --since-turn "$TURN_COMBAT_2"
fi

banner "11. Multi-Workspace Status & Prompt Segments (px status --all & px prompt)"
"$PX_BIN" --db "$PX_DB" status --all
echo ""
echo "Terminal prompt segments:"
for ws in agent-combat agent-weapons lighting review-lead; do
  printf "  %-15s -> %s\n" "$ws" "$(cd "$DEMO_RUNTIME/workspaces/$ws" && "$PX_BIN" --db "$PX_DB" prompt)"
done

banner "12. Generating Live Companion Dashboard HTML Snapshot"
"$PX_BIN" --db "$PX_DB" snapshot-html --refresh --diff-cl "$CL_COMBAT" -o "$DEMO_RUNTIME/dashboard.html"
echo "   Open: $DEMO_RUNTIME/dashboard.html"
