# Zero-Fork Herdr App Mod Install Recipe (`perforce-sidecar`)

Following the exact zero-fork layout-cloning workflow pioneered by `wkruan/herdr-app-perforce`, this mod adds a **P4 Sidecar** panel alongside **Files**, **Changes**, and **Perforce** without modifying Herdr's core binaries or chrome.

## Capabilities (Strictly Read-Only)

### Multi-Workspace Tree & Filters (`All CLs`)
- **Collapsible Multi-Workspace Tree (`Workspace -> Pending CL -> File`)**: Queries `px tree --json` across every registered workspace with `worker` / `reviewer` role badges, `CL #N`, shelved file counts, `+l` lock / overlap / outdated / unresolved badges, and 5-pip `+added / −deleted` diffstat bars. Files touched in the active turn also display a WCAG 1.4.1 non-color **`T#N`** + clock badge.
- **Composable Multi-Facet Filters**: Combine a workspace filter strip with status, CL-kind, and action facets (**`Alerts`**, **`Overlaps`**, **`Locks`**, **`Outdated`**, **`Unresolved`**, **`Binary`**, **`Work`**, **`Review`**, **`Shelved`**, **`Default`**, **`Edit`**, **`Add`**, **`Delete`**, **`Move/Int`**, plus a pinned **`Reset`** pill and `f` preset cycling).
- **Collapsible Alert Strip**: Surfaces active cross-workspace overlaps (click to jump directly to the file diff) and pending `px approvals` policy gates without crowding the tree.

### Active-Agent Turns, Tracking Marker & Recent Changes (`Turns | Track / Tracked | 5m | 15m | 1h`)
- **Mode Strip, Agent Picker & Checkpoint Health**: Displays a live **`Turns`** file-count badge (with animated working spinner), auto-latches onto the active Herdr agent terminal, and opens an interactive multi-agent picker (`g`) with **`Auto-latch active terminal`** unpinning and a dismissible amber **`Checkpoint err`** warning if `px checkpoint` fails.
- **Persistent Start/Clear Tracking Marker (`m` / `M`)**: Click **`Track`** (`m`) in the mode strip to pin an exact SQLite baseline snapshot of your workspace (`px checkpoint --event mark`) and accumulate all edits and turns from that instant forward—surviving mode switches, `Esc`, and Herdr restarts (blobs stay pinned against pruning while active). Use **`Reset`** to restart the baseline from now, or **`Clear`** (`M`) to stop tracking and remove the marker. In the inline **Turn Timeline**, turns occurring since the active marker carry a **`Tracked`** badge.
- **Workspace & CL Pre-Filters**: Narrow recent/turn views via the **Recent Scope Strip** (`Auto`, `All WS`, workspace pills, `All CLs`, CL facet pills, **`Reset`**), cycle workspace scope with `W` (**`Auto / All / Active`**), or open the **CL Scope Picker** with `L` (`All CLs`, `default CL`, `CL #N`, `Unopened (local)`, **`Reset workspace & CL scope`**).
- **Inline Collapsible Turn Timeline & Multi-Turn Ranges (`T` / `R`)**: Clicking the bordered turn combobox or pressing `T` in **Turns** mode expands a virtualized **Turn Timeline** directly above the file list (stays open while auditioning turns; pressing `T` in `All CLs` opens the quick Turn History popup without leaving `All CLs`). Every turn row previews its top touched filenames, `+added / −deleted` diffstat pips, CL, relative timestamp, and reviewed progress (`✓`), with a persisted **`Hide 0f`** toggle for empty turns. Compare cumulative multi-turn spans (`Turns #A–#B` or `Since #N → Latest`) via **`Range`** (`R`), **`Since #N →`**, **`Since reviewed`**, or right-clicking any turn row. Step turns with `,` / `.` and jump back with **`Latest`** (`0`).
- **CL-Grouped Turn Lists, Risk Continuity & Review Progress**: Groups multi-CL turns under clickable `(workspace, CL)` headers with file counts and `+added / −deleted` chips (keyboard stepping skips headers), preserves P4 risk badges and `CL #N` / `default` / `unopened` pills (including hook-tracked files from `shims/hooks/claude-recent-hooks.json` and `pi-extension/p4-herdr.ts`), supports turn sorting (`o`: **`Alerts/Recent`** → **`CL / Path`** → **`Largest Δ`**), and persists per-host reviewed checkmarks (`v`) with `reviewed/total` progress.
- **Clean Escape Hatch**: Set `PX_DISABLE_RECENT=1` (or `settings.recent_tracking_enabled = false`) to disable recent/turn tracking without affecting standard **All CLs** browsing.

