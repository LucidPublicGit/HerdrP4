// Read-only `px` helpers and GPUI diff rendering shared by the perforce-sidecar panel and wide diff pane.
// Strictly read-only toward Perforce: invokes only `px tree --json`, `px file-diff --json`, `px review`, `px recent --json`, and `px checkpoint --json`. Never mutates Perforce state.
import { div } from "gpui-kit";
import { h_flex } from "gpui-base";
import { exec, spaces, panes, focused } from "herdr";
import {
  buildUnifiedRows,
  buildSplitRows,
  buildSplitRowsFromUnified,
  diffWidth,
  splitDiffWidth,
  palette,
  statRatio,
} from "./diff-engine.js";

export {
  buildUnifiedRows,
  buildSplitRows,
  buildSplitRowsFromUnified,
  diffWidth,
  splitDiffWidth,
  palette,
};

export const MOD = "perforce-sidecar";
export const SELECTION = "perforce-sidecar.selection";
export const DIFF_CACHE = "perforce-sidecar.diff-cache";
export const icon = (name) => `mods/${MOD}/${name}.svg`;

export function makeDiffCacheKey(host, workspaceId, depot, rel, shelvedCl, basisArg) {
  const b = basisArg
    ? (basisArg.sinceMarker
      ? `marker:${basisArg.markerStartedAtMs ?? "active"}`
      : basisArg.fromTurn != null
        ? `range:${basisArg.fromTurn}:${basisArg.toTurn ?? "latest"}`
        : basisArg.sinceTurn != null
          ? `turn:${basisArg.sinceTurn}`
          : basisArg.sinceMs != null
            ? `ms:${basisArg.sinceMs}`
            : `rel:${basisArg.relPath ?? ""}`)
    : "p4_have";
  return `${host ?? ""}|${workspaceId ?? ""}|${depot ?? ""}|${rel ?? ""}|${shelvedCl ?? ""}|${b}`;
}

