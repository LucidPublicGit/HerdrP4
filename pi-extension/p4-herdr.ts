/**
 * Perforce auto-checkout & lock-guard extension for Pi (`p4-herdr`).
 *
 * Hooks Pi's built-in `edit` and `write` tools when operating inside a registered
 * `px` (HerdrP4) Perforce workspace:
 *   - Fast no-op outside Perforce workspaces (no `.p4config` in ancestor tree).
 *   - Skips generated/build artifact paths (`Binaries/`, `Intermediate/`, `Saved/`, etc.).
 *   - Runs `px check-locks <path> --json` before modifying a file:
 *       - Blocks writes on exclusive `+l` / server locks.
 *       - Warns on non-exclusive cross-workspace text overlaps.
 *   - Records pre/post edit snapshots via `px record-edit` (fail-open, disabled via `PX_DISABLE_RECENT`).
 *   - Automatically runs `p4 edit -c <active_cl>` before editing tracked, unopened files.
 *   - Automatically runs `p4 add -c <active_cl>` after writing/editing untracked files.
 *   - Provides `/p4-auto [on|off|status]` to toggle behavior at runtime.
 */

import * as fs from "node:fs";
import * as path from "node:path";
import { type ExtensionAPI, isToolCallEventType } from "@earendil-works/pi-coding-agent";

interface PxStatus {
	workspace_id?: string;
	name?: string;
	p4client?: string;
	root_path?: string;
	active_cl?: number | null;
}

interface PxCollision {
	depot_path?: string;
	conflict_type?: string;
	conflicting_client?: string;
	conflicting_user?: string;
	file_type?: string;
	details?: string;
}

interface PxCheckLocks {
	clean?: boolean;
	collisions?: PxCollision[];
}

const IGNORED_SEGMENTS = new Set([
	".git",
	"binaries",
	"intermediate",
	"saved",
	"deriveddatacache",
	"node_modules",
	"target",
]);

const IGNORED_EXTENSIONS = new Set([
	".pdb",
	".obj",
	".o",
	".log",
	".tmp",
	".swp",
	".pyc",
]);

const IGNORED_BASENAMES = new Set([".p4config", ".p4ignore"]);

const EXEC_TIMEOUT_MS = 8000;
const RECORD_EDIT_TIMEOUT_MS = 3000;

function p4Bin(): string {
	return process.env.PX_P4_BIN || "p4";
}

function isRecentTrackingDisabled(): boolean {
	const val = (process.env.PX_DISABLE_RECENT || "").trim().toLowerCase();
	return val === "1" || val === "true" || val === "yes";
}

function hasP4ConfigUpward(startDir: string): boolean {
	let dir = path.resolve(startDir);
	while (true) {
		if (fs.existsSync(path.join(dir, ".p4config"))) {
			return true;
		}
		const parent = path.dirname(dir);
		if (parent === dir) return false;
		dir = parent;
	}
}

function normalizeForCompare(p: string): string {
	const resolved = path.resolve(p);
	return process.platform === "win32" ? resolved.toLowerCase() : resolved;
}

function isInsideRoot(filePath: string, rootPath: string): boolean {
	const fileNorm = normalizeForCompare(filePath);
	const rootNorm = normalizeForCompare(rootPath);
	const rel = path.relative(rootNorm, fileNorm);
	return rel !== "" && !rel.startsWith("..") && !path.isAbsolute(rel);
}

function isIgnoredPath(relPath: string): boolean {
	const parts = relPath.split(/[\\/]+/).filter(Boolean);
	for (const part of parts) {
		if (IGNORED_SEGMENTS.has(part.toLowerCase())) return true;
	}
	const base = path.basename(relPath).toLowerCase();
	if (IGNORED_BASENAMES.has(base)) return true;
	const ext = path.extname(base);
	if (ext && IGNORED_EXTENSIONS.has(ext)) return true;
	return false;
}

function resolveTargetPath(rawPath: string, cwd: string): string {
	const cleaned = rawPath.startsWith("@") ? rawPath.slice(1) : rawPath;
	return path.resolve(cwd, cleaned);
}

