// Multi-workspace collapsible Perforce tree (Workspace -> Pending CL -> File) with inline unified diff.
// Strictly read-only: queries `px tree --json` and `px file-diff --json`.
import { div } from "gpui-kit";
import { v_flex, h_flex, Scrollbar, v_virtual_list, VirtualListScrollHandle } from "gpui-base";
import {
  spaces, panes, focused, layout, window, theme, settings,
  run, shared, setShared, openOverlay, closeOverlay, props, nextCommand,
} from "herdr";
import * as PX from "./px.js";

const POLL_MS = 6000;
const HUNG_MS = 45000;
const BIG_CL = 200;
const WS_ROW = 32;
const CL_ROW = 28;
const FILE_ROW = 25;
const { MOD, SELECTION } = PX;

function visibleMod(node, mod) {
  if (!node || node.hidden) return false;
  if (node.type === "block") return node.content?.mod === mod;
  const kids = node.children ?? [];
  if (node.type === "stack") return visibleMod(kids.find((c) => c.id === node.active) ?? kids[0], mod);
  return kids.some((c) => visibleMod(c, mod));
}

const fileKey = (wsId, depot) => `${wsId}\0${depot}`;

export function copyMenu() {
  const t = theme(), { menu, overlay } = props();
  return v_flex().id("px-menu").w_full().p(4).gap(1).text_size(12.5).text_color(t.foreground).children(
    (menu ?? []).map((item, i) =>
      h_flex().id(`px-menu-${i}`).h(28).px(10).items_center().rounded(6).cursor_pointer().hover((s) => s.bg(t.hover))
        .on_click((_e, cx) => {
          if (item.action === "review" && item.target) {
            closeOverlay(overlay);
            PX.launchReview(item.target, item.workspaceId, item.cl, Boolean(item.shelved)).catch(() => {});
          } else {
            cx.write_to_clipboard(item.text ?? "");
            closeOverlay(overlay);
          }
        })
        .child(div().truncate().child(item.label)))
  );
}

export class Panel {
  init(cx) {
    this.collapsed = JSON.parse(localStorage.getItem("px-sidecar-collapsed") ?? "{}");
    this.size = { width: 380, height: 640 };
    this.lastPoll = 0;
    this.visible = false;
    this.runId = 0;
    this.busy = false;
    this.busySince = 0;
    this.manual = false;
    this.again = false;
    this.space = null;
    this.target = null;
    this.reset();
    this.handle = cx.focus_handle();
    this.scroll = VirtualListScrollHandle.new();
    cx.timer.every(1200, (cx) => this.tick(cx, false));
    cx.spawn(async (cx) => { for (;;) { const c = await nextCommand(); this.command(c, cx); } });
  }

  reset() {
    this.tree = null;
    this.sig = null;
    this.rows = [];
    this.sizes = [];
    this.wsBy = new Map();
    this.clBy = new Map();
    this.fileBy = new Map();
    this.error = null;
    this.loaded = false;
    this.selKey = null;
    this.picked = false;
    this.diff = { rows: [], note: null, added: 0, deleted: 0, isBinary: false, width: 300, loading: false };
  }

  isShown() { return visibleMod(layout(), MOD); }
  isActive() { return window()?.active !== false; }

  tick(cx, force = false) {
    try {
      if (!this.isShown()) { this.visible = false; return; }
      const space = spaces().find((s) => s.active);
      if (!space) return;
      const now = Date.now();
      const fresh = !this.visible || space.id !== this.space || !this.loaded;
      this.visible = true;
      if (!force && !fresh && !this.isActive()) return;
      if (force || fresh || now - this.lastPoll >= POLL_MS) {
        this.refresh(space, cx, force);
      }
    } catch (e) {
      this.error = PX.explain(e?.message ?? e);
      this.busy = false;
    }
  }

