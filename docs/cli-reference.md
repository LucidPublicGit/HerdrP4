# CLI & Configuration Reference

Complete reference for the `px` (`p4-herdr-sidecar`) command-line interface, exit codes, environment variables, and TOML configuration files.

> **Related guides:** [Getting Started](getting-started.md) · [Workflows](workflows.md) · [System Architecture](architecture.md) · [Troubleshooting](troubleshooting.md)

**Contents:** [Global Options](#global-options) · [Exit Codes](#exit-codes-contract) · [Subcommands (22)](#subcommand-reference-22-commands) ([Workspace](#workspace--environment) · [Changelists](#changelists--workspace-status) · [Locks & Reconcile](#locks--reconcile-safety) · [Diff & Review](#diff-inspection--review-handoff) · [Policy & Approvals](#policy-guard--approvals) · [Recent & Turns](#recent--turn-tracking) · [Watcher & UI](#watcher--companion-surfaces)) · [Environment Variables](#environment-variables-reference) · [Configuration Schemas](#configuration-schemas-reference) ([`workspaces.toml`](#workspacestoml) · [`policy.toml`](#policytoml))

---

## Global Options

Global options may be placed before or after any subcommand.

| Option | Short | Env Fallback | Description |
| --- | --- | --- | --- |
| `--config <PATH>` | — | `PX_CONFIG` | Path to `workspaces.toml` configuration file. |
| `--policy <PATH>` | — | `PX_POLICY` | Path to `policy.toml` policy file. |
| `--db <PATH>` | — | `PX_DB` | Path to embedded SQLite state database (`state.db`). |
| `--workspace <KEY>` | `-w` | — | Explicit workspace `id`, `name`, or `P4CLIENT` override. |
| `--json` | — | — | Emit machine-readable JSON output to stdout. |
| `--help` | `-h` | — | Print command help. |
| `--version` | `-V` | — | Print `px` version. |

### Resolution Precedence

`px` resolves its state directory, config files, database path, and active workspace deterministically:

1. **Default state directory (`<state_dir>`):**
   1. `PX_HOME` (if set)
   2. `%LOCALAPPDATA%\p4-herdr` (Windows, when `LOCALAPPDATA` is set)
   3. `$XDG_CONFIG_HOME/p4-herdr` (when `XDG_CONFIG_HOME` is set)
   4. `$HOME/.config/p4-herdr` (when `HOME` is set)
   5. `.p4-herdr` (relative fallback)
2. **`workspaces.toml`:** `--config` → `PX_CONFIG` → `<state_dir>/workspaces.toml` → built-in defaults.
3. **`policy.toml`:** `--policy` → `PX_POLICY` → `<state_dir>/policy.toml` → built-in defaults. *(Skipped on read/tracking-only hot commands: `tree`, `file-diff`, `recent`, `checkpoint`, `record-edit`, `prompt`.)*
4. **SQLite state DB:** `--db` → `PX_DB` → `settings.db_path` in `workspaces.toml` → `<state_dir>/state.db`.
5. **Target workspace:** `-w/--workspace` (matches `id`, `name`, or `p4client`) → registered workspace whose `root_path` contains the current directory → registered workspace matching `P4CLIENT` env var → error (exit `1`).

---

## Exit Codes Contract

`px` uses stable exit codes so agent hooks, PATH shims, and shell scripts can branch without parsing human prose.

| Code | Constant | Trigger Condition | Recommended Automation Handling |
| ---: | --- | --- | --- |
| `0` | `EXIT_OK` | Command succeeded cleanly (including fail-open skips in `checkpoint`/`record-edit` and `allow`/`warn` decisions in `guard`). | Proceed normally. |
| `1` | `EXIT_ERROR` | Operational, `p4`, SQLite, I/O, or invalid-argument error; also returned by `approve`/`deny` if the ID is missing or no longer `pending`, or propagated from real `p4` under `guard --exec`. | Surface stderr to operator/agent and abort the step. |
| `2` | `EXIT_ENV_OR_POLICY_DRIFT` | `px env` detected an error (`UNREGISTERED_WORKSPACE`, `ROOT_MISMATCH`, `P4CLIENT_ENV_DRIFT`, `P4CONFIG_CLIENT_DRIFT`, `UNKNOWN_SERVER_CLIENT`, `SERVER_CLIENT_ROOT_MISMATCH`, `P4_SERVER_UNREACHABLE`); or `px guard` matched `hard_block_subcommands`. | Stop immediately. Fix workspace root / `P4CLIENT` pinning, or do not retry hard-blocked admin commands. |
| `3` | `EXIT_LOCK_OR_OVERLAP` | `px check-locks` found one or more collisions (`exclusive_lock`, `server_lock`, `local_workspace_overlap`, `remote_user_open`, `shelved_overlap`). | Do not edit the colliding file; coordinate with the owning workspace/user or inspect `--json` collisions. |
| `4` | `EXIT_APPROVAL_REQUIRED` | `px guard` queued a human-gated command (`submit`, unguarded `sync`, bulk `reconcile`/`clean`, `revert -k`, or unknown subcommand) into `policy_approvals`. | Pause the agent action and surface the 8-char approval ID so a human can run `px approve <id>` or `px deny <id>`. |

---

## Subcommand Reference (22 Commands)

### Workspace & Environment

#### `px init`
Register a Perforce workspace (or bulk import from `workspaces.toml`) into SQLite and validate its `clientRoot`.

```text
px init [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--from-config <PATH>` | — | Bulk import all `[[workspaces]]` entries from a `workspaces.toml` file. |
| `--id <ID>` | `ws-<name>` | Stable workspace identifier. |
| `--name <NAME>` | `<client>` | Human-friendly workspace name. |
| `--root <PATH>` | `cwd` / `p4 info clientRoot` | Local workspace root directory. |
| `--client <CLIENT>` | `P4CLIENT` / `.p4config` / `p4 info` | Helix Core `P4CLIENT` name. |
| `--port <PORT>` | `P4PORT` / `.p4config` / `p4 info` | Helix Core `P4PORT` server address. |
| `--user <USER>` | `P4USER` / `.p4config` / `p4 info` | Helix Core `P4USER` username. |
| `--stream <STREAM>` | `""` / `p4 info clientStream` | Stream or depot path (e.g., `//Game/main`). |
| `--role <ROLE>` | `worker` | Workspace default role: `worker`, `reviewer`, or `integration`. |
| `--skip-verify` | `false` | Skip live `p4 info` verification (useful when offline or pre-registering). |

```sh
# Register current workspace via live p4 info + .p4config discovery
px init --name agent-combat --role worker

# Bulk import workspaces from a TOML file
px init --from-config config/workspaces.example.toml
```

---

#### `px env`
Validate `cwd` against the registered `clientRoot`, detect `.p4config` / shell environment drift, optionally verify live Helix Core connectivity + P4 MCP Server compatibility, and optionally emit pinned shell exports.

```text
px env [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--cwd <PATH>` | current directory | Target directory to check instead of `cwd`. |
| `--export <SHELL>` | — | Emit pinned `P4PORT`, `P4USER`, `P4CLIENT`, and `PX_WORKSPACE_ID` statements for `bash`, `powershell` (or `pwsh`), or `cmd`. |
| `--verify-server` | `false` | Run live `p4 info` to verify server reachability, client recognition, `clientRoot` containment, and Helix 2026.1+ P4 MCP probe. |

Returns exit `0` when no `error`-severity issues exist (warnings still exit `0`), or exit `2` on drift/error.

```sh
# Verify cwd, .p4config, and live Helix server
px env --verify-server

# Pin environment in Bash / zsh
eval "$(px env --export bash)"
```

```powershell
# Pin environment in PowerShell
px env --export powershell | Invoke-Expression
```

---

### Changelists & Workspace Status

#### `px claim-cl`
Create or idempotently reuse a numbered pending changelist bound to `(workspace, task_key)` and the active Herdr session.

```text
px claim-cl [OPTIONS] --task <TASK>
```

| Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `--task <TASK>` | `-t` | *(required)* | Task key for idempotent CL lookup (e.g., `feat-dash-ability`). |
| `--description <TEXT>` | `-d` | `[px:<task>] <agent> work in <ws>` | Pending changelist description when creating a new CL. |
| `--session <ID>` | — | `HC_SESSION:HC_TERMINAL_ID` or `<ws>:<task>` | Explicit session ID recorded in SQLite. |
| `--agent <NAME>` | — | `PX_AGENT_NAME` / `CLAUDE_AGENT_NAME` / `CODEX_AGENT_NAME` / `agent` | Agent label stored on the session and audit entry. |
| `--kind <KIND>` | — | workspace role / convention | Optional CL classification: `work` or `review`. |
| `--reopen-default` | — | `false` | Move opened files from the `default` CL into the claimed numbered CL (`p4 reopen -c <cl> //<client>/...`). |

```sh
px claim-cl --task feat-dash-ability --description "Add dash ability" --reopen-default
```

---

#### `px status`
Show active CL, opened file counts by action, lock counts (`+l`), shelved CL count, active overlaps, and pending policy approval gates.

```text
px status [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--all` | `false` | Show status across all registered workspaces instead of only the active workspace. |
| `--cached` | `false` | Skip live Helix Core polling and read from local SQLite cache only. |

```sh
px status --all
px status --cached --json
```

---

#### `px revert-unchanged`
Run `p4 revert -a` to clean up opened files with identical content. Defaults to safe dry-run (`-n`) unless `--apply` is passed.

```text
px revert-unchanged [OPTIONS]
```

| Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `--cl <CL>` | `-c` | all opened files | Scope revert to a specific pending changelist number. |
| `--apply` | — | `false` | Execute `p4 revert -a` instead of previewing with `-n`. |

```sh
# Preview unchanged files in CL 101
px revert-unchanged -c 101

# Apply revert of unchanged files
px revert-unchanged -c 101 --apply
```

---

### Locks & Reconcile Safety

#### `px check-locks`
Pre-edit collision check combining server-wide `p4 opened -a`, `p4 fstat -Op` lock/`+l` flags, local SQLite cross-workspace cache, and (by default) shelved CLs on other registered workspaces. Exits `0` if clean or `3` if any collision is detected.

```text
px check-locks [OPTIONS] [PATHS]...
```

| Argument / Flag | Default | Description |
| --- | --- | --- |
| `[PATHS]...` | `//<client>/...` | Depot or local file paths to inspect before editing. |
| `--check-shelved` | `true` | Also inspect shelved CLs on other registered workspaces for `shelved_overlap` collisions *(always enabled by default; non-negatable boolean switch in current CLI)*. |

```sh
px check-locks //depot/Game/Source/Weapons/Weapon.cpp //depot/Game/Content/Maps/Arena.umap
```

---

#### `px reconcile-preview`
Run a strictly read-only `p4 reconcile -n` preview while filtering out generated build artifacts, caches, and IDE files using `settings.ignore_patterns`.

```text
px reconcile-preview [OPTIONS] [PATHS]...
```

| Argument / Flag | Default | Description |
| --- | --- | --- |
| `[PATHS]...` | `...` | Optional depot or local subtrees to preview. |
| `--show-ignored` | `false` | Include filtered/ignored files and their matched glob pattern in human output. |
| `--ignore <GLOB>` | — | Additional glob pattern(s) to ignore for this invocation (repeatable). |

```sh
px reconcile-preview --show-ignored --ignore "**/*.generated.h"
```

---

### Diff, Inspection & Review Handoff

#### `px diff`
Emit unified diffs (`p4 describe -du` / `p4 diff -du`) or launch an external diff/review tool.

```text
px diff [OPTIONS] [PATHS]...
```

| Argument / Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `[PATHS]...` | — | `//<client>/...` | Optional specific file paths to diff (`p4 diff -du`). |
| `--cl <CL>` | `-c` | — | Pending or shelved CL number to describe (`p4 describe -du`). |
| `--shelved` | — | `false` | Show diff of shelved files (`p4 describe -S -du`). |
| `--tool <TOOL>` | — | `settings.diff_tool` (`auto`) | Tool mode: `auto`, `cli`, `p4v`, `p4merge`, `vscode` (or `code`), `review` (delegates to `px review`), or a custom executable name. |

```sh
px diff --cl 101
px diff --cl 101 --shelved --tool p4v
```

---

#### `px review`
Launch a user-configured external review command for a pending, shelved, or submitted changelist without mutating Perforce state. Templates are tokenized directly into `argv` without shell interpolation.

```text
px review [OPTIONS]
```

| Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `--cl <CL>` | `-c` | workspace active CL or `default` | Target changelist number. |
| `--shelved` | — | auto-detected from CL metadata | Prefer shelved diff when materializing `{diff_file}` and set `{shelved}` to `1`. |
| `--cmd <TEMPLATE>` | — | `PX_REVIEW_CMD` / `settings.review_command` | Override the configured review command template for this run. |
| `--dry-run` | — | `false` | Print the expanded command preview and review URL without executing. |
| `--detach` | — | `false` | Spawn the external command detached in the background. |

**Supported placeholders in `review_command` / `--cmd`:**

| Placeholder | Value |
| --- | --- |
| `{cl}` | Changelist number or `"default"` |
| `{client}` | Workspace `P4CLIENT` |
| `{port}` | Workspace `P4PORT` |
| `{user}` | Workspace `P4USER` |
| `{root}` | Local workspace `root_path` |
| `{workspace}` | Workspace `id` |
| `{shelved}` | `"1"` if shelved, otherwise `"0"` |
| `{diff_file}` | Path to a materialized temporary unified diff file (`px-review-<ws>-<cl>.diff`); only created when `{diff_file}` appears in the template |

*(Note: `review_url_template` / `PX_REVIEW_URL` expands `{cl}`, `{client}`, `{port}`, `{user}`, `{workspace}`, and `{shelved}` and only emits `http://` or `https://` URLs.)*

```sh
px review --cl 101 --shelved --dry-run
px review --cl 101 --detach
```

---

#### `px tree`
Emit the structured multi-workspace → pending CL → opened file hierarchy (strictly read-only toward Perforce). Used by the Herdr GPUI sidecar mod.

```text
px tree [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--cached` | `false` | Skip live Helix Core refresh and read from local SQLite cache only. |

Pass global `-w/--workspace <KEY>` to scope polling and output to a single registered workspace.

```sh
px tree --json
px tree --workspace agent-combat --cached
```

---

#### `px file-diff`
Return a structured unified diff (with line counts, lock metadata, and binary notes) for a single file in any registered workspace (read-only toward Perforce).

```text
px file-diff [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--depot <DEPOT>` | — | Depot path of the file (e.g., `//depot/Game/Source/Player/PlayerCharacter.h`). |
| `--rel-path <PATH>` | — | Workspace-relative path (supports both opened and unopened local files). |
| `--since-turn <TURN_ID>` | — | Diff against the baseline captured for a specific tracked agent turn ID (`Δ Turn #N`). |
| `--from-turn <TURN_ID>` | — | Start of a multi-turn range diff (inclusive; baseline taken at the start of this turn). |
| `--to-turn <TURN_ID>` | — | End of a multi-turn range diff (inclusive; defaults to working copy when omitted). |
| `--since-ms <EPOCH_MS>` | — | Diff against the baseline captured at or before a specific Unix epoch millisecond timestamp. |
| `--since-marker` | `false` | Diff against the workspace's active persistent tracking marker (`px checkpoint --event mark`). |
| `--shelved <CL>` | — | Inspect shelved diff from a specific changelist (`p4 describe -S -du <cl>`). |
| `--limit <LINES>` | `1500` | Maximum number of diff lines to emit (`0` disables truncation). |

```sh
# Full P4 Have diff for an opened file
px file-diff -w ws-agent-combat --depot //depot/Game/Source/Player/PlayerCharacter.h --json

# Isolated single-turn delta diff
px file-diff -w ws-agent-combat --rel-path Game/Source/Player/PlayerCharacter.h --since-turn 12

# Cumulative multi-turn range diff (Turn #10 start -> Turn #12 end; omit --to-turn for working copy)
px file-diff -w ws-agent-combat --rel-path Game/Source/Player/PlayerCharacter.h --from-turn 10 --to-turn 12

# Cumulative diff against active Start/Clear tracking marker
px file-diff -w ws-agent-combat --rel-path Game/Source/Player/PlayerCharacter.h --since-marker
```

*(Flag rules: `--since-turn` cannot be combined with `--from-turn` / `--to-turn`; `--to-turn` requires `--from-turn`; `--since-marker` and `--shelved` cannot be combined with other basis flags.)*

---

#### `px shelve-handoff`
Shelve a worker CL (`p4 shelve`) without reverting or modifying active worker edits, and print (or execute) unshelve instructions into a designated reviewer workspace.

```text
px shelve-handoff [OPTIONS]
```

| Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `--cl <CL>` | `-c` | workspace active CL | Worker changelist number to shelve. |
| `--reviewer <KEY>` | — | first registered workspace with `role="reviewer"` | Designated reviewer workspace `id`, `name`, or `P4CLIENT`. |
| `--replace` | — | `true` | Pass `-r` to `p4 shelve` to replace already-shelved files *(always enabled by default; non-negatable boolean switch in current CLI)*. |
| `--execute` | — | `false` | Immediately claim a `review` CL in the reviewer workspace and run `p4 unshelve -s <cl> -c <review_cl>`. |

```sh
# Shelve CL 101 and print reviewer commands
px shelve-handoff --cl 101 --reviewer ws-review-lead

# Shelve CL 101 and immediately unshelve into the reviewer workspace
px shelve-handoff --cl 101 --reviewer ws-review-lead --execute
```

---

### Policy Guard & Approvals

#### `px guard`
Policy gatekeeper invoked by PATH shims (`shims/`) and agent hooks (`PreToolUse`). Evaluates raw `p4` arguments against `policy.toml`, records a hash-chained `audit_events` row, and optionally executes the real `p4` binary.

```text
px guard [OPTIONS] -- <P4_ARGS>...
```

| Argument / Flag | Default | Description |
| --- | --- | --- |
| `<P4_ARGS>...` | *(required)* | Raw `p4` arguments to classify and guard. Use `--` before `p4` flags. |
| `--exec` | `false` | Execute the real `p4` binary (`PX_P4_BIN` or `p4`) pinned to the resolved workspace if policy allows. |
| `--actor <NAME>` | `PX_AGENT_NAME` / `CLAUDE_AGENT_NAME` / `CODEX_AGENT_NAME` / `agent` | Actor label stored in `audit_events` and `policy_approvals`. |

Exit codes: `0` (allowed or warned; or real `p4` exit code with `--exec`), `2` (hard-blocked admin subcommand), `4` (queued for human approval).

```sh
# Dry-check an agent's p4 submit attempt (exits 4 and queues an approval ID)
px guard --actor codex -- submit -c 102

# Shim execution mode (runs real p4 if allowed)
px guard --exec -- edit -c 101 Game/Source/Player/PlayerCharacter.h
```

---

#### `px approvals`
List pending or historical human-in-the-loop approval requests stored in `policy_approvals`.

```text
px approvals [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--status <STATUS>` | all statuses | Filter by status: `pending`, `approved`, `denied`, or `consumed`. |

```sh
px approvals --status pending
```

---

#### `px approve`
Approve a pending human-gated command request by its 8-character hex ID. The approval is one-shot and consumed on the next matching `px guard` invocation.

```text
px approve [OPTIONS] <ID>
```

| Argument / Flag | Default | Description |
| --- | --- | --- |
| `<ID>` | *(required)* | Approval request ID (8-char hex). |
| `--note <TEXT>` | — | Optional human decision note stored in SQLite. |

```sh
px approve a1b2c3d4 --note "Reviewed shelved diff in CL 102"
```

---

#### `px deny`
Deny a pending human-gated command request by its 8-character hex ID.

```text
px deny [OPTIONS] <ID>
```

| Argument / Flag | Default | Description |
| --- | --- | --- |
| `<ID>` | *(required)* | Approval request ID (8-char hex). |
| `--note <TEXT>` | — | Optional human decision note stored in SQLite. |

```sh
px deny a1b2c3d4 --note "Shelve for review first; do not submit directly"
```

---

### Recent & Turn Tracking

#### `px checkpoint`
Record an agent turn boundary (`start`, `end`, `tick`) or manage a persistent user tracking marker (`mark`, `clear-mark`) in SQLite for turn-scoped and marker-scoped diff tracking. Fails open (exits `0` with `recorded: false`) when recent tracking is disabled or outside a registered workspace.

```text
px checkpoint [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--terminal <ID>` | `HC_TERMINAL_ID` or `"default"` | Herdr terminal ID. |
| `--event <EVENT>` | `tick` | Lifecycle event: `start`, `end`, `tick`, `mark` (start/reset tracking marker), or `clear-mark`. |
| `--turn <NUM>` | `0` | Raw agent turn counter. |
| `--state <STATE>` | `"working"` (`start`), `"done"` (`end`) | Turn state label (e.g., `working`, `blocked`, `done`). |
| `--agent <NAME>` | `PX_AGENT_NAME` / `CLAUDE_AGENT_NAME` / `CODEX_AGENT_NAME` / `agent` | Agent name metadata. |
| `--cwd <PATH>` | current directory | Working directory used to resolve the registered workspace. |
| `--label <TEXT>` | — | Optional short label attached to a tracking marker (`--event mark`). |
| `--all-workspaces` | `false` | Apply `--event mark` or `--event clear-mark` across all registered workspaces. |

```sh
px checkpoint --event start --turn 1 --terminal t1 --agent claude-code
px checkpoint --event end --turn 1 --state done --terminal t1 --agent claude-code
px checkpoint --event mark --label "sprint-review"
px checkpoint --event clear-mark
```

---

#### `px record-edit`
Record a pre-edit or post-edit file snapshot into `file_revisions` / `content_blobs`. Designed for fail-open agent tool hooks (Claude Code `PreToolUse`/`PostToolUse` and Pi `p4-herdr.ts`); exits `0` when disabled, ignored, or outside a registered workspace.

```text
px record-edit [OPTIONS] --phase <PHASE> --path <PATH>
```

| Flag | Default | Description |
| --- | --- | --- |
| `--phase <PHASE>` | *(required)* | Edit hook phase: `pre` or `post`. |
| `--path <PATH>` | *(required)* | Local file path being edited (absolute or workspace-relative). |
| `--terminal <ID>` | `HC_TERMINAL_ID` | Herdr terminal ID. |
| `--agent <NAME>` | — | Agent name metadata. |
| `--tool <NAME>` | — | Tool name metadata (e.g., `Edit`, `Write`). |

```sh
px record-edit --phase pre --path Game/Source/Player/PlayerCharacter.h --tool Edit
```

---

#### `px recent`
List recently changed files scoped to an agent turn or rolling time window, with optional changelist filtering and inline pre-computed unified diffs.

```text
px recent [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--terminal <ID>` | all terminals | Filter by Herdr terminal ID. |
| `--window <MODE>` | `last-turn` | Window mode: `last-turn`, `live`, `marker`, `5m`, `15m`, `1h`, or `all`. |
| `--turn-id <ID>` | — | Inspect a specific logical turn ID from `agent_turns`. |
| `--from-turn <ID>` | — | Start of a multi-turn range (inclusive; baseline taken at the start of this turn). |
| `--to-turn <ID>` | — | End of a multi-turn range (inclusive; defaults to the latest turn / working copy when omitted). |
| `--cl <CL>` | all CLs | Filter turns and files to a specific Perforce changelist number, `"default"`, or `"unopened"`. |
| `--include-diffs` | `false` | Embed pre-computed unified diffs inline per file (up to 6,000 total lines across the response). |
| `--diff-limit <LINES>` | `1500` | Maximum lines per inline diff when `--include-diffs` is enabled. |

```sh
# Files changed in the latest agent turn
px recent --window last-turn

# CL-scoped turn files with inline diffs for a specific workspace
px recent -w ws-agent-combat --cl 101 --window last-turn --include-diffs --json

# Net cumulative changes across a multi-turn range (omit --to-turn to compare through latest)
px recent -w ws-agent-combat --from-turn 10 --to-turn 12 --include-diffs

# Cumulative changes since your active Start/Clear tracking marker
px recent -w ws-agent-combat --window marker --include-diffs
```

*(Flag rules: `--turn-id` cannot be combined with `--from-turn` / `--to-turn`, and `--to-turn` requires `--from-turn`.)*

---

### Watcher & Companion Surfaces

#### `px watch`
Run a throttled background poller across all registered workspaces, recompute local cross-workspace overlaps, probe `hc ls --json`, stream `hc events --json` for automatic turn tracking, and run periodic storage maintenance.

```text
px watch [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--once` | `false` | Run a single poll cycle and exit (does not spawn the `hc events` background listener). |
| `--interval <SECS>` | `settings.poll_interval_secs` (`15`) | Poll interval in seconds; clamped to a minimum of `5` seconds to protect Helix Core. |
| `--snapshot-out <PATH>` | — | Write a JSON `DashboardSnapshot` file after each cycle. |
| `--no-track-turns` | `false` | Disable the background `hc events --json` turn-tracking listener. |

```sh
# Foreground watcher polling every 15s with automatic turn tracking
px watch --interval 15

# Single poll pass emitting JSON
px watch --once --json
```

---

#### `px prompt`
Emit a compact single-line terminal prompt status segment (e.g., `[p4:dev_game_agent_combat CL#101 2f L1 !OVL:1 GATE:1]`). Reads from local SQLite cache by default for instant shell rendering.

```text
px prompt [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--live` | `false` | Refresh the active workspace from Helix Core before formatting the prompt segment. |

```sh
px prompt
px prompt --live --json
```

---

#### `px snapshot-html`
Render a self-contained, interactive Master-Detail HTML Companion Workbench from SQLite and Perforce diff data.

```text
px snapshot-html [OPTIONS] --out <PATH>
```

| Flag | Short | Default | Description |
| --- | --- | --- | --- |
| `--out <PATH>` | `-o` | *(required)* | Output HTML file path. |
| `--diff-cl <CL>` | — | first file with diff | Optional CL number to pre-select in the Diff Stage on initial load. |
| `--refresh` | — | `false` | Refresh all registered workspaces from Helix Core before rendering. |

```sh
px snapshot-html --refresh --diff-cl 101 -o dashboard.html
```

---

## Environment Variables Reference

### Core `px` Configuration & Overrides

| Variable | Read By | Default / Fallback | Purpose |
| --- | --- | --- | --- |
| `PX_HOME` | `src/config.rs` | OS config dir (`%LOCALAPPDATA%\p4-herdr` / `$XDG_CONFIG_HOME/p4-herdr` / `~/.config/p4-herdr`) | Overrides the default state directory for `workspaces.toml`, `policy.toml`, and `state.db`. |
| `PX_CONFIG` | `src/config.rs` | `<state_dir>/workspaces.toml` | Path to `workspaces.toml` (overridden by `--config`). |
| `PX_POLICY` | `src/config.rs` | `<state_dir>/policy.toml` | Path to `policy.toml` (overridden by `--policy`). |
| `PX_DB` | `src/config.rs` | `settings.db_path` → `<state_dir>/state.db` | Path to SQLite state DB (overridden by `--db`). |
| `PX_P4_BIN` | `src/p4/mod.rs`, `shims/*`, `pi-extension/p4-herdr.ts` | `p4` | Absolute path to the real Helix Core `p4` binary. Required when `shims/` is ahead of real `p4` on `PATH` so `px guard --exec` does not recurse. |
| `PX_HC_BIN` | `src/watcher/mod.rs` | `hc` | Path to the Herdr CLI binary used for `hc ls --json` and `hc events --json`. |
| `PX_REVIEW_CMD` | `src/config.rs` | `settings.review_command` | External review command template for `px review` (overrides `workspaces.toml`; overridden by `--cmd`). |
| `PX_REVIEW_URL` | `src/config.rs` | `settings.review_url_template` | External review URL template (`http://` / `https://`) for `px review`, `px shelve-handoff`, and `px snapshot-html`. |
| `PX_DISABLE_RECENT` | `src/config.rs`, `shims/hooks/*`, `pi-extension/p4-herdr.ts` | unset (`false`) | Set to `1`, `true`, or `yes` (case-insensitive) to disable all recent/turn tracking and turn hooks cleanly. |
| `PX_AGENT_NAME` | `src/config.rs` | `CLAUDE_AGENT_NAME` → `CODEX_AGENT_NAME` → `"agent"` | Agent identity recorded in `sessions`, `agent_turns`, `policy_approvals`, and `audit_events`. |
| `PX_WORKSPACE_ID` | *(emitted by `px env --export`)* | — | Emitted alongside pinned `P4*` variables by `px env --export` for downstream shell prompts/scripts. |

### Herdr & Coding Agent Context

| Variable | Read By | Purpose |
| --- | --- | --- |
| `HC_TERMINAL_ID` | `src/config.rs` | Herdr pane terminal identifier; default `--terminal` for `checkpoint`/`record-edit` and part of `herdr_ref` (`<session>:<terminal>`). |
| `HC_TERMINAL_SOCKET` | `src/config.rs` | Herdr terminal socket path reported in `px env --json`. |
| `HC_SESSION` | `src/config.rs` | Herdr session name combined with `HC_TERMINAL_ID` into `herdr_ref` for CL/session binding. |
| `CLAUDE_AGENT_NAME` | `src/config.rs` | Secondary fallback for agent name when `PX_AGENT_NAME` is unset. |
| `CODEX_AGENT_NAME` | `src/config.rs` | Tertiary fallback for agent name when `PX_AGENT_NAME` and `CLAUDE_AGENT_NAME` are unset. |

### Perforce Standard Variables

| Variable | Read By | Purpose |
| --- | --- | --- |
| `P4PORT` | `src/cli/init_env.rs` | Default server address during `px init`; checked for drift by `px env`. |
| `P4USER` | `src/cli/init_env.rs` | Default Perforce user during `px init`; reported by `px env`. |
| `P4CLIENT` | `src/cli/init_env.rs`, `src/cli/mod.rs` | Default client during `px init`; checked for drift by `px env`; fallback workspace selector when `cwd` is outside all registered roots. |
| `P4CONFIG` | `src/config.rs` | Custom filename searched upward from workspace root (defaults to `.p4config`). |

> **Automatic `.p4config` forwarding:** Even when `P4CONFIG` is unset in the shell or registry, `SystemP4Runner` (`src/p4/mod.rs`) reads the workspace's `.p4config` and forwards `P4TICKETS`, `P4TRUST`, `P4CHARSET`, `P4IGNORE`, and `P4ENVIRO` to every `p4` subprocess it spawns.

### Platform & Demo Helper Variables

| Variable | Read By | Default | Purpose |
| --- | --- | --- | --- |
| `LOCALAPPDATA` | `src/config.rs` | — | Windows base directory for default state dir (`%LOCALAPPDATA%\p4-herdr`). |
| `XDG_CONFIG_HOME` | `src/config.rs` | — | POSIX XDG base directory (`$XDG_CONFIG_HOME/p4-herdr`). |
| `HOME` | `src/config.rs` | — | POSIX fallback base directory (`$HOME/.config/p4-herdr`). |
| `PX_P4D_BIN` | `demo/setup_demo.*` | `.tools/perforce/p4d(.exe)` | Path to local `p4d` binary used by the ephemeral local demo scripts. |
| `PX_BIN` | `demo/setup_demo.*` | `target/release/px(.exe)` | Path to `px` binary used by demo scripts. |
| `PX_DEMO_PORT` | `demo/setup_demo.*` | `127.0.0.1:16667` | Localhost Helix Core port for the demo server. |
| `PX_DEMO_PASS` | `demo/setup_demo.*` | `LocalDemo#2026!` | Ephemeral localhost-only password for demo users. |

---

## Configuration Schemas Reference

### `workspaces.toml`

Reference template: [`config/workspaces.example.toml`](../config/workspaces.example.toml).

#### `[settings]`

| Key | Type | Default | Env Override | Description |
| --- | --- | --- | --- | --- |
| `db_path` | `string` (optional) | `None` (`<state_dir>/state.db`) | `PX_DB` (or `--db`) | Override path to SQLite state database. |
| `diff_tool` | `string` | `"auto"` | — | Default launcher for `px diff`: `auto`, `cli`, `p4v`, `p4merge`, `vscode`, `review`, or custom executable. |
| `review_command` | `string` (optional) | `None` | `PX_REVIEW_CMD` (or `--cmd`) | External review command template for `px review` (tokenized without a shell; supports `{cl}`, `{client}`, `{port}`, `{user}`, `{root}`, `{workspace}`, `{shelved}`, `{diff_file}`). |
| `review_url_template` | `string` (optional) | `None` | `PX_REVIEW_URL` | External `http://` / `https://` review URL template for `px review`, `px shelve-handoff`, and `px snapshot-html`. |
| `poll_interval_secs` | `integer` (`u64`) | `15` | — | Default poll cadence for `px watch` (clamped to `>= 5` seconds at runtime). |
| `cache_ttl_secs` | `integer` (`u64`) | `10` | — | Configured cache freshness target (seconds) for read queries; cached commands (`--cached`, `px prompt`) serve directly from SQLite. |
| `p4_mcp_enabled` | `boolean` | `false` | — | Enables Helix Core 2026.1+ P4 MCP Server hybrid mode recommendation in `px env --verify-server`. |
| `p4_mcp_server_cmd` | `string` | `"p4-mcp-server"` | — | Executable probed with `--version` when checking P4 MCP Server availability. |
| `ignore_patterns` | `string[]` | 13 built-in globs *(see below)* | — | Glob patterns excluded from `px reconcile-preview` and recent-change file snapshotting. |
| `recent_tracking_enabled` | `boolean` | `true` | `PX_DISABLE_RECENT=1` | Enables/disables turn-scoped recent-change tracking across `watch`, `tree`, `checkpoint`, and `record-edit`. |
| `recent_retention_hours` | `integer` (`u64`) | `168` (7 days) | — | Age TTL (hours) for completed `agent_turns`, `file_revisions`, and `depot_rev_blobs`. |
| `recent_max_storage_mb` | `integer` (`u64`) | `32` | — | Hard local SQLite storage budget (MiB) covering `content_blobs` + cached `turn_file_changes.diff_lines_json`. |

**Built-in default `ignore_patterns` (`src/config.rs`):**
`**/Intermediate/**`, `**/Binaries/**`, `**/Saved/**`, `**/DerivedDataCache/**`, `**/target/**`, `**/node_modules/**`, `**/.vs/**`, `**/*.obj`, `**/*.pdb`, `**/*.pch`, `**/*.tmp`, `**/*.log`, `**/.DS_Store`.

#### `[[workspaces]]`

| Key | Type | Required | Default | Description |
| --- | --- | --- | --- | --- |
| `id` | `string` | Yes | — | Unique workspace identifier (e.g., `"ws-agent-combat"`). |
| `name` | `string` | Yes | — | Unique human-readable workspace label (e.g., `"agent-combat"`). |
| `root_path` | `string` | Yes | — | Local filesystem root matching the Perforce client `Root`. |
| `p4client` | `string` | Yes | — | Unique Helix Core `P4CLIENT` name. |
| `p4port` | `string` | Yes | — | Helix Core `P4PORT` server address. |
| `p4user` | `string` | Yes | — | Helix Core `P4USER` username. |
| `stream_or_depot` | `string` | No | `""` | Stream or depot root (e.g., `"//Game/main"`). |
| `role` | `string` | No | `"worker"` | Workspace default role: `"worker"`, `"reviewer"`, or `"integration"`. Reviewer workspaces are excluded from work-vs-work overlap alerts. |

---

### `policy.toml`

Reference template: [`config/policy.example.toml`](../config/policy.example.toml).

#### `[policy]`

| Key | Type | Default (`src/config.rs`) | Description |
| --- | --- | --- | --- |
| `block_submit` | `boolean` | `true` | Require human approval (exit `4`) for `p4 submit`. *(Note: `px guard` currently enforces a safety floor that gates all `human_gated`-tier commands even if set to `false`.)* |
| `gate_sync` | `boolean` | `true` | Require human approval (exit `4`) for unguarded `p4 sync` (`p4 sync -n` remains allowed as `dry_run`). *(Same `human_gated` safety floor applies.)* |
| `gate_bulk_reconcile` | `boolean` | `true` | Require human approval (exit `4`) for `p4 reconcile` / `p4 clean` without `-n` when targeting `...` or omitted paths. *(Same `human_gated` safety floor applies.)* |
| `hard_block_subcommands` | `string[]` | `["obliterate", "admin", "protect", "triggers", "typemap"]` | Subcommands unconditionally blocked (exit `2`) with no approval bypass. |
| `require_client_pinning` | `boolean` | `true` | Policy flag indicating client pinning enforcement (`px` always pins `-p`/`-u`/`-c` on managed `p4` invocations; `px env` flags drift). |
| `warn_default_cl` | `boolean` | `true` | Emit a `warn` decision (exit `0`) when `p4 edit`, `p4 add`, or `p4 delete` is called without `-c <CL>`. |

#### Built-in `p4` Subcommand Tier Classification (`src/p4/mod.rs`)

| Tier | `p4` Subcommands | Default `px guard` Outcome |
| --- | --- | --- |
| `read` | `info`, `status`, `opened`, `fstat`, `changes`, `describe`, `diff`, `diff2`, `print`, `where`, `have`, `files`, `dirs`, `clients`, `workspaces`, `streams`, `filelog`, `annotate`, `set`, `help`, `version`, `login` | `allow` (exit `0`) |
| `dry_run` | `reconcile -n`, `clean -n`, `sync -n`, `revert -n` | `allow` (exit `0`) |
| `write` | `edit`, `add`, `delete`, `move`, `rename`, `reopen`, `change`, `shelve`, `unshelve`, `lock`, `unlock`, `resolve`, `integrate`, `copy`, `merge`, `revert` (without `-k`), narrow-path `reconcile`/`clean` | `allow` (exit `0`), or `warn` (exit `0`) if `edit`/`add`/`delete` lacks `-c` |
| `human_gated` | `submit`, `sync` (without `-n`), broad-wildcard `reconcile`/`clean` (without `-n`), `revert -k`, any unrecognized subcommand | `pending_approval` (exit `4`) unless a matching one-shot approval exists |
| *(hard-blocked)* | Any subcommand in `policy.hard_block_subcommands` | `block` (exit `2`) |