function parseFstat(stdout: string): { tracked: boolean; opened: boolean; change?: string } {
	const tracked = /^\.\.\.\s+depotFile\s+/m.test(stdout);
	const opened = /^\.\.\.\s+action\s+/m.test(stdout);
	const changeMatch = stdout.match(/^\.\.\.\s+change\s+(\S+)/m);
	return { tracked, opened, change: changeMatch?.[1] };
}

function isExclusiveCollision(c: PxCollision): boolean {
	const type = (c.conflict_type || "").toLowerCase();
	const fileType = (c.file_type || "").toLowerCase();
	return (
		type.includes("exclusive") ||
		type.includes("lock") ||
		fileType.includes("+l")
	);
}

export default function (pi: ExtensionAPI) {
	let enabled = true;
	// Track files that need `p4 add` once write/edit succeeds
	const pendingAdd = new Map<string, { targetPath: string; relPath: string; activeCl: number | null }>();
	// Track all edits (including already-opened files) for post-edit `px record-edit`
	const pendingRecordEdit = new Map<string, { targetPath: string; toolName: string; cwd: string }>();

	async function recordEdit(
		phase: "pre" | "post",
		targetPath: string,
		toolName: string,
		cwd: string,
		signal?: AbortSignal,
	): Promise<void> {
		if (isRecentTrackingDisabled()) return;
		try {
			await pi.exec(
				"px",
				["record-edit", "--phase", phase, "--path", targetPath, "--tool", toolName, "--agent", "pi", "--json"],
				{
					cwd,
					signal,
					timeout: RECORD_EDIT_TIMEOUT_MS,
				},
			);
		} catch {
			// Fail-open: a missing or older `px` binary must never block Pi edits
		}
	}

	async function getWorkspaceStatus(cwd: string, signal?: AbortSignal): Promise<PxStatus | null> {
		if (!hasP4ConfigUpward(cwd)) return null;
		const res = await pi.exec("px", ["status", "--json"], {
			cwd,
			signal,
			timeout: EXEC_TIMEOUT_MS,
		});
		if (res.code !== 0 || !res.stdout.trim()) return null;
		try {
			return JSON.parse(res.stdout) as PxStatus;
		} catch {
			return null;
		}
	}

	async function fstatFile(targetPath: string, cwd: string, signal?: AbortSignal) {
		const res = await pi.exec(p4Bin(), ["fstat", targetPath], {
			cwd,
			signal,
			timeout: EXEC_TIMEOUT_MS,
		});
		return parseFstat(res.stdout);
	}

	pi.registerCommand("p4-auto", {
		description: "Toggle Perforce auto-checkout on edit/write (usage: /p4-auto [on|off|status])",
		handler: async (args, ctx) => {
			const arg = (args || "").trim().toLowerCase();
			if (arg === "on") {
				enabled = true;
				ctx.ui.notify("p4-herdr auto-checkout: ON", "info");
				return;
			}
			if (arg === "off") {
				enabled = false;
				ctx.ui.notify("p4-herdr auto-checkout: OFF", "info");
				return;
			}
			const status = await getWorkspaceStatus(ctx.cwd);
			const wsInfo = status
				? `workspace=${status.name || status.p4client}, active_cl=${status.active_cl ?? "default"}`
				: "no registered px workspace in cwd";
			ctx.ui.notify(`p4-herdr auto-checkout: ${enabled ? "ON" : "OFF"} (${wsInfo})`, "info");
		},
	});

	pi.on("tool_call", async (event, ctx) => {
		if (!enabled) return;
		if (!isToolCallEventType("edit", event) && !isToolCallEventType("write", event)) {
			return;
		}

		const rawPath = event.input.path;
		if (!rawPath) return;

		const targetPath = resolveTargetPath(rawPath, ctx.cwd);
		const status = await getWorkspaceStatus(ctx.cwd);
		if (!status?.root_path) return;
		if (!isInsideRoot(targetPath, status.root_path)) return;

		const relPath = path.relative(status.root_path, targetPath).replace(/\\/g, "/");
		if (isIgnoredPath(relPath)) return;

		// 1. Check server locks & cross-workspace overlaps via `px check-locks`
		const lockRes = await pi.exec("px", ["check-locks", targetPath, "--json"], {
			cwd: ctx.cwd,
			timeout: EXEC_TIMEOUT_MS,
		});
		if (lockRes.code === 3 && lockRes.stdout.trim()) {
			try {
				const parsed = JSON.parse(lockRes.stdout) as PxCheckLocks;
				const collisions = parsed.collisions ?? [];
				const exclusive = collisions.filter(isExclusiveCollision);
				if (exclusive.length > 0) {
					const details = exclusive
						.map((c) => c.details || `${c.conflicting_client ?? "other"} (${c.conflict_type ?? "lock"})`)
						.join("; ");
					return {
						block: true,
						reason: `Perforce exclusive lock on ${relPath}: ${details}`,
					};
				}
				if (collisions.length > 0) {
					const clients = [...new Set(collisions.map((c) => c.conflicting_client).filter(Boolean))].join(", ");
					ctx.ui.notify(`P4 overlap warning on ${relPath} (also open in: ${clients || "another workspace"})`, "warning");
				}
			} catch {
				// Ignore JSON parse errors and continue
			}
		}

		// 2. Record pre-edit snapshot for recent-change tracking (fail-open; covers already-opened files too)
		if (!isRecentTrackingDisabled()) {
			await recordEdit("pre", targetPath, event.toolName, ctx.cwd);
			pendingRecordEdit.set(event.toolCallId, {
				targetPath,
				toolName: event.toolName,
				cwd: ctx.cwd,
			});
		}

		// 3. Check Perforce file state
		const stat = await fstatFile(targetPath, ctx.cwd);
		if (stat.opened) return;

		const activeCl = status.active_cl ?? null;
		if (stat.tracked) {
			const args = activeCl !== null ? ["edit", "-c", String(activeCl), targetPath] : ["edit", targetPath];
			const editRes = await pi.exec(p4Bin(), args, {
				cwd: ctx.cwd,
				timeout: EXEC_TIMEOUT_MS,
			});
			if (editRes.code !== 0) {
				pendingRecordEdit.delete(event.toolCallId);
				const msg = (editRes.stderr || editRes.stdout || "p4 edit failed").trim();
				return {
					block: true,
					reason: `p4 edit failed for ${relPath}: ${msg}`,
				};
			}
			const clLabel = activeCl !== null ? `CL #${activeCl}` : "default CL";
			ctx.ui.notify(`p4 edit (${clLabel}): ${relPath}`, "info");
		} else {
			// Untracked or new file: mark for `p4 add` after the tool finishes writing it
			pendingAdd.set(event.toolCallId, { targetPath, relPath, activeCl });
		}
	});

	pi.on("tool_result", async (event, ctx) => {
		const recorded = pendingRecordEdit.get(event.toolCallId);
		if (recorded) {
			pendingRecordEdit.delete(event.toolCallId);
			if (enabled && !event.isError && !isRecentTrackingDisabled()) {
				await recordEdit("post", recorded.targetPath, recorded.toolName, recorded.cwd, ctx.signal);
			}
		}

		const queued = pendingAdd.get(event.toolCallId);
		if (!queued) return;
		pendingAdd.delete(event.toolCallId);

		if (!enabled || event.isError) return;
		if (!fs.existsSync(queued.targetPath)) return;

		const stat = await fstatFile(queued.targetPath, ctx.cwd, ctx.signal);
		if (stat.opened || stat.tracked) return;

		const args =
			queued.activeCl !== null
				? ["add", "-c", String(queued.activeCl), queued.targetPath]
				: ["add", queued.targetPath];
		const addRes = await pi.exec(p4Bin(), args, {
			cwd: ctx.cwd,
			signal: ctx.signal,
			timeout: EXEC_TIMEOUT_MS,
		});
		if (addRes.code === 0) {
			const clLabel = queued.activeCl !== null ? `CL #${queued.activeCl}` : "default CL";
			ctx.ui.notify(`p4 add (${clLabel}): ${queued.relPath}`, "info");
		} else {
			const msg = (addRes.stderr || addRes.stdout || "p4 add failed").trim();
			ctx.ui.notify(`p4 add failed for ${queued.relPath}: ${msg}`, "warning");
		}
	});
}
