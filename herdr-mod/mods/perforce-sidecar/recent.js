// Pure ES module for active Herdr agent resolution/latching, remote `<machine>/tN` terminal address parsing,
// OSC 7501 turn transition detection, and recent-changes time/window/basis formatting.
// Strictly pure ES module — zero runtime or UI host imports.

export const RECENT_MODES = ["all", "last-turn", "marker", "5m", "15m", "1h"];

export const MODE_LABELS = {
  all: "All CLs",
  "last-turn": "Turns",
  marker: "Tracked",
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
    if (lower === "marker" || lower === "tracked") return "Tracked";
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
    if (kind === "marker" || kind === "tracked" || basis.sinceMarker) return "Tracked";
    if (kind === "have" || kind === "p4-have" || kind === "p4_have" || kind === "p4") return "P4 Have";

    if (kind === "turn_range" || kind === "turn-range" || kind === "range") {
      const fromVal = Number(basis.fromTurn ?? basis.from_turn);
      const toVal = Number(basis.toTurn ?? basis.to_turn);
      if (Number.isFinite(fromVal) && fromVal > 0 && Number.isFinite(toVal) && toVal > 0) {
        return fromVal === toVal
          ? `Turn #${Math.floor(fromVal)}`
          : `Turns #${Math.floor(fromVal)}–#${Math.floor(toVal)}`;
      }
      return "Turn Range";
    }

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

/* -------------------------------------------------------------------------- */
/* Turn Timeline & Picker Helpers                                             */
/* -------------------------------------------------------------------------- */

function resolveTurnStatus(turn) {
  const status = String(turn?.status ?? "").trim().toLowerCase();
  if (status === "working") {
    return { statusKind: "live", statusLabel: "Live", isLive: true };
  }
  if (status === "blocked") {
    return { statusKind: "blocked", statusLabel: "Blocked", isLive: true };
  }
  if (Boolean(turn?.is_live)) {
    return { statusKind: "live", statusLabel: "Live", isLive: true };
  }
  return { statusKind: "done", statusLabel: "Done", isLive: false };
}

/**
 * Describe a turn's position within a newest-first `availableTurns` array.
 * Returns `{ index, total, positionLabel, isLatest, isHistorical, statusLabel, isLive }`.
 */
export function describeTurnPosition(turn, availableTurns) {
  const list = Array.isArray(availableTurns) ? availableTurns : [];
  const total = list.length;

  let index = -1;
  if (turn && typeof turn === "object" && total > 0) {
    if (turn.id != null) {
      index = list.findIndex((item) => item && item.id != null && item.id === turn.id);
    }
    if (index < 0 && turn.logical_turn != null) {
      index = list.findIndex(
        (item) => item && item.logical_turn != null && item.logical_turn === turn.logical_turn
      );
    }
  }

  const matched = index >= 0 ? list[index] : null;
  const effectiveTurn = turn && typeof turn === "object"
    ? {
        status: turn.status ?? matched?.status ?? null,
        is_live: turn.is_live ?? matched?.is_live ?? false,
      }
    : matched;

  const { statusLabel, isLive } = resolveTurnStatus(effectiveTurn);
  const isHistorical = index > 0;
  const isLatest = !isHistorical;

  let positionLabel;
  if (index > 0) {
    positionLabel = `${index + 1}/${total}`;
  } else if (index === 0) {
    positionLabel = total > 1 ? `1/${total}` : "Latest";
  } else {
    positionLabel = turn ? "Latest" : "";
  }

  return {
    index,
    total,
    positionLabel,
    isLatest,
    isHistorical,
    statusLabel,
    isLive,
  };
}

/**
 * Format a turn's `files_preview` array into a compact human-scannable summary such as
 * `"PlayerCharacter.h, Weapon.cpp +2"`.
 */
export function formatTurnFilesPreview(filesPreview, fileCount = 0, maxChars = 42) {
  const list = Array.isArray(filesPreview)
    ? filesPreview.map((s) => nonEmptyString(String(s ?? ""))).filter(Boolean)
    : [];
  if (list.length === 0) return "";
  const total = Math.max(list.length, Number.isFinite(Number(fileCount)) ? Math.floor(Number(fileCount)) : 0);
  const shown = [];
  let len = 0;
  for (let i = 0; i < list.length; i++) {
    const name = list[i];
    const nextLen = shown.length === 0 ? name.length : len + 2 + name.length;
    if (shown.length > 0 && nextLen > maxChars) break;
    shown.push(name);
    len = nextLen;
  }
  const remaining = Math.max(0, total - shown.length);
  return remaining > 0 ? `${shown.join(", ")} +${remaining}` : shown.join(", ");
}

/**
 * Format a multi-turn range label such as `"Turns #2–#4"` (or `"Turn #2 → Latest"` when requested).
 */
export function formatTurnRangeLabel(fromTurn, toTurn, opts = {}) {
  const fromNum = fromTurn?.logical_turn ?? fromTurn?.turn ?? fromTurn?.id ?? null;
  const toNum = toTurn?.logical_turn ?? toTurn?.turn ?? toTurn?.id ?? null;
  if (fromNum == null && toNum == null) return "Turn Range";
  if (fromNum != null && (toNum == null || String(fromNum) === String(toNum))) {
    return `Turn #${fromNum}`;
  }
  if (opts?.preferLatestLabel && opts?.isToLatest && fromNum != null) {
    return `Turn #${fromNum} → Latest`;
  }
  if (fromNum != null && toNum != null) {
    return `Turns #${fromNum}–#${toNum}`;
  }
  return `Turn #${toNum}`;
}

/**
 * Normalize any two turn IDs against a newest-first `availableTurns` array into a chronological
 * range `{ fromTurnId, toTurnId, fromTurn, toTurn, turnCount, isSingle, isToLatest }`.
 */
export function normalizeTurnRangeSelection(anchorId, clickedId, availableTurns) {
  const list = Array.isArray(availableTurns) ? availableTurns : [];
  if (list.length === 0) return null;
  const aIdx = anchorId != null ? list.findIndex((t) => t && t.id === anchorId) : -1;
  const bIdx = clickedId != null ? list.findIndex((t) => t && t.id === clickedId) : -1;
  if (aIdx < 0 && bIdx < 0) return null;
  const idxA = aIdx >= 0 ? aIdx : bIdx;
  const idxB = bIdx >= 0 ? bIdx : aIdx;
  // availableTurns is newest-first: larger index is older (`fromTurn`), smaller index is newer (`toTurn`).
  const olderIdx = Math.max(idxA, idxB);
  const newerIdx = Math.min(idxA, idxB);
  const fromTurn = list[olderIdx];
  const toTurn = list[newerIdx];
  const isSingle = fromTurn.id === toTurn.id;
  const isToLatest = newerIdx === 0;
  return {
    fromTurnId: fromTurn.id,
    toTurnId: isToLatest ? null : toTurn.id,
    fromTurn,
    toTurn,
    turnCount: olderIdx - newerIdx + 1,
    isSingle,
    isToLatest,
  };
}

/**
 * Filter a newest-first `availableTurns` list to hide zero-edit non-live turns when `hideEmpty` is
 * enabled, while always keeping active, range-endpoint, and live/blocked turns visible.
 */
export function filterVisibleTurns(availableTurns, opts = {}) {
  const list = Array.isArray(availableTurns) ? availableTurns : [];
  const {
    hideEmpty = false,
    activeTurnId = null,
    rangeFromId = null,
    rangeToId = null,
  } = opts || {};

  if (!hideEmpty) {
    let emptyCount = 0;
    for (const t of list) {
      if (!t) continue;
      const { isLive } = resolveTurnStatus(t);
      if (!isLive && (Number(t.file_count) || 0) === 0) emptyCount++;
    }
    return { visibleTurns: list.slice(), hiddenEmptyCount: 0, totalEmptyCount: emptyCount };
  }

  const pinned = new Set([activeTurnId, rangeFromId, rangeToId].filter((id) => id != null));
  const visibleTurns = [];
  let hiddenEmptyCount = 0;
  let totalEmptyCount = 0;
  for (const t of list) {
    if (!t) continue;
    const { isLive } = resolveTurnStatus(t);
    const isEmpty = !isLive && (Number(t.file_count) || 0) === 0;
    if (isEmpty) totalEmptyCount++;
    if (isEmpty && !pinned.has(t.id)) {
      hiddenEmptyCount++;
      continue;
    }
    visibleTurns.push(t);
  }
  return { visibleTurns, hiddenEmptyCount, totalEmptyCount };
}

/**
 * Count how many files in `turnId` are marked reviewed in `reviewedKeys` (Set or Array).
 * When `allowedFileKeys` is provided (e.g. under an active CL filter), only keys whose
 * `<wsId>\0<relPath>` suffix belongs to `allowedFileKeys` are counted so cross-CL reviews
 * cannot falsely satisfy a filtered turn's file_count.
 */
export function countReviewedForTurn(turnId, reviewedKeys, allowedFileKeys = null) {
  if (turnId == null || !reviewedKeys) return 0;
  const allowed = allowedFileKeys
    ? (typeof allowedFileKeys.has === "function" ? allowedFileKeys : new Set(allowedFileKeys))
    : null;
  if (allowed && allowed.size === 0) return 0;
  const prefix = `turn:${String(turnId).trim()}\0`;
  let count = 0;
  for (const k of reviewedKeys) {
    if (typeof k !== "string" || !k.startsWith(prefix)) continue;
    if (allowed && !allowed.has(k.slice(prefix.length))) continue;
    count++;
  }
  return count;
}

/**
 * Find the newest historical turn (index >= 1) whose files have all been marked reviewed,
 * returning the span of newer turns since it (`{ reviewedTurn, fromTurn, toTurn, newTurnCount }`)
 * or `null` when no such anchor exists.
 *
 * When `opts.clFilter` is active, only turns with an exact scoped file-key set in
 * `opts.scopedFileKeysByTurn` are evaluated so reviews from other CLs never produce false matches.
 */
export function findSinceLastReviewedCandidate(availableTurns, reviewedKeys, opts = {}) {
  const list = Array.isArray(availableTurns) ? availableTurns : [];
  if (list.length < 2 || !reviewedKeys) return null;
  const clActive = Boolean(opts && opts.clFilter);
  const rawMap = opts?.scopedFileKeysByTurn;
  const scopedMap = rawMap && typeof rawMap.has === "function" && typeof rawMap.get === "function"
    ? rawMap
    : null;
  for (let i = 1; i < list.length; i++) {
    const t = list[i];
    if (!t || t.id == null) continue;
    const fc = Number(t.file_count ?? 0);
    if (!Number.isFinite(fc) || fc <= 0) continue;
    let allowed = null;
    if (clActive) {
      if (!scopedMap || !scopedMap.has(t.id)) continue;
      allowed = scopedMap.get(t.id);
    }
    const rev = countReviewedForTurn(t.id, reviewedKeys, allowed);
    if (rev >= fc) {
      const fromTurn = list[i - 1];
      const toTurn = list[0];
      if (!fromTurn || !toTurn) return null;
      return {
        reviewedTurn: t,
        fromTurn,
        toTurn,
        newTurnCount: i,
      };
    }
  }
  return null;
}

/**
 * Pure projection of the active Turn Bar state (handling optimistic in-flight switches for both
 * single turns and ranges without leaking misleading filtered range counts while in-flight).
 */
export function resolveTurnBarState({
  recentMode = "last-turn",
  recentBusy = false,
  recentTurnId = null,
  turnRangeFromId = null,
  turnRangeToId = null,
  recentData = null,
} = {}) {
  const availTurns = Array.isArray(recentData?.available_turns) ? recentData.available_turns : [];
  let activeRange = recentMode === "last-turn" ? (recentData?.turn_range ?? null) : null;
  let turn = recentMode === "last-turn" ? (recentData?.turn ?? null) : null;
  let isSwitchingTurn = false;

  if (recentMode === "last-turn" && recentBusy) {
    if (turnRangeFromId !== null) {
      const fromT = availTurns.find((x) => x.id === turnRangeFromId) ?? activeRange?.from_turn ?? null;
      const toT = turnRangeToId !== null
        ? (availTurns.find((x) => x.id === turnRangeToId) ?? activeRange?.to_turn ?? null)
        : (availTurns[0] ?? activeRange?.to_turn ?? null);
      if (
        fromT &&
        toT &&
        (activeRange?.from_turn?.id !== fromT.id || activeRange?.to_turn?.id !== toT.id)
      ) {
        const norm = normalizeTurnRangeSelection(fromT.id, toT.id, availTurns);
        activeRange = {
          from_turn: norm?.fromTurn ?? fromT,
          to_turn: norm?.toTurn ?? toT,
          turn_count: null, // Defer exact span count to backend response while in-flight
          is_to_latest: norm ? norm.isToLatest : turnRangeToId === null,
        };
        turn = activeRange.to_turn;
        isSwitchingTurn = true;
      }
    } else if (recentTurnId !== null && (recentTurnId !== turn?.id || Boolean(activeRange))) {
      const targetTurn = availTurns.find((x) => x.id === recentTurnId);
      if (targetTurn) {
        turn = targetTurn;
        activeRange = null;
        isSwitchingTurn = true;
      }
    } else if (
      recentTurnId === null &&
      availTurns.length > 0 &&
      ((turn && turn.id !== availTurns[0].id) || Boolean(activeRange))
    ) {
      turn = availTurns[0];
      activeRange = null;
      isSwitchingTurn = true;
    }
  }

  const isRange = Boolean(activeRange?.from_turn && activeRange?.to_turn);
  const pos = turn
    ? describeTurnPosition(turn, availTurns)
    : {
        index: -1,
        total: availTurns.length,
        positionLabel: "",
        isLatest: recentTurnId === null,
        isHistorical: recentTurnId !== null,
        statusLabel: "Done",
        isLive: false,
      };
  const isHistorical = isRange
    ? Boolean(!activeRange.is_to_latest)
    : Boolean(turn && (recentTurnId !== null || pos.isHistorical));
  const olderAnchorId = isRange ? activeRange.from_turn.id : turn?.id;
  const newerAnchorId = isRange ? activeRange.to_turn.id : turn?.id;
  const olderIdx = olderAnchorId != null ? availTurns.findIndex((x) => x.id === olderAnchorId) : -1;
  const newerIdx = newerAnchorId != null ? availTurns.findIndex((x) => x.id === newerAnchorId) : -1;

  return {
    availTurns,
    activeRange,
    turn,
    isSwitchingTurn,
    isRange,
    pos,
    isHistorical,
    showSteppers: Boolean(turn || isRange) && availTurns.length > 1,
    hasOlder: olderIdx >= 0 && olderIdx < availTurns.length - 1,
    hasNewer: newerIdx > 0,
  };
}

/**
 * Return true when `turn` occurred at or after an active tracking `marker.started_at_ms`.
 */
export function isTurnSinceMarker(turn, marker) {
  if (!turn || !marker || marker.started_at_ms == null) return false;
  const markMs = Number(marker.started_at_ms);
  if (!Number.isFinite(markMs)) return false;
  const status = String(turn.status ?? "").toLowerCase();
  if (status === "working" || status === "blocked" || Boolean(turn.is_live)) return true;
  const started = Number(turn.started_at_ms ?? NaN);
  const ended = Number(turn.ended_at_ms ?? NaN);
  if (Number.isFinite(started) && started >= markMs) return true;
  if (Number.isFinite(ended) && ended > markMs) return true;
  return false;
}

/**
 * Format a compact summary for an active tracking marker, e.g. `"since 4m ago · 2 turns"`.
 */
export function formatMarkerSummary(marker, nowMs = Date.now()) {
  if (!marker || marker.started_at_ms == null) return "No active marker";
  const rel = formatRelativeTime(marker.started_at_ms, nowMs) || "just now";
  const turns = Number(marker.turns_since ?? 0);
  const label = nonEmptyString(marker.label);
  const parts = [label ? `${label} · ${rel}` : `since ${rel}`];
  if (Number.isFinite(turns) && turns > 0) {
    parts.push(`${turns} turn${turns === 1 ? "" : "s"}`);
  }
  return parts.join(" · ");
}

/**
 * Pure projection of the inline collapsible Turn Timeline model.
 */
export function buildTurnTimelineModel({
  availableTurns = [],
  turnRange = null,
  turn = null,
  recentTurnId = null,
  turnRangeFromId = null,
  turnRangeToId = null,
  turnRangePickMode = false,
  hideEmptyTurns = false,
  reviewedKeys = null,
  anchorId = null,
  clFilter = null,
  scopedFileKeysByTurn = null,
  trackingMarker = null,
} = {}) {
  const availTurns = Array.isArray(availableTurns) ? availableTurns : [];
  if (availTurns.length === 0) return null;

  const rangeFromId = turnRangeFromId ?? turnRange?.from_turn?.id ?? null;
  const rangeToId = rangeFromId != null
    ? (turnRangeToId ?? turnRange?.to_turn?.id ?? availTurns[0]?.id ?? null)
    : null;
  const isRange = rangeFromId != null && rangeToId != null && rangeFromId !== rangeToId;
  const activeTurnId = isRange
    ? null
    : (recentTurnId ?? turn?.id ?? availTurns[0]?.id ?? null);

  const { visibleTurns, hiddenEmptyCount, totalEmptyCount } = filterVisibleTurns(availTurns, {
    hideEmpty: hideEmptyTurns,
    activeTurnId,
    rangeFromId: isRange ? rangeFromId : null,
    rangeToId: isRange ? rangeToId : null,
  });

  const fromIdxFull = isRange ? availTurns.findIndex((x) => x.id === rangeFromId) : -1;
  const toIdxFull = isRange ? availTurns.findIndex((x) => x.id === rangeToId) : -1;
  const spanLo = fromIdxFull >= 0 && toIdxFull >= 0 ? Math.min(fromIdxFull, toIdxFull) : -1;
  const spanHi = fromIdxFull >= 0 && toIdxFull >= 0 ? Math.max(fromIdxFull, toIdxFull) : -1;

  const clActive = Boolean(clFilter);
  const scopedMap = scopedFileKeysByTurn && typeof scopedFileKeysByTurn.has === "function" && typeof scopedFileKeysByTurn.get === "function"
    ? scopedFileKeysByTurn
    : null;

  const items = visibleTurns.map((t) => {
    const fullIdx = availTurns.findIndex((x) => x.id === t.id);
    const isLatest = fullIdx === 0;
    const isFrom = isRange && t.id === rangeFromId;
    const isTo = isRange && t.id === rangeToId;
    const inRange = isRange && spanLo >= 0 && fullIdx >= spanLo && fullIdx <= spanHi;
    const isSelected = isRange ? (isFrom || isTo) : (t.id === activeTurnId);
    const rangeEdge = isFrom ? "From" : (isTo ? "To" : "");
    const reviewedCount = clActive
      ? (scopedMap?.has(t.id) ? countReviewedForTurn(t.id, reviewedKeys, scopedMap.get(t.id)) : 0)
      : countReviewedForTurn(t.id, reviewedKeys);
    return {
      key: `turn:${t.id}`,
      turn: t,
      isSelected,
      inRange,
      rangeEdge,
      isLatest,
      sinceMarker: isTurnSinceMarker(t, trackingMarker),
      reviewedCount,
      pickMode: turnRangePickMode,
    };
  });

  const effAnchorId = anchorId ?? rangeFromId ?? activeTurnId ?? availTurns[0]?.id ?? null;
  const anchorTurn = availTurns.find((x) => x.id === effAnchorId) ?? availTurns[0];
  const singleHistorical = !isRange && activeTurnId != null && availTurns.length > 1 && availTurns[0]?.id !== activeTurnId;
  const sinceReviewed = !turnRangePickMode
    ? findSinceLastReviewedCandidate(availTurns, reviewedKeys, {
        clFilter,
        scopedFileKeysByTurn: scopedMap,
      })
    : null;
  const showSinceReviewed = Boolean(
    sinceReviewed &&
    !(isRange && rangeFromId === sinceReviewed.fromTurn.id && rangeToId === sinceReviewed.toTurn.id) &&
    !(!isRange && sinceReviewed.newTurnCount === 1 && activeTurnId === sinceReviewed.toTurn.id)
  );

  return {
    availTurns,
    isRange,
    activeTurnId,
    items,
    hiddenEmptyCount,
    totalEmptyCount,
    anchorTurn,
    singleHistorical,
    sinceReviewed,
    showSinceReviewed,
    showHideEmptyBtn: totalEmptyCount > 0 || hideEmptyTurns,
  };
}

/**
 * Format a turn record into concise display fields for the Turn History Picker overlay & timeline.
 * Returns `{ label, sublabel, badge, statusKind }`.
 */
export function formatTurnPickerItem(t, opts = {}) {
  const {
    isCurrent = false,
    isLatest = false,
    nowMs = Date.now(),
    reviewedCount = 0,
  } = opts || {};
  if (!t || typeof t !== "object") {
    return { label: "Turn", sublabel: "", badge: "", statusKind: "done" };
  }

  const { statusKind, statusLabel } = resolveTurnStatus(t);
  const turnNum = t.logical_turn ?? t.turn ?? t.id;
  const turnTitle = turnNum != null && turnNum !== "" ? `Turn #${turnNum}` : "Turn";

  const timeMs = statusKind === "done"
    ? (t.ended_at_ms ?? t.started_at_ms ?? null)
    : (t.started_at_ms ?? t.ended_at_ms ?? null);
  const relTime = formatRelativeTime(timeMs, nowMs);

  const rawCount = t.file_count;
  const parsedCount =
    rawCount != null && rawCount !== "" && typeof rawCount !== "boolean" ? Number(rawCount) : NaN;
  const fileCountNum = Number.isFinite(parsedCount) && parsedCount >= 0 ? Math.floor(parsedCount) : null;
  const filePart = fileCountNum !== null ? `${fileCountNum}f` : null;
  const filesPreviewText = formatTurnFilesPreview(t.files_preview, fileCountNum ?? 0, 38);

  const parts = [turnTitle];
  if (statusKind === "live" || statusKind === "blocked") {
    parts.push(statusLabel);
  } else if (relTime) {
    parts.push(relTime);
  }
  if (filePart !== null) {
    parts.push(filePart);
  }

  let badge = "";
  let suffix = "";
  if (isCurrent && isLatest) {
    badge = "Current · Latest";
    suffix = " (Current)";
  } else if (isCurrent) {
    badge = "Current";
    suffix = " (Current)";
  } else if (isLatest) {
    badge = "Latest";
    suffix = " (Latest)";
  }

  const subParts = [];
  if (filesPreviewText) {
    subParts.push(filesPreviewText);
  }
  const clNum = nonEmptyString(t.cl_number);
  if (clNum) {
    subParts.push(clNum === "default" ? "default CL" : `CL #${clNum}`);
  }
  const rawAdded = Number(t.added_total ?? 0);
  const rawDeleted = Number(t.deleted_total ?? 0);
  const addedTotal = Number.isFinite(rawAdded) && rawAdded > 0 ? Math.floor(rawAdded) : 0;
  const deletedTotal = Number.isFinite(rawDeleted) && rawDeleted > 0 ? Math.floor(rawDeleted) : 0;
  if (addedTotal + deletedTotal > 0) {
    subParts.push(`+${addedTotal}/-${deletedTotal}`);
  }
  const revNum = Number.isFinite(Number(reviewedCount)) ? Math.floor(Number(reviewedCount)) : 0;
  if (revNum > 0 && fileCountNum && fileCountNum > 0) {
    subParts.push(revNum >= fileCountNum ? `${fileCountNum}/${fileCountNum} reviewed` : `${revNum}/${fileCountNum} reviewed`);
  }
  const agent = nonEmptyString(t.agent_name) || nonEmptyString(t.agent);
  const term = nonEmptyString(t.terminal_id) || nonEmptyString(t.terminal);
  if (agent && term) {
    subParts.push(`${agent} (${term})`);
  } else if (agent) {
    subParts.push(agent);
  } else if (term) {
    subParts.push(term);
  }
  if ((statusKind === "live" || statusKind === "blocked") && relTime) {
    subParts.push(`started ${relTime}`);
  } else if (statusKind === "done") {
    const endState = nonEmptyString(t.end_state);
    if (endState && endState.toLowerCase() !== "done") {
      subParts.push(endState);
    }
  }

  return {
    label: `${parts.join(" · ")}${suffix}`,
    sublabel: subParts.join(" · "),
    badge,
    statusKind,
  };
}

/* -------------------------------------------------------------------------- */
/* Diff Basis Provenance Parser & Formatter                                   */
/* -------------------------------------------------------------------------- */

const BASIS_PROVENANCE_MAP = {
  turn_start: { shortLabel: "Turn snapshot", tone: "ok", isFallback: false },
  marker_start: { shortLabel: "Marker snapshot", tone: "ok", isFallback: false },
  prior_rev: { shortLabel: "Prior snapshot", tone: "ok", isFallback: false },
  hook_pre: { shortLabel: "Pre-edit hook", tone: "ok", isFallback: false },
  new_file: { shortLabel: "New file", tone: "ok", isFallback: false },
  p4_have: { shortLabel: "P4 have fallback", tone: "warn", isFallback: true },
};

export const CANONICAL_BASIS_SOURCES = Object.freeze(Object.keys(BASIS_PROVENANCE_MAP));

/**
 * Extract the canonical baseline source token from `px file-diff`'s `basis_label`
 * (e.g. `"Turn #3 (turn_start)"` -> `"turn_start"`), falling back to `fallbackSource`.
 */
export function parseBasisSource(basisLabel, fallbackSource = null) {
  const s = nonEmptyString(basisLabel);
  if (s) {
    const parenMatch = s.match(/\(([^()]+)\)\s*\)*\s*$/);
    if (parenMatch) {
      const inner = nonEmptyString(parenMatch[1]);
      if (inner) return inner.toLowerCase();
    } else if (/^[a-z0-9][a-z0-9_-]*$/i.test(s)) {
      return s.toLowerCase();
    }
  }
  const fb = nonEmptyString(fallbackSource);
  return fb ? fb.toLowerCase() : null;
}

