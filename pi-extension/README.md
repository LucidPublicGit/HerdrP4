# Pi Extension for HerdrP4 (`p4-herdr.ts`)

Deterministic Perforce auto-checkout and lock-guard extension for [Pi](https://pi.dev) agents running inside `px`-managed Herdr workspaces.

## What It Does
- **Fast no-op outside Perforce workspaces:** Skips immediately when no `.p4config` exists in the current directory ancestry.
- **Lock & overlap guard (`px check-locks`):**
  - Blocks `edit`/`write` calls when an exclusive `+l` or server lock is held by another workspace.
  - Emits a warning notification for non-exclusive cross-workspace text overlaps.
- **Automatic `p4 edit` / `p4 add` into the active CL:**
  - Before editing a tracked, unopened file, runs `p4 edit -c <active_cl> <file>`.
  - After writing/editing a new or untracked file, runs `p4 add -c <active_cl> <file>`.
  - Automatically ignores build/generated paths (`Binaries/`, `Intermediate/`, `Saved/`, `DerivedDataCache/`, `target/`, `node_modules/`, `.git/`, `*.pdb`, `*.obj`, `*.log`, `.p4config`).
- **Runtime toggle:** Use `/p4-auto on`, `/p4-auto off`, or `/p4-auto status` in Pi.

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
