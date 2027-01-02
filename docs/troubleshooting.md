# Troubleshooting Runbook (`px` & HerdrP4)

Fast symptom-to-fix diagnostics for `px` exit codes, Herdr App mod loading, `Last Turn` tracking, the local Helix Core demo, and noisy reconciles.

## Quick Symptom-to-Fix Table

| Symptom | Likely Cause | First Command to Run |
| --- | --- | --- |
| Command exits with **code `2`** | `.p4config` / `P4CLIENT` drift, `cwd` outside registered `clientRoot`, or hard-blocked admin subcommand | `px env --verify-server` |
| Command exits with **code `3`** | `+l` exclusive lock, server lock, cross-workspace overlap, or shelved overlap | `px check-locks <path> --json` |
| Command exits with **code `4`** | `px guard` paused a `human_gated` operation (`submit`, unguarded `sync`, bulk `reconcile`, `revert -k`) | `px approvals --status pending` |
| `p4` hangs, recurses, or `failed to launch p4` with `shims/` enabled | `PX_P4_BIN` unset (especially with `shims/p4.cmd`), `shims/` recursive lookup, or PowerShell execution policy | `echo "$PX_P4_BIN"` (PowerShell: `$env:PX_P4_BIN`) |
| Herdr App mod does not update or shows missing icons | Symlink/junction used instead of real file copy, missing `*.svg` assets, or `px` not on `PATH` | `./scripts/install_herdr_mod.sh` (or `.ps1`) & `herdr-app check` |
| `Last Turn` is empty, missing, or stale | `PX_DISABLE_RECENT=1`, `recent_tracking_enabled = false`, no `px watch` / hooks / Herdr terminal reporting, or history pruned | `px recent --window 15m --json` |
| Local demo fails to start or port is busy | Missing `.tools/perforce/p4(d)`, stale `.demo-runtime/p4d.pid`, or port `127.0.0.1:16667` conflict | `./demo/cleanup_demo.sh` (or `.ps1`) |
| `px reconcile-preview` lists build/IDE noise | Project-specific generated paths not yet listed in `settings.ignore_patterns` | `px reconcile-preview --show-ignored` |

---

## Exit Code `2`: Env Drift, Root Mismatch, or Hard Policy Block

Exit code `2` (`EXIT_ENV_OR_POLICY_DRIFT`) means `px` stopped before touching Perforce because your environment does not match the registered workspace or a command is hard-blocked by policy.

### Diagnose

```sh
px env --verify-server
```

Look at the `diagnostics` codes printed by `px env`:

| Code | Cause | Fix |
| --- | --- | --- |
| `UNREGISTERED_WORKSPACE` | `cwd` is not inside any workspace stored in `state.db` | `cd` into the P4 client root and run `px init`, or pass `--workspace <id>` |
| `ROOT_MISMATCH` / `SERVER_CLIENT_ROOT_MISMATCH` | `cwd` is outside the registered `root_path` or Helix server's `clientRoot` | `cd` into the matching client root, or fix `Root:` in `p4 client` and re-run `px init` |
| `P4CLIENT_ENV_DRIFT` | Shell `P4CLIENT` disagrees with the registered workspace's `p4client` | Re-pin the shell: `eval "$(px env --export bash)"` (PowerShell: `px env --export powershell \| Invoke-Expression`) or `unset P4CLIENT` |
| `P4CONFIG_CLIENT_DRIFT` | `.p4config` in the directory tree points to a different `P4CLIENT` | Update `P4CLIENT=` in that `.p4config` to match the workspace, or re-run `px init` |
| `UNKNOWN_SERVER_CLIENT` / `P4_SERVER_UNREACHABLE` | Client spec missing on server, expired ticket, or unreachable `P4PORT` | Run `p4 -p <port> -u <user> login` and verify `p4 client -o <client>` |
| `px guard [BLOCK]` | Command is in `policy.hard_block_subcommands` (`obliterate`, `admin`, `protect`, `triggers`, `typemap`) | Hard blocks are never approvable for coding agents; run manually as a Perforce admin outside agent shims |

> [!NOTE]
> `px env` also emits non-blocking **`WARNING`** diagnostics (`P4PORT_ENV_DRIFT`, `P4CONFIG_PORT_DRIFT`, and `MISSING_P4CONFIG`) when port env vars differ or no `.p4config` exists in the workspace ancestry. Warnings still exit `0`, but pinning a `.p4config` at the client root prevents subtle drift across Herdr panes.

---

## Exit Code `3`: `+l` Exclusive Locks & Cross-Workspace Overlaps