export function linesEqual(a, b) {
  if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

const BINARY = /binary|apple|resource/i;
export const isBinary = (type) => BINARY.test(type || "");

export function explain(text) {
  const s = String(text || "").trim();
  if (/ENOENT|not recognized|cannot find|No such file or directory/i.test(s) && /px/i.test(s)) {
    return "px is not on PATH — install px or add target/release to PATH";
  }
  if (/took longer than \d+ ?s/i.test(s)) {
    return "px timed out waiting for Helix Core; retrying";
  }
  return s.split(/\r?\n/).find(Boolean) || "px command failed";
}

// Canonical machine/host key for scoping multi-workspace px state ("" = local machine).
export const hostKey = (on) => (on ? String(on) : "");

const isWindowsPath = (p) => /^[a-z]:([\\/]|$)|^[\\/]{2}[^\\/]/i.test(String(p || ""));

// Cross-platform path containment check matching src/config.rs::path_is_under.
export function pathUnder(path, root) {
  if (!path || !root) return false;
  if (isWindowsPath(root) || isWindowsPath(path)) {
    const norm = (p) => String(p).replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
    const a = norm(path);
    const b = norm(root);
    return a === b || a.startsWith(b + "\\");
  }
  const a = String(path).replace(/\/+$/, "");
  const b = String(root).replace(/\/+$/, "");
  return b === "" ? a.startsWith("/") || a === "" : a === b || a.startsWith(b + "/");
}

function resolveSpaceMachine(space) {
  const on = space?.machine ?? null;
  const f = focused();
  if (space && f?.space === space.id && f.pane === null && typeof f.terminal === "string") {
    return f.terminal.includes("/") ? f.terminal.split("/")[0] : null;
  }
  return on;
}

// Ordered candidate working directories owned directly by `space` (focused pane -> space panes -> folder).
export function spaceCwds(space) {
  if (!space) return [];
  const out = [];
  const f = focused();
  if (f?.space === space.id && f.cwd) out.push(f.cwd);
  const tabIds = new Set((space.tabs ?? []).map((t) => t.id));
  for (const p of panes() ?? []) {
    if (tabIds.has(p.tab) && p.cwd) out.push(p.cwd);
  }
  if (space.folder) out.push(space.folder);
  return [...new Set(out)];
}

// Resolve a working directory + optional remote machine for the active space.
// Falls back to a same-host cwd (or cwd: null) because `px tree` / `px file-diff --workspace`
// read the host's multi-workspace store and do not require the active space to be a P4 root.
export function activeTarget(space, fallback = null) {
  const on = space ? resolveSpaceMachine(space) : (fallback?.on ?? null);
  const hk = hostKey(on);
  const ownCwds = spaceCwds(space);
  if (ownCwds.length > 0) return { cwd: ownCwds[0], on };
  if (fallback?.cwd && hostKey(fallback.on) === hk) {
    return { cwd: fallback.cwd, on };
  }
  const allSpaces = spaces() ?? [];
  const allPanes = panes() ?? [];
  for (const s of allSpaces) {
    if (hostKey(s?.machine ?? null) !== hk) continue;
    const tabIds = new Set((s.tabs ?? []).map((t) => t.id));
    for (const p of allPanes) {
      if (tabIds.has(p.tab) && p.cwd) return { cwd: p.cwd, on };
    }
    if (s.folder) return { cwd: s.folder, on };
  }
  return { cwd: null, on };
}

function execOpts(target) {
  return {
    ...(target?.cwd ? { cwd: target.cwd } : {}),
    on: target?.on ?? null,
  };
}

// Read-only multi-workspace -> pending CL -> file tree across all registered workspaces.
export async function fetchTree(target, cached = false, workspace = null) {
  const args = [
    "tree",
    ...(cached ? ["--cached"] : []),
    ...(workspace ? ["--workspace", String(workspace)] : []),
    "--json",
  ];
  const r = await exec("px", args, execOpts(target));
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return JSON.parse(r.stdout);
}

// Read-only unified diff for a single file in any registered workspace.
export async function fetchFileDiff(target, workspaceId, depot, limit = 1500, shelved = null, basis = null) {
  const args = [
    "file-diff",
    "--workspace", workspaceId,
    ...(depot ? ["--depot", depot] : []),
    ...(basis?.relPath ? ["--rel-path", String(basis.relPath)] : []),
    "--limit", String(limit),
    ...(shelved ? ["--shelved", String(shelved)] : []),
    ...(basis?.sinceMarker
      ? ["--since-marker"]
      : basis?.fromTurn != null
        ? [
            "--from-turn", String(basis.fromTurn),
            ...(basis.toTurn != null ? ["--to-turn", String(basis.toTurn)] : []),
          ]
        : basis?.sinceTurn != null
          ? ["--since-turn", String(basis.sinceTurn)]
          : basis?.sinceMs != null
            ? ["--since-ms", String(basis.sinceMs)]
            : []),
    "--json",
  ];
  const r = await exec("px", args, execOpts(target));
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return JSON.parse(r.stdout);
}

// Read-only recent/turn-scoped changes report across registered workspaces.
export async function fetchRecent(target, opts = {}) {
  const args = [
    "recent",
    ...(opts.terminal ? ["--terminal", String(opts.terminal)] : []),
    ...(opts.workspace ? ["--workspace", String(opts.workspace)] : []),
    ...(opts.window ? ["--window", String(opts.window)] : []),
    ...(opts.fromTurn != null
      ? [
          "--from-turn", String(opts.fromTurn),
          ...(opts.toTurn != null ? ["--to-turn", String(opts.toTurn)] : []),
        ]
      : opts.turnId != null
        ? ["--turn-id", String(opts.turnId)]
        : []),
    ...(opts.cl ? ["--cl", String(opts.cl)] : []),
    ...(opts.includeDiffs ? ["--include-diffs"] : []),
    ...(opts.diffLimit != null ? ["--diff-limit", String(opts.diffLimit)] : []),
    "--json",
  ];
  const r = await exec("px", args, execOpts(target));
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return JSON.parse(r.stdout);
}

// Local SQLite turn-boundary checkpoint or tracking marker (read-only toward Perforce).
export async function sendCheckpoint(target, opts = {}) {
  const args = [
    "checkpoint",
    ...(opts.workspace ? ["--workspace", String(opts.workspace)] : []),
    ...(opts.terminal ? ["--terminal", String(opts.terminal)] : []),
    "--event", String(opts.event || "tick"),
    "--turn", String(opts.turn ?? 0),
    ...(opts.state ? ["--state", String(opts.state)] : []),
    ...(opts.agent ? ["--agent", String(opts.agent)] : []),
    ...(opts.cwd ? ["--cwd", String(opts.cwd)] : []),
    ...(opts.label ? ["--label", String(opts.label)] : []),
    ...(opts.allWorkspaces ? ["--all-workspaces"] : []),
    "--json",
  ];
  const r = await exec("px", args, execOpts(target));
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return JSON.parse(r.stdout);
}

// Launch the user-configured external review command for a CL (read-only toward Perforce).
export async function launchReview(target, workspaceId, cl, shelved = false) {
  const args = [
    "review",
    "--workspace", workspaceId,
    ...(cl && cl !== "default" ? ["--cl", String(cl)] : []),
    ...(shelved ? ["--shelved"] : []),
    "--detach",
  ];
  const r = await exec("px", args, execOpts(target));
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return r.stdout;
}

const TOKEN_COLOR = {
  kw: "synKw",
  type: "synType",
  str: "synStr",
  num: "synNum",
  cmt: "synCmt",
  fn: "synFn",
  pre: "synPre",
};

function segmentColor(token, t, c) {
  const key = TOKEN_COLOR[token];
  return (key && c?.[key]) || t.foreground;
}

function renderCodeSegments(segments, fallbackText, wordBg, t, c) {
  if (Array.isArray(segments) && segments.length > 0) {
    return h_flex().flex_1().min_w(0).items_center().children(
      segments.map((seg) =>
        div().flex_none().whitespace_nowrap()
          .text_color(segmentColor(seg.token, t, c))
          .when(Boolean(seg.changed && wordBg), (e) => e.bg(wordBg).rounded(2))
          .child(seg.text)
      )
    );
  }
  return div().flex_1().min_w(0).whitespace_nowrap().text_color(t.foreground).child(fallbackText || " ");
}

function renderHunkRow(row, t, c) {
  const hunkFg = c.hunkFg ?? t.dim;
  const label = row.hunk?.label ?? row.text;
  const context = row.hunk?.context ?? "";
  const hasCounter = Boolean(row.hunkIndex && row.hunkTotal);
  return h_flex().w_full().h(24).flex_none().px(10).gap(8).items_center()
    .bg(c.hunkBg ?? t.raised)
    .border_b(1).border_color(c.hunkBorder ?? t.border)
    .child(div().flex_none().px(6).py(1).rounded(4).bg(hunkFg + "1a").text_size(10.5).font_semibold().text_color(hunkFg).child(label))
    .when(Boolean(context), (e) => e.child(div().flex_1().min_w(0).truncate().text_size(11).text_color(t.muted).child(context)))
    .when(!context, (e) => e.child(div().flex_1()))
    .when(hasCounter, (e) => e.child(div().flex_none().text_size(10).text_color(t.dim).child(`Hunk ${row.hunkIndex}/${row.hunkTotal}`)));
}

export function diffRow(row, t, wide, c) {
  if (row.kind === "@") return renderHunkRow(row, t, c);
  const plus = row.kind === "+";
  const minus = row.kind === "-";
  const color = plus ? c.add : minus ? c.del : null;
  const rowBg = plus ? c.addBg : minus ? c.delBg : null;
  const gutterBg = plus ? (c.addGutterBg ?? c.addBg) : minus ? (c.delGutterBg ?? c.delBg) : null;
  const wordBg = plus ? c.addWordBg : minus ? c.delWordBg : null;
  const num = (n) => div().w(wide ? 38 : 32).flex_none().text_right().text_color(color ?? t.dim).child(n === undefined ? "" : String(n));

  return h_flex().w_full().h(21).flex_none().items_center()
    .when(Boolean(rowBg), (e) => e.bg(rowBg))
    .child(div().w(3).h_full().flex_none().when(Boolean(color), (e) => e.bg(color)))
    .child(h_flex().h_full().flex_none().items_center().gap(6).pl(4).pr(8)
      .border_r(1).border_color(color ? color + "40" : t.border)
      .when(Boolean(gutterBg), (e) => e.bg(gutterBg))
      .when(wide, (e) => e.child(num(row.old)).child(num(row.next)))
      .when(!wide, (e) => e.child(num(minus ? row.old : row.next))))
    .child(div().w(18).flex_none().text_center().font_semibold().text_color(color ?? t.dim).child(plus || minus ? row.kind : ""))
    .child(renderCodeSegments(row.segments, row.text, wordBg, t, c));
}

function renderSplitCell(cell, t, c, withDivider) {
  const base = h_flex().flex_1().min_w(0).h_full().items_center().overflow_hidden()
    .when(withDivider, (e) => e.border_r(1).border_color(t.border));
  if (!cell) {
    return base.bg(c.emptyBg ?? t.raised);
  }
  const plus = cell.kind === "+";
  const minus = cell.kind === "-";
  const color = plus ? c.add : minus ? c.del : null;
  const cellBg = plus ? c.addBg : minus ? c.delBg : null;
  const gutterBg = plus ? (c.addGutterBg ?? c.addBg) : minus ? (c.delGutterBg ?? c.delBg) : null;
  const wordBg = plus ? c.addWordBg : minus ? c.delWordBg : null;

  return base
    .when(Boolean(cellBg), (e) => e.bg(cellBg))
    .child(div().w(3).h_full().flex_none().when(Boolean(color), (e) => e.bg(color)))
    .child(h_flex().h_full().flex_none().items_center().pl(4).pr(6)
      .border_r(1).border_color(color ? color + "40" : t.border)
      .when(Boolean(gutterBg), (e) => e.bg(gutterBg))
      .child(div().w(36).flex_none().text_right().text_color(color ?? t.dim).child(cell.lineNo === undefined ? "" : String(cell.lineNo))))
    .child(div().w(16).flex_none().text_center().font_semibold().text_color(color ?? t.dim).child(plus || minus ? cell.kind : ""))
    .child(renderCodeSegments(cell.segments, cell.text, wordBg, t, c));
}

export function splitDiffRow(row, t, c) {
  if (row.kind === "@") return renderHunkRow(row, t, c);
  return h_flex().w_full().h(21).flex_none().items_center()
    .child(renderSplitCell(row.left, t, c, true))
    .child(renderSplitCell(row.right, t, c, false));
}

export function diffStatBar(added, deleted, t, c) {
  const { addBlocks, delBlocks, neutralBlocks } = statRatio(added, deleted, 5);
  const pips = [];
  for (let i = 0; i < addBlocks; i++) pips.push(div().w(4).h(6).rounded(1).bg(c.add));
  for (let i = 0; i < delBlocks; i++) pips.push(div().w(4).h(6).rounded(1).bg(c.del));
  for (let i = 0; i < neutralBlocks; i++) pips.push(div().w(4).h(6).rounded(1).bg(t.border));
  return h_flex().flex_none().gap(1.5).items_center().children(pips);
}

export function statChips(added, deleted, t, c) {
  const out = [];
  if (added > 0) out.push(div().flex_none().text_size(10.5).font_semibold().text_color(c.add).child(`+${added}`));
  if (deleted > 0) out.push(div().flex_none().text_size(10.5).font_semibold().text_color(c.del).child(`−${deleted}`));
  return out;
}

const ACTIONS = {
  edit: ["M", "ansi4"],
  add: ["A", "ansi2"],
  delete: ["D", "ansi1"],
  branch: ["B", "ansi2"],
  integrate: ["I", "ansi6"],
  "move/add": ["R", "ansi5"],
  "move/delete": ["R", "ansi1"],
  import: ["A", "ansi6"],
  purge: ["X", "ansi1"],
  archive: ["X", "dim"],
};

export function actionBadge(action, t) {
  const [letter, colorKey] = ACTIONS[action] ?? ["?", "dim"];
  const color = t[colorKey] ?? t.dim;
  return div().size(18).flex_none().flex().items_center().justify_center()
    .rounded(4).bg(color + "22").text_size(10.5).font_semibold().text_color(color)
    .child(letter);
}
