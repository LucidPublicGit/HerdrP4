# `px` (`p4-herdr-sidecar`) — Zero-Fork Perforce Sidecar Addon for Herdr

An isolated, Windows-first (cross-platform Rust single-binary) Perforce sidecar addon that integrates with **Herdr** *without forking Herdr*.

Designed for parallel coding agents (Claude Code, Codex, Pi, OpenCode) operating across multiple synchronized Perforce client workspaces inside Herdr panes.

## Key Capabilities
- **Zero-Fork Herdr Integration:** Reads Herdr runtime environment (`HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, `HC_SESSION`), optionally probes `hc ls --json`, and ships a companion read-only GPUI Herdr mod (`herdr-mod/mods/perforce-sidecar/`) extending the layout-clone pattern from [`wkruan/herdr-app-perforce`](https://github.com/wkruan/herdr-app-perforce).
- **Workspace & Env Guard (`px init`, `px env`):** Registers workspaces in embedded SQLite, verifies `cwd` against `clientRoot` (Windows case-insensitive & POSIX-aware), flags `.p4config` / `P4CLIENT` drift fast (exit `2`), and probes Helix Core 2026.1+ P4 MCP Server compatibility.
- **Idempotent Changelist Scoping (`px claim-cl`, `px status`, `px revert-unchanged`):** Creates or reuses a dedicated numbered pending CL per `(workspace, task_key)` instead of leaving edits in `default`.
- **Cross-Workspace Lock & Overlap Guardrails (`px check-locks`, `px reconcile-preview`):** Cross-references `p4 opened -a`, `p4 fstat -Op`, `+l` exclusive locks, shelved CLs, and registered local workspaces (exit `3` on collision). Previews `p4 reconcile -n` without depot mutation while filtering generated build outputs (`Intermediate/`, `Binaries/`, `Saved/`, `target/`, `*.pdb`, etc.).
- **Diff, External Review Hook & Non-Destructive Shelve Handoff (`px diff`, `px review`, `px shelve-handoff`):** Emits `p4 describe -du` / `p4 diff -du`, launches P4V / P4Merge / VS Code, or invokes any user-configured external review command template (`settings.review_command` / `PX_REVIEW_CMD` with `{cl}`, `{client}`, `{port}`, `{user}`, `{root}`, `{workspace}`, `{shelved}`, `{diff_file}` placeholders — no shell interpolation). Shelves worker CLs without mutating active edits and prints or executes unshelve handoffs into a designated reviewer workspace.
- **Policy Guard & Human-in-the-Loop Approvals (`px guard`, `px approvals`, `px approve`, `px deny`):** Inspired by [`agent-sidecar`](https://github.com/agent-sidecar/agent-sidecar) and [`perforce/p4mcp-server`](https://github.com/perforce/p4mcp-server). Blocks autonomous `p4 submit`, unguarded `p4 sync`, bulk `p4 reconcile`, and destructive admin ops (exit `4`) with a one-shot approval queue and SHA-256 hash-chained SQLite audit trail. Includes Windows PowerShell/CMD & POSIX `PATH` shims (`shims/`) and Claude Code `PreToolUse` hook templates.
- **Throttled Watcher & Companion Surfaces (`px watch`, `px prompt`, `px snapshot-html`):** Low-frequency (`>= 5s`) workspace-scoped polling, compact prompt emitter, and live self-contained HTML status/diff dashboard.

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
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\setup_demo.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\run_demo.ps1
# Open the live HTML dashboard:
Start-Process .\.demo-runtime\dashboard.html
# Clean up when finished:
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\cleanup_demo.ps1
```

### macOS / Linux (Bash)
```sh
./demo/setup_demo.sh
./demo/run_demo.sh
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
│   ├── store/        # SQLite bindings, overlap queries, approval queue, hash-chained audit
│   ├── watcher/      # throttled workspace polling & Herdr `hc` terminal probe
│   └── ui/           # prompt emitter, P4V/IDE diff launcher, live HTML dashboard generator
├── herdr-mod/        # Zero-fork Herdr App GPUI mod + RECIPE.md
├── shims/            # Windows (.ps1/.cmd) & POSIX PATH shims + PreToolUse hook templates
├── skills/           # Agent skill (`skills/p4-herdr/SKILL.md`)
├── demo/             # Real local Helix Core 2026.2 multi-workspace demo scripts
└── tests/            # Offline unit/integration tests + `-ztag` / `-Mj` fixtures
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

