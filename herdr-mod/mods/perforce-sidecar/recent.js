// Pure ES module for active Herdr agent resolution/latching, remote `<machine>/tN` terminal address parsing,
// OSC 7501 turn transition detection, and recent-changes time/window/basis formatting.
// Strictly pure ES module — zero runtime or UI host imports.

export const RECENT_MODES = ["all", "last-turn", "5m", "15m", "1h"];

export const MODE_LABELS = {
  all: "All CLs",
  "last-turn": "Last Turn",
  "5m": "5m",
  "15m": "15m",
  "1h": "1h",
};

const WINDOW_DURATION_MS = {
  "5m": 300_000,
  "15m": 900_000,
  "1h": 3_600_000,
};

const isWindowsPath = (p) => /^[a-z]:([\\/]|$)|^[\\/]{2}[^\\/]/i.test(String(p || ""));

function defaultPathUnder(path, root) {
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

function normalizedRootLength(root) {
  const s = String(root || "");
  if (isWindowsPath(s)) {
    return s.replace(/\//g, "\\").replace(/\\+$/, "").length;
  }
  return s.replace(/\/+$/, "").length;
}

function nonEmptyString(v) {
  if (typeof v !== "string") return null;
  const s = v.trim();
  return s ? s : null;
}

function hostKey(on) {
  return nonEmptyString(on) ?? "";
}

/**
 * Parse a Herdr terminal address (`"t7"` or `"vps/t7"`) into `{ full, on, localId }`.
 * Returns `null` for null/empty/malformed inputs.
 */
export function parseTerminalAddr(addr, fallbackOn = null) {
  const s = nonEmptyString(addr);
  if (!s) return null;
  const fb = nonEmptyString(fallbackOn);
  const slash = s.indexOf("/");
  if (slash !== -1) {
    const host = s.slice(0, slash).trim();
    const localId = s.slice(slash + 1).trim();
    if (!localId) return null;
    if (!host) {
      return { full: localId, on: fb, localId };
    }
    return { full: `${host}/${localId}`, on: host, localId };
  }
  return { full: s, on: fb, localId: s };
}

function findBlockedChildRecord(records) {
  if (!records || typeof records !== "object") return null;
  const values = Array.isArray(records)
    ? records
    : records instanceof Map
      ? Array.from(records.values())
      : Object.values(records);
  for (const rec of values) {
    if (!rec) continue;
    const state = typeof rec === "string" ? nonEmptyString(rec) : nonEmptyString(rec?.state);
    if (state === "blocked") {
      return typeof rec === "object" ? rec : { state: "blocked" };
    }
  }
  return null;
}

/**
 * Defensively normalize a raw Herdr terminal record into a consistent shape.
 * Returns `null` if the record lacks a valid terminal address/id.
 */
export function normalizeTerminalRecord(raw, defaultOn = null) {
  if (!raw || typeof raw !== "object") return null;

  const rawAddr = raw.address ?? raw.id ?? raw.full ?? null;
  const rawOn = raw.on ?? raw.machine ?? defaultOn ?? null;
  const parsed = parseTerminalAddr(rawAddr, rawOn);
  if (!parsed) return null;

  let status = null;
  let statusApp = null;
  if (typeof raw.status === "string") {
    status = nonEmptyString(raw.status);
  } else if (raw.status && typeof raw.status === "object") {
    status = nonEmptyString(raw.status.state);
    statusApp = nonEmptyString(raw.status.app);
  }

  let blockedApp = null;
  if (!status && raw.records) {
    const blocked = findBlockedChildRecord(raw.records);
    if (blocked) {
      status = "blocked";
      blockedApp = nonEmptyString(blocked.app);
    }
  }
  if (!status && raw.report && typeof raw.report === "object") {
    status = nonEmptyString(raw.report.state);
  }

  const rawTurn = Number(raw.turn);
  const turn = Number.isFinite(rawTurn) && rawTurn >= 0 ? Math.floor(rawTurn) : 0;

  const rawMs = raw.status_ms ?? raw.statusMs ?? null;
  const parsedMs = rawMs != null && rawMs !== "" && typeof rawMs !== "boolean" ? Number(rawMs) : NaN;
  const statusMs = Number.isFinite(parsedMs) ? parsedMs : null;

  const reported = Boolean(raw.reported) || status !== null;

  const cwd = nonEmptyString(raw.foreground?.cwd) || nonEmptyString(raw.cwd) || null;

  const agent =
    nonEmptyString(raw.agent) ||
    nonEmptyString(raw.program) ||
    statusApp ||
    nonEmptyString(raw.report?.app) ||
    blockedApp ||
    nonEmptyString(raw.template) ||
    nonEmptyString(raw.foreground?.name) ||
    nonEmptyString(raw.name) ||
    null;

  const name = nonEmptyString(raw.name) || nonEmptyString(raw.title) || parsed.localId;
  const state = nonEmptyString(raw.state) || "live";

  return {
    full: parsed.full,
    on: parsed.on,
    localId: parsed.localId,
    name,
    agent,
    cwd,
    status,
    turn,
    statusMs,
    status_ms: statusMs,
    reported,
    state,
  };
}

/**
 * Pick the workspace with the deepest matching `ws.root_path` containing `cwd`.
 */
export function matchWorkspaceForCwd(cwd, workspaces, pathUnderFn) {
  if (!nonEmptyString(cwd) || !Array.isArray(workspaces) || workspaces.length === 0) {
    return null;
  }
  const under = typeof pathUnderFn === "function" ? pathUnderFn : defaultPathUnder;
  let best = null;
  let bestLen = -1;
  for (const ws of workspaces) {
    const root = ws?.root_path ?? ws?.rootPath ?? null;
    if (!root) continue;
    if (under(cwd, root)) {
      const len = normalizedRootLength(root);
      if (len > bestLen) {
        best = ws;
        bestLen = len;
      }
    }
  }
  return best;
}

function isReportingTerminal(t) {
  return Boolean(t && (t.reported || t.status));
}

function normalizeHostLiveTerminals(terminals, spaceHost) {
  const targetHost = hostKey(spaceHost);
  const out = [];
  const seen = new Set();
  for (const raw of Array.isArray(terminals) ? terminals : []) {
    const rec = normalizeTerminalRecord(raw);
    if (!rec || rec.state === "finished") continue;
    if (hostKey(rec.on) !== targetHost) continue;
    if (seen.has(rec.full)) continue;
    seen.add(rec.full);
    out.push(rec);
  }
  return out;
}

function findLiveTerminal(liveList, ref, fallbackHost) {
  if (!ref || liveList.length === 0) return null;
  const parsed = typeof ref === "string"
    ? parseTerminalAddr(ref, fallbackHost)
    : typeof ref === "object"
      ? parseTerminalAddr(ref.full ?? ref.address ?? ref.id ?? ref.localId, ref.on ?? fallbackHost)
      : null;
  if (!parsed) return null;
  const wantHost = hostKey(parsed.on);
  return (
    liveList.find((t) => t.full === parsed.full) ||
    liveList.find((t) => hostKey(t.on) === wantHost && t.localId === parsed.localId) ||
    null
  );
}

function toAgentSummary(t, ws, liveTerminalsCount) {
  return {
    full: t.full,
    localId: t.localId,
    on: t.on,
    name: t.name,
    agent: t.agent,
    cwd: t.cwd,
    workspaceId: ws?.workspace_id ?? ws?.id ?? null,
    workspaceName: ws?.name ?? null,
    status: t.status,
    turn: t.turn,
    statusMs: t.statusMs,
    reported: t.reported,
    liveTerminalsCount,
  };
}

/**
 * Resolve the currently selected Herdr coding agent on `activeSpace`'s host with smart latching.
 */
export function resolveActiveAgent({
  focused = null,
  activeSpace = null,
  panes = [],
  terminals = [],
  workspaces = [],
  prevAgent = null,
  pathUnder,
} = {}) {
  const spaceHost = activeSpace?.machine ?? null;
  const liveHost = normalizeHostLiveTerminals(terminals, spaceHost);
  const liveTerminalsCount = liveHost.length;
  if (liveTerminalsCount === 0) return null;

  const tabs = Array.isArray(activeSpace?.tabs) ? activeSpace.tabs : [];
  const spaceTabIds = new Set(tabs.map((tb) => tb?.id).filter(Boolean));
  const activeTab = tabs.find((tb) => tb?.active) ?? tabs[0] ?? null;
  const paneList = Array.isArray(panes) ? panes : [];

  const activeTabPanes = activeTab ? paneList.filter((p) => p && p.tab === activeTab.id) : [];
  const otherSpacePanes = paneList.filter(
    (p) => p && spaceTabIds.has(p.tab) && (!activeTab || p.tab !== activeTab.id)
  );

  const paneCwdByFull = new Map();
  const collectPaneTerminals = (list) => {
    const out = [];
    const seen = new Set();
    for (const p of list) {
      if (!p?.terminal) continue;
      const t = findLiveTerminal(liveHost, p.terminal, spaceHost);
      if (!t) continue;
      if (!t.cwd && nonEmptyString(p.cwd) && !paneCwdByFull.has(t.full)) {
        paneCwdByFull.set(t.full, nonEmptyString(p.cwd));
      }
      if (!seen.has(t.full)) {
        seen.add(t.full);
        out.push(t);
      }
    }
    return out;
  };

  const activeTabTerminals = collectPaneTerminals(activeTabPanes);
  const otherSpaceTerminals = collectPaneTerminals(otherSpacePanes);
  const spaceTerminals = [...activeTabTerminals];
  const spaceTerminalSet = new Set(activeTabTerminals.map((t) => t.full));
  for (const t of otherSpaceTerminals) {
    if (!spaceTerminalSet.has(t.full)) {
      spaceTerminalSet.add(t.full);
      spaceTerminals.push(t);
    }
  }

  const effectiveTerminal = (t) => {
    if (!t) return null;
    if (t.cwd) return t;
    const fallbackCwd = paneCwdByFull.get(t.full) ?? null;
    return fallbackCwd ? { ...t, cwd: fallbackCwd } : t;
  };

  const wsFor = (t) => matchWorkspaceForCwd(effectiveTerminal(t)?.cwd, workspaces, pathUnder);
  const finish = (t) => {
    const eff = effectiveTerminal(t);
    return eff ? toAgentSummary(eff, wsFor(eff), liveTerminalsCount) : null;
  };

  const prevLive = findLiveTerminal(liveHost, prevAgent, spaceHost);
  const prevInActiveSpace = Boolean(
    prevLive && (spaceTerminalSet.size === 0 || spaceTerminalSet.has(prevLive.full))
  );
  const prevReportingInSpace = Boolean(prevLive && isReportingTerminal(prevLive) && prevInActiveSpace);

  const focusedLive = focused?.terminal ? findLiveTerminal(liveHost, focused.terminal, spaceHost) : null;

  // Step 2: Check focused terminal on the active host.
  if (focusedLive) {
    const focusedEff = effectiveTerminal(focusedLive);
    const focusedReporting = isReportingTerminal(focusedEff);
    const focusedWs = wsFor(focusedEff);

    if (focusedReporting) {
      return finish(focusedEff);
    }
    // Smart latching rule: focusing a non-reporting shell in the same space does not clobber a still-live reporting agent.
    if (prevReportingInSpace) {
      return finish(prevLive);
    }
    if (focusedWs) {
      return finish(focusedEff);
    }
  }

  // Step 3: Focused terminal is null (e.g., user clicked into P4 Sidecar or wide diff pane).
  if (!focused?.terminal && prevLive && prevInActiveSpace) {
    return finish(prevLive);
  }

  // Step 4: Inspect active tab / active space panes, then host-wide reporting agents.
  const pickFromSpace = () => {
    // (a) Pane whose terminal is a live reporting agent in a registered P4 workspace (active tab first).
    const a =
      activeTabTerminals.find((t) => isReportingTerminal(t) && wsFor(t) !== null) ||
      spaceTerminals.find((t) => isReportingTerminal(t) && wsFor(t) !== null);
    if (a) return a;

    // (b) Any live reporting agent in the active space.
    const b =
      activeTabTerminals.find((t) => isReportingTerminal(t)) ||
      spaceTerminals.find((t) => isReportingTerminal(t));
    if (b) return b;

    // (c) Any pane terminal in a registered P4 workspace.
    const c =
      activeTabTerminals.find((t) => wsFor(t) !== null) ||
      spaceTerminals.find((t) => wsFor(t) !== null);
    if (c) return c;

    return null;
  };

  const spacePick = pickFromSpace();
  if (spacePick) return finish(spacePick);

  // If focused terminal is null and active space had no candidates, keep live prevAgent on active host if possible.
  if (!focused?.terminal && prevLive) {
    return finish(prevLive);
  }

  // (d) Any live reporting agent on the same host (preferring one in a registered workspace).
  const hostPick =
    liveHost.find((t) => isReportingTerminal(t) && wsFor(t) !== null) ||
    liveHost.find((t) => isReportingTerminal(t)) ||
    null;

  return hostPick ? finish(hostPick) : null;
}

/**
 * List live candidate agent terminals on the active space's host, ordered with reporting agents first,
 * followed by workspace-matched terminals.
 */
export function listHostAgents({
  activeSpace = null,
  terminals = [],
  workspaces = [],
  pathUnder,
} = {}) {
  const spaceHost = activeSpace?.machine ?? null;
  const liveHost = normalizeHostLiveTerminals(terminals, spaceHost);
  const liveTerminalsCount = liveHost.length;

  const candidates = [];
  for (let i = 0; i < liveHost.length; i++) {
    const t = liveHost[i];
    const ws = matchWorkspaceForCwd(t.cwd, workspaces, pathUnder);
    const reporting = isReportingTerminal(t);
    if (!reporting && !ws) continue;
    const tier = reporting ? (ws ? 0 : 1) : 2;
    candidates.push({ tier, index: i, summary: toAgentSummary(t, ws, liveTerminalsCount) });
  }

  candidates.sort((a, b) => a.tier - b.tier || a.index - b.index);
  return candidates.map((c) => c.summary);
}

/**
 * Detect OSC 7501 turn start/end transitions between `prevMap` and current `rawTerminals`.
 * Never emits on initial observation (`prevMap.size === 0` or first time seeing a terminal).
 */
export function detectTurnTransitions(prevMap, rawTerminals, workspaces, opts = {}) {
  const prev = prevMap instanceof Map ? prevMap : new Map();
  const isInitial = prev.size === 0;
  const includeUnmatched = Boolean(opts?.includeUnmatched);
  const pathUnderFn = opts?.pathUnder;
  const defaultOn = opts?.defaultOn ?? null;

  const nextMap = new Map();
  const transitions = [];

  for (const raw of Array.isArray(rawTerminals) ? rawTerminals : []) {
    const t = normalizeTerminalRecord(raw, defaultOn);
    if (!t || t.state === "finished") continue;

    const agentLabel = t.agent || t.name || "agent";
    nextMap.set(t.full, {
      status: t.status,
      turn: t.turn,
      cwd: t.cwd,
      agent: agentLabel,
    });

    if (isInitial) continue;
    const before = prev.get(t.full);
    if (!before) continue;

    const ws = matchWorkspaceForCwd(t.cwd, workspaces, pathUnderFn);
    const workspaceId = ws?.workspace_id ?? ws?.id ?? null;
    if (!workspaceId && !includeUnmatched) continue;

    const prevTurn = Number.isFinite(Number(before.turn)) ? Number(before.turn) : 0;
    const turnEnded = t.turn > prevTurn || (before.status === "working" && t.status !== "working");
    const turnStarted = before.status !== "working" && t.status === "working";

    const base = {
      host: t.on ?? null,
      localId: t.localId,
      full: t.full,
      turn: t.turn,
      agent: agentLabel,
      cwd: t.cwd,
      workspaceId,
    };

    if (turnEnded) {
      transitions.push({
        ...base,
        event: "end",
        state: t.status === "working" ? "done" : (t.status || "done"),
      });
    }
    if (turnStarted) {
      transitions.push({
        ...base,
        event: "start",
        state: "working",
      });
    }
  }

  return { nextMap, transitions };
}

/**
 * Format an epoch millisecond timestamp relative to `nowMs`.
 * Returns `"just now"` (<5s), `"12s ago"`, `"4m ago"`, `"2h ago"`, `"3d ago"`, or `""` for invalid/null inputs.
 */
export function formatRelativeTime(epochMs, nowMs = Date.now()) {
  if (epochMs == null || epochMs === "" || typeof epochMs === "boolean") return "";
  const ts = Number(epochMs);
  const now = Number(nowMs);
  if (!Number.isFinite(ts) || ts <= 0 || !Number.isFinite(now)) return "";

  const sec = Math.max(0, Math.floor((now - ts) / 1000));
  if (sec < 5) return "just now";
  if (sec < 60) return `${sec}s ago`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min}m ago`;
  const hr = Math.floor(min / 60);
  if (hr < 24) return `${hr}h ago`;
  const day = Math.floor(hr / 24);
  return `${day}d ago`;
}

/**
 * Return the rolling window duration in milliseconds for `"5m"`, `"15m"`, `"1h"`, or `null`.
 */
export function windowDurationMs(mode) {
  if (typeof mode !== "string") return null;
  return WINDOW_DURATION_MS[mode.trim()] ?? null;
}

function formatWindowMsLabel(ms) {
  const n = Number(ms);
  if (!Number.isFinite(n) || n <= 0) return null;
  if (n % 3_600_000 === 0) return `Last ${n / 3_600_000}h`;
  if (n % 60_000 === 0) return `Last ${n / 60_000}m`;
  if (n % 1000 === 0) return `Last ${n / 1000}s`;
  return null;
}

/**
 * Format a diff/recent basis descriptor (string or object) into a compact UI badge label,
 * e.g. `"Turn #4"`, `"Live"`, `"Last 15m"`, `"P4 Have"`.
 */
export function formatBasisLabel(basis) {
  if (basis == null) return "P4 Have";

  if (typeof basis === "string") {
    const s = basis.trim();
    if (!s) return "P4 Have";
    const lower = s.toLowerCase();
    if (lower === "have" || lower === "p4-have" || lower === "p4_have" || lower === "p4") {
      return "P4 Have";
    }
    if (lower === "live" || lower === "working") return "Live";
    if (lower === "last-turn" || lower === "turn") return "Last Turn";
    if (lower === "all") return "All CLs";
    if (lower === "5m" || lower === "15m" || lower === "1h") return `Last ${lower}`;

    const turnMatch = s.match(/^turn[:#\s-]*(\d+)$/i);
    if (turnMatch) return `Turn #${Number(turnMatch[1])}`;

    const sinceMatch = s.match(/^(?:since[_:-]?)(\d+[smhd])$/i);
    if (sinceMatch) return `Last ${sinceMatch[1].toLowerCase()}`;

    const durMatch = s.match(/^(\d+[smhd])$/i);
    if (durMatch) return `Last ${durMatch[1].toLowerCase()}`;

    return s;
  }

  if (typeof basis === "object") {
    const explicit = nonEmptyString(basis.label);
    if (explicit) return explicit;

    const kind = String(basis.kind ?? basis.type ?? basis.mode ?? "").trim().toLowerCase();
    const turnVal = Number(basis.turn);
    const hasTurn = basis.turn != null && basis.turn !== "" && Number.isFinite(turnVal) && turnVal > 0;
    const isLive = Boolean(basis.live || basis.working);

    if (kind === "live" || kind === "working") return "Live";
    if (kind === "have" || kind === "p4-have" || kind === "p4_have" || kind === "p4") return "P4 Have";

    if (kind === "turn" || kind === "last-turn" || kind === "checkpoint") {
      if (hasTurn) return `Turn #${Math.floor(turnVal)}`;
      if (isLive) return "Live";
      return "Last Turn";
    }

    if (kind === "window" || /^\d+[smhd]$/i.test(kind)) {
      const win = nonEmptyString(basis.window) || (kind !== "window" ? kind : null);
      if (win) return `Last ${win}`;
      const fromMs = formatWindowMsLabel(basis.window_ms ?? basis.windowMs);
      if (fromMs) return fromMs;
      return "Window";
    }

    if (isLive) return "Live";
    if (hasTurn) return `Turn #${Math.floor(turnVal)}`;
    const win = nonEmptyString(basis.window);
    if (win) return `Last ${win}`;
    const fromMs = formatWindowMsLabel(basis.window_ms ?? basis.windowMs);
    if (fromMs) return fromMs;
  }

  return "P4 Have";
}
