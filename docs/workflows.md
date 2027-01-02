# Multi-Agent Perforce Workflows (`px`)

Task-oriented playbooks for running parallel coding agents safely across Helix Core workspaces while keeping human code review focused and low-friction.

- [1. Parallel Multi-Agent Workspace Setup](#1-parallel-multi-agent-workspace-setup)
- [2. Cognitive-Load-Aware Turn & CL Review](#2-cognitive-load-aware-turn--cl-review)
- [3. Non-Destructive Shelve Handoff & External Review Launch](#3-non-destructive-shelve-handoff--external-review-launch)
- [4. Human-in-the-Loop Policy Approval Triage](#4-human-in-the-loop-policy-approval-triage)
- [5. Pairing Alongside `wkruan/herdr-app-perforce` & Hot-Reloading Mod Updates](#5-pairing-alongside-wkruanherdr-app-perforce--hot-reloading-mod-updates)

---

## 1. Parallel Multi-Agent Workspace Setup

Give every concurrent coding agent its own Perforce client workspace and dedicated numbered changelist so agents never overwrite each other's files or pollute `default`.

### Step 1: Pin `.p4config` in Each Client Root

Place a `.p4config` file at the root of each client folder so `p4` and `px` always resolve the right client and server—even across multiple Herdr terminal panes:

```ini
P4PORT=ssl:perforce.studio.local:1666
P4USER=alex
P4CLIENT=dev_game_agent_combat
```

*(If your environment uses custom ticket or trust paths, include `P4TICKETS` / `P4TRUST`; `px` automatically forwards `P4TICKETS`, `P4TRUST`, `P4CHARSET`, `P4IGNORE`, and `P4ENVIRO` from the workspace `.p4config`.)*

### Step 2: Register Worker and Reviewer Workspaces

Use `--role worker` for agent workspaces and `--role reviewer` for clean review/unshelve workspaces. Workspaces with `role = "reviewer"` (and CLs with `--kind review`) are automatically excluded from work-vs-work overlap alerts.

```sh
cd /workspaces/agent-combat
px init --name agent-combat --role worker

cd /workspaces/agent-weapons
px init --name agent-weapons --role worker

cd /workspaces/review-lead
px init --name review-lead --role reviewer
```

Verify pinning in any pane (and optionally export shell variables for tools that do not read `.p4config`):

```sh
px env --verify-server
eval "$(px env --export bash)"            # macOS / Linux
# PowerShell: px env --export powershell | Invoke-Expression
```

### Step 3: Claim an Idempotent Numbered CL per Task

Before editing, claim a numbered pending CL keyed to the agent's task:

```sh
px claim-cl --task feat-dash --description "Add dash ability to PlayerCharacter"
```

- Re-running `px claim-cl --task feat-dash` in the same workspace reuses the same pending CL instead of creating duplicates.
- Pass `--reopen-default` if files were accidentally opened in `default` and need to move into the claimed CL.
- Pass `--kind review` when creating a review CL inside a peer workspace (`--kind work` is the default for `worker` workspaces).

### Step 4: Check `+l` Locks & Cross-Workspace Overlaps Before Editing

Before opening shared headers, configs, or binary (`+l`) assets, run `px check-locks`:

```sh
px check-locks //depot/Game/Source/Weapons/Weapon.cpp //depot/Game/Content/Maps/Arena.umap
```

| Exit Code | Meaning | Action |
| ---: | --- | --- |
| `0` | Clean — no server locks, `+l` locks, local overlaps, or shelved overlaps | Safe to run `p4 edit -c <CL> <file>` |
| `3` | Collision detected (`exclusive_lock`, `server_lock`, `local_workspace_overlap`, `remote_user_open`, or `shelved_overlap`) | Pause and coordinate with the owning workspace/agent before editing |

> [!TIP]
> If you use Pi or Claude Code, install [`pi-extension/p4-herdr.ts`](../pi-extension/README.md) or [`shims/`](../shims/README.md) so lock checks, auto-checkouts, and policy guards happen automatically on every tool call.

---

## 2. Cognitive-Load-Aware Turn & CL Review

Reviewing a 25-file, 6-turn agent CL in one monolithic diff causes review fatigue and missed regressions. Instead, review **one turn at a time** in the Herdr **P4 Sidecar** panel (or `px recent`), verify high-risk files first, and check off files as you go.

### Step 1: Isolate What Just Changed (`Turns` & Rolling Windows)

Use the mode strip at the top of the **P4 Sidecar** panel:

- **`All CLs`** — Full multi-workspace `Workspace -> Pending CL -> File` tree. Files touched in the latest turn carry a `T#<N>` + clock badge.
- **`Turns`** (toggle with `t`) — Isolates the files modified in the active agent's latest turn, any historical turn, or a cumulative multi-turn range (`Turns #A–#B`).
- **`Track` / `Tracked`** (`m` to start/view, `M` to clear) — Pins a persistent SQLite workspace baseline right now (`px checkpoint --event mark`) and accumulates every subsequent edit and turn until you explicitly click **Reset** or **Clear** (survives mode switches, `Esc`, and restarts).
- **`5m` | `15m` | `1h`** — Rolling time windows when you want a burst of recent edits across turns.

From the CLI, run the equivalent queries anytime:

```sh
px checkpoint --event mark --label "sprint-review"
px recent --window marker --include-diffs
px file-diff --rel-path Source/Player/PlayerCharacter.h --since-marker
px checkpoint --event clear-mark

px recent --window last-turn
px recent --workspace agent-combat --cl 101 --window last-turn --include-diffs
px recent --workspace agent-combat --from-turn 10 --to-turn 30 --include-diffs
px file-diff --rel-path Source/Player/PlayerCharacter.h --since-turn 42
px file-diff --rel-path Source/Player/PlayerCharacter.h --from-turn 10 --to-turn 30
```

### Step 2: Narrow Scope Before Reading Diffs (`W`, `L`, Right-Click Drill-Down)

When multiple agents or CLs are active simultaneously, narrow your view before inspecting code:

- Press **`W`** to cycle workspace scope (`Auto` → `All WS` → active workspace → `Auto`), or click a workspace pill in the scope strip.
- Press **`L`** to open the **CL Scope Picker** and filter turns to a specific `CL #<N>`, `default`, or `unopened` local files.
- **Drill down directly from `All CLs`:** Right-click any changelist row and choose **"Inspect turns for CL #…"** (or right-click a workspace row and choose **"Inspect turns for workspace `<name>`"**) to jump straight into `Turns` mode pre-scoped to that CL or workspace.
- When edits in a turn span multiple changelists, the sidecar automatically displays **CL-grouped turn file lists** with per-CL `+added / -deleted` totals; click any CL group header to filter to that CL.
- Press **`g`** to open the **Agent Picker** to pin a specific live Herdr terminal or return to **`Auto-latch active terminal`**.

### Step 3: Browse the Turn Timeline, Compare Multi-Turn Ranges & Verify Diff Basis

- Press **`T`** (or click the bordered turn combobox) in **Turns** mode to expand the inline **Turn Timeline** directly above the file list. Each turn row previews its top touched filenames, `+added / −deleted` diffstat pips, CL, timestamp, and reviewed progress (`✓`), and stays open while you click through turns to compare them. Toggle **`Hide 0f`** to collapse zero-edit turns.
- Press **`R`** (or click **`Range`** / **`Since #N →`** / **`Since reviewed`**, or right-click any turn row) to inspect a cumulative multi-turn interdiff (`Turns #A–#B` or `Turn #A → Latest`) without falling all the way back to `P4 Have`.
- Press **`,` / `.`** (or click the `<` / `>` chevrons in either the Sidecar Panel or Wide Diff Pane) to step to an older or newer turn. Historical turns show a **`Historical`** badge and freeze their diff at turn end.
- Press **`0`** (or click **`Latest`**) to jump immediately back to the newest single turn.
- Press **`d`** to toggle the diff basis between **`Δ Turn #N`** (or **`Tracked`** marker / multi-turn range delta) and **`P4 Have`** (cumulative CL diff against Perforce) or **`Full File`** (for unopened hook-tracked files). Check the provenance bar below the toolbar to confirm whether the baseline is `Turn snapshot`, `Marker snapshot`, `Prior snapshot`, `Pre-edit hook`, `New file`, or an amber `P4 have fallback`. When you see an amber **`P4 have fallback`**, no pre-turn local baseline existed for that file, so the displayed diff falls back to `P4 Have` and may include earlier-turn edits from the same CL (see [Baseline Provenance](architecture.md#4-turn-scoped-recent-changes--cognitive-load-reduction)).

### Step 4: Prioritize High-Risk Files & Track Review Progress

- Press **`o`** to cycle the recent-file sort order:
  1. **`Alerts/Recent`** *(default)* — Surfaces overlaps, unresolved files, locks, and outdated files first, then newest edits.
  2. **`CL / Path`** — Groups by workspace, changelist, and path for structured reading.
  3. **`Largest Δ`** — Tackles biggest line changes while attention is freshest.
- Press **`v`** to mark or unmark the active file as reviewed (persisted per host, showing a `reviewed/total` progress pill in both the sidecar and wide diff pane).
- Press **`Enter`** to open or focus the **Wide Diff Pane** (`Unified` via `u`, `Split` side-by-side via `s`, hunk jumps via `[` / `]` or `p` / `n`, cross-file stepping via `j` / `k`, and **`c`** to toggle the synced **CVD-safe Blue/Amber** palette).
- Press **`Esc`** to unwind cleanly in stages: cancel range pick → close inline turn timeline → exit active turn range → close inline diff → clear recent workspace/CL scope → exit back to `All CLs` → clear active tree filters.

*(For the complete Sidecar Panel and Wide Diff Pane keybinding reference, see [Keyboard Shortcuts in `herdr-mod/RECIPE.md`](../herdr-mod/RECIPE.md#keyboard-shortcuts).)*

---

## 3. Non-Destructive Shelve Handoff & External Review Launch

Hand off an agent's work to a human reviewer (or a separate reviewer workspace) **without reverting or mutating the worker's active edits**.

### Step 1: Trim Unchanged Files First

Preview unchanged opened files in safe dry-run mode (`p4 revert -a -n`), then apply once verified:

```sh
px revert-unchanged --cl 101           # dry-run preview (default)
px revert-unchanged --cl 101 --apply   # actually revert unchanged files
```

### Step 2: Shelve & Hand Off to a Reviewer Workspace

Run `px shelve-handoff` from the worker workspace (or pass `--workspace <id>`):

```sh
# Dry-run handoff instructions (shelves worker CL #101 with -r, prints reviewer unshelve steps):
px shelve-handoff --cl 101 --reviewer ws-review-lead

# Or automatically claim a review CL and unshelve into the reviewer workspace:
px shelve-handoff --cl 101 --reviewer ws-review-lead --execute
```

- If `--cl` is omitted, `px` uses the workspace's active claimed CL.
- If `--reviewer` is omitted, `px` picks the first registered workspace with `role = "reviewer"`.
- `--replace` defaults to `true` (`p4 shelve -r`), updating any previously shelved revision of that CL while leaving the worker's local files untouched.
- With `--execute`, `px` claims a dedicated `--kind review` CL on the reviewer workspace and runs `p4 unshelve -s <worker_cl> -c <review_cl>`.

### Step 3: Launch an External Diff or Review Tool (`px review` & `px diff`)

Configure a review command template once in `workspaces.toml` (`[settings]`) or via `PX_REVIEW_CMD` (env var takes precedence):

```toml
[settings]
review_command = "code --wait {diff_file}"
review_url_template = "https://swarm.studio.local/changes/{cl}"
```

`review_command` / `PX_REVIEW_CMD` supports `{cl}`, `{client}`, `{port}`, `{user}`, `{workspace}`, `{shelved}`, `{root}`, and `{diff_file}` (the first six also expand in `review_url_template` / `PX_REVIEW_URL`; see the full placeholder table in [`docs/cli-reference.md`](cli-reference.md#px-review)).

> [!NOTE]
> `px review` tokenizes `review_command` directly into `argv` without invoking a shell, preventing command injection from Perforce metadata. `review_url_template` / `PX_REVIEW_URL` accepts `http://` and `https://` URLs only and renders clickable links in `px snapshot-html` and CLI output.

Launch or test your review command:

```sh
px review --cl 101 --shelved --dry-run            # inspect expanded argv without running
px review --cl 101 --shelved                      # execute and wait
px review --cl 101 --shelved --detach             # launch detached in background
px review --cl 101 --cmd "p4v -p {port} -u {user} -c {client} -cmd \"describe {cl}\""
```

When `review_command` (or `PX_REVIEW_CMD`) is configured, right-clicking any changelist in the Herdr **P4 Sidecar** also exposes **Open CL #N in review tool**. For quick built-in diff tools, use `px diff --cl 101 --tool p4v` (supports `cli`, `auto`, `p4v`, `p4merge`, `vscode`, and `review`).

---

## 4. Human-in-the-Loop Policy Approval Triage

To prevent **approval fatigue**, `px guard` only interrupts humans for high-blast-radius operations. Routine work passes automatically and is logged to the local SHA-256 hash-chained SQLite audit trail:

| Tier | Examples | Default Behavior |
| --- | --- | --- |
| `read` | `info`, `status`, `opened`, `fstat`, `changes`, `describe`, `diff`, `print`, `where`, `have`, `login` | Auto-allowed (exit `0`) |
| `dry_run` | `reconcile -n`, `sync -n`, `clean -n`, `revert -n` | Auto-allowed (exit `0`) |
| `write` | `edit`, `add`, `delete`, `move`, `reopen`, `change`, `shelve`, `unshelve`, `revert -a`, narrow non-wildcard `reconcile` | Auto-allowed (warns if `edit`/`add`/`delete` omits `-c <CL>`) |
| `human_gated` | `submit`, unguarded `sync` (without `-n`), broad-wildcard `reconcile`/`clean` (`...`), `revert -k`, unknown subcommands | Paused with **exit `4`** and queued for one-shot human approval |
| Hard-blocked | `obliterate`, `admin`, `protect`, `triggers`, `typemap` (`policy.hard_block_subcommands`) | Hard-blocked with **exit `2`** (never approvable via `px approve`) |

### Triage & Decide Queued Requests

1. **Inspect pending gates** (also surfaced in the Herdr Sidecar alert strip and HTML Workbench Guardrails drawer; if your agent pane uses a custom or demo SQLite DB, pass the same `--db` or export `PX_DB`):
   ```sh
   px approvals --status pending
   ```
   *(Filter values: `pending`, `approved`, `denied`, `consumed`; omit `--status` to audit recent approval history across all statuses.)*
2. **Verify the exact command and diff** before deciding (for example, `px diff --cl <N>` or `px reconcile-preview`).
3. **Approve once or deny:**
   ```sh
   px approve <8-char-id> --note "Verified diff and test pass"
   # or
   px deny <8-char-id> --note "Use px shelve-handoff instead"
   ```
4. **Re-run the exact gated command** in the same workspace. Approvals are matched deterministically by SHA-256 fingerprint of `(workspace_id, "p4 <args>")` and consumed on first use (status flips to `consumed`).

### Tune `policy.toml` for Your Team

Copy [`config/policy.example.toml`](../config/policy.example.toml) to `~/.config/p4-herdr/policy.toml` (macOS/Linux) or `%LOCALAPPDATA%\p4-herdr\policy.toml` (Windows), or pass `PX_POLICY=/path/to/policy.toml`:

```toml
[policy]
block_submit = true
gate_sync = true
gate_bulk_reconcile = true
hard_block_subcommands = ["obliterate", "admin", "protect", "triggers", "typemap"]
require_client_pinning = true
warn_default_cl = true
```

> [!NOTE]
> `hard_block_subcommands` and `warn_default_cl` customize blocking and default-CL warnings directly. As an intentional safety floor in `px guard` (`src/cli/policy.rs`), all `human_gated`-tier commands (`submit`, unguarded `sync`, broad-wildcard `reconcile`/`clean`, `revert -k`) remain approval-gated even if `block_submit`, `gate_sync`, or `gate_bulk_reconcile` are set to `false`.

---

## 5. Pairing Alongside `wkruan/herdr-app-perforce` & Hot-Reloading Mod Updates

HerdrP4 is built to coexist cleanly alongside [`wkruan/herdr-app-perforce`](https://github.com/wkruan/herdr-app-perforce) without modifying Herdr's core binaries:

- **`wkruan/herdr-app-perforce`** gives you a deep, P4V-style pending changelist view for the focused space's single client.
- **`perforce-sidecar` (`px`)** complements it with **multi-workspace** change & diff visibility across every registered P4 client at once, `Turns` / multi-turn range & rolling-window diffs, cross-workspace `+l` lock/overlap alerts, and pending `px approvals` gates.

### Hot-Reloading Updates

After pulling updates to HerdrP4 or editing `herdr-mod/mods/perforce-sidecar/`:

**Windows (PowerShell)**

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1
```

**macOS / Linux (Bash)**

```sh
./scripts/install_herdr_mod.sh
```

The installer rebuilds `px` when Rust sources changed (pass `-Rebuild` / `--rebuild` to force, or `-SkipBuild` / `--skip-build` to sync JS/SVG files only), copies real files (no symlinks/junctions) into Herdr's mods folder, and runs `herdr-app check`. If your `main-p4-sidecar` layout is already active (see [`herdr-mod/RECIPE.md`](../herdr-mod/RECIPE.md)), Herdr App hot-reloads the panel automatically.