/**
 * Build honest UI provenance metadata for the currently displayed diff basis.
 * Returns `{ source, shortLabel, comparisonText, detail, tone, isFallback, isHistorical }`.
 */
export function formatBasisProvenance(opts = {}) {
  const {
    meta = null,
    selBasis = null,
    isOpened = true,
    showingRecent = true,
  } = opts || {};

  const source = parseBasisSource(
    meta?.basis_label,
    selBasis?.baselineSource ?? selBasis?.baseline_source ?? null
  );

  if (!showingRecent) {
    if (isOpened) {
      const haveRev = meta?.have_rev ?? meta?.haveRev ?? selBasis?.haveRev ?? null;
      const hasHaveRev = haveRev != null && haveRev !== "";
      return {
        source,
        shortLabel: "P4 Have",
        comparisonText: hasHaveRev ? `P4 have #${haveRev} → Working copy` : "P4 have → Working copy",
        detail: "Cumulative changelist diff against your synced Perforce revision",
        tone: "muted",
        isFallback: false,
        isHistorical: false,
      };
    }
    return {
      source,
      shortLabel: "Full File",
      comparisonText: "Full local file (unopened)",
      detail: "Local file tracked via edit hooks — not opened in Perforce",
      tone: "muted",
      isFallback: false,
      isHistorical: false,
    };
  }

  const isHistorical = Boolean(selBasis?.isHistorical);
  const isRange = Boolean(selBasis?.isRange);
  const isMarker = Boolean(selBasis?.isMarker || selBasis?.sinceMarker);
  const markerTurnsSince = Number(selBasis?.markerTurnsSince ?? 0);
  const rangeTurnCount = Number(selBasis?.rangeTurnCount ?? 0);
  const fromLogical = selBasis?.fromTurnLogical ?? null;
  const toLogical = selBasis?.toTurnLogical ?? null;
  const mapped = source ? BASIS_PROVENANCE_MAP[source] ?? null : null;
  const basisLabelText = nonEmptyString(selBasis?.label);

  const shortLabel = mapped ? mapped.shortLabel : (basisLabelText || "Recent delta");
  const tone = mapped ? mapped.tone : "muted";
  const isFallback = mapped ? mapped.isFallback : false;

  let comparisonText;
  if (isMarker) {
    const turnsSuffix = Number.isFinite(markerTurnsSince) && markerTurnsSince > 0
      ? ` (${markerTurnsSince} turn${markerTurnsSince === 1 ? "" : "s"})`
      : "";
    comparisonText = isFallback
      ? "P4 have → Working copy (fallback)"
      : `Tracking marker → Working copy${turnsSuffix}`;
  } else if (isRange) {
    const countSuffix = rangeTurnCount > 1 ? ` (${rangeTurnCount} turns)` : "";
    if (isFallback) {
      comparisonText = isHistorical && toLogical != null
        ? `P4 have → Turn #${toLogical} end (fallback)`
        : "P4 have → Working copy (fallback)";
    } else if (isHistorical && fromLogical != null && toLogical != null) {
      comparisonText = `Turn #${fromLogical} start → Turn #${toLogical} end${countSuffix} (frozen)`;
    } else if (fromLogical != null) {
      comparisonText = `Turn #${fromLogical} start → Working copy${countSuffix}`;
    } else if (basisLabelText) {
      comparisonText = `${basisLabelText} → Working copy${countSuffix}`;
    } else {
      comparisonText = `Turn range → Working copy${countSuffix}`;
    }
  } else if (isHistorical && basisLabelText) {
    comparisonText = isFallback
      ? `P4 have → ${basisLabelText} end (fallback)`
      : `${basisLabelText} start → end (frozen)`;
  } else if (basisLabelText) {
    comparisonText = isFallback
      ? "P4 have → Working copy (fallback)"
      : `${basisLabelText} → Working copy`;
  } else {
    comparisonText = isFallback
      ? "P4 have → Working copy (fallback)"
      : "Recent baseline → Working copy";
  }

  const rawBasisLabel = nonEmptyString(meta?.basis_label);
  let detail = isFallback
    ? `${shortLabel}: ${comparisonText} — no local snapshot existed, diff fell back to P4 have`
    : `${shortLabel}: ${comparisonText}`;
  if (rawBasisLabel) {
    detail += ` (${rawBasisLabel})`;
  }

  return {
    source,
    shortLabel,
    comparisonText,
    detail,
    tone,
    isFallback,
    isHistorical,
  };
}

