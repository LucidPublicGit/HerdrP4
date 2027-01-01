// Multi-workspace collapsible Perforce tree (Workspace -> Pending CL -> File) with inline unified diff.
// Strictly read-only: queries `px tree --json` and `px file-diff --json`.
import { div, svg } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import {
  spaces, panes, focused, layout, window, theme, settings,
  run, shared, setShared, openOverlay, closeOverlay, props, nextCommand,
} from "herdr";
import * as PX from "./px.js";

const POLL_MS = 6000;
const HUNG_MS = 45000;
const BIG_CL = 200;
const WS_ROW = 34;
const CL_ROW = 28;
const FILE_ROW = 26;
const PREFS = "perforce-sidecar.prefs";
const ACTION_ERROR = "perforce-sidecar.action-error";
const CVD_KEY = "px-sidecar-cvd";
const FILTER_KEY_PREFIX = "px-sidecar-filters:";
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

function selectionPayload(entry, target) {
  const { ws, cl, f } = entry;
  return {
    workspaceId: ws.workspace_id,
    workspaceName: ws.name,
    client: ws.p4client,
    role: ws.role,
    cl: cl.change,
    clDesc: cl.description ?? "",
    depot: f.depot_path,
    rel: f.rel_path,
    action: f.action,
    fileType: f.file_type,
    haveRev: f.have_rev,
    headRev: f.head_rev,
    exclusive: Boolean(f.exclusive),
    ourLock: Boolean(f.our_lock),
    otherLock: Boolean(f.other_lock),
    unresolved: Boolean(f.unresolved),
    overlaps: f.overlaps ?? [],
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

export function copyMenu() {
  const t = theme(), { menu, overlay } = props();
  return v_flex().id("px-menu").w_full().p(4).gap(1).text_size(12).text_color(t.foreground).children(
    (menu ?? []).map((item, i) =>
      h_flex().id(`px-menu-${i}`).h(28).px(10).gap(8).items_center().rounded(6).cursor_pointer()
        .hover((s) => s.bg(t.hover))
        .on_click((_e, cx) => {
          if (item.action === "open-diff") {
            if (item.selection) {
              const all = { ...(shared(SELECTION) ?? {}) };
              const byHost = { ...(all.byHost && typeof all.byHost === "object" ? all.byHost : {}) };
              byHost[PX.hostKey(item.selection.on)] = item.selection;
              all.byHost = byHost;
              if (item.space) all[item.space] = item.selection;
              setShared(SELECTION, all);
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
          } else {
            cx.write_to_clipboard(item.text ?? "");
            closeOverlay(overlay);
          }
        })
        .when(Boolean(item.icon), (e) => e.child(svg(PX.icon(item.icon)).size(12).flex_none().text_color(t.dim)))
        .child(div().flex_1().min_w(0).truncate().child(item.label)))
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
    this.busy = false;
    this.busySince = 0;
    this.manual = false;
    this.again = false;
    this.host = null;
    this.space = null;
    this.target = null;
    this.activeWsId = null;
    this.tallDiff = false;
    this.reset();
    this.handle = cx.focus_handle();
    this.scroll = VirtualListScrollHandle.new();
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
    this.diff = emptyDiff(false);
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

  syncSpaceContext(space, target) {
    const nextSpaceId = space?.id ?? null;
    const spaceChanged = nextSpaceId !== this.space;
    this.space = nextSpaceId;
    if (target) this.target = target;
    const nextActiveWs = this.resolveActiveWsId(space);
    const wsChanged = nextActiveWs !== this.activeWsId;
    this.activeWsId = nextActiveWs;
    if (spaceChanged && this.selKey) {
      const sel = this.fileBy.get(this.selKey);
      if (sel) this.syncSelection(sel);
    }
    return wsChanged;
  }

  tick(cx, force = false) {
    try {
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
      if (force || fresh || now - this.lastPoll >= POLL_MS) {
        this.refresh(space, cx, force, nextTarget, nextHost);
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
      this.again = false;
      if (switchingHost) cx.notify();
    } else {
      this.space = space?.id ?? this.space;
      this.target = target;
    }

    const runId = ++this.runId;
    const live = () => this.runId === runId && this.host === host;
    this.busy = true;
    this.busySince = now;
    this.lastPoll = now;

    cx.spawn(async (cx) => {
      let changed = hostChanged;
      try {
        const tree = await PX.fetchTree(target, false);
        if (!live()) return;
        const sig = JSON.stringify([tree.workspaces, tree.active_overlaps, tree.pending_approvals]);
        if (this.error) { this.error = null; changed = true; }
        if (sig !== this.sig || !this.loaded) {
          this.sig = sig;
          this.tree = tree;
          this.loaded = true;
          this.rebuild();
          this.activeWsId = this.resolveActiveWsId(spaces().find((s) => s.active) ?? space);
          changed = true;
          const still = this.selKey && this.fileBy.get(this.selKey);
          if (this.selKey && !still) {
            this.select(null);
          } else if (still && (force || this.diff.error || (!this.diff.rows.length && !this.diff.note))) {
            this.loadDiff(cx);
          }
          if (!this.selKey && !this.picked) {
            const first = this.firstFileEntry();
            if (first) {
              this.select(first);
              this.loadDiff(cx);
            }
          }
        } else {
          const nextActiveWs = this.resolveActiveWsId(spaces().find((s) => s.active) ?? space);
          if (nextActiveWs !== this.activeWsId) {
            this.activeWsId = nextActiveWs;
            changed = true;
          }
          if (this.selKey && this.fileBy.get(this.selKey) && (force || this.diff.error)) {
            this.loadDiff(cx);
          }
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
      const payload = selectionPayload(entry, this.target);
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
    this.diff = emptyDiff(Boolean(entry));
    this.syncSelection(entry);
  }

  pick(entry, cx) {
    this.picked = true;
    if (this.selKey === entry.fk) {
      this.select(null);
    } else {
      this.select(entry);
      this.loadDiff(cx);
    }
    cx.notify();
  }

  loadDiff(cx) {
    const entry = this.selKey ? this.fileBy.get(this.selKey) : null;
    const target = this.target;
    if (!entry || !target) return;
    const fk = this.selKey;
    const token = (this.token ?? 0) + 1;
    this.token = token;
    cx.spawn(async (cx) => {
      let diff;
      try {
        const res = await PX.fetchFileDiff(target, entry.ws.workspace_id, entry.f.depot_path, 1500);
        const filePath = entry.f.rel_path || entry.f.depot_path;
        const built = PX.buildUnifiedRows(res.lines, filePath);
        const sizes = built.rows.map((r) => (r.kind === "@" ? 24 : 21));
        diff = {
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
    }
  }

  itemMenu(key) {
    const show = (items) => openOverlay({
      mod: MOD, kind: "popup", width: 260, height: items.length * 29 + 10, props: { menu: items },
    });
    if (key.startsWith("ws:")) {
      const ws = this.wsBy.get(key.slice(3));
      if (ws) show([
        { label: `Copy client (${ws.p4client})`, text: ws.p4client },
        { label: "Copy root path", text: ws.root_path },
      ]);
      return;
    }
    if (key.startsWith("cl:")) {
      const hit = this.clBy.get(key.slice(3));
      if (hit) {
        const items = [];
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
            selection: selectionPayload(hit, this.target),
          });
        }
        items.push(
          { label: "Copy depot path", text: hit.f.depot_path },
          ...(hit.f.local_path ? [{ label: "Copy local path", text: hit.f.local_path }] : []),
          { label: `Copy client (${hit.ws.p4client})`, text: hit.ws.p4client },
        );
        show(items);
      }
    }
  }

  // Keyboard: ↑/↓ (k/j) across files, Home/End first/last, ←/→ (h/l) fold/unfold,
  // a/A next/prev alert file, [/] (p/n) prev/next diff hunk, f cycle filter preset,
  // c toggle CVD, Esc close diff or clear filters, Enter wide diff, r refresh.
  key(e, cx) {
    if (e.modifiers?.control || e.modifiers?.alt || e.modifiers?.platform) return;
    if (e.key === "A" || (e.key === "a" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.command("prev_alert", cx);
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
    if (c === "expand") {
      if (this.selKey) this.expand();
      return;
    }
    if (c === "escape") {
      if (this.selKey) {
        this.picked = true;
        this.select(null);
        cx.notify();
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

    const files = this.rows.map((r, i) => [r, i]).filter(([r]) => r.kind === "file");
    if (c === "next" || c === "prev" || c === "first" || c === "last") {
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

    const lockTip = f.other_lock
      ? "Locked by another user"
      : f.our_lock
        ? "Locked by you"
        : `Exclusive checkout (+l · ${f.file_type || "file"})`;

    const tip = [
      f.depot_path,
      `${f.action} · ${f.file_type || "?"} · have #${f.have_rev ?? "–"} · head #${f.head_rev ?? "–"}`,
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
    if (this.diff.loading) {
      return v_flex().p(14).gap(6)
        .child(h_flex().gap(8).items_center()
          .child(svg(PX.icon("spinner")).size(13).spin(900).text_color(t.ansi4))
          .child(div().text_size(11.5).font_semibold().text_color(t.foreground).child("Loading diff…")))
        .child(div().text_size(10.5).text_color(t.dim).truncate().child(sel.f.depot_path));
    }

    const f = sel.f;
    const outdated = isOutdated(f);
    const flags = [];
    if (f.exclusive) flags.push("Exclusive (+l)");
    if (f.our_lock) flags.push("Locked by you");
    if (f.other_lock) flags.push("Locked by another user");
    if (outdated) flags.push(`Outdated (have #${f.have_rev} < head #${f.head_rev})`);
    if (f.unresolved) flags.push("Needs resolve");
    if ((f.overlaps?.length ?? 0) > 0) flags.push(`Overlaps: ${f.overlaps.join(", ")}`);

    const isDiffErr = Boolean(this.diff.error || this.diff.note?.startsWith("Cannot load"));
    const headline = this.diff.isBinary
      ? "Binary file — text diff unavailable"
      : (this.diff.note || "No content changes against have revision");
    const statusIcon = this.diff.isBinary ? "lock" : (isDiffErr ? "alert" : "perforce");
    const statusColor = isDiffErr ? t.ansi1 : t.dim;

    return v_flex().p(12).gap(8)
      .child(h_flex().gap(6).items_center()
        .child(svg(PX.icon(statusIcon)).size(13).flex_none().text_color(statusColor))
        .child(div().flex_1().min_w(0).truncate().text_size(11.5).font_semibold().text_color(t.foreground).child(headline)))
      .child(v_flex().px(10).py(8).gap(4).rounded(6).bg(t.raised).border_1().border_color(t.border).text_size(10.5)
        .child(h_flex().gap(8).items_center()
          .child(div().text_color(t.muted).child(`Action: ${f.action}`))
          .child(div().text_color(t.dim).child("·"))
          .child(div().text_color(t.muted).child(`Type: ${f.file_type || "unknown"}`))
          .child(div().text_color(t.dim).child("·"))
          .child(div().text_color(t.muted).child(`have #${f.have_rev ?? "–"} / head #${f.head_rev ?? "–"}`)))
        .when(flags.length > 0, (e) => e.child(div().text_color(t.ansi3).truncate().child(flags.join(" · "))))
        .child(div().text_color(t.dim).truncate().tooltip(f.depot_path).child(f.depot_path)));
  }

  render(cx) {
    this.pullSharedPrefs();
    const activeSpace = spaces().find((s) => s.active) ?? null;
    const nextTarget = PX.activeTarget(activeSpace, this.target);
    const nextHost = PX.hostKey(nextTarget?.on ?? null);
    const hostChanged = this.host === null || nextHost !== this.host;
    if (!hostChanged) {
      this.syncSpaceContext(activeSpace, nextTarget);
    }
    const idle = !this.busy && Date.now() - this.lastPoll;
    if (
      this.isShown() &&
      (
        !this.visible ||
        hostChanged ||
        (!this.loaded && idle > 2000) ||
        (this.isActive() && idle > POLL_MS)
      )
    ) {
      this.tick(cx, false);
    }

    const t = theme();
    const c = PX.palette(settings().dark !== false, this.cvd ? "cvd" : "default");
    const workspaces = this.tree?.workspaces ?? [];
    const overlaps = this.tree?.active_overlaps ?? [];
    const approvals = this.tree?.pending_approvals ?? [];
    const totalFiles = workspaces.reduce((acc, w) => acc + (w.opened_total ?? 0), 0);
    const sel = this.selKey ? this.fileBy.get(this.selKey) : null;
    const activeFilters = this.hasActiveFilters();
    const showWsStrip = this.loaded && workspaces.length > 1;
    const showFacetStrip = this.loaded && (totalFiles > 0 || activeFilters);
    const actionErr = shared(ACTION_ERROR);
    const actionErrorMsg = actionErr?.message ? String(actionErr.message) : null;
    if ((actionErr?.at ?? 0) !== this.lastActionErrorAt) {
      this.lastActionErrorAt = actionErr?.at ?? 0;
    }
    const alerts = this.renderAlerts(overlaps, approvals, t);
    const alertOverhead = alerts ? alerts.height : 0;
    const diffHeaderOverhead = sel ? 32 : 0;
    const diffNoteOverhead = sel && this.diff.note && this.diff.rows.length > 0 ? 24 : 0;

    const overhead = 40
      + (showWsStrip ? 28 : 0)
      + (showFacetStrip ? 28 : 0)
      + (this.error ? 28 : 0)
      + (actionErrorMsg ? 28 : 0)
      + alertOverhead
      + diffHeaderOverhead
      + diffNoteOverhead;
    const avail = Math.max(200, this.size.height - overhead);
    const listContent = this.sizes.reduce((a, b) => a + b, 0) + 8;
    const splitRatio = this.tallDiff ? 0.26 : 0.45;
    const minList = this.tallDiff ? 84 : 110;
    const listH = sel ? Math.max(minList, Math.min(listContent, Math.max(minList + 12, Math.round(avail * splitRatio)))) : null;

    const selAdded = this.diff.added || sel?.f?.added || 0;
    const selDeleted = this.diff.deleted || sel?.f?.deleted || 0;
    const selName = sel ? (sel.f.rel_path || sel.f.depot_path).split("/").pop() : "";
    const hunkCount = this.diff.hunkIndices.length;
    const hunkPos = hunkCount > 0 ? Math.max(1, this.diff.hunkCursor + 1) : 0;
    const allFolded = this.allCollapsed();
    const spinning = this.manual || (this.busy && !this.loaded);
    const counts = this.filterCounts;
    const nonWsFilterActive = this.kindFilter.size > 0 || this.statusFilter.size > 0 || this.actionFilter.size > 0;
    const showActionEdit = counts.action.edit > 0 || this.actionFilter.has("edit");
    const showActionAdd = counts.action.add > 0 || this.actionFilter.has("add");
    const showActionDelete = counts.action.delete > 0 || this.actionFilter.has("delete");
    const showActionMove = counts.action.move > 0 || this.actionFilter.has("move");
    const hasActionPills = showActionEdit || showActionAdd || showActionDelete || showActionMove;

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
        .when(meta.hasOverlaps, (e) => e.child(div().size(5).flex_none().rounded(3).bg(t.ansi1)))
        .child(ws.name)
        .child(div().text_size(9.5).text_color(on ? t.muted : t.dim).child(String(countNum)));
    };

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

    return v_flex().id("perforce-sidecar").size_full().min_h(0).rounded(10).overflow_hidden()
      .bg(t.background).border_1().border_color(t.border).text_color(t.foreground).text_size(12.5)
      .on_size_change((size, cx) => { this.size = size; cx.notify(); })
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      // Header (40px)
      .child(h_flex().h(40).flex_none().px(10).gap(6).items_center().border_b(1).border_color(t.border)
        .child(svg(PX.icon("perforce")).size(14).flex_none().text_color(t.ansi4))
        .child(div().flex_none().font_semibold().text_size(12.5).child("P4 Sidecar"))
        .when(Boolean(this.host), (e) => e.child(div().flex_none().px(5).py(1).rounded(4).bg(t.ansi4 + "20").text_size(10).font_semibold().text_color(t.ansi4).child(this.host)))
        .when(this.loaded, (e) => e.child(div().flex_none().px(5).py(1).rounded(4).bg(t.raised).text_size(10).text_color(t.muted)
          .child(`${workspaces.length} ws · ${totalFiles}f`)))
        .child(div().flex_1())
        .when(workspaces.length > 0, (e) => e.child(
          this.iconButton(
            "px-fold-all",
            allFolded ? "unfold" : "fold",
            allFolded ? "Expand all workspaces and changelists" : "Collapse all workspaces",
            (_e, cx) => this.toggleAllFold(cx),
            t,
          )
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
        )))
      // Workspace Filter Strip (28px, shown when >1 workspaces)
      .when(showWsStrip, (e) => e.child(
        h_flex().id("px-ws-strip").h(28).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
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
          )
      ))
      // Facet Filter Strip (28px, Status + CL Kind + Action + pinned Reset)
      .when(showFacetStrip, (e) => e.child(
        h_flex().id("px-facet-strip").h(28).flex_none().px(8).gap(4).items_center().border_b(1).border_color(t.border).bg(t.raised)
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
          ))
      ))
      // Error banner
      .when(Boolean(this.error), (e) => e.child(
        h_flex().flex_none().px(10).py(5).gap(6).items_center().border_b(1).border_color(t.border).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(this.error).child(this.error))
      ))
      // Action error banner (e.g. external review tool launch failure)
      .when(Boolean(actionErrorMsg), (e) => e.child(
        h_flex().flex_none().px(10).py(5).gap(6).items_center().border_b(1).border_color(t.border).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11)
          .child(svg(PX.icon("alert")).size(12).flex_none())
          .child(div().flex_1().min_w(0).truncate().tooltip(actionErrorMsg).child(actionErrorMsg))
          .child(this.iconButton(
            "px-dismiss-action-error",
            "x",
            "Dismiss error",
            (_e, cx) => { setShared(ACTION_ERROR, null); this.lastActionErrorAt = 0; cx.notify(); },
            t,
            { size: 18, iconSize: 11 },
          ))
      ))
      // Consolidated collapsible alert strip (overlaps + policy gates)
      .when(Boolean(alerts), (e) => e.child(alerts.el))
      // Collapsible Workspace -> CL -> File tree
      .child(div().relative().min_h(0).border_b(sel ? 1 : 0).border_color(t.border)
        .when(listH !== null, (e) => e.h(listH).flex_none())
        .when(listH === null, (e) => e.flex_1())
        .when(this.rows.length > 0, (e) => e
          .child(v_virtual_list(
            "px-tree",
            this.rows.length,
            this.sizes,
            (i) => {
              const r = this.rows[i];
              if (r.kind === "ws") return `ws:${r.ws.workspace_id}`;
              if (r.kind === "cl") return `cl:${r.ws.workspace_id}\0${r.cl.change}`;
              return `f:${r.fk}`;
            },
            (range) => this.rows.slice(range.start, range.end).map((r) => {
              if (r.kind === "ws") return this.wsRow(r, t);
              if (r.kind === "cl") return this.clRow(r, t);
              return this.fileRow(r, t, c);
            })
          )
            .track_scroll(this.scroll)
            .on_item_click((key, cx) => this.itemClick(key, cx))
            .on_item_secondary_click((key) => this.itemMenu(key))
            .size_full())
          .child(Scrollbar.vertical("px-tree").absolute().inset_0()))
        .when(!this.rows.length && !this.error, (e) => e.child(this.renderTreeEmpty(t))))
      // Inline unified diff viewer (bottom half)
      .when(Boolean(sel), (e) => e
        .child(h_flex().h(32).flex_none().pl(10).pr(6).gap(5).items_center().border_b(1).border_color(t.border).bg(t.raised)
          .child(PX.actionBadge(sel.f.action, t))
          .child(div().flex_none().px(5).py(0.5).rounded(4).bg(t.background).border_1().border_color(t.border).text_size(10).text_color(t.muted).child(sel.ws.name))
          .child(div().flex_1().min_w(0).truncate().text_size(11.5).font_semibold().tooltip(`${sel.ws.p4client}\n${sel.f.depot_path}`).child(selName))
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
          .child(this.iconButton("px-close-diff", "x", "Close inline diff (Esc)", (_e, cx) => { this.picked = true; this.select(null); cx.notify(); }, t)))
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
        }));
  }
}
