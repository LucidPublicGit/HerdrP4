# Perforce PATH Shims & Claude Code Hooks (`shims/`)

Enforcement and observability glue for coding agents running inside `px`-managed Perforce workspaces.

- **PATH shims** intercept raw `p4` shell commands through `px guard --exec` so autonomous `p4 submit`, unguarded `p4 sync`, bulk `p4 reconcile`, and destructive admin ops are gated or hard-blocked before touching Helix Core.
- **Claude Code hooks** inspect `Bash` tool calls for `p4` commands (`PreToolUse`) and record fail-open pre/post file edits plus turn-end checkpoints (`PreToolUse` / `PostToolUse` / `Stop`) for Herdr's **`Last Turn`** and `px recent` views.

## File Inventory

| File | Platform / Target | Purpose |
| --- | --- | --- |
| `shims/p4` | macOS / Linux (Bash) | POSIX `PATH` shim for `p4`; auto-discovers the real `p4` outside `shims/` if `PX_P4_BIN` is unset and execs `px guard --exec -- "$@"`. |
| `shims/p4.cmd` | Windows (CMD) | Windows CMD `PATH` shim for `p4`; forwards arguments to `px guard --exec -- %*` (requires `PX_P4_BIN` to point to real `p4.exe`). |
| `shims/p4.ps1` | Windows (PowerShell 5.1 / 7) | PowerShell `PATH` shim for `p4`; auto-discovers real `p4.exe` outside `shims/` if `PX_P4_BIN` is unset and runs `px guard --exec -- @args`. |
| `shims/hooks/claude-pretooluse.json` | Claude Code (`PreToolUse`) | Hook template gating `Bash` tool invocations of `p4` / `p4.exe` via `pretooluse-guard.ps1`. |
| `shims/hooks/pretooluse-guard.ps1` | PowerShell 7 (`pwsh`) | Parses `tool_input.command` from stdin JSON, extracts every `p4` / `p4.exe` command segment, runs `px guard --json`, and exits `2` on non-zero policy decisions. |
| `shims/hooks/claude-recent-hooks.json` | Claude Code (`PreToolUse`, `PostToolUse`, `Stop`) | Fail-open hook template for `Edit\|Write\|MultiEdit` and `Stop` turn checkpoints (defaults to `recent-edit-hook.sh`; see Windows note below). |
| `shims/hooks/recent-edit-hook.sh` | macOS / Linux (Bash) | Fail-open recent-edit hook (`pre`, `post`, `stop`); calls `px record-edit` / `px checkpoint --event end --state done` and always exits `0`. |
| `shims/hooks/recent-edit-hook.ps1` | Windows (PowerShell 7) | PowerShell equivalent of `recent-edit-hook.sh` (`-Phase pre\|post\|stop`); always exits `0`. |

## PATH Shims Setup

Place the `shims/` directory **ahead** of the real `p4` binary on `PATH` inside your agent terminal/pane, and set `PX_P4_BIN` to the real `p4` executable so `px guard --exec` invokes Helix Core directly without recursing back into the shim.

> [!IMPORTANT]
> Always set `PX_P4_BIN` explicitly. `shims/p4` and `shims/p4.ps1` include a fallback scan to skip `shims/`, but `shims/p4.cmd` relies directly on `PX_P4_BIN` to avoid infinite recursion.

### Windows (PowerShell 5.1 / 7)

```powershell
# Point px to the real Perforce CLI, then prepend shims/ to PATH
$env:PX_P4_BIN = "C:\Program Files\Perforce\p4.exe"
$env:PATH      = "C:\path\to\HerdrP4\shims;$env:PATH"
```

> [!NOTE]
> Running `shims/p4.ps1` directly from `PATH` requires PowerShell to permit local scripts (for example, `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`). Under a `Restricted` execution policy, typing bare `p4` in PowerShell still resolves `shims/p4.ps1` ahead of `shims/p4.cmd` and fails—either invoke `p4.cmd` explicitly, run from CMD, or remove `shims/p4.ps1` so `shims/p4.cmd` handles `p4` (with `PX_P4_BIN` set).