/* -------------------------------------------------------------------------- */
/* Recent File Sorting & Review Progress Keys                                 */
/* -------------------------------------------------------------------------- */

export const RECENT_SORT_MODES = ["recent", "path", "delta"];

export const SORT_LABELS = {
  recent: "Alerts/Recent",
  path: "CL / Path",
  delta: "Largest Δ",
};

function entryFile(e) {
  return e && typeof e === "object" && e.f && typeof e.f === "object" ? e.f : (e || {});
}

function entryRf(e) {
  return e && typeof e === "object" && e.rf && typeof e.rf === "object" ? e.rf : null;
}

function defaultRiskScore(entry) {
  const f = entryFile(entry);
  if ((Array.isArray(f.overlaps) && f.overlaps.length > 0) || Boolean(f.hasOverlap || f.overlap)) {
    return 4;
  }
  if (Boolean(f.unresolved)) {
    return 3;
  }
  if (Boolean(f.other_lock || f.otherLock)) {
    return 2;
  }
  const haveRev = f.have_rev ?? f.haveRev;
  const headRev = f.head_rev ?? f.headRev;
  const outdated =
    Boolean(f.outdated) ||
    (haveRev != null && headRev != null && Number(haveRev) < Number(headRev));
  if (outdated || Boolean(f.exclusive) || Boolean(f.our_lock || f.ourLock)) {
    return 1;
  }
  return 0;
}

