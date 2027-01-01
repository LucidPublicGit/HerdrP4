# Zero-Fork Herdr App Mod Install Recipe (`perforce-sidecar`)

Following the exact zero-fork layout-cloning workflow pioneered by `wkruan/herdr-app-perforce`, this mod adds a **P4 Sidecar** panel alongside **Files**, **Changes**, and **Perforce** without modifying Herdr's core binaries or chrome.

## Install

1. Copy `herdr-mod/mods/perforce-sidecar` into `~/.config/herdr-app/mods/perforce-sidecar` (Windows: `%APPDATA%\herdr-app\mods\perforce-sidecar`).
   > Note: Herdr's hot reload does not follow symlinks or Windows junctions; copy the directory directly.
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
- **`wkruan/herdr-app-perforce`** renders the deep P4V-style pending changelist file list and wide diff pane for the focused space.
- **`perforce-sidecar` (`px`)** surfaces multi-workspace coordination: claimed CL bindings per Herdr terminal (`HC_TERMINAL_ID`), cross-workspace lock/overlap alerts, and human-in-the-loop policy approval queues.