Exit code `3` (`EXIT_LOCK_OR_OVERLAP`) is returned by `px check-locks` when editing a file would collide with another workspace or server lock.

### Diagnose

```sh
px check-locks <depot-or-local-path> --json
```

Inspect `conflict_type` in each collision entry:

- **`exclusive_lock` (`+l`) / `server_lock`:** Another client holds an exclusive filetype checkout or server lock (`otherLock`). Wait until the owning workspace submits or reverts, or coordinate with the owner shown in `conflicting_user` / `conflicting_client`.
- **`local_workspace_overlap` / `remote_user_open`:** Another local agent workspace or remote user already has the text file opened. Coordinate file ownership across panes, or wait for the other agent to run `px shelve-handoff` before merging.
- **`shelved_overlap`:** Another registered workspace has the same file shelved in a pending CL. Inspect that shelved CL (`px diff --workspace <other> --cl <N> --shelved`) and coordinate with the owning workspace or reviewer before editing (shelved-CL overlap checking is always enabled in `px check-locks`).

Refresh local overlap state after a conflict is resolved:

```sh
px watch --once
px status --all
```

---

## Exit Code `4`: Human Approval Gate Pending

Exit code `4` (`EXIT_APPROVAL_REQUIRED`) means `px guard` paused a `human_gated` command (`p4 submit`, unguarded `p4 sync`, broad-wildcard `p4 reconcile`/`clean`, or `p4 revert -k`) and queued an approval request.

### Recover

1. **Find the 8-character approval ID** (printed in `stderr` when blocked, or list all pending items):
   ```sh
   px approvals --status pending
   ```
2. **Inspect the underlying change** before approving (e.g., `px diff --cl <N>` or `px reconcile-preview`).
3. **Approve once or deny:**
   ```sh
   px approve <id> --note "reviewed"
   # or
   px deny <id> --note "use px shelve-handoff instead"
   ```
4. **Re-run the exact same `p4` command** in the same workspace. Approvals match a SHA-256 fingerprint of `(workspace_id, "p4 <args>")` and are consumed after one execution. If arguments or workspace change, a new approval ID is generated.

> [!NOTE]
> If `px approve <id>` exits `1` with `not found or no longer pending`, verify you are pointing at the same SQLite database (`PX_DB` / `--db`) where the gate was queued (`px approvals` without `--status` shows historical statuses: `approved`, `denied`, `consumed`).

---

## PATH Shim Recursion, `PX_P4_BIN`, and Hook Issues

### Symptoms
- Running `p4` hangs or loops recursively after prepending `shims/` to `PATH` (especially under Windows CMD with `shims/p4.cmd`).
- `px` prints `failed to launch p4` when `p4` is not on the default system `PATH`.
- Claude Code hooks appear silently inactive (because `recent-edit-hook.*` fails open with exit `0`).

### Fixes
1. **Always set `PX_P4_BIN` to the real `p4` binary** (not the shim directory):
   - **Windows (PowerShell):** `$env:PX_P4_BIN = "C:\Program Files\Perforce\p4.exe"`
   - **Windows (CMD):** `set "PX_P4_BIN=C:\Program Files\Perforce\p4.exe"` (mandatory for `shims/p4.cmd`)
   - **macOS / Linux:** `export PX_P4_BIN="/usr/local/bin/p4"` (resolve with `command -v p4` *before* prepending `shims/` to `PATH`)
