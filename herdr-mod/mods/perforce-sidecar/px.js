// Read-only `px` helpers and GPUI diff rendering shared by the perforce-sidecar panel and wide diff pane.
// Strictly read-only: invokes only `px tree --json` and `px file-diff --json`. Never mutates Perforce state.
import { div } from "gpui-kit";
import { h_flex } from "gpui-base";
import { exec, panes, focused } from "herdr";

export const MOD = "perforce-sidecar";
export const SELECTION = "perforce-sidecar.selection";

export const BINARY = /binary|apple|resource/i;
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

// Resolve a working directory + optional remote machine for the active space.
export function activeTarget(space) {
  if (!space) return null;
  const f = focused();
  const on = space.machine ?? null;
  if (f?.space === space.id && f.cwd) {
    const isBlock = f.pane === null && typeof f.terminal === "string";
    const remote = isBlock ? (f.terminal.includes("/") ? f.terminal.split("/")[0] : null) : on;
    return { cwd: f.cwd, on: remote };
  }
  const tabIds = new Set((space.tabs ?? []).map((t) => t.id));
  for (const p of panes()) {
    if (tabIds.has(p.tab) && p.cwd) return { cwd: p.cwd, on };
  }
  return space.folder ? { cwd: space.folder, on } : null;
}

// Read-only multi-workspace -> pending CL -> file tree across all registered workspaces.
export async function fetchTree(target, cached = false) {
  const args = ["tree", ...(cached ? ["--cached"] : []), "--json"];
  const r = await exec("px", args, { cwd: target.cwd, on: target.on ?? null });
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return JSON.parse(r.stdout);
}

// Read-only unified diff for a single file in any registered workspace.
export async function fetchFileDiff(target, workspaceId, depot, limit = 1500, shelved = null) {
  const args = [
    "file-diff",
    "--workspace", workspaceId,
    "--depot", depot,
    "--limit", String(limit),
    ...(shelved ? ["--shelved", String(shelved)] : []),
    "--json",
  ];
  const r = await exec("px", args, { cwd: target.cwd, on: target.on ?? null });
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
  const r = await exec("px", args, { cwd: target.cwd, on: target.on ?? null });
  if (r.code !== 0) {
    throw new Error(explain(r.stderr || r.stdout));
  }
  return r.stdout;
}

const cleanLine = (line) => {
  const s = String(line ?? "").replace(/\t/g, "    ");
  return s.length > 4000 ? s.slice(0, 4000) + "… (line truncated)" : s;
};

// Number each unified diff line once so virtual list rendering stays O(visible rows).
export function diffRows(lines) {
  let old = 0, next = 0;
  return (lines ?? []).map((raw) => {
    const line = cleanLine(raw);
    const m = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(line);
    if (m) {
      old = +m[1];
      next = +m[2];
      return { kind: "@", text: line };
    }
    const kind = line[0];
    const text = line.slice(1) || " ";
    if (kind === "-") return { kind, old: old++, text };
    if (kind === "+") return { kind, next: next++, text };
    if (kind === " ") return { kind, old: old++, next: next++, text };
    return { kind: "", text: line };
  });
}

export const diffWidth = (rows, gutter) => Math.max(300, ...rows.map((r) => r.text.length * 7 + gutter));

// Solid GitHub-like diff palette readable on both dark and light themes.
export function palette(dark) {
  return dark
    ? { addBg: "#2d4236", delBg: "#51292b", add: "#68b78d", del: "#ea7f81" }
    : { addBg: "#e6ffec", delBg: "#ffebe9", add: "#1a7f37", del: "#cf222e" };
}

export function diffRow(row, t, wide, c) {
  if (row.kind === "@") {
    return div().w_full().pl(14).h(20).flex_none().truncate().bg(t.raised).text_color(t.dim).child(row.text);
  }
  const plus = row.kind === "+";
  const minus = row.kind === "-";
  const color = plus ? c.add : minus ? c.del : null;
  const num = (n) => div().w(wide ? 40 : 32).flex_none().text_right().text_color(color ?? t.dim).child(n === undefined ? "" : String(n));
  return h_flex().w_full().h(20).flex_none()
    .when(plus, (e) => e.bg(c.addBg))
    .when(minus, (e) => e.bg(c.delBg))
    .child(div().w(3).h_full().flex_none().when(Boolean(color), (e) => e.bg(color)))
    .child(h_flex().h_full().flex_none().gap(6).pr(8).border_r(1).border_color(color ? color + "40" : t.border)
      .when(wide, (e) => e.child(num(row.old)).child(num(row.next)))
      .when(!wide, (e) => e.child(num(minus ? row.old : row.next))))
    .child(div().w(18).flex_none().text_center().text_color(color ?? t.dim).child(plus || minus ? row.kind : ""))
    .child(div().flex_1().min_w(0).whitespace_nowrap().text_color(t.foreground).child(row.text));
}

export function statChips(added, deleted, t, c) {
  const out = [];
  if (added > 0) out.push(div().flex_none().text_size(10.5).text_color(c.add).child(`+${added}`));
  if (deleted > 0) out.push(div().flex_none().text_size(10.5).text_color(c.del).child(`−${deleted}`));
  return out;
}

export const ACTIONS = {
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
  const [letter, color] = ACTIONS[action] ?? ["?", "dim"];
  return div().w(14).flex_none().text_size(11).font_semibold().text_color(t[color] ?? t.dim).child(letter);
}
