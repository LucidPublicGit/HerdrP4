# Pi Extension for HerdrP4 (`p4-herdr.ts`)

Deterministic Perforce auto-checkout, lock-guard, and recent-change tracking extension for [Pi](https://pi.dev) agents running inside `px`-managed Herdr workspaces.

## What It Does

- **Fast no-op outside Perforce workspaces:** Walks upward from `ctx.cwd` looking for `.p4config` and skips immediately if none exists (or if the target file lies outside the registered workspace `root_path`).
- **Lock & overlap guard (`px check-locks`):**
  - Blocks `edit` / `write` tool calls when an exclusive `+l` or server lock is held by another workspace (exit `3` with exclusive collision).
  - Emits a warning notification for non-exclusive cross-workspace text overlaps.
- **Pre/post edit recent-change tracking (`px record-edit`):**
  - Before `edit` / `write`, calls `px record-edit --phase pre --path <file> --tool <tool> --agent pi --json`.
  - After a successful `tool_result`, calls `px record-edit --phase post --path <file> --tool <tool> --agent pi --json`.
  - Runs with a **3-second timeout** and **fails open** — a missing or older `px` binary never blocks Pi edits.
  - Tracks **both already-opened and unopened local files** so every Pi edit appears in Herdr's **`Last Turn`** view and `px recent` (even inside long-lived multi-turn CLs or before `p4 add`).
  - Disable anytime by setting `PX_DISABLE_RECENT=1` (also accepts `true` or `yes`, case-insensitive).
- **Automatic `p4 edit` / `p4 add` into the active CL:**
  - Before editing a tracked, unopened file, runs `p4 edit -c <active_cl> <file>` (or `p4 edit <file>` when no numbered CL is claimed).
  - After writing/editing a new or untracked file, runs `p4 add -c <active_cl> <file>` (or `p4 add <file>`).
  - Automatically skips build/generated paths: directories `.git`, `Binaries`, `Intermediate`, `Saved`, `DerivedDataCache`, `node_modules`, `target`; extensions `.pdb`, `.obj`, `.o`, `.log`, `.tmp`, `.swp`, `.pyc`; and files `.p4config`, `.p4ignore`.
- **Runtime toggle:** Use `/p4-auto on`, `/p4-auto off`, or `/p4-auto status` inside Pi.

## Prerequisites

1. **`px` on `PATH`** (built with `cargo build --release` or installed via `scripts/install_herdr_mod.*`).
2. **`p4` on `PATH`** — or set `PX_P4_BIN` to the real `p4` / `p4.exe` executable.
3. **Registered workspace + `.p4config`:** Run `px init` inside your Perforce client root and ensure a `.p4config` file exists in the workspace directory (or an ancestor directory).

## Install

### Windows (PowerShell)

```powershell
New-Item -ItemType Directory -Force "$HOME\.pi\agent\extensions" | Out-Null
Copy-Item ".\pi-extension\p4-herdr.ts" "$HOME\.pi\agent\extensions\p4-herdr.ts"

# Optional: also install the companion skill
New-Item -ItemType Directory -Force "$HOME\.pi\agent\skills\p4-herdr" | Out-Null
Copy-Item ".\skills\p4-herdr\SKILL.md" "$HOME\.pi\agent\skills\p4-herdr\SKILL.md"
```

### macOS / Linux (Bash)

```sh
mkdir -p ~/.pi/agent/extensions ~/.pi/agent/skills/p4-herdr
cp ./pi-extension/p4-herdr.ts ~/.pi/agent/extensions/p4-herdr.ts
cp ./skills/p4-herdr/SKILL.md ~/.pi/agent/skills/p4-herdr/SKILL.md
```

Then run `/reload` inside Pi (or restart Pi).

## Verify Setup

1. Launch Pi inside a registered Perforce workspace and run:
   ```text
   /p4-auto status
   ```
   Expected notification:
   ```text
   p4-herdr auto-checkout: ON (workspace=<name>, active_cl=<CL|default>)
   ```
   If you see `no registered px workspace in cwd`, check that `.p4config` is present and run `px init` + `px env --verify-server`.
2. After Pi makes an edit, verify that recent-change tracking recorded the snapshot:
   ```sh
   px recent --window last-turn
   ```

## Pairing with `px watch` & Herdr P4 Sidecar

The Pi extension and `px watch` complement each other without duplicating work:

- **`px watch`** streams Herdr `hc events` (`working` / `blocked` / `done`) to record agent turn boundaries (`agent_turns`) and keeps Perforce CL/lock caches fresh.
- **`p4-herdr.ts`** guards every Pi `edit`/`write` against exclusive `+l` locks, checks out/adds files into the workspace's active numbered CL, and captures exact pre/post file snapshots (`Pre-edit hook` baseline provenance) — including files that are already opened or not yet added to Perforce.
- **Herdr App P4 Sidecar** combines both streams so pressing `t` (**Last Turn**) and `d` (**`Δ Turn #N`** vs **`P4 Have`**) isolates exactly what Pi changed during the current or previous turn.
- **Composing with `shims/` on `PATH`:** `p4-herdr.ts` calls `PX_P4_BIN || "p4"` directly for `fstat`/`edit`/`add` and already checks locks via `px check-locks` before writes. Keeping `PX_P4_BIN` set to the real `p4` binary lets `p4-herdr.ts` bypass redundant shim overhead while `shims/` still gates raw shell `p4` commands.

## Related Documentation

- [Daily Workflows & Multi-Agent Patterns](../docs/workflows.md)
- [Troubleshooting (Extensions, Locks & Recent Tracking)](../docs/troubleshooting.md)
- [Herdr App P4 Sidecar Mod Recipe](../herdr-mod/RECIPE.md)
