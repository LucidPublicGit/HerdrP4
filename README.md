# `px` (`p4-herdr-sidecar`) — Zero-Fork Perforce Sidecar Addon for Herdr

A zero-fork, Windows-first (cross-platform single-binary Rust) Perforce sidecar for parallel coding agents (Claude Code, Codex, Pi, OpenCode) operating across multiple Helix Core workspaces inside **Herdr** panes.

Coordinate numbered changelists, `+l` binary locks, cross-workspace overlaps, turn-scoped diffs, and human-gated approvals without modifying Herdr's core binaries.

```mermaid
flowchart LR
    Panes["Herdr Agent Panes (Claude / Codex / Pi)"]
    Hooks["PATH Shims / Hooks / Pi Extension"]
    CLI["px CLI & px watch (Single Rust Binary)"]
    DB["Embedded SQLite (state.db)"]
    P4["Helix Core (p4 / p4d)"]
    GPUI["Herdr GPUI Sidecar Mod (Read-Only)"]
    HTML["HTML Companion Workbench (Read-Only)"]

    Panes --> Hooks
    Hooks -- "guard / record-edit / check-locks" --> CLI
    Panes -- "hc events & env" --> CLI
    CLI <--> DB
    CLI -- "pinned -p/-u/-c" --> P4
    GPUI -- "px tree / file-diff / recent" --> CLI
    HTML <-- "px snapshot-html" --> CLI
```

## Which Surface Should I Use?

| Surface | Best For | Perforce Mode | Start Here |
| --- | --- | --- | --- |
| **Herdr GPUI Sidecar (`herdr-mod`)** | Live multi-workspace tree, `All CLs \| Last Turn \| 5m \| 15m \| 1h` diffs, wide `Unified \| Split` diff pane | Strictly read-only | [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md) |
| **HTML Companion Workbench (`px snapshot-html`)** | Browser review outside Herdr, shareable snapshots, filter qualifiers, guardrails drawer | Strictly read-only | [docs/getting-started.md](docs/getting-started.md) |
| **`px` CLI** | Workspace/CL scoping, `+l` lock checks, dry-run reconcile, turn diffs, shelve handoff, approvals | Guarded read + scoped write (never autonomous `submit`) | [docs/cli-reference.md](docs/cli-reference.md) |
| **Pi Extension (`pi-extension/`)** | Automatic `p4 edit`/`p4 add` into active CL, `+l` lock blocking, pre/post turn edit snapshots | Scoped checkout + lock guard | [pi-extension/README.md](pi-extension/README.md) |
| **Claude Code Hooks & PATH Shims (`shims/`)** | Gate raw `p4` calls through `px guard` and capture fail-open pre/post turn edits | Policy gatekeeper + fail-open hooks | [shims/README.md](shims/README.md) |

## Quick Start

### 1. Try the Live Demo in One Command (No Real Helix Server Needed)

Requires `p4` and `p4d` in `.tools/perforce/` (or `PX_P4_BIN` / `PX_P4D_BIN`). Spins up a local Helix Core server with 4 workspaces, pending CLs, cross-workspace overlaps, a `+l` lock, multi-turn history, and policy gates, syncs the Herdr mod, and opens the HTML Workbench (see [demo/README.md](demo/README.md)):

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

### 2. Use on Real Perforce Workspaces (3 Steps)

