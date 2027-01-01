use crate::store::{
    AuditEvent, CachedOpenedFile, ChangelistRecord, OverlapEvent, PolicyApproval, SessionRecord,
    Store, WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardFileDiff {
    pub key: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub p4client: String,
    pub role: String,
    pub cl: String,
    pub cl_description: String,
    pub depot_path: String,
    pub rel_path: String,
    pub action: String,
    pub file_type: String,
    pub have_rev: Option<i64>,
    pub head_rev: Option<i64>,
    pub exclusive: bool,
    pub our_lock: bool,
    pub other_lock: bool,
    pub overlaps: Vec<String>,
    pub is_binary: bool,
    pub added: usize,
    pub deleted: usize,
    pub truncated: bool,
    pub note: Option<String>,
    pub lines: Vec<String>,
}

pub fn dashboard_diff_key(workspace_id: &str, depot_path: &str) -> String {
    format!("{workspace_id}::{depot_path}")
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewTemplateContext {
    pub cl: String,
    pub client: String,
    pub port: String,
    pub user: String,
    pub root: String,
    pub workspace: String,
    pub shelved: bool,
    pub diff_file: Option<String>,
}

/// Tokenize a command template into argv entries respecting single and double quotes.
/// Never invokes a shell, preventing command-injection when substituting Perforce metadata.
pub fn split_command_template(template: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        current.push(chars.next().unwrap());
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(ch);
                has_token = true;
            }
        }
    }

    if in_single || in_double {
        return Err(anyhow!("unterminated quote in review_command template"));
    }
    if has_token {
        args.push(current);
    }
    if args.is_empty() {
        return Err(anyhow!("review_command template is empty"));
    }
    Ok(args)
}

/// Expand `{cl}`, `{client}`, `{port}`, `{user}`, `{root}`, `{workspace}`, `{shelved}`,
/// and `{diff_file}` placeholders safely per argument.
pub fn expand_review_template(template: &str, ctx: &ReviewTemplateContext) -> Result<Vec<String>> {
    let raw = split_command_template(template)?;
    let shelved_flag = if ctx.shelved { "1" } else { "0" };
    let diff_file = ctx.diff_file.as_deref().unwrap_or("");
    let expanded = raw
        .into_iter()
        .map(|tok| {
            tok.replace("{cl}", &ctx.cl)
                .replace("{client}", &ctx.client)
                .replace("{port}", &ctx.port)
                .replace("{user}", &ctx.user)
                .replace("{root}", &ctx.root)
                .replace("{workspace}", &ctx.workspace)
                .replace("{shelved}", shelved_flag)
                .replace("{diff_file}", diff_file)
        })
        .collect();
    Ok(expanded)
}

/// Expand an external review URL template (`http://` or `https://` only).
pub fn expand_review_url(template: &str, ctx: &ReviewTemplateContext) -> Option<String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = trimmed
        .replace("{cl}", &ctx.cl)
        .replace("{client}", &ctx.client)
        .replace("{port}", &ctx.port)
        .replace("{user}", &ctx.user)
        .replace("{workspace}", &ctx.workspace)
        .replace("{shelved}", if ctx.shelved { "1" } else { "0" });
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}

