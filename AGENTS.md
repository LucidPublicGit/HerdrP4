# HerdrP4 (`px`) Agent Guide

Repository-level rules for agents contributing to `HerdrP4` (`p4-herdr-sidecar`). Parent workspace rules in `../AGENTS.md` also apply.

## Offline Verification Commands

Run from the repository root (no live Helix Core server required):

```sh
cargo build --release
cargo test
for f in herdr-mod/mods/perforce-sidecar/*.js; do node --check "$f"; done
node --test tests/sidecar_js_tests.mjs
```

## Non-Negotiable Invariants

1. **Zero-fork Herdr boundary**
   - Never modify, patch, or vendor Herdr core binaries (`herdr-core` / `herdr-app`).
   - Keep `herdr-mod/mods/perforce-sidecar/` strictly **read-only** toward Perforce (query `px tree`, `px file-diff`, `px recent`, `px checkpoint`, and `px review`; never mutate depot or changelist state from the GPUI mod).
2. **Copy, never symlink Herdr mods**
   - Herdr's hot-reloader ignores symlinks and Windows junctions.
   - Always install or sync the mod via `./scripts/install_herdr_mod.sh` (macOS/Linux) or `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1` (Windows).
3. **Cross-platform Windows-first parity**
   - Preserve both Windows (PowerShell/CMD) and macOS/Linux behavior across Rust CLI, shims, and installer/demo scripts.
   - Respect Windows case-insensitive vs. POSIX case-sensitive `clientRoot` path containment (`src/config.rs`).
   - Never introduce shell interpolation in `settings.review_command` / `PX_REVIEW_CMD` execution; expand placeholders directly into `argv`.
   - Keep SQLite statically bundled (`rusqlite` `bundled` feature) so `px` / `px.exe` remains a single binary.
4. **Safety, Perforce & Git hygiene**
   - **Public repo (`LucidPublicGit`)**: Commit as `LucidPublicGit`. For `gh` commands use the account-routing wrapper or `GH_TOKEN=$(gh auth token --user LucidPublicGit)` per command; never switch the global active `gh` account and never attach a self-hosted runner to this public repo.
   - **Never stage or commit** `.demo-runtime/`, `.tools/`, `*.db`, `*.db-wal`, `*.db-shm`, `.env`, `.env.*`, `.p4config`, `.p4tickets`, `.p4trust`, or real local `config/workspaces.toml`, `config/policy.toml`, `config/p4mcp-gateway.json`.
   - **Never run live destructive Perforce commands** outside `.demo-runtime/`. Keep tests offline via `P4Runner` mocks and fixtures in `tests/fixtures/`.

## Documentation Pointers

- [README.md](README.md) — Quick start, one-command local demo, exit codes, and repo layout
- [docs/architecture.md](docs/architecture.md) — Module architecture, SQLite schema, turn tracking, and policy guard design
- [docs/cli-reference.md](docs/cli-reference.md) — Complete `px` subcommands, flags, config keys, and environment variables
- [herdr-mod/RECIPE.md](herdr-mod/RECIPE.md) — Herdr App GPUI mod install, layout cloning, and keyboard shortcuts
- [skills/p4-herdr/SKILL.md](skills/p4-herdr/SKILL.md) — On-demand agent skill for Perforce workflows inside Herdr panes