2. **Windows PowerShell execution policy:** If invoking `shims/p4.ps1` directly is blocked by a `Restricted` execution policy, note that typing bare `p4` in PowerShell still resolves `shims/p4.ps1` ahead of `shims/p4.cmd` and fails. Fix by running `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`, invoking `p4.cmd` explicitly, running from CMD, or removing `shims/p4.ps1` so `shims/p4.cmd` handles `p4` (with `PX_P4_BIN` set).
3. **Claude Code hook paths & permissions:** Ensure `settings.json` uses **absolute paths** to `shims/hooks/...` (not relative `shims/hooks/...`), run `chmod +x /abs/path/to/HerdrP4/shims/hooks/recent-edit-hook.sh` on macOS/Linux, and verify with the stdin smoke test in [`shims/README.md`](../shims/README.md#verify-claude-code-hooks-smoke-test).

---

## Herdr App Mod Not Updating or Missing Icons

### Symptoms

- Panel still renders an old version after editing `herdr-mod/mods/perforce-sidecar/`.
- Toolbar buttons or status rows show missing icons.
- Sidecar panel shows `px` execution errors (`ENOENT` / command not found).

### Fixes

1. **Never use symlinks or Windows junctions** for the mod folder—Herdr App's hot reload does not follow symlinks/junctions. Copy real files with the installer script:
   - **Windows (PowerShell):**
     ```powershell
     powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1
     ```
   - **macOS / Linux:**
     ```sh
     ./scripts/install_herdr_mod.sh
     ```
   Confirm the output reports all **6 JS modules**, **22 SVG icons**, and **`mod.json`** copied into:
   - macOS/Linux: `~/.config/herdr-app/mods/perforce-sidecar` (or `$XDG_CONFIG_HOME/herdr-app/mods/perforce-sidecar`)
   - Windows: `%USERPROFILE%\.config\herdr-app\mods\perforce-sidecar`
2. **Validate the mod manifest and JS syntax:**
   ```sh
   herdr-app check ~/.config/herdr-app/mods/perforce-sidecar
   for f in herdr-mod/mods/perforce-sidecar/*.js; do node --check "$f"; done
   ```
3. **Verify `px` is on `PATH` for Herdr App** (and not pointing at a stale binary):
   - macOS/Linux: `which px && px --version` (installer copies to `~/.local/bin/px`)
   - Windows (PowerShell): `Get-Command px | Select-Object Source; px --version` (installer copies to `%LOCALAPPDATA%\px\bin\px.exe` and updates User `PATH`—restart Herdr App after the first `PATH` update so GUI child processes inherit it).
4. **Verify layout wiring (first-time setup):** Ensure `"perforce-sidecar"` is registered in your cloned tab bar and layout JSON per [`herdr-mod/RECIPE.md`](../herdr-mod/RECIPE.md), then activate:
   ```sh
   herdr-app do layout.switch '{"name":"main-p4-sidecar"}'
   ```

---

## Missing or Stale `Last Turn` / Recent Changes

### Diagnose Step by Step

1. **Check the disable escape hatch:**
   - Ensure `PX_DISABLE_RECENT` is **not** set to `1`, `true`, or `yes`.
   - Check `workspaces.toml` (`[settings]`) does **not** set `recent_tracking_enabled = false`.
2. **Verify how turn boundaries and edits are being recorded:**
   - **Herdr App Sidecar open or running:** `panel.js` polls live Herdr terminals (`OSC 7501` status/turn transitions) and calls `px checkpoint` automatically (even when the panel tab is hidden). If a checkpoint call fails, an amber **`Checkpoint err`** badge appears in the mode strip—click it to read the error.
   - **CLI / background watcher:** Run `px watch` (without `--no-track-turns`) to stream `hc events --json` continuously. Confirm `hc ls --json` works in your shell (or set `PX_HC_BIN` if `hc` is in a custom location). Note that `px watch` intentionally ignores remote Herdr terminal addresses containing `/` (`src/watcher/mod.rs`), so remote-host terminals must run `px watch` or edit hooks on that host.
   - **Claude Code hooks / Pi extension:** For pre-edit baselines and unopened local files, verify [`shims/hooks/claude-recent-hooks.json`](../shims/hooks/claude-recent-hooks.json) or [`pi-extension/p4-herdr.ts`](../pi-extension/README.md) is installed. Both fail open (always exit `0`) if `px` is missing from `PATH`.
   - **Manual smoke test:** Verify turn capture directly inside a registered workspace:
     ```sh
     px checkpoint --event start --turn 1 --json
     # edit a file inside the workspace
     px checkpoint --event end --turn 1 --json
     px recent --window last-turn --json
     ```
     If `px checkpoint --json` returns `"recorded": false`, check the `"reason"` field (`"recent_tracking_disabled"` or `"outside_registered_workspace"`).
3. **Check `PX_DB` alignment:** Ensure the terminal running your agent / `px watch` and the Herdr App sidecar use the same SQLite DB (`PX_DB` or default `state.db`).
4. **Check snapshot size, binary, and `ignore_patterns` filters:**
   - Local content snapshots are capped at **1 MiB** (`MAX_SNAPSHOT_BYTES`) and skip binary files; files exceeding 1 MiB or containing binary bytes show metadata/binary cards instead of inline text turn diffs.
   - Files matching `settings.ignore_patterns` (or outside the workspace root) are intentionally skipped—`px record-edit --json` reports `"recorded": false, "reason": "ignored_or_outside_workspace"`.
5. **Check retention & storage limits:** Older turns are automatically pruned after `settings.recent_retention_hours` (default: `168` hours / 7 days) or when recent blobs exceed `settings.recent_max_storage_mb` (default: `32` MiB). Increase either value in `workspaces.toml` if you need longer history:
   ```toml
   [settings]
   recent_retention_hours = 336
   recent_max_storage_mb = 64
   ```

### Turning Recent Tracking Off Cleanly

If you want standard pending-CL browsing with zero recent-change snapshots or background turn tracking:

- **Per-shell / temporary:**
  ```sh
  export PX_DISABLE_RECENT=1          # macOS / Linux
  # PowerShell: $env:PX_DISABLE_RECENT = "1"
  ```
- **Persistent (`workspaces.toml`):**
  ```toml
  [settings]
  recent_tracking_enabled = false
  ```

When disabled, `px checkpoint` and `px record-edit` exit `0` immediately as no-ops, and all `All CLs` / CLI workflows keep working normally.

---

## Local Helix Core Demo Issues

### Missing `p4` or `p4d` Binaries

- **Symptom:** `Missing p4/p4d in <repo>/.tools/perforce/` (or `p4.exe/p4d.exe` on Windows).
- **Fix:** Place Helix Core `p4` and `p4d` binaries in `.tools/perforce/` (executable bit set on macOS/Linux), or point to existing installations via environment variables:
  ```sh
  export PX_P4_BIN=/path/to/p4
  export PX_P4D_BIN=/path/to/p4d
  ./demo/open_demo.sh
  ```
  See [`demo/README.md`](../demo/README.md#prerequisites) for official download links and setup steps.

### Stale `.demo-runtime/p4d.pid` or Port Conflict (`127.0.0.1:16667`)

- **Symptom:** `p4d` fails to start, times out waiting for `127.0.0.1:16667`, or another process owns the port.
- **Fix:**
  1. Run the clean reset script to stop any leftover demo `p4d` and wipe `.demo-runtime/`:
     - **Windows (PowerShell):** `.\demo\cleanup_demo.ps1`
     - **macOS / Linux:** `./demo/cleanup_demo.sh`
  2. If port `16667` is used by another service, override the demo port:
     ```sh
     PX_DEMO_PORT=127.0.0.1:17667 ./demo/open_demo.sh
     # PowerShell: $env:PX_DEMO_PORT = "127.0.0.1:17667"; .\demo\open_demo.ps1
     ```
  3. Inspect `.demo-runtime/p4d.log` if `p4d` exited prematurely.

---

## `px reconcile-preview` Lists Generated Build or IDE Noise

`px reconcile-preview` runs read-only `p4 reconcile -n` and filters paths matching `settings.ignore_patterns` (defaults cover `Intermediate/`, `Binaries/`, `Saved/`, `DerivedDataCache/`, `target/`, `node_modules/`, `.vs/`, `*.obj`, `*.pdb`, `*.pch`, `*.tmp`, `*.log`, `.DS_Store`).

### Diagnose & Fix

1. Test an extra glob on the fly before saving it:
   ```sh
   px reconcile-preview --ignore "**/Build/**" --ignore "**/*.generated.h" --show-ignored
   ```
2. Add your project's generated globs to `settings.ignore_patterns` in `workspaces.toml` (`~/.config/p4-herdr/workspaces.toml` on macOS/Linux, `%LOCALAPPDATA%\p4-herdr\workspaces.toml` on Windows):
   ```toml
   [settings]
   ignore_patterns = [
     "**/Intermediate/**",
     "**/Binaries/**",
     "**/Saved/**",
     "**/DerivedDataCache/**",
     "**/target/**",
     "**/node_modules/**",
     "**/.vs/**",
     "**/Build/**",
     "**/*.generated.h",
     "**/*.obj",
     "**/*.pdb",
     "**/*.pch",
     "**/*.tmp",
     "**/*.log",
     "**/.DS_Store",
   ]
   ```
   > [!IMPORTANT]
   > Specifying `ignore_patterns` in `workspaces.toml` replaces the built-in default list—keep the standard entries you still want filtered when adding custom patterns (see [`config/workspaces.example.toml`](../config/workspaces.example.toml)).
3. Re-run `px reconcile-preview` and verify `actionable` shows only real source/content changes.

---

## Still Stuck?

- Check [`docs/cli-reference.md`](cli-reference.md) for exact command flags and config keys.
- Check [`docs/architecture.md`](architecture.md) for SQLite table layout and how `px` resolves `PX_CONFIG`, `PX_POLICY`, and `PX_DB`.
- Check [`docs/getting-started.md`](getting-started.md) or [`docs/workflows.md`](workflows.md) to verify your initial setup steps.
