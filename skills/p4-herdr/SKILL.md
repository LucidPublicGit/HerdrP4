---
name: p4-herdr
description: Safe multi-workspace Perforce workflow for coding agents running inside Herdr panes using `px` (`p4-herdr-sidecar`).
---

# Perforce Sidecar Workflow (`px`) for Herdr Agents

You are operating inside a Herdr terminal pane (`$HC_TERMINAL_ID`) attached to one of several parallel local Perforce workspaces. Follow these rules on every task:

## 1. Verify Workspace & Client Pinning First
Before opening or editing any file:
```sh
px env --verify-server
```
If `px env` exits non-zero (code `2`), **STOP**. Do not run `p4` commands until `cwd`, `.p4config`, and `P4CLIENT` match the registered workspace root.

## 2. Claim a Dedicated Numbered Changelist
Never leave edits in the `default` changelist. Claim an idempotent CL keyed by your task:
```sh
px claim-cl --task "<short-task-key>" --description "<summary>" --json
```
Always pass `-c <CL_NUMBER>` when opening files (`p4 edit -c <CL> <file>`, `p4 add -c <CL> <file>`).

## 3. Check Server Locks & Cross-Workspace Overlaps Before Editing
Before editing any shared code, config, or binary asset (`+l` exclusive lock):
```sh
px check-locks <path1> <path2> --json
```
- Exit code `0`: Safe to proceed.
- Exit code `3`: Another workspace, exclusive `+l` lock, or shelved CL overlaps this path. Coordinate with the other Herdr agent or ask the user before proceeding.

## 4. Preview Reconciles Safely (Never Bulk Reconcile Blindly)
Always preview untracked/modified files in read-only mode so generated build outputs (`Intermediate/`, `Binaries/`, `Saved/`, `target/`, `*.pdb`) stay out of Perforce:
```sh
px reconcile-preview
```

## 5. Clean Up & Hand Off for Review (Never Autonomous `p4 submit`)
1. Dry-run revert unchanged files: `px revert-unchanged --cl <CL>` (add `--apply` once verified).
2. Review your unified diff: `px diff --cl <CL>`.
3. Shelve your work for human/reviewer inspection without losing local edits:
   ```sh
   px shelve-handoff --cl <CL>
   ```
4. **Never run `p4 submit` autonomously.** If blocked by `px guard` (exit code `4`), report the approval ID to the human operator so they can review and run `px approve <id>`.
