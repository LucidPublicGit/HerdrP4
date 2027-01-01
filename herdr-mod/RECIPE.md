# Zero-Fork Herdr App Mod Install Recipe (`perforce-sidecar`)

Following the exact zero-fork layout-cloning workflow pioneered by `wkruan/herdr-app-perforce`, this mod adds a **P4 Sidecar** panel alongside **Files**, **Changes**, and **Perforce** without modifying Herdr's core binaries or chrome.

## Capabilities (Strictly Read-Only)

- **Multi-Workspace Collapsible Tree (`Workspace -> Pending CL -> File`)**: Queries `px tree --json` across **all** registered Perforce workspaces (`worker` and `reviewer` role badges, `CL #N`, shelved file counts, `+l` lock/overlap/outdated/unresolved badges, and 5-pip `+added / −deleted` diffstat bars).
- **Active-Agent Recent & Last-Turn Changes (`All CLs | Last Turn | 5m | 15m | 1h`)**: Switch from the full pending-CL tree to recency-scoped change inspection powered by `px recent --json`, `px checkpoint`, and `px file-diff --since-turn/--since-ms`.
  - **Mode Strip, Multi-Agent Picker & Checkpoint Health**: Shows a live **`Last Turn`** file-count badge (and animated working spinner), latches onto the active Herdr agent terminal, and opens an interactive multi-agent picker (`g`) with **`Auto-latch active terminal`** unpinning and a dismissible amber checkpoint health warning if `px checkpoint` fails. Switching modes or stepping turns preserves selection continuity with automatic first-file selection.
  - **Turn History Picker & Stepping**: Step across recorded turns with the previous/next turn chevron buttons (`chevron-left` / `chevron-right`, or `,` / `.`), click the turn label (or press `T`) to open the interactive **Turn History Picker**, track your slot via the position indicator (e.g., `2/5`) and **`Historical`** badge, and return immediately via the one-click **`Latest`** button (`0`).
  - **Diff Basis & Provenance Bar**: Toggle between **`Δ Turn #N`** (or rolling window delta) and **`P4 Have`** / **`Full File`** in both the inline viewer and wide diff pane. A dedicated provenance bar reports honest baseline provenance (**`Turn snapshot`**, **`Prior snapshot`**, **`Pre-edit hook`**, **`New file`**, amber **`P4 have fallback`** warning, plus **`Historical · frozen at turn end`** / **`Live · working`** / **`Blocked`**), paired with guided one-click empty-state basis switching when a basis has no delta.
  - **P4 Risk Continuity, Sorting & Review Progress**: Recent rows carry full P4 risk badges (**overlaps**, **locks**, **outdated**, **unresolved**), **`CL #N`** / **`default`** / **`unopened`** pills (for hook-tracked files from `shims/hooks/claude-recent-hooks.json` or `pi-extension/p4-herdr.ts`), workspace pills when edits span multiple workspaces, relative timestamps, persisted per-host reviewed checkmarks (`v`) with `reviewed/total` progress, and turn file sorting (**`Alerts/Recent`**, **`CL / Path`**, **`Largest Δ`** via `o`). Files touched in the active turn also display a WCAG 1.4.1 non-color **`T#N`** + clock badge inside the **All CLs** tree, and right-clicking a recent file offers **`Reveal in All CLs`**.
  - Set `PX_DISABLE_RECENT=1` (or `settings.recent_tracking_enabled = false`) to disable recent/turn tracking without affecting standard CL browsing.
- **Composable Multi-Facet Filters & Collapsible Alert Strip**: In **All CLs** mode, combine a workspace filter strip with status, changelist-kind, and action facets (**`Alerts`**, **`Overlaps`**, **`Locks`**, **`Outdated`**, **`Unresolved`**, **`Binary`**, **`Work`**, **`Review`**, **`Shelved`**, **`Default`**, **`Edit`**, **`Add`**, **`Delete`**, **`Move/Int`**, plus a pinned **`Reset`** pill and `f` preset cycling). A collapsible consolidated alert strip surfaces active cross-workspace overlaps (click to jump directly to the file diff) and pending `px approvals` policy gates without crowding the tree.
- **Paired Intra-Line Word Diffs & Syntax Highlighting**: `diff-engine.js` pairs consecutive `-`/`+` edits using bounded LCS to highlight exact changed tokens (while suppressing noisy low-similarity speckling) layered over a lightweight single-pass syntax highlighter (C++/Unreal, Rust, JS/TS, Python, JSON, INI/TOML/YAML, Shell).
- **Inline Diff Viewer & Wide Diff Pane (`{ view: "diff", space }`)**: Click any file to inspect its virtualized unified diff inline with hunk jump navigation (`Hunk i/N`) and a tall-split toggle, or press `Enter` / click **Expand** to open a full-width right pane following `shared("perforce-sidecar.selection")`. The wide pane adds a persisted **Unified / Split** side-by-side view toggle, dual line-number gutters, cross-file stepping (`j` / `k` and `File i/N`), synced reviewed toggling (`v`), the diff basis & provenance bar, and rich metadata cards for binary/locked/unchanged files.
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
| `T` | Open the **Turn History Picker** |
| `g` | Open the **Agent Picker** |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn/window delta) and **`P4 Have`** / **`Full File`** |
| `,` / `.` | Step to older / newer turn (previous/next chevron buttons) in **Last Turn** mode |
| `0` | Jump back to the latest turn in **Last Turn** mode |
| `o` | Cycle recent file sort order (`Alerts/Recent` → `CL / Path` → `Largest Δ`) |
| `v` | Mark / unmark the selected file as reviewed (persisted per host) |
| `a` / `A` | Jump to next / previous alert file (overlap, lock, outdated, or unresolved) |
| `f` | Cycle filter presets (`All` → `Alerts` → `Overlaps` → `Work` → `Review` → `Shelved`, or reset custom filters to `All`) |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `Enter` | Open or focus the wide diff pane |
| `Esc` | Three-stage escape: close the inline diff viewer first; press again to exit recent mode back to **All CLs**; press again to clear active filters |
| `r` | Manually refresh all registered workspaces |
| `?` | Open the keyboard shortcuts overlay |

### Wide Diff Pane (`diff.js`)

| Key | Action |
| --- | --- |
| `[` / `]` or `p` / `n` | Jump to previous / next diff hunk |
| `j` / `k` | Step to next / previous file in the active sidecar list |
| `d` | Toggle diff basis between **`Δ Turn #N`** (turn/window delta) and **`P4 Have`** / **`Full File`** |
| `u` | Switch to Unified diff view |
| `s` | Switch to Side-by-side Split diff view |
| `v` | Mark / unmark the active file as reviewed |
| `c` | Toggle colorblind-safe (CVD Blue/Amber) diff palette |
| `r` | Refresh the active file diff |
| `?` | Open the keyboard shortcuts overlay |

## Install / Hot-Reload

**Fastest (One-Command Installer)** — builds `px`, installs it onto `PATH`, copies all JS modules + `mod.json` + all 22 `*.svg` icons cleanly into Herdr's mods folder (no symlinks), and runs `herdr-app check`:
- **Windows (PowerShell)**: `powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1`
- **macOS / Linux**: `./scripts/install_herdr_mod.sh`

**Manual Steps (or first-time Herdr layout wiring)**:

1. Copy the entire `herdr-mod/mods/perforce-sidecar` directory — including `main.js`, `panel.js`, `diff.js`, `px.js`, `recent.js`, `diff-engine.js`, `mod.json`, and all 22 `*.svg` icons — into:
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
