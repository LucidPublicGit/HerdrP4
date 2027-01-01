// Zero-fork Perforce Sidecar mod for Herdr App.
//   no props                     the multi-workspace side panel (panel.js)
//   { view: "diff", space }      the wide diff pane following shared("perforce-sidecar.selection") (diff.js)
//   { menu: [{ label, text }] }  right-click copy popup menu
// Strictly read-only: queries `px tree --json` and `px file-diff --json`.
import { View } from "gpui-kit";
import { props } from "herdr";
import { Panel, copyMenu } from "./panel.js";
import { DiffPane } from "./diff.js";

export default class PerforceSidecar extends View {
  init(_props, cx) {
    const p = props() ?? {};
    this.mode = p.menu ? "menu" : p.view === "diff" ? "diff" : "panel";
    if (this.mode !== "menu") {
      this.impl = this.mode === "diff" ? new DiffPane() : new Panel();
      this.impl.init(cx);
    }
  }

  render(cx) {
    return this.mode === "menu" ? copyMenu() : this.impl.render(cx);
  }
}