### Windows (CMD)

```cmd
set "PX_P4_BIN=C:\Program Files\Perforce\p4.exe"
set "PATH=C:\path\to\HerdrP4\shims;%PATH%"
```

### macOS / Linux (Bash / Zsh)

```sh
export PX_P4_BIN="$(command -v p4)"
export PATH="/path/to/HerdrP4/shims:$PATH"
```

### Verify PATH Shims (Read-Only Safe Test)

Run from inside a registered workspace (never submits or mutates depot state):

```sh
# 1. Read tier -> allowed immediately (exit 0)
p4 info

# 2. Human-gated tier -> blocked before touching Helix Core (exit 4)
p4 submit -d "policy smoke test"
echo "exit=$?"   # expected: 4 (PowerShell: $LASTEXITCODE)

# 3. Inspect and clean up the queued approval request
px approvals --status pending
px deny <approval-id> --note "smoke test cleanup"
```

Policy guard exit codes:
- `0` — allowed (or allowed with warning, e.g., editing into `default` CL when `warn_default_cl = true`).
- `2` — hard-blocked destructive admin subcommand (`obliterate`, `admin`, `protect`, `triggers`, `typemap`).
- `4` — human approval required (`px approvals` → `px approve <id>` or `px deny <id>`).

See [`../config/policy.example.toml`](../config/policy.example.toml) to customize tiers and rules.

## Claude Code Hooks Setup & Composition

You can enable the **policy guard** (`claude-pretooluse.json`), **recent-change tracking** (`claude-recent-hooks.json`), or **both together** by merging their `hooks` entries into `~/.claude/settings.json` (global) or `<project>/.claude/settings.json` (project-scoped).

### Key Gotchas Before Copying

1. **Use absolute script paths:** The JSON templates in `shims/hooks/` reference relative paths (`shims/hooks/...`) that only resolve when the working directory is the HerdrP4 repo root. Replace them with **absolute paths** to your HerdrP4 checkout when installing into `~/.claude/settings.json` or any workspace repo. On macOS/Linux, ensure `chmod +x /abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh`.
2. **PowerShell 7 (`pwsh`) vs. POSIX runtime:**
   - `claude-pretooluse.json` runs `pwsh -NoProfile -File .../pretooluse-guard.ps1`, which requires PowerShell 7 (`pwsh`) on Windows, macOS, or Linux. On POSIX systems without `pwsh`, use the [`shims/p4`](#macos--linux-bash--zsh) `PATH` shim for `p4` policy gating instead.
   - `claude-recent-hooks.json` defaults to `recent-edit-hook.sh pre|post|stop` for POSIX shells. On Windows PowerShell, invoke `pwsh -NoProfile -File ...\recent-edit-hook.ps1 -Phase pre` (and `-Phase post` / `-Phase stop`).
3. **Fail-open recent tracking & JSON parsers:** `recent-edit-hook.sh` parses Claude Code's stdin JSON using `python3`, `jq`, or `node` (checked in that order; cleanly no-ops if none are installed or if `px` is missing). Both `recent-edit-hook.sh` and `recent-edit-hook.ps1` **always exit `0`** so they never block an agent. Set `PX_DISABLE_RECENT=1` (also accepts `true` or `yes`) to disable recent-change hooks immediately without editing `settings.json`.

### Combined Configuration Template

Merge the block below into `~/.claude/settings.json` (`%USERPROFILE%\.claude\settings.json` on Windows) or `<workspace>/.claude/settings.json`, replacing `<HERDRP4>` with the **absolute path** to your HerdrP4 checkout and picking the OS-specific command strings from the table below:

| Hook Slot | Matcher | macOS / Linux Command | Windows (PowerShell 7) Command |
| --- | --- | --- | --- |
| `PreToolUse` (Policy Guard) | `Bash` | `pwsh -NoProfile -File <HERDRP4>/shims/hooks/pretooluse-guard.ps1` *(optional; omit if no `pwsh` and use `shims/p4` on `PATH`)* | `pwsh -NoProfile -File <HERDRP4>/shims/hooks/pretooluse-guard.ps1` |
| `PreToolUse` (Recent Edit) | `Edit\|Write\|MultiEdit` | `<HERDRP4>/shims/hooks/recent-edit-hook.sh pre` | `pwsh -NoProfile -File <HERDRP4>/shims/hooks/recent-edit-hook.ps1 -Phase pre` |
| `PostToolUse` (Recent Edit) | `Edit\|Write\|MultiEdit` | `<HERDRP4>/shims/hooks/recent-edit-hook.sh post` | `pwsh -NoProfile -File <HERDRP4>/shims/hooks/recent-edit-hook.ps1 -Phase post` |
| `Stop` (Turn End) | *(all)* | `<HERDRP4>/shims/hooks/recent-edit-hook.sh stop` | `pwsh -NoProfile -File <HERDRP4>/shims/hooks/recent-edit-hook.ps1 -Phase stop` |

Example merged JSON (macOS / Linux; swap the 4 `command` lines from the table above for Windows PowerShell 7):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "pwsh -NoProfile -File /abs/path/to/HerdrP4/shims/hooks/pretooluse-guard.ps1"
          }
        ]
      },
      {
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [
          {
            "type": "command",
            "command": "/abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh pre"
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [
          {
            "type": "command",
            "command": "/abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh post"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh stop"
          }
        ]
      }
    ]
  }
}
```

### Verify Claude Code Hooks (Smoke Test)

Because `recent-edit-hook.*` always exits `0` (fail-open)—even if `px` is missing from `PATH` or no JSON parser is found—run both the hook invocation **and** a `px recent` check inside a registered workspace using an **existing file** in that workspace (replace `<existing-file>`, e.g., `Source/Player.cpp`, so `px record-edit` captures a real edit rather than a missing-file deletion record):

**macOS / Linux (Bash)**
```sh
# 1. Invoke the recent-edit hook on an existing file in your workspace (catches bad path / missing chmod +x)
printf '{"tool_name":"Edit","tool_input":{"file_path":"%s/<existing-file>"}}' "$PWD" \
  | /abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh post
