# Zero-Fork Herdr App Mod Install Recipe (`perforce-sidecar`)

Following the exact zero-fork layout-cloning workflow pioneered by `wkruan/herdr-app-perforce`, this mod adds a **P4 Sidecar** panel alongside **Files**, **Changes**, and **Perforce** without modifying Herdr's core binaries or chrome.

## Capabilities (Strictly Read-Only)

- **Multi-Workspace Collapsible Tree (`Workspace -> Pending CL -> File`)**: Queries `px tree --json` across **all** registered Perforce workspaces (`worker` and `reviewer` role chips, `CL #N`, `N shelved`, `+l LOCK`, `OVERLAP`, `+added / -deleted` line stats, and pending `GATE` policy banners).
- **Inline Unified Diff Viewer**: Clicking any file in any workspace fetches `px file-diff --workspace <id> --depot <path> --json` and renders a color-coded virtualized unified diff in the bottom half of the panel (supporting `edit`, `add`, `delete`, `move/add`, unchanged notices, and `binary+l` metadata notes).
- **Wide Diff Pane (`{ view: "diff", space }`)**: Click the **Expand (`⤢`)** button or press `Enter` to split a full-width diff pane on the right via `pane.split`. It automatically follows `shared("perforce-sidecar.selection")` across any workspace and file you select, with dual old/new line number gutters.
- **External Review Tool Launch**: Right-click any changelist row to copy its CL number, description, or `px review` command — and when `settings.review_command` (or `PX_REVIEW_CMD`) is configured, click **Open CL #N in review tool** directly from the context menu.
- **Keyboard Navigation**:
  - `↑` / `↓` or `k` / `j`: move across visible files and load their diff
  - `←` / `→` or `h` / `l`: fold / unfold the active changelist or workspace
  - `Enter`: open or focus the wide diff pane
  - `r`: manually refresh all registered workspaces

## Install / Hot-Reload

1. Copy the entire `herdr-mod/mods/perforce-sidecar` directory (`main.js`, `panel.js`, `diff.js`, `px.js`, `mod.json`) into:
   - macOS/Linux: `~/.config/herdr-app/mods/perforce-sidecar`
   - Windows: `%APPDATA%\herdr-app\mods\perforce-sidecar`
   > Note: Herdr's hot reload does not follow symlinks or Windows junctions; copy the directory directly. Ensure the rebuilt `px` binary (with `px tree` and `px file-diff`) is on `PATH`.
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

## Pairing with `wkruan/herdr-app-perforce`

Both mods coexist cleanly:
- **`wkruan/herdr-app-perforce`** renders the deep P4V-style pending changelist file list and wide diff pane for the focused space's single client.
- **`perforce-sidecar` (`px`)** surfaces **multi-workspace** change & diff inspection across every registered P4 client simultaneously, along with claimed CL bindings per Herdr terminal (`HC_TERMINAL_ID`), cross-workspace `+l` lock/overlap alerts, and human-in-the-loop policy approval queues.
