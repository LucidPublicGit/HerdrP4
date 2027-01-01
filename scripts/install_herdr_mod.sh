#!/usr/bin/env bash
# One-command installer/updater for px + the zero-fork Herdr App `perforce-sidecar` GPUI mod (macOS/Linux).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MOD_SRC="$REPO_ROOT/herdr-mod/mods/perforce-sidecar"
MOD_DEST="${XDG_CONFIG_HOME:-$HOME/.config}/herdr-app/mods/perforce-sidecar"
BIN_DIR="$HOME/.local/bin"
PX_BUILT="$REPO_ROOT/target/release/px"

REBUILD=0
SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --rebuild) REBUILD=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
  esac
done

if [[ ! -d "$MOD_SRC" ]]; then
  echo "ERROR: Missing sidecar mod directory: $MOD_SRC" >&2
  exit 1
fi

NEED_BUILD="$REBUILD"
if [[ "$NEED_BUILD" -eq 0 && "$SKIP_BUILD" -eq 0 ]]; then
  if [[ ! -x "$PX_BUILT" ]] || [[ -n "$(find "$REPO_ROOT/src" -type f -newer "$PX_BUILT" 2>/dev/null | head -n 1)" ]]; then
    NEED_BUILD=1
  fi
fi

if [[ "$NEED_BUILD" -eq 1 && "$SKIP_BUILD" -eq 0 ]]; then
  echo "==> Building px (cargo build --release)..."
  (cd "$REPO_ROOT" && cargo build --release)
fi

if [[ -x "$PX_BUILT" ]]; then
  mkdir -p "$BIN_DIR"
  cp -f "$PX_BUILT" "$BIN_DIR/px"
  chmod +x "$BIN_DIR/px"
  echo "==> Installed px -> $BIN_DIR/px"
  if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
    echo "    Add to your shell profile if needed: export PATH=\"$BIN_DIR:\$PATH\""
  fi
fi

echo "==> Installing Herdr GPUI mod (real files, no symlinks) -> $MOD_DEST"
mkdir -p "$(dirname "$MOD_DEST")"
rm -rf "$MOD_DEST"
cp -R "$MOD_SRC" "$MOD_DEST"

JS_COUNT=$(find "$MOD_DEST" -maxdepth 1 -name '*.js' | wc -l | tr -d ' ')
SVG_COUNT=$(find "$MOD_DEST" -maxdepth 1 -name '*.svg' | wc -l | tr -d ' ')
echo "    Copied $JS_COUNT JS module(s), $SVG_COUNT SVG icon(s), and mod.json"

if command -v herdr-app >/dev/null 2>&1; then
  echo "==> Validating mod with herdr-app check..."
  herdr-app check "$MOD_DEST" || true
else
  echo "    (herdr-app CLI not on PATH; skipped herdr-app check)"
fi

LAYOUT_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/herdr-app/layouts/main-p4-sidecar.json"
if [[ -f "$LAYOUT_FILE" ]]; then
  echo "==> Layout 'main-p4-sidecar' detected — Herdr hot-reloads the updated mod automatically!"
else
  echo ""
  echo "First-time Herdr App layout setup (one-time only): see $REPO_ROOT/herdr-mod/RECIPE.md"
fi