### Diff Inspection, Provenance & Accessibility
- **Diff Basis & Provenance Bar (`d`)**: Toggle between **`Δ Turn #N`** (or **`Tracked`** marker / multi-turn range / rolling window delta) and **`P4 Have`** / **`Full File`**. The provenance bar reports exact baseline origin (**`Turn snapshot`**, **`Marker snapshot`**, **`Prior snapshot`**, **`Pre-edit hook`**, **`New file`**, or amber **`P4 have fallback`**) plus turn/range/marker state (**`Tracked · Nt`** / **`Range · Nt`** / **`Range · Nt · frozen`** / **`Historical · frozen at turn end`** / **`Live · working`** / **`Blocked`**), with one-click basis switching on empty deltas.
- **Paired Word Diffs & Syntax Highlighting**: `diff-engine.js` pairs consecutive `-`/`+` edits via bounded LCS (suppressing noisy speckling) over a single-pass syntax highlighter (C++/Unreal, Rust, JS/TS, Python, JSON, INI/TOML/YAML, Shell).
- **Inline Viewer & Wide Diff Pane (`Enter`)**: Inspect virtualized unified diffs inline (`Hunk i/N`, tall-split toggle), or open the full-width **`Unified | Split`** pane (`u` / `s`) with dual line gutters, cross-file stepping (`j` / `k`), synced reviewed toggling (`v`), and rich metadata cards for binary/locked/unchanged files.
- **Synced CVD-Safe Palette & Assets**: Toggle the Blue/Amber CVD-safe palette (`c`) synced live across both views (`shared("perforce-sidecar.prefs")` + `localStorage`), backed by **6 JS modules** (`main.js`, `panel.js`, `diff.js`, `px.js`, `recent.js`, `diff-engine.js`), `mod.json`, and **22 Lucide SVG icons**.

### Context Menus & External Review Launch
- **From `All CLs`**: Right-click a workspace for **`Inspect turns for workspace <name>`** (plus client/root copy), a changelist for **`Inspect turns for CL #<N>`** / **`Inspect turns for default CL`**, copy CL/description/`px review` command, and **`Open CL #<N> in review tool`** / **`Open default CL in review tool`** (when `settings.review_command` or `PX_REVIEW_CMD` is configured), or a file row for **`Open wide diff pane`**, **`Copy depot path`**, **`Copy local path`**, and **`Copy client (<p4client>)`**.
- **From `Turns` / `Recent`**: Right-click a file for **`Open wide diff pane`**, **`Reveal in All CLs`**, **`Mark as reviewed` / `Unmark reviewed`** (`v`), and depot/relative/local path or client copy actions. Right-click any turn row in the inline **Turn Timeline** for **`Inspect Turn #N only`**, **`Compare Turn #N → Latest`**, **`Compare Turns #A–#B`**, and **`Copy px recent command`**.

## Keyboard Shortcuts

### Sidecar Panel (`panel.js`)

#### Navigation

| Key | Action |
| --- | --- |
| `↓` / `↑` or `j` / `k` | Next / previous file (loads inline diff) |
| `Home` / `End` | Jump to the first / last visible file |
| `←` / `→` or `h` / `l` | Fold / unfold the active changelist or workspace |
| `Enter` | Open or focus the wide diff pane |
| `Esc` | Unwinds in stages: `Cancel range pick` → `Close turn timeline` → `Exit turn range` → `Close diff` → `Clear scope` → `All CLs` → `Clear filters` |

#### Recent & Turn History

| Key | Action |
| --- | --- |
| `t` | Toggle between **Turns** and **All CLs** mode |
| `m` / `M` | Start or view **Tracked** marker diff (`m`); clear active marker or start if none (`M`) |
| `T` | Toggle the inline **Turn Timeline** (in **Turns** mode) or open the **Turn History Picker** (from `All CLs`) |
| `R` | Toggle **Turn Range** compare mode (`Turns #A–#B`) in **Turns** mode |
| `L` | Open the **CL Scope Picker** (in recent modes) |
| `W` | Cycle workspace scope (**`Auto` / `All` / `Active`**) in recent modes |
| `g` | Open the **Agent Picker** |
| `,` / `.` | Step to older / newer agent turn |
| `0` | Jump to the latest turn |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn/window delta) and **`P4 Have`** / **`Full File`** |
| `o` | Cycle recent file sort order (`Alerts/Recent` → `CL / Path` → `Largest Δ`) |
| `v` | Mark / unmark the selected file as reviewed (persisted per host, in recent modes) |

#### Diff, Alerts & Display

