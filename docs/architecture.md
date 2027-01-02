# System Architecture

An explanation of *why* HerdrP4 (`px`) is structured as a zero-fork Rust sidecar, how its risk-tiered policy engine prevents approval fatigue, how turn-scoped diffs reduce review cognitive load, and how it stays safe for both Helix Core servers and cross-platform workstations.

> **Related docs:** [Getting Started](getting-started.md) · [Workflows](workflows.md) · [CLI & Config Reference](cli-reference.md) · [Troubleshooting](troubleshooting.md) · [Herdr Mod Recipe](../herdr-mod/RECIPE.md) · [PATH Shims & Hooks](../shims/README.md)

---

## 1. System Topology

HerdrP4 coordinates multiple parallel coding agents operating across isolated Perforce client roots on a single workstation without modifying Herdr's core binaries or forcing every tool through a heavy daemon.

```mermaid
flowchart LR
    subgraph Herdr["Herdr Workspace Runtime"]
        Panes["Herdr Terminal Panes (HC_TERMINAL_ID / HC_SESSION / HC_TERMINAL_SOCKET)"]
        Agents["Coding Agents (Claude Code / Codex / Pi)"]
        Hooks["PATH Shims / PreToolUse Hooks / Pi Extension"]
        HC["Herdr CLI (hc ls --json / hc events --json)"]
    end

    subgraph Sidecar["HerdrP4 Sidecar (Single Rust Binary: px)"]
        CLI["px CLI (Guard, CL, Locks, Diff, Recent)"]
        Watch["px watch (Throttled Poller + hc events Listener)"]
        DiffEng["Pure-Rust Myers Diff Engine (src/recent/diff.rs)"]
        DB["Embedded SQLite (state.db, WAL + auto_vacuum INCREMENTAL)"]
    end

    subgraph Perforce["Perforce Helix Core"]
        P4["p4 CLI (-ztag, client-pinned -p/-u/-c)"]
        P4D["Helix Core Server (p4d)"]
        MCP["Optional P4 MCP Server (Helix 2026.1+)"]
    end

    subgraph Surfaces["Read-Only Companion Surfaces"]
        GPUI["Herdr GPUI Sidecar Mod (perforce-sidecar)"]
        HTML["HTML Companion Workbench (px snapshot-html)"]
    end

    Panes --> Agents
    Agents --> Hooks
    Hooks -- "px guard --exec / px record-edit / px check-locks" --> CLI
    HC -- "NDJSON turn & terminal events" --> Watch
    CLI <--> DB
    Watch <--> DB
    CLI --> DiffEng
    CLI -- "Pinned read/dry_run/write RPCs" --> P4
    Watch -- "Throttled read-only polls (>= 5s)" --> P4
    P4 <--> P4D
    Agents -. "Optional hybrid read queries" .-> MCP
    MCP -.-> P4D
    GPUI -- "Read-only JSON IPC (px tree / file-diff / recent / checkpoint)" --> CLI
    HTML <-- "Self-contained snapshot render" --> CLI
```

### Trust Boundaries & Responsibilities

- **Single source of truth for local coordination (`state.db`):** Every `px` command, watcher cycle, and hook shares an embedded SQLite database (`rusqlite` bundled, WAL mode, `PRAGMA foreign_keys = ON`). Because SQLite handles concurrency locally, there is no long-running RPC server to authenticate or babysit.
- **Explicit write perimeter:** Only direct agent/operator CLI actions (`px claim-cl`, `px revert-unchanged --apply`, `px shelve-handoff`, and policy-approved `px guard --exec`) mutate Perforce workspace state. Companion UIs never execute Perforce mutations.
- **Optional Helix Core 2026.1+ hybrid path:** `px env --verify-server` probes `p4-mcp-server` (`src/p4/mcp.rs`) so teams running Helix Core 2026.1+ can combine Perforce's official P4 MCP Server / Agentic Gateway for agent reads while retaining `px` for multi-workspace CL scoping, cross-workspace overlap detection, and human-gated approval trails.

---

## 2. Zero-Fork Herdr Integration Model

