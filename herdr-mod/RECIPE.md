# Zero-Fork Herdr App Mod Install Recipe (`perforce-sidecar`)

Following the exact zero-fork layout-cloning workflow pioneered by `wkruan/herdr-app-perforce`, this mod adds a **P4 Sidecar** panel alongside **Files**, **Changes**, and **Perforce** without modifying Herdr's core binaries or chrome.

## Capabilities (Strictly Read-Only)

- **Multi-Workspace Collapsible Tree (`Workspace -> Pending CL -> File`)**: Queries `px tree --json` across **all** registered Perforce workspaces (`worker` and `reviewer` role badges, `CL #N`, shelved file counts, `+l` lock/overlap/outdated/unresolved badges, and 5-pip `+added / −deleted` diffstat bars).
- **Active-Agent Recent & Last-Turn Changes (`All CLs | Last Turn | 5m | 15m | 1h`)**: Switch from the full pending-CL tree to recency-scoped change inspection powered by `px recent --json` and `px file-diff --since-turn/--since-ms`. Latches onto the active Herdr agent terminal (with quick agent cycling across multiple active terminals), lets you step across turn history with **`◀ Turn #N ▶`**, toggles between **`Δ Turn #N`** (isolated turn delta) and **`P4 Have`** (full cumulative diff vs depot have revision) in both the inline viewer and the wide diff pane, and surfaces **`unopened`** badges for files edited via hooks (`shims/hooks/claude-recent-hooks.json` or `pi-extension/p4-herdr.ts`) that are not yet opened in Perforce. Set `PX_DISABLE_RECENT=1` (or `settings.recent_tracking_enabled = false`) to disable recent/turn tracking without affecting standard CL browsing.
- **Quick Filters & Collapsible Alert Strip**: Compact filter pills (`All`, `Alerts`, `Workers`, `Reviewers`) plus a collapsible consolidated alert strip that surfaces active cross-workspace overlaps and pending `px approvals` policy gates without crowding the tree.
- **Paired Intra-Line Word Diffs & Syntax Highlighting**: `diff-engine.js` pairs consecutive `-`/`+` edits using bounded LCS to highlight exact changed tokens (while suppressing noisy low-similarity speckling) layered over a lightweight single-pass syntax highlighter (C++/Unreal, Rust, JS/TS, Python, JSON, INI/TOML/YAML, Shell).
- **Inline Diff Viewer & Wide Diff Pane (`{ view: "diff", space }`)**: Click any file to inspect its virtualized unified diff inline with hunk jump navigation (`Hunk i/N`) and a tall-split toggle, or press `Enter` / click **Expand** to open a full-width right pane following `shared("perforce-sidecar.selection")`. The wide pane adds a persisted **Unified / Split** side-by-side view toggle, dual line-number gutters, and rich metadata cards for binary/locked/unchanged files.
- **Synced Colorblind-Safe (CVD) Palette & Lucide SVG Icons**: Toggle the Blue/Amber CVD-safe palette from either the sidecar header or the wide diff toolbar — the setting syncs live across both views via `shared("perforce-sidecar.prefs")` and `localStorage`, paired with crisp Lucide SVG icons throughout.
- **External Review Tool Launch**: Right-click any changelist row to copy its CL number, description, or `px review` command — and when `settings.review_command` (or `PX_REVIEW_CMD`) is configured, click **Open CL #N in review tool** directly from the context menu.

## Keyboard Shortcuts

### Sidecar Panel (`panel.js`)

| Key | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move across visible files and load their inline diff |
| `Home` / `End` | Jump to the first or last visible file |
| `←` / `→` or `h` / `l` | Fold / unfold the active changelist or workspace |
| `[` / `]` or `p` / `n` | Jump to previous / next diff hunk |
| `t` | Toggle between **Last Turn** and **All CLs** mode |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn delta) and **`P4 Have`** |
| `,` / `.` | Step to older / newer turn (`◀ Turn #N ▶`) in recent mode |
| `f` | Cycle quick filter (`All` → `Alerts` → `Workers` → `Reviewers`) |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `Enter` | Open or focus the wide diff pane |
| `Esc` | Two-stage escape: close the inline diff viewer first; press again to exit recent mode back to **All CLs** (or reset active filter to `All`) |
| `r` | Manually refresh all registered workspaces |

### Wide Diff Pane (`diff.js`)

| Key | Action |
| --- | --- |
| `[` / `]` or `p` / `n` | Jump to previous / next diff hunk |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn delta) and **`P4 Have`** |
| `u` | Switch to Unified diff view |
| `s` | Switch to Side-by-side Split diff view |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `r` | Refresh the active file diff |

## Install / Hot-Reload

**Fastest (One-Command Installer)** — builds `px`, installs it onto `PATH`, copies all JS modules + `mod.json` + all 19 `*.svg` icons cleanly into Herdr's mods folder (no symlinks), and runs `herdr-app check`:
- **Windows (PowerShell)**: `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1`
- **macOS / Linux**: `./scripts/install_herdr_mod.sh`

**Manual Steps (or first-time Herdr layout wiring)**:

1. Copy the entire `herdr-mod/mods/perforce-sidecar` directory — including `main.js`, `panel.js`, `diff.js`, `px.js`, `recent.js`, `diff-engine.js`, `mod.json`, and all `*.svg` icons — into:
   - macOS/Linux: `~/.config/herdr-app/mods/perforce-sidecar`
   - Windows: `%USERPROFILE%\.config\herdr-app\mods\perforce-sidecar`
   > Note: Herdr's hot reload does not follow symlinks or Windows junctions; copy the directory directly. Ensure the rebuilt `px` binary (with `px tree`, `px file-diff`, and `px recent`) is on `PATH`.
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