function entryModifiedMs(entry) {
  const f = entryFile(entry);
  const rf = entryRf(entry);
  const raw = f.modified_at_ms ?? rf?.modified_at_ms ?? entry?.modified_at_ms ?? entry?.modifiedAtMs ?? null;
  if (raw == null || raw === "" || typeof raw === "boolean") return null;
  const n = Number(raw);
  return Number.isFinite(n) ? n : null;
}

function entryRelPath(entry) {
  const f = entryFile(entry);
  const rf = entryRf(entry);
  return String(f.rel_path ?? rf?.rel_path ?? entry?.relPath ?? entry?.rel_path ?? "");
}

function entryWorkspaceName(entry) {
  const rf = entryRf(entry);
  return String(
    entry?.workspaceName ??
    entry?.workspace_name ??
    entry?.ws?.name ??
    rf?.workspace_name ??
    entry?.ws?.workspace_id ??
    entry?.workspace_id ??
    ""
  );
}

function entryIsOpened(entry) {
  if (!entry || typeof entry !== "object") return false;
  if (entry.f && typeof entry.f === "object") {
    if (entry.f.is_opened !== undefined) return Boolean(entry.f.is_opened);
    return Boolean(entry.f.depot_path);
  }
  if (entry.isOpened !== undefined) return Boolean(entry.isOpened);
  if (entry.is_opened !== undefined) return Boolean(entry.is_opened);
  const rf = entryRf(entry);
  if (rf && rf.is_opened !== undefined) return Boolean(rf.is_opened);
  return Boolean(entry.depot_path ?? entry.depot);
}

