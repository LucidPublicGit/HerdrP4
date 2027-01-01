use crate::store::{
    AuditEvent, CachedOpenedFile, ChangelistRecord, OverlapEvent, PolicyApproval, SessionRecord,
    Store, WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub generated_at: String,
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<SessionRecord>,
    pub changelists: Vec<ChangelistRecord>,
    pub opened_files: Vec<CachedOpenedFile>,
    pub active_overlaps: Vec<OverlapEvent>,
    pub approvals: Vec<PolicyApproval>,
    pub recent_audit: Vec<AuditEvent>,
}

pub fn collect_dashboard_snapshot(store: &Store) -> Result<DashboardSnapshot> {
    Ok(DashboardSnapshot {
        generated_at: chrono::Utc::now().to_rfc3339(),
        workspaces: store.list_workspaces()?,
        sessions: store.list_sessions()?,
        changelists: store.list_changelists(None)?,
        opened_files: store.list_cached_opened_files(None)?,
        active_overlaps: store.list_active_overlaps()?,
        approvals: store.list_approvals(None)?,
        recent_audit: store.list_audit_events(20)?,
    })
}

/// Launch P4V, P4Merge, VS Code, or custom diff command for a workspace / CL.
pub fn launch_external_diff(
    tool: &str,
    p4port: &str,
    p4user: &str,
    p4client: &str,
    cl_number: Option<i64>,
    file_path: Option<&str>,
) -> Result<String> {
    let lower = tool.to_ascii_lowercase();
    match lower.as_str() {
        "p4v" => {
            let mut cmd = Command::new("p4v");
            cmd.args(["-p", p4port, "-u", p4user, "-c", p4client]);
            if let Some(cl) = cl_number {
                cmd.args(["-cmd", &format!("describe {cl}")]);
            }
            cmd.spawn()
                .map_err(|e| anyhow!("failed launching p4v: {e} (is P4V on PATH?)"))?;
            Ok(format!("Launched P4V for client {p4client}"))
        }
        "p4merge" => {
            let target = file_path.ok_or_else(|| anyhow!("p4merge requires a file path"))?;
            Command::new("p4merge")
                .arg(target)
                .spawn()
                .map_err(|e| anyhow!("failed launching p4merge: {e}"))?;
            Ok(format!("Launched P4Merge for {target}"))
        }
        "vscode" | "code" => {
            let target = file_path.unwrap_or(".");
            Command::new("code")
                .arg(target)
                .spawn()
                .map_err(|e| anyhow!("failed launching VS Code: {e}"))?;
            Ok(format!("Launched VS Code for {target}"))
        }
        other => {
            let mut cmd = Command::new(other);
            if let Some(f) = file_path {
                cmd.arg(f);
            }
            cmd.spawn()
                .map_err(|e| anyhow!("failed launching diff tool `{other}`: {e}"))?;
            Ok(format!("Launched `{other}`"))
        }
    }
}

/// Render a compact single-line terminal prompt segment for Herdr panes / PowerShell / zsh.
pub fn format_prompt_segment(
    client: &str,
    active_cl: Option<i64>,
    opened_count: usize,
    locked_count: usize,
    overlap_count: usize,
    pending_approvals: usize,
) -> String {
    let mut parts = vec![format!("p4:{client}")];
    if let Some(cl) = active_cl {
        parts.push(format!("CL#{cl}"));
    } else {
        parts.push("CL:default".to_string());
    }
    parts.push(format!("{opened_count}f"));
    if locked_count > 0 {
        parts.push(format!("L{locked_count}"));
    }
    if overlap_count > 0 {
        parts.push(format!("!OVL:{overlap_count}"));
    }
    if pending_approvals > 0 {
        parts.push(format!("GATE:{pending_approvals}"));
    }
    format!("[{}]", parts.join(" "))
}

