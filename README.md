# `px` (`p4-herdr-sidecar`) — Zero-Fork Perforce Sidecar Addon for Herdr

An isolated, Windows-first (cross-platform Rust single-binary) Perforce sidecar addon that integrates with **Herdr** *without forking Herdr*.

Designed for parallel coding agents (Claude Code, Codex, Pi, OpenCode) operating across multiple synchronized Perforce client workspaces inside Herdr panes.

## Quick Start

### 1. Try the Live Demo in One Command (No Real Helix Server Needed)
Spins up a local Helix Core 2026.2 server with 4 workspaces, real pending CLs, cross-workspace overlaps, a `+l` binary lock, policy gates, updates the Herdr GPUI sidecar mod, and opens the interactive HTML Companion Workbench in your browser:

**Windows (PowerShell)**
```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1
```
*(Already running? Add `-RefreshOnly` for an instant refresh. Clean up with `.\demo\cleanup_demo.ps1`.)*

**macOS / Linux (Bash)**
```sh
./demo/open_demo.sh
```
*(Already running? Pass `--refresh-only`. Clean up with `./demo/cleanup_demo.sh`.)*

### 2. Use HerdrP4 on Your Real Perforce Workspaces (3 Steps)

1. **Install `px` + the Herdr App GPUI Sidecar Mod** (builds `px`, adds it to `PATH`, and copies all mod JS + SVG assets into Herdr's mods folder):
   - Windows: `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1`
   - macOS/Linux: `./scripts/install_herdr_mod.sh`
   - First-time Herdr App users: wire the `perforce-sidecar` tab once using [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md) (subsequent updates hot-reload automatically).

2. **Register each Perforce client root once** (inside each client folder):
   ```sh
   px init --name agent-combat --role worker
   px init --name review-lead --role reviewer   # optional clean reviewer workspace
   px env --verify-server                       # sanity-check .p4config & Helix connectivity
   ```

3. **Day-to-day workflow (inside Herdr or any terminal)**:
   - Open **P4 Sidecar** in Herdr's right sidebar to browse `Workspace -> Pending CL -> File` or switch between **`All CLs | Last Turn | 5m | 15m | 1h`** (`t` toggles Last Turn, `,`/`.` steps turns, `d` toggles **`Δ Turn #N`** vs **`P4 Have`** diff basis). In Recent / Last Turn mode, pre-filter by workspace or changelist (`W` toggles workspace scope, `L` opens the CL Scope Picker), inspect CL-grouped turn file lists, jump across turns via the Turn History Picker (`T`) with `+added/-deleted` deltas, or right-click any changelist in `All CLs` -> **"Inspect turns for CL #…"** to drill into that CL's turn history. View paired word-level / syntax-highlighted diffs inline, or press **`Enter`** for the wide **`Unified | Split`** diff pane (`c` toggles CVD-safe Blue/Amber palette, `[`/`]` jumps hunks, `f` cycles filter presets).
   - Or open the standalone Master-Detail HTML Workbench anytime:
     ```sh
     px snapshot-html --refresh -o dashboard.html
     ```
   - Inspect active-agent recent & last-turn changes from the CLI (automatic via `px watch` streaming `hc events`, optional Claude Code hooks in `shims/hooks/claude-recent-hooks.json`, and Pi extension `pi-extension/p4-herdr.ts`):
     ```sh
     px recent --window last-turn                                    # files changed in the latest agent turn
     px recent --workspace agent-combat --cl 101 --window last-turn --include-diffs  # CL-scoped turn + inline diffs (--cl <CL|default|unopened>)
     px tree --workspace agent-combat                                # workspace-scoped pending CL & file tree
     px file-diff --rel-path Source/Player.cpp --since-turn 42       # isolated unified diff for Turn #42
     px checkpoint --event start --turn 1 && px checkpoint --event end --turn 1
     px record-edit --phase pre --path Source/NewHelper.cpp          # fail-open pre/post edit snapshot hook
     # Escape hatch: set PX_DISABLE_RECENT=1 (or settings.recent_tracking_enabled = false in workspaces.toml)
     ```
   - Core CLI guardrails for coding agents:
     ```sh
     px claim-cl --task feat-dash --description "Add dash ability"   # idempotent numbered CL
     px check-locks //depot/Game/Source/Weapons/Weapon.cpp           # exit 3 on +l / overlap
     px shelve-handoff --cl 101 --reviewer ws-review-lead --execute  # non-destructive review handoff
     px approvals && px approve <id>                                 # human-in-the-loop submit/sync gate
     ```

## Key Capabilities
- **Zero-Fork Herdr Integration:** Reads Herdr runtime environment (`HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, `HC_SESSION`), optionally probes `hc ls --json`, and ships a companion read-only GPUI Herdr mod (`herdr-mod/mods/perforce-sidecar/`) extending the layout-clone pattern from [`wkruan/herdr-app-perforce`](https://github.com/wkruan/herdr-app-perforce), with workspace/CL pre-filtering (`W`/`L`), CL-grouped turn diffs, Turn History Picker (`T`) with `+added/-deleted` deltas, and right-click **"Inspect turns for CL #…"** drill-down from `All CLs`.
- **Workspace & Env Guard (`px init`, `px env`):** Registers workspaces in embedded SQLite, verifies `cwd` against `clientRoot` (Windows case-insensitive & POSIX-aware), flags `.p4config` / `P4CLIENT` drift fast (exit `2`), and probes Helix Core 2026.1+ P4 MCP Server compatibility.
- **Idempotent Changelist Scoping (`px claim-cl`, `px status`, `px revert-unchanged`):** Creates or reuses a dedicated numbered pending CL per `(workspace, task_key)` instead of leaving edits in `default`.
- **Cross-Workspace Lock & Overlap Guardrails (`px check-locks`, `px reconcile-preview`):** Cross-references `p4 opened -a`, `p4 fstat -Op`, `+l` exclusive locks, shelved CLs, and registered local workspaces (exit `3` on collision). Previews `p4 reconcile -n` without depot mutation while filtering generated build outputs (`Intermediate/`, `Binaries/`, `Saved/`, `target/`, `*.pdb`, etc.).
- **Diff, External Review Hook & Non-Destructive Shelve Handoff (`px diff`, `px review`, `px shelve-handoff`):** Emits `p4 describe -du` / `p4 diff -du`, launches P4V / P4Merge / VS Code, or invokes any user-configured external review command template (`settings.review_command` / `PX_REVIEW_CMD` with `{cl}`, `{client}`, `{port}`, `{user}`, `{root}`, `{workspace}`, `{shelved}`, `{diff_file}` placeholders — no shell interpolation). Shelves worker CLs without mutating active edits and prints or executes unshelve handoffs into a designated reviewer workspace.
- **Policy Guard & Human-in-the-Loop Approvals (`px guard`, `px approvals`, `px approve`, `px deny`):** Inspired by [`agent-sidecar`](https://github.com/agent-sidecar/agent-sidecar) and [`perforce/p4mcp-server`](https://github.com/perforce/p4mcp-server). Blocks autonomous `p4 submit`, unguarded `p4 sync`, bulk `p4 reconcile`, and destructive admin ops (exit `4`) with a one-shot approval queue and SHA-256 hash-chained SQLite audit trail. Includes Windows PowerShell/CMD & POSIX `PATH` shims (`shims/`) and Claude Code `PreToolUse` hook templates.
- **Active-Agent Recent & Last-Turn Changes (`px recent`, `px checkpoint`, `px record-edit`, `px file-diff --since-turn`):** Tracks per-turn file baselines in local SQLite (`content_blobs`, `file_revisions`, `agent_turns`) and materializes completed turns into `turn_file_changes` (with covering indexes for O(1) past-turn and `--cl <CL|default|unopened>` queries plus inline `--include-diffs`) to isolate edits from a single agent turn — even inside long-lived multi-turn CLs or across blocked permission-prompt resumes. Powered automatically by `px watch` streaming Herdr `hc events` (`working` / `blocked` / `done` turn boundaries), optional fail-open Claude Code hooks (`shims/hooks/claude-recent-hooks.json`), and the Pi extension (`pi-extension/p4-herdr.ts`, which records pre/post edit snapshots including unopened files). Bounded automatic maintenance keeps local history lightweight by default (`settings.recent_retention_hours = 168` [7 days across weekends], bounded blob & diff-cache pruning under `settings.recent_max_storage_mb = 32` MiB, throttled every 15 minutes). Disable anytime with `PX_DISABLE_RECENT=1` or `settings.recent_tracking_enabled = false`.
- **Throttled Watcher & Companion Surfaces (`px watch`, `px tree`, `px prompt`, `px snapshot-html`):** Low-frequency (`>= 5s`) workspace-scoped polling (including `px tree --workspace <id>`), compact prompt emitter, and live self-contained HTML status/diff dashboard.

## Exit Codes
| Code | Meaning |
|---:|---|
| `0` | Clean / success |
| `1` | Operational / P4 / I/O error |
| `2` | Env drift, client root mismatch, or hard policy block |
| `3` | Server lock (`+l` / `otherLock`) or cross-workspace overlap detected |
| `4` | Human approval required / pending (`px approvals` -> `px approve <id>`) |

## Build & Test (Offline — No Live Helix Server Required)
```sh
cargo build --release
cargo test
```
On Windows, `cargo build --release` produces a single self-contained `target\release\px.exe` with SQLite statically bundled (`rusqlite` `bundled` feature).

## Live Local Perforce Demo
Requires `p4` and `p4d` in `.tools/perforce/` (or `PX_P4_BIN` / `PX_P4D_BIN`):

### Windows (PowerShell)
```powershell
# One-command build + mod sync + live demo + open HTML workbench:
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1

# Fast-refresh an already-running demo:
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1 -RefreshOnly

# Clean up when finished:
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\cleanup_demo.ps1
```

### macOS / Linux (Bash)
```sh
# One-command build + mod sync + live demo + open HTML workbench:
./demo/open_demo.sh

# Clean up when finished:
./demo/cleanup_demo.sh
```

## Repo Layout
```text
├── Cargo.toml
├── config/
│   ├── workspaces.example.toml
│   ├── policy.example.toml
│   └── p4mcp-gateway.example.json
├── migrations/001_init.sql
├── src/
│   ├── cli/          # px subcommands & exit codes
│   ├── p4/           # ztag / -Mj parser, MCP 2026.1+ probe, runner trait, command tiers
│   ├── recent/       # turn-scoped baselines, Myers unified diff engine, rolling recent windows
│   ├── store/        # SQLite bindings, overlap queries, approval queue, hash-chained audit
│   ├── watcher/      # throttled workspace polling & Herdr `hc` terminal/event probe
│   └── ui/           # prompt emitter, P4V/IDE diff launcher, Master-Detail HTML workbench
├── herdr-mod/        # Zero-fork Herdr App GPUI mod + RECIPE.md
├── scripts/          # One-command px + Herdr mod installers (.ps1 / .sh)
├── shims/            # Windows (.ps1/.cmd) & POSIX PATH shims + PreToolUse hook templates
├── skills/           # Agent skill (`skills/p4-herdr/SKILL.md`)
├── pi-extension/     # Pi auto-checkout & lock-guard extension (`p4-herdr.ts`)
├── demo/             # One-command local Helix Core 2026.2 multi-workspace demo scripts
└── tests/            # Offline Rust & Node JS unit/integration test suites + fixtures
```

## Credits, References & Attribution

This project builds on patterns, conventions, and ecosystem tooling from the following open-source projects and resources:

- **[`wkruan/herdr-app-perforce`](https://github.com/wkruan/herdr-app-perforce)** (MIT License) — Primary reference for zero-fork Herdr App mod integration (`herdr-app do mod.clone` / `layout.clone`), `gpui-kit` / `gpui-base` read-only panel conventions, `p4 -Mj -ztag` parsing patterns, Windows/POSIX path containment rules, and P4V-style pending changelist presentation. Our companion mod in [`herdr-mod/mods/perforce-sidecar/`](herdr-mod/mods/perforce-sidecar/) is designed to pair cleanly alongside `wkruan/herdr-app-perforce`.
- **[`herdrdev/herdr-core`](https://github.com/herdrdev/herdr-core) & [`herdrdev/herdr-app`](https://github.com/herdrdev/herdr-app)** (Apache-2.0 License) — The Herdr terminal runtime (`hc`) and desktop workspace app, including child-process metadata (`HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, `HC_SESSION`), `hc ls --json` inspection, and the Herdr mod API.
- **[`perforce/p4mcp-server`](https://github.com/perforce/p4mcp-server)** — Official Perforce P4 MCP Server for Helix Core (2026.1+). Informed our read/write/delete operation-tier model, read-only defaults, and Helix 2026.1+ MCP compatibility probe (`src/p4/mcp.rs`).
- **[`perforce/perforce-agentic-gateway`](https://github.com/perforce/perforce-agentic-gateway)** — Reference architecture for local MCP proxying and coordinating multiple MCP servers across parallel agent panes (`config/p4mcp-gateway.example.json`).
- **[`agent-sidecar/agent-sidecar`](https://github.com/agent-sidecar/agent-sidecar)** (Apache-2.0 License) — Informed our `px guard` policy model, human-in-the-loop one-shot approval queue (`px approvals` / `px approve` / `px deny`), subprocess environment pinning, and hash-chained SQLite audit log (`audit_events`).
- **Perforce Helix Core (`p4` / `p4d`)** — Helix Core command-line client and server (`r26.2`) used for local demo verification and `-ztag` / `-Mj -ztag` compatibility testing.

> All trademarks and product names (Perforce, Helix Core, P4V, Herdr) belong to their respective owners. This repository is an independent, zero-fork community sidecar addon.

## License

Licensed under the [MIT License](LICENSE).