function entryClSortKey(entry) {
  if (!entryIsOpened(entry)) {
    return { group: 3, num: 0, text: "" };
  }
  const rf = entryRf(entry);
  const rawCl = entry?.cl && typeof entry.cl === "object"
    ? entry.cl.change
    : (entry?.cl ?? rf?.cl ?? "");
  const s = String(rawCl ?? "").trim();
  const lower = s.toLowerCase();
  if (!s || lower === "default") {
    return { group: 1, num: 0, text: "default" };
  }
  if (/^\d+$/.test(s)) {
    return { group: 0, num: Number(s), text: s };
  }
  return { group: 2, num: 0, text: lower };
}

function entryDeltaSize(entry) {
  const f = entryFile(entry);
  const rf = entryRf(entry);
  const rawAdd = Number(f.added ?? rf?.added ?? entry?.added ?? 0);
  const rawDel = Number(f.deleted ?? rf?.deleted ?? entry?.deleted ?? 0);
  const add = Number.isFinite(rawAdd) && rawAdd > 0 ? rawAdd : 0;
  const del = Number.isFinite(rawDel) && rawDel > 0 ? rawDel : 0;
  return add + del;
}

function cmpStringsCI(a, b) {
  const sa = String(a ?? "");
  const sb = String(b ?? "");
  const la = sa.toLowerCase();
  const lb = sb.toLowerCase();
  if (la < lb) return -1;
  if (la > lb) return 1;
  if (sa < sb) return -1;
  if (sa > sb) return 1;
  return 0;
}