/// Format an argv list for display in CLI output / logs.
pub fn format_argv_preview(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Execute an external review tool command without a shell.
/// When `detach` is true, spawns in background; otherwise waits and surfaces stdout/stderr errors.
pub fn launch_review_command(
    argv: &[String],
    cwd: Option<&str>,
    detach: bool,
) -> Result<String> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow!("review command has no executable"))?;

    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        if !dir.is_empty() && std::path::Path::new(dir).is_dir() {
            cmd.current_dir(dir);
        }
    }

    if detach {
        cmd.spawn()
            .map_err(|e| anyhow!("failed launching review command `{program}`: {e}"))?;
        return Ok(format!("Launched `{}`", format_argv_preview(argv)));
    }

    let output = cmd
        .output()
        .map_err(|e| anyhow!("failed running review command `{program}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        return Err(anyhow!("review command `{program}` failed: {detail}"));
    }

    if !stdout.is_empty() {
        Ok(stdout)
    } else {
        Ok(format!("Completed `{}`", format_argv_preview(argv)))
    }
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

/// Render a self-contained HTML companion status dashboard (backwards-compatible entry point).
pub fn render_dashboard_html(
    snap: &DashboardSnapshot,
    diff_title: Option<&str>,
    diff_text: Option<&str>,
) -> String {
    render_dashboard_html_interactive(snap, &[], None, diff_title, diff_text)
}

fn action_class_and_letter(action: &str) -> (&'static str, &'static str) {
    match action {
        "add" | "branch" | "import" => ("act-add", "A"),
        "delete" | "move/delete" | "purge" => ("act-del", "D"),
        "move/add" => ("act-move", "R"),
        "integrate" => ("act-edit", "I"),
        _ => ("act-edit", "M"),
    }
}

fn split_display_path(depot_path: &str) -> (String, String) {
    match depot_path.rsplit_once('/') {
        Some((d, name)) => {
            let short_dir = d
                .strip_prefix("//depot/")
                .or_else(|| d.strip_prefix("//"))
                .unwrap_or(d);
            (format!("{short_dir}/"), name.to_string())
        }
        None => (String::new(), depot_path.to_string()),
    }
}

fn render_diff_lines_html(lines: &[String]) -> String {
    let mut html = String::new();
    let mut old_ln: usize = 0;
    let mut new_ln: usize = 0;

    for line in lines {
        if line.starts_with("@@") {
            if let Some((o, n)) = parse_hunk_starts(line) {
                old_ln = o;
                new_ln = n;
            }
            html.push_str(&format!(
                "<div class='diff-row diff-hunk'><span class='diff-ln'></span><span class='diff-ln'></span><span class='diff-sign'></span><span class='diff-code'>{}</span></div>",
                escape_html(line)
            ));
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            let cur = new_ln;
            new_ln += 1;
            html.push_str(&format!(
                "<div class='diff-row diff-add'><span class='diff-ln'></span><span class='diff-ln'>{cur}</span><span class='diff-sign'>+</span><span class='diff-code'>{}</span></div>",
                escape_html(rest)
            ));
        } else if let Some(rest) = line.strip_prefix('-') {
            let cur = old_ln;
            old_ln += 1;
            html.push_str(&format!(
                "<div class='diff-row diff-del'><span class='diff-ln'>{cur}</span><span class='diff-ln'></span><span class='diff-sign'>-</span><span class='diff-code'>{}</span></div>",
                escape_html(rest)
            ));
        } else if let Some(rest) = line.strip_prefix(' ') {
            let co = old_ln;
            let cn = new_ln;
            old_ln += 1;
            new_ln += 1;
            html.push_str(&format!(
                "<div class='diff-row diff-ctx'><span class='diff-ln'>{co}</span><span class='diff-ln'>{cn}</span><span class='diff-sign'> </span><span class='diff-code'>{}</span></div>",
                escape_html(rest)
            ));
        } else {
            html.push_str(&format!(
                "<div class='diff-row diff-ctx'><span class='diff-ln'></span><span class='diff-ln'></span><span class='diff-sign'></span><span class='diff-code'>{}</span></div>",
                escape_html(line)
            ));
        }
    }
    html
}

fn parse_hunk_starts(hunk: &str) -> Option<(usize, usize)> {
    // @@ -4,9 +4,13 @@
    let after = hunk.strip_prefix("@@ -")?;
    let (old_part, rest) = after.split_once(' ')?;
    let new_part = rest.strip_prefix('+')?.split_whitespace().next()?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

/// Render a self-contained interactive multi-workspace HTML companion dashboard.
/// Clicking any file row in any workspace card immediately switches the bottom Unified Diff Viewer.
pub fn render_dashboard_html_interactive(
    snap: &DashboardSnapshot,
    file_diffs: &[DashboardFileDiff],
    initial_key: Option<&str>,
    fallback_diff_title: Option<&str>,
    fallback_diff_text: Option<&str>,
) -> String {
    render_dashboard_html_interactive_with_review_url(
        snap,
        file_diffs,
        initial_key,
        fallback_diff_title,
        fallback_diff_text,
        None,
    )
}

/// Render an interactive HTML dashboard with optional external review links on each CL header.
pub fn render_dashboard_html_interactive_with_review_url(
    snap: &DashboardSnapshot,
    file_diffs: &[DashboardFileDiff],
    initial_key: Option<&str>,
    fallback_diff_title: Option<&str>,
    fallback_diff_text: Option<&str>,
    review_url_template: Option<&str>,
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

    let diff_map: HashMap<&str, &DashboardFileDiff> = file_diffs
        .iter()
        .map(|d| (d.key.as_str(), d))
        .collect();

    let selected_diff: Option<&DashboardFileDiff> = initial_key
        .and_then(|k| diff_map.get(k).copied())
        .or_else(|| file_diffs.iter().find(|d| !d.lines.is_empty()))
        .or_else(|| file_diffs.first());
    let selected_key = selected_diff.map(|d| d.key.as_str());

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
        let is_reviewer = ws.role.eq_ignore_ascii_case("reviewer");

        let render_file_row = |f: &CachedOpenedFile, extra_tag: &str| -> String {
            let key = dashboard_diff_key(&ws.id, &f.depot_path);
            let diff_entry = diff_map.get(key.as_str()).copied();
            let is_selected = selected_key == Some(key.as_str());
            let (act_class, act_letter) = action_class_and_letter(&f.action);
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
            let stat_tags = if let Some(d) = diff_entry {
                let mut s = String::new();
                if d.is_binary {
                    s.push_str("<span class='chip chip-muted'>bin</span>");
                }
                if d.added > 0 {
                    s.push_str(&format!("<span class='stat-add'>+{}</span>", d.added));
                }
                if d.deleted > 0 {
                    s.push_str(&format!("<span class='stat-del'>-{}</span>", d.deleted));
                }
                s
            } else {
                String::new()
            };
            let (dir_part, file_part) = split_display_path(&f.depot_path);
            let row_classes = if diff_entry.is_some() {
                if is_selected {
                    "file-row clickable selected"
                } else {
                    "file-row clickable"
                }
            } else {
                "file-row"
            };
            let interactive_attrs = if diff_entry.is_some() {
                format!(
                    " data-diff-key='{}' role='button' tabindex='0'",
                    escape_html(&key)
                )
            } else {
                String::new()
            };
            format!(
                "<div class='{row_classes}'{interactive_attrs}><span class='act {act_class}'>{act_letter}</span><span class='file-path' title='{}'><span class='file-dir'>{}</span><span class='file-name'>{}</span></span><span class='file-meta'>{} {} {} {} {}</span></div>",
                escape_html(&f.depot_path),
                escape_html(&dir_part),
                escape_html(&file_part),
                stat_tags,
                escape_html(&f.file_type),
                lock_tag,
                ovl_tag,
                extra_tag
            )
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
                file_lis.push_str(&render_file_row(f, ""));
            }
            if cl_files.is_empty() {
                file_lis.push_str(
                    "<div class='file-row empty'>No currently opened files (shelved or empty)</div>",
                );
            }

            let first_line = cl.description.lines().next().unwrap_or("(no description)");
            let review_link = review_url_template
                .and_then(|tmpl| {
                    expand_review_url(
                        tmpl,
                        &ReviewTemplateContext {
                            cl: cl.cl_number.to_string(),
                            client: ws.p4client.clone(),
                            port: ws.p4port.clone(),
                            user: ws.p4user.clone(),
                            root: ws.root_path.clone(),
                            workspace: ws.id.clone(),
                            shelved: cl.shelved,
                            diff_file: None,
                        },
                    )
                })
                .map(|url| {
                    format!(
                        "<a class='review-link' href='{}' target='_blank' rel='noopener noreferrer'>Review ↗</a>",
                        escape_html(&url)
                    )
                })
                .unwrap_or_default();
            cl_blocks.push_str(&format!(
                "<div class='cl-group'><div class='cl-hdr'><strong>CL #{}</strong> <span class='cl-desc'>{}</span> {} {} {} <span class='count-pill'>{}</span></div>{}</div>",
                cl.cl_number,
                escape_html(first_line),
                task_badge,
                shelve_badge,
                review_link,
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
                fl.push_str(&render_file_row(
                    f,
                    "<span class='badge-warn'>in default CL</span>",
                ));
            }
            cl_blocks.push_str(&format!(
                "<div class='cl-group'><div class='cl-hdr'><strong>default</strong> <span class='cl-desc'>Unclaimed edits</span><span class='count-pill'>{}</span></div>{}</div>",
                default_files.len(),
                fl
            ));
        }

        if cl_blocks.is_empty() {
            cl_blocks.push_str(
                "<div class='file-row empty'>Clean workspace — ready for task or unshelve review</div>",
            );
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
        overlap_rows.push_str(
            "<tr><td colspan='4' class='empty'>No active cross-workspace overlaps or lock collisions.</td></tr>",
        );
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
        approval_rows.push_str(
            "<tr><td colspan='4' class='empty'>No policy gate approvals queued.</td></tr>",
        );
    }

    let (diff_section, inline_script) = if let Some(sel) = selected_diff {
        let cl_label = if sel.cl == "default" {
            "default".to_string()
        } else {
            format!("CL #{}", sel.cl)
        };
        let (act_class, act_letter) = action_class_and_letter(&sel.action);
        let role_class = if sel.role.eq_ignore_ascii_case("reviewer") {
            "chip-purple"
        } else {
            "chip-ok"
        };
        let mut badges = format!(
            "<span class='chip {role_class}'>{}</span><span class='chip chip-info'>{}</span><span class='chip chip-accent'>{}</span><span class='act {act_class}'>{act_letter}</span>",
            escape_html(&sel.workspace_name),
            escape_html(&sel.p4client),
            escape_html(&cl_label),
        );
        if sel.exclusive || sel.our_lock || sel.other_lock {
            let lock_lbl = if sel.other_lock {
                "LOCKED(other)"
            } else if sel.exclusive {
                "+l LOCK"
            } else {
                "LOCKED"
            };
            badges.push_str(&format!("<span class='badge-warn'>{lock_lbl}</span>"));
        }
        if !sel.overlaps.is_empty() {
            badges.push_str(&format!(
                "<span class='badge-danger' title='Overlaps with {}'>OVERLAP ({})</span>",
                escape_html(&sel.overlaps.join(", ")),
                sel.overlaps.len()
            ));
        }
        if sel.added > 0 {
            badges.push_str(&format!("<span class='stat-add'>+{}</span>", sel.added));
        }
        if sel.deleted > 0 {
            badges.push_str(&format!("<span class='stat-del'>-{}</span>", sel.deleted));
        }
        let have_str = sel
            .have_rev
            .map(|r| format!("#{r}"))
            .unwrap_or_else(|| "#-".to_string());
        let head_str = sel
            .head_rev
            .map(|r| format!("#{r}"))
            .unwrap_or_else(|| "#-".to_string());

        let initial_body = if !sel.lines.is_empty() {
            let mut b = render_diff_lines_html(&sel.lines);
            if let Some(ref note) = sel.note {
                b.push_str(&format!(
                    "<div class='diff-note'>{}</div>",
                    escape_html(note)
                ));
            }
            b
        } else {
            format!(
                "<div class='diff-note'>{}</div>",
                escape_html(
                    sel.note
                        .as_deref()
                        .unwrap_or("No unified diff lines available for this file")
                )
            )
        };

        let mut json_map: HashMap<&str, &DashboardFileDiff> = HashMap::new();
        for d in file_diffs {
            json_map.insert(d.key.as_str(), d);
        }
        let raw_json = serde_json::to_string(&json_map).unwrap_or_else(|_| "{}".to_string());
        let safe_json = escape_json_for_html_script(&raw_json);

        let section = format!(
            "<div class='panel' id='px-diff-panel'>
               <div class='panel-hdr diff-viewer-hdr'>
                 <div class='diff-hdr-left'>
                   <span>Unified Diff Viewer</span>
                   <span id='px-diff-badges' class='diff-badges'>{badges}</span>
                 </div>
                 <div class='diff-hdr-right'>
                   <code id='px-diff-path'>{}</code>
                   <span id='px-diff-revs' class='diff-revs'>have {have_str} · head {head_str}</span>
                 </div>
               </div>
               <div class='diff-subbar' id='px-diff-subbar'>{}</div>
               <div class='diff-box' id='px-diff-body'>{initial_body}</div>
             </div>",
            escape_html(&sel.depot_path),
            escape_html(
                sel.cl_description
                    .lines()
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Click any file in any workspace card above to inspect its diff")
            ),
        );

        let script = format!(
            r#"<script type='application/json' id='px-diffs-data'>{safe_json}</script>
<script>
(function () {{
  var el = document.getElementById('px-diffs-data');
  if (!el) return;
  var diffs = {{}};
  try {{ diffs = JSON.parse(el.textContent || '{{}}'); }} catch (_e) {{ return; }}

  var badgesEl = document.getElementById('px-diff-badges');
  var pathEl = document.getElementById('px-diff-path');
  var revsEl = document.getElementById('px-diff-revs');
  var subEl = document.getElementById('px-diff-subbar');
  var bodyEl = document.getElementById('px-diff-body');

  function makeSpan(cls, text, title) {{
    var s = document.createElement('span');
    s.className = cls;
    s.textContent = text;
    if (title) s.title = title;
    return s;
  }}

  function actionMeta(action) {{
    if (action === 'add' || action === 'branch' || action === 'import') return ['act-add', 'A'];
    if (action === 'delete' || action === 'move/delete' || action === 'purge') return ['act-del', 'D'];
    if (action === 'move/add') return ['act-move', 'R'];
    if (action === 'integrate') return ['act-edit', 'I'];
    return ['act-edit', 'M'];
  }}

  function renderDiff(key) {{
    var d = diffs[key];
    if (!d) return;

    var rows = document.querySelectorAll('.file-row[data-diff-key]');
    for (var i = 0; i < rows.length; i++) {{
      if (rows[i].getAttribute('data-diff-key') === key) {{
        rows[i].classList.add('selected');
      }} else {{
        rows[i].classList.remove('selected');
      }}
    }}

    badgesEl.textContent = '';
    var roleCls = (d.role || '').toLowerCase() === 'reviewer' ? 'chip chip-purple' : 'chip chip-ok';
    badgesEl.appendChild(makeSpan(roleCls, d.workspace_name || d.workspace_id || ''));
    badgesEl.appendChild(makeSpan('chip chip-info', d.p4client || ''));
    badgesEl.appendChild(makeSpan('chip chip-accent', d.cl === 'default' ? 'default' : ('CL #' + d.cl)));
    var act = actionMeta(d.action || 'edit');
    badgesEl.appendChild(makeSpan('act ' + act[0], act[1], d.action || 'edit'));

    if (d.exclusive || d.our_lock || d.other_lock) {{
      var lockLbl = d.other_lock ? 'LOCKED(other)' : (d.exclusive ? '+l LOCK' : 'LOCKED');
      badgesEl.appendChild(makeSpan('badge-warn', lockLbl));
    }}
    if (d.overlaps && d.overlaps.length > 0) {{
      badgesEl.appendChild(makeSpan('badge-danger', 'OVERLAP (' + d.overlaps.length + ')', 'Overlaps with: ' + d.overlaps.join(', ')));
    }}
    if (d.is_binary) {{
      badgesEl.appendChild(makeSpan('chip chip-muted', d.file_type || 'binary'));
    }}
    if (d.added > 0) badgesEl.appendChild(makeSpan('stat-add', '+' + d.added));
    if (d.deleted > 0) badgesEl.appendChild(makeSpan('stat-del', '-' + d.deleted));

    pathEl.textContent = d.depot_path || '';
    var haveTxt = d.have_rev != null ? ('#' + d.have_rev) : '#-';
    var headTxt = d.head_rev != null ? ('#' + d.head_rev) : '#-';
    revsEl.textContent = 'have ' + haveTxt + ' · head ' + headTxt;

    var descLine = ((d.cl_description || '').split(/\r?\n/)[0] || '').trim();
    subEl.textContent = descLine || (d.action + ' · ' + (d.file_type || 'text') + ' · ' + d.rel_path);

    bodyEl.textContent = '';
    var lines = d.lines || [];
    if (!lines.length) {{
      var noteDiv = document.createElement('div');
      noteDiv.className = 'diff-note';
      noteDiv.textContent = d.note || 'No unified diff lines available for this file';
      bodyEl.appendChild(noteDiv);
      return;
    }}

    var frag = document.createDocumentFragment();
    var oldLn = 0, newLn = 0;
    for (var j = 0; j < lines.length; j++) {{
      var line = lines[j];
      var row = document.createElement('div');
      if (line.indexOf('@@') === 0) {{
        var m = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(line);
        if (m) {{ oldLn = parseInt(m[1], 10); newLn = parseInt(m[2], 10); }}
        row.className = 'diff-row diff-hunk';
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-sign', ''));
        row.appendChild(makeSpan('diff-code', line));
      }} else if (line.charAt(0) === '+') {{
        row.className = 'diff-row diff-add';
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-ln', String(newLn++)));
        row.appendChild(makeSpan('diff-sign', '+'));
        row.appendChild(makeSpan('diff-code', line.slice(1)));
      }} else if (line.charAt(0) === '-') {{
        row.className = 'diff-row diff-del';
        row.appendChild(makeSpan('diff-ln', String(oldLn++)));
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-sign', '-'));
        row.appendChild(makeSpan('diff-code', line.slice(1)));
      }} else if (line.charAt(0) === ' ') {{
        row.className = 'diff-row diff-ctx';
        row.appendChild(makeSpan('diff-ln', String(oldLn++)));
        row.appendChild(makeSpan('diff-ln', String(newLn++)));
        row.appendChild(makeSpan('diff-sign', ' '));
        row.appendChild(makeSpan('diff-code', line.slice(1)));
      }} else {{
        row.className = 'diff-row diff-ctx';
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-ln', ''));
        row.appendChild(makeSpan('diff-sign', ''));
        row.appendChild(makeSpan('diff-code', line));
      }}
      frag.appendChild(row);
    }}
    if (d.note) {{
      var tail = document.createElement('div');
      tail.className = 'diff-note';
      tail.textContent = d.note;
      frag.appendChild(tail);
    }}
    bodyEl.appendChild(frag);
  }}

  document.addEventListener('click', function (ev) {{
    var target = ev.target && ev.target.closest ? ev.target.closest('.file-row[data-diff-key]') : null;
    if (!target) return;
    renderDiff(target.getAttribute('data-diff-key'));
  }});

  document.addEventListener('keydown', function (ev) {{
    if (ev.key !== 'Enter' && ev.key !== ' ') return;
    var target = ev.target && ev.target.closest ? ev.target.closest('.file-row[data-diff-key]') : null;
    if (!target) return;
    ev.preventDefault();
    renderDiff(target.getAttribute('data-diff-key'));
  }});
}})();
</script>"#
        );
        (section, script)
    } else if let Some(dtext) = fallback_diff_text {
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
            lines_html.push_str(&format!("<div class='diff-row {cls}'>{}</div>", escape_html(line)));
        }
        (
            format!(
                "<div class='panel'>
                   <div class='panel-hdr'><span>Unified Diff Preview</span><code>{}</code></div>
                   <div class='diff-box'>{lines_html}</div>
                 </div>",
                escape_html(fallback_diff_title.unwrap_or("p4 diff -du"))
            ),
            String::new(),
        )
    } else {
        (String::new(), String::new())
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
  body {{ margin: 0; padding: 14px; background: var(--bg); font-family: var(--sans); color: var(--fg); font-size: 13px; line-height: 1.45; }}
  code {{ font-family: var(--mono); font-size: 11.5px; }}
  .wrap {{ display: flex; flex-direction: column; gap: 14px; max-width: 1500px; margin: 0 auto; }}
  .kpis {{ display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 10px; }}
  .kpi {{ background: var(--crd); border: 1px solid var(--brd); border-radius: var(--rad); padding: 12px 14px; }}
  .kpi-label {{ font-size: 11px; color: var(--mut); text-transform: uppercase; letter-spacing: 0.04em; }}
  .kpi-val {{ font-size: 22px; font-weight: 700; margin-top: 4px; }}
  .kpi-val.warn {{ color: var(--wrn); }}
  .kpi-val.err {{ color: var(--err); }}
  .kpi-val.ok {{ color: var(--ok); }}
  .panel {{ background: var(--crd); border: 1px solid var(--brd); border-radius: var(--rad); overflow: hidden; }}
  .panel-hdr {{ display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap; padding: 10px 14px; border-bottom: 1px solid var(--brd); font-weight: 600; font-size: 12.5px; }}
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
  .review-link {{ font-size: 10.5px; font-weight: 600; color: var(--acc); text-decoration: none; padding: 1px 6px; border-radius: 4px; border: 1px solid rgba(88,166,255,0.35); background: rgba(88,166,255,0.12); white-space: nowrap; }}
  .review-link:hover {{ background: rgba(88,166,255,0.24); }}
  .file-row {{ display: flex; align-items: center; gap: 8px; padding: 5px 8px; border-top: 1px solid rgba(127,127,127,0.12); font-size: 11.5px; }}
  .file-row.clickable {{ cursor: pointer; transition: background 0.12s ease; }}
  .file-row.clickable:hover {{ background: rgba(88,166,255,0.10); }}
  .file-row.clickable:focus {{ outline: 1px solid var(--acc); outline-offset: -1px; }}
  .file-row.selected {{ background: rgba(88,166,255,0.20); box-shadow: inset 3px 0 0 var(--acc); }}
  .file-row.empty {{ color: var(--mut); font-style: italic; }}
  .file-path {{ font-family: var(--mono); flex: 1; min-width: 0; display: flex; overflow: hidden; }}
  .file-dir {{ color: var(--mut); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; flex-shrink: 1; }}
  .file-name {{ color: var(--fg); white-space: nowrap; flex-shrink: 0; font-weight: 500; }}
  .file-meta {{ display: flex; gap: 5px; align-items: center; font-size: 10.5px; color: var(--mut); white-space: nowrap; }}
  .act {{ width: 16px; text-align: center; font-weight: 700; font-family: var(--mono); display: inline-block; }}
  .act-edit {{ color: var(--acc); }}
  .act-add {{ color: var(--ok); }}
  .act-del {{ color: var(--err); }}
  .act-move {{ color: var(--purp); }}
  .stat-add {{ color: var(--ok); font-family: var(--mono); font-size: 10.5px; font-weight: 600; }}
  .stat-del {{ color: var(--err); font-family: var(--mono); font-size: 10.5px; font-weight: 600; }}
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
  .diff-viewer-hdr {{ align-items: center; }}
  .diff-hdr-left, .diff-hdr-right, .diff-badges {{ display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }}
  .diff-revs {{ font-size: 11px; color: var(--mut); font-weight: 400; font-family: var(--mono); }}
  .diff-subbar {{ padding: 6px 14px; font-size: 11.5px; color: var(--mut); border-bottom: 1px solid var(--brd); background: rgba(127,127,127,0.05); }}
  .diff-box {{ font-family: var(--mono); font-size: 11.5px; padding: 6px 0; overflow-x: auto; max-height: 460px; overflow-y: auto; }}
  .diff-row {{ display: flex; align-items: baseline; padding: 1px 12px 1px 0; white-space: pre; line-height: 1.5; }}
  .diff-ln {{ width: 42px; flex: none; text-align: right; padding-right: 8px; color: var(--mut); user-select: none; opacity: 0.75; }}
  .diff-sign {{ width: 18px; flex: none; text-align: center; user-select: none; }}
  .diff-code {{ flex: 1; min-width: 0; }}
  .diff-hunk {{ background: rgba(88,166,255,0.12); color: var(--acc); font-weight: 600; }}
  .diff-add {{ background: rgba(63,185,80,0.16); color: var(--fg); border-left: 3px solid var(--ok); }}
  .diff-add .diff-sign, .diff-add .diff-ln {{ color: var(--ok); }}
  .diff-del {{ background: rgba(248,81,73,0.16); color: var(--fg); border-left: 3px solid var(--err); }}
  .diff-del .diff-sign, .diff-del .diff-ln {{ color: var(--err); }}
  .diff-ctx {{ color: var(--mut); border-left: 3px solid transparent; }}
  .diff-note {{ padding: 12px 14px; color: var(--mut); font-family: var(--sans); font-style: italic; }}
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
    <div class="panel-hdr"><span>Multi-Workspace Pending Changelists &amp; Herdr Session Bindings (Click any file to inspect diff)</span><code>px tree · synced {}</code></div>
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
{inline_script}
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

/// Safely escape a serialized JSON string for embedding inside `<script type="application/json">`.
fn escape_json_for_html_script(json: &str) -> String {
    json.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
