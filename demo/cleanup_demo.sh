#!/usr/bin/env bash
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNTIME="$REPO_ROOT/.demo-runtime"
if [[ -f "$RUNTIME/p4d.pid" ]]; then
  PID="$(cat "$RUNTIME/p4d.pid" || true)"
  if [[ -n "$PID" ]] && kill -0 "$PID" 2>/dev/null; then
    kill "$PID" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$PID" 2>/dev/null || break
      sleep 0.2
    done
    echo "Stopped demo p4d (PID $PID)."
  fi
fi
rm -rf "$RUNTIME"
echo "Cleaned $RUNTIME."