function cmpModifiedDesc(aMs, bMs) {
  if (aMs === null && bMs === null) return 0;
  if (aMs === null) return 1;
  if (bMs === null) return -1;
  return bMs - aMs;
}

/**
 * Return a new array of recent-file entries sorted by `"recent"` (Alerts/Recent),
 * `"path"` (CL / Path), or `"delta"` (Largest Δ). Never mutates the input array.
 */
export function sortRecentFiles(entries, mode = "recent", riskScoreFn = null) {
  if (!Array.isArray(entries)) return [];
  const sortMode = RECENT_SORT_MODES.includes(mode) ? mode : "recent";
  const scoreFn = typeof riskScoreFn === "function" ? riskScoreFn : defaultRiskScore;
  const safeScore = (entry) => {
    const val = Number(scoreFn(entry));
    return Number.isFinite(val) ? val : 0;
  };

  const out = entries.slice();
  if (sortMode === "path") {
    out.sort((a, b) => {
      const wsCmp = cmpStringsCI(entryWorkspaceName(a), entryWorkspaceName(b));
      if (wsCmp !== 0) return wsCmp;

      const openCmp = (entryIsOpened(a) ? 0 : 1) - (entryIsOpened(b) ? 0 : 1);
      if (openCmp !== 0) return openCmp;

      const clA = entryClSortKey(a);
      const clB = entryClSortKey(b);
      if (clA.group !== clB.group) return clA.group - clB.group;
      if (clA.group === 0 && clA.num !== clB.num) return clB.num - clA.num;
      if (clA.text !== clB.text) return cmpStringsCI(clA.text, clB.text);

      return cmpStringsCI(entryRelPath(a), entryRelPath(b));
    });
    return out;
  }

  if (sortMode === "delta") {
    out.sort((a, b) => {
      const deltaCmp = entryDeltaSize(b) - entryDeltaSize(a);
      if (deltaCmp !== 0) return deltaCmp;

      const modCmp = cmpModifiedDesc(entryModifiedMs(a), entryModifiedMs(b));
      if (modCmp !== 0) return modCmp;

      return cmpStringsCI(entryRelPath(a), entryRelPath(b));
    });
    return out;
  }

  out.sort((a, b) => {
    const riskCmp = safeScore(b) - safeScore(a);
    if (riskCmp !== 0) return riskCmp;

    const modCmp = cmpModifiedDesc(entryModifiedMs(a), entryModifiedMs(b));
    if (modCmp !== 0) return modCmp;

    return cmpStringsCI(entryRelPath(a), entryRelPath(b));
  });
  return out;
}

/**
 * Build a stable reviewed-state key scoped to `turnId` (when non-null) or rolling `mode`,
 * plus `wsId` and `relPath`.
 */
export function makeReviewKey(opts = {}) {
  const {
    turnId = null,
    mode = "last-turn",
    wsId = "",
    relPath = "",
  } = opts || {};
  const scope = turnId != null && turnId !== ""
    ? `turn:${String(turnId).trim()}`
    : `mode:${nonEmptyString(mode) || "last-turn"}`;
  return `${scope}\0${String(wsId ?? "")}\0${String(relPath ?? "")}`;
}

/* -------------------------------------------------------------------------- */
/* CL-Grouped Recent Rows & Scope Breadcrumbs                                 */
/* -------------------------------------------------------------------------- */

