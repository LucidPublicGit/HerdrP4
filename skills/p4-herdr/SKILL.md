---
name: p4-herdr
description: "Safe multi-workspace Perforce workflow for coding agents in Herdr panes using `px` (`p4-herdr-sidecar`). Use when editing files in a Perforce client workspace, claiming numbered changelists, checking `+l` locks or cross-workspace overlaps, inspecting recent or turn-scoped diffs, previewing reconciles, shelving CLs for review handoff, or handling `px guard` policy approvals. Do not use when working in a pure Git repository with no Perforce client or when performing read-only codebase research that requires no Perforce commands."
---

# Perforce Sidecar Workflow (`px`) for Herdr Agents

You are operating inside a Herdr terminal pane (`$HC_TERMINAL_ID`) attached to one of several parallel local Perforce workspaces. Follow this exact sequence on every task.

## 1. Verify Workspace & `.p4config` Pinning
Run before opening, editing, or querying files:
```sh
px env --verify-server
```
- Exit `0`: `cwd`, `.p4config`, `P4CLIENT`, and Helix server match. Proceed.
- Exit `2`: **STOP.** Do not run `p4` until workspace env drift is resolved.

## 2. Claim an Idempotent Numbered Changelist
Never leave edits in the `default` changelist. Claim or reuse a task-scoped numbered CL:
```sh
px claim-cl --task "<key>" --description "<summary>" --json
```
- Pass `-c <CL>` on every file-opening command (`p4 edit -c <CL> <file>`, `p4 add -c <CL> <file>`, `p4 delete -c <CL> <file>`).
- If files already landed in `default`, re-run with `--reopen-default` to move them into your claimed CL.

## 3. Pre-Edit Lock & Cross-Workspace Overlap Check
Before editing any shared file, config, or `+l` exclusive-lock binary asset:
```sh
px check-locks <paths...> --json
```
- Shelved-CL overlap checking (`--check-shelved`) is always enabled in `px check-locks`.
- Exit `0`: Safe to edit.
- Exit `3`: **STOP.** Another workspace, `+l` lock, or shelved CL overlaps. Coordinate before editing.

## 4. Track & Inspect Turn-Scoped Changes
When reviewing your latest turn, debugging multi-turn edits, or checking workspace state across panes:
```sh
px recent --window last-turn
px recent --cl <CL> --window last-turn --include-diffs
px file-diff --rel-path <path> --since-turn <N>
px status --all
px tree --workspace <id>
```
- `--window` supports `last-turn`, `live`, `5m`, `15m`, `1h`, and `all`.
- `--cl` accepts a changelist number, `default`, or `unopened` (for hook-tracked files not yet opened in P4).

## 5. Safe Dry-Run Reconcile & Cleanup
Never run bulk `p4 reconcile` blindly—generated build outputs (`Intermediate/`, `Binaries/`, `Saved/`, `target/`, `*.pdb`) must stay out of Perforce:
```sh
px reconcile-preview
px revert-unchanged --cl <CL>          # dry-run first
px revert-unchanged --cl <CL> --apply  # apply only after verifying output
```

## 6. Non-Destructive Review Handoff (Never Autonomous `p4 submit`)
1. Inspect the full unified diff of your CL:
   ```sh
   px diff --cl <CL>
   ```
2. Shelve for review without reverting or losing local worker edits:
   ```sh
   px shelve-handoff --cl <CL>
   # Or target a specific reviewer workspace:
   px shelve-handoff --cl <CL> --reviewer <ws>
   ```
   *(Pass `--execute` only when explicitly asked to unshelve into the reviewer workspace immediately.)*
3. **NEVER run `p4 submit` autonomously.** Human review and explicit approval are always required.

## Exit-Code Decision & Recovery Loop

Treat every `px` exit code deterministically:

| Exit | Meaning | Deterministic Action |
|---:|---|---|
| `0` | Clean / allowed | Proceed to the next step. |
| `1` | Operational, P4 server, or I/O error | Inspect stderr/JSON error. Check Helix connectivity/ticket or unregistered workspace (`px init`). Retry once if transient; otherwise stop and report exact command + stderr to the human. |
| `2` | Env drift (`px env`) or hard-blocked policy command (`px guard`) | **STOP immediately.** On env drift, fix `cwd` or load pinned exports (`px env --export bash\|powershell\|cmd`) and re-run `px env --verify-server` until exit `0`. On a hard policy block, do not retry—escalate to the human. |
| `3` | Server `+l`/`otherLock`, shelved conflict, or cross-workspace overlap | **STOP before editing.** Read conflicting workspace/CL details from `px check-locks --json` or `px status --all`. Coordinate with the owning agent/human or narrow edits to non-overlapping paths, then re-run `px check-locks` until exit `0`. |
| `4` | Human approval required / pending (`px guard` gate) | **STOP and escalate.** Report the 8-char pending `approval_id` and blocked command to the human so they can run `px approvals` -> `px approve <id>` (one-shot) or `px deny <id>`. **Never** try to bypass `px guard`, `shims/`, or invoke raw `p4` around the shim. |

## Deeper Reference

- [CLI Reference](../../docs/cli-reference.md) — Complete `px` subcommands, flags, JSON schemas, and config keys
- [Workflows](../../docs/workflows.md) — Multi-agent worker/reviewer handoff, turn tracking, and Herdr pane recipes
- [Troubleshooting](../../docs/troubleshooting.md) — Env drift, `.p4config` pinning, lock collisions, and approval recovery