Forking a desktop terminal workspace like Herdr to add version-control chrome creates permanent rebase debt and couples Perforce release cycles to UI engine upgrades. HerdrP4 avoids this entirely by building on Herdr's native extension primitives:

1. **Layout-cloning without touching core:** Following the pattern pioneered by `wkruan/herdr-app-perforce`, installing the GPUI mod clones the built-in tab bar and layout (`herdr-app do mod.clone` / `layout.clone`) and registers `perforce-sidecar` as an ordinary sidebar block. See [herdr-mod/RECIPE.md](../herdr-mod/RECIPE.md) for the exact wiring steps.
2. **Read-only `px` JSON IPC:** Inside `herdr-mod/mods/perforce-sidecar/px.js`, the mod invokes strictly read-only commands toward Perforce:
   - `px tree --json` (multi-workspace → pending CL → file hierarchy)
   - `px file-diff --json` (structured unified diff with lock/overlap/binary metadata)
   - `px recent --json` (turn-scoped or rolling-window change list with optional inline diffs)
   - `px checkpoint --json` (local SQLite turn-boundary capture only)
   - `px review --detach` (launches a user-configured external review tool without mutating Perforce)
3. **Environment-based session correlation:** Herdr automatically exports `HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, and `HC_SESSION` into child shells. `px` reads these variables (`HerdrContext::from_env()` in `src/config.rs`) to bind claimed changelists (`sessions.herdr_ref`) and agent turns (`agent_turns.terminal_id`) to the exact pane without needing a custom Herdr plugin protocol.
4. **Clean coexistence with `wkruan/herdr-app-perforce`:** Both mods occupy separate sidebar tabs and solve complementary scopes:
   - **`wkruan/herdr-app-perforce`** focuses deeply on the active space's single Perforce client in a P4V-style layout.
   - **`perforce-sidecar` (`px`)** gives a cross-workspace panoramic view across *all* registered worker and reviewer clients simultaneously — surfacing cross-workspace overlaps, `+l` locks, turn-scoped deltas, and pending policy approval gates.

---

## 3. Risk-Tiered Policy Guard & Approval-Fatigue Prevention

Multi-agent Perforce workflows fail at both extremes:
- **Unconstrained agents** accidentally run `p4 submit`, clobber local work with unguarded `p4 sync`, or run bulk `p4 reconcile ...` that adds thousands of `Intermediate/`, `Binaries/`, or `.pdb` build outputs.
- **Prompting on every `p4` call** destroys parallel throughput and causes humans to rubber-stamp approvals without reading them.

HerdrP4 solves this by classifying every `p4` invocation (`classify_p4_command` in `src/p4/mod.rs`) into **four operational tiers plus an unconditional hard-block list** configured in [`config/policy.example.toml`](../config/policy.example.toml):

```mermaid
flowchart TD
    In["Agent or Shim invokes: px guard -- <p4 args>"] --> Hard{"Subcommand in hard_block_subcommands?"}
    Hard -- Yes --> Block["BLOCK (exit 2) + append audit_events"]
    Hard -- No --> Tier{"Classify CommandTier"}
    Tier -- "read / dry_run" --> Allow["ALLOW (exit 0) + append audit_events"]
    Tier -- "write" --> DefCL{"warn_default_cl AND edit/add/delete without -c?"}
    DefCL -- Yes --> Warn["WARN (exit 0) + append audit_events"]
    DefCL -- No --> Allow
    Tier -- "human_gated" --> CheckToken{"Approved one-shot SHA-256 fingerprint in policy_approvals?"}
    CheckToken -- Yes --> Consume["Consume token -> ALLOW (exit 0) + append audit_events"]
    CheckToken -- No --> Queue["Queue pending_approval (8-char hex ID) -> EXIT 4 + append audit_events"]