1. **Install `px` + the Herdr App GPUI Sidecar Mod** (builds `px`, installs it to `%LOCALAPPDATA%\px\bin` + User `PATH` on Windows or `~/.local/bin/px` on macOS/Linux, and copies mod JS + SVG assets into Herdr's mods folder):
   - Windows: `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1`
   - macOS/Linux: `./scripts/install_herdr_mod.sh`
   - Wire the `perforce-sidecar` tab once using [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md) (subsequent updates hot-reload automatically).
2. **Register each Perforce client root once** (inside each client folder):
   ```sh
   px init --name agent-combat --role worker
   px init --name review-lead --role reviewer   # optional clean reviewer workspace
   px env --verify-server                       # sanity-check .p4config & Helix connectivity
   ```
3. **Run day-to-day guardrails & review** (full playbooks in [docs/workflows.md](docs/workflows.md) and GPUI shortcuts in [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md)):
   ```sh
   px claim-cl --task feat-dash --description "Add dash ability"    # idempotent numbered CL
   px check-locks //depot/Game/Source/Weapons/Weapon.cpp            # exit 3 on +l / overlap
   px recent --window last-turn                                     # isolated latest-turn edits
   px shelve-handoff --cl 101 --reviewer ws-review-lead --execute   # non-destructive handoff
   px approvals && px approve <id>                                  # human-in-the-loop gate
   px snapshot-html --refresh -o dashboard.html                     # standalone HTML Workbench
   ```

## Key Capabilities

- **Zero-Fork Herdr Integration:** Reads `HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, and `HC_SESSION`, probes `hc ls --json` / `hc events`, and pairs cleanly alongside `wkruan/herdr-app-perforce` via a strictly read-only GPUI mod ([herdr-mod/RECIPE.md](herdr-mod/RECIPE.md)).
- **Workspace & Changelist Scoping:** Verifies `cwd` against `clientRoot` (Windows case-insensitive & POSIX-aware), flags `.p4config`/`P4CLIENT` drift fast (exit `2`), and binds idempotent numbered CLs per `(workspace, task_key)` ([docs/cli-reference.md](docs/cli-reference.md)).
- **Lock, Overlap & Reconcile Guardrails:** Cross-references `p4 opened -a`, `p4 fstat -Op`, `+l` exclusive locks, shelved CLs, and local workspaces (exit `3` on collision), and previews `p4 reconcile -n` while filtering build artifacts (`Intermediate/`, `Binaries/`, `Saved/`, `target/`, `*.pdb`) ([docs/workflows.md](docs/workflows.md)).
- **Active-Agent Turn Tracking:** Isolates single-turn edits inside long-lived multi-turn CLs via SQLite baselines (`px recent`, `px checkpoint`, `px record-edit`, `px file-diff --since-turn`) with bounded local retention (`PX_DISABLE_RECENT=1` to disable) ([docs/architecture.md](docs/architecture.md)).
- **Non-Destructive Handoff & Policy Approvals:** Shelves CLs without mutating worker edits, launches user-configured external review tools without shell interpolation (`settings.review_command` / `PX_REVIEW_CMD`), and gates `submit`, unguarded `sync`, bulk `reconcile`, and admin ops (exit `4`) behind a one-shot approval queue and hash-chained SQLite audit log ([docs/architecture.md](docs/architecture.md)).

## Documentation

| Category | Guide | What You'll Find |
| --- | --- | --- |
| **Tutorial** | [docs/getting-started.md](docs/getting-started.md) | 5-minute guided walkthrough for the local demo and real Helix Core workspaces |
| **How-To** | [docs/workflows.md](docs/workflows.md) | Playbooks for multi-agent CL scoping, turn review, shelve handoff, and approval triage |
| **Runbook** | [docs/troubleshooting.md](docs/troubleshooting.md) | Symptom-to-fix diagnostics for exit codes `2`/`3`/`4`, mod loading, turn tracking, and demo issues |
| **Reference** | [docs/cli-reference.md](docs/cli-reference.md) | Complete reference for all 22 `px` subcommands, flags, env vars, and TOML config keys |
| **Explanation** | [docs/architecture.md](docs/architecture.md) | System topology, SQLite schema, turn-tracking model, policy engine, and safety boundaries |
| **Herdr Mod** | [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md) | One-time zero-fork layout clone, hot-reload copy rules, and full GPUI keyboard shortcuts |
| **Enforcement** | [shims/README.md](shims/README.md) | Windows/POSIX `p4` PATH shims and Claude Code `PreToolUse` / `PostToolUse` / `Stop` hooks |
| **Pi Agent** | [pi-extension/README.md](pi-extension/README.md) | Pi auto-checkout, `+l` lock guard, and pre/post turn edit recording (`p4-herdr.ts`) |
| **Local Demo** | [demo/README.md](demo/README.md) | Self-contained local Helix Core `p4d` sandbox setup, flags, and seeded scenario inventory |
| **Agents & Repo** | [skills/p4-herdr/SKILL.md](skills/p4-herdr/SKILL.md) · [AGENTS.md](AGENTS.md) | Agent operational workflow skill and repository contributor invariants |

## Exit Codes

| Code | Meaning |
| ---: | --- |
| `0` | Clean / success |
| `1` | Operational / P4 / I/O error |
| `2` | Env drift, client root mismatch, or hard policy block |
| `3` | Server lock (`+l` / `otherLock`) or cross-workspace overlap detected |
| `4` | Human approval required / pending (`px approvals` -> `px approve <id>`) |

## Build & Test (Offline — No Live Helix Server Required)

```sh
cargo build --release
cargo test
for f in herdr-mod/mods/perforce-sidecar/*.js; do node --check "$f"; done
node --test tests/sidecar_js_tests.mjs
```

On Windows, `cargo build --release` produces a single self-contained `target\release\px.exe` with SQLite statically bundled (`rusqlite` `bundled` feature).

## Repo Layout

```text
├── AGENTS.md         # Repository invariants & offline verification guide for agents
├── Cargo.toml
├── config/           # Example workspaces.toml, policy.toml, and p4mcp-gateway.json
├── docs/             # Diátaxis documentation suite (getting-started, workflows, troubleshooting, cli-reference, architecture)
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
├── shims/            # Windows (.ps1/.cmd) & POSIX PATH shims + Claude Code hook templates
├── skills/           # Agent skill (`skills/p4-herdr/SKILL.md`)
├── pi-extension/     # Pi auto-checkout & lock-guard extension (`p4-herdr.ts`)
├── demo/             # One-command local Helix Core multi-workspace demo scripts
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