echo "recent-hook exit=$?"   # expected: 0

# 2. Confirm `px` actually recorded the event (proves `px` on PATH + JSON parser worked)
px recent --window 5m --json
# (Or test `px record-edit` directly: px record-edit --phase post --path <existing-file> --json)

# 3. Optional: if using pwsh pretooluse-guard.ps1, confirm p4 submit is blocked (exit 2)
printf '{"tool_input":{"command":"p4 submit -d test"}}' \
  | pwsh -NoProfile -File /abs/path/to/HerdrP4/shims/hooks/pretooluse-guard.ps1
echo "guard-hook exit=$?"    # expected: 2 (then deny the queued test approval via `px approvals`)
```

**Windows (PowerShell 7)**
```powershell
# 1. Invoke the recent-edit hook on an existing file in your workspace
"{`"tool_name`":`"Edit`",`"tool_input`":{`"file_path`":`"$($PWD.Path.Replace('\','\\'))\\<existing-file>`"}}" |
  pwsh -NoProfile -File C:\path\to\HerdrP4\shims\hooks\recent-edit-hook.ps1 -Phase post
"recent-hook exit=$LASTEXITCODE"   # expected: 0

# 2. Confirm `px` actually recorded the event
px recent --window 5m --json

# 3. Confirm pretooluse-guard blocks p4 submit (exit 2), then clean up via `px approvals` -> `px deny <id>`
'{"tool_input":{"command":"p4 submit -d test"}}' |
  pwsh -NoProfile -File C:\path\to\HerdrP4\shims\hooks\pretooluse-guard.ps1
"guard-hook exit=$LASTEXITCODE"    # expected: 2
```

## Related Documentation

- [Daily Workflows & Approval Loop](../docs/workflows.md)
- [Troubleshooting (Shims, Hooks & Policy Exit Codes)](../docs/troubleshooting.md)
- [Policy Configuration Reference](../config/policy.example.toml)
