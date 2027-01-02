// Wide diff pane for the file selected in perforce-sidecar (props: { view: "diff", space }).
// Follows shared("perforce-sidecar.selection") across ALL registered workspaces. Strictly read-only.
import { div, svg } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import { spaces, panes, theme, settings, window, shared, setShared, props, openOverlay } from "herdr";
import * as PX from "./px.js";
import * as Recent from "./recent.js";

const REFRESH_MS = 15000;
const ERROR_RETRY_MS = 4000;
const LIMIT = 5000;
const MODE_KEY = "px-sidecar-diff-mode";
const CVD_KEY = "px-sidecar-cvd";
const PREFS = "perforce-sidecar.prefs";
const DIFF_CACHE = PX.DIFF_CACHE ?? "perforce-sidecar.diff-cache";
const NAV_STATE = "perforce-sidecar.nav";
const NAV_REQUEST = "perforce-sidecar.nav-request";
const HUNK_ROW_H = 24;
const CODE_ROW_H = 21;
const { MOD, SELECTION } = PX;

const EMPTY_DATA = Object.freeze({
  rows: [],
  sizes: [],
  hunkIndices: [],
  hunkCount: 0,
  added: 0,
  deleted: 0,
  width: 300,
});

const selKey = (sel) => {
  if (!sel) return null;
  const b = sel.diffBasis;
  const basisPart = b
    ? `${b.mode ?? ""}:${b.sinceMarker ? `marker:${b.markerStartedAtMs ?? ""}` : `${b.turnId ?? ""}:${b.fromTurn ?? ""}:${b.toTurn ?? ""}:${b.sinceMs ?? ""}`}`
    : "";
  return `${sel.on ?? ""}|${sel.workspaceId}|${sel.depot ?? ""}|${sel.rel ?? ""}|${sel.shelvedCl ?? ""}|${basisPart}`;
};

function readPref(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function writePref(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Ignore storage failures in restricted contexts.
  }
}

function splitPath(relPath) {
  const clean = String(relPath || "");
  const slash = clean.lastIndexOf("/");
  if (slash < 0) return { dir: "", name: clean };
  return { dir: clean.slice(0, slash + 1), name: clean.slice(slash + 1) };
}

function firstLine(text) {
  return String(text || "").split(/\r?\n/).map((s) => s.trim()).find(Boolean) || "";
}

export class DiffPane {
  init(cx) {
    this.selKey = null;
    this.meta = null;
    this.rawLines = [];
    this.filePath = "";
    this.unified = null;
    this.split = null;
    this.note = null;
    this.error = null;
    this.added = 0;
    this.deleted = 0;
    this.loading = false;
    this.refreshing = false;
    this.last = 0;
    this.hunkCursor = -1;
    this.basisOverride = null;
    this.basisCache = new Map();
    this.navNonce = 0;

    this.viewMode = readPref(MODE_KEY) === "split" ? "split" : "unified";
    const prefs = shared(PREFS);
    this.cvd = typeof prefs?.cvd === "boolean"
      ? prefs.cvd
      : prefs?.palette === "cvd"
        ? true
        : prefs?.palette === "default"
          ? false
          : readPref(CVD_KEY) === "1";

    this.handle = cx.focus_handle();
    this.scroll = VirtualListScrollHandle.new();

    cx.timer.every(1200, (cx) => {
      const interval = this.error ? ERROR_RETRY_MS : REFRESH_MS;
      if (this.selKey && this.shown() && !this.refreshing && Date.now() - this.last >= interval) {
        this.load(cx);
      }
    });
  }

  hostKey() {
    const p = props();
    if (p && p.on !== undefined) return PX.hostKey(p.on);
    const sp = spaces().find((s) => s.id === p?.space);
    return PX.hostKey(sp?.machine ?? null);
  }

  target() {
    const all = shared(SELECTION);
    if (!all) return null;
    if (all.byHost && typeof all.byHost === "object") {
      return all.byHost[this.hostKey()] ?? null;
    }
    const spaceId = props()?.space;
    return (spaceId && all[spaceId]) || null;
  }

  isCvd() {
    const prefs = shared(PREFS);
    if (prefs) {
      if (typeof prefs.cvd === "boolean") {
        this.cvd = prefs.cvd;
        return prefs.cvd;
      }
      if (prefs.palette === "cvd" || prefs.palette === "default") {
        this.cvd = prefs.palette === "cvd";
        return this.cvd;
      }
    }
    return this.cvd;
  }

  shown() {
    const space = spaces().find((s) => s.active);
    if (!space || space.id !== props()?.space || window()?.active === false) return false;
    const tab = space.tabs?.find((x) => x.active)?.id;
    return panes().some((p) => p.tab === tab && p.mod === MOD);
  }

  buildModeData(mode) {
    if (!this.rawLines.length) return EMPTY_DATA;
    let built;
    if (mode === "split") {
      if (typeof PX.buildSplitRowsFromUnified === "function") {
        if (!this.unified) this.unified = this.buildModeData("unified");
        built = PX.buildSplitRowsFromUnified(this.unified);
      } else {
        built = PX.buildSplitRows(this.rawLines, this.filePath);
      }
    } else {
      built = PX.buildUnifiedRows(this.rawLines, this.filePath);
    }
    const sizes = built.rows.map((r) => (r.kind === "@" ? HUNK_ROW_H : CODE_ROW_H));
    const width = mode === "split"
      ? PX.splitDiffWidth(built.rows, 72)
      : PX.diffWidth(built.rows, 130);
    return { ...built, sizes, width };
  }

  activeData() {
    if (this.viewMode === "split") {
      if (!this.split) this.split = this.buildModeData("split");
      return this.split;
    }
    if (!this.unified) this.unified = this.buildModeData("unified");
    return this.unified;
  }

  syncHunkCursor(active) {
    if (active.hunkCount <= 0) {
      this.hunkCursor = -1;
    } else if (this.hunkCursor < 0) {
      this.hunkCursor = 0;
    } else if (this.hunkCursor >= active.hunkCount) {
      this.hunkCursor = active.hunkCount - 1;
    }
  }

  setViewMode(mode, cx) {
    this.handle.focus();
    const next = mode === "split" ? "split" : "unified";
    if (this.viewMode === next) return;
    this.viewMode = next;
    writePref(MODE_KEY, next);
    const active = this.activeData();
    this.syncHunkCursor(active);
    if (this.hunkCursor >= 0 && active.hunkIndices[this.hunkCursor] !== undefined) {
      this.scroll.scroll_to_item(active.hunkIndices[this.hunkCursor], "center");
    }
    cx.notify();
  }

