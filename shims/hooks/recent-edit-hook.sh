#!/usr/bin/env bash
# Claude Code recent-change tracking hook (POSIX bash, fail-open).
# Usage: recent-edit-hook.sh [pre|post|stop]
# Records pre/post edit snapshots via `px record-edit` and stop checkpoints via `px checkpoint`.
# Always exits 0 so it can never block or break a coding agent.

# Immediately no-op if disabled via PX_DISABLE_RECENT (1 / true / yes, case-insensitive)
disable_val="$(printf '%s' "${PX_DISABLE_RECENT:-}" | tr '[:upper:]' '[:lower:]')"
disable_val="${disable_val#"${disable_val%%[![:space:]]*}"}"
disable_val="${disable_val%"${disable_val##*[![:space:]]}"}"
case "$disable_val" in
  1|true|yes) exit 0 ;;
esac

# Immediately no-op if `px` is not on PATH
if ! command -v px >/dev/null 2>&1; then
  exit 0
fi

PHASE="${1:-post}"
case "$PHASE" in
  pre|post|stop) ;;
  *) exit 0 ;;
esac

if [ "$PHASE" = "stop" ]; then
  px checkpoint --event end --state done --agent claude --json >/dev/null 2>&1 || true
  exit 0
fi

# Read stdin JSON payload once
PAYLOAD="$(cat 2>/dev/null || true)"
if [ -z "$PAYLOAD" ]; then
  exit 0
fi

# Extract tool_name (line 1) and tool_input.file_path || tool_input.path (line 2) safely
PARSED=""
if command -v python3 >/dev/null 2>&1; then
  PARSED="$(printf '%s' "$PAYLOAD" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
if not isinstance(data, dict):
    sys.exit(0)
ti = data.get("tool_input")
if not isinstance(ti, dict):
    ti = {}
fp = ti.get("file_path") or ti.get("path") or ""
tn = data.get("tool_name") or ""
if isinstance(fp, str) and fp:
    tn_s = tn if isinstance(tn, str) else ""
    print(tn_s.replace("\r", "").replace("\n", ""))
    print(fp.replace("\r", "").replace("\n", ""))
' 2>/dev/null || true)"
elif command -v jq >/dev/null 2>&1; then
  PARSED="$(printf '%s' "$PAYLOAD" | jq -r '
    if type == "object" then
      ((.tool_input // {}) | if type == "object" then (.file_path // .path // "") else "" end) as $fp |
      ((.tool_name // "") | if type == "string" then . else "" end) as $tn |
      if ($fp | type) == "string" and ($fp | length) > 0 then
        ($tn | gsub("[\r\n]"; "")),
        ($fp | gsub("[\r\n]"; ""))
      else empty end
    else empty end
  ' 2>/dev/null || true)"
elif command -v node >/dev/null 2>&1; then
  PARSED="$(printf '%s' "$PAYLOAD" | node -e '
const fs = require("fs");
try {
  const data = JSON.parse(fs.readFileSync(0, "utf8"));
  if (!data || typeof data !== "object") process.exit(0);
  const ti = (data.tool_input && typeof data.tool_input === "object") ? data.tool_input : {};
  const fp = (typeof ti.file_path === "string" && ti.file_path) ? ti.file_path
           : (typeof ti.path === "string" && ti.path) ? ti.path : "";
  const tn = (typeof data.tool_name === "string") ? data.tool_name : "";
  if (fp) {
    console.log(tn.replace(/[\r\n]/g, ""));
    console.log(fp.replace(/[\r\n]/g, ""));
  }
} catch (_) {}
' 2>/dev/null || true)"
else
  exit 0
fi

if [ -z "$PARSED" ]; then
  exit 0
fi

TOOL_NAME=""
FILE_PATH=""
{
  IFS= read -r TOOL_NAME || true
  IFS= read -r FILE_PATH || true
} <<< "$PARSED"

if [ -z "$FILE_PATH" ]; then
  exit 0
fi

if [ -z "$TOOL_NAME" ]; then
  TOOL_NAME="unknown"
fi

px record-edit --phase "$PHASE" --path "$FILE_PATH" --tool "$TOOL_NAME" --agent claude --json >/dev/null 2>&1 || true
exit 0