```

### Tier Semantics

| Tier | Representative `p4` Commands | Why This Tier Exists |
| --- | --- | --- |
| `read` | `info`, `opened`, `fstat`, `changes`, `describe`, `diff`, `print`, `where`, `have`, `filelog` | Zero mutation risk; agents need unrestricted read visibility to reason accurately. |
| `dry_run` | `reconcile -n`, `clean -n`, `sync -n`, `revert -n` | Previewing impact before mutating prevents surprises without slowing agents down. |
| `write` | `edit`, `add`, `delete`, `reopen`, `change`, `shelve`, `unshelve`, `revert` (without `-k`), narrow-path `reconcile` | Reversible workspace-local operations. Allowed automatically with workspace pinning (`-p`/`-u`/`-c`), audit logging, and an optional warning when editing without `-c <CL>`. |
| `human_gated` | `submit`, unguarded `sync`, broad-wildcard `reconcile`/`clean` (`...`), `revert -k`, unknown subcommands | Depot-wide or workspace-clobbering actions that require explicit human sign-off (exit `4`). |
| **Hard-Blocked** | `obliterate`, `admin`, `protect`, `triggers`, `typemap` *(configurable)* | Irreversible administrative commands that coding agents should never execute, even via approval queue (exit `2`). |

### One-Shot Fingerprinted Approvals & Hash-Chained Audit Trail

- **Deterministic one-shot tokens:** When a `human_gated` command is intercepted, `px guard` computes `SHA-256(workspace_id + "|" + "p4 " + args)` and inserts a `pending` row into `policy_approvals` with an 8-character hex ID. Approving via `px approve <id>` flips the status to `approved`; the very next matching `px guard` call atomically marks it `consumed` so the approval cannot be replayed on a different command or workspace.
- **Tamper-evident `audit_events`:** Every guard evaluation, CL claim, revert, and shelve handoff appends a row to `audit_events` (`src/store/mod.rs::append_audit`). Each row hashes `prev_hash || timestamp || actor || command || tier || decision || details` with SHA-256 (seeded by `"genesis"` on row 1) to store `(prev_hash, event_hash)`. Automated retention pruning explicitly excludes `audit_events` so the audit chain remains intact.

For shim setup and Claude Code `PreToolUse` integration, see [shims/README.md](../shims/README.md).

---

## 4. Turn-Scoped Recent Changes & Cognitive-Load Reduction

In real Perforce workflows, a coding agent typically keeps one numbered pending CL open across 5–15 conversational turns. Inspecting the full `P4 Have` diff after Turn #6 forces the reviewer to re-read every line written during Turns #1–#5 just to spot what changed in the last 30 seconds.

HerdrP4 separates **turn-scoped deltas (`Δ Turn #N`)** from **changelist-wide `P4 Have` diffs** using local content-addressed snapshots in SQLite.

### Turn Lifecycle & Data Flow

```mermaid
flowchart LR
    Ev["hc events --json (working / blocked / done)"] --> Track["HerdrEventTracker (px watch)"]
    Hook["Claude Hooks / Pi Extension (px record-edit pre/post)"] --> Revs["file_revisions + content_blobs"]
    Manual["px checkpoint (start / end / tick)"] --> Turns["agent_turns + turn_file_baselines"]
    Track -- "TurnStarted / TurnEnded" --> Turns
    Turns --> Mat["Materialize Turn End (Myers O(ND) diff)"]
    Revs --> Mat
    Mat --> TFC["turn_file_changes (cached stats + diff_lines_json)"]
    TFC --> Query["px recent / px file-diff --since-turn / GPUI Sidecar"]
```