  toggleCvd(cx) {
    this.handle.focus();
    const next = !this.isCvd();
    this.cvd = next;
    writePref(CVD_KEY, next ? "1" : "0");
    setShared(PREFS, { ...(shared(PREFS) ?? {}), cvd: next, palette: next ? "cvd" : "default" });
    cx.notify();
  }

  jumpHunk(delta, cx) {
    this.handle.focus();
    const active = this.activeData();
    const indices = active.hunkIndices;
    if (!indices.length) return;
    const count = indices.length;
    const base = this.hunkCursor < 0 ? (delta >= 0 ? -1 : 0) : this.hunkCursor;
    this.hunkCursor = ((base + delta) % count + count) % count;
    this.scroll.scroll_to_item(indices[this.hunkCursor], "center");
    cx.notify();
  }

  hasRecentBasis(sel) {
    const b = sel?.diffBasis;
    return Boolean(b && (b.sinceMarker || b.turnId != null || b.fromTurn != null || b.sinceMs != null));
  }

  effectiveBasisMode(sel) {
    if (!this.hasRecentBasis(sel)) return "p4_have";
    if (this.basisOverride === "p4_have" || this.basisOverride === "recent") {
      return this.basisOverride;
    }
    return sel.diffBasis.mode === "p4_have" ? "p4_have" : "recent";
  }

  setBasisMode(mode, cx) {
    this.handle.focus();
    const sel = this.target();
    if (!this.hasRecentBasis(sel)) return;
    const next = mode === "p4_have" ? "p4_have" : "recent";
    if (this.effectiveBasisMode(sel) === next) return;
    this.basisOverride = next;
    const cached = this.basisCache?.get(next);
    if (cached) {
      this.applyDiffResult(cached, sel);
    } else {
      this.rawLines = [];
      this.unified = null;
      this.split = null;
      this.note = null;
      this.error = null;
      this.hunkCursor = -1;
    }
    this.load(cx, true);
    cx.notify();
  }

  toggleBasisMode(cx) {
    const sel = this.target();
    if (!this.hasRecentBasis(sel)) return;
    const cur = this.effectiveBasisMode(sel);
    this.setBasisMode(cur === "p4_have" ? "recent" : "p4_have", cx);
  }

  refresh(cx) {
    this.handle.focus();
    this.load(cx, true);
  }

  navState() {
    const all = shared(NAV_STATE);
    if (!all || typeof all !== "object") return null;
    if (all.byHost && typeof all.byHost === "object") {
      return all.byHost[this.hostKey()] ?? null;
    }
    return null;
  }

  requestNav(action, cx) {
    this.handle.focus();
    const hk = this.hostKey();
    const now = Date.now();
    this.navNonce = Math.max(now, (this.navNonce ?? 0) + 1);
    setShared(NAV_REQUEST, {
      hostKey: hk,
      host: hk,
      action,
      nonce: this.navNonce,
      at: now,
    });
    cx?.notify?.();
  }

  openShortcutsOverlay() {
    if (typeof openOverlay !== "function") return;
    const menu = [
      { header: true, label: "Navigation" },
      { label: "Previous / next hunk", shortcut: "[ / ] · p / n" },
      { label: "Next / previous file", shortcut: "j / k" },
      { label: "Older / newer turn", shortcut: ", / ." },
      { label: "Jump to latest turn", shortcut: "0" },
      { header: true, label: "Diff & Review" },
      { label: "Toggle diff basis (Turn / Tracked / Range vs P4 Have)", shortcut: "d" },
      { label: "Unified / Split view", shortcut: "u / s" },
      { label: "Mark / unmark file reviewed", shortcut: "v" },
      { header: true, label: "Display & Refresh" },
      { label: "Toggle CVD palette", shortcut: "c" },
      { label: "Refresh diff", shortcut: "r" },
      { label: "Keyboard shortcuts", shortcut: "?" },
    ];
    const headerCount = menu.filter((m) => m.header).length;
    const rowCount = menu.length - headerCount;
    openOverlay({
      mod: MOD,
      kind: "popup",
      width: 300,
      height: headerCount * 24 + rowCount * 25 + 16,
      props: { menu },
    });
  }

  key(e, cx) {
    if (e.modifiers?.control || e.modifiers?.alt || e.modifiers?.platform) return;
    if (e.key === "?" || (e.key === "/" && e.modifiers?.shift)) {
      cx.stop_propagation();
      this.openShortcutsOverlay();
      return;
    }
    switch (e.key) {
      case "[":
      case "p":
        cx.stop_propagation();
        this.jumpHunk(-1, cx);
        break;
      case "]":
      case "n":
        cx.stop_propagation();
        this.jumpHunk(1, cx);
        break;
      case "j": {
        cx.stop_propagation();
        const nav = this.navState();
        if (!nav || nav.canNext !== false) this.requestNav("next", cx);
        break;
      }
      case "k": {
        cx.stop_propagation();
        const nav = this.navState();
        if (!nav || nav.canPrev !== false) this.requestNav("prev", cx);
        break;
      }
      case "v": {
        cx.stop_propagation();
        const nav = this.navState();
        if (nav && nav.mode && nav.mode !== "all") {
          this.requestNav("toggle_reviewed", cx);
        }
        break;
      }
      case "u":
        cx.stop_propagation();
        this.setViewMode("unified", cx);
        break;
      case "s":
        cx.stop_propagation();
        this.setViewMode("split", cx);
        break;
      case "d":
        cx.stop_propagation();
        this.toggleBasisMode(cx);
        break;
      case "c":
        cx.stop_propagation();
        this.toggleCvd(cx);
        break;
      case "r":
        cx.stop_propagation();
        this.refresh(cx);
        break;
      case ",": {
        cx.stop_propagation();
        const nav = this.navState();
        if (nav?.canOlderTurn) this.requestNav("older_turn", cx);
        break;
      }
      case ".": {
        cx.stop_propagation();
        const nav = this.navState();
        if (nav?.canNewerTurn) this.requestNav("newer_turn", cx);
        break;
      }
      case "0": {
        cx.stop_propagation();
        const nav = this.navState();
        if (nav && (nav.isHistoricalTurn || nav.isRange)) this.requestNav("latest_turn", cx);
        break;
      }
    }
  }

  resetSelection() {
    this.token = (this.token ?? 0) + 1;
    this.meta = null;
    this.rawLines = [];
    this.filePath = "";
    this.unified = null;
    this.split = null;
    this.note = null;
    this.error = null;
    this.added = 0;
    this.deleted = 0;
    this.hunkCursor = -1;
    this.basisOverride = null;
    if (this.basisCache) this.basisCache.clear();
    else this.basisCache = new Map();
    this.loading = false;
    this.refreshing = false;
  }

