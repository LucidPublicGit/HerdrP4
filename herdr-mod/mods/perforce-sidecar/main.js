// Zero-fork Perforce Sidecar panel for Herdr App.
// Builds on wkruan/herdr-app-perforce conventions while surfacing px multi-workspace
// CL claims, cross-workspace overlaps, +l locks, and human-gated policy approvals.
// Strictly read-only: queries `px status --json --cached` and `p4 -Mj -ztag`.
import { View, div } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import { spaces, panes, focused, layout, window, theme, settings, exec } from "herdr";

const MOD = "perforce-sidecar";
const POLL_MS = 6000;

function visibleMod(node, mod) {
  if (!node || node.hidden) return false;
  if (node.type === "block") return node.content?.mod === mod;
  const kids = node.children ?? [];
  if (node.type === "stack") return visibleMod(kids.find((c) => c.id === node.active) ?? kids[0], mod);
  return kids.some((c) => visibleMod(c, mod));
}

function activeCwd(space) {
  const f = focused();
  if (f?.space === space.id && f.cwd) return { cwd: f.cwd, on: space.machine ?? null };
  const tabIds = new Set(space.tabs.map((t) => t.id));
  for (const p of panes()) if (tabIds.has(p.tab) && p.cwd) return { cwd: p.cwd, on: space.machine ?? null };
  return space.folder ? { cwd: space.folder, on: space.machine ?? null } : null;
}

export default class PerforceSidecar extends View {
  init(_props, cx) {
    this.status = null;
    this.allWorkspaces = [];
    this.approvals = [];
    this.error = null;
    this.busy = false;
    this.lastPoll = 0;
    this.space = null;
    this.scroll = VirtualListScrollHandle.new();
    cx.timer.every(1500, (cx) => this.tick(cx, false));
  }

  isShown() { return visibleMod(layout(), MOD); }
  isActive() { return window()?.active !== false; }

  tick(cx, force) {
    if (!this.isShown()) return;
    const space = spaces().find((s) => s.active);
    if (!space) return;
    const now = Date.now();
    const switched = space.id !== this.space;
    if (!force && !switched && !this.isActive()) return;
    if (!force && !switched && now - this.lastPoll < POLL_MS) return;
    this.space = space.id;
    this.refresh(space, cx);
  }

  refresh(space, cx) {
    if (this.busy) return;
    const target = activeCwd(space);
    if (!target) {
      this.error = "Open a terminal inside a registered Perforce workspace";
      cx.notify();
      return;
    }
    this.busy = true;
    this.lastPoll = Date.now();
    cx.spawn(async (cx) => {
      try {
        const opts = { cwd: target.cwd, on: target.on };
        const [stRes, allRes, appRes] = await Promise.all([
          exec("px", ["status", "--json", "--cached"], opts),
          exec("px", ["status", "--all", "--json", "--cached"], opts),
          exec("px", ["approvals", "--status", "pending", "--json"], opts),
        ]);
        this.status = stRes.code === 0 ? JSON.parse(stRes.stdout) : null;
        this.allWorkspaces = allRes.code === 0 ? JSON.parse(allRes.stdout) : [];
        this.approvals = appRes.code === 0 ? JSON.parse(appRes.stdout) : [];
        this.error = stRes.code !== 0 ? (stRes.stderr || "Workspace not registered in px").trim() : null;
      } catch (e) {
        this.error = String(e?.message ?? e);
      } finally {
        this.busy = false;
        cx.notify();
      }
    });
  }