1. **Automatic turn boundaries:** `px watch` streams `hc events --json` through `HerdrEventTracker` (`src/watcher/mod.rs`). Transitions into `working` emit `TurnStarted`; `turn`, `finished`, or `removed` events emit `TurnEnded`. Terminals on remote hosts (addresses containing `/`) are ignored. If an agent pauses on a permission prompt (`blocked`) and resumes within `BLOCKED_COALESCE_MS` (60 minutes), HerdrP4 coalesces it into the same logical turn and preserves pre-block baselines via `INSERT OR IGNORE` in `turn_file_baselines`.
2. **Pre/post edit hooks for unopened & mid-turn precision:** Optional fail-open hooks (`shims/hooks/claude-recent-hooks.json` and `pi-extension/p4-herdr.ts`) invoke `px record-edit --phase pre|post` around `Edit`/`Write` tool calls. Because `record-edit` tracks files inside registered workspace roots regardless of whether `p4 edit` has been run yet, reviewers can inspect unopened local edits alongside opened CL files (`--cl unopened`).
3. **SQLite schema (`migrations/001_init.sql`, `SCHEMA_VERSION = 5`):**
   - `agent_turns`: Logical turn rows per `(terminal_id, workspace_id)`, status (`working`, `blocked`, `done`, `abandoned`), inferred `cl_number`, and materialized totals (`file_count`, `added_total`, `deleted_total`).
   - `content_blobs`: SHA-256 deduplicated UTF-8 text blobs (binary files and files `> 1 MiB` are skipped so large Unreal `.uasset`/`.umap` files never bloat SQLite).
   - `depot_rev_blobs`: Cached `p4 print -q <depot>#<have_rev>` snapshots used only when no local pre-turn snapshot exists.
   - `file_revisions`: Point-in-time observations with a `(existed, mtime_ms, byte_len)` fast path so unchanged files incur zero disk reads or duplicate rows.
   - `turn_file_baselines`: Snapshot baseline pinned at turn start per `(turn_id, rel_path)`.
   - `turn_file_changes`: Materialized per-turn deltas (`added`, `deleted`, `baseline_source`, `baseline_sha`, `current_sha`, optional `diff_lines_json`) backed by covering indexes for O(1) historical turn and `--cl` queries.
   - `maintenance_meta`: Stores `last_prune_ms` to throttle maintenance passes.

### Pure-Rust Myers O(ND) Diff Engine

`src/recent/diff.rs` implements a zero-dependency line-based Myers O(ND) unified diff generator designed specifically for cross-platform Perforce workspaces:
- **BOM & CRLF/LF normalization:** Strips UTF-8 BOMs and normalizes `\r\n` / `\n` before diffing so comparing `p4 print` output (LF) against Windows working copies (CRLF) produces zero spurious whole-file diffs.
- **Bounded work & fast stats:** Trims identical leading/trailing lines, interns remaining lines to `u32` IDs, and bounds edit distance at `MAX_D = 1500` and `MAX_TOTAL_LINES = 20_000` (falling back cleanly to a single replacement hunk for massive generated files). `compute_diff_stats` computes exact `(added, deleted)` counts in linear space without allocating backtracking traces.
- **Paired hunk ordering:** Contiguous edits always normalize deletes before inserts so the Herdr GPUI diff viewer (`diff-engine.js`) can pair `-`/`+` lines for intra-line word diffs and side-by-side split views.

### Honest Baseline Provenance

Reviewers must always know *what* a turn diff is comparing against. When resolving the baseline for a changed file (`src/recent/mod.rs`), `px` walks a strict 5-step priority order and records the exact `baseline_source` in SQLite and JSON output (rendered with matching badges in `herdr-mod/mods/perforce-sidecar/recent.js`):

| Priority | `baseline_source` | UI Provenance Label | Meaning |
| ---: | --- | --- | --- |
| 1 | `turn_start` | **Turn snapshot** | File existed at turn start and was captured in `turn_file_baselines`. |
| 2 | `prior_rev` | **Prior snapshot** | Resolved from the latest `file_revisions` observation at or before `turn.started_at_ms`. |
| 3 | `hook_pre` | **Pre-edit hook** | Captured immediately before the first edit in the turn by `px record-edit --phase pre`. |
| 4 | `p4_have` | **P4 have fallback** | No local snapshot existed; fell back to `p4 print <depot>#<have_rev>`. Surfaced with an explicit amber warning (`P4~`) so reviewers know pre-turn edits in the same CL may be included. |
| 5 | `new_file` | **New file** | File did not exist prior to the turn (or was newly created); diffed against an empty baseline. |

### Bounded Automatic Storage Maintenance

Local snapshot history must never grow unbounded on developer SSDs. `Store::maybe_prune_recent_history` (`src/store/mod.rs`) runs opportunistically at most once every **15 minutes** (`PRUNE_INTERVAL_MS`, tracked in `maintenance_meta`) inside a `BEGIN IMMEDIATE` transaction:

1. **Abandoned turn closure:** Closes stuck `working`/`blocked` turns older than **24 hours** as `abandoned` while preserving recorded edit timestamps.
2. **Retention & structural caps:** Deletes completed turns, `file_revisions`, and `depot_rev_blobs` older than `settings.recent_retention_hours` (default `168` hours / 7 days); compacts zero-edit turns older than 1 hour (keeping the 3 newest per terminal); enforces `50` completed turns per workspace, `30` revisions per file (evicting `tree_poll`/`checkpoint_tick` noise first), and `500` LRU `depot_rev_blobs`. Also trims resolved `overlap_events` and `consumed`/`denied` `policy_approvals` older than 30 days without touching active records or `audit_events`.
3. **Multi-stage hard budget (`settings.recent_max_storage_mb`, default `32` MiB):** Measures `SUM(content_blobs.byte_len) + SUM(LENGTH(turn_file_changes.diff_lines_json))` and evicts progressively until under budget:
   - **Stage A:** Evict oldest 50% of `depot_rev_blobs` + GC unreferenced blobs.
   - **Stage A2:** Clear cached `diff_lines_json` on oldest completed turns (keeping turn metadata, CL attribution, and recomputable blobs intact).
   - **Stage B:** Evict oldest `file_revisions` while preserving the latest revision per file and revisions belonging to the newest/live turn per workspace.
   - **Stage C:** Evict oldest completed `agent_turns` while never deleting live `working`/`blocked` turns and always preserving at least the most recent completed turn per workspace.
4. **Disk reclamation:** Runs `PRAGMA incremental_vacuum(256)` whenever `PRAGMA freelist_count >= 512`, followed by `PRAGMA wal_checkpoint(PASSIVE)`.

---

## 5. Throttled Helix Core Polling & Cross-Platform Safety

Large studios often enforce strict Perforce server load limits because unthrottled depot-wide queries (`p4 opened -a //...`, `p4 fstat //...`) degrade performance for hundreds of engineers. HerdrP4 designs around Helix Core friendliness and Windows/POSIX parity from the ground up:

- **Strict polling floor & client scoping:** `px watch` defaults to `settings.poll_interval_secs = 15` (with `settings.cache_ttl_secs = 10` configured in [`config/workspaces.example.toml`](../config/workspaces.example.toml)) and clamps `--interval` to a hard minimum of **5 seconds**. Every poll query is strictly scoped to `-c <client>` and `//<client>/...`, requests only the exact 18 fields needed via `p4 fstat -Ro -Op -T <fields>`, and caps changelist queries with `-m 200`.
- **Bounded concurrency & instant cache reads:** Multi-workspace polling caps parallel workspace workers at **8** (`poll_workspaces_parallel`), runs each workspace's 3 independent read-only RPCs (`pending_changes`, `opened_client` + batched 40-file `p4 diff -ds`, and `shelved_changes` + `describe -S -s`) concurrently (~2 round-trips wall clock), and caps `p4 print` prefetch concurrency at **6**. Latency-sensitive consumers (`px prompt`, `px status --cached`, `px tree --cached`) read directly from SQLite with zero server round-trips.
- **Cross-platform `clientRoot` & path matching:** `is_windows_path`, `normalize_path_for_compare`, and `path_is_under` (`src/config.rs`) handle Windows drive letters (`C:\...`), UNC paths (`\\server\share`), mixed `/` vs `\` separators, and case-insensitive Windows comparisons alongside case-sensitive POSIX paths and macOS symlink canonicalization (`/var` → `/private/var`).
- **Reliable `.p4config` authentication:** `SystemP4Runner` (`src/p4/mod.rs`) always pins `-p`, `-u`, and `-c` from the registered workspace and forwards `P4TICKETS`, `P4TRUST`, `P4CHARSET`, `P4IGNORE`, and `P4ENVIRO` from the workspace's `.p4config`, preventing silent credential loss even when `P4CONFIG` is unset in the shell.
- **Zero-shell external review execution:** `px review` tokenizes `settings.review_command` / `PX_REVIEW_CMD` into an explicit `argv` array (`split_command_template` in `src/ui/mod.rs`) and spawns the binary directly via `std::process::Command` without invoking `sh -c` or `cmd /C`. Perforce metadata substituted into `{cl}`, `{client}`, `{root}`, etc. can never trigger shell metacharacter injection.