  applyDiffResult(res, sel) {
    const rawLines = Array.isArray(res?.lines) ? res.lines : [];
    const nextPath = res?.rel_path || res?.depot_path || sel?.rel || sel?.depot || "";
    const sameContent =
      !this.error &&
      this.filePath === nextPath &&
      this.note === (res?.note ?? null) &&
      PX.linesEqual(this.rawLines, rawLines);

    this.meta = res;
    this.rawLines = rawLines;
    this.filePath = nextPath;
    if (!sameContent) {
      this.unified = null;
      this.split = null;
    }
    this.note = res?.note ?? null;
    this.error = null;
    this.added = res?.added ?? 0;
    this.deleted = res?.deleted ?? 0;
    this.loading = false;
    this.refreshing = false;

    const active = this.activeData();
    this.syncHunkCursor(active);
  }

  lookupSharedDiffCache(sel, basisArg) {
    const cache = shared(DIFF_CACHE);
    const entries = cache && typeof cache === "object" ? cache.entries : null;
    if (!entries || typeof entries !== "object") return null;
    const hk = PX.hostKey(sel.on ?? null);
    const cacheKey = PX.makeDiffCacheKey(
      hk,
      sel.workspaceId,
      sel.depot ?? null,
      sel.rel ?? null,
      sel.shelvedCl ?? null,
      basisArg,
    );
    const hit = entries[cacheKey];
    if (!hit || !hit.res) return null;
    if (Date.now() - (hit.at ?? 0) >= REFRESH_MS) return null;
    // If panel truncated at 1500 lines, let wide DiffPane fetch full 5000 lines from px
    if (hit.res.truncated && (hit.limit ?? 1500) < LIMIT) return null;
    return hit.res;
  }

  load(cx, manual = false) {
    const sel = this.target();
    const key = selKey(sel);
    this.last = Date.now();
    if (!sel) return;

    const effBasis = this.effectiveBasisMode(sel);
    const useRecent = this.hasRecentBasis(sel) && effBasis !== "p4_have";
    let basisArg = null;
    if (useRecent) {
      basisArg = sel.diffBasis.sinceMarker
        ? {
            sinceMarker: true,
            markerStartedAtMs: sel.diffBasis.markerStartedAtMs ?? null,
            relPath: sel.diffBasis.relPath || sel.rel || null,
          }
        : sel.diffBasis.fromTurn != null
          ? {
              fromTurn: sel.diffBasis.fromTurn,
              ...(sel.diffBasis.toTurn != null ? { toTurn: sel.diffBasis.toTurn } : {}),
              relPath: sel.diffBasis.relPath || sel.rel || null,
            }
          : {
              sinceTurn: sel.diffBasis.turnId ?? null,
              sinceMs: sel.diffBasis.sinceMs ?? null,
              relPath: sel.diffBasis.relPath || sel.rel || null,
            };
    } else if (!sel.depot && sel.rel) {
      basisArg = { relPath: sel.rel };
    }

    // Fast path: reuse diff already fetched or inlined by panel.js via shared cache (ZERO duplicate subprocess!)
    if (!manual) {
      const sharedHit = this.lookupSharedDiffCache(sel, basisArg);
      if (sharedHit) {
        this.token = (this.token ?? 0) + 1;
        this.basisCache?.set(effBasis, sharedHit);
        this.applyDiffResult(sharedHit, sel);
        return;
      }
    }

    const token = (this.token ?? 0) + 1;
    this.token = token;
    this.loading = !this.rawLines.length && !this.note && !this.error;
    this.refreshing = true;
    if (manual) cx.notify();

    cx.spawn(async (cx) => {
      let meta = null;
      let error = null;
      try {
        meta = basisArg
          ? await PX.fetchFileDiff(
              { cwd: sel.cwd, on: sel.on ?? null },
              sel.workspaceId,
              sel.depot ?? null,
              LIMIT,
              sel.shelvedCl ?? null,
              basisArg,
            )
          : await PX.fetchFileDiff(
              { cwd: sel.cwd, on: sel.on ?? null },
              sel.workspaceId,
              sel.depot,
              LIMIT,
              sel.shelvedCl ?? null,
            );
      } catch (e) {
        error = `Cannot load diff: ${PX.explain(e?.message ?? e)}`;
      }
      if (this.token !== token || this.selKey !== key) return;

      if (error) {
        this.meta = null;
        this.rawLines = [];
        this.filePath = sel.rel || sel.depot || "";
        this.unified = null;
        this.split = null;
        this.note = null;
        this.error = error;
        this.added = 0;
        this.deleted = 0;
        this.loading = false;
        this.refreshing = false;
        this.hunkCursor = -1;
      } else {
        this.basisCache?.set(effBasis, meta);
        this.applyDiffResult(meta, sel);
      }
      cx.notify();
    });
  }