/// Render a self-contained HTML companion status dashboard from a `DashboardSnapshot` and optional diff preview.
pub fn render_dashboard_html(
    snap: &DashboardSnapshot,
    diff_title: Option<&str>,
    diff_text: Option<&str>,
) -> String {
    let total_ws = snap.workspaces.len();
    let total_cls = snap.changelists.len();
    let total_files = snap.opened_files.len();
    let total_overlaps = snap.active_overlaps.len();
    let pending_gates = snap
        .approvals
        .iter()
        .filter(|a| a.status == "pending")
        .count();

    let mut ws_rows = String::new();
    for ws in &snap.workspaces {
        let ws_files: Vec<&CachedOpenedFile> = snap
            .opened_files
            .iter()
            .filter(|f| f.p4client == ws.p4client)
            .collect();
        let ws_cls: Vec<&ChangelistRecord> = snap
            .changelists
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .collect();
        let ws_session = snap.sessions.iter().find(|s| s.workspace_id == ws.id);
        let herdr_badge = ws_session
            .and_then(|s| s.herdr_ref.as_deref())
            .map(|r| format!("<span class='chip chip-info'>herdr:{}</span>", escape_html(r)))
            .unwrap_or_else(|| "<span class='chip chip-muted'>unattached</span>".to_string());
        let active_cl_badge = ws_session
            .and_then(|s| s.active_cl)
            .map(|cl| format!("<span class='chip chip-accent'>CL #{cl}</span>"))
            .unwrap_or_else(|| "<span class='chip chip-muted'>none</span>".to_string());
        let role_class = if ws.role == "reviewer" {
            "chip-purple"
        } else {
            "chip-ok"
        };

        let mut cl_blocks = String::new();
        for cl in &ws_cls {
            let cl_str = cl.cl_number.to_string();
            let cl_files: Vec<&CachedOpenedFile> = ws_files
                .iter()
                .copied()
                .filter(|f| f.cl_number == cl_str)
                .collect();
            let shelve_badge = if cl.shelved {
                format!(
                    "<span class='chip chip-purple'>{} shelved</span>",
                    cl.shelved_count.max(1)
                )
            } else {
                String::new()
            };
            let task_badge = cl
                .task_key
                .as_deref()
                .map(|t| format!("<span class='chip chip-muted'>task:{}</span>", escape_html(t)))
                .unwrap_or_default();

            let mut file_lis = String::new();
            for f in &cl_files {
                let act_class = match f.action.as_str() {
                    "add" | "branch" => "act-add",
                    "delete" | "move/delete" => "act-del",
                    _ => "act-edit",
                };
                let act_letter = match f.action.as_str() {
                    "add" => "A",
                    "delete" => "D",
                    "move/add" | "move/delete" => "R",
                    _ => "M",
                };
                let lock_tag = if f.exclusive || f.our_lock || f.other_lock {
                    format!(
                        "<span class='badge-warn'>{}</span>",
                        if f.other_lock {
                            "LOCKED(other)"
                        } else if f.exclusive {
                            "+l LOCK"
                        } else {
                            "LOCKED"
                        }
                    )
                } else {
                    String::new()
                };
                let is_reviewer = ws.role.eq_ignore_ascii_case("reviewer");
                let has_ovl = !is_reviewer
                    && snap
                        .active_overlaps
                        .iter()
                        .any(|o| o.depot_path == f.depot_path);
                let ovl_tag = if has_ovl {
                    "<span class='badge-danger'>OVERLAP</span>"
                } else if is_reviewer {
                    "<span class='chip chip-purple'>REVIEW</span>"
                } else {
                    ""
                };
                let (dir_part, file_part) = match f.depot_path.rsplit_once('/') {
                    Some((d, name)) => {
                        let short_dir = d
                            .strip_prefix("//depot/")
                            .or_else(|| d.strip_prefix("//"))
                            .unwrap_or(d);
                        (format!("{short_dir}/"), name.to_string())
                    }
                    None => (String::new(), f.depot_path.clone()),
                };
                file_lis.push_str(&format!(
                    "<div class='file-row'><span class='act {act_class}'>{act_letter}</span><span class='file-path' title='{}'><span class='file-dir'>{}</span><span class='file-name'>{}</span></span><span class='file-meta'>{} {} {}</span></div>",
                    escape_html(&f.depot_path),
                    escape_html(&dir_part),
                    escape_html(&file_part),
                    escape_html(&f.file_type),
                    lock_tag,
                    ovl_tag
                ));
            }
            if cl_files.is_empty() {
                file_lis.push_str("<div class='file-row empty'>No currently opened files (shelved or empty)</div>");
            }

            let first_line = cl.description.lines().next().unwrap_or("(no description)");
            cl_blocks.push_str(&format!(
                "<div class='cl-group'><div class='cl-hdr'><strong>CL #{}</strong> <span class='cl-desc'>{}</span> {} {} <span class='count-pill'>{}</span></div>{}</div>",
                cl.cl_number,
                escape_html(first_line),
                task_badge,
                shelve_badge,
                cl_files.len(),
                file_lis
            ));
        }

        // Also show default CL files if any
        let default_files: Vec<&CachedOpenedFile> = ws_files
            .iter()
            .copied()
            .filter(|f| f.cl_number == "default")
            .collect();
        if !default_files.is_empty() {
            let mut fl = String::new();
            for f in &default_files {
                fl.push_str(&format!(
                    "<div class='file-row'><span class='act act-edit'>M</span><span class='file-path'>{}</span><span class='badge-warn'>in default CL</span></div>",
                    escape_html(&f.depot_path)
                ));
            }
            cl_blocks.push_str(&format!(
                "<div class='cl-group'><div class='cl-hdr'><strong>default</strong> <span class='cl-desc'>Unclaimed edits</span><span class='count-pill'>{}</span></div>{}</div>",
                default_files.len(),
                fl
            ));
        }

        if cl_blocks.is_empty() {
            cl_blocks.push_str("<div class='file-row empty'>Clean workspace — ready for task or unshelve review</div>");
        }

        ws_rows.push_str(&format!(
            "<div class='ws-card'>
                <div class='ws-top'>
                  <div>
                    <div class='ws-title'>{} <span class='chip {role_class}'>{}</span> {herdr_badge} {active_cl_badge}</div>
                    <div class='ws-sub'>client: <code>{}</code> · root: <code>{}</code></div>
                  </div>
                  <div class='ws-count'>{} files</div>
                </div>
                <div class='ws-body'>{cl_blocks}</div>
             </div>",
            escape_html(&ws.name),
            escape_html(&ws.role),
            escape_html(&ws.p4client),
            escape_html(&ws.root_path),
            ws_files.len(),
        ));
    }

    let mut overlap_rows = String::new();
    for ov in &snap.active_overlaps {
        let sev_class = if ov.conflict_type.contains("lock") {
            "badge-danger"
        } else {
            "badge-warn"
        };
        overlap_rows.push_str(&format!(
            "<tr><td><span class='{sev_class}'>{}</span></td><td><code>{}</code></td><td><code>{}</code> vs <code>{}</code></td><td>{}</td></tr>",
            escape_html(&ov.conflict_type),
            escape_html(&ov.depot_path),
            escape_html(&ov.primary_client),
            escape_html(&ov.conflicting_client),
            escape_html(&ov.details),
        ));
    }
    if overlap_rows.is_empty() {
        overlap_rows.push_str("<tr><td colspan='4' class='empty'>No active cross-workspace overlaps or lock collisions.</td></tr>");
    }

    let mut approval_rows = String::new();
    for ap in &snap.approvals {
        let st_class = match ap.status.as_str() {
            "pending" => "badge-warn",
            "approved" | "consumed" => "chip-ok",
            _ => "badge-danger",
        };
        approval_rows.push_str(&format!(
            "<tr><td><code>{}</code></td><td><span class='chip {st_class}'>{}</span></td><td><code>{}</code></td><td>{}</td></tr>",
            escape_html(&ap.id),
            escape_html(&ap.status),
            escape_html(&ap.command_preview),
            escape_html(&ap.reason),
        ));
    }
    if approval_rows.is_empty() {
        approval_rows.push_str("<tr><td colspan='4' class='empty'>No policy gate approvals queued.</td></tr>");
    }

    let diff_section = if let Some(dtext) = diff_text {
        let mut lines_html = String::new();
        for line in dtext.lines().take(60) {
            let cls = if line.starts_with("@@") {
                "diff-hunk"
            } else if line.starts_with('+') && !line.starts_with("+++") {
                "diff-add"
            } else if line.starts_with('-') && !line.starts_with("---") {
                "diff-del"
            } else {
                "diff-ctx"
            };
            lines_html.push_str(&format!("<div class='{cls}'>{}</div>", escape_html(line)));
        }
        format!(
            "<div class='panel'>
               <div class='panel-hdr'><span>Unified Diff Preview</span><code>{}</code></div>
               <div class='diff-box'>{lines_html}</div>
             </div>",
            escape_html(diff_title.unwrap_or("p4 diff -du"))
        )
    } else {
        String::new()
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>px · Perforce Sidecar for Herdr</title>
<style>
  :root {{
    --bg: var(--background, #0f1117);
    --fg: var(--foreground, #e6edf3);
    --mut: var(--muted-foreground, #8b949e);
    --crd: var(--card, #161b22);
    --brd: var(--border, #2b323d);
    --acc: var(--primary, #58a6ff);
    --ok: var(--success, #3fb950);
    --wrn: var(--warning, #d29922);
    --err: var(--destructive, #f85149);
    --purp: #a371f7;
    --mono: var(--font-mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    --sans: var(--font-sans, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif);
    --rad: var(--radius, 8px);
  }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font-family: var(--sans); color: var(--fg); font-size: 13px; line-height: 1.45; }}
  code {{ font-family: var(--mono); font-size: 11.5px; }}
  .wrap {{ display: flex; flex-direction: column; gap: 14px; }}
  .kpis {{ display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 10px; }}
  .kpi {{ background: var(--crd); border: 1px solid var(--brd); border-radius: var(--rad); padding: 12px 14px; }}
  .kpi-label {{ font-size: 11px; color: var(--mut); text-transform: uppercase; letter-spacing: 0.04em; }}
  .kpi-val {{ font-size: 22px; font-weight: 700; margin-top: 4px; }}
  .kpi-val.warn {{ color: var(--wrn); }}
  .kpi-val.err {{ color: var(--err); }}
  .kpi-val.ok {{ color: var(--ok); }}
  .panel {{ background: var(--crd); border: 1px solid var(--brd); border-radius: var(--rad); overflow: hidden; }}
  .panel-hdr {{ display: flex; justify-content: space-between; align-items: center; padding: 10px 14px; border-bottom: 1px solid var(--brd); font-weight: 600; font-size: 12.5px; }}
  .ws-grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(310px, 1fr)); gap: 12px; padding: 12px; }}
  .ws-card {{ border: 1px solid var(--brd); border-radius: var(--rad); overflow: hidden; background: rgba(127,127,127,0.04); }}
  .ws-top {{ display: flex; justify-content: space-between; align-items: flex-start; gap: 8px; padding: 10px 12px; border-bottom: 1px solid var(--brd); }}
  .ws-title {{ font-weight: 600; display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }}
  .ws-sub {{ font-size: 11px; color: var(--mut); margin-top: 3px; word-break: break-all; }}
  .ws-count {{ font-size: 11px; color: var(--mut); white-space: nowrap; }}
  .ws-body {{ padding: 8px 10px; display: flex; flex-direction: column; gap: 8px; }}
  .cl-group {{ border: 1px solid var(--brd); border-radius: 6px; overflow: hidden; }}
  .cl-hdr {{ display: flex; flex-wrap: wrap; align-items: center; gap: 6px; padding: 6px 8px; background: rgba(127,127,127,0.07); font-size: 12px; }}
  .cl-desc {{ color: var(--mut); flex: 1; min-width: 120px; }}
  .count-pill {{ font-size: 10.5px; border: 1px solid var(--brd); border-radius: 99px; padding: 1px 6px; color: var(--mut); }}
  .file-row {{ display: flex; align-items: center; gap: 8px; padding: 5px 8px; border-top: 1px solid rgba(127,127,127,0.12); font-size: 11.5px; }}
  .file-row.empty {{ color: var(--mut); font-style: italic; }}
  .file-path {{ font-family: var(--mono); flex: 1; min-width: 0; display: flex; overflow: hidden; }}
  .file-dir {{ color: var(--mut); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; flex-shrink: 1; }}
  .file-name {{ color: var(--fg); white-space: nowrap; flex-shrink: 0; font-weight: 500; }}
  .file-meta {{ display: flex; gap: 5px; align-items: center; font-size: 10.5px; color: var(--mut); white-space: nowrap; }}
  .act {{ width: 16px; text-align: center; font-weight: 700; font-family: var(--mono); }}
  .act-edit {{ color: var(--acc); }}
  .act-add {{ color: var(--ok); }}
  .act-del {{ color: var(--err); }}
  .chip {{ display: inline-flex; align-items: center; padding: 1px 6px; border-radius: 4px; font-size: 10.5px; font-weight: 600; border: 1px solid transparent; white-space: nowrap; }}
  .chip-ok {{ background: rgba(63,185,80,0.16); color: var(--ok); }}
  .chip-info {{ background: rgba(88,166,255,0.16); color: var(--acc); }}
  .chip-accent {{ background: rgba(88,166,255,0.22); color: var(--acc); border-color: rgba(88,166,255,0.35); }}
  .chip-purple {{ background: rgba(163,113,247,0.18); color: var(--purp); }}
  .chip-muted {{ background: rgba(127,127,127,0.15); color: var(--mut); }}
  .badge-warn {{ background: rgba(210,153,34,0.18); color: var(--wrn); padding: 1px 6px; border-radius: 4px; font-size: 10px; font-weight: 700; white-space: nowrap; }}
  .badge-danger {{ background: rgba(248,81,73,0.18); color: var(--err); padding: 1px 6px; border-radius: 4px; font-size: 10px; font-weight: 700; white-space: nowrap; }}
  .tbl-wrap {{ overflow-x: auto; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 12px; }}
  th, td {{ text-align: left; padding: 8px 10px; border-bottom: 1px solid var(--brd); vertical-align: top; word-break: break-word; }}
  th {{ color: var(--mut); font-weight: 600; font-size: 11px; text-transform: uppercase; letter-spacing: 0.03em; white-space: nowrap; }}
  td.empty {{ color: var(--mut); font-style: italic; }}
  .diff-box {{ font-family: var(--mono); font-size: 11px; padding: 8px 0; overflow-x: auto; }}
  .diff-box > div {{ padding: 1px 12px; white-space: pre; }}
  .diff-hunk {{ background: rgba(88,166,255,0.12); color: var(--acc); font-weight: 600; }}
  .diff-add {{ background: rgba(63,185,80,0.18); color: var(--ok); border-left: 3px solid var(--ok); }}
  .diff-del {{ background: rgba(248,81,73,0.18); color: var(--err); border-left: 3px solid var(--err); }}
  .diff-ctx {{ color: var(--mut); border-left: 3px solid transparent; }}
</style>
</head>
<body>
<div class="wrap">
  <div class="kpis">
    <div class="kpi"><div class="kpi-label">Workspaces</div><div class="kpi-val">{total_ws}</div></div>
    <div class="kpi"><div class="kpi-label">Pending CLs</div><div class="kpi-val">{total_cls}</div></div>
    <div class="kpi"><div class="kpi-label">Opened Files</div><div class="kpi-val">{total_files}</div></div>
    <div class="kpi"><div class="kpi-label">Active Overlaps</div><div class="kpi-val {ovl_cls}">{total_overlaps}</div></div>
    <div class="kpi"><div class="kpi-label">Pending Gates</div><div class="kpi-val {gate_cls}">{pending_gates}</div></div>
  </div>

  <div class="panel">
    <div class="panel-hdr"><span>Multi-Workspace Pending Changelists &amp; Herdr Session Bindings</span><code>px status · synced {}</code></div>
    <div class="ws-grid">{ws_rows}</div>
  </div>

  <div class="panel">
    <div class="panel-hdr"><span>Cross-Workspace Lock &amp; Overlap Guardrails</span><code>px check-locks</code></div>
    <div class="tbl-wrap">
      <table>
        <thead><tr><th>Type</th><th>Depot Path</th><th>Clients</th><th>Details</th></tr></thead>
        <tbody>{overlap_rows}</tbody>
      </table>
    </div>
  </div>

  <div class="panel">
    <div class="panel-hdr"><span>Human-in-the-Loop Policy Gate Queue</span><code>px approvals / px approve &lt;id&gt;</code></div>
    <div class="tbl-wrap">
      <table>
        <thead><tr><th>ID</th><th>Status</th><th>Command</th><th>Reason</th></tr></thead>
        <tbody>{approval_rows}</tbody>
      </table>
    </div>
  </div>

  {diff_section}
</div>
</body>
</html>"#,
        escape_html(&snap.generated_at),
        ovl_cls = if total_overlaps > 0 { "err" } else { "ok" },
        gate_cls = if pending_gates > 0 { "warn" } else { "ok" },
    )
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
