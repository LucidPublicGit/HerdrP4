#!/usr/bin/env bash
# One-command macOS/Linux launcher for the HerdrP4 live demo:
#   1. Builds px (if missing or source changed) and syncs the Herdr GPUI sidecar mod
#   2. Starts/refreshes the local Helix Core 2026.2 4-workspace demo environment
#   3. Generates and opens the interactive HTML Companion Workbench in your browser
#   4. Prints the 2-line snippet to inspect the same live demo inside Herdr App
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNTIME="$REPO_ROOT/.demo-runtime"
DB_PATH="$RUNTIME/px-state.db"
ENV_SH="$RUNTIME/demo_env.sh"
DASHBOARD="$RUNTIME/dashboard.html"

REFRESH_ONLY=0
REBUILD=0
NO_BROWSER=0
SKIP_MOD=0
for arg in "$@"; do
  case "$arg" in
    --refresh-only) REFRESH_ONLY=1 ;;
    --rebuild) REBUILD=1 ;;
    --no-browser) NO_BROWSER=1 ;;
    --skip-mod-install) SKIP_MOD=1 ;;
  esac
done

if [[ "$SKIP_MOD" -eq 0 ]]; then
  if [[ "$REBUILD" -eq 1 ]]; then
    "$REPO_ROOT/scripts/install_herdr_mod.sh" --rebuild
  else
    "$REPO_ROOT/scripts/install_herdr_mod.sh"
  fi
elif [[ "$REBUILD" -eq 1 || ! -x "$REPO_ROOT/target/release/px" ]]; then
  (cd "$REPO_ROOT" && cargo build --release)
fi

PX_BIN="$REPO_ROOT/target/release/px"
P4D_RUNNING=0
if [[ -f "$RUNTIME/p4d.pid" ]]; then
  PID="$(tr -d '[:space:]' < "$RUNTIME/p4d.pid")"
  if [[ -n "$PID" ]] && kill -0 "$PID" 2>/dev/null; then
    P4D_RUNNING=1
  fi
fi

if [[ "$REFRESH_ONLY" -eq 1 && "$P4D_RUNNING" -eq 1 && -f "$ENV_SH" && -f "$DB_PATH" ]]; then
  # shellcheck disable=SC1090
  source "$ENV_SH"
  echo "==> Fast-refreshing live HTML Workbench from running demo..."
  "$PX_BIN" --db "$DB_PATH" snapshot-html --refresh --diff-cl "$CL_COMBAT" -o "$DASHBOARD"
else
  echo "==> Running live Helix Core demo..."
  "$REPO_ROOT/demo/run_demo.sh"
fi

if [[ "$NO_BROWSER" -eq 0 && -f "$DASHBOARD" ]]; then
  echo "==> Opening HTML Companion Workbench: $DASHBOARD"
  if command -v open >/dev/null 2>&1; then
    open "$DASHBOARD"
  elif command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$DASHBOARD" >/dev/null 2>&1 &
  fi
fi

echo ""
echo "=================================================================="
echo " HerdrP4 Demo Ready!"
echo "=================================================================="
echo " HTML Workbench : $DASHBOARD"
echo ""
echo " To inspect this live demo inside Herdr App (P4 Sidecar panel):"
echo "   export PX_DB=\"$DB_PATH\""
echo "   cd \"$RUNTIME/workspaces/agent-combat\""
echo ""
echo " Shortcuts (HTML & Herdr): / search | j/k or Up/Down navigate | u/s Unified/Split | [ ] hunks | c CVD-safe"
echo " Herdr turn shortcuts    : t Last Turn | , . step turns | d delta Turn vs P4 Have"
echo " Clean up when done     : ./demo/cleanup_demo.sh"