  renderHeader(sel, info, t, c) {
    const {
      action, cl, haveRev, headRev, outdated, hasLock, exclusive, ourLock, otherLock,
      overlaps, unresolved, rel, added, deleted, isOpened,
    } = info;
    const { dir, name } = splitPath(rel);
    const wsName = sel?.workspaceName ?? this.meta?.workspace_name ?? "";
    const client = sel?.client ?? this.meta?.p4client ?? "";
    const wsLabel = wsName && client ? `${wsName} · ${client}` : wsName || client;
    const lockColor = otherLock ? t.ansi1 : t.ansi3;
    const lockTip = otherLock
      ? "Locked by another user"
      : exclusive && ourLock
        ? "Locked by you (+l exclusive)"
        : ourLock
          ? "Locked by you"
          : "Exclusive checkout (+l)";

    return h_flex().h(38).flex_none().px(12).gap(8).items_center().border_b(1).border_color(t.border)
      .when(!sel, (e) => e
        .child(svg(PX.icon("perforce")).size(14).flex_none().text_color(t.dim))
        .child(div().flex_1().min_w(0).truncate().text_size(12.5).font_semibold().text_color(t.muted).child("P4 Sidecar Diff")))
      .when(Boolean(sel), (e) => e
        .child(PX.actionBadge(action, t))
        .when(Boolean(wsLabel), (el) => el.child(
          div().id("pxd-ws-pill").flex_none().px(6).py(1).rounded(4).border_1().border_color(t.border).bg(t.raised)
            .text_size(10.5).text_color(t.muted).tooltip(`Workspace: ${wsName}\nClient: ${client}`)
            .on_click(() => this.handle.focus())
            .child(wsLabel)
        ))
        .child(h_flex().id("pxd-path").flex_1().min_w(0).overflow_hidden().items_center().tooltip(sel.depot ?? rel)
          .on_click(() => this.handle.focus())
          .when(Boolean(dir), (el) => el.child(
            div().min_w(0).flex_shrink(1).truncate().text_ellipsis_start().text_size(12).text_color(t.dim).child(dir)
          ))
          .child(
            div().min_w(0)
              .when(Boolean(dir), (el) => el.flex_shrink(0).max_w(220))
              .when(!dir, (el) => el.flex_1())
              .truncate().text_size(12.5).font_semibold()
              .text_color(action.includes("delete") ? t.muted : t.foreground)
              .child(name)
          ))
        .when(!isOpened, (el) => el.child(
          div().flex_none().px(6).py(1).rounded(4).bg(t.ansi3 + "22").text_size(10.5).font_semibold().text_color(t.ansi3)
            .tooltip("Tracked via local edit hook (not opened in Perforce)")
            .child("Unopened (local)")
        ))
        .when(isOpened, (el) => el.child(
          h_flex().flex_none().gap(5).items_center().text_size(11).text_color(t.dim)
            .child(div().flex_none().child(cl === "default" ? "default" : `CL #${cl}`))
            .when(sel?.clKind === "review", (r) => r.child(
              div().id("pxd-header-review-badge").flex_none().px(5).py(1).rounded(4)
                .bg(t.ansi5 + "22").text_size(10).font_semibold().text_color(t.ansi5)
                .tooltip("Review changelist")
                .child("Review")
            ))
            .child(div().flex_none().child("·"))
            .child(div().flex_none().child(`have #${haveRev ?? "–"} · head #${headRev ?? "–"}`))
            .when(outdated, (o) => o.child(
              div().flex_none().tooltip(`Out of date: have #${haveRev}, head #${headRev}`)
                .child(svg(PX.icon("outdated")).size(12).text_color(t.ansi3))
            ))
        ))
        .when(Boolean(unresolved), (el) => el.child(
          div().flex_none().tooltip("Needs resolve").child(svg(PX.icon("alert")).size(12).text_color(t.ansi1))
        ))
        .when(hasLock, (el) => el.child(
          h_flex().flex_none().gap(3).px(5).py(1).rounded(4).items_center()
            .bg(lockColor + "22").text_size(10).font_semibold().text_color(lockColor).tooltip(lockTip)
            .child(svg(PX.icon("lock")).size(11))
            .when(exclusive, (x) => x.child("+l"))
        ))
        .when(overlaps.length > 0, (el) => el.child(
          h_flex().flex_none().gap(3).px(5).py(1).rounded(4).items_center()
            .bg(t.ansi1 + "22").text_size(10.5).font_semibold().text_color(t.ansi1)
            .tooltip(`Overlaps with: ${overlaps.join(", ")}`)
            .child(svg(PX.icon("users")).size(12))
            .child(String(overlaps.length))
        ))
        .when(added > 0 || deleted > 0, (el) => el.child(
          h_flex().flex_none().gap(6).items_center()
            .children(PX.statChips(added, deleted, t, c))
            .child(PX.diffStatBar(added, deleted, t, c))
        )));
  }

