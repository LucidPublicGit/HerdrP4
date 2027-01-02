// Multi-workspace collapsible Perforce tree (Workspace -> Pending CL -> File) with inline unified diff
// and Active-Agent Recent & Last-Turn Changes view.
// Strictly read-only toward Perforce: queries `px tree`, `px file-diff`, `px review`, `px recent`, `px checkpoint`.
import { div, svg } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import {
  spaces, panes, focused, terminals, layout, window, theme, settings,
  run, shared, setShared, openOverlay, closeOverlay, props, nextCommand,
} from "herdr";
import * as PX from "./px.js";
import * as Recent from "./recent.js";

const POLL_MS = 6000;
const TREE_POLL_RECENT_MS = 30000;
const RECENT_POLL_WORKING_MS = 3000;
const RECENT_POLL_IDLE_MS = 6000;
const RECENT_POLL_ALL_MS = 15000;
const HUNG_MS = 45000;
const BIG_CL = 200;
const WS_ROW = 34;
const CL_ROW = 28;
const FILE_ROW = 26;
const RECENT_FILE_ROW = 26;
const RECENT_GROUP_ROW = 22;
const TURN_ROW = 40;
const TURN_LIST_MAX_H = 186;
const PREFS = "perforce-sidecar.prefs";
const DIFF_CACHE = PX.DIFF_CACHE ?? "perforce-sidecar.diff-cache";
const DIFF_CACHE_MAX = 12;
const ACTION_ERROR = "perforce-sidecar.action-error";
const LAST_CHECKPOINT = "perforce-sidecar.last-checkpoint";
const NAV_STATE = "perforce-sidecar.nav";
const NAV_REQUEST = "perforce-sidecar.nav-request";
const PANEL_ACTION = "perforce-sidecar.panel-action";
const CHECKPOINT_DEDUP_TTL_MS = 10_000;
const CVD_KEY = "px-sidecar-cvd";
const FILTER_KEY_PREFIX = "px-sidecar-filters:";
const RECENT_MODE_KEY_PREFIX = "px-sidecar-recent-mode:";
const RECENT_SORT_KEY_PREFIX = "px-sidecar-recent-sort:";
const RECENT_SCOPE_KEY_PREFIX = "px-sidecar-recent-scope:";
const HIDE_EMPTY_TURNS_KEY_PREFIX = "px-sidecar-hide-empty:";
const REVIEWED_KEY_PREFIX = "px-sidecar-reviewed:";
const MAX_PERSISTED_REVIEWED = 200;
const DEFAULT_ALERT_LIMIT = 3;
const FILTER_PRESETS = ["all", "alerts", "overlaps", "work", "review", "shelved"];
const KIND_VALUES = new Set(["work", "review", "shelved", "default"]);
const STATUS_VALUES = new Set(["alerts", "overlaps", "locked", "outdated", "unresolved", "binary"]);
const ACTION_VALUES = new Set(["edit", "add", "delete", "move"]);
const KIND_LABELS = { work: "Work", review: "Review", shelved: "Shelved", default: "Default" };
const STATUS_LABELS = {
  alerts: "Alerts",
  overlaps: "Overlaps",
  locked: "Locks",
  outdated: "Outdated",
  unresolved: "Unresolved",
  binary: "Binary",
};
const ACTION_LABELS = {
  edit: "Edit",
  add: "Add",
  delete: "Delete",
  move: "Move/Int",
};
const { MOD, SELECTION } = PX;

function visibleMod(node, mod) {
  if (!node || node.hidden) return false;
  if (node.type === "block") return node.content?.mod === mod;
  const kids = node.children ?? [];
  if (node.type === "stack") return visibleMod(kids.find((c) => c.id === node.active) ?? kids[0], mod);
  return kids.some((c) => visibleMod(c, mod));
}

const fileKey = (wsId, depot) => `${wsId}\0${depot}`;

function liveTerminals() {
  return typeof terminals === "function" ? (terminals() ?? []) : [];
}

const recentModeLabel = (mode) => Recent.MODE_LABELS[mode] ?? mode;
const recentSortLabel = (mode) => Recent.SORT_LABELS[mode] ?? mode;

let panelActionSeq = 0;
function dispatchPanelAction(host, action, payload = {}) {
  const nonce = `${Date.now()}-${++panelActionSeq}`;
  setShared(PANEL_ACTION, { host: PX.hostKey(host), action, ...payload, nonce });
}

function menuRowHeight(item) {
  if (item?.header) return 24;
  if (item?.sublabel) return 38;
  if (item?.shortcut && !item?.action && !item?.text) return 25;
  return 29;
}

function menuOverlayHeight(items) {
  return (items ?? []).reduce((sum, item) => sum + menuRowHeight(item), 10);
}

function agentSignature(a) {
  if (!a) return "";
  return `${a.full}|${a.status ?? ""}|${a.turn ?? 0}|${a.workspaceId ?? ""}|${a.agent ?? ""}`;
}

const isOutdated = (f) => f.have_rev != null && f.head_rev != null && f.have_rev < f.head_rev;
const isLocked = (f) => Boolean(f.exclusive || f.our_lock || f.other_lock);
const hasOverlaps = (f) => (f.overlaps?.length ?? 0) > 0;
const isBinaryFile = (f) => (typeof PX.isBinary === "function"
  ? PX.isBinary(f.file_type)
  : /binary|apple|resource/i.test(f.file_type || ""));

function normalizeActionGroup(action) {
  const a = String(action || "").trim().toLowerCase();
  if (a === "edit") return "edit";
  if (a === "add" || a === "import") return "add";
  if (a === "delete" || a === "purge" || a === "archive") return "delete";
  if (a === "move/add" || a === "move/delete" || a === "integrate" || a === "branch" || a === "move") return "move";
  return "other";
}

function isAlertFile(f) {
  return Boolean(
    hasOverlaps(f) ||
    isLocked(f) ||
    isOutdated(f) ||
    f.unresolved
  );
}

export function clKind(ws, cl) { return Recent.clKind(ws, cl); }

function matchesKindFacet(ws, cl, kind) {
  if (kind === "work") return clKind(ws, cl) === "work";
  if (kind === "review") return clKind(ws, cl) === "review";
  if (kind === "shelved") return Boolean(cl.shelved);
  if (kind === "default") return cl.change === "default";
  return false;
}

function matchesStatusFacet(f, status) {
  if (status === "alerts") return isAlertFile(f);
  if (status === "overlaps") return hasOverlaps(f);
  if (status === "locked") return isLocked(f);
  if (status === "outdated") return isOutdated(f);
  if (status === "unresolved") return Boolean(f.unresolved);
  if (status === "binary") return isBinaryFile(f);
  return false;
}

function matchesActionFacet(f, action) {
  return normalizeActionGroup(f.action) === action;
}

function emptyFilterCounts() {
  return {
    ws: new Map(),
    kind: { work: 0, review: 0, shelved: 0, default: 0 },
    status: { alerts: 0, overlaps: 0, locked: 0, outdated: 0, unresolved: 0, binary: 0 },
    action: { edit: 0, add: 0, delete: 0, move: 0 },
  };
}

function storageGet(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function storageSet(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Ignore storage failures in restricted contexts.
  }
}

function loadJsonStorage(key, fallback) {
  try {
    const raw = storageGet(key);
    return raw ? JSON.parse(raw) : fallback;
  } catch {
    return fallback;
  }
}

function emptyDiff(loading = false) {
  return {
    rows: [],
    sizes: [],
    hunkIndices: [],
    hunkCursor: -1,
    note: null,
    error: false,
    added: 0,
    deleted: 0,
    isBinary: false,
    meta: null,
    width: 300,
    loading,
  };
}

function publishDiffCacheBatch(items) {
  if (!Array.isArray(items) || items.length === 0) return;
  const prev = shared(DIFF_CACHE);
  const entries = prev && typeof prev === "object" && prev.entries && typeof prev.entries === "object"
    ? { ...prev.entries }
    : {};
  const now = Date.now();
  const batchKeys = new Set();
  const batchCountByHost = new Map();
  for (const item of items) {
    if (!item || !item.key || !item.res) continue;
    const { key, res, limit } = item;
    if (batchKeys.has(key)) continue;
    const hostPrefix = String(key).split("|")[0];
    const hostBatchCount = batchCountByHost.get(hostPrefix) ?? 0;
    if (hostBatchCount >= DIFF_CACHE_MAX) continue;
    batchKeys.add(key);
    batchCountByHost.set(hostPrefix, hostBatchCount + 1);
    entries[key] = { res, limit: Number(limit) || 1500, at: now };
  }
  if (batchKeys.size === 0) return;

  const keysByHost = new Map();
  for (const k of Object.keys(entries)) {
    const hostPrefix = String(k).split("|")[0];
    let list = keysByHost.get(hostPrefix);
    if (!list) {
      list = [];
      keysByHost.set(hostPrefix, list);
    }
    list.push(k);
  }
  for (const hostKeys of keysByHost.values()) {
    if (hostKeys.length <= DIFF_CACHE_MAX) continue;
    const overflow = hostKeys.length - DIFF_CACHE_MAX;
    const evictable = hostKeys
      .filter((k) => !batchKeys.has(k))
      .sort((a, b) => (entries[a]?.at ?? 0) - (entries[b]?.at ?? 0));
    for (const oldKey of evictable.slice(0, overflow)) {
      delete entries[oldKey];
    }
  }
  setShared(DIFF_CACHE, { entries });
}

function publishDiffCache(key, res, limit) {
  if (!key || !res) return;
  publishDiffCacheBatch([{ key, res, limit }]);
}

function inlineDiffToFileDiffResult(entry, inlineDiff) {
  if (!entry || !inlineDiff || !Array.isArray(inlineDiff.lines)) return null;
  const { ws, cl, f, rf } = entry;
  return {
    workspace_id: ws.workspace_id,
    workspace_name: ws.name,
    p4client: ws.p4client || rf?.p4client || "",
    depot_path: f.depot_path ?? rf?.depot_path ?? "",
    rel_path: f.rel_path ?? rf?.rel_path ?? "",
    change: f.is_opened === false ? "" : (cl?.change ?? rf?.cl ?? ""),
    action: f.action ?? rf?.action ?? "edit",
    file_type: f.file_type ?? rf?.file_type ?? "",
    have_rev: f.have_rev ?? null,
    head_rev: f.head_rev ?? null,
    exclusive: Boolean(f.exclusive),
    our_lock: Boolean(f.our_lock),
    other_lock: Boolean(f.other_lock),
    is_binary: Boolean(f.is_binary || rf?.is_binary),
    added: rf?.added ?? f.added ?? 0,
    deleted: rf?.deleted ?? f.deleted ?? 0,
    truncated: Boolean(inlineDiff.truncated),
    note: inlineDiff.note ?? null,
    lines: inlineDiff.lines,
    diff_basis: inlineDiff.diff_basis ?? null,
    basis_label: inlineDiff.basis_label ?? null,
  };
}

function selectionPayload(entry, target, diffBasis = null, basisMeta = null) {
  const { ws, cl, f } = entry;
  const isOpened = f.is_opened !== false && Boolean(f.depot_path);
  return {
    workspaceId: ws.workspace_id,
    workspaceName: ws.name,
    client: ws.p4client,
    role: ws.role,
    cl: isOpened ? (cl?.change || "default") : "",
    clKind: clKind(ws, cl),
    clDesc: cl?.description ?? "",
    depot: f.depot_path ?? null,
    rel: f.rel_path,
    action: f.action,
    fileType: f.file_type,
    isOpened,
    haveRev: f.have_rev,
    headRev: f.head_rev,
    exclusive: Boolean(f.exclusive),
    ourLock: Boolean(f.our_lock),
    otherLock: Boolean(f.other_lock),
    unresolved: Boolean(f.unresolved),
    overlaps: f.overlaps ?? [],
    ...(diffBasis ? { diffBasis } : {}),
    ...(basisMeta ? { basisMeta } : {}),
    cwd: target.cwd,
    on: target.on ?? null,
  };
}

function openWideDiff(spaceId = null, hostOn = undefined) {
  const allSpaces = spaces();
  const space = (spaceId ? allSpaces.find((s) => s.id === spaceId) : null) ?? allSpaces.find((s) => s.active);
  const tab = space?.tabs?.find((x) => x.active);
  if (!tab) return;
  const inTab = panes().filter((p) => p.tab === tab.id);
  const open = inTab.find((p) => p.mod === MOD);
  if (open) return run("pane.focus", { pane: open.pane });
  const f = focused();
  const base = inTab.find((p) => p.pane === f?.pane && !p.mod) ?? inTab.find((p) => !p.mod) ?? inTab[0];
  const on = hostOn !== undefined ? hostOn : (space.machine ?? null);
  run("pane.split", {
    direction: "right",
    ...(base ? { pane: base.pane } : {}),
    mod: MOD,
    props: { view: "diff", space: space.id, on },
  });
}

const PANEL_DISPATCH_ACTIONS = new Set([
  "select-turn",
  "select-turn-range",
  "select-agent",
  "unpin-agent",
  "reveal-all-cls",
  "toggle-reviewed",
  "select-file",
  "dismiss-checkpoint-error",
  "inspect-cl-turns",
  "inspect-ws-turns",
  "set-recent-cl",
  "set-recent-ws",
  "reset-recent-scope",
]);

function activateMenuItem(item, overlay, cx) {
  const isShortcutRow = Boolean(item.shortcut && !item.action && !item.text);
  if (item.action === "open-diff") {
    if (item.selection) {
      const all = { ...(shared(SELECTION) ?? {}) };
      const byHost = { ...(all.byHost && typeof all.byHost === "object" ? all.byHost : {}) };
      byHost[PX.hostKey(item.selection.on)] = item.selection;
      all.byHost = byHost;
      if (item.space) all[item.space] = item.selection;
      setShared(SELECTION, all);
    }
    if (item.fk) {
      dispatchPanelAction(item.host ?? item.selection?.on ?? null, "select-file", { fk: item.fk });
    }
    closeOverlay(overlay);
    openWideDiff(item.space, item.selection?.on ?? null);
  } else if (item.action === "review" && item.target) {
    closeOverlay(overlay);
    setShared(ACTION_ERROR, null);
    PX.launchReview(item.target, item.workspaceId, item.cl, Boolean(item.shelved)).catch((e) => {
      setShared(ACTION_ERROR, {
        message: `Review launch failed: ${PX.explain(e?.message ?? e)}`,
        at: Date.now(),
      });
    });
  } else if (PANEL_DISPATCH_ACTIONS.has(item.action)) {
    closeOverlay(overlay);
    dispatchPanelAction(item.host ?? null, item.action, item.payload ?? {});
  } else if (isShortcutRow || item.action === "close" || item.action === "noop") {
    closeOverlay(overlay);
  } else {
    cx.write_to_clipboard(item.text ?? "");
    closeOverlay(overlay);
  }
}

function renderMenuRow(item, i, t, monoFont) {
  if (item.header) {
    return h_flex().id(`px-menu-${i}`).w_full().h(24).px(10).items_center()
      .when(i > 0, (e) => e.border_t(1).border_color(t.border))
      .text_size(10).font_semibold().text_color(t.dim)
      .child(div().flex_1().min_w(0).truncate().child(item.label ?? ""));
  }

  const isShortcutRow = Boolean(item.shortcut && !item.action && !item.text);
  const hasSublabel = Boolean(item.sublabel);
  const rowH = menuRowHeight(item);
  const isDisabled = Boolean(item.disabled);
  const isActive = Boolean(item.active);

  const labelEl = hasSublabel
    ? v_flex().flex_1().min_w(0).gap(1)
        .child(div().min_w(0).truncate().text_size(11.5).when(isActive, (e) => e.font_semibold()).child(item.label ?? ""))
        .child(div().min_w(0).truncate().text_size(10).text_color(t.dim).child(item.sublabel))
    : div().flex_1().min_w(0).truncate()
        .when(isShortcutRow, (e) => e.text_size(11.5).text_color(t.muted))
        .when(isActive, (e) => e.font_semibold())
        .child(item.label ?? "");

  return h_flex().id(`px-menu-${i}`).w_full().h(rowH).px(10).gap(8).items_center().rounded(6)
    .when(!isDisabled, (e) => e.cursor_pointer().hover((s) => s.bg(t.hover)))
    .when(isDisabled, (e) => e.text_color(t.dim))
    .when(isActive, (e) => e.bg(t.selected))
    .when(Boolean(item.icon), (e) => e.child(
      svg(PX.icon(item.icon)).size(12).flex_none().text_color(isActive ? t.ansi4 : t.dim)
    ))
    .child(labelEl)
    .when(Boolean(item.badge), (e) => e.child(
      div().flex_none().px(5).py(0.5).rounded(4)
        .bg(isActive ? t.ansi4 + "24" : t.raised)
        .text_size(9.5).font_semibold()
        .text_color(isActive ? t.ansi4 : t.muted)
        .child(item.badge)
    ))
    .when(Boolean(item.shortcut), (e) => e.child(
      div().flex_none().px(5).py(1).rounded(4).bg(t.raised).border_1().border_color(t.border)
        .font_family(monoFont).text_size(10).text_color(t.foreground)
        .child(item.shortcut)
    ));
}

export function copyMenu() {
  const t = theme(), { menu, overlay, maxHeight } = props();
  const monoFont = settings().font_family ?? "JetBrains Mono";
  const list = Array.isArray(menu) ? menu : [];
  const totalH = menuOverlayHeight(list);
  const isShortcutsMenu = list.length > 0 && list.every(
    (item) => item?.header || (item?.shortcut && !item?.action && !item?.text)
  );
  const capH = typeof maxHeight === "number" && maxHeight > 0
    ? maxHeight
    : (isShortcutsMenu ? 680 : 380);

  if (totalH > capH) {
    const sizes = list.map(menuRowHeight);
    return div().id("px-menu").size_full().min_h(0).p(4).text_size(12).text_color(t.foreground)
      .child(
        div().relative().size_full().overflow_hidden()
          .child(v_virtual_list(
            "px-menu-list",
            list.length,
            sizes,
            (i) => String(i),
            (range) => list.slice(range.start, range.end).map((item, offset) =>
              renderMenuRow(item, range.start + offset, t, monoFont)
            )
          )
            .on_item_click((key, cx) => {
              const idx = Number(key);
              if (!Number.isInteger(idx) || idx < 0 || idx >= list.length) return;
              const item = list[idx];
              if (!item || item.header || item.disabled) return;
              activateMenuItem(item, overlay, cx);
            })
            .size_full())
          .child(Scrollbar.vertical("px-menu-list").absolute().inset_0())
      );
  }

  return v_flex().id("px-menu").w_full().p(4).gap(1).text_size(12).text_color(t.foreground).children(
    list.map((item, i) => {
      const row = renderMenuRow(item, i, t, monoFont);
      if (item.header || item.disabled) return row;
      return row.on_click((_e, cx) => activateMenuItem(item, overlay, cx));
    })
  );
}

export class Panel {
  init(cx) {
    this.collapsed = loadJsonStorage("px-sidecar-collapsed", {});
    const storedCvd = storageGet(CVD_KEY);
    const sharedPrefs = shared(PREFS) ?? {};
    this.cvd = storedCvd !== null
      ? (storedCvd === "1" || storedCvd === "true")
      : Boolean(sharedPrefs.cvd || sharedPrefs.palette === "cvd");
    this.lastSharedCvd = this.cvd;
    this.lastActionErrorAt = 0;
    this.syncPrefs();

    this.size = { width: 380, height: 640 };
    this.lastPoll = 0;
    this.visible = false;
    this.runId = 0;
    this.recentRunId = 0;
    this.busy = false;
    this.busySince = 0;
    this.manual = false;
    this.again = false;
    this.host = null;
    this.space = null;
    this.target = null;
    this.activeWsId = null;
    this.tallDiff = false;
    this.termSnapshotMap = new Map();
    this.lastNavRequestNonce = null;
    this.lastPanelActionNonce = null;
    this.reset();
    this.handle = cx.focus_handle();
    this.scroll = VirtualListScrollHandle.new();
    this.recentScroll = VirtualListScrollHandle.new();
    this.turnListScroll = VirtualListScrollHandle.new();
    this.diffScroll = VirtualListScrollHandle.new();
    cx.timer.every(1200, (cx) => this.tick(cx, false));
    cx.spawn(async (cx) => { for (;;) { const c = await nextCommand(); this.command(c, cx); } });
  }

  syncPrefs() {
    const prev = shared(PREFS) ?? {};
    const mode = this.cvd ? "cvd" : "default";
    if (Boolean(prev.cvd) !== this.cvd || prev.palette !== mode) {
      setShared(PREFS, { ...prev, cvd: this.cvd, palette: mode });
    }
  }

  pullSharedPrefs() {
    const sp = shared(PREFS);
    if (!sp) return;
    const remote = typeof sp.cvd === "boolean"
      ? sp.cvd
      : (sp.palette === "cvd" ? true : sp.palette === "default" ? false : null);
    if (remote !== null && remote !== this.lastSharedCvd) {
      this.cvd = remote;
      this.lastSharedCvd = remote;
      storageSet(CVD_KEY, remote ? "1" : "0");
    }
  }

  toggleCvd(cx) {
    this.cvd = !this.cvd;
    this.lastSharedCvd = this.cvd;
    storageSet(CVD_KEY, this.cvd ? "1" : "0");
    this.syncPrefs();
    cx.notify();
  }

  reset() {
    this.tree = null;
    this.sig = null;
    this.rows = [];
    this.sizes = [];
    this.wsBy = new Map();
    this.clBy = new Map();
    this.fileBy = new Map();
    this.visibleFileKeys = new Set();
    this.alertFileCount = 0;
    this.hasMixedRoles = false;
    this.wsFilter = new Set();
    this.kindFilter = new Set();
    this.statusFilter = new Set();
    this.actionFilter = new Set();
    this.filterCounts = emptyFilterCounts();
    this.alertsOpen = false;
    this.alertsShowAll = false;
    this.error = null;
    this.loaded = false;
    this.selKey = null;
    this.picked = false;
    this.activeWsId = null;
    this.activeAgent = null;
    this.pinnedAgentAddr = null;
    this.checkpointError = null;
    this.recentMode = "all";
    this.recentData = null;
    this.recentError = null;
    this.recentTurnId = null;
    this.turnRangeFromId = null;
    this.turnRangeToId = null;
    this.turnListOpen = false;
    this.turnRangePickMode = false;
    this.hideEmptyTurns = false;
    this.trackBusy = false;
    this.trackRunId = (this.trackRunId ?? 0) + 1;
    this.trackingMarker = null;
    this.recentBusy = false;
    this.recentBusySince = 0;
    this.recentRunId = (this.recentRunId ?? 0) + 1;
    this.lastRecentPoll = 0;
    this.recentRows = [];
    this.recentSizes = [];
    this.recentDisplayRows = [];
    this.recentDisplaySizes = [];
    this.recentFileBy = new Map();
    this.recentFileKeySet = new Set();
    this.recentHasMultiWs = false;
    this.recentIsGrouped = false;
    this.recentSort = "recent";
    this.recentWsScope = null;
    this.recentClFilter = null;
    this.reviewedKeys = new Set();
    this.userClosedDiffInRecent = false;
    this.autoSelected = false;
    this.lastNavStateSig = null;
    this.diffBasisMode = "p4_have";
    this.agentChangedNeedsRecent = false;
    this.turnCache = new Map();
    this.diff = emptyDiff(false);
  }

  recentModeStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${RECENT_MODE_KEY_PREFIX}${this.host || "local"}`;
  }

  loadRecentMode() {
    const key = this.recentModeStorageKey();
    if (!key) return;
    const saved = storageGet(key);
    this.recentMode = saved && Recent.RECENT_MODES.includes(saved) ? saved : "all";
  }

  saveRecentMode() {
    const key = this.recentModeStorageKey();
    if (!key) return;
    storageSet(key, this.recentMode);
  }

  recentSortStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${RECENT_SORT_KEY_PREFIX}${this.host || "local"}`;
  }

  loadRecentSort() {
    const key = this.recentSortStorageKey();
    if (!key) return;
    const saved = storageGet(key);
    this.recentSort = saved && Recent.RECENT_SORT_MODES.includes(saved) ? saved : "recent";
  }

  saveRecentSort() {
    const key = this.recentSortStorageKey();
    if (!key) return;
    storageSet(key, this.recentSort);
  }

  recentScopeStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${RECENT_SCOPE_KEY_PREFIX}${this.host || "local"}`;
  }

  loadRecentScope() {
    const key = this.recentScopeStorageKey();
    if (!key) return;
    const saved = loadJsonStorage(key, null);
    if (!saved || typeof saved !== "object") return;
    this.recentWsScope = typeof saved.ws === "string" && saved.ws.trim() ? saved.ws.trim() : null;
    this.recentClFilter = typeof saved.cl === "string" && saved.cl.trim() ? saved.cl.trim() : null;
  }

  saveRecentScope() {
    const key = this.recentScopeStorageKey();
    if (!key) return;
    storageSet(key, JSON.stringify({
      ws: this.recentWsScope ?? null,
      cl: this.recentClFilter ?? null,
    }));
  }

  hideEmptyTurnsStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${HIDE_EMPTY_TURNS_KEY_PREFIX}${this.host || "local"}`;
  }

  loadHideEmptyTurns() {
    const key = this.hideEmptyTurnsStorageKey();
    if (!key) return;
    const saved = storageGet(key);
    this.hideEmptyTurns = saved === "1" || saved === "true";
  }

  saveHideEmptyTurns() {
    const key = this.hideEmptyTurnsStorageKey();
    if (!key) return;
    storageSet(key, this.hideEmptyTurns ? "1" : "0");
  }

  toggleHideEmptyTurns(cx) {
    this.hideEmptyTurns = !this.hideEmptyTurns;
    this.saveHideEmptyTurns();
    cx.notify();
  }

  isTurnRangeActive() {
    return this.turnRangeFromId !== null || Boolean(this.recentData?.turn_range);
  }

  clearTurnRangeState() {
    this.turnRangeFromId = null;
    this.turnRangeToId = null;
    this.turnRangePickMode = false;
  }

  rangeCacheKey(fromId, toId, scopeOverride = null) {
    if (fromId == null || toId == null) return null;
    return `${this.recentScopeSig(scopeOverride)}|range:${fromId}:${toId}`;
  }

  hasExplicitRecentScope() {
    return Boolean(this.recentWsScope || this.recentClFilter);
  }

  resolveRecentWorkspaceScope() {
    if (this.recentWsScope === "__all__") {
      return {
        workspace: null,
        terminal: this.pinnedAgentAddr ? (this.activeAgent?.localId ?? null) : null,
      };
    }
    if (this.recentWsScope) {
      const sameWsAgent = this.activeAgent && this.activeAgent.workspaceId === this.recentWsScope;
      return {
        workspace: this.recentWsScope,
        terminal: sameWsAgent ? (this.activeAgent.localId ?? null) : null,
      };
    }
    return {
      workspace: this.activeAgent?.workspaceId || this.activeWsId || null,
      terminal: this.activeAgent?.localId ?? null,
    };
  }

  recentScopeSig(scopeOverride = null) {
    const scope = scopeOverride ?? this.resolveRecentWorkspaceScope();
    const wsPart = this.recentWsScope ?? scope.workspace ?? "";
    const clPart = this.recentClFilter ?? "";
    const termPart = scope.terminal ?? "";
    return `${wsPart}|${clPart}|${termPart}`;
  }

  turnCacheKey(turnId, scopeOverride = null) {
    if (turnId == null) return null;
    return `${this.recentScopeSig(scopeOverride)}|${turnId}`;
  }

  reviewedStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${REVIEWED_KEY_PREFIX}${this.host || "local"}`;
  }

  loadReviewedKeys() {
    const key = this.reviewedStorageKey();
    if (!key) return;
    const saved = loadJsonStorage(key, null);
    if (!Array.isArray(saved)) return;
    const valid = saved.filter((v) => typeof v === "string" && v.length > 0);
    const trimmed = valid.length > MAX_PERSISTED_REVIEWED
      ? valid.slice(valid.length - MAX_PERSISTED_REVIEWED)
      : valid;
    this.reviewedKeys = new Set(trimmed);
  }

  saveReviewedKeys() {
    const key = this.reviewedStorageKey();
    if (!key) return;
    const arr = [...this.reviewedKeys];
    const trimmed = arr.length > MAX_PERSISTED_REVIEWED
      ? arr.slice(arr.length - MAX_PERSISTED_REVIEWED)
      : arr;
    if (trimmed.length !== arr.length) {
      this.reviewedKeys = new Set(trimmed);
    }
    storageSet(key, JSON.stringify(trimmed));
  }

  filterStorageKey() {
    if (this.host === null || this.host === undefined) return null;
    return `${FILTER_KEY_PREFIX}${this.host || "local"}`;
  }

  loadFilters() {
    const key = this.filterStorageKey();
    if (!key) return;
    const saved = loadJsonStorage(key, null);
    if (!saved || typeof saved !== "object") return;
    this.wsFilter = new Set(Array.isArray(saved.ws) ? saved.ws.map(String) : []);
    this.kindFilter = new Set(
      Array.isArray(saved.kind) ? saved.kind.filter((k) => KIND_VALUES.has(k)) : []
    );
    this.statusFilter = new Set(
      Array.isArray(saved.status) ? saved.status.filter((s) => STATUS_VALUES.has(s)) : []
    );
    this.actionFilter = new Set(
      Array.isArray(saved.action) ? saved.action.filter((a) => ACTION_VALUES.has(a)) : []
    );
  }

  saveFilters() {
    const key = this.filterStorageKey();
    if (!key) return;
    storageSet(key, JSON.stringify({
      ws: [...this.wsFilter],
      kind: [...this.kindFilter],
      status: [...this.statusFilter],
      action: [...this.actionFilter],
    }));
  }

  hasActiveFilters() {
    return (
      this.wsFilter.size > 0 ||
      this.kindFilter.size > 0 ||
      this.statusFilter.size > 0 ||
      this.actionFilter.size > 0
    );
  }

  matchesWsFilter(ws) {
    return this.wsFilter.size === 0 || this.wsFilter.has(ws.workspace_id);
  }

  matchesKindFilter(ws, cl) {
    if (this.kindFilter.size === 0) return true;
    for (const k of this.kindFilter) {
      if (matchesKindFacet(ws, cl, k)) return true;
    }
    return false;
  }

  matchesStatusFilter(f) {
    if (this.statusFilter.size === 0) return true;
    for (const s of this.statusFilter) {
      if (matchesStatusFacet(f, s)) return true;
    }
    return false;
  }

  matchesActionFilter(f) {
    if (this.actionFilter.size === 0) return true;
    for (const a of this.actionFilter) {
      if (matchesActionFacet(f, a)) return true;
    }
    return false;
  }

  activeFilterEntries() {
    const entries = [];
    for (const wsId of this.wsFilter) {
      const ws = this.wsBy.get(wsId);
      entries.push({
        id: `ws-${wsId}`,
        label: ws?.name || wsId,
        remove: (cx) => this.toggleWsFilter(wsId, cx),
      });
    }
    for (const k of this.kindFilter) {
      entries.push({
        id: `kind-${k}`,
        label: KIND_LABELS[k] || k,
        remove: (cx) => this.toggleKindFilter(k, cx),
      });
    }
    for (const s of this.statusFilter) {
      entries.push({
        id: `status-${s}`,
        label: STATUS_LABELS[s] || s,
        remove: (cx) => this.toggleStatusFilter(s, cx),
      });
    }
    for (const a of this.actionFilter) {
      entries.push({
        id: `action-${a}`,
        label: ACTION_LABELS[a] || a,
        remove: (cx) => this.toggleActionFilter(a, cx),
      });
    }
    return entries;
  }

  activeFilterLabels() {
    return this.activeFilterEntries().map((e) => e.label);
  }

  currentPreset() {
    if (!this.hasActiveFilters()) return "all";
    if (this.wsFilter.size === 0 && this.kindFilter.size === 0 && this.actionFilter.size === 0 && this.statusFilter.size === 1) {
      if (this.statusFilter.has("alerts")) return "alerts";
      if (this.statusFilter.has("overlaps")) return "overlaps";
    }
    if (this.wsFilter.size === 0 && this.statusFilter.size === 0 && this.actionFilter.size === 0 && this.kindFilter.size === 1) {
      if (this.kindFilter.has("work")) return "work";
      if (this.kindFilter.has("review")) return "review";
      if (this.kindFilter.has("shelved")) return "shelved";
    }
    return null;
  }

  isShown() { return visibleMod(layout(), MOD); }
  isActive() { return window()?.active !== false; }

  resolveActiveWsId(space) {
    const workspaces = this.tree?.workspaces ?? [];
    if (!space || !workspaces.length) return null;
    const cwds = PX.spaceCwds(space);
    for (const cwd of cwds) {
      let best = null;
      let bestLen = -1;
      for (const ws of workspaces) {
        if (ws.root_path && PX.pathUnder(cwd, ws.root_path)) {
          const len = ws.root_path.length;
          if (len > bestLen) {
            best = ws.workspace_id;
            bestLen = len;
          }
        }
      }
      if (best) return best;
    }
    return null;
  }

  resolveAgent(space) {
    const terms = liveTerminals();
    const workspaces = this.tree?.workspaces ?? [];
    const paneList = panes() ?? [];
    const foc = focused() ?? null;
    const hostAgents = Recent.listHostAgents({
      activeSpace: space,
      terminals: terms,
      workspaces,
      pathUnder: PX.pathUnder,
    });

    if (this.pinnedAgentAddr) {
      const pinned = hostAgents.find((a) => a.full === this.pinnedAgentAddr);
      if (pinned) return pinned;
      this.pinnedAgentAddr = null;
    }

    return Recent.resolveActiveAgent({
      focused: foc,
      activeSpace: space,
      panes: paneList,
      terminals: terms,
      workspaces,
      prevAgent: this.activeAgent,
      pathUnder: PX.pathUnder,
    });
  }

  pollTurnCheckpoints(cx) {
    if (typeof PX.sendCheckpoint !== "function") return;
    const terms = liveTerminals();
    if (!terms.length && this.termSnapshotMap.size === 0) return;

    const { nextMap, transitions } = Recent.detectTurnTransitions(
      this.termSnapshotMap,
      terms,
      this.tree?.workspaces ?? [],
      { pathUnder: PX.pathUnder, includeUnmatched: true },
    );
    this.termSnapshotMap = nextMap;
    if (!transitions.length) return;

    const now = Date.now();
    const prevMap = shared(LAST_CHECKPOINT) ?? {};
    const dedup = {};
    for (const [k, ts] of Object.entries(prevMap)) {
      if (typeof ts === "number" && (now - ts) < CHECKPOINT_DEDUP_TTL_MS) {
        dedup[k] = ts;
      }
    }

    const toSend = [];
    for (const tr of transitions) {
      if (!tr.cwd || !String(tr.cwd).trim()) continue;
      if (
        this.loaded &&
        (this.tree?.workspaces?.length ?? 0) > 0 &&
        PX.hostKey(tr.host) === this.host &&
        !tr.workspaceId
      ) {
        continue;
      }
      const dedupKey = `${PX.hostKey(tr.host)}|${tr.localId}|${tr.event}|${tr.turn}`;
      if (typeof prevMap[dedupKey] === "number" && (now - prevMap[dedupKey]) < CHECKPOINT_DEDUP_TTL_MS) {
        continue;
      }
      if (typeof dedup[dedupKey] === "number" && (now - dedup[dedupKey]) < CHECKPOINT_DEDUP_TTL_MS) {
        continue;
      }
      dedup[dedupKey] = now;
      toSend.push(tr);
    }
    if (!toSend.length) return;

    const keys = Object.keys(dedup);
    if (keys.length > 200) {
      keys.sort((a, b) => (dedup[a] ?? 0) - (dedup[b] ?? 0));
      for (const k of keys.slice(0, keys.length - 100)) delete dedup[k];
    }
    setShared(LAST_CHECKPOINT, dedup);

    for (const tr of toSend) {
      cx.spawn(async (cx) => {
        try {
          await PX.sendCheckpoint(
            { cwd: tr.cwd, on: tr.host },
            {
              terminal: tr.localId,
              event: tr.event,
              turn: tr.turn,
              state: tr.state,
              agent: tr.agent,
              cwd: tr.cwd,
            },
          );
          if (this.checkpointError) {
            this.checkpointError = null;
            if (this.isShown()) cx.notify();
          }
          if (
            tr.event === "end" &&
            this.recentMode !== "all" &&
            this.activeAgent &&
            this.activeAgent.localId === tr.localId &&
            PX.hostKey(this.activeAgent.on) === PX.hostKey(tr.host)
          ) {
            this.refreshRecent(cx, true);
          }
        } catch (e) {
          const msg = PX.explain(e?.message ?? e);
          if (this.checkpointError !== msg) {
            this.checkpointError = msg;
            if (this.isShown()) cx.notify();
          }
        }
      });
    }
  }

  reconcileAutoClForWorkspace(effectiveWs) {
    if (this.recentWsScope !== null || !this.recentClFilter) return false;
    if (Recent.shouldClearClForWorkspace(
      this.recentClFilter,
      effectiveWs,
      this.recentData?.available_cls,
      this.wsBy,
    )) {
      this.recentClFilter = null;
      this.saveRecentScope();
      return true;
    }
    return false;
  }

  syncSpaceContext(space, target) {
    const nextSpaceId = space?.id ?? null;
    const spaceChanged = nextSpaceId !== this.space;
    this.space = nextSpaceId;
    if (target) this.target = target;
    const nextActiveWs = this.resolveActiveWsId(space);
    const wsChanged = nextActiveWs !== this.activeWsId;
    this.activeWsId = nextActiveWs;

    const prevAgent = this.activeAgent;
    const nextAgent = this.resolveAgent(space);
    const agentChanged = agentSignature(prevAgent) !== agentSignature(nextAgent);
    const agentSwitched =
      (prevAgent?.full ?? null) !== (nextAgent?.full ?? null) ||
      (prevAgent?.workspaceId ?? null) !== (nextAgent?.workspaceId ?? null);
    this.activeAgent = nextAgent;
    if (agentSwitched) {
      this.recentTurnId = null;
      this.clearTurnRangeState();
      this.agentChangedNeedsRecent = true;
    }
    if ((agentSwitched || wsChanged) && this.reconcileAutoClForWorkspace(nextAgent?.workspaceId ?? nextActiveWs ?? null)) {
      this.agentChangedNeedsRecent = true;
    }

    if (spaceChanged && this.selKey) {
      const sel = this.getEntry(this.selKey);
      if (sel) this.syncSelection(sel);
    }
    return wsChanged || agentChanged;
  }

  recentPollInterval() {
    if (this.recentMode === "all") return RECENT_POLL_ALL_MS;
    return this.activeAgent?.status === "working" ? RECENT_POLL_WORKING_MS : RECENT_POLL_IDLE_MS;
  }

  tick(cx, force = false) {
    try {
      // Zero-daemon background turn checkpointing runs even while the sidecar panel is hidden.
      this.pollTurnCheckpoints(cx);
      if (this.loaded) this.pollSharedRequests(cx);
      if (!this.isShown()) { this.visible = false; return; }
      const actionErr = shared(ACTION_ERROR);
      const actionErrAt = actionErr?.at ?? 0;
      if (actionErrAt !== this.lastActionErrorAt) {
        this.lastActionErrorAt = actionErrAt;
        cx.notify();
      }
      const space = spaces().find((s) => s.active) ?? null;
      const nextTarget = PX.activeTarget(space, this.target);
      const nextHost = PX.hostKey(nextTarget?.on ?? null);
      const hostChanged = this.host === null || nextHost !== this.host;

      if (!hostChanged) {
        if (this.syncSpaceContext(space, nextTarget)) {
          cx.notify();
        }
      }

      const now = Date.now();
      const fresh = !this.visible || hostChanged || !this.loaded;
      this.visible = true;
      if (!force && !fresh && !this.isActive()) return;
      // Avoid hammering live Perforce RPCs across all workspaces every 6s while inspecting recent/past turns
      const treePollInterval = this.recentMode !== "all" ? TREE_POLL_RECENT_MS : POLL_MS;
      if (force || fresh || now - this.lastPoll >= treePollInterval) {
        this.refresh(space, cx, force, nextTarget, nextHost);
      }

      const needRecentForAgent = this.agentChangedNeedsRecent;
      if (needRecentForAgent) this.agentChangedNeedsRecent = false;
      const canPollRecent = this.recentMode !== "all" || Boolean(this.activeAgent || this.activeWsId);
      const viewingFrozenHistorical =
        this.recentMode === "last-turn" &&
        (
          (
            this.turnRangeFromId !== null &&
            this.turnRangeToId !== null &&
            Boolean(this.recentData?.turn_range) &&
            !this.recentData.turn_range.is_to_latest &&
            !this.recentData.turn_range.to_turn?.is_live &&
            this.recentData.turn_range.from_turn?.id === this.turnRangeFromId &&
            this.recentData.turn_range.to_turn?.id === this.turnRangeToId
          ) ||
          (
            this.turnRangeFromId === null &&
            this.recentTurnId !== null &&
            Boolean(this.recentData?.turn) &&
            !this.recentData.turn.is_live &&
            this.recentData.turn.id === this.recentTurnId
          )
        );
      if (
        !hostChanged &&
        canPollRecent &&
        typeof PX.fetchRecent === "function" &&
        (
          force ||
          needRecentForAgent ||
          (this.recentMode !== "all" && !this.recentData && !this.recentBusy) ||
          (!viewingFrozenHistorical && now - this.lastRecentPoll >= this.recentPollInterval())
        )
      ) {
        this.refreshRecent(cx, force || needRecentForAgent);
      }
    } catch (e) {
      this.error = PX.explain(e?.message ?? e);
      this.busy = false;
    }
  }

  refresh(space, cx, force, resolvedTarget = null, resolvedHost = null) {
    const now = Date.now();
    const target = resolvedTarget ?? PX.activeTarget(space, this.target);
    const host = resolvedHost ?? PX.hostKey(target?.on ?? null);
    const hostChanged = this.host === null || host !== this.host;
    const switchingHost = this.host !== null && host !== this.host;

    if (!hostChanged && this.busy && now - this.busySince < HUNG_MS) {
      this.again = true;
      return;
    }
    if (hostChanged) {
      this.host = host;
      this.space = space?.id ?? null;
      this.target = target;
      this.reset();
      this.loadFilters();
      this.loadRecentMode();
      this.loadRecentSort();
      this.loadRecentScope();
      this.loadHideEmptyTurns();
      this.loadReviewedKeys();
      this.again = false;
      if (switchingHost) cx.notify();
      // In Recent / Last Turn views, kick off local SQLite recent fetch in parallel with live P4 tree poll
      // so turn-based diffs never wait on slow Helix Core RPCs across all workspaces.
      if (this.recentMode !== "all" && typeof PX.fetchRecent === "function") {
        this.refreshRecent(cx, true);
      }
    } else {
      this.space = space?.id ?? this.space;
      this.target = target;
    }

    const runId = ++this.runId;
    const live = () => this.runId === runId && this.host === host;
    const useCachedTree = !force && this.recentMode !== "all" && (!this.loaded || this.isViewingHistoricalTurn());
    this.busy = true;
    this.busySince = now;
    this.lastPoll = now;

    cx.spawn(async (cx) => {
      let changed = hostChanged;
      try {
        const tree = await PX.fetchTree(target, useCachedTree);
        if (!live()) return;
        const sig = JSON.stringify([tree.workspaces, tree.active_overlaps, tree.pending_approvals]);
        const curSpace = spaces().find((s) => s.active) ?? space;
        if (this.error) { this.error = null; changed = true; }
        if (sig !== this.sig || !this.loaded) {
          this.sig = sig;
          this.tree = tree;
          this.loaded = true;
          this.rebuild();
          this.activeWsId = this.resolveActiveWsId(curSpace);
          this.activeAgent = this.resolveAgent(curSpace);
          if (this.recentData) this.rebuildRecent();
          changed = true;
          const still = this.getEntry(this.selKey);
          if (this.selKey && !still) {
            this.select(null);
          } else if (still && (force || this.diff.error || (!this.diff.rows.length && !this.diff.note))) {
            this.loadDiff(cx);
          }
          if (this.recentMode === "all" && !this.selKey && !this.picked) {
            const first = this.firstFileEntry();
            if (first) {
              this.autoSelectEntry(first, cx);
            }
          }
        } else {
          if (this.tree?.cached && !tree.cached) {
            this.tree = tree;
          }
          const nextActiveWs = this.resolveActiveWsId(curSpace);
          const nextAgent = this.resolveAgent(curSpace);
          if (nextActiveWs !== this.activeWsId || agentSignature(nextAgent) !== agentSignature(this.activeAgent)) {
            this.activeWsId = nextActiveWs;
            this.activeAgent = nextAgent;
            changed = true;
          }
          if (this.getEntry(this.selKey) && (force || this.diff.error)) {
            this.loadDiff(cx);
          }
        }
        const scopeDiverged = Boolean(
          this.recentMode !== "all" &&
          this.recentData?._scopeSig != null &&
          this.recentData._scopeSig !== this.recentScopeSig()
        );
        if (
          typeof PX.fetchRecent === "function" &&
          (this.recentMode !== "all" || Boolean(this.activeAgent || this.activeWsId)) &&
          (scopeDiverged || (hostChanged && !this.recentBusy && !this.recentData) || (!hostChanged && !this.recentData && !this.recentBusy))
        ) {
          this.refreshRecent(cx, hostChanged || scopeDiverged);
        }
      } catch (e) {
        const msg = PX.explain(e?.message ?? e);
        if (live() && this.error !== msg) {
          this.error = msg;
          changed = true;
        }
      } finally {
        if (!live()) return;
        const spun = this.manual;
        this.busy = false;
        this.manual = false;
        if (changed || spun) cx.notify();
        if (this.again) {
          this.again = false;
          this.tick(cx, true);
        }
      }
    });
  }

  refreshRecent(cx, force = false) {
    if (typeof PX.fetchRecent !== "function") return;
    const target = this.target;
    if (!target) return;
    const now = Date.now();
    if (!force && this.recentBusy && now - this.recentBusySince < HUNG_MS) {
      return;
    }

    const scope = this.resolveRecentWorkspaceScope();
    const { terminal, workspace } = scope;
    const clFilter = this.recentClFilter ?? null;
    if (this.recentMode === "all" && !terminal && !workspace && !clFilter && this.recentWsScope !== "__all__") return;
    const scopeSig = this.recentScopeSig(scope);

    const host = this.host;
    const modeAtCall = this.recentMode;
    const windowArg = modeAtCall === "all" ? "last-turn" : modeAtCall;
    const fromTurnArg = modeAtCall === "last-turn" ? this.turnRangeFromId : null;
    const toTurnArg = modeAtCall === "last-turn" && fromTurnArg != null ? this.turnRangeToId : null;
    const turnIdArg = modeAtCall === "last-turn" && fromTurnArg == null ? this.recentTurnId : null;
    const runId = ++this.recentRunId;
    const live = () => this.recentRunId === runId && this.host === host;

    this.recentBusy = true;
    this.recentBusySince = now;
    this.lastRecentPoll = now;

    cx.spawn(async (cx) => {
      let changed = false;
      try {
        const recentOpts = {
          terminal,
          workspace,
          window: windowArg,
          ...(fromTurnArg != null
            ? { fromTurn: fromTurnArg, ...(toTurnArg != null ? { toTurn: toTurnArg } : {}) }
            : { turnId: turnIdArg }),
          ...(clFilter ? { cl: clFilter } : {}),
          ...(modeAtCall !== "all" ? { includeDiffs: true } : {}),
        };
        const data = await PX.fetchRecent(target, recentOpts);
        if (!live()) return;
    const prevTurnSig = this.recentData?.effective_window === "marker"
      ? `m:${this.recentData.tracking_marker?.started_at_ms ?? ""}`
      : this.recentData?.turn_range
        ? `r:${this.recentData.turn_range.from_turn?.id}:${this.recentData.turn_range.to_turn?.id}`
        : `t:${this.recentData?.turn?.id ?? ""}`;
        this.recentData = data && typeof data === "object" ? { ...data, _scopeSig: scopeSig } : null;
        if (this.recentData && "tracking_marker" in this.recentData) {
          this.trackingMarker = this.recentData.tracking_marker ?? null;
        } else if (data && typeof data === "object") {
          this.trackingMarker = null;
        }
        // Cache immutable historical single turns and bounded historical ranges for instant revisit
        if (
          this.recentData?.turn_range?.from_turn?.id != null &&
          this.recentData?.turn_range?.to_turn?.id != null &&
          !this.recentData.turn_range.is_to_latest &&
          !this.recentData.turn_range.to_turn.is_live
        ) {
          const rKey = this.rangeCacheKey(
            this.recentData.turn_range.from_turn.id,
            this.recentData.turn_range.to_turn.id,
            scope,
          );
          if (rKey) {
            this.turnCache.set(rKey, this.recentData);
            if (this.turnCache.size > 16) {
              const oldestKey = this.turnCache.keys().next().value;
              this.turnCache.delete(oldestKey);
            }
          }
        } else if (
          this.recentData?.turn?.id != null &&
          !this.recentData.turn.is_live &&
          Array.isArray(this.recentData.available_turns) &&
          this.recentData.available_turns.length > 0 &&
          this.recentData.available_turns[0]?.id !== this.recentData.turn.id
        ) {
          const cacheKey = this.turnCacheKey(this.recentData.turn.id, scope);
          if (cacheKey) {
            this.turnCache.set(cacheKey, this.recentData);
            if (this.turnCache.size > 16) {
              const oldestKey = this.turnCache.keys().next().value;
              this.turnCache.delete(oldestKey);
            }
          }
        }
        if (this.recentError) {
          this.recentError = null;
          changed = true;
        }
        this.rebuildRecent();
        this.seedInlineDiffCache();
        changed = true;

        if (this.recentMode !== "all") {
          if (this.selKey && this.selKey.startsWith("rf:")) {
            const still = this.recentFileBy.get(this.selKey);
            if (!still) {
              if (this.recentRows.length > 0 && !this.userClosedDiffInRecent) {
                this.autoSelectEntry(this.recentRows[0], cx);
              } else {
                this.select(null);
              }
            } else {
              this.syncSelection(still);
              this.syncNavState();
              const nextTurnSig = this.recentData?.effective_window === "marker"
                ? `m:${this.recentData.tracking_marker?.started_at_ms ?? ""}`
                : this.recentData?.turn_range
                  ? `r:${this.recentData.turn_range.from_turn?.id}:${this.recentData.turn_range.to_turn?.id}`
                  : `t:${this.recentData?.turn?.id ?? ""}`;
              if (
                force ||
                prevTurnSig !== nextTurnSig ||
                this.diff.error ||
                (this.recentMode === "marker" && Boolean(still?.rf?.diff))
              ) {
                this.loadDiff(cx);
              }
            }
          } else if (
            (!this.selKey || !this.recentFileBy.has(this.selKey)) &&
            this.recentRows.length > 0 &&
            !this.userClosedDiffInRecent
          ) {
            this.autoSelectEntry(this.recentRows[0], cx);
          } else if (this.selKey && !this.recentFileBy.has(this.selKey)) {
            this.select(null);
          } else {
            this.syncNavState();
          }
        } else {
          this.syncNavState();
        }
      } catch (e) {
        if (!live()) return;
        const msg = PX.explain(e?.message ?? e);
        if (this.recentError !== msg) {
          this.recentError = msg;
          changed = true;
        }
      } finally {
        if (!live()) return;
        const wasBusy = this.recentBusy;
        this.recentBusy = false;
        if (changed || wasBusy) cx.notify();
      }
    });
  }

  rebuildRecent() {
    const data = this.recentData;
    const files = Array.isArray(data?.files) ? data.files : [];
    const keySet = new Set();
    const byKey = new Map();
    const wsIds = new Set();
    const rows = [];

    for (const rf of files) {
      if (!rf || !rf.workspace_id || !rf.rel_path) continue;
      wsIds.add(rf.workspace_id);
      keySet.add(`${rf.workspace_id}\0${rf.rel_path}`);
      if (rf.depot_path) {
        keySet.add(fileKey(rf.workspace_id, rf.depot_path));
      }
      const fk = `rf:${rf.workspace_id}\0${rf.rel_path}`;
      const ws = this.wsBy.get(rf.workspace_id) ?? {
        workspace_id: rf.workspace_id,
        name: rf.workspace_name || rf.workspace_id,
        p4client: rf.p4client || "",
        role: "worker",
      };
      const treeEntry = rf.depot_path ? this.fileBy.get(fileKey(rf.workspace_id, rf.depot_path)) : null;
      const cl = treeEntry?.cl ?? {
        change: rf.is_opened ? (rf.cl || "default") : "",
        description: "",
      };
      const f = {
        ...(treeEntry?.f ?? {}),
        depot_path: rf.depot_path ?? treeEntry?.f?.depot_path ?? null,
        rel_path: rf.rel_path,
        local_path: rf.local_path ?? treeEntry?.f?.local_path ?? null,
        action: rf.action || treeEntry?.f?.action || "edit",
        file_type: rf.file_type || treeEntry?.f?.file_type || "",
        is_opened: Boolean(rf.is_opened),
        is_binary: Boolean(rf.is_binary),
        added: rf.added ?? 0,
        deleted: rf.deleted ?? 0,
        modified_at_ms: rf.modified_at_ms ?? null,
        baseline_source: rf.baseline_source ?? null,
        existed_before: rf.existed_before,
        existed_after: rf.existed_after,
      };
      const entry = { kind: "recent", ws, cl, f, rf, fk };
      byKey.set(fk, entry);
      rows.push(entry);
    }

    const sortedRows = Recent.sortRecentFiles(rows, this.recentSort);
    const clDescriptions = new Map();
    for (const [ck, hit] of this.clBy.entries()) {
      const desc = String(hit?.cl?.description || "").trim();
      if (desc) clDescriptions.set(ck, desc);
    }
    for (const facet of Array.isArray(data?.available_cls) ? data.available_cls : []) {
      const desc = String(facet?.description || "").trim();
      if (!desc) continue;
      if (facet.workspace_id && facet.cl) {
        const ck = `${facet.workspace_id}\0${facet.cl}`;
        if (!clDescriptions.has(ck)) clDescriptions.set(ck, desc);
      }
      if (facet.cl && !clDescriptions.has(facet.cl)) {
        clDescriptions.set(facet.cl, desc);
      }
    }

    const grouped = Recent.buildGroupedRecentRows(sortedRows, {
      groupRowHeight: RECENT_GROUP_ROW,
      fileRowHeight: RECENT_FILE_ROW,
      clDescriptions,
    });

    this.recentHasMultiWs = wsIds.size > 1;
    this.recentIsGrouped = grouped.rows.some((r) => r.kind === "recent-group");
    this.recentFileKeySet = keySet;
    this.recentFileBy = byKey;
    this.recentRows = grouped.fileEntries;
    this.recentSizes = grouped.fileEntries.map(() => RECENT_FILE_ROW);
    this.recentDisplayRows = grouped.rows;
    this.recentDisplaySizes = grouped.sizes;
    this.syncNavState();
  }

  getEntry(key) {
    if (!key) return null;
    return this.fileBy.get(key) ?? this.recentFileBy.get(key) ?? null;
  }

  isLatestRecentSnapshot() {
    return Boolean(this.recentData?.turn) && !this.recentData?.turn_range && !this.isViewingHistoricalTurn();
  }

  isRecentFile(wsId, relPath, depotPath) {
    if (!wsId || !this.recentFileKeySet || this.recentFileKeySet.size === 0) return false;
    if (relPath && this.recentFileKeySet.has(`${wsId}\0${relPath}`)) return true;
    if (depotPath && this.recentFileKeySet.has(fileKey(wsId, depotPath))) return true;
    return false;
  }

  activeTrackingMarker() {
    if (this.trackingMarker !== undefined && this.trackingMarker !== null) {
      return this.trackingMarker;
    }
    return this.recentData?.tracking_marker ?? null;
  }

  resolveMarkerActionScope() {
    const scope = this.resolveRecentWorkspaceScope();
    const isAllWs = this.recentWsScope === "__all__";
    const workspaces = this.tree?.workspaces ?? [];
    const resolvedWs = isAllWs
      ? null
      : (scope.workspace || this.activeWsId || (workspaces.length === 1 ? workspaces[0].workspace_id : null));
    const allWorkspaces = isAllWs || (!resolvedWs && workspaces.length > 1);
    return {
      workspace: resolvedWs,
      allWorkspaces,
      clearAllWorkspaces: allWorkspaces,
      terminal: scope.terminal ?? null,
    };
  }

  startTrackingMarker(cx, label = "") {
    if (this.trackBusy || typeof PX.sendCheckpoint !== "function") return;
    const target = this.target;
    if (!target) return;
    const host = this.host;
    const opId = ++this.trackRunId;
    const { workspace, allWorkspaces, terminal } = this.resolveMarkerActionScope();
    if (!workspace && !allWorkspaces && !target.cwd) return;

    this.trackBusy = true;
    this.recentError = null;
    cx?.notify();

    cx.spawn(async (cx) => {
      try {
        const res = await PX.sendCheckpoint(target, {
          event: "mark",
          workspace,
          allWorkspaces,
          terminal,
          agent: this.activeAgent?.agent || this.activeAgent?.name || null,
          cwd: target.cwd || null,
          label: label || null,
        });
        if (this.host !== host || this.trackRunId !== opId) return;
        if (res && res.recorded === false) {
          this.recentError = `Cannot start tracking: ${res.reason || "outside registered workspace"}`;
          return;
        }
        const nextMarker = res?.marker ?? {
          workspace_id: workspace ?? "",
          workspace_name: workspace ? (this.wsBy.get(workspace)?.name || workspace) : "All workspaces",
          started_at_ms: Date.now(),
          label: label || "",
          anchor_turn_id: null,
          anchor_logical_turn: null,
          turns_since: 0,
          baseline_file_count: Number(res?.files_snapshotted ?? 0),
          active_workspace_count: Number(res?.workspace_count ?? 1),
        };
        this.trackingMarker = nextMarker;
        this.recentMode = "marker";
        this.recentTurnId = null;
        this.clearTurnRangeState();
        this.turnListOpen = false;
        this.userClosedDiffInRecent = false;
        this.saveRecentMode();
        this.clearStaleRecentRowsForScopeSwitch(false);
        this.recentData = {
          ...(this.recentData && typeof this.recentData === "object" ? this.recentData : {}),
          _switchingScope: false,
          window: "marker",
          effective_window: "marker",
          fallback_note: null,
          turn: null,
          turn_range: null,
          tracking_marker: nextMarker,
          files: [],
        };
        this.select(null);
        this.syncNavState();
        this.refreshRecent(cx, true);
      } catch (e) {
        if (this.host !== host || this.trackRunId !== opId) return;
        this.recentError = `Failed to start tracking: ${PX.explain(e?.message ?? e)}`;
      } finally {
        if (this.host !== host || this.trackRunId !== opId) return;
        this.trackBusy = false;
        cx.notify();
      }
    });
  }

  clearTrackingMarker(cx) {
    if (this.trackBusy || typeof PX.sendCheckpoint !== "function") return;
    const target = this.target;
    if (!target) return;
    const host = this.host;
    const opId = ++this.trackRunId;
    const { workspace, clearAllWorkspaces } = this.resolveMarkerActionScope();
    if (!workspace && !clearAllWorkspaces && !target.cwd) return;

    this.trackBusy = true;
    this.recentError = null;
    cx?.notify();

    cx.spawn(async (cx) => {
      try {
        await PX.sendCheckpoint(target, {
          event: "clear-mark",
          workspace: clearAllWorkspaces ? null : workspace,
          allWorkspaces: clearAllWorkspaces,
          cwd: target.cwd || null,
        });
        if (this.host !== host || this.trackRunId !== opId) return;
        this.trackingMarker = null;
        if (this.recentData && typeof this.recentData === "object") {
          this.recentData = { ...this.recentData, tracking_marker: null };
        }
        if (this.recentMode === "marker") {
          this.recentMode = "last-turn";
          this.recentTurnId = null;
          this.clearTurnRangeState();
          this.saveRecentMode();
          this.clearStaleRecentRowsForScopeSwitch(false);
          this.select(null);
        }
        this.syncNavState();
        this.refreshRecent(cx, true);
      } catch (e) {
        if (this.host !== host || this.trackRunId !== opId) return;
        this.recentError = `Failed to clear tracking: ${PX.explain(e?.message ?? e)}`;
      } finally {
        if (this.host !== host || this.trackRunId !== opId) return;
        this.trackBusy = false;
        cx.notify();
      }
    });
  }

  availableRecentBasis(entry) {
    if (!entry || !this.recentData) return null;
    if (this.recentMode === "all" && !this.isLatestRecentSnapshot()) return null;
    const data = this.recentData;
    const isRollingMode = this.recentMode !== "all" && this.recentMode !== "last-turn" && this.recentMode !== "marker";
    if (isRollingMode && (Boolean(data.turn) || data.effective_window !== this.recentMode)) {
      return null;
    }
    const wsId = entry.ws?.workspace_id;
    const relPath = entry.f?.rel_path || null;
    const depotPath = entry.f?.depot_path || null;
    const inRecent = entry.kind === "recent" || this.isRecentFile(wsId, relPath, depotPath);
    if (!inRecent) return null;

    if (this.recentMode === "marker") {
      const marker = data.tracking_marker ?? null;
      if (!marker || data.effective_window !== "marker") return null;
      return {
        turnId: null,
        fromTurn: null,
        toTurn: null,
        sinceMs: null,
        sinceMarker: true,
        markerStartedAtMs: marker.started_at_ms ?? null,
        markerTurnsSince: marker.turns_since ?? 0,
        isMarker: true,
        label: Recent.formatBasisLabel("marker"),
        relPath,
      };
    }

    if (this.recentMode === "last-turn" && data.turn_range?.from_turn && data.turn_range?.to_turn) {
      const tr = data.turn_range;
      return {
        turnId: null,
        fromTurn: tr.from_turn.id,
        toTurn: tr.to_turn.id,
        sinceMs: null,
        label: Recent.formatTurnRangeLabel(tr.from_turn, tr.to_turn),
        relPath,
        isRange: true,
        rangeTurnCount: tr.turn_count ?? 2,
        isToLatest: Boolean(tr.is_to_latest),
        fromTurnLogical: tr.from_turn.logical_turn ?? tr.from_turn.id,
        toTurnLogical: tr.to_turn.logical_turn ?? tr.to_turn.id,
      };
    }

    if ((this.recentMode === "last-turn" || this.recentMode === "all") && data.turn && data.turn.id != null) {
      const turn = data.turn;
      return {
        turnId: turn.id,
        fromTurn: null,
        toTurn: null,
        sinceMs: null,
        label: Recent.formatBasisLabel({ kind: "turn", turn: turn.logical_turn, live: turn.is_live }),
        relPath,
      };
    }

    const effWin = isRollingMode ? this.recentMode : (data.effective_window || null);
    const durMs = Recent.windowDurationMs(effWin);
    if (durMs) {
      const parsedGen = data.generated_at ? Date.parse(data.generated_at) : NaN;
      const anchorMs = Number.isFinite(parsedGen) ? parsedGen : (this.lastRecentPoll || Date.now());
      return {
        turnId: null,
        sinceMs: Math.max(0, anchorMs - durMs),
        label: Recent.formatBasisLabel(effWin),
        relPath,
      };
    }

    return null;
  }

  buildDiffBasisArg(avail, relPath) {
    if (!avail) return null;
    if (avail.sinceMarker) {
      return {
        sinceMarker: true,
        markerStartedAtMs: avail.markerStartedAtMs ?? null,
        relPath: relPath || null,
      };
    }
    if (avail.fromTurn != null) {
      return {
        fromTurn: avail.fromTurn,
        ...(avail.toTurn != null ? { toTurn: avail.toTurn } : {}),
        relPath: relPath || null,
      };
    }
    return {
      sinceTurn: avail.turnId ?? null,
      sinceMs: avail.sinceMs ?? null,
      relPath: relPath || null,
    };
  }

  buildSelectionBasis(entry) {
    const avail = this.availableRecentBasis(entry);
    if (!avail) return null;
    return {
      mode: this.diffBasisMode === "p4_have" ? "p4_have" : "recent",
      turnId: avail.turnId ?? null,
      ...(avail.sinceMarker
        ? { sinceMarker: true, markerStartedAtMs: avail.markerStartedAtMs ?? null }
        : {}),
      ...(avail.fromTurn != null
        ? { fromTurn: avail.fromTurn, toTurn: avail.toTurn ?? null }
        : {}),
      sinceMs: avail.sinceMs ?? null,
      label: avail.label,
      relPath: avail.relPath,
    };
  }

  buildSelectionBasisMeta(entry) {
    const avail = this.availableRecentBasis(entry);
    if (!avail) return null;
    const turnRange = this.recentData?.turn_range ?? null;
    const turn = this.recentData?.turn ?? null;
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    const pos = turn ? Recent.describeTurnPosition(turn, availTurns) : null;
    const isRange = Boolean(avail.isRange && turnRange);
    const isHistorical = isRange
      ? Boolean(!avail.isToLatest && !turnRange?.to_turn?.is_live)
      : Boolean(avail.turnId != null && (this.recentTurnId !== null || pos?.isHistorical));
    const turnStatus = isRange
      ? (turnRange?.to_turn?.status ?? "done")
      : avail.turnId != null
        ? (turn?.status ?? (pos?.isLive ? "working" : "done"))
        : null;
    const turnPosition = !isRange && avail.turnId != null ? (pos?.positionLabel || null) : null;
    const rfHit = entry?.rf ?? (entry?.ws?.workspace_id && entry?.f?.rel_path
      ? this.recentFileBy.get(`rf:${entry.ws.workspace_id}\0${entry.f.rel_path}`)?.rf
      : null);
    const baselineSource = rfHit?.baseline_source ?? entry?.f?.baseline_source ?? null;
    const isAllWs = this.recentWsScope === "__all__";
    const explicitWsId = this.recentWsScope && !isAllWs ? this.recentWsScope : null;
    const explicitWsName = explicitWsId
      ? (this.wsBy.get(explicitWsId)?.name || this.recentData?.workspace_name || explicitWsId)
      : null;
    const scopeLabel = this.hasExplicitRecentScope()
      ? Recent.formatScopeBreadcrumb({
          workspaceName: explicitWsName,
          allWorkspaces: isAllWs,
          clFilter: this.recentClFilter,
          turn: !isRange && avail.turnId != null ? turn : null,
          turnRange: isRange ? turnRange : null,
          turnPosition: !isRange && avail.turnId != null && availTurns.length > 1 ? turnPosition : null,
        })
      : "";
    return {
      isHistorical,
      isRange,
      ...(avail.isMarker
        ? {
            isMarker: true,
            markerStartedAtMs: avail.markerStartedAtMs ?? null,
            markerTurnsSince: avail.markerTurnsSince ?? 0,
          }
        : {}),
      ...(isRange
        ? {
            rangeTurnCount: avail.rangeTurnCount ?? turnRange?.turn_count ?? 2,
            isToLatest: Boolean(avail.isToLatest),
            fromTurnLogical: avail.fromTurnLogical ?? turnRange?.from_turn?.logical_turn ?? null,
            toTurnLogical: avail.toTurnLogical ?? turnRange?.to_turn?.logical_turn ?? null,
          }
        : {}),
      turnStatus,
      turnPosition,
      baselineSource,
      ...(scopeLabel ? { scopeLabel } : {}),
      ...(this.recentClFilter ? { clFilter: this.recentClFilter } : {}),
    };
  }

  isViewingHistoricalTurn() {
    if (this.turnRangeFromId !== null) {
      const tr = this.recentData?.turn_range ?? null;
      if (
        tr &&
        tr.from_turn?.id === this.turnRangeFromId &&
        (this.turnRangeToId === null || tr.to_turn?.id === this.turnRangeToId)
      ) {
        return !tr.is_to_latest;
      }
      if (this.turnRangeToId === null) return false;
      const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
      return availTurns[0]?.id !== this.turnRangeToId;
    }
    if (this.recentTurnId !== null) return true;
    const turn = this.recentData?.turn ?? null;
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (!turn || availTurns.length <= 1) {
      return false;
    }
    return Recent.describeTurnPosition(turn, availTurns).isHistorical;
  }

  setRecentMode(mode, cx) {
    if (!Recent.RECENT_MODES.includes(mode)) return;
    if (this.recentMode === mode) return;
    const prevMode = this.recentMode;
    const curEntry = this.getEntry(this.selKey);
    if (mode === "all") {
      this.exitRecentModeToAllCls(cx);
      if (curEntry && curEntry.kind === "recent") {
        const treeHit = curEntry.f.depot_path
          ? this.fileBy.get(fileKey(curEntry.ws.workspace_id, curEntry.f.depot_path))
          : null;
        if (treeHit) {
          let foldChanged = false;
          if (this.isWsCollapsed(treeHit.ws.workspace_id)) {
            this.collapsed[this.wsFoldKey(treeHit.ws.workspace_id)] = false;
            foldChanged = true;
          }
          if (this.isClCollapsed(treeHit.ws.workspace_id, treeHit.cl)) {
            this.collapsed[this.clFoldKey(treeHit.ws.workspace_id, treeHit.cl.change)] = false;
            foldChanged = true;
          }
          if (foldChanged) {
            this.saveFold();
            this.rebuild();
          }
          if (this.visibleFileKeys.has(treeHit.fk)) {
            this.autoSelected = false;
            this.select(treeHit);
            this.loadDiff(cx);
            this.scrollToRowKey("file", treeHit.fk);
          } else {
            const first = this.firstFileEntry();
            if (first) {
              this.autoSelected = false;
              this.select(first);
              this.loadDiff(cx);
            } else {
              this.select(null);
            }
          }
        } else {
          this.select(null);
        }
      }
    } else {
      this.recentMode = mode;
      this.recentTurnId = null;
      this.clearTurnRangeState();
      if (mode !== "last-turn") this.turnListOpen = false;
      this.userClosedDiffInRecent = false;
      this.saveRecentMode();
      const isRollingWindow = mode !== "last-turn" && mode !== "marker";
      const wasRollingWindow = prevMode !== "all" && prevMode !== "last-turn";
      if (mode === "marker" && this.recentData?.effective_window !== "marker") {
        this.clearStaleRecentRowsForScopeSwitch(false);
        this.select(null);
      } else if (
        isRollingWindow &&
        (!this.recentData || Boolean(this.recentData.turn) || this.recentData.effective_window !== mode)
      ) {
        this.recentData = null;
        this.recentRows = [];
        this.recentSizes = [];
        this.recentDisplayRows = [];
        this.recentDisplaySizes = [];
        this.recentFileBy = new Map();
        this.recentFileKeySet = new Set();
        this.recentHasMultiWs = false;
        this.recentIsGrouped = false;
        this.select(null);
      } else if (
        mode === "last-turn" &&
        wasRollingWindow &&
        this.recentData &&
        !this.recentData.turn
      ) {
        this.clearStaleRecentRowsForScopeSwitch(false);
      } else if (curEntry && curEntry.kind !== "recent") {
        const rfHit = this.recentFileBy.get(`rf:${curEntry.ws.workspace_id}\0${curEntry.f.rel_path}`);
        if (rfHit) {
          this.autoSelected = false;
          this.select(rfHit);
          this.loadDiff(cx);
        } else if (this.recentRows.length > 0) {
          this.autoSelectEntry(this.recentRows[0], cx);
        } else {
          this.select(null);
        }
      } else if ((!this.selKey || !this.recentFileBy.has(this.selKey)) && this.recentRows.length > 0) {
        this.autoSelectEntry(this.recentRows[0], cx);
      }
      this.refreshRecent(cx, true);
    }
    this.syncNavState();
    cx.notify();
  }

  clearStaleRecentRowsForScopeSwitch(clearCls = false) {
    this.recentRows = [];
    this.recentSizes = [];
    this.recentDisplayRows = [];
    this.recentDisplaySizes = [];
    this.recentFileBy = new Map();
    this.recentFileKeySet = new Set();
    this.recentHasMultiWs = false;
    this.recentIsGrouped = false;
    this.recentData = this.recentData
      ? {
          ...this.recentData,
          _switchingScope: true,
          files: [],
          turn: null,
          turn_range: null,
          ...(clearCls ? { available_cls: [], available_turns: [] } : { available_turns: [] }),
        }
      : null;
    if (this.recentMode !== "all" || (this.selKey && this.selKey.startsWith("rf:"))) {
      this.select(null);
    }
  }

  setRecentWsScope(wsScope, cx) {
    const next = wsScope === null || wsScope === undefined || String(wsScope).trim() === ""
      ? null
      : String(wsScope).trim();
    if (this.recentWsScope === next) return;
    this.recentWsScope = next;
    const effectiveWs = next === "__all__"
      ? null
      : (next ?? this.activeAgent?.workspaceId ?? this.activeWsId ?? null);
    if (Recent.shouldClearClForWorkspace(this.recentClFilter, effectiveWs, this.recentData?.available_cls, this.wsBy)) {
      this.recentClFilter = null;
    }
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.userClosedDiffInRecent = false;
    this.clearStaleRecentRowsForScopeSwitch(true);
    this.saveRecentScope();
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  setRecentClFilter(cl, cx) {
    const next = cl === null || cl === undefined || String(cl).trim() === ""
      ? null
      : String(cl).trim();
    if (this.recentClFilter === next) return;
    this.recentClFilter = next;
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.userClosedDiffInRecent = false;
    this.clearStaleRecentRowsForScopeSwitch(false);
    this.saveRecentScope();
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  toggleRecentClFilter(cl, cx) {
    const norm = cl === null || cl === undefined || String(cl).trim() === ""
      ? null
      : String(cl).trim();
    this.setRecentClFilter(this.recentClFilter === norm ? null : norm, cx);
  }

  resetRecentScope(cx, opts = {}) {
    if (!this.recentWsScope && !this.recentClFilter) return;
    const wsChanged = Boolean(this.recentWsScope);
    this.recentWsScope = null;
    this.recentClFilter = null;
    this.recentTurnId = null;
    this.clearTurnRangeState();
    if (!opts?.preserveClosed) this.userClosedDiffInRecent = false;
    this.clearStaleRecentRowsForScopeSwitch(wsChanged);
    this.saveRecentScope();
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  cycleRecentWsScope(cx) {
    const activeWs = this.activeWsId || this.activeAgent?.workspaceId || this.tree?.workspaces?.[0]?.workspace_id || null;
    if (this.recentWsScope === null) {
      this.setRecentWsScope("__all__", cx);
    } else if (this.recentWsScope === "__all__") {
      this.setRecentWsScope(activeWs ?? null, cx);
    } else {
      this.setRecentWsScope(null, cx);
    }
  }

  inspectTurnsForScope({ workspaceId = null, cl = null } = {}, cx) {
    const nextWs = workspaceId && String(workspaceId).trim() ? String(workspaceId).trim() : null;
    const nextCl = cl && String(cl).trim() ? String(cl).trim() : null;
    const wsChanged = this.recentWsScope !== nextWs;
    const prevMode = this.recentMode;
    this.recentWsScope = nextWs;
    this.recentClFilter = nextCl;
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.userClosedDiffInRecent = false;
    this.saveRecentScope();
    if (this.recentMode !== "last-turn") {
      this.recentMode = "last-turn";
      this.saveRecentMode();
    }
    this.clearStaleRecentRowsForScopeSwitch(wsChanged || prevMode === "all");
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  buildRecentClFacets() {
    const wsFilterId = this.recentWsScope && this.recentWsScope !== "__all__"
      ? this.recentWsScope
      : (this.activeWsId || this.activeAgent?.workspaceId || null);
    return Recent.mergeRecentClFacets({
      availableCls: this.recentData?.available_cls,
      workspaces: this.tree?.workspaces,
      wsFilterId,
      activeClFilter: this.recentClFilter,
    });
  }

  openClScopePicker() {
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    const facets = this.buildRecentClFacets();
    const items = [
      { header: true, label: "CL Scope" },
      {
        label: "All CLs",
        sublabel: "Show turns and files across all changelists in scope",
        badge: !this.recentClFilter ? "Active" : "",
        icon: "perforce",
        active: !this.recentClFilter,
        action: "set-recent-cl",
        host: hk,
        payload: { cl: null },
      },
    ];
    if (this.hasExplicitRecentScope()) {
      items.push({
        label: "Reset workspace & CL scope",
        icon: "x",
        action: "reset-recent-scope",
        host: hk,
        payload: {},
      });
    }
    if (facets.length > 0) {
      items.push({ header: true, label: `Available CLs (${facets.length})` });
      for (const f of facets) {
        const isCurrent = this.recentClFilter === f.cl;
        const label = f.is_unopened || f.cl === "unopened"
          ? "Unopened (local)"
          : f.cl === "default"
            ? "default CL"
            : `CL #${f.cl}`;
        const firstDesc = f.description ? f.description.split(/\r?\n/)[0].trim() : "";
        const subParts = [
          firstDesc,
          f.kind === "review" ? "Review" : "",
          f.workspace_names.length > 0 ? f.workspace_names.join(", ") : "",
        ].filter(Boolean);
        const badgeParts = [];
        if (f.turn_count > 0) badgeParts.push(`${f.turn_count}t`);
        if (f.file_count > 0) badgeParts.push(`${f.file_count}f`);
        items.push({
          label,
          sublabel: subParts.join(" · "),
          badge: badgeParts.join(" · ") || "0",
          icon: f.is_unopened ? "clock" : "perforce",
          active: isCurrent,
          action: "set-recent-cl",
          host: hk,
          payload: { cl: f.cl },
        });
      }
    }
    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 320,
      height: Math.min(380, menuOverlayHeight(items)),
      props: { menu: items },
    });
  }

  selectAgentByAddr(full, cx) {
    if (!full) return;
    const space = spaces().find((s) => s.active) ?? null;
    const candidates = Recent.listHostAgents({
      activeSpace: space,
      terminals: liveTerminals(),
      workspaces: this.tree?.workspaces ?? [],
      pathUnder: PX.pathUnder,
    });
    const hit = candidates.find((a) => a.full === full);
    if (!hit) return;
    this.pinnedAgentAddr = hit.full;
    this.activeAgent = hit;
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.userClosedDiffInRecent = false;
    this.reconcileAutoClForWorkspace(hit.workspaceId ?? this.activeWsId ?? null);
    if (this.recentMode !== "all") {
      this.clearStaleRecentRowsForScopeSwitch(false);
    }
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  unpinAgent(cx) {
    this.pinnedAgentAddr = null;
    const space = spaces().find((s) => s.active) ?? null;
    this.activeAgent = this.resolveAgent(space);
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.userClosedDiffInRecent = false;
    this.reconcileAutoClForWorkspace(this.activeAgent?.workspaceId ?? this.activeWsId ?? null);
    if (this.recentMode !== "all") {
      this.clearStaleRecentRowsForScopeSwitch(false);
    }
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  openAgentPicker(hostAgents = null) {
    const space = spaces().find((s) => s.active) ?? null;
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    const list = Array.isArray(hostAgents)
      ? hostAgents
      : Recent.listHostAgents({
          activeSpace: space,
          terminals: liveTerminals(),
          workspaces: this.tree?.workspaces ?? [],
          pathUnder: PX.pathUnder,
        });
    const items = [];
    if (this.checkpointError) {
      items.push(
        { header: true, label: "Checkpoint Warning" },
        {
          label: "Dismiss checkpoint warning",
          sublabel: this.checkpointError,
          badge: "Dismiss",
          icon: "alert",
          action: "dismiss-checkpoint-error",
          host: hk,
          payload: {},
        },
      );
    }
    items.push(
      { header: true, label: "Active Agent" },
      {
        label: "Auto-latch active terminal",
        sublabel: this.pinnedAgentAddr
          ? "Pinned to a specific terminal — click to follow focus"
          : "Automatically follows active coding agent",
        badge: !this.pinnedAgentAddr ? "Active" : "",
        icon: "refresh",
        active: !this.pinnedAgentAddr,
        action: "unpin-agent",
        host: hk,
        payload: {},
      },
    );
    if (list.length > 0) {
      items.push({ header: true, label: `Live Agents (${list.length})` });
      for (const a of list) {
        const isCurrent = this.activeAgent?.full === a.full;
        const isPinned = this.pinnedAgentAddr === a.full;
        const short = String(a.agent || a.name || "agent").split(/[\s/\\]/)[0];
        const subParts = [
          a.status || "idle",
          a.turn ? `Turn #${a.turn}` : "",
          a.workspaceName || "",
        ].filter(Boolean);
        items.push({
          label: `${short} · ${a.localId}`,
          sublabel: subParts.join(" · "),
          badge: isPinned ? "Pinned" : (isCurrent ? "Current" : ""),
          icon: a.status === "working" ? "spinner" : a.status === "blocked" ? "lock" : a.status === "error" ? "alert" : "check",
          active: isCurrent,
          action: "select-agent",
          host: hk,
          payload: { full: a.full },
        });
      }
    }
    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 300,
      height: Math.min(360, menuOverlayHeight(items)),
      props: { menu: items },
    });
  }

  stepTurn(direction, cx) {
    if (this.recentMode !== "last-turn") return;
    const turns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (turns.length <= 1) return;
    const activeRange = this.recentData?.turn_range ?? null;
    const curId = this.turnRangeFromId != null
      ? (direction < 0
          ? (activeRange?.from_turn?.id ?? this.turnRangeFromId)
          : (activeRange?.to_turn?.id ?? this.turnRangeToId ?? turns[0]?.id))
      : (this.recentTurnId ?? this.recentData?.turn?.id ?? turns[0]?.id);
    const curIdx = turns.findIndex((x) => x.id === curId);
    const baseIdx = curIdx >= 0 ? curIdx : 0;
    // available_turns is newest-first: direction < 0 steps older (baseIdx + 1), direction > 0 steps newer (baseIdx - 1)
    const nextIdx = direction < 0 ? baseIdx + 1 : baseIdx - 1;
    if (nextIdx < 0 || nextIdx >= turns.length) return;
    this.userClosedDiffInRecent = false;
    this.clearTurnRangeState();
    this.recentTurnId = nextIdx === 0 ? null : turns[nextIdx].id;
    const hitFrozenCache = this.applyCachedTurnIfAvailable(this.recentTurnId, cx);
    if (!hitFrozenCache) {
      this.refreshRecent(cx, true);
    }
    this.syncNavState();
    cx.notify();
  }

  jumpToLatestTurn(cx) {
    if (this.recentMode !== "last-turn") return;
    this.userClosedDiffInRecent = false;
    if (this.recentTurnId === null && !this.isViewingHistoricalTurn() && !this.isTurnRangeActive()) return;
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.refreshRecent(cx, true);
    this.syncNavState();
    cx.notify();
  }

  selectTurnById(turnId, cx) {
    this.userClosedDiffInRecent = false;
    const turns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    const isNewest = turns.length > 0 && turns[0]?.id === turnId;
    this.recentMode = "last-turn";
    this.saveRecentMode();
    this.clearTurnRangeState();
    this.recentTurnId = (turnId == null || isNewest) ? null : turnId;
    const hitFrozenCache = this.applyCachedTurnIfAvailable(this.recentTurnId, cx);
    if (!hitFrozenCache) {
      this.refreshRecent(cx, true);
    }
    this.syncNavState();
    cx.notify();
  }

  setTurnRange(fromTurnId, toTurnId = null, cx = null) {
    if (fromTurnId == null) {
      if (cx) this.jumpToLatestTurn(cx);
      return;
    }
    const turns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    const effectiveTo = toTurnId != null ? toTurnId : (turns[0]?.id ?? fromTurnId);
    const norm = turns.length > 0
      ? Recent.normalizeTurnRangeSelection(fromTurnId, effectiveTo, turns)
      : null;

    if (norm && norm.isSingle) {
      if (cx) this.selectTurnById(norm.fromTurnId, cx);
      return;
    }
    if (!norm && toTurnId != null && fromTurnId === toTurnId) {
      if (cx) this.selectTurnById(fromTurnId, cx);
      return;
    }

    this.userClosedDiffInRecent = false;
    this.recentMode = "last-turn";
    this.saveRecentMode();
    this.recentTurnId = null;
    this.turnRangePickMode = false;
    const crossTerminal = Boolean(
      norm?.fromTurn?.terminal_id &&
      norm?.toTurn?.terminal_id &&
      norm.fromTurn.terminal_id !== norm.toTurn.terminal_id
    );
    this.turnRangeFromId = norm ? norm.fromTurnId : fromTurnId;
    this.turnRangeToId = norm
      ? (crossTerminal ? norm.toTurn.id : norm.toTurnId)
      : toTurnId;

    const hitFrozenRange = this.applyCachedRangeIfAvailable(this.turnRangeFromId, this.turnRangeToId, cx);
    if (!hitFrozenRange && cx) {
      this.refreshRecent(cx, true);
    }
    this.syncNavState();
    if (cx) cx.notify();
  }

  toggleTurnTimeline(cx) {
    if (this.recentMode !== "last-turn") {
      this.openTurnPicker();
      return;
    }
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (!this.turnListOpen && availTurns.length === 0) return;
    this.turnListOpen = !this.turnListOpen;
    if (!this.turnListOpen) this.turnRangePickMode = false;
    cx.notify();
  }

  toggleTurnRangePickMode(cx) {
    if (this.recentMode !== "last-turn") return;
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (availTurns.length < 2) return;
    if (!this.turnListOpen) {
      this.turnListOpen = true;
      this.turnRangePickMode = true;
    } else {
      this.turnRangePickMode = !this.turnRangePickMode;
    }
    cx.notify();
  }

  activeAnchorTurnId() {
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (this.turnRangeFromId != null) return this.turnRangeFromId;
    if (this.recentData?.turn_range?.from_turn?.id != null) return this.recentData.turn_range.from_turn.id;
    return this.recentTurnId ?? this.recentData?.turn?.id ?? availTurns[0]?.id ?? null;
  }

  turnItemClick(key, cx) {
    this.handle.focus();
    if (!key || !key.startsWith("turn:")) return;
    const clickedId = Number(key.slice(5));
    if (!Number.isFinite(clickedId)) return;

    if (this.turnRangePickMode) {
      const anchorId = this.activeAnchorTurnId();
      if (anchorId != null && anchorId !== clickedId) {
        this.setTurnRange(anchorId, clickedId, cx);
      } else {
        this.turnRangePickMode = false;
        this.selectTurnById(clickedId, cx);
      }
      return;
    }

    this.selectTurnById(clickedId, cx);
  }

  turnItemMenu(key) {
    if (!key || !key.startsWith("turn:")) return;
    const clickedId = Number(key.slice(5));
    if (!Number.isFinite(clickedId)) return;
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    const idx = availTurns.findIndex((x) => x && x.id === clickedId);
    if (idx < 0) return;
    const turn = availTurns[idx];
    const isLatest = idx === 0;
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    const items = [
      { header: true, label: `Turn #${turn.logical_turn ?? turn.id}` },
      {
        label: `Inspect Turn #${turn.logical_turn ?? turn.id} only`,
        icon: "clock",
        action: "select-turn",
        host: hk,
        payload: { turnId: isLatest ? null : turn.id },
      },
    ];
    if (!isLatest && availTurns.length > 1) {
      const latestTurn = availTurns[0];
      items.push({
        label: `Compare Turn #${turn.logical_turn ?? turn.id} → Latest (#${latestTurn.logical_turn ?? latestTurn.id})`,
        sublabel: "Cumulative delta from this turn's start through working copy",
        icon: "expand",
        action: "select-turn-range",
        host: hk,
        payload: { fromTurnId: turn.id, toTurnId: null },
      });
    }
    const anchorId = this.activeAnchorTurnId();
    if (anchorId != null && anchorId !== turn.id) {
      const norm = Recent.normalizeTurnRangeSelection(anchorId, turn.id, availTurns);
      if (norm && !norm.isSingle && !(norm.isToLatest && norm.fromTurnId === turn.id)) {
        items.push({
          label: `Compare ${Recent.formatTurnRangeLabel(norm.fromTurn, norm.toTurn)}`,
          sublabel: `${norm.turnCount} turns`,
          icon: "split",
          action: "select-turn-range",
          host: hk,
          payload: { fromTurnId: norm.fromTurnId, toTurnId: norm.toTurnId },
        });
      }
    }
    const resolvedWs = this.recentWsScope === "__all__"
      ? null
      : (this.recentWsScope || this.resolveRecentWorkspaceScope().workspace || null);
    const wsFlag = resolvedWs ? ` --workspace ${resolvedWs}` : "";
    const clFlag = this.recentClFilter ? ` --cl ${this.recentClFilter}` : "";
    items.push({
      label: "Copy px recent command",
      text: isLatest
        ? `px recent${wsFlag}${clFlag} --window last-turn`
        : `px recent${wsFlag}${clFlag} --from-turn ${turn.id}`,
    });

    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 300,
      height: Math.min(340, menuOverlayHeight(items)),
      props: { menu: items },
    });
  }

  mergeFreshestScopeLists(cached, cacheKey) {
    const curSig = this.recentScopeSig();
    const curData = this.recentData;
    const cachedSig = cached._scopeSig ?? curSig;
    const sameScope = Boolean(
      curData &&
      typeof curData === "object" &&
      (curData._scopeSig == null || curData._scopeSig === cachedSig) &&
      cachedSig === curSig
    );
    if (!sameScope) return cached;
    const curTurns = Array.isArray(curData.available_turns) ? curData.available_turns : null;
    const cachedTurns = Array.isArray(cached.available_turns) ? cached.available_turns : [];
    const curTopId = Number(curTurns?.[0]?.id ?? -1);
    const cachedTopId = Number(cachedTurns?.[0]?.id ?? -1);
    const curTurnsFresher = Boolean(
      curTurns &&
      curTurns.length > 0 &&
      (cachedTurns.length === 0 || curTopId >= cachedTopId || curTurns.length > cachedTurns.length)
    );
    const curCls = Array.isArray(curData.available_cls) ? curData.available_cls : null;
    const cachedCls = Array.isArray(cached.available_cls) ? cached.available_cls : [];
    const curClsFresher = Boolean(
      curCls &&
      curCls.length > 0 &&
      (cachedCls.length === 0 || curTurnsFresher || curCls.length >= cachedCls.length)
    );
    const liveMarker = this.trackingMarker ?? null;
    const cachedMarker = cached.tracking_marker ?? null;
    const markerDiffers =
      (liveMarker?.started_at_ms ?? null) !== (cachedMarker?.started_at_ms ?? null) ||
      (liveMarker?.turns_since ?? null) !== (cachedMarker?.turns_since ?? null) ||
      Boolean(liveMarker) !== Boolean(cachedMarker);
    if (!curTurnsFresher && !curClsFresher && !markerDiffers) return cached;
    const merged = {
      ...cached,
      _scopeSig: curSig,
      tracking_marker: liveMarker,
      ...(curTurnsFresher ? { available_turns: curTurns } : {}),
      ...(curClsFresher ? { available_cls: curCls } : {}),
    };
    if (cacheKey) this.turnCache.set(cacheKey, merged);
    return merged;
  }

  applyCachedPayload(merged, isFrozen, cx) {
    // Invalidate any stale in-flight fetchRecent so it cannot clobber a frozen cache hit.
    if (isFrozen) {
      this.recentRunId = (this.recentRunId ?? 0) + 1;
      this.recentBusy = false;
    }
    this.recentError = null;
    this.recentData = merged;
    this.rebuildRecent();
    this.seedInlineDiffCache();
    if (this.recentRows.length > 0 && !this.userClosedDiffInRecent) {
      const still = this.selKey && this.recentFileBy.get(this.selKey);
      const pick = still ?? this.recentRows[0];
      if (pick) this.autoSelectEntry(pick, cx);
    } else if (this.selKey && !this.recentFileBy.has(this.selKey)) {
      this.select(null);
    }
    return isFrozen;
  }

  applyCachedRangeIfAvailable(fromId, toId, cx) {
    if (fromId == null || toId == null) return false;
    const cacheKey = this.rangeCacheKey(fromId, toId);
    if (!cacheKey || !this.turnCache?.has(cacheKey)) return false;
    const cached = this.turnCache.get(cacheKey);
    if (!cached || typeof cached !== "object" || !cached.turn_range) return false;
    const merged = this.mergeFreshestScopeLists(cached, cacheKey);
    const isFrozen = Boolean(!merged.turn_range.is_to_latest && !merged.turn_range.to_turn?.is_live);
    return this.applyCachedPayload(merged, isFrozen, cx);
  }

  applyCachedTurnIfAvailable(turnId, cx) {
    const cacheKey = this.turnCacheKey(turnId);
    if (!cacheKey || !this.turnCache?.has(cacheKey)) return false;
    const cached = this.turnCache.get(cacheKey);
    if (!cached || typeof cached !== "object") return false;
    const merged = this.mergeFreshestScopeLists(cached, cacheKey);
    // Materialized historical turns are frozen snapshots: no subprocess round-trip needed on revisit!
    const isFrozen = Boolean(merged.turn && merged.turn.materialized_at_ms != null && !merged.turn.is_live);
    return this.applyCachedPayload(merged, isFrozen, cx);
  }

  seedInlineDiffCache() {
    if (!this.recentRows?.length) return;
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    const ordered = [];
    const seenFk = new Set();
    if (this.selKey) {
      const selEntry = this.recentFileBy.get(this.selKey);
      if (selEntry) {
        ordered.push(selEntry);
        seenFk.add(selEntry.fk);
      }
    }
    for (const entry of this.recentRows) {
      if (!entry || seenFk.has(entry.fk)) continue;
      ordered.push(entry);
      seenFk.add(entry.fk);
    }
    const batch = [];
    for (const entry of ordered) {
      if (batch.length >= DIFF_CACHE_MAX) break;
      if (!entry?.rf?.diff) continue;
      const avail = this.availableRecentBasis(entry);
      if (!avail) continue;
      const res = inlineDiffToFileDiffResult(entry, entry.rf.diff);
      if (!res) continue;
      const basisArg = this.buildDiffBasisArg(avail, entry.f.rel_path);
      const cacheKey = PX.makeDiffCacheKey(
        hk,
        entry.ws.workspace_id,
        entry.f.depot_path ?? null,
        entry.f.rel_path ?? null,
        null,
        basisArg,
      );
      batch.push({ key: cacheKey, res, limit: 1500 });
    }
    if (batch.length > 0) {
      publishDiffCacheBatch(batch);
    }
  }

  openTurnPicker() {
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    if (!availTurns.length) return;
    const curId = this.recentTurnId ?? this.recentData?.turn?.id ?? availTurns[0]?.id;
    const isHistorical = this.isViewingHistoricalTurn() || this.isTurnRangeActive();
    const items = [{ header: true, label: `Turn History (${availTurns.length})` }];
    if (isHistorical) {
      items.push({
        label: "Jump to Latest",
        icon: "clock",
        shortcut: "0",
        action: "select-turn",
        host: this.host,
        payload: { turnId: null },
      });
    }
    const scopedFileKeysByTurn = this.buildScopedTurnFileKeys();
    for (let i = 0; i < availTurns.length; i++) {
      const turn = availTurns[i];
      const isCurrent = !this.isTurnRangeActive() && turn.id === curId;
      const isLatest = i === 0;
      const reviewedCount = this.recentClFilter
        ? (scopedFileKeysByTurn?.has(turn.id)
            ? Recent.countReviewedForTurn(turn.id, this.reviewedKeys, scopedFileKeysByTurn.get(turn.id))
            : 0)
        : Recent.countReviewedForTurn(turn.id, this.reviewedKeys);
      const fmt = Recent.formatTurnPickerItem(turn, { isCurrent, isLatest, reviewedCount });
      items.push({
        label: fmt.label,
        sublabel: fmt.sublabel,
        badge: fmt.badge,
        icon: fmt.statusKind === "live" ? "spinner" : fmt.statusKind === "blocked" ? "lock" : "clock",
        active: isCurrent,
        action: "select-turn",
        host: this.host,
        payload: { turnId: isLatest ? null : turn.id },
      });
    }
    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 320,
      height: Math.min(380, menuOverlayHeight(items)),
      props: { menu: items },
    });
  }

  cycleRecentSort(cx) {
    const modes = Recent.RECENT_SORT_MODES;
    const idx = modes.indexOf(this.recentSort);
    this.recentSort = modes[(idx + 1) % modes.length];
    this.saveRecentSort();
    this.rebuildRecent();
    this.syncNavState();
    cx.notify();
  }

  buildScopedTurnFileKeys() {
    if (!this.recentClFilter) return null;
    const map = new Map();
    const recordPayload = (payload) => {
      if (!payload || payload.turn_range || !payload.turn?.id) return;
      const set = new Set();
      for (const f of Array.isArray(payload.files) ? payload.files : []) {
        if (f?.workspace_id && f?.rel_path) set.add(`${f.workspace_id}\0${f.rel_path}`);
      }
      map.set(payload.turn.id, set);
    };
    const curSig = this.recentScopeSig();
    if (this.turnCache) {
      const scopePrefix = `${curSig}|`;
      for (const [k, v] of this.turnCache.entries()) {
        if (typeof k === "string" && k.startsWith(scopePrefix)) recordPayload(v);
      }
    }
    recordPayload(this.recentData);
    return map;
  }

  reviewKeyForEntry(entry) {
    if (!entry) return null;
    const wsId = entry.ws?.workspace_id ?? entry.rf?.workspace_id ?? "";
    const relPath = entry.f?.rel_path ?? entry.rf?.rel_path ?? entry.f?.depot_path ?? "";
    if (!wsId || !relPath) return null;
    const tr = this.recentMode === "last-turn" ? this.recentData?.turn_range : null;
    if (tr?.from_turn?.id != null && tr?.to_turn?.id != null) {
      return Recent.makeReviewKey({
        turnId: null,
        mode: `range:${tr.from_turn.id}-${tr.to_turn.id}`,
        wsId,
        relPath,
      });
    }
    if (this.recentMode === "marker") {
      const mMs = this.recentData?.tracking_marker?.started_at_ms;
      return Recent.makeReviewKey({
        turnId: null,
        mode: mMs != null ? `marker:${mMs}` : "marker",
        wsId,
        relPath,
      });
    }
    const turnId = this.recentMode === "last-turn"
      ? (this.recentTurnId ?? this.recentData?.turn?.id ?? null)
      : null;
    return Recent.makeReviewKey({ turnId, mode: this.recentMode, wsId, relPath });
  }

  isFileReviewed(entry) {
    const k = this.reviewKeyForEntry(entry);
    return Boolean(k && this.reviewedKeys.has(k));
  }

  reviewedProgress(list = null) {
    const rows = Array.isArray(list) ? list : this.recentRows;
    let reviewedCount = 0;
    for (const r of rows) {
      if (this.isFileReviewed(r)) reviewedCount++;
    }
    return { reviewedCount, total: rows.length };
  }

  toggleReviewed(entryOrKey, cx) {
    if (this.recentMode === "all") return;
    const entry = typeof entryOrKey === "string"
      ? this.getEntry(entryOrKey)
      : (entryOrKey ?? this.getEntry(this.selKey));
    if (!entry) return;
    const k = this.reviewKeyForEntry(entry);
    if (!k) return;
    if (this.reviewedKeys.has(k)) this.reviewedKeys.delete(k);
    else this.reviewedKeys.add(k);
    this.saveReviewedKeys();
    this.syncNavState();
    if (cx) cx.notify();
  }

  syncNavState() {
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    const inRecent = this.recentMode !== "all";
    const list = inRecent
      ? this.recentRows
      : this.rows.filter((r) => r.kind === "file");
    const total = list.length;
    const index = this.selKey ? list.findIndex((r) => r.fk === this.selKey) : -1;
    const canPrev = total > 0 && index > 0;
    const canNext = total > 0 && index < total - 1;
    const selEntry = this.getEntry(this.selKey);
    const reviewed = inRecent && Boolean(selEntry && this.isFileReviewed(selEntry));
    const reviewedCount = inRecent ? this.reviewedProgress(list).reviewedCount : 0;

    let turnLabel = "";
    let canOlderTurn = false;
    let canNewerTurn = false;
    let isRange = false;
    let isHistoricalTurn = false;
    if (this.recentMode === "last-turn") {
      const tb = Recent.resolveTurnBarState({
        recentMode: this.recentMode,
        recentBusy: false,
        recentTurnId: this.recentTurnId,
        turnRangeFromId: this.turnRangeFromId,
        turnRangeToId: this.turnRangeToId,
        recentData: this.recentData,
      });
      if (tb.availTurns.length > 0 && (tb.isRange || tb.turn)) {
        isRange = tb.isRange;
        isHistoricalTurn = tb.isHistorical;
        turnLabel = tb.isRange
          ? Recent.formatTurnRangeLabel(tb.activeRange.from_turn, tb.activeRange.to_turn)
          : `Turn #${tb.turn.logical_turn ?? tb.turn.id}`;
        canOlderTurn = tb.hasOlder;
        canNewerTurn = tb.hasNewer;
      }
    }

    const marker = this.activeTrackingMarker();
    const payload = {
      index,
      total,
      mode: this.recentMode,
      canPrev,
      canNext,
      reviewed,
      reviewedCount,
      ...(this.recentMode === "marker"
        ? { markerActive: Boolean(marker) }
        : {}),
      ...(turnLabel
        ? {
            turnLabel,
            canOlderTurn,
            canNewerTurn,
            isRange,
            isHistoricalTurn,
          }
        : {}),
    };
    const sig = JSON.stringify([hk, payload]);
    if (sig === this.lastNavStateSig) return;
    this.lastNavStateSig = sig;

    const prev = shared(NAV_STATE);
    const next = prev && typeof prev === "object" ? { ...prev } : {};
    const byHost = next.byHost && typeof next.byHost === "object" ? { ...next.byHost } : {};
    byHost[hk] = payload;
    next.byHost = byHost;
    setShared(NAV_STATE, next);
  }

  pollSharedRequests(cx) {
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);

    const navReq = shared(NAV_REQUEST);
    if (navReq && typeof navReq === "object" && navReq.nonce && navReq.nonce !== this.lastNavRequestNonce) {
      const reqHost = PX.hostKey(navReq.hostKey ?? navReq.host ?? navReq.on ?? null);
      if (reqHost === hk) {
        this.lastNavRequestNonce = navReq.nonce;
        if (navReq.action === "prev") this.command("prev", cx);
        else if (navReq.action === "next") this.command("next", cx);
        else if (navReq.action === "toggle_reviewed") this.toggleReviewed(this.selKey, cx);
        else if (navReq.action === "older_turn") this.command("older_turn", cx);
        else if (navReq.action === "newer_turn") this.command("newer_turn", cx);
        else if (navReq.action === "latest_turn") this.command("latest_turn", cx);
      }
    }

    const panelAct = shared(PANEL_ACTION);
    if (panelAct && typeof panelAct === "object" && panelAct.nonce && panelAct.nonce !== this.lastPanelActionNonce) {
      const actHost = PX.hostKey(panelAct.hostKey ?? panelAct.host ?? panelAct.on ?? null);
      if (actHost === hk) {
        this.lastPanelActionNonce = panelAct.nonce;
        this.applyPanelAction(panelAct, cx);
      }
    }
  }

  finishExitRecentToAllCls(prevMode, wasHistorical, hadTurn, cx) {
    if (wasHistorical || prevMode !== "last-turn" || !hadTurn) {
      this.refreshRecent(cx, true);
    }
    if (this.tree?.cached && !this.busy) {
      const curSpace = spaces().find((s) => s.active) ?? null;
      this.refresh(curSpace, cx, false);
    }
  }

  exitRecentModeToAllCls(cx) {
    const prevMode = this.recentMode;
    const wasHistoricalOrRange = this.isViewingHistoricalTurn() || this.isTurnRangeActive();
    const hadTurn = Boolean(this.recentData?.turn);
    this.recentMode = "all";
    this.recentTurnId = null;
    this.clearTurnRangeState();
    this.turnListOpen = false;
    this.userClosedDiffInRecent = false;
    this.saveRecentMode();
    if (prevMode !== "all") {
      this.finishExitRecentToAllCls(prevMode, wasHistoricalOrRange, hadTurn, cx);
    }
  }

  applyPanelAction(act, cx) {
    if (!act || !act.action) return;
    if (act.action === "select-turn") {
      this.selectTurnById(act.turnId ?? null, cx);
    } else if (act.action === "select-turn-range") {
      this.setTurnRange(act.fromTurnId ?? null, act.toTurnId ?? null, cx);
    } else if (act.action === "select-agent") {
      this.selectAgentByAddr(act.full ?? null, cx);
    } else if (act.action === "unpin-agent") {
      this.unpinAgent(cx);
    } else if (act.action === "reveal-all-cls") {
      const prevMode = this.recentMode;
      const treeEntry = act.fk ? this.fileBy.get(act.fk) : null;
      if (prevMode !== "all") {
        this.exitRecentModeToAllCls(cx);
      }
      if (treeEntry) {
        this.jumpToFile(treeEntry, cx);
      } else if (prevMode !== "all") {
        this.select(null);
        this.syncNavState();
        cx.notify();
      }
    } else if (act.action === "toggle-reviewed") {
      this.toggleReviewed(act.fk ?? this.selKey, cx);
    } else if (act.action === "select-file") {
      const entry = this.getEntry(act.fk);
      if (entry) {
        this.picked = true;
        this.autoSelected = false;
        this.userClosedDiffInRecent = false;
        if (this.selKey !== entry.fk) {
          this.select(entry);
          this.loadDiff(cx);
        } else {
          this.syncNavState();
        }
        cx.notify();
      }
    } else if (act.action === "dismiss-checkpoint-error") {
      this.checkpointError = null;
      cx.notify();
    } else if (act.action === "inspect-cl-turns") {
      this.inspectTurnsForScope({ workspaceId: act.workspaceId ?? null, cl: act.cl ?? null }, cx);
    } else if (act.action === "inspect-ws-turns") {
      this.inspectTurnsForScope({ workspaceId: act.workspaceId ?? null, cl: null }, cx);
    } else if (act.action === "set-recent-cl") {
      this.setRecentClFilter(act.cl ?? null, cx);
    } else if (act.action === "set-recent-ws") {
      this.setRecentWsScope(act.ws ?? null, cx);
    } else if (act.action === "reset-recent-scope") {
      this.resetRecentScope(cx);
    }
  }

  openShortcutsOverlay() {
    const items = [
      { header: true, label: "Navigation" },
      { label: "Next / previous file", shortcut: "↑ / ↓ · j / k" },
      { label: "First / last file", shortcut: "Home / End" },
      { label: "Fold / unfold CL or workspace", shortcut: "← / → · h / l" },
      { label: "Open wide diff pane", shortcut: "Enter" },
      { label: "Unwind: Range → Timeline → Diff → Scope → All CLs → Filters", shortcut: "Esc" },
      { header: true, label: "Recent & Turn History" },
      { label: "Toggle Turns / All CLs", shortcut: "t" },
      { label: "Start/view or clear tracking marker", shortcut: "m / M" },
      { label: "Toggle inline turn timeline", shortcut: "T" },
      { label: "Toggle turn range compare mode", shortcut: "R" },
      { label: "Open CL scope picker", shortcut: "L" },
      { label: "Cycle workspace scope (Auto / All / Active)", shortcut: "W" },
      { label: "Open agent picker", shortcut: "g" },
      { label: "Older / newer agent turn", shortcut: ", / ." },
      { label: "Jump to latest turn", shortcut: "0" },
      { label: "Toggle turn delta vs P4 Have / Full File", shortcut: "d" },
      { label: "Cycle recent file sort order", shortcut: "o" },
      { label: "Mark / unmark file reviewed", shortcut: "v" },
      { header: true, label: "Diff, Alerts & Display" },
      { label: "Previous / next diff hunk", shortcut: "[ / ] · p / n" },
      { label: "Next / previous alert file", shortcut: "a / A" },
      { label: "Cycle filter preset", shortcut: "f" },
      { label: "Toggle colorblind-safe palette", shortcut: "c" },
      { label: "Refresh workspaces", shortcut: "r" },
      { label: "Show keyboard shortcuts", shortcut: "?" },
    ];
    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 340,
      height: Math.min(680, menuOverlayHeight(items)),
      props: { menu: items },
    });
  }

  setDiffBasis(mode, cx) {
    this.handle.focus();
    const entry = this.getEntry(this.selKey);
    if (!entry) return;
    const avail = this.availableRecentBasis(entry);
    if (!avail) return;
    const next = mode === "p4_have" ? "p4_have" : "recent";
    if (this.diffBasisMode === next) return;
    this.diffBasisMode = next;
    this.diff = emptyDiff(true);
    this.syncSelection(entry);
    this.loadDiff(cx);
    cx.notify();
  }

  toggleDiffBasis(cx) {
    const next = this.diffBasisMode === "p4_have" ? "recent" : "p4_have";
    this.setDiffBasis(next, cx);
  }

  wsFoldKey(wsId) { return `ws:${wsId}`; }
  clFoldKey(wsId, change) { return `cl:${wsId}:${change}`; }

  isWsCollapsed(wsId) {
    const k = this.wsFoldKey(wsId);
    return k in this.collapsed ? this.collapsed[k] : false;
  }

  isClCollapsed(wsId, cl) {
    const k = this.clFoldKey(wsId, cl.change);
    return k in this.collapsed ? this.collapsed[k] : (cl.files?.length ?? 0) > BIG_CL;
  }

  saveFold() {
    storageSet("px-sidecar-collapsed", JSON.stringify(this.collapsed));
  }

  allCollapsed() {
    const workspaces = this.tree?.workspaces ?? [];
    if (!workspaces.length) return false;
    return workspaces.every((ws) => this.isWsCollapsed(ws.workspace_id));
  }

  toggleAllFold(cx) {
    const workspaces = this.tree?.workspaces ?? [];
    if (!workspaces.length) return;
    const expandAll = this.allCollapsed();
    for (const ws of workspaces) {
      this.collapsed[this.wsFoldKey(ws.workspace_id)] = !expandAll;
      if (expandAll) {
        for (const cl of ws.changelists ?? []) {
          this.collapsed[this.clFoldKey(ws.workspace_id, cl.change)] = false;
        }
      }
    }
    this.saveFold();
    this.rebuild();
    cx.notify();
  }

  afterFilterChange(cx) {
    this.saveFilters();
    this.rebuild();
    if (this.selKey && !this.visibleFileKeys.has(this.selKey)) {
      const first = this.firstFileEntry();
      if (first) {
        this.select(first);
        this.loadDiff(cx);
      } else {
        this.select(null);
      }
    }
    cx.notify();
  }

  clearFilters(cx) {
    if (!this.hasActiveFilters()) return;
    this.wsFilter.clear();
    this.kindFilter.clear();
    this.statusFilter.clear();
    this.actionFilter.clear();
    this.afterFilterChange(cx);
  }

  clearWsFilter(cx) {
    if (this.wsFilter.size === 0) return;
    this.wsFilter.clear();
    this.afterFilterChange(cx);
  }

  toggleWsFilter(wsId, cx) {
    if (this.wsFilter.has(wsId)) this.wsFilter.delete(wsId);
    else this.wsFilter.add(wsId);
    this.afterFilterChange(cx);
  }

  toggleKindFilter(kind, cx) {
    if (!KIND_VALUES.has(kind)) return;
    if (this.kindFilter.has(kind)) this.kindFilter.delete(kind);
    else this.kindFilter.add(kind);
    this.afterFilterChange(cx);
  }

  toggleStatusFilter(status, cx) {
    if (!STATUS_VALUES.has(status)) return;
    if (this.statusFilter.has(status)) this.statusFilter.delete(status);
    else this.statusFilter.add(status);
    this.afterFilterChange(cx);
  }

  toggleActionFilter(action, cx) {
    if (!ACTION_VALUES.has(action)) return;
    if (this.actionFilter.has(action)) this.actionFilter.delete(action);
    else this.actionFilter.add(action);
    this.afterFilterChange(cx);
  }

  applyPreset(preset, cx) {
    this.wsFilter.clear();
    this.kindFilter.clear();
    this.statusFilter.clear();
    this.actionFilter.clear();
    if (preset === "alerts" || preset === "overlaps") {
      this.statusFilter.add(preset);
    } else if (preset === "work" || preset === "review" || preset === "shelved") {
      this.kindFilter.add(preset);
    }
    this.afterFilterChange(cx);
  }

  rebuild() {
    const rows = [];
    this.wsBy = new Map();
    this.clBy = new Map();
    this.fileBy = new Map();
    this.visibleFileKeys = new Set();
    let alertCount = 0;

    const workspaces = this.tree?.workspaces ?? [];
    const activeOverlaps = this.tree?.active_overlaps ?? [];
    const roleSet = new Set();
    const validWsIds = new Set();

    for (const ws of workspaces) {
      validWsIds.add(ws.workspace_id);
      this.wsBy.set(ws.workspace_id, ws);
      roleSet.add(String(ws.role || "worker").toLowerCase());
      for (const cl of ws.changelists ?? []) {
        const ck = `${ws.workspace_id}\0${cl.change}`;
        this.clBy.set(ck, { ws, cl });
        for (const f of cl.files ?? []) {
          const fk = fileKey(ws.workspace_id, f.depot_path);
          this.fileBy.set(fk, { ws, cl, f, fk });
          if (isAlertFile(f)) alertCount++;
        }
      }
    }
    this.alertFileCount = alertCount;
    this.hasMixedRoles = roleSet.size > 1;

    // Prune stale persisted workspace filter IDs if workspace list is loaded.
    if (this.loaded && workspaces.length > 0 && this.wsFilter.size > 0) {
      let pruned = false;
      for (const id of [...this.wsFilter]) {
        if (!validWsIds.has(id)) {
          this.wsFilter.delete(id);
          pruned = true;
        }
      }
      if (pruned) this.saveFilters();
    }

    const counts = emptyFilterCounts();
    const activeFileFilter = this.statusFilter.size > 0 || this.actionFilter.size > 0;
    const activeNonWsFilter = this.kindFilter.size > 0 || activeFileFilter;

    for (const ws of workspaces) {
      const wsOk = this.matchesWsFilter(ws);
      const clientLower = String(ws.p4client || "").toLowerCase();
      const wsOvFromTree = clientLower
        ? activeOverlaps.filter(
            (o) =>
              String(o.primary_client || "").toLowerCase() === clientLower ||
              String(o.conflicting_client || "").toLowerCase() === clientLower
          ).length
        : 0;

      let wsTotalFiles = 0;
      let wsCrossMatchedFiles = 0;
      let wsHasFileOverlap = false;
      let wsAlertCount = 0;
      let wsOverlapCount = 0;
      let wsNonOvAlertCount = 0;

      const matchedCls = [];
      let wsMatchedFiles = 0;

      for (const cl of ws.changelists ?? []) {
        const kind = clKind(ws, cl);
        const kindOk = this.matchesKindFilter(ws, cl);
        const clFiles = cl.files ?? [];
        const matchedFiles = [];
        let clAlertCount = 0;
        let clOverlapCount = 0;

        for (const f of clFiles) {
          wsTotalFiles++;
          const statusOk = this.matchesStatusFilter(f);
          const actionOk = this.matchesActionFilter(f);
          const fOv = hasOverlaps(f);
          const fAlert = isAlertFile(f);

          if (fOv) wsHasFileOverlap = true;

          // Cross-facet count for workspace pill (ignores wsFilter, applies kind + status + action)
          if (kindOk && statusOk && actionOk) wsCrossMatchedFiles++;

          // Cross-facet counts for kind pills (applies ws + status + action, ignores kindFilter)
          if (wsOk && statusOk && actionOk) {
            if (kind === "work") counts.kind.work++;
            if (kind === "review") counts.kind.review++;
            if (cl.shelved) counts.kind.shelved++;
            if (cl.change === "default") counts.kind.default++;
          }

          // Cross-facet counts for status pills (applies ws + kind + action, ignores statusFilter)
          if (wsOk && kindOk && actionOk) {
            if (fAlert) counts.status.alerts++;
            if (fOv) counts.status.overlaps++;
            if (isLocked(f)) counts.status.locked++;
            if (isOutdated(f)) counts.status.outdated++;
            if (f.unresolved) counts.status.unresolved++;
            if (isBinaryFile(f)) counts.status.binary++;
          }

          // Cross-facet counts for action pills (applies ws + kind + status, ignores actionFilter)
          if (wsOk && kindOk && statusOk) {
            const actGroup = normalizeActionGroup(f.action);
            if (actGroup in counts.action) counts.action[actGroup]++;
          }

          if (wsOk && kindOk && statusOk && actionOk) {
            matchedFiles.push(f);
            if (fAlert) clAlertCount++;
            if (fOv) clOverlapCount++;
          }
        }

        if (wsOk && kindOk) {
          if (activeFileFilter && matchedFiles.length === 0) continue;
          wsMatchedFiles += matchedFiles.length;
          wsAlertCount += clAlertCount;
          wsOverlapCount += clOverlapCount;
          wsNonOvAlertCount += Math.max(0, clAlertCount - clOverlapCount);
          matchedCls.push({
            cl,
            kind,
            files: matchedFiles,
            alertCount: clAlertCount,
            overlapCount: clOverlapCount,
          });
        }
      }

      counts.ws.set(ws.workspace_id, {
        matched: wsCrossMatchedFiles,
        total: ws.opened_total ?? wsTotalFiles,
        hasOverlaps: wsOvFromTree > 0 || wsHasFileOverlap,
        ovCount: wsOvFromTree,
      });

      if (!wsOk) continue;
      if (activeNonWsFilter && matchedCls.length === 0) continue;

      const wsCollapsed = this.isWsCollapsed(ws.workspace_id);
      rows.push({
        kind: "ws",
        ws,
        collapsed: wsCollapsed,
        fileCount: activeNonWsFilter ? wsMatchedFiles : (ws.opened_total ?? wsMatchedFiles),
        ovCount: wsOverlapCount,
        alertCount: wsAlertCount,
        nonOvAlertCount: wsNonOvAlertCount,
      });
      if (wsCollapsed) continue;

      for (const { cl, kind, files, alertCount: clAlertCount, overlapCount: clOverlapCount } of matchedCls) {
        const clCollapsed = this.isClCollapsed(ws.workspace_id, cl);
        rows.push({
          kind: "cl",
          ws,
          cl,
          clKind: kind,
          collapsed: clCollapsed,
          fileCount: files.length,
          alertCount: clAlertCount,
          overlapCount: clOverlapCount,
        });
        if (clCollapsed) continue;
        for (const f of files) {
          const fk = fileKey(ws.workspace_id, f.depot_path);
          this.visibleFileKeys.add(fk);
          rows.push({ kind: "file", ws, cl, f, fk });
        }
      }
    }

    this.filterCounts = counts;
    this.rows = rows;
    this.sizes = rows.map((r) => (r.kind === "ws" ? WS_ROW : r.kind === "cl" ? CL_ROW : FILE_ROW));
    this.syncNavState();
  }

  jumpToFile(entry, cx) {
    if (!entry) return;
    let filtersChanged = false;
    if (!this.matchesWsFilter(entry.ws)) {
      this.wsFilter.clear();
      filtersChanged = true;
    }
    if (!this.matchesKindFilter(entry.ws, entry.cl)) {
      this.kindFilter.clear();
      filtersChanged = true;
    }
    if (!this.matchesStatusFilter(entry.f)) {
      this.statusFilter.clear();
      filtersChanged = true;
    }
    if (!this.matchesActionFilter(entry.f)) {
      this.actionFilter.clear();
      filtersChanged = true;
    }
    if (filtersChanged) this.saveFilters();

    const wsKey = this.wsFoldKey(entry.ws.workspace_id);
    const clKey = this.clFoldKey(entry.ws.workspace_id, entry.cl.change);
    let foldChanged = false;
    if (this.isWsCollapsed(entry.ws.workspace_id)) {
      this.collapsed[wsKey] = false;
      foldChanged = true;
    }
    if (this.isClCollapsed(entry.ws.workspace_id, entry.cl)) {
      this.collapsed[clKey] = false;
      foldChanged = true;
    }
    if (foldChanged) this.saveFold();

    if (filtersChanged || foldChanged) this.rebuild();

    this.picked = true;
    this.autoSelected = false;
    this.userClosedDiffInRecent = false;
    this.select(entry);
    this.loadDiff(cx);
    this.scrollToRowKey("file", entry.fk);
    cx.notify();
  }

  alertClick(key, cx) {
    this.handle.focus();
    if (!key || !key.startsWith("ov:")) return;
    const idx = Number(key.slice(3));
    const ov = Number.isInteger(idx) ? this.tree?.active_overlaps?.[idx] : null;
    if (!ov) return;

    const depotTarget = String(ov.depot_path || "");
    const depotLower = depotTarget.toLowerCase();
    const primaryLower = String(ov.primary_client || "").toLowerCase();
    const conflictLower = String(ov.conflicting_client || "").toLowerCase();

    let primaryMatch = null;
    let conflictMatch = null;
    let depotMatch = null;

    for (const entry of this.fileBy.values()) {
      const fDepot = String(entry.f.depot_path || "");
      if (fDepot !== depotTarget && fDepot.toLowerCase() !== depotLower) continue;
      if (!depotMatch) depotMatch = entry;
      const wsClient = String(entry.ws.p4client || "").toLowerCase();
      if (primaryLower && wsClient === primaryLower) {
        primaryMatch = entry;
        break;
      }
      if (conflictLower && wsClient === conflictLower && !conflictMatch) {
        conflictMatch = entry;
      }
    }

    const hit = primaryMatch || conflictMatch || depotMatch;
    if (hit) this.jumpToFile(hit, cx);
  }

  jumpAlert(delta, cx) {
    const matchingAlerts = [];
    for (const entry of this.fileBy.values()) {
      if (
        isAlertFile(entry.f) &&
        this.matchesWsFilter(entry.ws) &&
        this.matchesKindFilter(entry.ws, entry.cl) &&
        this.matchesStatusFilter(entry.f) &&
        this.matchesActionFilter(entry.f)
      ) {
        matchingAlerts.push(entry);
      }
    }
    if (!matchingAlerts.length) return;
    const at = matchingAlerts.findIndex((e) => e.fk === this.selKey);
    const n = matchingAlerts.length;
    const to = at < 0 ? (delta >= 0 ? 0 : n - 1) : (at + delta + n) % n;
    this.jumpToFile(matchingAlerts[to], cx);
  }

  firstFileEntry() {
    const row = this.rows.find((r) => r.kind === "file");
    return row ? { ws: row.ws, cl: row.cl, f: row.f, fk: row.fk } : null;
  }

  scrollToRowKey(kind, key) {
    const idx = this.rows.findIndex((r) => {
      if (kind === "file") return r.kind === "file" && r.fk === key;
      if (kind === "cl") return r.kind === "cl" && `${r.ws.workspace_id}\0${r.cl.change}` === key;
      if (kind === "ws") return r.kind === "ws" && r.ws.workspace_id === key;
      return false;
    });
    if (idx >= 0) this.scroll.scroll_to_item(idx, "center");
  }

  toggleWs(wsId, cx) {
    const collapsing = !this.isWsCollapsed(wsId);
    this.collapsed[this.wsFoldKey(wsId)] = collapsing;
    this.saveFold();
    this.rebuild();
    if (!collapsing && this.selKey && this.visibleFileKeys.has(this.selKey)) {
      this.scrollToRowKey("file", this.selKey);
    }
    cx.notify();
  }

  toggleCl(wsId, cl, cx) {
    const collapsing = !this.isClCollapsed(wsId, cl);
    this.collapsed[this.clFoldKey(wsId, cl.change)] = collapsing;
    this.saveFold();
    this.rebuild();
    if (!collapsing && this.selKey && this.visibleFileKeys.has(this.selKey)) {
      this.scrollToRowKey("file", this.selKey);
    }
    cx.notify();
  }

  syncSelection(entry) {
    const all = { ...(shared(SELECTION) ?? {}) };
    const byHost = { ...(all.byHost && typeof all.byHost === "object" ? all.byHost : {}) };
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    if (entry && this.target) {
      const payload = selectionPayload(
        entry,
        this.target,
        this.buildSelectionBasis(entry),
        this.buildSelectionBasisMeta(entry),
      );
      byHost[hk] = payload;
      if (this.space) all[this.space] = payload;
    } else {
      byHost[hk] = null;
      if (this.space) delete all[this.space];
    }
    all.byHost = byHost;
    setShared(SELECTION, all);
  }

  select(entry) {
    this.selKey = entry ? entry.fk : null;
    if (!entry) {
      this.autoSelected = false;
    } else {
      this.diffBasisMode = entry.kind === "recent" ? "recent" : "p4_have";
    }
    this.diff = emptyDiff(Boolean(entry));
    this.syncSelection(entry);
    this.syncNavState();
  }

  autoSelectEntry(entry, cx) {
    if (!entry) return;
    this.autoSelected = true;
    this.select(entry);
    if (cx) this.loadDiff(cx);
  }

  pick(entry, cx) {
    this.picked = true;
    this.userClosedDiffInRecent = false;
    if (this.selKey === entry.fk) {
      if (this.autoSelected) {
        this.autoSelected = false;
        this.syncNavState();
      } else {
        if (this.recentMode !== "all") this.userClosedDiffInRecent = true;
        this.select(null);
      }
    } else {
      this.autoSelected = false;
      this.select(entry);
      this.loadDiff(cx);
    }
    cx.notify();
  }

  buildInlineDiffState(res, entry) {
    const filePath = entry.f.rel_path || entry.f.depot_path || "";
    const lines = Array.isArray(res.lines) ? res.lines : [];
    // Skip re-tokenizing if the exact same diff lines and note are already rendered
    if (
      this.diff &&
      !this.diff.loading &&
      !this.diff.error &&
      this.diff.meta &&
      this.diff.meta.rel_path === res.rel_path &&
      this.diff.meta.basis_label === res.basis_label &&
      this.diff.note === (res.note ?? null) &&
      PX.linesEqual(this.diff.meta.lines, lines)
    ) {
      return {
        ...this.diff,
        meta: res,
        added: res.added ?? this.diff.added,
        deleted: res.deleted ?? this.diff.deleted,
        isBinary: Boolean(res.is_binary),
      };
    }
    const built = PX.buildUnifiedRows(lines, filePath);
    const sizes = built.rows.map((r) => (r.kind === "@" ? 24 : 21));
    return {
      rows: built.rows,
      sizes,
      hunkIndices: built.hunkIndices,
      hunkCursor: built.hunkIndices.length > 0 ? 0 : -1,
      note: res.note ?? null,
      error: false,
      added: res.added ?? built.added ?? 0,
      deleted: res.deleted ?? built.deleted ?? 0,
      isBinary: Boolean(res.is_binary),
      meta: res,
      width: PX.diffWidth(built.rows, 78),
      loading: false,
    };
  }

  loadDiff(cx, force = false) {
    const entry = this.getEntry(this.selKey);
    const target = this.target;
    if (!entry || !target) return;
    const fk = this.selKey;
    const hk = this.host ?? PX.hostKey(target?.on ?? null);
    const avail = this.availableRecentBasis(entry);
    const useRecent = Boolean(avail) && this.diffBasisMode !== "p4_have";
    let basisArg = null;
    if (useRecent) {
      basisArg = this.buildDiffBasisArg(avail, entry.f.rel_path);
    } else if (!entry.f.depot_path && entry.f.rel_path) {
      basisArg = { relPath: entry.f.rel_path };
    }
    const cacheKey = PX.makeDiffCacheKey(
      hk,
      entry.ws.workspace_id,
      entry.f.depot_path ?? null,
      entry.f.rel_path ?? null,
      null,
      basisArg,
    );

    // Fast path: consume inline diff returned by `px recent --include-diffs` with ZERO extra subprocess!
    if (!force && useRecent) {
      const rfEntry = entry.rf
        ? entry
        : (entry.ws?.workspace_id && entry.f?.rel_path
          ? this.recentFileBy.get(`rf:${entry.ws.workspace_id}\0${entry.f.rel_path}`)
          : null);
      if (rfEntry?.rf?.diff) {
        const inlineRes = inlineDiffToFileDiffResult(rfEntry, rfEntry.rf.diff);
        if (inlineRes) {
          this.token = (this.token ?? 0) + 1;
          publishDiffCache(cacheKey, inlineRes, 1500);
          this.diff = this.buildInlineDiffState(inlineRes, entry);
          cx.notify();
          return;
        }
      }
    }

    const token = (this.token ?? 0) + 1;
    this.token = token;
    cx.spawn(async (cx) => {
      let diff;
      try {
        const res = basisArg
          ? await PX.fetchFileDiff(target, entry.ws.workspace_id, entry.f.depot_path ?? null, 1500, null, basisArg)
          : await PX.fetchFileDiff(target, entry.ws.workspace_id, entry.f.depot_path, 1500);
        publishDiffCache(cacheKey, res, 1500);
        diff = this.buildInlineDiffState(res, entry);
      } catch (e) {
        diff = {
          ...emptyDiff(false),
          error: true,
          note: `Cannot load diff: ${PX.explain(e?.message ?? e)}`,
        };
      }
      if (this.token !== token || this.selKey !== fk) return;
      this.diff = diff;
      cx.notify();
    });
  }

  jumpHunk(delta, cx) {
    const indices = this.diff.hunkIndices;
    if (!indices || !indices.length) return;
    const n = indices.length;
    const next = this.diff.hunkCursor < 0
      ? (delta >= 0 ? 0 : n - 1)
      : (this.diff.hunkCursor + delta + n) % n;
    this.diff.hunkCursor = next;
    this.diffScroll.scroll_to_item(indices[next], "center");
    cx.notify();
  }

  expand() {
    openWideDiff(this.space, this.target?.on ?? null);
  }

  itemClick(key, cx) {
    this.handle.focus();
    if (key.startsWith("ws:")) {
      this.toggleWs(key.slice(3), cx);
    } else if (key.startsWith("cl:")) {
      const hit = this.clBy.get(key.slice(3));
      if (hit) this.toggleCl(hit.ws.workspace_id, hit.cl, cx);
    } else if (key.startsWith("f:")) {
      const fk = key.slice(2);
      const hit = this.fileBy.get(fk);
      if (hit) this.pick(hit, cx);
    } else if (key.startsWith("rf:")) {
      const hit = this.recentFileBy.get(key);
      if (hit) this.pick(hit, cx);
    } else if (key.startsWith("rg:")) {
      const rest = key.slice(3);
      const sep = rest.indexOf("\0");
      const cl = sep >= 0 ? rest.slice(sep + 1) : rest;
      if (cl) this.toggleRecentClFilter(cl, cx);
    }
  }

  itemMenu(key) {
    const show = (items) => openOverlay({
      mod: MOD, kind: "popup", width: 260, height: Math.min(380, menuOverlayHeight(items)), props: { menu: items },
    });
    const hk = this.host ?? PX.hostKey(this.target?.on ?? null);
    if (key.startsWith("ws:")) {
      const ws = this.wsBy.get(key.slice(3));
      if (ws) show([
        {
          label: `Inspect turns for workspace ${ws.name}`,
          icon: "clock",
          action: "inspect-ws-turns",
          host: hk,
          payload: { workspaceId: ws.workspace_id },
        },
        { label: `Copy client (${ws.p4client})`, text: ws.p4client },
        { label: "Copy root path", text: ws.root_path },
      ]);
      return;
    }
    if (key.startsWith("cl:")) {
      const hit = this.clBy.get(key.slice(3));
      if (hit) {
        const items = [
          {
            label: hit.cl.change === "default"
              ? "Inspect turns for default CL"
              : `Inspect turns for CL #${hit.cl.change}`,
            icon: "clock",
            action: "inspect-cl-turns",
            host: hk,
            payload: { workspaceId: hit.ws.workspace_id, cl: hit.cl.change },
          },
        ];
        if (this.tree?.review_configured && this.target) {
          items.push({
            label: hit.cl.change === "default"
              ? "Open default CL in review tool"
              : `Open CL #${hit.cl.change} in review tool`,
            action: "review",
            icon: "expand",
            target: this.target,
            workspaceId: hit.ws.workspace_id,
            cl: hit.cl.change,
            shelved: Boolean(hit.cl.shelved),
          });
        }
        if (hit.cl.change !== "default") {
          items.push(
            { label: `Copy CL #${hit.cl.change}`, text: hit.cl.change },
            { label: "Copy description", text: hit.cl.description || "" },
            {
              label: "Copy px review command",
              text: `px review --workspace ${hit.ws.workspace_id} --cl ${hit.cl.change}${hit.cl.shelved ? " --shelved" : ""}`,
            },
          );
        } else {
          items.push({
            label: "Copy px review command",
            text: `px review --workspace ${hit.ws.workspace_id}`,
          });
        }
        if (items.length) show(items);
      }
      return;
    }
    if (key.startsWith("f:")) {
      const hit = this.fileBy.get(key.slice(2));
      if (hit) {
        const items = [];
        if (this.target) {
          items.push({
            label: "Open wide diff pane",
            action: "open-diff",
            icon: "expand",
            space: this.space,
            fk: hit.fk,
            host: this.host ?? PX.hostKey(this.target?.on ?? null),
            selection: selectionPayload(
              hit,
              this.target,
              this.buildSelectionBasis(hit),
              this.buildSelectionBasisMeta(hit),
            ),
          });
        }
        items.push(
          { label: "Copy depot path", text: hit.f.depot_path },
          ...(hit.f.local_path ? [{ label: "Copy local path", text: hit.f.local_path }] : []),
          { label: `Copy client (${hit.ws.p4client})`, text: hit.ws.p4client },
        );
        show(items);
      }
      return;
    }
    if (key.startsWith("rf:")) {
      const hit = this.recentFileBy.get(key);
      if (hit) {
        const items = [];
        if (this.target) {
          items.push({
            label: "Open wide diff pane",
            action: "open-diff",
            icon: "expand",
            space: this.space,
            fk: hit.fk,
            host: this.host ?? PX.hostKey(this.target?.on ?? null),
            selection: selectionPayload(
              hit,
              this.target,
              this.buildSelectionBasis(hit),
              this.buildSelectionBasisMeta(hit),
            ),
          });
        }
        const treeFk = hit.f.depot_path ? fileKey(hit.ws.workspace_id, hit.f.depot_path) : null;
        if (treeFk && this.fileBy.has(treeFk)) {
          items.push({
            label: "Reveal in All CLs",
            action: "reveal-all-cls",
            icon: "perforce",
            host: this.host,
            payload: { fk: treeFk },
          });
        }
        items.push({
          label: this.isFileReviewed(hit) ? "Unmark reviewed" : "Mark as reviewed",
          action: "toggle-reviewed",
          icon: "check",
          shortcut: "v",
          host: this.host,
          payload: { fk: hit.fk },
        });
        items.push(
          ...(hit.f.depot_path ? [{ label: "Copy depot path", text: hit.f.depot_path }] : []),
          ...(hit.f.rel_path ? [{ label: "Copy relative path", text: hit.f.rel_path }] : []),
          ...(hit.f.local_path ? [{ label: "Copy local path", text: hit.f.local_path }] : []),
          ...(hit.ws.p4client ? [{ label: `Copy client (${hit.ws.p4client})`, text: hit.ws.p4client }] : []),
        );
        if (items.length) show(items);
      }
    }
  }

  // Keyboard: ↑/↓ (k/j) across files, Home/End first/last, ←/→ (h/l) fold/unfold,
  // t toggle Last Turn / All CLs, T turn history picker, g agent picker, d toggle diff basis,
  // ,/. older/newer turn, 0 latest turn, o cycle recent sort, v mark reviewed, ? shortcuts overlay,
  // a/A next/prev alert file, [/] (p/n) prev/next diff hunk, f cycle filter preset,
  // c toggle CVD, Esc close diff / return to All CLs / clear filters, Enter wide diff, r refresh.
  key(e, cx) {
    if (e.modifiers?.control || e.modifiers?.alt || e.modifiers?.platform) return;
    if (e.key === "?" || (e.key === "/" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("shortcuts", cx);
      return;
    }
    if (e.key === "A" || (e.key === "a" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("prev_alert", cx);
      return;
    }
    if (e.key === "T" || (e.key === "t" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("open_turn_picker", cx);
      return;
    }
    if (e.key === "R" || (e.key === "r" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("toggle_turn_range_pick", cx);
      return;
    }
    if (e.key === "L" || (e.key === "l" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("open_cl_scope_picker", cx);
      return;
    }
    if (e.key === "W" || (e.key === "w" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("cycle_recent_ws_scope", cx);
      return;
    }
    if (e.key === "M" || (e.key === "m" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("clear_or_start_tracking", cx);
      return;
    }
    const map = {
      down: "next", j: "next",
      up: "prev", k: "prev",
      home: "first",
      end: "last",
      enter: "expand",
      escape: "escape",
      r: "refresh",
      left: "fold", h: "fold",
      right: "unfold", l: "unfold",
      "[": "prev_hunk", p: "prev_hunk",
      "]": "next_hunk", n: "next_hunk",
      a: "next_alert",
      f: "cycle_filter",
      c: "toggle_cvd",
      t: "toggle_recent",
      m: "toggle_tracking_view",
      g: "open_agent_picker",
      d: "toggle_basis",
      ",": "older_turn",
      ".": "newer_turn",
      "0": "latest_turn",
      o: "cycle_recent_sort",
      v: "toggle_reviewed",
    };
    const c = map[e.key];
    if (!c) return;
    cx.stop_propagation();
    this.command(c, cx);
  }

  command(c, cx) {
    if (c === "refresh") {
      this.manual = true;
      this.tick(cx, true);
      cx.notify();
      return;
    }
    if (c === "toggle_cvd") {
      this.toggleCvd(cx);
      return;
    }
    if (c === "toggle_recent") {
      this.setRecentMode(this.recentMode === "all" ? "last-turn" : "all", cx);
      return;
    }
    if (c === "toggle_tracking_view") {
      if (this.activeTrackingMarker()) {
        this.setRecentMode(this.recentMode === "marker" ? "last-turn" : "marker", cx);
      } else {
        this.startTrackingMarker(cx);
      }
      return;
    }
    if (c === "clear_or_start_tracking") {
      if (this.activeTrackingMarker()) {
        this.clearTrackingMarker(cx);
      } else {
        this.startTrackingMarker(cx);
      }
      return;
    }
    if (c === "open_turn_picker") {
      this.toggleTurnTimeline(cx);
      return;
    }
    if (c === "toggle_turn_range_pick") {
      this.toggleTurnRangePickMode(cx);
      return;
    }
    if (c === "open_cl_scope_picker") {
      if (this.recentMode !== "all") this.openClScopePicker();
      return;
    }
    if (c === "cycle_recent_ws_scope") {
      if (this.recentMode !== "all") this.cycleRecentWsScope(cx);
      return;
    }
    if (c === "open_agent_picker") {
      const activeSpace = spaces().find((s) => s.active) ?? null;
      const hostAgents = Recent.listHostAgents({
        activeSpace,
        terminals: liveTerminals(),
        workspaces: this.tree?.workspaces ?? [],
        pathUnder: PX.pathUnder,
      });
      this.openAgentPicker(hostAgents);
      return;
    }
    if (c === "toggle_basis") {
      if (this.selKey) this.toggleDiffBasis(cx);
      return;
    }
    if (c === "older_turn") {
      this.stepTurn(-1, cx);
      return;
    }
    if (c === "newer_turn") {
      this.stepTurn(1, cx);
      return;
    }
    if (c === "latest_turn") {
      this.jumpToLatestTurn(cx);
      return;
    }
    if (c === "cycle_recent_sort") {
      if (this.recentMode !== "all") this.cycleRecentSort(cx);
      return;
    }
    if (c === "toggle_reviewed") {
      if (this.recentMode === "all") return;
      if (this.selKey) this.toggleReviewed(this.selKey, cx);
      return;
    }
    if (c === "shortcuts") {
      this.openShortcutsOverlay();
      return;
    }
    if (c === "expand") {
      if (this.selKey) this.expand();
      return;
    }
    if (c === "escape") {
      const timelineVisible = Boolean(
        this.turnListOpen &&
        this.recentMode === "last-turn" &&
        Array.isArray(this.recentData?.available_turns) &&
        this.recentData.available_turns.length > 0
      );
      if (this.turnListOpen && !timelineVisible) {
        this.turnListOpen = false;
        this.turnRangePickMode = false;
      }
      if (this.turnRangePickMode) {
        this.turnRangePickMode = false;
        cx.notify();
      } else if (timelineVisible) {
        this.turnListOpen = false;
        cx.notify();
      } else if (this.recentMode === "last-turn" && this.isTurnRangeActive()) {
        this.jumpToLatestTurn(cx);
      } else if (this.selKey) {
        this.picked = true;
        this.autoSelected = false;
        if (this.recentMode !== "all") this.userClosedDiffInRecent = true;
        this.select(null);
        cx.notify();
      } else if (this.recentMode !== "all" && this.hasExplicitRecentScope()) {
        this.resetRecentScope(cx, { preserveClosed: true });
      } else if (this.recentMode !== "all") {
        this.setRecentMode("all", cx);
      } else if (this.hasActiveFilters()) {
        this.clearFilters(cx);
      }
      return;
    }
    if (c === "prev_hunk") {
      if (this.selKey) this.jumpHunk(-1, cx);
      return;
    }
    if (c === "next_hunk") {
      if (this.selKey) this.jumpHunk(1, cx);
      return;
    }
    if (c === "next_alert") {
      this.jumpAlert(1, cx);
      return;
    }
    if (c === "prev_alert") {
      this.jumpAlert(-1, cx);
      return;
    }
    if (c === "cycle_filter") {
      const preset = this.currentPreset();
      if (preset === null) {
        this.applyPreset("all", cx);
      } else {
        const idx = FILTER_PRESETS.indexOf(preset);
        this.applyPreset(FILTER_PRESETS[(idx + 1) % FILTER_PRESETS.length], cx);
      }
      return;
    }

    if (c === "next" || c === "prev" || c === "first" || c === "last") {
      if (this.recentMode !== "all") {
        const list = this.recentRows;
        if (!list.length) return;
        const at = list.findIndex((r) => r.fk === this.selKey);
        let to;
        if (c === "first") to = 0;
        else if (c === "last") to = list.length - 1;
        else if (at < 0) to = c === "next" ? 0 : list.length - 1;
        else to = Math.max(0, Math.min(list.length - 1, at + (c === "next" ? 1 : -1)));
        if (to === at) return;
        const entry = list[to];
        this.picked = true;
        this.autoSelected = false;
        this.userClosedDiffInRecent = false;
        this.select(entry);
        this.loadDiff(cx);
        const displayIdx = this.recentDisplayRows.findIndex((r) => r.kind === "recent" && r.fk === entry.fk);
        this.recentScroll.scroll_to_item(displayIdx >= 0 ? displayIdx : to, "center");
        cx.notify();
        return;
      }
      const files = this.rows.map((r, i) => [r, i]).filter(([r]) => r.kind === "file");
      if (!files.length) return;
      const at = files.findIndex(([r]) => r.fk === this.selKey);
      let to;
      if (c === "first") to = 0;
      else if (c === "last") to = files.length - 1;
      else if (at < 0) to = c === "next" ? 0 : files.length - 1;
      else to = Math.max(0, Math.min(files.length - 1, at + (c === "next" ? 1 : -1)));
      if (to === at) return;
      const [row, idx] = files[to];
      this.picked = true;
      this.autoSelected = false;
      this.select({ ws: row.ws, cl: row.cl, f: row.f, fk: row.fk });
      this.loadDiff(cx);
      this.scroll.scroll_to_item(idx, "center");
      cx.notify();
      return;
    }

    if (c === "fold" || c === "unfold") {
      const entry = this.selKey ? this.fileBy.get(this.selKey) : null;
      if (entry) {
        if (c === "fold") {
          if (!this.isClCollapsed(entry.ws.workspace_id, entry.cl)) {
            this.toggleCl(entry.ws.workspace_id, entry.cl, cx);
          } else if (!this.isWsCollapsed(entry.ws.workspace_id)) {
            this.toggleWs(entry.ws.workspace_id, cx);
          }
        } else {
          if (this.isWsCollapsed(entry.ws.workspace_id)) {
            this.toggleWs(entry.ws.workspace_id, cx);
          } else if (this.isClCollapsed(entry.ws.workspace_id, entry.cl)) {
            this.toggleCl(entry.ws.workspace_id, entry.cl, cx);
          }
        }
        return;
      }
      const firstWs = this.tree?.workspaces?.[0];
      if (firstWs && this.isWsCollapsed(firstWs.workspace_id) !== (c === "fold")) {
        this.toggleWs(firstWs.workspace_id, cx);
      }
    }
  }

  iconButton(id, iconName, tip, onClick, t, opts = {}) {
    const size = opts.size ?? 24;
    const iconSize = opts.iconSize ?? 13;
    const active = Boolean(opts.active);
    const activeColor = opts.activeColor ?? t.ansi4;
    const glyph = opts.spin
      ? svg(PX.icon(iconName)).size(iconSize).spin(opts.spin)
      : svg(PX.icon(iconName)).size(iconSize);
    return div().id(id).size(size).flex_none().flex().items_center().justify_center().rounded(6).cursor_pointer()
      .when(active, (e) => e.bg(t.selected).text_color(activeColor))
      .when(!active, (e) => e.text_color(t.dim))
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .tooltip(tip)
      .on_click(onClick)
      .child(glyph);
  }

  wsRow(row, t) {
    const { ws, collapsed, fileCount } = row;
    const isCurrent = Boolean(this.activeWsId) && this.activeWsId === ws.workspace_id;
    const roleLower = String(ws.role || "").toLowerCase();
    const showRoleBadge = Boolean(ws.role) && (roleLower !== "worker" || this.hasMixedRoles);
    const roleColor = roleLower === "reviewer" ? t.ansi5 : roleLower === "integration" ? t.ansi4 : t.ansi2;
    const ovCount = row.ovCount ?? 0;
    const nonOvAlertCount = row.nonOvAlertCount ?? 0;
    const tip = [
      `${ws.name} (${ws.role || "worker"})`,
      ...(isCurrent ? ["Active Herdr workspace"] : []),
      `client: ${ws.p4client}`,
      `root: ${ws.root_path}`,
      ...(ovCount > 0 ? [`overlaps: ${ovCount}`] : []),
      ...(nonOvAlertCount > 0 ? [`other alerts (locks/outdated/unresolved): ${nonOvAlertCount}`] : []),
      ...(ws.error ? [`error: ${ws.error}`] : []),
    ].join("\n");

    return h_flex().w_full().overflow_hidden().h(WS_ROW).flex_none().pr(8).items_center().rounded(6).cursor_pointer()
      .bg(t.raised).hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(div().w(3).h_full().flex_none().when(isCurrent, (e) => e.bg(t.ansi4)))
      .child(h_flex().flex_1().min_w(0).pl(5).gap(6).items_center()
        .child(svg(PX.icon(collapsed ? "chevron-right" : "chevron-down")).size(12).flex_none().text_color(t.dim))
        .child(div().flex_none().font_semibold().text_size(12).text_color(t.foreground).child(ws.name))
        .when(showRoleBadge, (e) => e.child(
          div().flex_none().px(5).py(0.5).rounded(4).bg(roleColor + "22").text_size(9.5).font_semibold().text_color(roleColor).child(ws.role)
        ))
        .when(Boolean(ws.active_cl), (e) => e.child(div().flex_none().px(5).py(0.5).rounded(4).bg(t.ansi4 + "20").text_size(9.5).text_color(t.ansi4).child(`CL #${ws.active_cl}`)))
        .child(div().flex_1().min_w(0).truncate().text_size(10.5).text_color(t.dim).child(ws.p4client))
        .when(Boolean(ws.error), (e) => e.child(div().flex_none().tooltip(ws.error).child(svg(PX.icon("alert")).size(11).text_color(t.ansi3))))
        .when(ovCount > 0, (e) => e.child(
          h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi1)
            .tooltip(`${ovCount} overlap alert${ovCount === 1 ? "" : "s"} in ${ws.p4client}`)
            .child(svg(PX.icon("users")).size(11))
            .child(String(ovCount))
        ))
        .when(nonOvAlertCount > 0, (e) => e.child(
          h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi3)
            .tooltip(`${nonOvAlertCount} alert file${nonOvAlertCount === 1 ? "" : "s"} (lock/outdated/unresolved) in ${ws.name}`)
            .child(svg(PX.icon("alert")).size(11))
            .child(String(nonOvAlertCount))
        ))
        .child(div().flex_none().text_size(10.5).text_color(t.muted).child(`${fileCount}f`)));
  }

  clRow(row, t) {
    const { cl, collapsed, fileCount } = row;
    const kind = row.clKind || clKind(row.ws, cl);
    const isReview = kind === "review";
    const title = cl.change === "default" ? "default" : `CL #${cl.change}`;
    const first = (cl.description || "").split("\n")[0];
    const shelvedCount = Math.max(1, cl.shelved_count ?? 1);
    const clOverlapCount = row.overlapCount ?? 0;
    const clNonOvAlertCount = Math.max(0, (row.alertCount ?? 0) - clOverlapCount);
    const clTip = [
      cl.change === "default" ? `Default changelist (${isReview ? "Review" : "Work"})` : `CL #${cl.change} (${isReview ? "Review" : "Work"})`,
      ...(cl.change !== "default" ? [cl.description || "(no description)"] : []),
      ...(clOverlapCount > 0 ? [`${clOverlapCount} overlap file${clOverlapCount === 1 ? "" : "s"}`] : []),
      ...(clNonOvAlertCount > 0 ? [`${clNonOvAlertCount} alert file${clNonOvAlertCount === 1 ? "" : "s"} (lock/outdated/unresolved)`] : []),
    ].join("\n");

    return h_flex().w_full().overflow_hidden().h(CL_ROW).flex_none().pl(13).pr(8).gap(6).items_center().rounded(6).cursor_pointer()
      .hover((s) => s.bg(t.hover))
      .tooltip(clTip)
      .child(div().w(1).h_full().flex_none().bg(t.border))
      .child(svg(PX.icon(collapsed ? "chevron-right" : "chevron-down")).size(12).flex_none().text_color(t.dim))
      .child(div().flex_none().font_semibold().text_size(11.5).text_color(t.foreground).child(title))
      .when(isReview, (e) => e.child(
        div().flex_none().px(5).py(0.5).rounded(4).bg(t.ansi5 + "22").text_size(9.5).font_semibold().text_color(t.ansi5).child("Review")
      ))
      .child(div().flex_1().min_w(0).truncate().text_size(11).text_color(t.muted).child(cl.change === "default" ? "" : (first || "(no description)")))
      .when(clOverlapCount > 0, (e) => e.child(
        h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi1)
          .tooltip(`${clOverlapCount} overlap file${clOverlapCount === 1 ? "" : "s"} in ${title}`)
          .child(svg(PX.icon("users")).size(11))
          .child(String(clOverlapCount))
      ))
      .when(clNonOvAlertCount > 0, (e) => e.child(
        h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi3)
          .tooltip(`${clNonOvAlertCount} alert file${clNonOvAlertCount === 1 ? "" : "s"} (lock/outdated/unresolved) in ${title}`)
          .child(svg(PX.icon("alert")).size(11))
          .child(String(clNonOvAlertCount))
      ))
      .when(Boolean(cl.shelved), (e) => e.child(
        h_flex().flex_none().gap(3).px(5).py(0.5).rounded(4).items_center().bg(t.ansi5 + "22").text_size(10).text_color(t.ansi5)
          .tooltip(`${shelvedCount} shelved file${shelvedCount === 1 ? "" : "s"}`)
          .child(svg(PX.icon("shelf")).size(11))
          .child(String(shelvedCount))
      ))
      .child(div().flex_none().text_size(10).text_color(t.dim).child(String(fileCount)));
  }

  fileRow(row, t, c) {
    const { f, fk } = row;
    const selected = this.selKey === fk;
    const parts = (f.rel_path || f.depot_path).split("/");
    const name = parts.pop();
    const dir = parts.length ? parts.join("/") + "/" : "";
    const binary = PX.isBinary(f.file_type);
    const outdated = isOutdated(f);
    const unresolved = Boolean(f.unresolved);
    const hasLock = Boolean(f.exclusive || f.our_lock || f.other_lock);
    const overlapCount = f.overlaps?.length ?? 0;
    const added = f.added ?? 0;
    const deleted = f.deleted ?? 0;
    const hasStats = added + deleted > 0;
    const inRecentTurn = this.isLatestRecentSnapshot() && this.isRecentFile(row.ws.workspace_id, f.rel_path, f.depot_path);
    const lastTurnNum = this.recentData?.turn?.logical_turn ?? null;
    const recentTip = lastTurnNum != null ? `Changed in Turn #${lastTurnNum}` : "Changed in recent turn";

    const lockTip = f.other_lock
      ? "Locked by another user"
      : f.our_lock
        ? "Locked by you"
        : `Exclusive checkout (+l · ${f.file_type || "file"})`;

    const tip = [
      f.depot_path,
      `${f.action} · ${f.file_type || "?"} · have #${f.have_rev ?? "–"} · head #${f.head_rev ?? "–"}`,
      ...(inRecentTurn ? [recentTip] : []),
      ...(outdated ? [`Out of date: have #${f.have_rev}, head #${f.head_rev}`] : []),
      ...(unresolved ? ["Needs resolve"] : []),
      ...(f.exclusive ? ["Exclusive checkout (+l)"] : []),
      ...(f.our_lock ? ["Locked by you"] : []),
      ...(f.other_lock ? ["Locked by another user"] : []),
      ...(overlapCount > 0 ? [`Overlap with: ${f.overlaps.join(", ")}`] : []),
    ].join("\n");

    const mark = (name, color, markTip) => div().flex_none().tooltip(markTip).child(svg(PX.icon(name)).size(12).text_color(color));

    return h_flex().w_full().overflow_hidden().h(FILE_ROW).flex_none().pr(8).items_center().rounded(5).cursor_pointer()
      .when(selected, (e) => e.bg(t.selected))
      .hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(div().w(3).h_full().flex_none().when(selected, (e) => e.bg(t.ansi4)))
      .child(div().w(10).flex_none())
      .child(div().w(1).h_full().flex_none().bg(t.border))
      .child(div().w(11).flex_none())
      .child(div().w(1).h_full().flex_none().bg(t.border))
      .child(div().w(6).flex_none())
      .child(h_flex().flex_1().min_w(0).gap(5).items_center()
        .child(PX.actionBadge(f.action, t))
        .child(h_flex().flex_1().min_w(0).overflow_hidden().items_center()
          .when(Boolean(dir), (e) => e.child(
            div().min_w(0).flex_shrink(1).truncate().text_ellipsis_start().text_size(11.5).text_color(t.dim).child(dir)
          ))
          .child(div().min_w(0)
            .when(Boolean(dir), (e) => e.flex_shrink(0).max_w(180))
            .when(!dir, (e) => e.flex_1())
            .truncate().text_size(11.5).text_color(String(f.action || "").includes("delete") ? t.muted : t.foreground).child(name)))
        .when(inRecentTurn, (e) => e.child(
          h_flex().flex_none().h(15).px(4).gap(2).items_center().rounded(4)
            .bg(t.ansi4 + "20").text_size(9).font_semibold().text_color(t.ansi4)
            .tooltip(recentTip)
            .child(svg(PX.icon("clock")).size(9.5).flex_none())
            .child(lastTurnNum != null ? `T#${lastTurnNum}` : "Δ")
        ))
        .when(outdated, (e) => e.child(mark("outdated", t.ansi3, `Out of date: have #${f.have_rev}, head #${f.head_rev}`)))
        .when(unresolved, (e) => e.child(mark("alert", t.ansi1, "Needs resolve")))
        .when(hasLock, (e) => e.child(mark("lock", f.other_lock ? t.ansi1 : t.ansi3, lockTip)))
        .when(overlapCount > 0, (e) => e.child(
          h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi1)
            .tooltip(`Overlap with: ${f.overlaps.join(", ")}`)
            .child(svg(PX.icon("users")).size(12))
            .child(String(overlapCount))
        ))
        .when(binary, (e) => e.child(div().flex_none().text_size(10).text_color(t.dim).child("bin")))
        .children(PX.statChips(added, deleted, t, c))
        .when(hasStats, (e) => e.child(PX.diffStatBar(added, deleted, t, c))));
  }

  recentGroupRow(row, t, c) {
    const isUnopened = Boolean(row.isUnopened || row.cl === "unopened");
    const clTitle = isUnopened
      ? "Unopened (local)"
      : row.cl === "default"
        ? "default CL"
        : `CL #${row.cl}`;
    const descFirst = row.description ? String(row.description).split(/\r?\n/)[0].trim() : "";
    const focusedCl = this.recentClFilter === row.cl;
    const tip = [
      `${clTitle}${row.workspaceName ? ` · ${row.workspaceName}` : ""}`,
      ...(descFirst ? [descFirst] : []),
      `${row.fileCount} file${row.fileCount === 1 ? "" : "s"}${(row.added + row.deleted) > 0 ? ` (+${row.added}/-${row.deleted})` : ""}`,
      focusedCl ? "Click to clear CL filter" : `Click to filter turns to ${clTitle}`,
    ].join("\n");

    return h_flex().w_full().overflow_hidden().h(RECENT_GROUP_ROW).flex_none().px(8).gap(5).items_center().rounded(4).cursor_pointer()
      .bg(focusedCl ? t.selected : t.raised)
      .border_b(1).border_color(t.border)
      .hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(div().flex_none().text_size(10).font_semibold()
        .text_color(isUnopened ? t.ansi3 : (focusedCl ? t.ansi4 : t.foreground))
        .child(clTitle))
      .when(this.recentHasMultiWs && Boolean(row.workspaceName), (e) => e.child(
        div().flex_none().px(4).py(0.5).rounded(4).bg(t.background).border_1().border_color(t.border)
          .text_size(9).text_color(t.muted).child(row.workspaceName)
      ))
      .when(Boolean(descFirst), (e) => e.child(
        div().flex_1().min_w(0).truncate().text_size(10).text_color(t.dim).child(descFirst)
      ))
      .when(!descFirst, (e) => e.child(div().flex_1().min_w(0)))
      .when(focusedCl, (e) => e.child(
        div().flex_none().px(4).py(0.5).rounded(4).bg(t.ansi4 + "20").text_size(9).font_semibold().text_color(t.ansi4).child("Filtered")
      ))
      .child(div().flex_none().text_size(9.5).text_color(t.muted).child(`${row.fileCount}f`))
      .children(PX.statChips(row.added ?? 0, row.deleted ?? 0, t, c));
  }

  recentFileRow(row, t, c) {
    const { f, rf, fk, ws, cl } = row;
    const selected = this.selKey === fk;
    const rawPath = String(f.rel_path || f.depot_path || "");
    const parts = rawPath.split("/");
    const name = parts.pop() || rawPath;
    const dir = parts.length ? parts.join("/") + "/" : "";
    const unopened = !rf.is_opened;
    const binary = Boolean(rf.is_binary || PX.isBinary(f.file_type));
    const outdated = !unopened && isOutdated(f);
    const unresolved = Boolean(f.unresolved);
    const hasLock = Boolean(f.exclusive || f.our_lock || f.other_lock);
    const overlapCount = f.overlaps?.length ?? 0;
    const isFallback = rf.baseline_source === "p4_have";
    const reviewed = this.isFileReviewed(row);
    const added = rf.added ?? 0;
    const deleted = rf.deleted ?? 0;
    const hasStats = !binary && added + deleted > 0;
    const modTime = Recent.formatRelativeTime(rf.modified_at_ms);

    const clChange = unopened ? "" : (cl?.change || rf.cl || "default");
    const clPillLabel = unopened ? "unopened" : (clChange === "default" ? "default" : `CL #${clChange}`);
    const lockTip = f.other_lock
      ? "Locked by another user"
      : f.our_lock
        ? "Locked by you"
        : `Exclusive checkout (+l · ${f.file_type || "file"})`;

    const tip = [
      f.depot_path || f.rel_path,
      `${f.action} · ${unopened ? "unopened (local)" : (clChange === "default" ? "default CL" : `CL #${clChange}`)}${rf.baseline_source ? ` · basis: ${rf.baseline_source}` : ""}`,
      `${ws.name}${ws.p4client ? ` (${ws.p4client})` : ""}`,
      ...(modTime ? [`Modified ${modTime}`] : []),
      ...(reviewed ? ["Marked reviewed (press v to toggle)"] : []),
      ...(isFallback ? ["No local turn snapshot — fell back to P4 have"] : []),
      ...(outdated ? [`Out of date: have #${f.have_rev}, head #${f.head_rev}`] : []),
      ...(unresolved ? ["Needs resolve"] : []),
      ...(hasLock ? [lockTip] : []),
      ...(overlapCount > 0 ? [`Overlap with: ${f.overlaps.join(", ")}`] : []),
    ].join("\n");

    const mark = (iconName, color, markTip) =>
      div().flex_none().tooltip(markTip).child(svg(PX.icon(iconName)).size(11.5).text_color(color));

    return h_flex().w_full().overflow_hidden().h(RECENT_FILE_ROW).flex_none().pr(8).items_center().rounded(5).cursor_pointer()
      .when(selected, (e) => e.bg(t.selected))
      .hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(div().w(3).h_full().flex_none().when(selected, (e) => e.bg(t.ansi4)))
      .child(h_flex().flex_1().min_w(0).pl(7).gap(5).items_center()
        .child(PX.actionBadge(f.action, t))
        .when(reviewed, (e) => e.child(
          div().flex_none().tooltip("Reviewed (v to unmark)").child(svg(PX.icon("check")).size(11).text_color(t.ansi2))
        ))
        .child(h_flex().flex_1().min_w(0).overflow_hidden().items_center()
          .when(Boolean(dir), (e) => e.child(
            div().min_w(0).flex_shrink(1).truncate().text_ellipsis_start().text_size(11.5).text_color(t.dim).child(dir)
          ))
          .child(div().min_w(0)
            .when(Boolean(dir), (e) => e.flex_shrink(0).max_w(180))
            .when(!dir, (e) => e.flex_1())
            .truncate().text_size(11.5).text_color(String(f.action || "").includes("delete") ? t.muted : t.foreground).child(name)))
        .when(this.recentHasMultiWs && Boolean(ws.name), (e) => e.child(
          div().flex_none().px(4).py(0.5).rounded(4).bg(t.raised).border_1().border_color(t.border)
            .text_size(9.5).text_color(t.muted).child(ws.name)
        ))
        .when(!this.recentIsGrouped, (e) => e.child(
          div().flex_none().px(4).py(0.5).rounded(4).text_size(9.5)
            .when(unopened, (p) => p.bg(t.ansi3 + "22").font_semibold().text_color(t.ansi3))
            .when(!unopened && clChange === "default", (p) => p.bg(t.raised).text_color(t.dim))
            .when(!unopened && clChange !== "default", (p) => p.bg(t.ansi4 + "1c").text_color(t.ansi4))
            .child(clPillLabel)
        ))
        .when(outdated, (e) => e.child(mark("outdated", t.ansi3, `Out of date: have #${f.have_rev}, head #${f.head_rev}`)))
        .when(unresolved, (e) => e.child(mark("alert", t.ansi1, "Needs resolve")))
        .when(hasLock, (e) => e.child(mark("lock", f.other_lock ? t.ansi1 : t.ansi3, lockTip)))
        .when(overlapCount > 0, (e) => e.child(
          h_flex().flex_none().gap(2).items_center().text_size(10).font_semibold().text_color(t.ansi1)
            .tooltip(`Overlap with: ${f.overlaps.join(", ")}`)
            .child(svg(PX.icon("users")).size(11.5))
            .child(String(overlapCount))
        ))
        .when(isFallback, (e) => e.child(
          h_flex().flex_none().h(15).px(4).gap(2).items_center().rounded(4)
            .bg(t.ansi3 + "22").text_size(9).font_semibold().text_color(t.ansi3)
            .tooltip("No local turn snapshot — fell back to P4 have")
            .child(svg(PX.icon("clock")).size(9.5).flex_none())
            .child("P4~")
        ))
        .when(Boolean(modTime), (e) => e.child(
          div().flex_none().text_size(9.5).text_color(t.dim).child(modTime)
        ))
        .when(binary, (e) => e.child(div().flex_none().text_size(10).text_color(t.dim).child("bin")))
        .when(!binary, (e) => e
          .children(PX.statChips(added, deleted, t, c))
          .when(hasStats, (s) => s.child(PX.diffStatBar(added, deleted, t, c)))));
  }

  renderModeStrip(t) {
    const modes = Recent.RECENT_MODES;
    const agent = this.activeAgent;
    const activeSpace = spaces().find((s) => s.active) ?? null;
    const hostAgents = Recent.listHostAgents({
      activeSpace,
      terminals: liveTerminals(),
      workspaces: this.tree?.workspaces ?? [],
      pathUnder: PX.pathUnder,
    });
    const agentIdx = agent ? hostAgents.findIndex((a) => a.full === agent.full) : -1;

    const isLatestRecentSnapshot = this.isLatestRecentSnapshot();
    const availTurns = Array.isArray(this.recentData?.available_turns) ? this.recentData.available_turns : [];
    const lastTurnFileCount = isLatestRecentSnapshot
      ? (this.recentData?.turn?.file_count ?? this.recentData?.files?.length ?? 0)
      : (this.recentMode === "last-turn" && availTurns.length > 0
          ? (availTurns[0]?.file_count ?? 0)
          : 0);
    const agentWorking = agent?.status === "working";

    const agentStatusIcon = agent
      ? (agent.status === "working"
        ? svg(PX.icon("spinner")).size(10).spin(900).flex_none().text_color(t.ansi4)
        : agent.status === "blocked"
          ? svg(PX.icon("lock")).size(10).flex_none().text_color(t.ansi3)
          : agent.status === "error"
            ? svg(PX.icon("alert")).size(10).flex_none().text_color(t.ansi1)
            : svg(PX.icon("check")).size(10).flex_none().text_color(t.ansi2))
      : null;
    const agentShort = agent ? String(agent.agent || agent.name || "agent").split(/[\s/\\]/)[0] : "";
    const multiSuffix = hostAgents.length > 1 && agentIdx >= 0 ? ` (${agentIdx + 1}/${hostAgents.length})` : "";
    const chipLabel = agent ? `${agentShort} · ${agent.localId}${multiSuffix}` : "";
    const agentTip = agent
      ? [
          `${agent.agent || agent.name || "agent"} (${agent.full})`,
          `status: ${agent.status || "idle"}${agent.turn ? ` · turn #${agent.turn}` : ""}`,
          ...(agent.workspaceName ? [`workspace: ${agent.workspaceName}`] : []),
          ...(agent.cwd ? [`cwd: ${agent.cwd}`] : []),
          ...(this.pinnedAgentAddr ? ["Pinned (click to unpin or switch agent)"] : []),
          ...(this.checkpointError ? [`Checkpoint warning: ${this.checkpointError}`] : []),
          "Click to choose agent or restore auto-latch",
        ].join("\n")
      : "";

    const modeTip = (mode) => {
      if (mode === "all") return "Show all workspaces and changelists (t)";
      if (mode === "last-turn") return "Browse recent turns and multi-turn ranges (t)";
      if (mode === "marker") return "Show cumulative diff since your active tracking marker (m)";
      return `Show files changed in the last ${mode}`;
    };

    const marker = this.activeTrackingMarker();
    const hasMarker = Boolean(marker);
    const markerFileCount = this.recentMode === "marker" && this.recentData?.effective_window === "marker"
      ? (this.recentData?.files?.length ?? 0)
      : 0;

    return h_flex().id("px-mode-strip").h(28).flex_none().px(8).gap(6).items_center().border_b(1).border_color(t.border).bg(t.raised)
      .child(
        h_flex().id("px-mode-scroll").flex_1().min_w(0).h_full().gap(3).items_center().overflow_x_scrollbar()
          .children(modes.map((mode) => {
            if (mode === "marker" && !hasMarker && this.recentMode !== "marker") {
              return h_flex().id("px-track-start").h(20).px(6).gap(4).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
                .border_1().border_color(t.border).bg(t.background)
                .text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground))
                .tooltip("Start tracking cumulative diff from right now (m)")
                .on_click((_e, cx) => this.startTrackingMarker(cx))
                .child(this.trackBusy
                  ? svg(PX.icon("spinner")).size(9.5).spin(900).flex_none().text_color(t.ansi2)
                  : svg(PX.icon("clock")).size(9.5).flex_none().text_color(t.ansi2))
                .child("Track");
            }
            const on = this.recentMode === mode;
            const isLastTurn = mode === "last-turn";
            const isMarker = mode === "marker";
            return h_flex().id(`px-mode-${mode}`).h(20).px(6).gap(4).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
              .when(on, (e) => e.bg(t.selected).font_semibold().text_color(t.foreground))
              .when(!on && isMarker, (e) => e.border_1().border_color(t.ansi2 + "66").bg(t.ansi2 + "18").font_semibold().text_color(t.ansi2).hover((s) => s.bg(t.ansi2 + "2a")))
              .when(!on && !isMarker, (e) => e.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
              .tooltip(isMarker && marker
                ? `Tracking ${Recent.formatMarkerSummary(marker)}\nClick to inspect tracked diff (m) · Shift+M to clear`
                : modeTip(mode))
              .on_click((_e, cx) => this.setRecentMode(mode, cx))
              .when(isMarker, (e) => e.child(
                this.trackBusy
                  ? svg(PX.icon("spinner")).size(9.5).spin(900).flex_none().text_color(t.ansi2)
                  : svg(PX.icon("check")).size(9.5).flex_none().text_color(t.ansi2)
              ))
              .when(isLastTurn && agentWorking, (e) => e.child(
                svg(PX.icon("spinner")).size(10).spin(900).flex_none().text_color(t.ansi4)
              ))
              .child(recentModeLabel(mode))
              .when(isLastTurn && lastTurnFileCount > 0, (e) => e.child(
                div().px(3.5).rounded(4)
                  .bg((on ? t.ansi4 : t.muted) + "24")
                  .text_size(9).font_semibold()
                  .text_color(on ? t.ansi4 : t.muted)
                  .child(String(lastTurnFileCount))
              ))
              .when(isMarker && markerFileCount > 0, (e) => e.child(
                div().px(3.5).rounded(4)
                  .bg(t.ansi2 + "28")
                  .text_size(9).font_semibold()
                  .text_color(t.ansi2)
                  .child(String(markerFileCount))
              ));
          }))
      )
      .when(Boolean(agent), (e) => e.child(
        h_flex().id("px-agent-chip").h(20).px(6).gap(4).flex_none().max_w(152).items_center().rounded(5).cursor_pointer()
          .border_1().border_color(this.checkpointError ? t.ansi3 + "88" : (this.pinnedAgentAddr ? t.ansi4 + "88" : t.border))
          .bg(t.background)
          .hover((s) => s.bg(t.hover))
          .tooltip(agentTip)
          .on_click(() => this.openAgentPicker(hostAgents))
          .child(agentStatusIcon)
          .when(Boolean(this.checkpointError), (el) => el.child(
            svg(PX.icon("alert")).size(10).flex_none().text_color(t.ansi3)
          ))
          .child(div().min_w(0).truncate().text_size(10).text_color(t.foreground).child(chipLabel))
          .child(svg(PX.icon("chevron-down")).size(9.5).flex_none().text_color(t.dim))
      ))
      .when(!agent && Boolean(this.checkpointError), (e) => e.child(
        h_flex().id("px-checkpoint-warn").h(20).px(6).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
          .border_1().border_color(t.ansi3 + "88").bg(t.ansi3 + "1a")
          .hover((s) => s.bg(t.ansi3 + "2c"))
          .tooltip(`Checkpoint warning: ${this.checkpointError}\nClick to dismiss`)
          .on_click((_e, cx) => {
            this.checkpointError = null;
            cx.notify();
          })
          .child(svg(PX.icon("alert")).size(10).flex_none().text_color(t.ansi3))
          .child(div().text_size(10).font_semibold().text_color(t.ansi3).child("Checkpoint err"))
          .child(svg(PX.icon("x")).size(9.5).flex_none().text_color(t.ansi3))
      ))
      .when(!agent && this.recentMode !== "all", (e) => e.child(
        h_flex().id("px-no-agent-chip").h(20).px(6).gap(4).flex_none().items_center().rounded(5)
          .border_1().border_color(t.border).bg(t.background)
          .tooltip("No active agent detected on this host.\nStart a Herdr agent terminal (OSC 7501 / hc) in a registered workspace to latch automatically.")
          .child(svg(PX.icon("clock")).size(10).flex_none().text_color(t.dim))
          .child(div().text_size(10).text_color(t.dim).child("No active agent"))
      ));
  }

  renderRecentScopeStrip(t, workspaces, clFacets) {
    const showWsPills = workspaces.length > 1 || Boolean(this.recentWsScope);
    const showClPills = clFacets.length > 0 || Boolean(this.recentClFilter);
    const hasExplicit = this.hasExplicitRecentScope();

    const wsList = workspaces.slice();
    if (
      this.recentWsScope &&
      this.recentWsScope !== "__all__" &&
      !wsList.some((w) => w.workspace_id === this.recentWsScope)
    ) {
      wsList.push({
        workspace_id: this.recentWsScope,
        name: this.recentData?.workspace_name || this.recentWsScope,
        p4client: "",
      });
    }

    const wsPill = (ws) => {
      const on = this.recentWsScope === ws.workspace_id;
      const isCurrent = Boolean(this.activeWsId) && this.activeWsId === ws.workspace_id;
      const tip = `Scope recent turns to ${ws.name}${ws.p4client ? ` (${ws.p4client})` : ""}${isCurrent ? " · active Herdr workspace" : ""}`;
      return h_flex().id(`px-recent-ws-${ws.workspace_id}`).h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
        .border_1().border_color(isCurrent ? t.ansi4 + "88" : (on ? t.selected : t.raised))
        .when(on, (e) => e.bg(t.selected).font_semibold().text_color(t.foreground))
        .when(!on, (e) => e.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .tooltip(tip)
        .on_click((_e, cx) => this.setRecentWsScope(on ? null : ws.workspace_id, cx))
        .child(ws.name);
    };

    const clPill = (facet) => {
      const on = this.recentClFilter === facet.cl;
      const isUnopened = Boolean(facet.is_unopened || facet.cl === "unopened");
      const isReview = facet.kind === "review";
      const label = isUnopened ? "Unopened" : facet.cl === "default" ? "default" : `CL #${facet.cl}`;
      const badgeParts = [];
      if (facet.turn_count > 0) badgeParts.push(`${facet.turn_count}t`);
      if (facet.file_count > 0) badgeParts.push(`${facet.file_count}f`);
      const countText = badgeParts.length > 0 ? badgeParts.join("·") : "0";
      const firstDesc = facet.description ? facet.description.split(/\r?\n/)[0].trim() : "";
      const tip = [
        `${label}${isReview ? " (Review)" : ""}`,
        ...(firstDesc ? [firstDesc] : []),
        `${facet.turn_count} turn${facet.turn_count === 1 ? "" : "s"} · ${facet.file_count} file${facet.file_count === 1 ? "" : "s"}`,
        on ? "Click to clear CL filter" : `Click to filter turns to ${label} (L)`,
      ].join("\n");

      return h_flex().id(`px-recent-cl-${facet.cl}`).h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
        .border_1().border_color(on ? (isReview ? t.ansi5 + "88" : t.ansi4 + "88") : t.raised)
        .when(on, (e) => e.bg(t.selected).font_semibold().text_color(isReview ? t.ansi5 : (isUnopened ? t.ansi3 : t.foreground)))
        .when(!on, (e) => e.text_color(isReview ? t.ansi5 : (isUnopened ? t.ansi3 : t.muted)).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .tooltip(tip)
        .on_click((_e, cx) => this.toggleRecentClFilter(facet.cl, cx))
        .child(label)
        .when(isReview, (e) => e.child(
          div().px(3).rounded(3).bg(t.ansi5 + "22").text_size(8.5).font_semibold().text_color(t.ansi5).child("Review")
        ))
        .child(div().text_size(9).text_color(on ? t.muted : t.dim).child(countText));
    };

    return h_flex().id("px-recent-scope-strip").h(28).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
      .child(
        h_flex().id("px-recent-scope-scroll").flex_1().min_w(0).h_full().gap(3).items_center().overflow_x_scrollbar()
          .when(showWsPills, (el) => el
            .child(
              h_flex().id("px-recent-ws-auto").h(20).px(6).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
                .when(this.recentWsScope === null, (p) => p.bg(t.selected).font_semibold().text_color(t.foreground))
                .when(this.recentWsScope !== null, (p) => p.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
                .tooltip("Follow active agent / Herdr workspace automatically (W)")
                .on_click((_e, cx) => this.setRecentWsScope(null, cx))
                .child("Auto")
            )
            .child(
              h_flex().id("px-recent-ws-all").h(20).px(6).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
                .when(this.recentWsScope === "__all__", (p) => p.bg(t.selected).font_semibold().text_color(t.foreground))
                .when(this.recentWsScope !== "__all__", (p) => p.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
                .tooltip("Show turns across all workspaces (W)")
                .on_click((_e, cx) => this.setRecentWsScope("__all__", cx))
                .child("All WS")
            )
            .children(wsList.map(wsPill))
          )
          .when(showWsPills && showClPills, (el) => el.child(div().w(1).h(14).mx(2).flex_none().bg(t.border)))
          .when(showClPills, (el) => el
            .child(
              h_flex().id("px-recent-cl-all").h(20).px(6).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
                .when(this.recentClFilter === null, (p) => p.bg(t.selected).font_semibold().text_color(t.foreground))
                .when(this.recentClFilter !== null, (p) => p.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
                .tooltip("Show turns for all changelists (L)")
                .on_click((_e, cx) => this.setRecentClFilter(null, cx))
                .child("All CLs")
            )
            .children(clFacets.map(clPill))
          )
      )
      .when(hasExplicit, (el) => el.child(
        h_flex().id("px-recent-scope-reset").h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
          .text_color(t.ansi4).hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Reset recent workspace & CL scope (Esc)")
          .on_click((_e, cx) => this.resetRecentScope(cx))
          .child(svg(PX.icon("x")).size(10).flex_none())
          .child("Reset")
      ));
  }

  renderTurnBar(t, c) {
    const data = this.recentData;
    const files = Array.isArray(data?.files) ? data.files : [];
    const fileCount = files.length;
    const totalAdded = files.reduce((s, f) => s + (f.added ?? 0), 0);
    const totalDeleted = files.reduce((s, f) => s + (f.deleted ?? 0), 0);
    const { reviewedCount } = this.reviewedProgress();
    const allReviewed = fileCount > 0 && reviewedCount === fileCount;

    if (this.recentMode === "marker") {
      const marker = this.activeTrackingMarker();
      const summary = marker ? Recent.formatMarkerSummary(marker) : "No active tracking marker";
      const navBar = h_flex().id("px-track-bar").h(26).flex_none().px(8).gap(5).items_center().border_b(1).border_color(t.border).bg(t.raised)
        .child(h_flex().flex_1().min_w(0).gap(5).items_center()
          .child(svg(PX.icon(marker ? "check" : "clock")).size(10.5).flex_none().text_color(marker ? t.ansi2 : t.dim))
          .child(div().min_w(0).truncate().text_size(10.5)
            .when(Boolean(marker), (e) => e.font_semibold().text_color(t.foreground))
            .when(!marker, (e) => e.text_color(t.muted))
            .tooltip(marker
              ? `Tracking ${summary} (${marker.baseline_file_count ?? 0} baseline files)`
              : "Click Start to place a tracking marker")
            .child(marker ? `Tracking ${summary}` : "Tracking inactive")))
        .when(Boolean(marker), (e) => e
          .child(h_flex().id("px-track-reset").h(18).px(6).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
            .border_1().border_color(t.border).bg(t.background)
            .text_size(9.5).text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground))
            .tooltip("Restart tracking baseline from right now")
            .on_click((_e, cx) => this.startTrackingMarker(cx))
            .child("Reset"))
          .child(h_flex().id("px-track-clear").h(18).px(6).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
            .border_1().border_color(t.ansi1 + "55").bg(t.ansi1 + "18")
            .text_size(9.5).font_semibold().text_color(t.ansi1).hover((s) => s.bg(t.ansi1 + "2c"))
            .tooltip("Stop tracking and clear baseline marker (M)")
            .on_click((_e, cx) => this.clearTrackingMarker(cx))
            .child("Clear")))
        .when(!marker, (e) => e.child(
          h_flex().id("px-track-bar-start").h(18).px(6).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
            .border_1().border_color(t.ansi2 + "66").bg(t.ansi2 + "1c")
            .text_size(9.5).font_semibold().text_color(t.ansi2).hover((s) => s.bg(t.ansi2 + "2e"))
            .tooltip("Start tracking cumulative diff from right now (m)")
            .on_click((_e, cx) => this.startTrackingMarker(cx))
            .child("Start")
        ))
        .when(this.trackBusy || this.recentBusy, (e) => e.child(
          div().id("px-turn-loading").flex_none().flex().items_center()
            .tooltip("Updating tracked diff…")
            .child(svg(PX.icon("spinner")).size(11).spin(900).flex_none().text_color(t.ansi2))
        ));

      const metaBar = fileCount > 0
        ? h_flex().id("px-turn-meta-bar").h(24).flex_none().px(8).gap(4).items_center()
            .border_b(1).border_color(t.border).bg(t.background)
            .child(
              h_flex().id("px-turn-meta-scroll").flex_1().min_w(0).h_full().gap(5).items_center().overflow_x_scrollbar()
                .child(h_flex().flex_none().gap(4).items_center()
                  .child(div().flex_none().text_size(10).text_color(t.muted).child(`${fileCount}f`))
                  .children(PX.statChips(totalAdded, totalDeleted, t, c)))
                .when(reviewedCount > 0, (e) => e.child(
                  h_flex().id("px-reviewed-progress").h(18).px(5).gap(3).flex_none().items_center().rounded(4)
                    .border_1()
                    .when(allReviewed, (p) => p.bg(t.ansi2 + "22").border_color(t.ansi2 + "66").text_color(t.ansi2).font_semibold())
                    .when(!allReviewed, (p) => p.bg(t.raised).border_color(t.border).text_color(t.muted))
                    .text_size(9.5)
                    .tooltip(allReviewed ? "All files in this view marked reviewed" : `${reviewedCount} of ${fileCount} files reviewed (press v to toggle)`)
                    .child(svg(PX.icon("check")).size(10).flex_none())
                    .child(`${reviewedCount}/${fileCount}`)
                ))
            )
            .child(
              h_flex().id("px-recent-sort").h(18).px(5).flex_none().items_center().rounded(4).cursor_pointer()
                .border_1().border_color(t.border).bg(t.raised)
                .text_size(9.5).text_color(t.muted)
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .tooltip("Sort files: Alerts/Recent → CL / Path → Largest Δ (o)")
                .on_click((_e, cx) => this.cycleRecentSort(cx))
                .child(recentSortLabel(this.recentSort))
            )
        : null;
      return { navBar, metaBar, metaHeight: metaBar ? 24 : 0 };
    }

    const state = Recent.resolveTurnBarState({
      recentMode: this.recentMode,
      recentBusy: this.recentBusy,
      recentTurnId: this.recentTurnId,
      turnRangeFromId: this.turnRangeFromId,
      turnRangeToId: this.turnRangeToId,
      recentData: data,
    });
    const {
      availTurns, activeRange, turn, isSwitchingTurn, isRange, pos,
      isHistorical, showSteppers, hasOlder, hasNewer,
    } = state;
    const displayFileCount = isSwitchingTurn
      ? (!isRange && turn?.file_count != null ? turn.file_count : null)
      : fileCount;
    const displayAdded = isSwitchingTurn ? 0 : totalAdded;
    const displayDeleted = isSwitchingTurn ? 0 : totalDeleted;

    let labelEl;
    if (isRange) {
      const rangeLabel = Recent.formatTurnRangeLabel(activeRange.from_turn, activeRange.to_turn);
      const countText = activeRange.turn_count != null && activeRange.turn_count > 1 ? ` · ${activeRange.turn_count}t` : "";
      const tip = `${rangeLabel}${activeRange.turn_count ? ` (${activeRange.turn_count} turns)` : ""}\n${activeRange.is_to_latest ? "Cumulative diff through working copy" : "Frozen historical range"}\nClick to ${this.turnListOpen ? "hide" : "browse"} turn timeline (T)`;
      labelEl = h_flex().id("px-turn-picker-trigger").flex_1().min_w(110).h(20).px(6).gap(4).items_center().rounded(5).cursor_pointer()
        .border_1().border_color(this.turnListOpen ? t.ansi4 : t.ansi4 + "66")
        .bg(this.turnListOpen ? t.selected : t.background)
        .hover((s) => s.bg(t.hover))
        .tooltip(tip)
        .on_click((_e, cx) => this.toggleTurnTimeline(cx))
        .child(svg(PX.icon("clock")).size(10).flex_none().text_color(t.ansi4))
        .child(div().flex_1().min_w(0).truncate().text_size(10.5).font_semibold().text_color(t.ansi4)
          .child(`${rangeLabel}${countText}`))
        .child(svg(PX.icon(this.turnListOpen ? "chevron-up" : "chevron-down")).size(10).flex_none().text_color(t.ansi4));
    } else if (turn) {
      const relTime = Recent.formatRelativeTime(turn.ended_at_ms ?? turn.started_at_ms);
      const posPart = availTurns.length > 1 && pos.positionLabel ? ` · ${pos.positionLabel}` : "";
      const agentMeta = [turn.agent_name, turn.terminal_id].filter(Boolean).join(" · ");
      const agentPart = agentMeta ? ` (${agentMeta})` : "";
      let inner;
      let tip;
      if (turn.status === "working") {
        tip = `Turn #${turn.logical_turn}${posPart} is currently running${agentPart}${availTurns.length > 0 ? `\nClick to ${this.turnListOpen ? "hide" : "browse"} turn timeline (T)` : ""}`;
        inner = h_flex().flex_1().min_w(0).gap(4).items_center()
          .child(svg(PX.icon("spinner")).size(10).spin(900).flex_none().text_color(t.ansi4))
          .child(div().min_w(0).truncate().text_size(10.5).font_semibold().text_color(t.ansi4)
            .child(`Turn #${turn.logical_turn}${posPart} · Live`));
      } else if (turn.status === "blocked") {
        tip = `Turn #${turn.logical_turn}${posPart} awaiting approval${agentPart}${availTurns.length > 0 ? `\nClick to ${this.turnListOpen ? "hide" : "browse"} turn timeline (T)` : ""}`;
        inner = h_flex().flex_1().min_w(0).gap(4).items_center()
          .child(svg(PX.icon("lock")).size(10).flex_none().text_color(t.ansi3))
          .child(div().min_w(0).truncate().text_size(10.5).font_semibold().text_color(t.ansi3)
            .child(`Turn #${turn.logical_turn}${posPart} · Blocked`));
      } else {
        const text = `Turn #${turn.logical_turn}${posPart}${relTime ? ` · ${relTime}` : ""}`;
        tip = `${text}${agentPart}${availTurns.length > 0 ? `\nClick to ${this.turnListOpen ? "hide" : "browse"} turn timeline (T)` : ""}`;
        inner = div().flex_1().min_w(0).truncate().text_size(10.5).text_color(t.foreground).child(text);
      }

      labelEl = availTurns.length > 0
        ? h_flex().id("px-turn-picker-trigger").flex_1().min_w(110).h(20).px(6).gap(4).items_center().rounded(5).cursor_pointer()
            .border_1().border_color(this.turnListOpen ? t.ansi4 : t.border)
            .bg(this.turnListOpen ? t.selected : t.background)
            .hover((s) => s.bg(t.hover))
            .tooltip(tip)
            .on_click((_e, cx) => this.toggleTurnTimeline(cx))
            .child(inner)
            .child(svg(PX.icon(this.turnListOpen ? "chevron-up" : "chevron-down")).size(10).flex_none().text_color(this.turnListOpen ? t.ansi4 : t.dim))
        : h_flex().flex_1().min_w(0).items_center().tooltip(tip).child(inner);
    } else {
      const effWin = data?.effective_window || this.recentMode;
      const winLabel = Recent.formatBasisLabel(effWin);
      const fallbackNote = data?.fallback_note || "";
      labelEl = h_flex().flex_1().min_w(0).gap(4).items_center()
        .child(svg(PX.icon("clock")).size(11).flex_none().text_color(t.dim))
        .child(div().min_w(0).truncate().text_size(10.5).text_color(t.muted)
          .tooltip(fallbackNote || winLabel)
          .child(fallbackNote ? `${winLabel} · ${fallbackNote}` : winLabel));
    }

    const navBar = h_flex().id("px-turn-bar").h(26).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
      .when(showSteppers, (e) => e
        .child(div().id("px-turn-older").size(18).flex_none().flex().items_center().justify_center().rounded(4)
          .border_1()
          .when(hasOlder, (b) => b.cursor_pointer().border_color(t.border).bg(t.background).text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .on_click((_e, cx) => this.stepTurn(-1, cx)))
          .when(!hasOlder, (b) => b.border_color(t.border + "55").text_color(t.dim).opacity(0.45))
          .tooltip(hasOlder ? "Older turn (,)" : "At oldest recorded turn")
          .child(svg(PX.icon("chevron-left")).size(11.5)))
        .child(div().id("px-turn-newer").size(18).flex_none().flex().items_center().justify_center().rounded(4)
          .border_1()
          .when(hasNewer, (b) => b.cursor_pointer().border_color(t.border).bg(t.background).text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .on_click((_e, cx) => this.stepTurn(1, cx)))
          .when(!hasNewer, (b) => b.border_color(t.border + "55").text_color(t.dim).opacity(0.45))
          .tooltip(hasNewer ? "Newer turn (.)" : "At latest turn")
          .child(svg(PX.icon("chevron-right")).size(11.5))))
      .child(labelEl)
      .when(isRange, (e) => e
        .child(h_flex().id("px-turn-range-badge").h(18).px(5).gap(3).flex_none().items_center().rounded(4)
          .bg((activeRange.is_to_latest ? t.ansi4 : t.ansi5) + "20")
          .text_size(9.5).font_semibold().text_color(activeRange.is_to_latest ? t.ansi4 : t.ansi5)
          .tooltip(activeRange.is_to_latest
            ? "Cumulative multi-turn range through working copy — press 0 or click Latest to exit"
            : "Frozen historical multi-turn range — press 0 or click Latest to exit")
          .child(activeRange.is_to_latest ? "To latest" : "Frozen"))
        .child(h_flex().id("px-turn-latest").h(18).px(5).flex_none().items_center().rounded(4).cursor_pointer()
          .bg(t.ansi4 + "22").border_1().border_color(t.ansi4 + "66")
          .text_size(9.5).font_semibold().text_color(t.ansi4)
          .hover((s) => s.bg(t.ansi4 + "33"))
          .tooltip("Return to latest single turn (0)")
          .on_click((_e, cx) => this.jumpToLatestTurn(cx))
          .child("Latest")))
      .when(!isRange && isHistorical, (e) => e
        .child(h_flex().id("px-turn-historical").h(18).px(5).gap(3).flex_none().items_center().rounded(4)
          .bg(t.ansi5 + "22").text_size(9.5).font_semibold().text_color(t.ansi5)
          .tooltip("Inspecting a historical turn snapshot — press 0 or click Latest to return")
          .child(svg(PX.icon("clock")).size(10).flex_none())
          .child("Historical"))
        .child(h_flex().id("px-turn-latest").h(18).px(5).flex_none().items_center().rounded(4).cursor_pointer()
          .bg(t.ansi4 + "22").border_1().border_color(t.ansi4 + "66")
          .text_size(9.5).font_semibold().text_color(t.ansi4)
          .hover((s) => s.bg(t.ansi4 + "33"))
          .tooltip("Jump back to latest turn (0)")
          .on_click((_e, cx) => this.jumpToLatestTurn(cx))
          .child("Latest")))
      .when(this.recentBusy, (e) => e.child(
        div().id("px-turn-loading").flex_none().flex().items_center()
          .tooltip("Refreshing turn snapshot…")
          .child(svg(PX.icon("spinner")).size(11).spin(900).flex_none().text_color(t.ansi4))
      ));

    const showMetaBar = Boolean(
      (!isRange && turn?.cl_number) ||
      (!isSwitchingTurn && fileCount > 0) ||
      (isSwitchingTurn && displayFileCount != null && displayFileCount > 0)
    );
    const metaBar = showMetaBar
      ? h_flex().id("px-turn-meta-bar").h(24).flex_none().px(8).gap(4).items_center()
          .border_b(1).border_color(t.border).bg(t.background)
          .child(
            h_flex().id("px-turn-meta-scroll").flex_1().min_w(0).h_full().gap(5).items_center().overflow_x_scrollbar()
              .when(!isRange && Boolean(turn?.cl_number), (e) => {
                const clActive = this.recentClFilter === turn.cl_number;
                const clLabel = turn.cl_number === "default" ? "default" : `CL #${turn.cl_number}`;
                return e.child(
                  div().id("px-turn-cl").h(18).px(5).flex_none().flex().items_center().rounded(4).cursor_pointer()
                    .border_1().border_color(clActive ? t.ansi4 : t.ansi4 + "33")
                    .bg(clActive ? t.ansi4 + "2e" : t.ansi4 + "1c")
                    .hover((s) => s.bg(t.ansi4 + "2e"))
                    .text_size(9.5).font_semibold().text_color(t.ansi4)
                    .tooltip(clActive
                      ? `Filtered to ${clLabel} — click to clear CL filter`
                      : `Turn primary changelist: ${clLabel} — click to filter turns to ${clLabel}`)
                    .on_click((_e, cx) => this.toggleRecentClFilter(turn.cl_number, cx))
                    .child(clLabel)
                );
              })
              .child(h_flex().flex_none().gap(4).items_center()
                .child(div().flex_none().text_size(10).text_color(t.muted).child(displayFileCount != null ? `${displayFileCount}f` : "…"))
                .children(PX.statChips(displayAdded, displayDeleted, t, c)))
              .when(!isSwitchingTurn && fileCount > 0 && reviewedCount > 0, (e) => e.child(
                h_flex().id("px-reviewed-progress").h(18).px(5).gap(3).flex_none().items_center().rounded(4)
                  .border_1()
                  .when(allReviewed, (p) => p.bg(t.ansi2 + "22").border_color(t.ansi2 + "66").text_color(t.ansi2).font_semibold())
                  .when(!allReviewed, (p) => p.bg(t.raised).border_color(t.border).text_color(t.muted))
                  .text_size(9.5)
                  .tooltip(allReviewed ? "All files in this view marked reviewed" : `${reviewedCount} of ${fileCount} files reviewed (press v to toggle)`)
                  .child(svg(PX.icon("check")).size(10).flex_none())
                  .child(`${reviewedCount}/${fileCount}`)
              ))
          )
          .when(!isSwitchingTurn && fileCount > 0, (e) => e.child(
            h_flex().id("px-recent-sort").h(18).px(5).flex_none().items_center().rounded(4).cursor_pointer()
              .border_1().border_color(t.border).bg(t.raised)
              .text_size(9.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .tooltip("Sort files: Alerts/Recent → CL / Path → Largest Δ (o)")
              .on_click((_e, cx) => this.cycleRecentSort(cx))
              .child(recentSortLabel(this.recentSort))
          ))
      : null;

    return { navBar, metaBar, metaHeight: metaBar ? 24 : 0 };
  }

  turnRow(item, t, c) {
    const { turn, isSelected, inRange, rangeEdge, isLatest, sinceMarker, reviewedCount, pickMode } = item;
    const isLive = turn.status === "working";
    const isBlocked = turn.status === "blocked";
    const fileCount = Number(turn.file_count ?? 0);
    const isEmpty = !isLive && !isBlocked && fileCount === 0;
    const allReviewed = fileCount > 0 && reviewedCount >= fileCount;
    const added = Number(turn.added_total ?? 0);
    const deleted = Number(turn.deleted_total ?? 0);
    const hasStats = added + deleted > 0;
    const relTime = Recent.formatRelativeTime(
      isLive || isBlocked ? (turn.started_at_ms ?? turn.ended_at_ms) : (turn.ended_at_ms ?? turn.started_at_ms),
    );
    const filesText = Recent.formatTurnFilesPreview(turn.files_preview, fileCount, 36);
    const statusIcon = isLive
      ? svg(PX.icon("spinner")).size(10.5).spin(900).flex_none().text_color(t.ansi4)
      : isBlocked
        ? svg(PX.icon("lock")).size(10.5).flex_none().text_color(t.ansi3)
        : allReviewed
          ? svg(PX.icon("check")).size(10.5).flex_none().text_color(t.ansi2)
          : svg(PX.icon("clock")).size(10.5).flex_none().text_color(isEmpty ? t.dim : t.muted);

    const clLabel = turn.cl_number
      ? (turn.cl_number === "default" ? "default CL" : `CL #${turn.cl_number}`)
      : "";
    const agentPart = [turn.agent_name, turn.terminal_id].filter(Boolean).join("·");
    const metaParts = [
      isLive ? "Live" : isBlocked ? "Blocked" : relTime,
      clLabel,
      agentPart,
      `${fileCount}f`,
    ].filter(Boolean);

    const tip = [
      `Turn #${turn.logical_turn ?? turn.id}${isLatest ? " (Latest)" : ""}`,
      ...(filesText ? [`Files: ${filesText}`] : ["No file edits recorded"]),
      metaParts.join(" · "),
      ...(reviewedCount > 0 && fileCount > 0 ? [`Reviewed: ${Math.min(reviewedCount, fileCount)}/${fileCount}`] : []),
      ...(sinceMarker ? ["Included in active tracking marker"] : []),
      pickMode
        ? "Click to set range endpoint with current turn"
        : "Click to inspect · Right-click for range compare options",
    ].join("\n");

    const railActive = isSelected || inRange;
    const rowBg = isSelected ? t.selected : (inRange ? t.ansi4 + "14" : null);

    return h_flex().w_full().overflow_hidden().h(TURN_ROW).flex_none().pr(8).items_center().rounded(5).cursor_pointer()
      .when(Boolean(rowBg), (e) => e.bg(rowBg))
      .hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(div().w(3).h_full().flex_none().when(railActive, (e) => e.bg(isSelected ? t.ansi4 : t.ansi4 + "88")))
      .child(v_flex().flex_1().min_w(0).pl(7).gap(2).justify_center()
        .child(h_flex().w_full().min_w(0).gap(5).items_center()
          .child(statusIcon)
          .child(div().flex_none().text_size(11).font_semibold()
            .text_color(isLive ? t.ansi4 : isBlocked ? t.ansi3 : (isEmpty ? t.dim : t.foreground))
            .child(`Turn #${turn.logical_turn ?? turn.id}`))
          .when(Boolean(rangeEdge), (e) => e.child(
            div().flex_none().px(4).py(0.5).rounded(4).bg(t.ansi4 + "24")
              .text_size(8.5).font_semibold().text_color(t.ansi4).child(rangeEdge)
          ))
          .when(Boolean(sinceMarker), (e) => e.child(
            div().flex_none().px(4).py(0.5).rounded(4).bg(t.ansi2 + "20")
              .text_size(8.5).font_semibold().text_color(t.ansi2).child("Tracked")
          ))
          .when(!rangeEdge && isLatest, (e) => e.child(
            div().flex_none().px(4).py(0.5).rounded(4).bg(t.raised).border_1().border_color(t.border)
              .text_size(8.5).text_color(t.muted).child("Latest")
          ))
          .child(div().flex_1().min_w(0).truncate().text_size(10.5)
            .text_color(filesText ? (isSelected ? t.foreground : t.muted) : t.dim)
            .child(filesText || (isLive ? "Working…" : "No file edits")))
          .when(hasStats, (e) => e
            .children(PX.statChips(added, deleted, t, c))
            .child(PX.diffStatBar(added, deleted, t, c)))
          .when(!hasStats, (e) => e.child(
            div().flex_none().text_size(9.5).text_color(t.dim).child(`${fileCount}f`)
          )))
        .child(h_flex().w_full().min_w(0).gap(6).items_center()
          .child(div().flex_1().min_w(0).truncate().text_size(9.5).text_color(t.dim).child(metaParts.join(" · ")))
          .when(reviewedCount > 0 && fileCount > 0, (e) => e.child(
            h_flex().flex_none().gap(2).px(4).py(0.5).rounded(4).items_center()
              .bg(allReviewed ? t.ansi2 + "22" : t.raised)
              .text_size(9).font_semibold().text_color(allReviewed ? t.ansi2 : t.muted)
              .child(svg(PX.icon("check")).size(9).flex_none())
              .child(`${Math.min(reviewedCount, fileCount)}/${fileCount}`)
          ))));
  }

  renderTurnTimeline(t, c) {
    if (this.recentMode !== "last-turn" || !this.turnListOpen) return null;
    const model = Recent.buildTurnTimelineModel({
      availableTurns: this.recentData?.available_turns,
      turnRange: this.recentData?.turn_range ?? null,
      turn: this.recentData?.turn ?? null,
      recentTurnId: this.recentTurnId,
      turnRangeFromId: this.turnRangeFromId,
      turnRangeToId: this.turnRangeToId,
      turnRangePickMode: this.turnRangePickMode,
      hideEmptyTurns: this.hideEmptyTurns,
      reviewedKeys: this.reviewedKeys,
      anchorId: this.activeAnchorTurnId(),
      clFilter: this.recentClFilter,
      scopedFileKeysByTurn: this.buildScopedTurnFileKeys(),
      trackingMarker: this.activeTrackingMarker(),
    });
    if (!model) return null;
    const {
      availTurns, isRange, activeTurnId, items, hiddenEmptyCount,
      anchorTurn, singleHistorical, sinceReviewed, showSinceReviewed, showHideEmptyBtn,
    } = model;

    const headerH = 26;
    const footerH = hiddenEmptyCount > 0 ? 22 : 0;
    const dynamicMaxH = Math.min(TURN_LIST_MAX_H, Math.max(TURN_ROW + 4, Math.floor((this.size?.height ?? 640) * 0.28)));
    const listViewportH = Math.min(dynamicMaxH, Math.max(TURN_ROW + 2, items.length * TURN_ROW + 4));
    const height = headerH + listViewportH + footerH;

    const el = v_flex().id("px-turn-timeline").w_full().flex_none().border_b(1).border_color(t.border).bg(t.background)
      .child(h_flex().id("px-turn-timeline-header").h(headerH).flex_none().px(8).gap(4).items_center()
        .bg(this.turnRangePickMode ? t.ansi4 + "16" : t.raised)
        .border_b(1).border_color(t.border)
        .child(
          h_flex().id("px-turn-timeline-actions").flex_1().min_w(0).h_full().gap(4).items_center().overflow_x_scrollbar()
            .child(div().flex_none().text_size(10).font_semibold()
              .text_color(this.turnRangePickMode ? t.ansi4 : t.muted)
              .child(this.turnRangePickMode
                ? `Pick 2nd turn for #${anchorTurn?.logical_turn ?? anchorTurn?.id}`
                : `Turns (${availTurns.length})`))
            .when(singleHistorical && !this.turnRangePickMode, (h) => h.child(
              h_flex().id("px-turn-since-selected").h(18).px(5).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
                .bg(t.ansi4 + "1c").border_1().border_color(t.ansi4 + "55")
                .text_size(9.5).font_semibold().text_color(t.ansi4)
                .hover((s) => s.bg(t.ansi4 + "30"))
                .tooltip(`Compare cumulative changes from Turn #${anchorTurn?.logical_turn ?? anchorTurn?.id} through Latest`)
                .on_click((_e, cx) => this.setTurnRange(activeTurnId, null, cx))
                .child(`Since #${anchorTurn?.logical_turn ?? anchorTurn?.id} →`)
            ))
            .when(showSinceReviewed, (h) => h.child(
              h_flex().id("px-turn-since-reviewed").h(18).px(5).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
                .bg(t.ansi2 + "1c").border_1().border_color(t.ansi2 + "55")
                .text_size(9.5).font_semibold().text_color(t.ansi2)
                .hover((s) => s.bg(t.ansi2 + "30"))
                .tooltip(`Inspect ${sinceReviewed.newTurnCount} turn${sinceReviewed.newTurnCount === 1 ? "" : "s"} after reviewed Turn #${sinceReviewed.reviewedTurn.logical_turn ?? sinceReviewed.reviewedTurn.id}`)
                .on_click((_e, cx) => {
                  if (sinceReviewed.fromTurn.id === sinceReviewed.toTurn.id) {
                    this.selectTurnById(sinceReviewed.toTurn.id, cx);
                  } else {
                    this.setTurnRange(sinceReviewed.fromTurn.id, null, cx);
                  }
                })
                .child(svg(PX.icon("check")).size(9.5).flex_none())
                .child("Since reviewed")
            ))
            .when(availTurns.length > 1, (h) => h.child(
              h_flex().id("px-turn-range-toggle").h(18).px(5).gap(3).flex_none().items_center().rounded(4).cursor_pointer()
                .border_1()
                .when(this.turnRangePickMode || isRange, (p) => p.bg(t.ansi4 + "24").border_color(t.ansi4).text_color(t.ansi4).font_semibold())
                .when(!this.turnRangePickMode && !isRange, (p) => p.bg(t.background).border_color(t.border).text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
                .text_size(9.5)
                .tooltip(this.turnRangePickMode ? "Cancel range selection (Esc)" : "Compare a range of turns (R)")
                .on_click((_e, cx) => this.toggleTurnRangePickMode(cx))
                .child(this.turnRangePickMode ? "Cancel" : "Range")
            ))
            .when(showHideEmptyBtn, (h) => h.child(
              h_flex().id("px-turn-hide-empty").h(18).px(5).flex_none().items_center().rounded(4).cursor_pointer()
                .border_1()
                .when(this.hideEmptyTurns, (p) => p.bg(t.selected).border_color(t.ansi4 + "66").text_color(t.foreground).font_semibold())
                .when(!this.hideEmptyTurns, (p) => p.bg(t.background).border_color(t.border).text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
                .text_size(9.5)
                .tooltip(this.hideEmptyTurns ? "Show zero-edit turns" : "Hide turns with no file edits")
                .on_click((_e, cx) => this.toggleHideEmptyTurns(cx))
                .child("Hide 0f")
            ))
        )
        .child(this.iconButton("px-turn-list-close", "x", "Close turn timeline (T or Esc)", (_e, cx) => {
          this.turnListOpen = false;
          this.turnRangePickMode = false;
          cx.notify();
        }, t, { size: 18, iconSize: 10.5 })))
      .child(div().relative().w_full().h(listViewportH).overflow_hidden()
        .child(v_virtual_list(
          "px-turn-list",
          items.length,
          TURN_ROW,
          (i) => items[i].key,
          (range) => items.slice(range.start, range.end).map((item) => this.turnRow(item, t, c))
        )
          .track_scroll(this.turnListScroll)
          .on_item_click((key, cx) => this.turnItemClick(key, cx))
          .on_item_secondary_click((key) => this.turnItemMenu(key))
          .size_full())
        .child(Scrollbar.vertical("px-turn-list").absolute().inset_0()))
      .when(hiddenEmptyCount > 0, (f) => f.child(
        h_flex().id("px-turn-show-empty").w_full().h(footerH).px(10).gap(4).items_center().cursor_pointer()
          .bg(t.raised).border_t(1).border_color(t.border)
          .text_size(9.5).text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Click to show hidden zero-edit turns")
          .on_click((_e, cx) => this.toggleHideEmptyTurns(cx))
          .child(`Show ${hiddenEmptyCount} empty turn${hiddenEmptyCount === 1 ? "" : "s"}`)
      ));

    return { el, height };
  }

  renderRecentEmpty(t) {
    if (this.recentBusy && (!this.recentData || this.recentData._switchingScope)) {
      return h_flex().p(12).gap(8).items_center().text_size(11.5).text_color(t.dim)
        .child(svg(PX.icon("spinner")).size(13).spin(900).text_color(t.ansi4))
        .child("Loading recent changes…");
    }
    if (this.recentError) {
      return v_flex().p(12).gap(6)
        .child(h_flex().gap(6).items_center().text_size(11.5).text_color(t.ansi1)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(this.recentError).child(this.recentError)))
        .child(h_flex().id("px-recent-retry").h(22).px(8).flex_none().items_center().rounded(5).cursor_pointer()
          .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.foreground)
          .hover((s) => s.bg(t.hover))
          .on_click((_e, cx) => this.refreshRecent(cx, true))
          .child("Retry"));
    }

    const data = this.recentData;
    const turn = data?.turn ?? null;
    const availTurns = Array.isArray(data?.available_turns) ? data.available_turns : [];
    const hasClFilter = Boolean(this.recentClFilter);
    const hasWsScope = Boolean(this.recentWsScope);
    const hasScope = hasClFilter || hasWsScope;
    const scopeSummary = hasScope
      ? Recent.formatScopeBreadcrumb({
          workspaceName: this.recentWsScope && this.recentWsScope !== "__all__"
            ? (this.wsBy.get(this.recentWsScope)?.name || this.recentWsScope)
            : null,
          allWorkspaces: this.recentWsScope === "__all__",
          clFilter: this.recentClFilter,
        })
      : "";

    const renderScopeRecovery = () =>
      h_flex().gap(6).items_center()
        .when(hasClFilter, (el) => el.child(
          h_flex().id("px-recent-clear-cl").h(22).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
            .bg(t.selected).border_1().border_color(t.border)
            .text_size(10.5).font_semibold().text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip("Clear active CL filter (Esc)")
            .on_click((_e, cx) => this.setRecentClFilter(null, cx))
            .child(svg(PX.icon("x")).size(10).flex_none())
            .child("Clear CL filter")
        ))
        .when(hasWsScope, (el) => el.child(
          h_flex().id("px-recent-clear-ws").h(22).px(8).flex_none().items_center().rounded(5).cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border)
            .text_size(10.5).font_semibold().text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip(this.recentWsScope === "__all__" ? "Restore auto workspace scope" : "Show turns across all workspaces")
            .on_click((_e, cx) => this.setRecentWsScope(this.recentWsScope === "__all__" ? null : "__all__", cx))
            .child(this.recentWsScope === "__all__" ? "Auto workspace" : "Show all workspaces")
        ));

    if (this.recentMode === "marker") {
      const marker = this.activeTrackingMarker();
      if (marker) {
        const summary = Recent.formatMarkerSummary(marker);
        const scopeSuffix = scopeSummary ? ` in ${scopeSummary}` : "";
        return v_flex().p(12).gap(8)
          .child(h_flex().gap(6).items_center()
            .child(svg(PX.icon("check")).size(11).flex_none().text_color(t.ansi2))
            .child(div().text_size(11.5).font_semibold().text_color(t.foreground)
              .child(`Tracking active (${summary}) — no file changes yet${scopeSuffix}`)))
          .child(div().text_size(10.5).text_color(t.dim)
            .child("Edits and agent turns will accumulate here until you click Clear or Reset."))
          .when(hasScope, (e) => e.child(renderScopeRecovery()))
          .child(h_flex().gap(6).items_center()
            .child(h_flex().id("px-track-empty-reset").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.foreground)
              .hover((s) => s.bg(t.hover))
              .on_click((_e, cx) => this.startTrackingMarker(cx))
              .child("Reset baseline"))
            .child(h_flex().id("px-track-empty-clear").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.ansi1 + "18").border_1().border_color(t.ansi1 + "55").text_size(10.5).font_semibold().text_color(t.ansi1)
              .hover((s) => s.bg(t.ansi1 + "2c"))
              .on_click((_e, cx) => this.clearTrackingMarker(cx))
              .child("Clear marker"))
            .child(h_flex().id("px-track-empty-turns").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click((_e, cx) => this.setRecentMode("last-turn", cx))
              .child("View Turns")));
      }
      return v_flex().p(12).gap(8)
        .child(div().text_size(11.5).text_color(t.muted).child("No active tracking marker"))
        .child(div().text_size(10.5).text_color(t.dim)
          .child("Place a baseline marker to accumulate diffs across multiple turns until you clear or reset it."))
        .child(h_flex().gap(6).items_center()
          .child(h_flex().id("px-track-empty-start").h(24).px(8).gap(4).items_center().rounded(5).cursor_pointer()
            .bg(t.ansi2 + "22").border_1().border_color(t.ansi2 + "66").text_size(10.5).font_semibold().text_color(t.ansi2)
            .hover((s) => s.bg(t.ansi2 + "33"))
            .on_click((_e, cx) => this.startTrackingMarker(cx))
            .child("Start tracking (m)"))
          .child(h_flex().id("px-track-empty-turns").h(22).px(8).items_center().rounded(5).cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
            .hover((s) => s.bg(t.hover).text_color(t.foreground))
            .on_click((_e, cx) => this.setRecentMode("last-turn", cx))
            .child("View Turns")));
    }

    if (this.recentMode === "last-turn") {
      const turnRange = data?.turn_range ?? null;
      if (turnRange?.from_turn && turnRange?.to_turn) {
        const rangeLabel = Recent.formatTurnRangeLabel(turnRange.from_turn, turnRange.to_turn);
        const scopeSuffix = scopeSummary ? ` in ${scopeSummary}` : "";
        const headline = `No net file changes across ${rangeLabel} (${turnRange.turn_count} turns)${scopeSuffix}`;
        return v_flex().p(12).gap(8)
          .child(div().text_size(11.5).text_color(t.muted).child(headline))
          .when(hasScope, (e) => e.child(renderScopeRecovery()))
          .child(h_flex().gap(6).items_center()
            .child(h_flex().id("px-recent-range-latest").h(24).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
              .bg(t.selected).border_1().border_color(t.border).text_size(10.5).font_semibold().text_color(t.foreground)
              .hover((s) => s.bg(t.hover))
              .tooltip("Return to latest single turn (0)")
              .on_click((_e, cx) => this.jumpToLatestTurn(cx))
              .child("Return to Latest (0)"))
            .child(h_flex().id("px-recent-range-from").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click((_e, cx) => this.selectTurnById(turnRange.from_turn.id, cx))
              .child(`Inspect Turn #${turnRange.from_turn.logical_turn ?? turnRange.from_turn.id}`))
            .child(h_flex().id("px-recent-to-all").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click((_e, cx) => this.setRecentMode("all", cx))
              .child("All CLs")));
      }

      if (turn) {
        const relTime = Recent.formatRelativeTime(turn.ended_at_ms ?? turn.started_at_ms);
        const scopeSuffix = scopeSummary ? ` in ${scopeSummary}` : "";
        const headline = turn.is_live
          ? `Turn #${turn.logical_turn} is active with no file edits${scopeSuffix} yet`
          : `Turn #${turn.logical_turn} completed${relTime ? ` ${relTime}` : ""} with no file edits${scopeSuffix}`;
        const earlierWithEdits = availTurns.find((x) => x.id !== turn.id && (x.file_count ?? 0) > 0) ?? null;
        const curIdx = availTurns.findIndex((x) => x.id === turn.id);
        const prevTurn = !earlierWithEdits && curIdx >= 0 && curIdx < availTurns.length - 1
          ? availTurns[curIdx + 1]
          : null;

        return v_flex().p(12).gap(8)
          .child(div().text_size(11.5).text_color(t.muted).child(headline))
          .when(hasScope, (e) => e.child(renderScopeRecovery()))
          .when(Boolean(earlierWithEdits), (e) => e.child(
            h_flex().id("px-recent-jump-turn").h(24).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
              .bg(t.selected).border_1().border_color(t.border).text_size(10.5).font_semibold().text_color(t.foreground)
              .hover((s) => s.bg(t.hover))
              .on_click((_e, cx) => {
                this.selectTurnById(earlierWithEdits.id, cx);
              })
              .child(`Jump to Turn #${earlierWithEdits.logical_turn} (${earlierWithEdits.file_count} file${earlierWithEdits.file_count === 1 ? "" : "s"})`)
          ))
          .when(Boolean(prevTurn), (e) => e.child(
            h_flex().id("px-recent-prev-turn").h(22).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.foreground)
              .hover((s) => s.bg(t.hover))
              .on_click((_e, cx) => this.stepTurn(-1, cx))
              .child(`Inspect Turn #${prevTurn.logical_turn} (,)`)
          ))
          .child(h_flex().gap(6).items_center()
            .child(h_flex().id("px-recent-to-15m").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click((_e, cx) => this.setRecentMode("15m", cx))
              .child("Last 15m"))
            .child(h_flex().id("px-recent-to-all").h(22).px(8).items_center().rounded(5).cursor_pointer()
              .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click((_e, cx) => this.setRecentMode("all", cx))
              .child("All CLs")));
      }

      const note = hasScope
        ? `No turns matched ${scopeSummary}.`
        : (data?.fallback_note || "No agent turns recorded yet. Edits will appear automatically after the next turn.");
      return v_flex().p(12).gap(8)
        .child(div().text_size(11.5).text_color(t.muted).child(note))
        .when(hasScope, (e) => e.child(renderScopeRecovery()))
        .child(h_flex().gap(6).items_center()
          .child(h_flex().id("px-recent-empty-15m").h(22).px(8).items_center().rounded(5).cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .on_click((_e, cx) => this.setRecentMode("15m", cx))
            .child("Last 15m"))
          .child(h_flex().id("px-recent-empty-all").h(22).px(8).items_center().rounded(5).cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.muted)
            .hover((s) => s.bg(t.hover).text_color(t.foreground))
            .on_click((_e, cx) => this.setRecentMode("all", cx))
            .child("All CLs")));
    }

    return v_flex().p(12).gap(8)
      .child(div().text_size(11.5).text_color(t.muted).child(
        hasScope
          ? `No files changed in ${scopeSummary} over the last ${this.recentMode}.`
          : `No files changed in the last ${this.recentMode}.`
      ))
      .when(hasScope, (e) => e.child(renderScopeRecovery()))
      .child(h_flex().id("px-recent-window-all").h(22).px(8).flex_none().items_center().rounded(5).cursor_pointer()
        .bg(t.raised).border_1().border_color(t.border).text_size(10.5).text_color(t.foreground)
        .hover((s) => s.bg(t.hover))
        .on_click((_e, cx) => this.setRecentMode("all", cx))
        .child("View All CLs"));
  }

  renderAlerts(overlaps, approvals, t) {
    const hasOverlaps = overlaps.length > 0;
    const hasApprovals = approvals.length > 0;
    if (!hasOverlaps && !hasApprovals) return null;

    const accent = hasOverlaps ? t.ansi1 : t.ansi3;
    const parts = [];
    if (hasOverlaps) parts.push(`${overlaps.length} overlap${overlaps.length === 1 ? "" : "s"}`);
    if (hasApprovals) parts.push(`${approvals.length} gate${approvals.length === 1 ? "" : "s"}`);

    const showAll = Boolean(this.alertsShowAll);
    const shownOverlaps = showAll ? overlaps : overlaps.slice(0, DEFAULT_ALERT_LIMIT);
    const shownApprovals = showAll ? approvals : approvals.slice(0, DEFAULT_ALERT_LIMIT);
    const hasMore = overlaps.length > DEFAULT_ALERT_LIMIT || approvals.length > DEFAULT_ALERT_LIMIT;
    const totalCount = overlaps.length + approvals.length;
    const hiddenCount = (overlaps.length - shownOverlaps.length) + (approvals.length - shownApprovals.length);

    const alertItems = [];
    for (let i = 0; i < shownOverlaps.length; i++) {
      alertItems.push({ kind: "ov", key: `ov:${i}`, ov: shownOverlaps[i] });
    }
    for (let i = 0; i < shownApprovals.length; i++) {
      alertItems.push({ kind: "ap", key: `ap:${i}`, ap: shownApprovals[i] });
    }

    const renderAlertItem = (item) => {
      if (item.kind === "ov") {
        const ov = item.ov;
        const file = String(ov.depot_path || "").split("/").pop() || ov.depot_path;
        return h_flex().w_full().h(22).px(10).gap(6).items_center().text_size(10.5).cursor_pointer()
          .hover((s) => s.bg(t.hover))
          .tooltip(`${ov.depot_path}\n${ov.primary_client} ↔ ${ov.conflicting_client}\n${ov.conflict_type}${ov.details ? ` · ${ov.details}` : ""}\nClick to jump to diff`)
          .child(svg(PX.icon("users")).size(11).flex_none().text_color(t.ansi1))
          .child(div().flex_none().font_semibold().text_color(t.foreground).child(file))
          .child(div().flex_1().min_w(0).truncate().text_color(t.muted).child(`${ov.primary_client} ↔ ${ov.conflicting_client}`))
          .child(div().flex_none().text_size(10).text_color(t.ansi1).child(ov.conflict_type || "overlap"));
      }
      const ap = item.ap;
      return h_flex().w_full().h(22).px(10).gap(6).items_center().text_size(10.5)
        .tooltip(`${ap.command_preview}\nReason: ${ap.reason}\nRun: px approvals`)
        .child(svg(PX.icon("lock")).size(11).flex_none().text_color(t.ansi3))
        .child(div().flex_1().min_w(0).truncate().text_color(t.foreground).child(ap.command_preview || "Policy approval pending"))
        .child(div().flex_none().text_size(10).text_color(t.ansi3).child("px approvals"));
    };

    const listViewportH = Math.min(132, Math.max(22, alertItems.length * 22 + 4));
    const footerH = hasMore ? 24 : 0;
    const height = this.alertsOpen ? 26 + listViewportH + footerH : 26;

    const el = v_flex().flex_none().border_b(1).border_color(t.border)
      .child(h_flex().id("px-alerts-toggle").h(26).px(10).gap(6).items_center().cursor_pointer()
        .bg(accent + "1a").hover((s) => s.bg(accent + "28"))
        .tooltip("Click to inspect overlap alerts and pending policy gates (a/A to step alert files)")
        .on_click((_e, cx) => {
          this.alertsOpen = !this.alertsOpen;
          if (!this.alertsOpen) this.alertsShowAll = false;
          cx.notify();
        })
        .child(svg(PX.icon("alert")).size(12).flex_none().text_color(accent))
        .child(div().flex_1().min_w(0).truncate().text_size(11).font_semibold().text_color(accent).child(parts.join(" · ")))
        .child(svg(PX.icon(this.alertsOpen ? "chevron-down" : "chevron-right")).size(11).flex_none().text_color(accent)))
      .when(this.alertsOpen, (e) => e.child(
        v_flex().w_full().bg(t.raised)
          .child(div().relative().w_full().h(listViewportH).overflow_hidden()
            .child(v_virtual_list(
              "px-alerts-list",
              alertItems.length,
              22,
              (i) => alertItems[i].key,
              (range) => alertItems.slice(range.start, range.end).map(renderAlertItem)
            )
              .on_item_click((key, cx) => this.alertClick(key, cx))
              .size_full())
            .child(Scrollbar.vertical("px-alerts-list").absolute().inset_0()))
          .when(hasMore, (el2) => el2.child(
            h_flex().w_full().h(24).px(10).gap(6).items_center()
              .child(
                h_flex().id("px-alerts-show-all").h(20).px(6).rounded(4).items_center().cursor_pointer()
                  .text_size(10).font_semibold().text_color(t.ansi4)
                  .hover((s) => s.bg(t.hover))
                  .tooltip(showAll ? "Collapse back to summary view" : "Inspect all overlap alerts and pending policy gates")
                  .on_click((_e, cx) => { this.alertsShowAll = !this.alertsShowAll; cx.notify(); })
                  .child(showAll ? "Show fewer" : `Show all ${totalCount}`)
              )
              .when(!showAll && hiddenCount > 0, (el3) => el3.child(
                div().text_size(10).text_color(t.dim).child(`+${hiddenCount} more`)
              ))
          ))
      ));

    return { el, height };
  }

  renderTreeEmpty(t) {
    if (!this.loaded) {
      return div().p(12).text_size(11.5).text_color(t.dim).child("Loading workspaces…");
    }
    if (this.hasActiveFilters()) {
      const entries = this.activeFilterEntries();
      const labels = entries.map((e) => e.label);
      return v_flex().p(12).gap(8)
        .child(div().text_size(11.5).text_color(t.muted).child(`No files match: ${labels.join(" · ")}`))
        .child(h_flex().id("px-empty-remove-row").w_full().gap(4).items_center().overflow_x_scrollbar()
          .children(entries.map((entry) =>
            h_flex().id(`px-empty-remove-${entry.id}`).h(22).px(7).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
              .bg(t.selected).border_1().border_color(t.border)
              .text_size(10.5).text_color(t.foreground)
              .hover((s) => s.bg(t.hover))
              .tooltip(`Remove "${entry.label}" filter`)
              .on_click((_e, cx) => entry.remove(cx))
              .child(entry.label)
              .child(svg(PX.icon("x")).size(10).flex_none().text_color(t.muted))
          )))
        .child(h_flex().gap(8).items_center()
          .child(h_flex().id("px-empty-clear-filters").h(22).px(8).rounded(5).items_center().cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border)
            .text_size(10.5).font_semibold().text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip("Clear all active filters (Esc)")
            .on_click((_e, cx) => this.clearFilters(cx))
            .child("Clear all"))
          .child(div().text_size(10.5).text_color(t.dim).child("or press Esc")));
    }
    return div().p(12).text_size(11.5).text_color(t.dim)
      .child("No workspaces registered in px yet. Run `px init` inside a P4 client root.");
  }

  renderDiffEmpty(sel, t) {
    const f = sel.f;
    const isOpened = f.is_opened !== false && Boolean(f.depot_path);
    const displayPath = f.depot_path || f.rel_path || "";
    if (this.diff.loading) {
      return v_flex().p(14).gap(6)
        .child(h_flex().gap(8).items_center()
          .child(svg(PX.icon("spinner")).size(13).spin(900).text_color(t.ansi4))
          .child(div().text_size(11.5).font_semibold().text_color(t.foreground).child("Loading diff…")))
        .child(div().text_size(10.5).text_color(t.dim).truncate().child(displayPath));
    }

    const outdated = isOpened && isOutdated(f);
    const flags = [];
    if (f.exclusive) flags.push("Exclusive (+l)");
    if (f.our_lock) flags.push("Locked by you");
    if (f.other_lock) flags.push("Locked by another user");
    if (outdated) flags.push(`Outdated (have #${f.have_rev} < head #${f.head_rev})`);
    if (f.unresolved) flags.push("Needs resolve");
    if ((f.overlaps?.length ?? 0) > 0) flags.push(`Overlaps: ${f.overlaps.join(", ")}`);

    const selBasis = this.availableRecentBasis(sel);
    const showingRecentBasis = Boolean(selBasis) && this.diffBasisMode !== "p4_have";
    const isDiffErr = Boolean(this.diff.error || this.diff.note?.startsWith("Cannot load"));
    const headline = this.diff.isBinary
      ? "Binary file — text diff unavailable"
      : (this.diff.note || (
          selBasis && showingRecentBasis
            ? `No content changes in ${selBasis.label}`
            : (!isOpened ? "No content changes recorded for this unopened local file." : "No content changes against have revision")
        ));
    const statusIcon = this.diff.isBinary ? "lock" : (isDiffErr ? "alert" : "perforce");
    const statusColor = isDiffErr ? t.ansi1 : t.dim;
    const switchBasisLabel = selBasis
      ? (showingRecentBasis
        ? (isOpened ? "Compare against P4 Have" : "Show Full File")
        : `Switch to Δ ${selBasis.label}`)
      : null;

    return v_flex().p(12).gap(8)
      .child(h_flex().gap(6).items_center()
        .child(svg(PX.icon(statusIcon)).size(13).flex_none().text_color(statusColor))
        .child(div().flex_1().min_w(0).truncate().text_size(11.5).font_semibold().text_color(t.foreground).child(headline)))
      .when(isDiffErr, (e) => e.child(
        h_flex().gap(6).items_center()
          .child(h_flex().id("px-diff-empty-retry").h(24).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
            .bg(t.selected).border_1().border_color(t.border)
            .text_size(10.5).font_semibold().text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip("Retry loading diff")
            .on_click((_e, cx) => {
              this.diff = emptyDiff(true);
              this.loadDiff(cx, true);
              cx.notify();
            })
            .child(svg(PX.icon("refresh")).size(11).flex_none())
            .child("Retry"))
      ))
      .when(!isDiffErr && Boolean(switchBasisLabel) && !this.diff.isBinary, (e) => e.child(
        h_flex().gap(6).items_center()
          .child(h_flex().id("px-diff-empty-switch-basis").h(24).px(8).gap(4).flex_none().items_center().rounded(5).cursor_pointer()
            .bg(t.selected).border_1().border_color(t.border)
            .text_size(10.5).font_semibold().text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip(`${switchBasisLabel} (d)`)
            .on_click((_e, cx) => this.toggleDiffBasis(cx))
            .child(switchBasisLabel))
      ))
      .child(v_flex().px(10).py(8).gap(4).rounded(6).bg(t.raised).border_1().border_color(t.border).text_size(10.5)
        .child(h_flex().gap(8).items_center()
          .child(div().text_color(t.muted).child(`Action: ${f.action}`))
          .child(div().text_color(t.dim).child("·"))
          .child(div().text_color(t.muted).child(`Type: ${f.file_type || (!isOpened ? "local" : "unknown")}`))
          .child(div().text_color(t.dim).child("·"))
          .child(div().text_color(t.muted).child(!isOpened ? "Unopened (local)" : `have #${f.have_rev ?? "–"} / head #${f.head_rev ?? "–"}`)))
        .when(flags.length > 0, (e) => e.child(div().text_color(t.ansi3).truncate().child(flags.join(" · "))))
        .child(div().text_color(t.dim).truncate().tooltip(displayPath).child(displayPath)));
  }

  renderHeader(t, workspaces, totalFiles, inRecentView) {
    const allFolded = this.allCollapsed();
    const spinning = this.manual || (this.busy && !this.loaded);
    return h_flex().h(40).flex_none().px(10).gap(6).items_center().border_b(1).border_color(t.border)
      .child(svg(PX.icon("perforce")).size(14).flex_none().text_color(t.ansi4))
      .child(div().flex_none().font_semibold().text_size(12.5).child("P4 Sidecar"))
      .when(Boolean(this.host), (e) => e.child(
        div().flex_none().px(5).py(1).rounded(4).bg(t.ansi4 + "20").text_size(10).font_semibold().text_color(t.ansi4).child(this.host)
      ))
      .when(this.loaded, (e) => e.child(
        div().flex_none().px(5).py(1).rounded(4).bg(t.raised).text_size(10).text_color(t.muted)
          .child(`${workspaces.length} ws · ${totalFiles}f`)
      ))
      .child(div().flex_1())
      .when(!inRecentView && workspaces.length > 0, (e) => e.child(
        this.iconButton(
          "px-fold-all",
          allFolded ? "unfold" : "fold",
          allFolded ? "Expand all workspaces and changelists" : "Collapse all workspaces",
          (_e, cx) => this.toggleAllFold(cx),
          t,
        )
      ))
      .child(this.iconButton(
        "px-shortcuts-btn",
        "help",
        "Keyboard shortcuts (?)",
        () => this.openShortcutsOverlay(),
        t,
      ))
      .child(this.iconButton(
        "px-cvd-toggle",
        "eye",
        this.cvd ? "Colorblind-safe diff palette (Blue/Amber) — click for default" : "Switch to colorblind-safe diff palette (Blue/Amber)",
        (_e, cx) => this.toggleCvd(cx),
        t,
        { active: this.cvd, activeColor: t.ansi4 },
      ))
      .child(this.iconButton(
        "px-refresh",
        spinning ? "spinner" : "refresh",
        "Refresh all workspaces (r)",
        (_e, cx) => { this.manual = true; this.tick(cx, true); cx.notify(); },
        t,
        { spin: spinning ? 900 : 0 },
      ));
  }

  renderWsStrip(t, workspaces, counts, nonWsFilterActive) {
    const wsPill = (ws) => {
      const on = this.wsFilter.has(ws.workspace_id);
      const isCurrent = Boolean(this.activeWsId) && this.activeWsId === ws.workspace_id;
      const meta = counts.ws.get(ws.workspace_id) ?? { matched: 0, total: ws.opened_total ?? 0, hasOverlaps: false };
      const countNum = nonWsFilterActive ? meta.matched : meta.total;
      const dimmed = !on && countNum === 0;
      const tip = `${ws.name} (${ws.p4client}) — ${meta.matched}/${meta.total} files${isCurrent ? " · active Herdr workspace" : ""}${meta.hasOverlaps ? " · has overlaps" : ""}`;
      return h_flex().id(`px-ws-pill-${ws.workspace_id}`).h(20).px(6).gap(4).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
        .border_1().border_color(isCurrent ? t.ansi4 + "88" : (on ? t.selected : t.raised))
        .when(on, (e) => e.bg(t.selected).font_semibold().text_color(t.foreground))
        .when(!on && !dimmed, (e) => e.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .when(dimmed, (e) => e.text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.muted)))
        .tooltip(tip)
        .on_click((_e, cx) => this.toggleWsFilter(ws.workspace_id, cx))
        .when(meta.hasOverlaps, (e) => e.child(svg(PX.icon("users")).size(10).flex_none().text_color(t.ansi1)))
        .child(ws.name)
        .child(div().text_size(9.5).text_color(on ? t.muted : t.dim).child(String(countNum)));
    };

    return h_flex().id("px-ws-strip").h(28).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
      .child(
        h_flex().id("px-ws-scroll").flex_1().min_w(0).h_full().gap(4).items_center().overflow_x_scrollbar()
          .child(
            h_flex().id("px-ws-pill-all").h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
              .when(this.wsFilter.size === 0, (el) => el.bg(t.selected).font_semibold().text_color(t.foreground))
              .when(this.wsFilter.size > 0, (el) => el.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
              .tooltip("Show all workspaces")
              .on_click((_e, cx) => this.clearWsFilter(cx))
              .child("All")
          )
          .children(workspaces.map(wsPill))
      );
  }

  renderFacetStrip(t, counts, activeFilters) {
    const showActionEdit = counts.action.edit > 0 || this.actionFilter.has("edit");
    const showActionAdd = counts.action.add > 0 || this.actionFilter.has("add");
    const showActionDelete = counts.action.delete > 0 || this.actionFilter.has("delete");
    const showActionMove = counts.action.move > 0 || this.actionFilter.has("move");
    const hasActionPills = showActionEdit || showActionAdd || showActionDelete || showActionMove;

    const facetPill = (id, label, count, on, onClick, opts = {}) => {
      const dimmed = !on && count === 0;
      const badgeColor = opts.badgeColor ?? t.ansi4;
      const showAlertBadge = Boolean(opts.alertBadge) && count > 0;
      return h_flex().id(id).h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
        .when(on, (e) => e.bg(t.selected).font_semibold().text_color(opts.activeColor ?? t.foreground))
        .when(!on && !dimmed, (e) => e.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .when(dimmed, (e) => e.text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.muted)))
        .tooltip(opts.tip ?? `Toggle ${label} filter (f cycles presets)`)
        .on_click(onClick)
        .child(label)
        .when(showAlertBadge, (e) => e.child(
          div().px(3.5).rounded(4).bg(badgeColor + "28").text_size(9).font_semibold().text_color(badgeColor).child(String(count))
        ))
        .when(!showAlertBadge, (e) => e.child(
          div().text_size(9.5).text_color(on ? t.muted : t.dim).child(String(count))
        ));
    };

    return h_flex().id("px-facet-strip").h(28).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
      .child(
        h_flex().id("px-facet-scroll").flex_1().min_w(0).h_full().gap(3).items_center().overflow_x_scrollbar()
          .child(facetPill("px-filter-alerts", "Alerts", counts.status.alerts, this.statusFilter.has("alerts"), (_e, cx) => this.toggleStatusFilter("alerts", cx), { alertBadge: true, badgeColor: t.ansi1 }))
          .child(facetPill("px-filter-overlaps", "Overlaps", counts.status.overlaps, this.statusFilter.has("overlaps"), (_e, cx) => this.toggleStatusFilter("overlaps", cx), { alertBadge: true, badgeColor: t.ansi1 }))
          .child(facetPill("px-filter-locked", "Locks", counts.status.locked, this.statusFilter.has("locked"), (_e, cx) => this.toggleStatusFilter("locked", cx), { alertBadge: true, badgeColor: t.ansi3 }))
          .child(facetPill("px-filter-outdated", "Outdated", counts.status.outdated, this.statusFilter.has("outdated"), (_e, cx) => this.toggleStatusFilter("outdated", cx), { alertBadge: true, badgeColor: t.ansi3 }))
          .when(counts.status.unresolved > 0 || this.statusFilter.has("unresolved"), (el) => el.child(
            facetPill("px-filter-unresolved", "Unresolved", counts.status.unresolved, this.statusFilter.has("unresolved"), (_e, cx) => this.toggleStatusFilter("unresolved", cx), { alertBadge: true, badgeColor: t.ansi1 })
          ))
          .when(counts.status.binary > 0 || this.statusFilter.has("binary"), (el) => el.child(
            facetPill("px-filter-binary", "Binary", counts.status.binary, this.statusFilter.has("binary"), (_e, cx) => this.toggleStatusFilter("binary", cx))
          ))
          .child(div().w(1).h(14).mx(2).flex_none().bg(t.border))
          .child(facetPill("px-filter-work", "Work", counts.kind.work, this.kindFilter.has("work"), (_e, cx) => this.toggleKindFilter("work", cx)))
          .child(facetPill("px-filter-review", "Review", counts.kind.review, this.kindFilter.has("review"), (_e, cx) => this.toggleKindFilter("review", cx), { activeColor: t.ansi5 }))
          .child(facetPill("px-filter-shelved", "Shelved", counts.kind.shelved, this.kindFilter.has("shelved"), (_e, cx) => this.toggleKindFilter("shelved", cx)))
          .when(counts.kind.default > 0 || this.kindFilter.has("default"), (el) => el.child(
            facetPill("px-filter-default", "Default", counts.kind.default, this.kindFilter.has("default"), (_e, cx) => this.toggleKindFilter("default", cx))
          ))
          .when(hasActionPills, (el) => el
            .child(div().w(1).h(14).mx(2).flex_none().bg(t.border))
            .when(showActionEdit, (a) => a.child(
              facetPill("px-filter-action-edit", "Edit", counts.action.edit, this.actionFilter.has("edit"), (_e, cx) => this.toggleActionFilter("edit", cx))
            ))
            .when(showActionAdd, (a) => a.child(
              facetPill("px-filter-action-add", "Add", counts.action.add, this.actionFilter.has("add"), (_e, cx) => this.toggleActionFilter("add", cx))
            ))
            .when(showActionDelete, (a) => a.child(
              facetPill("px-filter-action-delete", "Delete", counts.action.delete, this.actionFilter.has("delete"), (_e, cx) => this.toggleActionFilter("delete", cx))
            ))
            .when(showActionMove, (a) => a.child(
              facetPill("px-filter-action-move", "Move/Int", counts.action.move, this.actionFilter.has("move"), (_e, cx) => this.toggleActionFilter("move", cx))
            ))
          )
      )
      .when(activeFilters, (el) => el.child(
        h_flex().id("px-filter-reset").h(20).px(6).gap(3).flex_none().items_center().rounded(5).cursor_pointer().text_size(10)
          .text_color(t.ansi4).hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Reset all active filters (Esc)")
          .on_click((_e, cx) => this.clearFilters(cx))
          .child(svg(PX.icon("x")).size(10).flex_none())
          .child("Reset")
      ));
  }

  renderDiffBasisBar(sel, selBasis, selIsOpened, altBasisLabel, showingRecentBasis, t) {
    const resolvedProv = selBasis
      ? Recent.formatBasisProvenance({
          meta: this.diff.meta
            ? { ...this.diff.meta, have_rev: this.diff.meta.have_rev ?? sel.f?.have_rev ?? null }
            : (sel.f?.have_rev != null ? { have_rev: sel.f.have_rev } : null),
          selBasis: { ...selBasis, ...(this.buildSelectionBasisMeta(sel) ?? {}) },
          isOpened: selIsOpened,
          showingRecent: showingRecentBasis,
        })
      : null;

    return h_flex().id("px-diff-basis-bar").h(24).flex_none().px(10).gap(5).items_center()
      .border_b(1).border_color(t.border).bg(t.background)
      .child(
        h_flex().h(20).p(1).gap(1).flex_none().items_center().rounded(5)
          .bg(t.raised).border_1().border_color(t.border)
          .child(
            h_flex().id(showingRecentBasis ? "px-diff-basis-toggle" : "px-diff-basis-alt")
              .h(16).px(5).flex_none().items_center().rounded(4).cursor_pointer().text_size(9.5)
              .when(showingRecentBasis, (b) => b.bg(t.ansi4 + "22").text_color(t.ansi4).font_semibold())
              .when(!showingRecentBasis, (b) => b.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
              .tooltip(showingRecentBasis
                ? `Active basis: ${selBasis.label} delta (click ${altBasisLabel} or press d to switch)`
                : `Switch to Δ ${selBasis.label} (d)`)
              .on_click((_e, cx) => this.setDiffBasis("recent", cx))
              .child(`Δ ${selBasis.label}`)
          )
          .child(
            h_flex().id(!showingRecentBasis ? "px-diff-basis-toggle" : "px-diff-basis-alt")
              .h(16).px(5).flex_none().items_center().rounded(4).cursor_pointer().text_size(9.5)
              .when(!showingRecentBasis, (b) => b.bg(t.selected).text_color(t.foreground).font_semibold())
              .when(showingRecentBasis, (b) => b.text_color(t.muted).hover((s) => s.bg(t.hover).text_color(t.foreground)))
              .tooltip(!showingRecentBasis
                ? `Active basis: ${altBasisLabel} (click Δ ${selBasis.label} or press d to switch)`
                : `Switch to ${altBasisLabel} (d)`)
              .on_click((_e, cx) => this.setDiffBasis("p4_have", cx))
              .child(altBasisLabel)
          )
      )
      .child(div().flex_1().min_w(0))
      .when(Boolean(resolvedProv), (p) => p.child(
        h_flex().id("px-diff-provenance").h(18).px(5).gap(3).flex_none().max_w(170).items_center().rounded(4).text_size(9.5)
          .when(resolvedProv.isFallback, (b) => b.bg(t.ansi3 + "1e").text_color(t.ansi3).font_semibold())
          .when(!resolvedProv.isFallback && resolvedProv.isHistorical && showingRecentBasis, (b) => b.bg(t.ansi5 + "20").text_color(t.ansi5).font_semibold())
          .when(!resolvedProv.isFallback && !(resolvedProv.isHistorical && showingRecentBasis), (b) => b.text_color(t.dim))
          .tooltip(resolvedProv.detail)
          .when(resolvedProv.isFallback, (b) => b.child(svg(PX.icon("alert")).size(10).flex_none()))
          .when(!resolvedProv.isFallback && resolvedProv.isHistorical && showingRecentBasis, (b) => b.child(svg(PX.icon("clock")).size(10).flex_none()))
          .child(div().min_w(0).truncate().child(showingRecentBasis ? resolvedProv.shortLabel : resolvedProv.comparisonText))
      ));
  }

  renderInlineDiff(sel, inRecentView, selBasis, selIsOpened, altBasisLabel, showingRecentBasis, t, c) {
    const useEntryStats = this.diff.loading || (this.diff.meta == null && !this.diff.rows.length);
    const selAdded = useEntryStats ? (sel.f?.added ?? 0) : (this.diff.added ?? 0);
    const selDeleted = useEntryStats ? (sel.f?.deleted ?? 0) : (this.diff.deleted ?? 0);
    const selPathStr = sel.f.rel_path || sel.f.depot_path || "";
    const selName = selPathStr ? selPathStr.split("/").pop() : "";
    const hunkCount = this.diff.hunkIndices.length;
    const hunkPos = hunkCount > 0 ? Math.max(1, this.diff.hunkCursor + 1) : 0;

    return v_flex().flex_1().min_h(0)
      .child(h_flex().h(32).flex_none().pl(10).pr(6).gap(5).items_center().border_b(1).border_color(t.border).bg(t.raised)
        .child(PX.actionBadge(sel.f.action, t))
        .when(!inRecentView, (el) => el.child(
          div().flex_none().px(5).py(0.5).rounded(4).bg(t.background).border_1().border_color(t.border).text_size(10).text_color(t.muted).child(sel.ws.name)
        ))
        .child(div().flex_1().min_w(0).truncate().text_size(11.5).font_semibold().tooltip(`${sel.ws.p4client || sel.ws.name}\n${sel.f.depot_path || sel.f.rel_path}`).child(selName))
        .children(PX.statChips(selAdded, selDeleted, t, c))
        .when(hunkCount > 0, (h) => h
          .child(this.iconButton("px-prev-hunk", "chevron-up", "Previous hunk ([ or p)", (_e, cx) => this.jumpHunk(-1, cx), t, { size: 22, iconSize: 12 }))
          .child(div().flex_none().text_size(10).text_color(t.dim).child(`${hunkPos}/${hunkCount}`))
          .child(this.iconButton("px-next-hunk", "chevron-down", "Next hunk (] or n)", (_e, cx) => this.jumpHunk(1, cx), t, { size: 22, iconSize: 12 })))
        .child(this.iconButton(
          "px-diff-height",
          this.tallDiff ? "fold" : "unfold",
          this.tallDiff ? "Restore normal diff split" : "Expand inline diff height",
          (_e, cx) => { this.tallDiff = !this.tallDiff; cx.notify(); },
          t,
          { active: this.tallDiff, activeColor: t.foreground },
        ))
        .child(this.iconButton("px-expand", "expand", "Open wide diff pane (Enter)", () => this.expand(), t))
        .child(this.iconButton("px-close-diff", "x", "Close inline diff (Esc)", (_e, cx) => {
          this.picked = true;
          this.autoSelected = false;
          if (this.recentMode !== "all") this.userClosedDiffInRecent = true;
          this.select(null);
          cx.notify();
        }, t)))
      .when(Boolean(selBasis), (el) => el.child(
        this.renderDiffBasisBar(sel, selBasis, selIsOpened, altBasisLabel, showingRecentBasis, t)
      ))
      .child(div().flex_1().min_h(0).relative().font_family(settings().font_family ?? "JetBrains Mono").text_size(11)
        .when(this.diff.rows.length > 0, (d) => d
          .child(div().id("px-diff-x").size_full().overflow_x_scrollbar()
            .child(div().w_full().min_w(this.diff.width).h_full().child(
              v_virtual_list(
                "px-diff",
                this.diff.rows.length,
                this.diff.sizes,
                (i) => String(i),
                (range) => this.diff.rows.slice(range.start, range.end).map((row) => PX.diffRow(row, t, false, c))
              )
                .track_scroll(this.diffScroll)
                .size_full()
            )))
          .child(Scrollbar.vertical("px-diff").viewport_from_layout().absolute().inset_0()))
        .when(this.diff.rows.length === 0, (d) => d.child(this.renderDiffEmpty(sel, t))))
      .when(Boolean(this.diff.note) && this.diff.rows.length > 0, (d) => {
        const truncated = Boolean(this.diff.meta?.truncated);
        return d
          .child(div().w_full().h(1).flex_none().bg(truncated ? t.ansi3 + "55" : t.border))
          .child(h_flex().w_full().flex_none().px(10).py(4).gap(6).items_center().bg(t.raised).text_size(10.5)
            .text_color(truncated ? t.ansi3 : t.dim)
            .when(truncated, (n) => n.child(svg(PX.icon("alert")).size(11).flex_none().text_color(t.ansi3)))
            .child(div().flex_1().min_w(0).truncate().tooltip(this.diff.note).child(this.diff.note)));
      });
  }

  render(cx) {
    this.pullSharedPrefs();
    const activeSpace = spaces().find((s) => s.active) ?? null;
    const nextTarget = PX.activeTarget(activeSpace, this.target);
    const nextHost = PX.hostKey(nextTarget?.on ?? null);
    const hostChanged = this.host === null || nextHost !== this.host;
    if (!hostChanged) {
      this.syncSpaceContext(activeSpace, nextTarget);
      this.pollSharedRequests(cx);
    }
    const idle = !this.busy && Date.now() - this.lastPoll;
    if (this.isShown() && (!this.visible || hostChanged || (!this.loaded && idle > 2000) || (this.isActive() && idle > POLL_MS))) {
      this.tick(cx, false);
    }

    const t = theme();
    const c = PX.palette(settings().dark !== false, this.cvd ? "cvd" : "default");
    const workspaces = this.tree?.workspaces ?? [];
    const totalFiles = workspaces.reduce((acc, w) => acc + (w.opened_total ?? 0), 0);
    const sel = this.getEntry(this.selKey);
    const inRecentView = this.recentMode !== "all";
    const activeFilters = this.hasActiveFilters();
    const showModeStrip = this.loaded || Boolean(this.recentData) || inRecentView;
    const recentClFacets = inRecentView ? this.buildRecentClFacets() : [];
    const showRecentScopeStrip = showModeStrip && inRecentView && (
      workspaces.length > 1 ||
      recentClFacets.length > 0 ||
      this.hasExplicitRecentScope()
    );
    const showWsStrip = this.loaded && !inRecentView && workspaces.length > 1;
    const showFacetStrip = this.loaded && !inRecentView && (totalFiles > 0 || activeFilters);
    const showTurnBar = showModeStrip && inRecentView;
    const actionErr = shared(ACTION_ERROR);
    const actionErrorMsg = actionErr?.message ? String(actionErr.message) : null;
    if ((actionErr?.at ?? 0) !== this.lastActionErrorAt) this.lastActionErrorAt = actionErr?.at ?? 0;

    const alerts = this.renderAlerts(this.tree?.active_overlaps ?? [], this.tree?.pending_approvals ?? [], t);
    const turnBar = showTurnBar ? this.renderTurnBar(t, c) : null;
    const turnTimeline = showTurnBar ? this.renderTurnTimeline(t, c) : null;
    const selIsOpened = sel ? (sel.isOpened !== false && sel.f?.is_opened !== false && Boolean(sel.f?.depot_path)) : true;
    const altBasisLabel = selIsOpened ? "P4 Have" : "Full File";
    const selBasis = sel ? this.availableRecentBasis(sel) : null;
    const showingRecentBasis = Boolean(selBasis) && this.diffBasisMode !== "p4_have";

    const recentListSizes = this.recentDisplaySizes?.length ? this.recentDisplaySizes : this.recentSizes;
    const recentListRows = this.recentDisplayRows?.length ? this.recentDisplayRows : this.recentRows;
    const showRecentErrorBanner = inRecentView && Boolean(this.recentError) && recentListRows.length > 0;
    const overhead = 40
      + (showModeStrip ? 28 : 0) + (showRecentScopeStrip ? 28 : 0)
      + (showWsStrip ? 28 : 0) + (showFacetStrip ? 28 : 0) + (showTurnBar ? 26 : 0)
      + (turnBar ? turnBar.metaHeight : 0)
      + (turnTimeline ? turnTimeline.height : 0)
      + (this.error ? 28 : 0) + (showRecentErrorBanner ? 28 : 0) + (actionErrorMsg ? 28 : 0) + (alerts ? alerts.height : 0)
      + (sel ? 32 : 0) + (sel && selBasis ? 24 : 0) + (sel && this.diff.note && this.diff.rows.length > 0 ? 24 : 0);
    const remaining = Math.max(0, (this.size?.height ?? 640) - overhead);
    const listContent = (inRecentView ? recentListSizes : this.sizes).reduce((a, b) => a + b, 0) + 8;
    const minDiffReserve = Math.min(96, Math.floor(remaining * 0.45));
    const maxListForViewport = remaining >= 104
      ? Math.max(52, remaining - minDiffReserve)
      : Math.max(0, Math.floor(remaining * 0.5));
    const minList = Math.min(this.tallDiff ? 84 : 110, maxListForViewport);
    const desiredList = Math.min(listContent, Math.max(minList, Math.round(remaining * (this.tallDiff ? 0.26 : 0.45))));
    const listH = sel ? Math.max(minList, Math.min(desiredList, maxListForViewport)) : null;
    const nonWsFilterActive = this.kindFilter.size > 0 || this.statusFilter.size > 0 || this.actionFilter.size > 0;

    return v_flex().id("perforce-sidecar").size_full().min_h(0).rounded(10).overflow_hidden()
      .bg(t.background).border_1().border_color(t.border).text_color(t.foreground).text_size(12.5)
      .on_size_change((size, cx) => { this.size = size; cx.notify(); })
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      .child(this.renderHeader(t, workspaces, totalFiles, inRecentView))
      .when(showModeStrip, (e) => e.child(this.renderModeStrip(t)))
      .when(showRecentScopeStrip, (e) => e.child(this.renderRecentScopeStrip(t, workspaces, recentClFacets)))
      .when(Boolean(turnBar), (e) => e.child(turnBar.navBar))
      .when(Boolean(turnTimeline), (e) => e.child(turnTimeline.el))
      .when(Boolean(turnBar?.metaBar), (e) => e.child(turnBar.metaBar))
      .when(showWsStrip, (e) => e.child(this.renderWsStrip(t, workspaces, this.filterCounts, nonWsFilterActive)))
      .when(showFacetStrip, (e) => e.child(this.renderFacetStrip(t, this.filterCounts, activeFilters)))
      .when(Boolean(this.error), (e) => e.child(
        h_flex().flex_none().px(10).py(5).gap(6).items_center().border_b(1).border_color(t.border).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(this.error).child(this.error))
      ))
      .when(showRecentErrorBanner, (e) => e.child(
        h_flex().id("px-recent-error").flex_none().px(10).py(4).gap(6).items_center().border_b(1).border_color(t.border).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(this.recentError).child(this.recentError))
          .child(h_flex().id("px-recent-error-retry").h(18).px(6).flex_none().items_center().rounded(4).cursor_pointer()
            .bg(t.raised).border_1().border_color(t.border).text_size(10).text_color(t.foreground)
            .hover((s) => s.bg(t.hover))
            .tooltip("Retry loading recent turn/range")
            .on_click((_e, cx) => this.refreshRecent(cx, true))
            .child("Retry"))
          .child(this.iconButton("px-recent-error-dismiss", "x", "Dismiss error",
            (_e, cx) => { this.recentError = null; cx.notify(); }, t, { size: 18, iconSize: 11 }))
      ))
      .when(Boolean(actionErrorMsg), (e) => e.child(
        h_flex().flex_none().px(10).py(5).gap(6).items_center().border_b(1).border_color(t.border).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(actionErrorMsg).child(actionErrorMsg))
          .child(this.iconButton("px-dismiss-action-error", "x", "Dismiss error",
            (_e, cx) => { setShared(ACTION_ERROR, null); this.lastActionErrorAt = 0; cx.notify(); }, t, { size: 18, iconSize: 11 }))
      ))
      .when(Boolean(alerts), (e) => e.child(alerts.el))
      .child(div().relative().min_h(0).border_b(sel ? 1 : 0).border_color(t.border)
        .when(listH !== null, (e) => e.h(listH).flex_none())
        .when(listH === null, (e) => e.flex_1())
        .when(!inRecentView && this.rows.length > 0, (e) => e
          .child(v_virtual_list(
            "px-tree", this.rows.length, this.sizes,
            (i) => {
              const r = this.rows[i];
              return r.kind === "ws" ? `ws:${r.ws.workspace_id}` : r.kind === "cl" ? `cl:${r.ws.workspace_id}\0${r.cl.change}` : `f:${r.fk}`;
            },
            (range) => this.rows.slice(range.start, range.end).map((r) => (r.kind === "ws" ? this.wsRow(r, t) : r.kind === "cl" ? this.clRow(r, t) : this.fileRow(r, t, c)))
          ).track_scroll(this.scroll).on_item_click((key, cx) => this.itemClick(key, cx)).on_item_secondary_click((key) => this.itemMenu(key)).size_full())
          .child(Scrollbar.vertical("px-tree").absolute().inset_0()))
        .when(!inRecentView && !this.rows.length && !this.error, (e) => e.child(this.renderTreeEmpty(t)))
        .when(inRecentView && recentListRows.length > 0, (e) => e
          .child(v_virtual_list(
            "px-recent-list", recentListRows.length, recentListSizes,
            (i) => {
              const r = recentListRows[i];
              return r.kind === "recent-group" ? `rg:${r.workspaceId}\0${r.cl}` : r.fk;
            },
            (range) => recentListRows.slice(range.start, range.end).map((r) =>
              r.kind === "recent-group" ? this.recentGroupRow(r, t, c) : this.recentFileRow(r, t, c)
            )
          ).track_scroll(this.recentScroll).on_item_click((key, cx) => this.itemClick(key, cx)).on_item_secondary_click((key) => this.itemMenu(key)).size_full())
          .child(Scrollbar.vertical("px-recent-list").absolute().inset_0()))
        .when(inRecentView && !recentListRows.length && !this.error, (e) => e.child(this.renderRecentEmpty(t))))
      .when(Boolean(sel), (e) => e.child(
        this.renderInlineDiff(sel, inRecentView, selBasis, selIsOpened, altBasisLabel, showingRecentBasis, t, c)
      ));
  }
}