function lookupClDescription(clDescriptions, workspaceId, cl) {
  if (!clDescriptions) return "";
  const fullKey = `${workspaceId}\0${cl}`;
  if (clDescriptions instanceof Map) {
    return nonEmptyString(clDescriptions.get(fullKey)) || nonEmptyString(clDescriptions.get(cl)) || "";
  }
  if (typeof clDescriptions === "object") {
    return nonEmptyString(clDescriptions[fullKey]) || nonEmptyString(clDescriptions[cl]) || "";
  }
  return "";
}

/**
 * Group sorted recent-file entries by `(workspaceId, cl)` and insert compact `recent-group`
 * header rows whenever entries span more than 1 distinct group (or when `alwaysGroup` is true).
 * Returns `{ rows, sizes, fileEntries }` where `fileEntries` preserves the exact top-to-bottom
 * file order rendered in `rows` so keyboard navigation never lands on group headers.
 */
export function buildGroupedRecentRows(sortedEntries, opts = {}) {
  const entries = Array.isArray(sortedEntries) ? sortedEntries : [];
  const {
    alwaysGroup = false,
    groupRowHeight = 22,
    fileRowHeight = 26,
    clDescriptions = null,
  } = opts || {};

  if (entries.length === 0) {
    return { rows: [], sizes: [], fileEntries: [] };
  }

  const groups = new Map();
  for (const entry of entries) {
    if (!entry || typeof entry !== "object") continue;
    const rf = entryRf(entry);
    const f = entryFile(entry);
    const workspaceId = String(
      entry.ws?.workspace_id ?? rf?.workspace_id ?? entry.workspace_id ?? ""
    );
    const workspaceName = String(
      entry.ws?.name ?? rf?.workspace_name ?? entry.workspace_name ?? workspaceId
    );
    const isUnopened = !entryIsOpened(entry);
    const rawCl = entry.cl && typeof entry.cl === "object"
      ? entry.cl.change
      : (entry.cl ?? rf?.cl ?? "");
    const cl = isUnopened ? "unopened" : (nonEmptyString(rawCl) || "default");
    const groupKey = `${workspaceId}\0${cl}`;

    let grp = groups.get(groupKey);
    if (!grp) {
      const desc = isUnopened
        ? ""
        : (nonEmptyString(entry.cl?.description) || lookupClDescription(clDescriptions, workspaceId, cl));
      grp = {
        groupKey,
        cl,
        workspaceId,
        workspaceName,
        description: desc,
        isUnopened,
        entries: [],
        added: 0,
        deleted: 0,
      };
      groups.set(groupKey, grp);
    }

    const rawAdd = Number(rf?.added ?? f.added ?? entry.added ?? 0);
    const rawDel = Number(rf?.deleted ?? f.deleted ?? entry.deleted ?? 0);
    if (Number.isFinite(rawAdd) && rawAdd > 0) grp.added += Math.floor(rawAdd);
    if (Number.isFinite(rawDel) && rawDel > 0) grp.deleted += Math.floor(rawDel);
    grp.entries.push(entry);
  }

  if (!alwaysGroup && groups.size <= 1) {
    const fileEntries = entries.filter((e) => e && typeof e === "object");
    return {
      rows: fileEntries.slice(),
      sizes: fileEntries.map(() => fileRowHeight),
      fileEntries,
    };
  }

  const rows = [];
  const sizes = [];
  const fileEntries = [];
  for (const grp of groups.values()) {
    rows.push({
      kind: "recent-group",
      groupKey: grp.groupKey,
      cl: grp.cl,
      workspaceId: grp.workspaceId,
      workspaceName: grp.workspaceName,
      description: grp.description,
      isUnopened: grp.isUnopened,
      fileCount: grp.entries.length,
      added: grp.added,
      deleted: grp.deleted,
    });
    sizes.push(groupRowHeight);
    for (const entry of grp.entries) {
      rows.push(entry);
      sizes.push(fileRowHeight);
      fileEntries.push(entry);
    }
  }

  return { rows, sizes, fileEntries };
}

/**
 * Format a compact scope breadcrumb such as `"worker-1 · CL #100 · Turn #4 · 2/5"`.
 */