  renderToolbar(sel, info, active, t, c, cvd) {
    const isUnified = this.viewMode === "unified";
    const hasBasis = this.hasRecentBasis(sel);
    const recentBasisActive = hasBasis && this.effectiveBasisMode(sel) !== "p4_have";
    const basisLabel = sel?.diffBasis?.label
      || (sel?.diffBasis?.turnId != null ? `Turn #${sel.diffBasis.turnId}` : "Recent");
    const altBasisLabel = info.isOpened ? "P4 Have" : "Full File";
    const altBasisTip = info.isOpened
      ? "Show full diff against P4 have revision (d)"
      : "Show full file contents (d)";
    const clDescFull = String(sel?.clDesc ?? "").trim();
    const clDescSummary = firstLine(clDescFull);
    const leftText = !sel
      ? "Shortcuts: [ / ] hunks · j / k files · d basis · u / s view · v reviewed · ? help"
      : clDescSummary || (!info.isOpened ? "Unopened (local)" : info.cl === "default" ? "Default changelist" : `CL #${info.cl} (no description)`);
    const leftTip = sel ? (clDescFull || leftText) : leftText;
    const hunkCount = active.hunkCount;
    const hunkNum = hunkCount > 0 ? Math.max(1, this.hunkCursor + 1) : 0;
    const spinning = this.loading || this.refreshing;
    const nav = this.navState();
    const showTurnNav = Boolean(
      nav &&
      nav.mode === "last-turn" &&
      nav.turnLabel &&
      (nav.canOlderTurn || nav.canNewerTurn || nav.isHistoricalTurn || nav.isRange)
    );
    const showFileNav = Boolean(nav && nav.total > 1);
    const showReviewedToggle = Boolean(nav && nav.mode && nav.mode !== "all");
    const rawIdx = nav && nav.index != null && nav.index !== "" ? Number(nav.index) : -1;
    const hasValidIndex = Boolean(nav && Number.isFinite(rawIdx) && rawIdx >= 0 && rawIdx < nav.total);
    const fileNavLabel = showFileNav
      ? (hasValidIndex ? `File ${rawIdx + 1}/${nav.total}` : `${nav.total} files`)
      : "";
    const canPrev = showFileNav
      ? (nav.canPrev !== undefined ? Boolean(nav.canPrev) : (!hasValidIndex || rawIdx > 0))
      : false;
    const canNext = showFileNav
      ? (nav.canNext !== undefined ? Boolean(nav.canNext) : (!hasValidIndex || rawIdx < nav.total - 1))
      : false;
    const reviewedLabel = showReviewedToggle && nav.reviewedCount != null && nav.total > 0
      ? (nav.reviewed ? `Reviewed ${nav.reviewedCount}/${nav.total}` : `Mark reviewed (${nav.reviewedCount}/${nav.total})`)
      : "Reviewed";

    const segBtn = (id, activeBtn, iconName, label, tip, onClick) =>
      h_flex().id(id).h(20).px(6).gap(4).flex_none().items_center().rounded(4).cursor_pointer().text_size(10.5)
        .when(activeBtn, (e) => e.bg(t.selected).text_color(t.foreground).font_semibold())
        .when(!activeBtn, (e) => e.text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .tooltip(tip)
        .on_click(onClick)
        .when(Boolean(iconName), (e) => e.child(svg(PX.icon(iconName)).size(11)))
        .child(label);

    const basisToggleLabel = showTurnNav
      ? (nav.isRange ? "Range" : "Turn")
      : basisLabel;

    return h_flex().id("pxd-toolbar").h(30).flex_none().px(12).gap(8).items_center().bg(t.raised).border_b(1).border_color(t.border)
      .child(div().id("pxd-cl-desc").flex_1().min_w(64).truncate().text_size(11)
        .text_color(clDescSummary ? t.muted : t.dim)
        .tooltip(leftTip)
        .on_click(() => this.handle.focus())
        .child(leftText))
      .child(h_flex().id("pxd-toolbar-controls").min_w(0).flex_shrink(1).h_full().gap(6).items_center().overflow_x_scrollbar()
        .when(hasBasis, (e) => e.child(
          h_flex().flex_none().h(22).p(1).gap(1).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
            .child(segBtn("pxd-basis-recent", recentBasisActive, "clock", basisToggleLabel, `Show ${basisLabel} delta diff (d)`, (_e, cx) => this.setBasisMode("recent", cx)))
            .child(segBtn("pxd-basis-have", !recentBasisActive, null, altBasisLabel, altBasisTip, (_e, cx) => this.setBasisMode("p4_have", cx)))
        ))
        .when(showTurnNav, (e) => e.child(
          h_flex().id("pxd-turn-nav").flex_none().h(22).px(4).gap(2).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
            .child(div().id("pxd-older-turn").size(18).flex_none().flex().items_center().justify_center().rounded(4)
              .text_color(t.dim)
              .when(Boolean(nav.canOlderTurn), (el) => el.cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click((_e, cx) => this.requestNav("older_turn", cx)))
              .when(!nav.canOlderTurn, (el) => el.opacity(0.4))
              .tooltip(nav.canOlderTurn ? "Older turn (,)" : "At oldest turn")
              .child(svg(PX.icon("chevron-left")).size(11)))
            .child(div().flex_none().px(3).text_size(10.5).font_semibold()
              .text_color(nav.isRange ? t.ansi4 : t.muted)
              .tooltip(`Active turn scope: ${nav.turnLabel}`)
              .child(nav.turnLabel))
            .child(div().id("pxd-newer-turn").size(18).flex_none().flex().items_center().justify_center().rounded(4)
              .text_color(t.dim)
              .when(Boolean(nav.canNewerTurn), (el) => el.cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click((_e, cx) => this.requestNav("newer_turn", cx)))
              .when(!nav.canNewerTurn, (el) => el.opacity(0.4))
              .tooltip(nav.canNewerTurn ? "Newer turn (.)" : "At latest turn")
              .child(svg(PX.icon("chevron-right")).size(11)))
            .when(Boolean(nav.isHistoricalTurn || nav.isRange), (el) => el.child(
              h_flex().id("pxd-latest-turn").h(16).px(5).flex_none().items_center().rounded(4).cursor_pointer()
                .bg(t.ansi4 + "20").text_size(9.5).font_semibold().text_color(t.ansi4)
                .hover((s) => s.bg(t.ansi4 + "33"))
                .tooltip("Jump back to latest turn (0)")
                .on_click((_e, cx) => this.requestNav("latest_turn", cx))
                .child("Latest")
            ))
        ))
        .when(showFileNav, (e) => e.child(
          h_flex().id("pxd-file-nav").flex_none().h(22).px(4).gap(2).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
            .child(div().flex_none().px(4).text_size(10.5).text_color(t.muted).child(fileNavLabel))
            .child(div().id("pxd-prev-file").size(18).flex_none().flex().items_center().justify_center().rounded(4)
              .text_color(t.dim)
              .when(canPrev, (el) => el.cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click((_e, cx) => this.requestNav("prev", cx)))
              .when(!canPrev, (el) => el.opacity(0.4))
              .tooltip(canPrev ? "Previous file (k)" : "At first file")
              .child(svg(PX.icon("chevron-left")).size(11)))
            .child(div().id("pxd-next-file").size(18).flex_none().flex().items_center().justify_center().rounded(4)
              .text_color(t.dim)
              .when(canNext, (el) => el.cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click((_e, cx) => this.requestNav("next", cx)))
              .when(!canNext, (el) => el.opacity(0.4))
              .tooltip(canNext ? "Next file (j)" : "At last file")
              .child(svg(PX.icon("chevron-right")).size(11)))
        ))
        .when(showReviewedToggle, (e) => e.child(
          h_flex().id("pxd-reviewed-toggle").flex_none().h(22).px(6).gap(4).items_center().rounded(5).border_1().cursor_pointer().text_size(10.5)
            .border_color(nav.reviewed ? t.ansi2 : t.border)
            .when(Boolean(nav.reviewed), (el) => el.bg(t.ansi2 + "22").text_color(t.ansi2).font_semibold())
            .when(!nav.reviewed, (el) => el.bg(t.background).text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground)))
            .tooltip("Mark/unmark file as reviewed (v)")
            .on_click((_e, cx) => this.requestNav("toggle_reviewed", cx))
            .child(svg(PX.icon("check")).size(11))
            .child(reviewedLabel)
        ))
        .when(hunkCount > 0, (e) => e.child(
          h_flex().flex_none().h(22).px(4).gap(2).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
            .child(div().flex_none().px(4).text_size(10.5).text_color(t.muted).child(`Hunk ${hunkNum}/${hunkCount}`))
            .child(div().id("pxd-prev-hunk").size(18).flex_none().flex().items_center().justify_center().rounded(4).cursor_pointer()
              .text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground))
              .tooltip("Previous hunk ([)")
              .on_click((_e, cx) => this.jumpHunk(-1, cx))
              .child(svg(PX.icon("chevron-up")).size(11)))
            .child(div().id("pxd-next-hunk").size(18).flex_none().flex().items_center().justify_center().rounded(4).cursor_pointer()
              .text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground))
              .tooltip("Next hunk (])")
              .on_click((_e, cx) => this.jumpHunk(1, cx))
              .child(svg(PX.icon("chevron-down")).size(11)))
        ))
        .child(h_flex().flex_none().h(22).p(1).gap(1).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
          .child(segBtn("pxd-mode-unified", isUnified, "unified", "Unified", "Unified view (u)", (_e, cx) => this.setViewMode("unified", cx)))
          .child(segBtn("pxd-mode-split", !isUnified, "split", "Split", "Split view (s)", (_e, cx) => this.setViewMode("split", cx))))
        .child(h_flex().id("pxd-cvd").flex_none().h(22).px(6).gap(4).items_center().rounded(5).border_1().cursor_pointer().text_size(10.5)
          .border_color(cvd ? c.add : t.border)
          .when(cvd, (e) => e.bg(c.add + "22").text_color(c.add).font_semibold())
          .when(!cvd, (e) => e.bg(t.background).text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground)))
          .tooltip("Toggle colorblind-safe diff palette (c)")
          .on_click((_e, cx) => this.toggleCvd(cx))
          .child(svg(PX.icon("eye")).size(11))
          .child("CVD"))
        .child(div().id("pxd-refresh").size(22).flex_none().flex().items_center().justify_center().rounded(5).cursor_pointer().text_color(t.dim)
          .hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Refresh diff (r)")
          .on_click((_e, cx) => this.refresh(cx))
          .child(spinning ? svg(PX.icon("spinner")).size(12).spin(900) : svg(PX.icon("refresh")).size(12)))
        .child(div().id("pxd-help").size(22).flex_none().flex().items_center().justify_center().rounded(5).cursor_pointer().text_color(t.dim)
          .hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Keyboard shortcuts (?)")
          .on_click(() => this.openShortcutsOverlay())
          .child(svg(PX.icon("help")).size(12)))
      );
  }

  renderProvenanceBar(sel, info, t) {
    const hasBasis = this.hasRecentBasis(sel);
    const recentBasisActive = hasBasis && this.effectiveBasisMode(sel) !== "p4_have";
    const provMeta = this.meta
      ? (this.meta.have_rev == null && info.haveRev != null ? { ...this.meta, have_rev: info.haveRev } : this.meta)
      : (info.haveRev != null ? { have_rev: info.haveRev } : null);
    const effectiveSelBasis = sel?.diffBasis
      ? { ...sel.diffBasis, ...(sel.basisMeta && typeof sel.basisMeta === "object" ? sel.basisMeta : {}) }
      : null;
    const prov = Recent.formatBasisProvenance({
      meta: provMeta,
      selBasis: effectiveSelBasis,
      isOpened: info.isOpened,
      showingRecent: recentBasisActive,
    });
    const turnStatus = String(effectiveSelBasis?.turnStatus || "").toLowerCase();
    const turnPosition = effectiveSelBasis?.turnPosition || null;
    const rawScopeLabel = String(sel?.basisMeta?.scopeLabel ?? "").trim();
    const rawClFilter = String(sel?.basisMeta?.clFilter ?? "").trim();
    const scopeBadgeText = rawScopeLabel || (rawClFilter
      ? (rawClFilter.toLowerCase() === "unopened"
        ? "Unopened"
        : rawClFilter.toLowerCase() === "default"
          ? "default CL"
          : `CL #${rawClFilter}`)
      : "");
    const showMarker = Boolean(recentBasisActive && (effectiveSelBasis?.isMarker || effectiveSelBasis?.sinceMarker));
    const markerTurnsSince = Number(effectiveSelBasis?.markerTurnsSince ?? 0);
    const markerBadgeText = Number.isFinite(markerTurnsSince) && markerTurnsSince > 0
      ? `Tracked · ${markerTurnsSince} turn${markerTurnsSince === 1 ? "" : "s"}`
      : "Tracked";
    const showRange = Boolean(recentBasisActive && !showMarker && effectiveSelBasis?.isRange);
    const rangeTurnsCount = Number(effectiveSelBasis?.rangeTurnCount ?? 0);
    const rangeBadgeText = rangeTurnsCount > 1 ? `Range · ${rangeTurnsCount} turns` : "Range";
    const showHistorical = Boolean(recentBasisActive && !showMarker && prov.isHistorical && !showRange);
    const showLiveWorking = Boolean(recentBasisActive && !showMarker && !prov.isHistorical && turnStatus === "working");
    const showLiveBlocked = Boolean(recentBasisActive && !showMarker && !prov.isHistorical && turnStatus === "blocked");
    const historicalText = turnPosition
      ? `Historical (${turnPosition}) · frozen at turn end`
      : "Historical · frozen at turn end";

    return h_flex().id("pxd-provenance-bar").h(24).flex_none().px(12).gap(8).items_center()
      .bg(t.background).border_b(1).border_color(t.border)
      .child(div().id("pxd-comparison").flex_1().min_w(0).truncate().text_size(10.5)
        .text_color(prov.isFallback ? t.ansi3 : t.muted)
        .tooltip(prov.detail)
        .on_click(() => this.handle.focus())
        .child(prov.comparisonText))
      .when(Boolean(scopeBadgeText), (e) => e.child(
        h_flex().id("pxd-scope-badge").flex_none().h(18).px(6).gap(4).max_w(220).items_center().rounded(4)
          .bg(t.ansi4 + "1c").border_1().border_color(t.ansi4 + "44")
          .text_size(10).font_semibold().text_color(t.ansi4)
          .tooltip(`Active scope: ${scopeBadgeText}`)
          .child(div().min_w(0).truncate().child(scopeBadgeText))
      ))
      .when(showMarker, (e) => e.child(
        h_flex().id("pxd-marker-badge").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
          .bg(t.ansi2 + "22").text_size(10).font_semibold().text_color(t.ansi2)
          .tooltip("Cumulative diff against active Start/Clear tracking marker")
          .child(svg(PX.icon("check")).size(10).flex_none())
          .child(markerBadgeText)
      ))
      .when(showRange, (e) => e.child(
        h_flex().id("pxd-range-badge").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
          .bg(t.ansi4 + "22").text_size(10).font_semibold().text_color(t.ansi4)
          .tooltip(prov.isHistorical
            ? "Frozen cumulative multi-turn range diff"
            : "Cumulative multi-turn range diff through working copy")
          .child(svg(PX.icon("clock")).size(10))
          .child(prov.isHistorical ? `${rangeBadgeText} · frozen` : rangeBadgeText)
      ))
      .when(showHistorical, (e) => e.child(
        h_flex().id("pxd-historical-badge").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
          .bg(t.ansi5 + "22").text_size(10).font_semibold().text_color(t.ansi5)
          .tooltip("Historical turn snapshot — frozen at turn end")
          .child(svg(PX.icon("clock")).size(10))
          .child(historicalText)
      ))
      .when(showLiveWorking, (e) => e.child(
        h_flex().id("pxd-live-badge").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
          .bg(t.ansi4 + "22").text_size(10).font_semibold().text_color(t.ansi4)
          .tooltip("Live agent turn in progress")
          .child(svg(PX.icon("spinner")).size(10).spin(900))
          .child("Live · working")
      ))
      .when(showLiveBlocked, (e) => e.child(
        h_flex().id("pxd-live-badge").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
          .bg(t.ansi3 + "22").text_size(10).font_semibold().text_color(t.ansi3)
          .tooltip("Agent turn blocked awaiting approval")
          .child(svg(PX.icon("lock")).size(10))
          .child("Blocked · awaiting approval")
      ))
      .child(h_flex().id("pxd-provenance").flex_none().h(18).px(6).gap(4).items_center().rounded(4)
        .text_size(10)
        .when(prov.isFallback, (el) => el.bg(t.ansi3 + "22").text_color(t.ansi3).font_semibold())
        .when(!prov.isFallback && prov.tone === "ok", (el) => el.bg(t.ansi2 + "22").text_color(t.ansi2).font_semibold())
        .when(!prov.isFallback && prov.tone !== "ok", (el) => el.bg(t.raised).border_1().border_color(t.border).text_color(t.muted))
        .tooltip(prov.detail)
        .when(prov.isFallback, (el) => el.child(svg(PX.icon("alert")).size(10.5).flex_none()))
        .child(prov.shortLabel));
  }

  renderEmptyPrompt(t) {
    const nav = this.navState();
    const emptyMarker = Boolean(nav && nav.mode === "marker" && nav.total === 0);
    const emptyTurn = Boolean(nav && nav.mode === "last-turn" && nav.total === 0 && nav.turnLabel);
    const title = emptyMarker
      ? (nav.markerActive
        ? `Tracking active — no changes since marker`
        : "No active tracking marker")
      : emptyTurn
        ? `No changed files in ${nav.turnLabel}`
        : "Select any file in the P4 Sidecar panel to inspect its diff";
    const sub = emptyMarker
      ? (nav.markerActive
        ? "Edits and agent turns will accumulate here until you click Clear or Reset in the P4 Sidecar panel"
        : "Click Track (m) in the P4 Sidecar panel to set a tracking baseline")
      : emptyTurn
        ? "Use , / . to step turns, 0 to jump to Latest, or pick another turn in the P4 Sidecar panel"
        : "Supports Unified & Split (u / s), hunks ([ / ]), files (j / k), basis (d), reviewed (v), CVD (c), and help (?)";
    return v_flex().size_full().items_center().justify_center().p(24).gap(8)
      .child(svg(PX.icon(emptyMarker || emptyTurn ? "clock" : "perforce")).size(24).text_color(emptyMarker && nav.markerActive ? t.ansi2 : t.dim))
      .child(div().text_size(13).font_semibold().text_color(t.muted).child(title))
      .child(div().text_size(11.5).text_color(t.dim).child(sub));
  }

  renderLoading(rel, t) {
    const { name } = splitPath(rel);
    return h_flex().p(16).gap(8).items_center().text_size(12).text_color(t.dim)
      .child(svg(PX.icon("spinner")).size(14).spin(900))
      .child(div().truncate().child(name ? `Loading diff for ${name}…` : "Loading diff…"));
  }

  renderStateCard(sel, info, t) {
    const {
      action, cl, fileType, isBinary, haveRev, headRev, outdated,
      exclusive, ourLock, otherLock, overlaps, rel, isOpened,
    } = info;
    const { name } = splitPath(rel);
    const isError = Boolean(this.error);
    const hasBasis = this.hasRecentBasis(sel);
    const recentBasisActive = hasBasis && this.effectiveBasisMode(sel) !== "p4_have";
    const basisLabel = sel?.diffBasis?.label
      || (sel?.diffBasis?.turnId != null ? `Turn #${sel.diffBasis.turnId}` : "Recent");
    const isRecentEmpty = !isError && !isBinary && hasBasis && recentBasisActive;
    const title = isError
      ? "Unable to Load Diff"
      : isBinary
        ? "Binary File — No Textual Diff"
        : isRecentEmpty
          ? `No Content Changes in ${basisLabel}`
          : "No Content Changes to Display";
    const iconName = isError ? "alert" : isBinary && (exclusive || ourLock || otherLock) ? "lock" : "perforce";
    const iconColor = isError ? t.ansi1 : isBinary ? t.ansi4 : t.muted;

    const lockText = otherLock
      ? "Locked by another user"
      : exclusive && ourLock
        ? "Locked by you (+l exclusive)"
        : ourLock
          ? "Locked by you"
          : exclusive
            ? "Exclusive checkout (+l)"
            : "Unlocked";
    const lockColor = otherLock ? t.ansi1 : (ourLock || exclusive) ? t.ansi3 : t.dim;
    const noteText = this.error
      || this.note
      || (isBinary
        ? "Binary assets cannot be rendered as a line-by-line text diff."
        : isRecentEmpty
          ? `No content changes recorded for this file in ${basisLabel}.`
          : !isOpened
            ? "No content changes recorded for this unopened local file."
            : "No content changes against the have revision.");
    const switchBasisLabel = recentBasisActive
      ? (isOpened ? "Compare against P4 Have (d)" : "Show Full File (d)")
      : `Switch to ${basisLabel} delta (d)`;
    const showSwitchBasis = !isError && !isBinary && hasBasis;
    const showActionRow = isError || showSwitchBasis;

    const metaRow = (label, valueEl) =>
      h_flex().w_full().gap(10).items_center().text_size(11.5)
        .child(div().w(84).flex_none().text_color(t.dim).child(label))
        .child(valueEl);

    return v_flex().w_full().p(16).child(
      v_flex().w_full().max_w(600).bg(t.raised).border_1().border_color(isError ? t.ansi1 + "66" : t.border).rounded(8).p(14).gap(10)
        .child(h_flex().w_full().gap(8).items_center()
          .child(svg(PX.icon(iconName)).size(16).flex_none().text_color(iconColor))
          .child(div().flex_1().min_w(0).truncate().text_size(13).font_semibold().text_color(isError ? t.ansi1 : t.foreground).child(title))
          .child(PX.actionBadge(action, t)))
        .child(div().w_full().h(1).flex_none().bg(t.border))
        .child(v_flex().w_full().gap(5)
          .child(metaRow("File", div().flex_1().min_w(0).truncate().font_semibold().text_color(t.foreground).tooltip(sel?.depot ?? rel).child(name || rel)))
          .child(metaRow("Depot", div().flex_1().min_w(0).truncate().text_ellipsis_start().text_color(t.muted).tooltip(sel?.depot ?? rel).child(this.meta?.depot_path || sel?.depot || (!isOpened ? "Unopened (local)" : "–"))))
          .child(metaRow("Type", div().flex_1().min_w(0).truncate().text_color(t.muted).child(`${fileType || (!isOpened ? "local" : "unknown")} · ${action} · ${!isOpened ? "Unopened (local)" : cl === "default" ? "default CL" : `CL #${cl}`}`)))
          .child(metaRow("Revisions", h_flex().flex_1().min_w(0).gap(6).items_center()
            .child(div().text_color(t.muted).child(!isOpened ? "Unopened (local)" : `have #${haveRev ?? "–"} · head #${headRev ?? "–"}`))
            .when(isOpened && outdated, (e) => e.child(
              h_flex().flex_none().gap(3).items_center().text_size(11).text_color(t.ansi3)
                .child(svg(PX.icon("outdated")).size(12))
                .child("Out of date")
            ))))
          .child(metaRow("Lock", h_flex().flex_1().min_w(0).gap(5).items_center().text_color(lockColor)
            .when(otherLock || ourLock || exclusive, (e) => e.child(svg(PX.icon("lock")).size(12)))
            .child(div().truncate().child(lockText))))
          .when(overlaps.length > 0, (e) => e.child(
            metaRow("Overlaps", h_flex().flex_1().min_w(0).gap(5).items_center().text_color(t.ansi1)
              .child(svg(PX.icon("users")).size(12).flex_none())
              .child(div().flex_1().min_w(0).truncate().tooltip(overlaps.join(", ")).child(overlaps.join(", "))))
          )))
        .child(div().w_full().h(1).flex_none().bg(t.border))
        .child(div().w_full().text_size(11.5).text_color(isError ? t.ansi1 : t.muted).child(noteText))
        .when(showActionRow, (e) => e.child(
          h_flex().w_full().pt(2).gap(8).items_center()
            .when(isError, (el) => el.child(
              h_flex().id("pxd-state-retry").h(26).px(10).gap(5).items_center().rounded(5)
                .border_1().border_color(t.ansi1 + "66").bg(t.ansi1 + "1a").cursor_pointer()
                .text_size(11.5).font_semibold().text_color(t.ansi1)
                .hover((s) => s.bg(t.ansi1 + "30"))
                .tooltip("Retry loading diff (r)")
                .on_click((_e, cx) => this.refresh(cx))
                .child(svg(PX.icon("refresh")).size(12))
                .child("Retry")
            ))
            .when(showSwitchBasis, (el) => el.child(
              h_flex().id("pxd-state-switch-basis").h(26).px(10).gap(5).items_center().rounded(5)
                .border_1().border_color(t.border).bg(t.background).cursor_pointer()
                .text_size(11.5).font_semibold().text_color(t.foreground)
                .hover((s) => s.bg(t.hover))
                .tooltip(recentBasisActive
                  ? (isOpened ? "Compare against P4 have revision (d)" : "Show full local file (d)")
                  : `Switch to ${basisLabel} delta diff (d)`)
                .on_click((_e, cx) => this.setBasisMode(recentBasisActive ? "p4_have" : "recent", cx))
                .when(!recentBasisActive, (b) => b.child(svg(PX.icon("clock")).size(11)))
                .child(switchBasisLabel)
            ))
        ))
    );
  }

  render(cx) {
    const sel = this.target();
    const key = selKey(sel);
    if (key !== this.selKey) {
      this.selKey = key;
      this.resetSelection();
      if (sel) this.load(cx);
    }

    const t = theme();
    const cvd = this.isCvd();
    const c = PX.palette(settings().dark !== false, cvd ? "cvd" : "default");
    const active = this.activeData();
    const isSplit = this.viewMode === "split";

    const m = this.meta;
    const isOpened = sel?.isOpened !== false;
    const action = String(m?.action ?? sel?.action ?? "edit");
    const cl = m?.change ?? sel?.cl ?? "default";
    const fileType = m?.file_type ?? sel?.fileType ?? "";
    const isBinary = Boolean(m?.is_binary || PX.isBinary(fileType));
    const haveRev = m?.have_rev ?? sel?.haveRev ?? null;
    const headRev = m?.head_rev ?? sel?.headRev ?? null;
    const outdated = isOpened && haveRev !== null && headRev !== null && haveRev < headRev;
    const exclusive = Boolean(m?.exclusive ?? sel?.exclusive);
    const ourLock = Boolean(m?.our_lock ?? sel?.ourLock);
    const otherLock = Boolean(m?.other_lock ?? sel?.otherLock);
    const hasLock = exclusive || ourLock || otherLock;
    const overlaps = sel?.overlaps ?? [];
    const unresolved = Boolean(sel?.unresolved);
    const rel = m?.rel_path ?? sel?.rel ?? sel?.depot ?? "";
    const added = m?.added ?? active.added ?? sel?.added ?? 0;
    const deleted = m?.deleted ?? active.deleted ?? sel?.deleted ?? 0;

    const info = {
      action, cl, fileType, isBinary, haveRev, headRev, outdated,
      exclusive, ourLock, otherLock, hasLock, overlaps, unresolved, rel, added, deleted, isOpened,
    };

    const hasRows = active.rows.length > 0 && !isBinary;
    const showCard = Boolean(sel) && !this.loading && !hasRows;
    const showProvenanceBar = Boolean(sel) && (
      this.hasRecentBasis(sel) ||
      Boolean(this.meta?.basis_label) ||
      Boolean(sel?.basisMeta?.scopeLabel || sel?.basisMeta?.clFilter)
    );

    return v_flex().id("perforce-sidecar-diff").size_full().min_h(0)
      .bg(t.background).text_color(t.foreground).text_size(12.5)
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      .child(this.renderHeader(sel, info, t, c))
      .child(this.renderToolbar(sel, info, active, t, c, cvd))
      .when(showProvenanceBar, (e) => e.child(this.renderProvenanceBar(sel, info, t)))
      .child(div().flex_1().min_h(0).relative()
        .when(!sel, (e) => e.child(this.renderEmptyPrompt(t)))
        .when(Boolean(sel) && this.loading && !hasRows, (e) => e.child(this.renderLoading(rel, t)))
        .when(showCard, (e) => e.child(this.renderStateCard(sel, info, t)))
        .when(hasRows, (e) => e
          .child(div().id("pxd-x").size_full().overflow_x_scrollbar()
            .font_family(settings().font_family ?? "JetBrains Mono").text_size(12)
            .child(div().w_full().min_w(active.width).h_full().child(
              v_virtual_list(
                "pxd-rows",
                active.rows.length,
                active.sizes,
                (i) => `${this.viewMode}:${i}`,
                (range) => active.rows.slice(range.start, range.end).map((row) =>
                  isSplit ? PX.splitDiffRow(row, t, c) : PX.diffRow(row, t, true, c)
                )
              )
                .track_scroll(this.scroll)
                .size_full()
            )))
          .child(Scrollbar.vertical("pxd-rows").viewport_from_layout().absolute().inset_0())))
      .when(Boolean(this.note) && hasRows, (e) => e.child(
        v_flex().flex_none().bg(t.raised)
          .child(div().w_full().h(1).flex_none().bg(this.meta?.truncated ? t.ansi3 + "55" : t.border))
          .child(h_flex().px(12).py(4).gap(6).items_center().text_size(11)
            .text_color(this.meta?.truncated ? t.ansi3 : t.dim)
            .when(Boolean(this.meta?.truncated), (el) => el.child(svg(PX.icon("alert")).size(12).flex_none().text_color(t.ansi3)))
            .child(div().flex_1().min_w(0).truncate().tooltip(this.note).child(this.note)))
      ));
  }
}
