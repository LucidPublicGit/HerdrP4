# Getting Started with HerdrP4 (`px`)

Go from zero to inspecting multi-workspace Perforce changes, `+l` binary locks, and isolated per-turn agent diffs in **5 minutes**.

Choose the path that fits your goal right now:

- **[Path A: Zero-Risk Local Live Demo](#path-a-zero-risk-local-live-demo)** — Spin up a self-contained local Helix Core `p4d` server with 4 simulated agent workspaces, real overlaps, a `+l` exclusive lock, multi-turn history, and policy gates. Nothing touches your production depot.
- **[Path B: Connect Your Real Helix Core Workspaces](#path-b-connect-your-real-helix-core-workspaces)** — Install `px` + the Herdr GPUI Sidecar mod, register your real P4 clients, verify connectivity, and claim your first scoped changelist.

---

> [!TIP]
> Not sure whether to start with the **Herdr GPUI Sidecar**, **HTML Workbench**, **`px` CLI**, **Pi Extension**, or **Claude Code Hooks & Shims**? See the surface comparison table in [`README.md`](../README.md#which-surface-should-i-use).

---

## Path A: Zero-Risk Local Live Demo

### Prerequisites

- Rust toolchain (`cargo`) for building `px` (only needed on first run).
- **macOS / Linux only:** `python3` (used by `demo/setup_demo.sh` to parse JSON CL and turn IDs).
- Helix Core CLI and server binaries (`p4` / `p4d`, or `p4.exe` / `p4d.exe` on Windows) placed in `.tools/perforce/` inside the repo root—or pointed to via `PX_P4_BIN` and `PX_P4D_BIN`. See [`demo/README.md`](../demo/README.md#prerequisites) for official download links and setup steps.

### Step 1: Launch the Live Demo

**Windows (PowerShell)**

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\demo\open_demo.ps1
```

**macOS / Linux (Bash)**

```sh
./demo/open_demo.sh
```

> [!TIP]
> Useful launcher flags:
> - Already running and want to regenerate the HTML Workbench fast? Pass `-RefreshOnly` (PowerShell) or `--refresh-only` (Bash).
> - Running headless without opening a browser tab? Pass `-NoBrowser` / `--no-browser`.
> - Want to skip syncing the Herdr App mod? Pass `-SkipModInstall` / `--skip-mod-install`.

### Checkpoint 1: Verify Demo Output

The launcher builds `px`, syncs the Herdr mod, starts a localhost-only `p4d` on `127.0.0.1:16667`, runs the 12-step CLI walkthrough (`demo/run_demo.*`), opens `.demo-runtime/dashboard.html` in your default browser, and prints:

```text
==================================================================
 HerdrP4 Demo Ready!
==================================================================
 HTML Workbench : <repo>/.demo-runtime/dashboard.html

 To inspect this live demo inside Herdr App (P4 Sidecar panel):
   export PX_DB="<repo>/.demo-runtime/px-state.db"   # PowerShell: $env:PX_DB = "..."
   cd "<repo>/.demo-runtime/workspaces/agent-combat"
```

You should see 4 populated demo workspaces:

- `agent-combat` (`worker`, 2 tracked turns inside one CL, plus an unopened `DashTuning.h` and filtered build artifacts)
- `agent-weapons` (`worker`, overlaps `Weapon.cpp` with `agent-combat` and has queued policy gates for `submit` / `sync`)
- `lighting` (`worker`, holds a `+l` exclusive binary lock on `Arena.umap`, shelved for review)
- `review-lead` (`reviewer`, receives the non-destructive unshelved handoff from `agent-combat`)

### Step 2: What to Click First

1. **In the HTML Workbench (already open in your browser):**
   - Press `a` to jump straight to the first alert file (`Weapon.cpp` overlap or `Arena.umap` `+l` lock).
   - Press `s` / `u` to toggle **Split** vs **Unified** diff, `[` / `]` to step hunks, and `c` to toggle the colorblind-safe (CVD Blue/Amber) palette.
   - Click the **Guardrails** drawer in the bottom rail to inspect active cross-workspace overlaps and pending `px approvals` policy gates.
   - Press `/` and try a qualifier search like `ws:agent-combat` or `is:overlap`.
2. **Optional — Inspect the exact same live demo in Herdr App:**
   - Open a terminal pane inside Herdr App, run the two-line `PX_DB` + `cd` snippet printed above (and export `PX_P4_BIN="<repo>/.tools/perforce/p4"` / `$env:PX_P4_BIN = "<repo>\.tools\perforce\p4.exe"` if `p4` is not on your global `PATH`), and switch to the **P4 Sidecar** tab in the right sidebar.
   - Press `t` to switch into **Last Turn** mode, `,` / `.` to step between Turn #1 and Turn #2 on `agent-combat`, and `d` to flip between **`Δ Turn #2`** and **`P4 Have`** on `PlayerCharacter.h`.
3. **Optional — Try the CLI against the running demo** *(use `./target/release/px` if you passed `--skip-mod-install` or have not added `~/.local/bin` to `PATH`)*:
   ```sh
   px --db .demo-runtime/px-state.db status --all
   px --db .demo-runtime/px-state.db --workspace ws-agent-combat recent --window last-turn
   px --db .demo-runtime/px-state.db approvals --status pending
   ```

### Step 3: Clean Up When Finished

Stop the local `p4d` process and remove `.demo-runtime/` completely:

**Windows (PowerShell)**

```powershell
.\demo\cleanup_demo.ps1
```

**macOS / Linux (Bash)**

```sh
./demo/cleanup_demo.sh
```

---

## Path B: Connect Your Real Helix Core Workspaces

### Prerequisites

- Perforce CLI (`p4`) installed and authenticated (`p4 login` or valid ticket in `.p4config` / `P4TICKETS`).
- One or more synced local Perforce client workspaces (recommended: one dedicated client per parallel coding agent, plus an optional clean `reviewer` workspace).
- Rust toolchain (`cargo`) on your machine to build `px`.

### Step 1: Build & Install `px` + Herdr GPUI Sidecar Mod

Run the one-command installer from the repository root. It compiles `target/release/px`, installs `px` (to `%LOCALAPPDATA%\px\bin\px.exe` and updates User `PATH` on Windows; to `~/.local/bin/px` on macOS/Linux), copies all 6 JS modules, 22 SVG icons, and `mod.json` as real files into Herdr's mods folder, and runs `herdr-app check`:

**Windows (PowerShell)**

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install_herdr_mod.ps1
```

**macOS / Linux (Bash)**

```sh
./scripts/install_herdr_mod.sh
```

> [!NOTE]
> **First-time Herdr App layout setup (one-time only):** Follow the 4-step zero-fork layout clone in [`herdr-mod/RECIPE.md`](../herdr-mod/RECIPE.md) to add the **P4 Sidecar** tab to your sidebar. Every future update hot-reloads automatically when you re-run the installer script.

**Checkpoint 1:** Confirm `px` is on `PATH` *(on macOS/Linux, if the installer printed an `export PATH="$HOME/.local/bin:$PATH"` hint, run it or add it to your shell profile first; on Windows, open a new terminal if `PATH` was updated for the first time)*:

```sh
px --version
```

Expected: prints `px <version>` and exits `0`.

### Step 2: Register Each Perforce Client Root (`px init`)

`cd` into each Perforce client root and register it once in `px`'s local SQLite state (`~/.config/p4-herdr/state.db` on macOS/Linux, `%LOCALAPPDATA%\p4-herdr\state.db` on Windows):

```sh
cd /path/to/workspaces/agent-combat
px init --name agent-combat --role worker

# Optional: register additional parallel worker workspaces
cd /path/to/workspaces/agent-weapons
px init --name agent-weapons --role worker

# Optional: register a clean reviewer workspace for shelve handoffs
cd /path/to/workspaces/review-lead
px init --name review-lead --role reviewer
```

*(Prefer declarative config? Copy [`config/workspaces.example.toml`](../config/workspaces.example.toml) to `~/.config/p4-herdr/workspaces.toml` or `%LOCALAPPDATA%\p4-herdr\workspaces.toml`, edit your client paths, and run `px init --from-config /path/to/workspaces.toml`.)*

**Checkpoint 2:** Verify workspace pinning and live Helix Core connectivity inside each client root:

```sh
px env --verify-server
```

Expected output:

```text
px env check: OK
  cwd        : /path/to/workspaces/agent-combat
  workspace  : agent-combat (ws-agent-combat) [role=worker]
  P4CLIENT   : <your_client_name>
  P4PORT     : <your_server_port>
  P4USER     : <your_p4_user>
  root_path  : /path/to/workspaces/agent-combat
  p4config   : /path/to/workspaces/agent-combat/.p4config
  p4-mcp     : direct-p4-ztag (Helix 2026.1+ detected; P4 MCP Server compatible) (binary_found=false, helix_2026+=true)
```
*(The `p4config` line appears when a `.p4config` file is found; `p4-mcp` reports `"direct-p4-ztag"`, `"direct-p4-ztag (Helix 2026.1+ detected; P4 MCP Server compatible)"`, or `"hybrid-mcp-and-px"` when `--verify-server` succeeds.)*

If `px env --verify-server` exits with code `2`, see [Exit Code `2` in Troubleshooting](troubleshooting.md#exit-code-2-env-drift-root-mismatch-or-hard-policy-block).

### Step 3: Claim Your First Scoped Pending CL (`px claim-cl`)

Avoid mixing agent edits in Perforce's `default` changelist. Claim an idempotent numbered CL bound to your workspace and task key:

```sh
px claim-cl --task feat-dash --description "Implement player dash ability"
```

Re-running the same `--task` in the same workspace safely reuses the existing pending CL instead of creating duplicates. Always pass `-c <CL>` when opening files (`p4 edit -c <CL> <file>`).

**Checkpoint 3:** Confirm your active CL and check cross-workspace state:

```sh
px status --all
```

Expected: lists all registered workspaces with your active `CL #<N>`, opened/shelved counts, lock counts, overlap count, and pending policy gates.

### Step 4: Open Your Review Surface

- **Inside Herdr App:** Click the **P4 Sidecar** tab in the right sidebar. You immediately see `Workspace -> Pending CL -> File` across every registered client, plus the **`All CLs | Last Turn | 5m | 15m | 1h`** mode strip.
- **In any browser (no Herdr App required):**
  ```sh
  px snapshot-html --refresh -o dashboard.html
  ```
  Open `dashboard.html` in your browser for an interactive Master-Detail diff workbench.

---

## Where to Go Next

- **[Daily Multi-Agent Workflows](workflows.md)** — Parallel workspace setup, cognitive-load-aware turn & CL review, non-destructive shelve handoffs, policy approval triage, and pairing with `wkruan/herdr-app-perforce`.
- **[CLI & Configuration Reference](cli-reference.md)** — Complete flags, exit codes, TOML config schema, and environment variables for every `px` subcommand.
- **[Architecture & Design](architecture.md)** — How SQLite state, `p4 -ztag`, turn-scoped baselines, hash-chained audit logs, and zero-fork Herdr integration fit together.
- **[Troubleshooting Runbook](troubleshooting.md)** — Fast symptom-to-fix recovery for exit codes `2`/`3`/`4`, Herdr mod reload issues, stale `Last Turn` tracking, demo issues, and noisy reconciles.
- **Agent Integrations:** [`shims/README.md`](../shims/README.md) (PATH shims & Claude Code hooks), [`pi-extension/README.md`](../pi-extension/README.md) (Pi auto-checkout & lock guard), [`herdr-mod/RECIPE.md`](../herdr-mod/RECIPE.md) (Herdr App layout wiring), and [`demo/README.md`](../demo/README.md) (local Helix Core demo details).