export function formatScopeBreadcrumb(opts = {}) {
  const {
    workspaceName = null,
    allWorkspaces = false,
    clFilter = null,
    turn = null,
    turnRange = null,
    turnPosition = null,
  } = opts || {};

  const parts = [];
  if (allWorkspaces) {
    parts.push("All workspaces");
  } else {
    const ws = nonEmptyString(workspaceName);
    if (ws) parts.push(ws);
  }

  const cl = nonEmptyString(clFilter);
  if (cl) {
    const lower = cl.toLowerCase();
    if (lower === "unopened") parts.push("Unopened");
    else if (lower === "default") parts.push("default CL");
    else parts.push(/^cl\s*#/i.test(cl) ? cl : `CL #${cl}`);
  }

  if (turnRange && typeof turnRange === "object" && turnRange.from_turn && turnRange.to_turn) {
    parts.push(formatTurnRangeLabel(turnRange.from_turn, turnRange.to_turn));
  } else if (turn && typeof turn === "object") {
    const turnNum = turn.logical_turn ?? turn.turn ?? turn.id;
    if (turnNum != null && turnNum !== "") {
      parts.push(`Turn #${turnNum}`);
    }
  }

  const pos = nonEmptyString(turnPosition);
  if (pos && !turnRange) {
    parts.push(pos);
  }

  return parts.join(" · ");
}

/* -------------------------------------------------------------------------- */
/* Recent Scope Compatibility & CL Facet Merging                              */
/* -------------------------------------------------------------------------- */

export function clKind(ws, cl) {
  const explicit = String(cl?.kind || "").trim().toLowerCase();
  if (explicit === "review" || explicit === "work") return explicit;
  const taskKey = String(cl?.task_key || "").trim().toLowerCase();
  if (taskKey.startsWith("review") || taskKey.includes("review-")) return "review";
  const desc = String(cl?.description || "").toLowerCase();
  if (
    desc.includes("#review") ||
    desc.includes("[review]") ||
    /(^|\s)review:/.test(desc) ||
    desc.includes("review handoff") ||
    desc.includes("unshelved from")
  ) {
    return "review";
  }
  return String(ws?.role || "").toLowerCase() === "reviewer" ? "review" : "work";
}

/**
 * Determine whether a numbered `clFilter` should be cleared when switching to `effectiveWsId`.
 * Returns `false` for empty/`"default"`/`"unopened"` CL filters or unscoped/`"__all__"` workspaces,
 * or when `effectiveWsId` owns `clFilter` (via `availableCls` or `wsByMap`).
 * Returns `true` when `availableCls` or `wsByMap` has workspace data and `effectiveWsId` does not own `clFilter`.
 */
export function shouldClearClForWorkspace(clFilter, effectiveWsId, availableCls = null, wsByMap = null) {
  const cl = nonEmptyString(clFilter != null ? String(clFilter) : "");
  const wsId = nonEmptyString(effectiveWsId != null ? String(effectiveWsId) : "");
  if (!cl || cl === "default" || cl === "unopened" || !wsId || wsId === "__all__") {
    return false;
  }

  const cls = Array.isArray(availableCls) ? availableCls : [];
  const hasFacetWsData = cls.some((c) => Boolean(nonEmptyString(c?.workspace_id)));
  const ownsInFacets = cls.some(
    (c) => c && String(c.cl ?? "").trim() === cl && String(c.workspace_id ?? "").trim() === wsId
  );
  if (ownsInFacets) return false;

  let wsRec = null;
  let hasMapWsData = false;
  if (wsByMap instanceof Map) {
    hasMapWsData = wsByMap.has(wsId);
    wsRec = wsByMap.get(wsId) ?? null;
  } else if (wsByMap && typeof wsByMap === "object") {
    hasMapWsData = Object.prototype.hasOwnProperty.call(wsByMap, wsId);
    wsRec = hasMapWsData ? wsByMap[wsId] : null;
  }
  const ownsInWs = Array.isArray(wsRec?.changelists) && wsRec.changelists.some(
    (c) => c && String(c.change ?? "").trim() === cl
  );
  if (ownsInWs) return false;

  return hasMapWsData || hasFacetWsData;
}

/**
 * Merge, enrich (from `workspaces` changelists/roles), and deterministically sort CL facets
 * for the Recent Scope Strip and CL Scope Picker.
 * Ensures an active `activeClFilter` is always represented even when it currently matches 0 turns.
 */
export function mergeRecentClFacets({
  availableCls = [],
  workspaces = [],
  wsFilterId = null,
  activeClFilter = null,
} = {}) {
  const wsById = new Map();
  const clByKey = new Map();
  for (const ws of Array.isArray(workspaces) ? workspaces : []) {
    if (!ws || !ws.workspace_id) continue;
    const wsId = String(ws.workspace_id).trim();
    if (!wsId) continue;
    wsById.set(wsId, ws);
    for (const clObj of Array.isArray(ws.changelists) ? ws.changelists : []) {
      if (!clObj || clObj.change == null) continue;
      const change = String(clObj.change).trim();
      if (!change) continue;
      clByKey.set(`${wsId}\0${change}`, { ws, cl: clObj });
    }
  }

  const byCl = new Map();
  const orderByCl = new Map();
  let orderSeq = 0;

  for (const item of Array.isArray(availableCls) ? availableCls : []) {
    if (!item || item.cl == null) continue;
    const cl = String(item.cl).trim();
    if (!cl) continue;
    const wsId = String(item.workspace_id || "").trim();
    const treeCl = wsId ? clByKey.get(`${wsId}\0${cl}`) : null;
    const desc = String(item.description || treeCl?.cl?.description || "").trim();
    const kind = String(item.kind || (treeCl ? clKind(treeCl.ws, treeCl.cl) : "work")).toLowerCase();
    const isUnopened = Boolean(item.is_unopened) || cl === "unopened";
    const wsName = String(item.workspace_name || treeCl?.ws?.name || wsById.get(wsId)?.name || wsId);
    const rawLastMs = item.last_activity_ms;
    const parsedLastMs =
      rawLastMs != null && rawLastMs !== "" && typeof rawLastMs !== "boolean"
        ? Number(rawLastMs)
        : NaN;
    const lastMs = Number.isFinite(parsedLastMs) ? parsedLastMs : null;

    const existing = byCl.get(cl);
    if (existing) {
      existing.turn_count += Number(item.turn_count) || 0;
      existing.file_count += Number(item.file_count) || 0;
      if (!existing.description && desc) existing.description = desc;
      if (kind === "review") existing.kind = "review";
      if (wsName && !existing.workspace_names.includes(wsName)) existing.workspace_names.push(wsName);
      if (lastMs !== null && (existing.last_activity_ms === null || lastMs > existing.last_activity_ms)) {
        existing.last_activity_ms = lastMs;
      }
    } else {
      orderByCl.set(cl, orderSeq++);
      byCl.set(cl, {
        cl,
        workspace_id: wsId,
        workspace_name: wsName,
        workspace_names: wsName ? [wsName] : [],
        description: desc,
        kind,
        turn_count: Number(item.turn_count) || 0,
        file_count: Number(item.file_count) || 0,
        is_unopened: isUnopened,
        last_activity_ms: lastMs,
      });
    }
  }

  const normActiveCl = nonEmptyString(activeClFilter != null ? String(activeClFilter) : "");
  if (normActiveCl && !byCl.has(normActiveCl)) {
    const rawScopeId = nonEmptyString(wsFilterId != null ? String(wsFilterId) : "") || "";
    const wsScopeId = rawScopeId === "__all__" ? "" : rawScopeId;
    const treeCl = wsScopeId ? clByKey.get(`${wsScopeId}\0${normActiveCl}`) : null;
    orderByCl.set(normActiveCl, orderSeq++);
    byCl.set(normActiveCl, {
      cl: normActiveCl,
      workspace_id: wsScopeId,
      workspace_name: treeCl?.ws?.name || wsById.get(wsScopeId)?.name || "",
      workspace_names: [],
      description: String(treeCl?.cl?.description || "").trim(),
      kind: treeCl ? clKind(treeCl.ws, treeCl.cl) : "work",
      turn_count: 0,
      file_count: 0,
      is_unopened: normActiveCl === "unopened",
      last_activity_ms: null,
    });
  }

  return [...byCl.values()].sort((a, b) => {
    const unopCmp = (a.is_unopened ? 1 : 0) - (b.is_unopened ? 1 : 0);
    if (unopCmp !== 0) return unopCmp;
    const modCmp = cmpModifiedDesc(a.last_activity_ms, b.last_activity_ms);
    if (modCmp !== 0) return modCmp;
    return (orderByCl.get(a.cl) ?? 0) - (orderByCl.get(b.cl) ?? 0);
  });
}