  render(cx) {
    const t = theme();
    const st = this.status;
    const overlaps = st?.overlaps ?? [];
    const rows = [];

    for (const ws of this.allWorkspaces) {
      rows.push({ kind: "ws", ws });
    }
    for (const ov of overlaps) {
      rows.push({ kind: "overlap", ov });
    }
    for (const ap of this.approvals) {
      rows.push({ kind: "approval", ap });
    }

    return v_flex().id("perforce-sidecar").size_full().min_h(0).rounded(10).overflow_hidden()
      .bg(t.background).border_1().border_color(t.border).text_color(t.foreground).text_size(12.5)
      // Header
      .child(h_flex().h(42).flex_none().px(12).gap(8).items_center().border_b(1).border_color(t.border)
        .child(div().font_semibold().child("P4 Sidecar"))
        .when(Boolean(st), (e) => e.child(div().px(6).py(1).rounded(4).border_1().border_color(t.border).text_size(10.5).text_color(t.muted).child(st.p4client)))
        .when(Boolean(st?.active_cl), (e) => e.child(div().px(6).py(1).rounded(4).bg(t.ansi4 + "26").text_size(10.5).text_color(t.ansi4).child(`CL #${st.active_cl}`)))
        .child(div().flex_1())
        .child(div().id("px-refresh").px(6).py(2).rounded(5).cursor_pointer().text_size(11).text_color(t.dim)
          .hover((s) => s.bg(t.hover).text_color(t.foreground))
          .on_click((_e, cx) => this.tick(cx, true))
          .child(this.busy ? "…" : "Refresh")))
      // Alert banners
      .when(Boolean(this.error), (e) => e.child(div().px(12).py(6).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11).child(this.error)))
      .when(overlaps.length > 0, (e) => e.child(div().px(12).py(6).bg(t.ansi1 + "22").text_color(t.ansi1).text_size(11).font_semibold().child(`! ${overlaps.length} cross-workspace overlap / lock alert(s)`)))
      .when(this.approvals.length > 0, (e) => e.child(div().px(12).py(6).bg(t.ansi3 + "22").text_color(t.ansi3).text_size(11).child(`${this.approvals.length} policy gate approval(s) waiting (run px approvals)`)))
      // Body list
      .child(div().relative().flex_1().min_h(0)
        .when(rows.length > 0, (e) => e
          .child(v_virtual_list("px-rows", rows.length, rows.map(() => 34), (i) => `r-${i}`,
            (range) => rows.slice(range.start, range.end).map((r) => {
              if (r.kind === "ws") {
                const w = r.ws;
                return h_flex().w_full().h(34).px(10).gap(6).items_center().border_b(1).border_color(t.border)
                  .child(div().font_semibold().truncate().child(w.name))
                  .child(div().text_size(10.5).text_color(t.dim).child(w.active_cl ? `CL#${w.active_cl}` : "default"))
                  .child(div().flex_1())
                  .child(div().text_size(10.5).text_color(t.muted).child(`${w.opened_total}f`))
                  .when(w.overlaps.length > 0, (el) => el.child(div().px(4).rounded(4).bg(t.ansi1 + "26").text_color(t.ansi1).text_size(10).child(`!${w.overlaps.length}`)));
              }
              if (r.kind === "overlap") {
                return h_flex().w_full().h(34).px(10).gap(6).items_center().bg(t.ansi1 + "10")
                  .child(div().text_size(10).font_semibold().text_color(t.ansi1).child(r.ov.conflict_type))
                  .child(div().flex_1().truncate().text_size(11).font_family(settings().font_family ?? "JetBrains Mono").child(r.ov.depot_path));
              }
              return h_flex().w_full().h(34).px(10).gap(6).items_center().bg(t.ansi3 + "12")
                .child(div().text_size(10).font_semibold().text_color(t.ansi3).child(`GATE ${r.ap.id}`))
                .child(div().flex_1().truncate().text_size(11).child(r.ap.command_preview));
            })).track_scroll(this.scroll).size_full())
          .child(Scrollbar.vertical("px-rows").absolute().inset_0()))
        .when(rows.length === 0 && !this.error, (e) => e.child(div().p(12).text_color(t.dim).child("No workspaces registered in px yet. Run `px init` inside a P4 client root."))));
  }
}
