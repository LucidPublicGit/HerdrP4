// Wide diff pane for the file selected in perforce-sidecar (props: { view: "diff", space }).
// Follows shared("perforce-sidecar.selection") across ALL registered workspaces. Strictly read-only.
import { div, svg } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import { spaces, panes, theme, settings, window, shared, setShared, props } from "herdr";
import * as PX from "./px.js";

const REFRESH_MS = 15000;
const ERROR_RETRY_MS = 4000;
const LIMIT = 5000;
const MODE_KEY = "px-sidecar-diff-mode";
const CVD_KEY = "px-sidecar-cvd";
const PREFS = "perforce-sidecar.prefs";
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
  const basisPart = b ? `${b.mode ?? ""}:${b.turnId ?? ""}:${b.sinceMs ?? ""}` : "";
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
    const built = mode === "split"
      ? PX.buildSplitRows(this.rawLines, this.filePath)
      : PX.buildUnifiedRows(this.rawLines, this.filePath);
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
    return Boolean(b && (b.turnId != null || b.sinceMs != null));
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
    this.rawLines = [];
    this.unified = null;
    this.split = null;
    this.note = null;
    this.error = null;
    this.hunkCursor = -1;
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

  key(e, cx) {
    if (e.modifiers?.control || e.modifiers?.alt || e.modifiers?.platform) return;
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
    this.loading = false;
    this.refreshing = false;
  }

  load(cx, manual = false) {
    const sel = this.target();
    const key = selKey(sel);
    this.last = Date.now();
    if (!sel) return;

    const useRecent = this.hasRecentBasis(sel) && this.effectiveBasisMode(sel) !== "p4_have";
    let basisArg = null;
    if (useRecent) {
      basisArg = {
        sinceTurn: sel.diffBasis.turnId ?? null,
        sinceMs: sel.diffBasis.sinceMs ?? null,
        relPath: sel.diffBasis.relPath || sel.rel || null,
      };
    } else if (!sel.depot && sel.rel) {
      basisArg = { relPath: sel.rel };
    }

    const token = (this.token ?? 0) + 1;
    this.token = token;
    this.loading = !this.rawLines.length && !this.note && !this.error;
    this.refreshing = true;
    if (manual) cx.notify();

    cx.spawn(async (cx) => {
      let meta = null;
      let rawLines = [];
      let note = null;
      let error = null;
      let added = 0;
      let deleted = 0;
      try {
        const res = basisArg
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
        meta = res;
        rawLines = Array.isArray(res.lines) ? res.lines : [];
        note = res.note ?? null;
        added = res.added ?? 0;
        deleted = res.deleted ?? 0;
      } catch (e) {
        error = `Cannot load diff: ${PX.explain(e?.message ?? e)}`;
      }
      if (this.token !== token || this.selKey !== key) return;

      this.meta = meta;
      this.rawLines = rawLines;
      this.filePath = meta?.rel_path || meta?.depot_path || sel.rel || sel.depot || "";
      this.unified = null;
      this.split = null;
      this.note = note;
      this.error = error;
      this.added = added;
      this.deleted = deleted;
      this.loading = false;
      this.refreshing = false;

      const active = this.activeData();
      this.syncHunkCursor(active);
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
      ? "Shortcuts: [ / ] hunks · u / s view · d basis · c CVD · r refresh"
      : clDescSummary || (!info.isOpened ? "Unopened (local)" : info.cl === "default" ? "Default changelist" : `CL #${info.cl} (no description)`);
    const leftTip = sel ? (clDescFull || leftText) : leftText;
    const hunkCount = active.hunkCount;
    const hunkNum = hunkCount > 0 ? Math.max(1, this.hunkCursor + 1) : 0;
    const spinning = this.loading || this.refreshing;

    const segBtn = (id, activeBtn, iconName, label, tip, onClick) =>
      h_flex().id(id).h(20).px(6).gap(4).flex_none().items_center().rounded(4).cursor_pointer().text_size(10.5)
        .when(activeBtn, (e) => e.bg(t.selected).text_color(t.foreground).font_semibold())
        .when(!activeBtn, (e) => e.text_color(t.dim).hover((s) => s.bg(t.hover).text_color(t.foreground)))
        .tooltip(tip)
        .on_click(onClick)
        .when(Boolean(iconName), (e) => e.child(svg(PX.icon(iconName)).size(11)))
        .child(label);

    return h_flex().h(30).flex_none().px(12).gap(8).items_center().bg(t.raised).border_b(1).border_color(t.border)
      .child(div().id("pxd-cl-desc").flex_1().min_w(0).truncate().text_size(11)
        .text_color(clDescSummary ? t.muted : t.dim)
        .tooltip(leftTip)
        .on_click(() => this.handle.focus())
        .child(leftText))
      .when(hasBasis, (e) => e.child(
        h_flex().flex_none().h(22).p(1).gap(1).items_center().rounded(5).border_1().border_color(t.border).bg(t.background)
          .child(segBtn("pxd-basis-recent", recentBasisActive, "clock", basisLabel, `Show ${basisLabel} delta diff (d)`, (_e, cx) => this.setBasisMode("recent", cx)))
          .child(segBtn("pxd-basis-have", !recentBasisActive, null, altBasisLabel, altBasisTip, (_e, cx) => this.setBasisMode("p4_have", cx)))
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
        .child(spinning ? svg(PX.icon("spinner")).size(12).spin(900) : svg(PX.icon("refresh")).size(12)));
  }

  renderEmptyPrompt(t) {
    return v_flex().size_full().items_center().justify_center().p(24).gap(8)
      .child(svg(PX.icon("perforce")).size(24).text_color(t.dim))
      .child(div().text_size(13).font_semibold().text_color(t.muted)
        .child("Select any file in the P4 Sidecar panel to inspect its diff"))
      .child(div().text_size(11.5).text_color(t.dim)
        .child("Supports Unified & Split views (u / s), hunk jumps ([ / ]), diff basis (d), and colorblind-safe palette (c)"));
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
    const title = isError
      ? "Unable to Load Diff"
      : isBinary
        ? "Binary File — No Textual Diff"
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
        : !isOpened
          ? "No content changes recorded for this unopened local file."
          : "No content changes against the have revision.");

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

    return v_flex().id("perforce-sidecar-diff").size_full().min_h(0)
      .bg(t.background).text_color(t.foreground).text_size(12.5)
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      .child(this.renderHeader(sel, info, t, c))
      .child(this.renderToolbar(sel, info, active, t, c, cvd))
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