  refresh(space, cx, force) {
    const now = Date.now();
    if (this.busy && now - this.busySince < HUNG_MS) {
      this.again = true;
      return;
    }
    const target = PX.activeTarget(space);
    if (!target) {
      this.error = "Open a terminal inside a registered Perforce workspace";
      this.loaded = false;
      cx.notify();
      return;
    }
    if (space.id !== this.space) {
      this.space = space.id;
      this.reset();
    }
    this.target = target;
    const runId = ++this.runId;
    const live = () => this.runId === runId;
    this.busy = true;
    this.busySince = now;
    this.lastPoll = now;

    cx.spawn(async (cx) => {
      let changed = false;
      try {
        const tree = await PX.fetchTree(target, false);
        if (!live() || this.space !== space.id) return;
        const sig = JSON.stringify([tree.workspaces, tree.active_overlaps, tree.pending_approvals]);
        if (this.error) { this.error = null; changed = true; }
        if (sig !== this.sig || !this.loaded) {
          this.sig = sig;
          this.tree = tree;
          this.loaded = true;
          this.rebuild();
          changed = true;
          const still = this.selKey && this.fileBy.get(this.selKey);
          if (this.selKey && !still) {
            this.select(null);
          } else if (still && (force || (!this.diff.rows.length && !this.diff.note))) {
            this.loadDiff(cx);
          }
          if (!this.selKey && !this.picked) {
            const first = this.firstFileEntry();
            if (first) {
              this.select(first);
              this.loadDiff(cx);
            }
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
    localStorage.setItem("px-sidecar-collapsed", JSON.stringify(this.collapsed));
  }

  rebuild() {
    const rows = [];
    this.wsBy = new Map();
    this.clBy = new Map();
    this.fileBy = new Map();
    const workspaces = this.tree?.workspaces ?? [];
    for (const ws of workspaces) {
      this.wsBy.set(ws.workspace_id, ws);
      const wsCollapsed = this.isWsCollapsed(ws.workspace_id);
      rows.push({ kind: "ws", ws, collapsed: wsCollapsed });
      if (wsCollapsed) continue;
      for (const cl of ws.changelists ?? []) {
        const ck = `${ws.workspace_id}\0${cl.change}`;
        this.clBy.set(ck, { ws, cl });
        const clCollapsed = this.isClCollapsed(ws.workspace_id, cl);
        rows.push({ kind: "cl", ws, cl, collapsed: clCollapsed });
        if (clCollapsed) continue;
        for (const f of cl.files ?? []) {
          const fk = fileKey(ws.workspace_id, f.depot_path);
          this.fileBy.set(fk, { ws, cl, f });
          rows.push({ kind: "file", ws, cl, f, fk });
        }
      }
    }
    this.rows = rows;
    this.sizes = rows.map((r) => (r.kind === "ws" ? WS_ROW : r.kind === "cl" ? CL_ROW : FILE_ROW));
  }

  firstFileEntry() {
    const row = this.rows.find((r) => r.kind === "file");
    return row ? { ws: row.ws, cl: row.cl, f: row.f, fk: row.fk } : null;
  }

  toggleWs(wsId, cx) {
    this.collapsed[this.wsFoldKey(wsId)] = !this.isWsCollapsed(wsId);
    this.saveFold();
    this.rebuild();
    cx.notify();
  }

  toggleCl(wsId, cl, cx) {
    this.collapsed[this.clFoldKey(wsId, cl.change)] = !this.isClCollapsed(wsId, cl);
    this.saveFold();
    this.rebuild();
    cx.notify();
  }

  select(entry) {
    this.selKey = entry ? entry.fk : null;
    this.diff = {
      rows: [], note: null, added: 0, deleted: 0, isBinary: false, width: 300,
      loading: Boolean(entry),
    };
    const all = { ...(shared(SELECTION) ?? {}) };
    if (entry && this.target) {
      const { ws, cl, f } = entry;
      all[this.space] = {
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
        exclusive: f.exclusive,
        ourLock: f.our_lock,
        otherLock: f.other_lock,
        overlaps: f.overlaps ?? [],
        cwd: this.target.cwd,
        on: this.target.on ?? null,
      };
    } else if (this.space) {
      delete all[this.space];
    }
    setShared(SELECTION, all);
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
        const rows = PX.diffRows(res.lines);
        diff = {
          rows,
          note: res.note ?? null,
          added: res.added ?? 0,
          deleted: res.deleted ?? 0,
          isBinary: Boolean(res.is_binary),
          width: PX.diffWidth(rows, 75),
          loading: false,
        };
      } catch (e) {
        diff = {
          rows: [],
          note: `Cannot load diff: ${PX.explain(e?.message ?? e)}`,
          added: 0,
          deleted: 0,
          isBinary: false,
          width: 300,
          loading: false,
        };
      }
      if (this.token !== token || this.selKey !== fk) return;
      this.diff = diff;
      cx.notify();
    });
  }

  expand() {
    const space = spaces().find((s) => s.active);
    const tab = space?.tabs?.find((x) => x.active);
    if (!tab) return;
    const inTab = panes().filter((p) => p.tab === tab.id);
    const open = inTab.find((p) => p.mod === MOD);
    if (open) return run("pane.focus", { pane: open.pane });
    const f = focused();
    const base = inTab.find((p) => p.pane === f?.pane && !p.mod) ?? inTab.find((p) => !p.mod) ?? inTab[0];
    run("pane.split", {
      direction: "right",
      ...(base ? { pane: base.pane } : {}),
      mod: MOD,
      props: { view: "diff", space: space.id },
    });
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
      if (hit) this.pick({ ...hit, fk }, cx);
    }
  }

  itemMenu(key) {
    const show = (items) => openOverlay({
      mod: MOD, kind: "popup", width: 240, height: items.length * 29 + 10, props: { menu: items },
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
      if (hit) show([
        { label: "Copy depot path", text: hit.f.depot_path },
        ...(hit.f.local_path ? [{ label: "Copy local path", text: hit.f.local_path }] : []),
        { label: `Copy client (${hit.ws.p4client})`, text: hit.ws.p4client },
      ]);
    }
  }

  // Keyboard: ↑/↓ (k/j) across files, ←/→ (h/l) fold/unfold CL or workspace, Enter wide diff, r refresh.
  key(e, cx) {
    if (e.modifiers?.control || e.modifiers?.alt || e.modifiers?.platform) return;
    const map = {
      down: "next", j: "next",
      up: "prev", k: "prev",
      enter: "expand",
      r: "refresh",
      left: "fold", h: "fold",
      right: "unfold", l: "unfold",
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
    if (c === "expand") {
      if (this.selKey) this.expand();
      return;
    }
    const files = this.rows.map((r, i) => [r, i]).filter(([r]) => r.kind === "file");
    if (c === "next" || c === "prev") {
      if (!files.length) return;
      const at = files.findIndex(([r]) => r.fk === this.selKey);
      const to = at < 0
        ? (c === "next" ? 0 : files.length - 1)
        : Math.max(0, Math.min(files.length - 1, at + (c === "next" ? 1 : -1)));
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

  wsRow(row, t) {
    const { ws, collapsed } = row;
    const isReviewer = ws.role === "reviewer";
    const roleColor = isReviewer ? t.ansi5 : t.ansi2;
    const ovCount = (this.tree?.active_overlaps ?? []).filter(
      (o) => o.primary_client === ws.p4client || o.conflicting_client === ws.p4client
    ).length;
    return h_flex().w_full().overflow_hidden().h(WS_ROW).flex_none().px(6).gap(6).items_center().rounded(6).cursor_pointer()
      .bg(t.raised).hover((s) => s.bg(t.hover))
      .tooltip(`${ws.name} (${ws.role})\nclient: ${ws.p4client}\nroot: ${ws.root_path}`)
      .child(div().w(12).flex_none().text_size(11).text_color(t.dim).child(collapsed ? "▸" : "▾"))
      .child(div().flex_none().font_semibold().text_size(12).text_color(t.foreground).child(ws.name))
      .child(div().flex_none().px(5).py(0.5).rounded(4).bg(roleColor + "24").text_size(9.5).font_semibold().text_color(roleColor).child(ws.role))
      .when(Boolean(ws.active_cl), (e) => e.child(div().flex_none().px(5).py(0.5).rounded(4).bg(t.ansi4 + "24").text_size(9.5).text_color(t.ansi4).child(`CL #${ws.active_cl}`)))
      .child(div().flex_1().min_w(0).truncate().text_size(10.5).text_color(t.dim).child(ws.p4client))
      .when(ovCount > 0, (e) => e.child(div().flex_none().px(4).rounded(4).bg(t.ansi1 + "28").text_size(9.5).font_semibold().text_color(t.ansi1).child(`OVERLAP`)))
      .child(div().flex_none().px(5).rounded(4).border_1().border_color(t.border).text_size(10).text_color(t.muted).child(`${ws.opened_total}f`));
  }

  clRow(row, t) {
    const { cl, collapsed } = row;
    const title = cl.change === "default" ? "default" : `CL #${cl.change}`;
    const first = (cl.description || "").split("\n")[0];
    return h_flex().w_full().overflow_hidden().h(CL_ROW).flex_none().pl(16).pr(6).gap(6).items_center().rounded(6).cursor_pointer()
      .hover((s) => s.bg(t.hover))
      .tooltip(cl.change === "default" ? "Default changelist" : `CL #${cl.change}\n${cl.description || "(no description)"}`)
      .child(div().w(12).flex_none().text_size(10.5).text_color(t.dim).child(collapsed ? "▸" : "▾"))
      .child(div().flex_none().font_semibold().text_size(11.5).text_color(t.foreground).child(title))
      .child(div().flex_1().min_w(0).truncate().text_size(11.5).text_color(t.muted).child(cl.change === "default" ? "" : (first || "(no description)")))
      .when(cl.shelved, (e) => e.child(div().flex_none().px(5).rounded(4).bg(t.ansi5 + "26").text_size(10).text_color(t.ansi5).child(`${Math.max(1, cl.shelved_count)} shelved`)))
      .child(div().flex_none().px(4).rounded(4).border_1().border_color(t.border).text_size(9.5).text_color(t.muted).child(String(cl.files?.length ?? 0)));
  }

  fileRow(row, t, c) {
    const { f, fk } = row;
    const parts = (f.rel_path || f.depot_path).split("/");
    const name = parts.pop();
    const dir = parts.length ? parts.join("/") + "/" : "";
    const binary = PX.isBinary(f.file_type);
    const hasOverlap = (f.overlaps?.length ?? 0) > 0;
    const hasLock = f.exclusive || f.our_lock || f.other_lock;
    const tip = [
      f.depot_path,
      `${f.action} · ${f.file_type || "?"} · have #${f.have_rev ?? "–"} · head #${f.head_rev ?? "–"}`,
      ...(f.exclusive ? ["Exclusive checkout (+l)"] : []),
      ...(f.our_lock ? ["Locked by you"] : []),
      ...(f.other_lock ? ["Locked by another user"] : []),
      ...(hasOverlap ? [`Overlap with: ${f.overlaps.join(", ")}`] : []),
    ].join("\n");

    return h_flex().w_full().overflow_hidden().h(FILE_ROW).flex_none().pl(30).pr(8).gap(5).items_center().rounded(5).cursor_pointer()
      .when(this.selKey === fk, (e) => e.bg(t.selected))
      .hover((s) => s.bg(t.hover))
      .tooltip(tip)
      .child(PX.actionBadge(f.action, t))
      .child(h_flex().flex_1().min_w(0)
        .child(div().min_w(0).flex_shrink(1).truncate().text_ellipsis_start().text_size(11.5).text_color(t.dim).child(dir))
        .child(div().flex_shrink(0).min_w(0).max_w(190).truncate().text_size(11.5).text_color(f.action.includes("delete") ? t.muted : t.foreground).child(name)))
      .when(hasLock, (e) => e.child(div().flex_none().px(4).rounded(3).bg((f.other_lock ? t.ansi1 : t.ansi3) + "28")
        .text_size(9.5).font_semibold().text_color(f.other_lock ? t.ansi1 : t.ansi3)
        .child(f.exclusive ? "+l LOCK" : "LOCK")))
      .when(hasOverlap, (e) => e.child(div().flex_none().px(4).rounded(3).bg(t.ansi1 + "28")
        .text_size(9.5).font_semibold().text_color(t.ansi1).child("OVERLAP")))
      .when(binary, (e) => e.child(div().flex_none().text_size(10).text_color(t.dim).child("bin")))
      .children(PX.statChips(f.added ?? 0, f.deleted ?? 0, t, c));
  }

  render(cx) {
    const active = spaces().find((s) => s.active)?.id ?? null;
    const idle = !this.busy && Date.now() - this.lastPoll;
    if (this.isShown() && (!this.visible || active !== this.space || (!this.loaded && idle > 2000) || (this.isActive() && idle > POLL_MS))) {
      this.tick(cx, false);
    }

    const t = theme();
    const c = PX.palette(settings().dark !== false);
    const workspaces = this.tree?.workspaces ?? [];
    const overlaps = this.tree?.active_overlaps ?? [];
    const approvals = this.tree?.pending_approvals ?? [];
    const totalFiles = workspaces.reduce((acc, w) => acc + (w.opened_total ?? 0), 0);
    const sel = this.selKey ? this.fileBy.get(this.selKey) : null;

    const listContent = this.sizes.reduce((a, b) => a + b, 0) + 8;
    const listH = sel ? Math.max(110, Math.min(listContent, Math.max(150, (this.size.height - 42) * 0.48))) : null;

    const selAdded = this.diff.added || sel?.f?.added || 0;
    const selDeleted = this.diff.deleted || sel?.f?.deleted || 0;
    const selName = sel ? (sel.f.rel_path || sel.f.depot_path).split("/").pop() : "";

    return v_flex().id("perforce-sidecar").size_full().min_h(0).rounded(10).overflow_hidden()
      .bg(t.background).border_1().border_color(t.border).text_color(t.foreground).text_size(12.5)
      .on_size_change((size, cx) => { this.size = size; cx.notify(); })
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      // Header
      .child(h_flex().h(40).flex_none().px(12).gap(8).items_center().border_b(1).border_color(t.border)
        .child(div().font_semibold().child("P4 Sidecar"))
        .when(this.loaded, (e) => e.child(div().px(5).py(1).rounded(4).border_1().border_color(t.border).text_size(10).text_color(t.muted)
          .child(`${workspaces.length} ws · ${totalFiles}f`)))
        .child(div().flex_1())
        .child(div().id("px-refresh").px(6).py(2).rounded(5).cursor_pointer().text_size(11).text_color(t.dim)
          .hover((s) => s.bg(t.hover).text_color(t.foreground))
          .tooltip("Refresh all workspaces (r)")
          .on_click((_e, cx) => { this.manual = true; this.tick(cx, true); cx.notify(); })
          .child(this.busy ? "…" : "↻ Refresh")))
      // Alert & GATE banners
      .when(Boolean(this.error), (e) => e.child(div().flex_none().px(12).py(5).bg(t.ansi1 + "18").text_color(t.ansi1).text_size(11).child(this.error)))
      .when(overlaps.length > 0, (e) => e.child(div().flex_none().px(12).py(5).bg(t.ansi1 + "22").text_color(t.ansi1).text_size(11).font_semibold()
        .child(`! ${overlaps.length} cross-workspace overlap / lock alert${overlaps.length === 1 ? "" : "s"}`)))
      .when(approvals.length > 0, (e) => e.child(div().flex_none().px(12).py(5).bg(t.ansi3 + "22").text_color(t.ansi3).text_size(11).font_semibold()
        .child(`GATE · ${approvals.length} policy approval${approvals.length === 1 ? "" : "s"} waiting (run px approvals)`)))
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
        .when(!this.rows.length && !this.error, (e) => e.child(div().p(12).text_color(t.dim)
          .child(this.loaded ? "No workspaces registered in px yet. Run `px init` inside a P4 client root." : "Loading workspaces…"))))
      // Inline unified diff viewer (bottom half)
      .when(Boolean(sel), (e) => e
        .child(h_flex().h(32).flex_none().pl(10).pr(6).gap(6).items_center().border_b(1).border_color(t.border).bg(t.raised)
          .child(PX.actionBadge(sel.f.action, t))
          .child(div().flex_none().px(5).py(0.5).rounded(4).border_1().border_color(t.border).text_size(10).text_color(t.muted).child(sel.ws.name))
          .child(div().flex_1().min_w(0).truncate().text_size(11.5).font_semibold().tooltip(`${sel.ws.p4client}\n${sel.f.depot_path}`).child(selName))
          .children(PX.statChips(selAdded, selDeleted, t, c))
          .child(div().id("px-expand").px(5).py(2).flex_none().rounded(5).cursor_pointer().text_size(11).text_color(t.dim)
            .hover((s) => s.bg(t.hover).text_color(t.foreground))
            .tooltip("Open wide diff pane (Enter)")
            .on_click(() => this.expand())
            .child("⤢"))
          .child(div().id("px-close-diff").px(5).py(2).flex_none().rounded(5).cursor_pointer().text_size(11).text_color(t.dim)
            .hover((s) => s.bg(t.hover).text_color(t.foreground))
            .tooltip("Close inline diff")
            .on_click((_e, cx) => { this.picked = true; this.select(null); cx.notify(); })
            .child("×")))
        .child(div().flex_1().min_h(0).relative().font_family(settings().font_family ?? "JetBrains Mono").text_size(11)
          .child(div().id("px-diff-x").size_full().overflow_x_scrollbar()
            .child(div().w_full().min_w(this.diff.width).h_full().child(
              v_virtual_list("px-diff", this.diff.rows.length, 20, (i) => String(i),
                (range) => this.diff.rows.slice(range.start, range.end).map((row) => PX.diffRow(row, t, false, c))
              ).size_full()
            )))
          .child(Scrollbar.vertical("px-diff").viewport_from_layout().absolute().inset_0())
          .when(this.diff.loading || (Boolean(this.diff.note) && !this.diff.rows.length), (el) =>
            el.child(div().absolute().top(8).left(0).right(0).px(12).text_size(11.5).text_color(t.dim)
              .child(this.diff.loading ? "Loading diff…" : this.diff.note)))
          .when(Boolean(this.diff.note) && this.diff.rows.length > 0, (el) =>
            el.child(div().absolute().bottom(0).left(0).right(0).px(12).py(3).bg(t.raised).text_color(t.dim).child(this.diff.note)))));
  }
}