| Key | Action |
| --- | --- |
| `[` / `]` or `p` / `n` | Jump to previous / next diff hunk |
| `a` / `A` | Jump to next / previous alert file (overlap, lock, outdated, or unresolved) |
| `f` | Cycle filter presets (`All` → `Alerts` → `Overlaps` → `Work` → `Review` → `Shelved`, or reset custom filters to `All`) |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `r` | Manually refresh all registered workspaces |
| `?` | Show the keyboard shortcuts overlay |

### Wide Diff Pane (`diff.js`)

#### Navigation

| Key | Action |
| --- | --- |
| `[` / `]` or `p` / `n` | Jump to previous / next diff hunk |
| `j` / `k` | Step to next / previous file in the active sidecar list |
| `,` / `.` | Step to older / newer agent turn |
| `0` | Jump back to the latest single turn |

#### Diff & Review

| Key | Action |
| --- | --- |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn/window delta) and **`P4 Have`** / **`Full File`** |
| `u` / `s` | Switch to Unified (`u`) or Side-by-side Split (`s`) diff view |
| `v` | Mark / unmark the active file as reviewed (in recent modes) |

#### Display & Refresh

| Key | Action |
| --- | --- |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `r` | Refresh the active file diff |
| `?` | Show the keyboard shortcuts overlay |

## Install / Hot-Reload

**Fastest (One-Command Installer)** — builds `px`, installs it (`%LOCALAPPDATA%\px\bin` + User `PATH` on Windows; `~/.local/bin/px` on macOS/Linux—add `~/.local/bin` to your shell `PATH` if prompted), copies all 6 JS modules + `mod.json` + all 22 `*.svg` icons cleanly into Herdr's mods folder (no symlinks), and runs `herdr-app check`:
- **Windows (PowerShell)**: `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1`
- **macOS / Linux**: `./scripts/install_herdr_mod.sh`

**Manual Steps (or first-time Herdr layout wiring)**:

1. Copy the entire `herdr-mod/mods/perforce-sidecar` directory — including all 6 JS modules (`main.js`, `panel.js`, `diff.js`, `px.js`, `recent.js`, `diff-engine.js`), `mod.json`, and all 22 `*.svg` icons — into:
   - macOS/Linux: `~/.config/herdr-app/mods/perforce-sidecar`
   - Windows: `%USERPROFILE%\.config\herdr-app\mods\perforce-sidecar`
   > Note: Herdr's hot reload does not follow symlinks or Windows junctions; copy the directory directly. Ensure the rebuilt `px` binary (with `px tree`, `px file-diff`, `px recent`, and `px checkpoint`) is on `PATH`.
2. Clone your layout and tab bar (or extend your existing `main-perforce` clone):
   ```sh
   herdr-app do mod.clone '{"name":"tabs","as":"tabs-p4-sidecar"}'
   herdr-app do layout.clone '{"name":"main","as":"main-p4-sidecar"}'
   ```
3. Add `"perforce-sidecar"` to `mods/tabs-p4-sidecar/main.js` and append to `panel-body` in `layouts/main-p4-sidecar.json`:
   ```json
   { "id": "perforce-sidecar", "type": "block", "content": { "mod": "perforce-sidecar" } }
   ```
4. Validate and activate:
   ```sh
   herdr-app check ~/.config/herdr-app/mods/perforce-sidecar
   herdr-app do layout.switch '{"name":"main-p4-sidecar"}'
   ```

## Local Verification

Run the syntax check, zero-dependency JS diff/audit suite, and Rust test suite from the repository root:

```sh
for f in herdr-mod/mods/perforce-sidecar/*.js; do node --check "$f"; done
node --test tests/sidecar_js_tests.mjs
cargo test
```

## Pairing with `wkruan/herdr-app-perforce`

Both mods coexist cleanly:
- **`wkruan/herdr-app-perforce`** renders the deep P4V-style pending changelist file list and wide diff pane for the focused space's single client.
- **`perforce-sidecar` (`px`)** surfaces **multi-workspace** change & diff inspection across every registered P4 client simultaneously, along with claimed CL bindings per Herdr terminal (`HC_TERMINAL_ID`), cross-workspace `+l` lock/overlap alerts, and human-in-the-loop policy approval queues.

## Related Docs

- [README](../README.md) — project overview, architecture, and quickstart
- [Getting Started](../docs/getting-started.md) — installation, workspace registration, and Herdr/agent hook setup
- [Workflows](../docs/workflows.md) — multi-agent CL claims, turn review, lock/overlap safety, and review handoff
- [CLI Reference](../docs/cli-reference.md) — complete `px` subcommand, flag, and JSON output reference
- [Troubleshooting](../docs/troubleshooting.md) — diagnosing `p4`, `px`, checkpoint/hook, and Herdr mod issues
