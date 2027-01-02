# HerdrP4 Live Local Perforce Demo (`demo/`)

A self-contained local Helix Core (`p4d`) sandbox that spins up **4 real Perforce workspaces**, pending changelists, a cross-workspace text overlap, a `+l` exclusive binary lock, tracked multi-turn agent edits, policy approval gates, and both the **HTML Companion Workbench** and **Herdr App P4 Sidecar** view — with zero external Helix server required.

## Prerequisites

1. **Helix Core CLI & Server (`p4` and `p4d`):**
   - Download the official Perforce [Helix Command-Line Client (`p4`)](https://www.perforce.com/downloads/helix-command-line-client-p4) and [Helix Core Server (`p4d`)](https://www.perforce.com/downloads/helix-core-p4d) for your OS.
   - Place the binaries in `.tools/perforce/p4` & `.tools/perforce/p4d` (macOS/Linux; run `chmod +x .tools/perforce/p4 .tools/perforce/p4d`) or `.tools\perforce\p4.exe` & `.tools\perforce\p4d.exe` (Windows).
   - Or point `PX_P4_BIN` and `PX_P4D_BIN` to existing installations on your machine.
2. **Rust toolchain (`cargo`):** Required only if `target/release/px` (or `target/debug/px`) has not been built yet.
3. **Python 3 (`python3`):** Used by `demo/setup_demo.sh` on macOS/Linux to parse JSON CL and turn IDs.

Optional environment overrides: `PX_DEMO_PORT` (default `127.0.0.1:16667`), `PX_DEMO_PASS` (default ephemeral localhost-only `LocalDemo#2026!`), `PX_BIN`.

## One-Command Launch, Fast Refresh & Cleanup

### Windows (PowerShell)

```powershell
# Full launch: build px.exe, sync Herdr mod, seed live p4d demo, open HTML Workbench
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1

# Fast-refresh HTML Workbench against an already-running demo p4d
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1 -RefreshOnly

# Force cargo release rebuild; optionally skip browser launch or Herdr mod install
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1 -Rebuild -NoBrowser -SkipModInstall

# Stop local p4d and delete .demo-runtime\
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\cleanup_demo.ps1
```

### macOS / Linux (Bash)

```sh
# Full launch: build px, sync Herdr mod, seed live p4d demo, open HTML Workbench
./demo/open_demo.sh

# Fast-refresh HTML Workbench against an already-running demo p4d
./demo/open_demo.sh --refresh-only

# Force cargo release rebuild; optionally skip browser launch or Herdr mod install
./demo/open_demo.sh --rebuild --no-browser --skip-mod-install

# Stop local p4d and delete .demo-runtime/
./demo/cleanup_demo.sh
```

### `open_demo` Flag Summary

| PowerShell (`open_demo.ps1`) | Bash (`open_demo.sh`) | Behavior |
| --- | --- | --- |
| `-RefreshOnly` | `--refresh-only` | Re-renders `.demo-runtime/dashboard.html` from the running demo `p4d` + SQLite DB without reseeding. |
| `-Rebuild` | `--rebuild` | Forces `cargo build --release` (and passes rebuild through to `install_herdr_mod`). |
| `-NoBrowser` | `--no-browser` | Generates `.demo-runtime/dashboard.html` without opening it in the default browser. |
| `-SkipModInstall` | `--skip-mod-install` | Skips syncing `herdr-mod/mods/perforce-sidecar` into Herdr App's mods directory. |

## What the Demo Seeds

Everything lives inside `.demo-runtime/` (SQLite DB at `.demo-runtime/px-state.db`, `p4d` on `127.0.0.1:16667`, depot `//depot/Game/...`):

| Workspace (`id`) | User & Role | Agent / Terminal | Seeded CL, Files & Demo Scenarios |
| --- | --- | --- | --- |
| `agent-combat` (`ws-agent-combat`) | `alex` · `worker` | `claude-code` · `t1` (`game-dev`) | Claimed CL (`feat-dash-ability`) editing `Game/Source/Player/PlayerCharacter.h`, `PlayerCharacter.cpp`, `Game/Source/Weapons/Weapon.cpp`, and adding `Game/Source/Player/Abilities/DashAbility.cpp`. Records **2 turns** (`Turn 1` dash scaffold, `Turn 2` cooldown/stamina polish + unopened tracked `Game/Source/Player/DashTuning.h`). Also plants ignored build outputs (`Intermediate/.../Game.obj`, `Binaries/.../GameEditor.pdb`, `Saved/Logs/Game.log`) for `px reconcile-preview`, and shelves/hands off its CL to `ws-review-lead`. |
| `agent-weapons` (`ws-agent-weapons`) | `alex` · `worker` | `codex` · `t2` (`game-dev`) | Claimed CL (`fix-partial-reload`) editing `Game/Source/Weapons/Weapon.cpp` (**cross-workspace text overlap** with `agent-combat`) and `Game/Config/DefaultGame.ini`. Records **1 turn** (`t2`). Also queues **2 pending policy approvals** during `run_demo` (`p4 submit` and unguarded `p4 sync`, exit `4`). |
| `lighting` (`ws-lighting`) | `maya` · `worker` | `lighting-agent` · `t3` (`game-dev`) | Claimed CL (`arena-lighting-pass`) holding an **exclusive `+l` binary lock** on `Game/Content/Maps/Arena.umap`, shelved for review. Records **1 turn** (`t3`). |
| `review-lead` (`ws-review-lead`) | `alex` · `reviewer` | — | Clean reviewer workspace receiving the non-destructive `px shelve-handoff --execute` unshelve of `agent-combat`'s CL. |

## Guided 2-Minute Interactive Tour

### 1. HTML Companion Workbench (`.demo-runtime/dashboard.html`)

Opened automatically by `open_demo` (unless `--no-browser` / `-NoBrowser` is passed):

1. Inspect the top **KPI alert pills** (overlaps & pending gates) and open the bottom **Guardrails** drawer to jump to the **`Weapon.cpp` overlap**, the **`Arena.umap` `+l` lock**, and the **2 pending approvals** queued for `agent-weapons`.
2. Navigate files with `j` / `k` (or `↑` / `↓`), search with `/`, jump between alert files with `a` / `A`, and cycle quick filter presets with `f`.
3. Press `u` / `s` to toggle **Unified** vs. **Split** side-by-side diffs, `[` / `]` to jump hunks, and `c` to toggle the **colorblind-safe (CVD Blue/Amber)** palette.

### 2. Herdr App P4 Sidecar (Live Demo DB)

Point a Herdr terminal pane at the live demo SQLite database and enter `agent-combat`:

**macOS / Linux**
```sh
export PX_DB="$PWD/.demo-runtime/px-state.db"
# If `p4` lives in .tools/perforce/ rather than global PATH, also export:
export PX_P4_BIN="$PWD/.tools/perforce/p4"
cd .demo-runtime/workspaces/agent-combat
```

**Windows (PowerShell)**
```powershell
$env:PX_DB = "$PWD\.demo-runtime\px-state.db"
# If `p4.exe` lives in .tools\perforce\ rather than global PATH, also set:
$env:PX_P4_BIN = "$PWD\.tools\perforce\p4.exe"
Set-Location .\.demo-runtime\workspaces\agent-combat
```

Then focus the **P4 Sidecar** panel in Herdr and try:

| Key | What to Look For |
| --- | --- |
| `t` | Switch from **All CLs** into **Last Turn** (`agent-combat` Turn 2, including unopened `DashTuning.h`). |
| `W` | Cycle workspace scope (`Auto` / `All` / `Active`) to isolate `agent-combat` or compare across `agent-weapons` and `lighting`. |
| `L` | Open the **CL Scope Picker** to filter recent edits to a specific CL, `default`, or `unopened`. |
| `T` | Open the **Turn History Picker** to inspect Turn 1 vs. Turn 2 with `+added/-deleted` deltas. |
| `,` / `.` | Step backward / forward between Turn 1 and Turn 2 (`0` jumps back to latest). |
| `d` | Select `PlayerCharacter.h` and toggle between **`Δ Turn #2`** (isolated Turn 2 cooldown/stamina edits) and **`P4 Have`** (full CL diff against depot rev #1). |
| `Enter` | Open or focus the full-width **Wide Diff Pane**. |
| `u` / `s` | Switch between **Unified** and **Split** side-by-side view in the wide diff pane. |
| `c` | Toggle the synced **CVD Blue/Amber** diff palette across both sidecar and wide diff pane. |

## Script Inventory

| Script | Platform | Role |
| --- | --- | --- |
| `demo/open_demo.ps1` | Windows (PowerShell) | One-command launcher: builds `px.exe`, syncs Herdr mod, runs/refreshes demo, opens HTML Workbench. |
| `demo/open_demo.sh` | macOS / Linux (Bash) | POSIX equivalent of `open_demo.ps1`. |
| `demo/setup_demo.ps1` | Windows (PowerShell) | Starts local `p4d.exe`, seeds users/depot/4 workspaces/CLs/locks/turns, runs initial `px watch --once`. |
| `demo/setup_demo.sh` | macOS / Linux (Bash) | POSIX equivalent of `setup_demo.ps1`. |
| `demo/run_demo.ps1` | Windows (PowerShell) | Runs the 12-step CLI walkthrough (`env`, drift check, `claim-cl`, `check-locks`, `reconcile-preview`, `revert-unchanged`, `guard`, `shelve-handoff`, `diff`, `recent`/`file-diff`, `status`/`prompt`, `snapshot-html`). |
| `demo/run_demo.sh` | macOS / Linux (Bash) | POSIX equivalent of `run_demo.ps1`. |
| `demo/cleanup_demo.ps1` | Windows (PowerShell) | Stops demo `p4d.exe` and deletes `.demo-runtime\`. |
| `demo/cleanup_demo.sh` | macOS / Linux (Bash) | Stops demo `p4d` and deletes `.demo-runtime/`. |
| `demo/open_herdr_wezterm.ps1` | Windows (PowerShell) | Launches WezTerm (`C:\Program Files\WezTerm\wezterm-gui.exe`) with `HERDR_DEMO=1` for a 2×2 workspace grid + `px watch` tab. |

## Related Documentation

- [Project Overview & Quick Start](../README.md)
- [Herdr App P4 Sidecar Mod Recipe](../herdr-mod/RECIPE.md)
- [Daily Workflows & Multi-Agent Patterns](../docs/workflows.md)
- [Troubleshooting](../docs/troubleshooting.md)
