// Wide diff pane for the file selected in perforce-sidecar (props: { view: "diff", space }).
// Follows shared("perforce-sidecar.selection") across ALL registered workspaces. Strictly read-only.
import { div } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list } from "gpui-base";
import { spaces, panes, theme, settings, window, shared, props } from "herdr";
import * as PX from "./px.js";

const REFRESH_MS = 15000;
const LIMIT = 5000;
const { MOD, SELECTION } = PX;

const selKey = (sel) => (sel ? `${sel.on ?? ""}|${sel.workspaceId}|${sel.depot}` : null);

export class DiffPane {
  init(cx) {
    this.key = null;
    this.meta = null;
    this.rows = [];
    this.note = null;
    this.added = 0;
    this.deleted = 0;
    this.width = 300;
    this.loading = false;
    this.last = 0;
    cx.timer.every(1200, (cx) => {
      if (this.key && this.shown() && Date.now() - this.last >= REFRESH_MS) {
        this.load(cx);
      }
    });
  }

  target() {
    return shared(SELECTION)?.[props()?.space] ?? null;
  }

  shown() {
    const space = spaces().find((s) => s.active);
    if (!space || space.id !== props()?.space || window()?.active === false) return false;
    const tab = space.tabs?.find((x) => x.active)?.id;
    return panes().some((p) => p.tab === tab && p.mod === MOD);
  }

  load(cx) {
    const sel = this.target();
    const key = selKey(sel);
    this.last = Date.now();
    if (!sel) return;
    const token = (this.token ?? 0) + 1;
    this.token = token;
    this.loading = !this.rows.length && !this.note;
    cx.spawn(async (cx) => {
      let meta = null, rows = [], note = null, added = 0, deleted = 0;
      try {
        const res = await PX.fetchFileDiff({ cwd: sel.cwd, on: sel.on ?? null }, sel.workspaceId, sel.depot, LIMIT);
        meta = res;
        rows = PX.diffRows(res.lines);
        note = res.note ?? null;
        added = res.added ?? 0;
        deleted = res.deleted ?? 0;
      } catch (e) {
        note = `Cannot load diff: ${PX.explain(e?.message ?? e)}`;
      }
      if (this.token !== token || this.key !== key) return;
      this.meta = meta;
      this.rows = rows;
      this.note = note;
      this.added = added;
      this.deleted = deleted;
      this.width = PX.diffWidth(rows, 125);
      this.loading = false;
      cx.notify();
    });
  }

  render(cx) {
    const sel = this.target();
    const key = selKey(sel);
    if (key !== this.key) {
      this.key = key;
      this.meta = null;
      this.rows = [];
      this.note = null;
      this.added = 0;
      this.deleted = 0;
      this.load(cx);
    }

    const t = theme();
    const c = PX.palette(settings().dark !== false);
    const m = this.meta;
    const action = m?.action ?? sel?.action ?? "edit";
    const cl = m?.change ?? sel?.cl ?? "default";
    const haveRev = m?.have_rev ?? sel?.haveRev;
    const headRev = m?.head_rev ?? sel?.headRev;
    const exclusive = m?.exclusive ?? sel?.exclusive ?? false;
    const ourLock = m?.our_lock ?? sel?.ourLock ?? false;
    const otherLock = m?.other_lock ?? sel?.otherLock ?? false;
    const hasLock = exclusive || ourLock || otherLock;
    const overlaps = sel?.overlaps ?? [];
    const rel = m?.rel_path ?? sel?.rel ?? sel?.depot?.split("/").pop() ?? "";

    return v_flex().id("perforce-sidecar-diff").size_full().min_h(0).bg(t.background).text_color(t.foreground).text_size(12.5)
      .child(h_flex().h(36).flex_none().px(12).gap(8).items_center().border_b(1).border_color(t.border)
        .when(Boolean(sel), (e) => e.child(PX.actionBadge(action, t)))
        .when(Boolean(sel), (e) => e.child(div().flex_none().px(5).py(1).rounded(4).border_1().border_color(t.border).text_size(10).text_color(t.muted)
          .child(`${sel.workspaceName} · ${sel.client}`)))
        .child(div().flex_1().min_w(0).truncate().text_ellipsis_start().text_size(12).tooltip(sel?.depot ?? "")
          .child(sel ? rel : "P4 Sidecar Diff"))
        .when(Boolean(sel), (e) => e.child(div().flex_none().text_size(11).text_color(t.dim)
          .child(`${cl === "default" ? "default" : `CL #${cl}`} · have #${haveRev ?? "–"} · head #${headRev ?? "–"}`)))
        .when(hasLock, (e) => e.child(div().flex_none().px(5).py(0.5).rounded(4)
          .bg((otherLock ? t.ansi1 : t.ansi3) + "28").text_size(10).font_semibold().text_color(otherLock ? t.ansi1 : t.ansi3)
          .child(exclusive ? "+l LOCK" : "LOCK")))
        .when(overlaps.length > 0, (e) => e.child(div().flex_none().px(5).py(0.5).rounded(4)
          .bg(t.ansi1 + "28").text_size(10).font_semibold().text_color(t.ansi1)
          .tooltip(`Overlaps with: ${overlaps.join(", ")}`)
          .child("OVERLAP")))
        .children(PX.statChips(this.added, this.deleted, t, c))
        .child(div().id("pxd-refresh").px(6).py(2).flex_none().rounded(5).cursor_pointer().text_size(11).text_color(t.dim)
          .hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Refresh diff")
          .on_click((_e, cx) => this.load(cx))
          .child("↻")))
      .child(div().flex_1().min_h(0).relative().font_family(settings().font_family ?? "JetBrains Mono").text_size(12)
        .child(div().id("pxd-x").size_full().overflow_x_scrollbar()
          .child(div().w_full().min_w(this.width).h_full().child(
            v_virtual_list("pxd-rows", this.rows.length, 20, (i) => String(i),
              (range) => this.rows.slice(range.start, range.end).map((row) => PX.diffRow(row, t, true, c))
            ).size_full()
          )))
        .child(Scrollbar.vertical("pxd-rows").viewport_from_layout().absolute().inset_0())
        .when(!sel || this.loading || (Boolean(this.note) && !this.rows.length), (e) =>
          e.child(div().absolute().top(12).left(0).right(0).px(14).text_color(t.dim)
            .child(!sel ? "Select any file in the P4 Sidecar panel to inspect its diff" : this.loading ? "Loading diff…" : this.note)))
        .when(Boolean(this.note) && this.rows.length > 0, (e) =>
          e.child(div().absolute().bottom(0).left(0).right(0).px(12).py(3).bg(t.raised).text_color(t.dim).child(this.note))));
  }
}
