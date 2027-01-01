use crate::store::{
    AuditEvent, CachedOpenedFile, ChangelistRecord, OverlapEvent, PolicyApproval, SessionRecord,
    Store, WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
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
        "edit" => ("act-edit", "M"),
        "add" | "import" => ("act-add", "A"),
        "delete" => ("act-del", "D"),
        "branch" => ("act-branch", "B"),
        "integrate" => ("act-int", "I"),
        "move/add" => ("act-move", "R"),
        "move/delete" => ("act-del", "R"),
        "purge" => ("act-del", "X"),
        "archive" => ("act-muted", "X"),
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

fn format_short_timestamp(ts: &str) -> String {
    if ts.len() >= 16 && ts.as_bytes().get(10) == Some(&b'T') {
        let date = &ts[..10];
        let time = &ts[11..16];
        format!("{date} {time} UTC")
    } else {
        ts.to_string()
    }
}

fn compute_diffstat_pips(added: usize, deleted: usize) -> (usize, usize, usize) {
    let total = added + deleted;
    if total == 0 {
        return (0, 0, 0);
    }
    let slots = total.min(5);
    let mut add_pips = ((added as f64 / total as f64) * slots as f64).round() as usize;
    let mut del_pips = slots.saturating_sub(add_pips);
    if added > 0 && add_pips == 0 && slots >= 2 {
        add_pips = 1;
        del_pips = slots - 1;
    } else if deleted > 0 && del_pips == 0 && slots >= 2 {
        del_pips = 1;
        add_pips = slots - 1;
    }
    let neutral = 5usize.saturating_sub(add_pips + del_pips);
    (add_pips, del_pips, neutral)
}

fn render_diffstat_pips_html(added: usize, deleted: usize) -> String {
    if added == 0 && deleted == 0 {
        return String::new();
    }
    let (a, d, n) = compute_diffstat_pips(added, deleted);
    let mut out = format!(
        "<span class='stat-pips' aria-hidden='true' title='+{added} -{deleted}'>"
    );
    for _ in 0..a {
        out.push_str("<i class='pip pip-add'></i>");
    }
    for _ in 0..d {
        out.push_str("<i class='pip pip-del'></i>");
    }
    for _ in 0..n {
        out.push_str("<i class='pip pip-neu'></i>");
    }
    out.push_str("</span>");
    out
}

fn parse_hunk_header(hunk: &str) -> Option<(usize, usize, String, String)> {
    // @@ -a,b +c,d @@ optional context
    let rest = hunk.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let range_str = rest[..end_idx].trim();
    let ctx_str = rest[end_idx + 3..].trim();
    let mut parts = range_str.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let mut old_split = old_part.split(',');
    let old_start = old_split.next()?.parse::<usize>().ok()?;
    let old_count = old_split
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let mut new_split = new_part.split(',');
    let new_start = new_split.next()?.parse::<usize>().ok()?;
    let new_count = new_split
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let label = if old_count == 0 && new_count > 0 {
        let end = new_start + new_count - 1;
        if end > new_start {
            format!("Added {new_start}\u{2013}{end}")
        } else {
            format!("Added {new_start}")
        }
    } else if new_count == 0 && old_count > 0 {
        let end = old_start + old_count - 1;
        if end > old_start {
            format!("Deleted {old_start}\u{2013}{end}")
        } else {
            format!("Deleted {old_start}")
        }
    } else if new_count > 1 {
        format!("Lines {new_start}\u{2013}{}", new_start + new_count - 1)
    } else {
        format!("Line {new_start}")
    };
    Some((old_start, new_start, label, ctx_str.to_string()))
}

fn render_diff_lines_html(lines: &[String]) -> String {
    let total_hunks = lines.iter().filter(|l| l.starts_with("@@")).count();
    let mut html = String::new();
    let mut old_ln: usize = 0;
    let mut new_ln: usize = 0;
    let mut hunk_idx: usize = 0;
    let mut in_hunk_body = false;

    for line in lines {
        if line.starts_with("@@") {
            if in_hunk_body {
                html.push_str("</div></div>");
            }
            hunk_idx += 1;
            let (range_pill, ctx_text) = if let Some((o, n, range, ctx)) = parse_hunk_header(line)
            {
                old_ln = o;
                new_ln = n;
                (range, ctx)
            } else {
                (line.clone(), String::new())
            };
            let ctx_html = if ctx_text.is_empty() {
                String::new()
            } else {
                format!("<span class='hunk-ctx'>{}</span>", escape_html(&ctx_text))
            };
            html.push_str(&format!(
                "<div class='diff-hunk-block' data-hunk-idx='{hunk_idx}'><div class='diff-hunk-hdr'><button type='button' class='hunk-toggle' aria-expanded='true' title='{}'><svg class='ico ico-chev' viewBox='0 0 16 16' aria-hidden='true'><path d='M4.5 6l3.5 4 3.5-4'/></svg><span class='hunk-range'>{}</span>{ctx_html}</button><span class='hunk-badge'>Hunk {hunk_idx} / {}</span></div><div class='hunk-body'>",
                escape_html(line),
                escape_html(&range_pill),
                total_hunks.max(hunk_idx)
            ));
            in_hunk_body = true;
            continue;
        }
        if !in_hunk_body {
            html.push_str("<div class='diff-hunk-block'><div class='hunk-body'>");
            in_hunk_body = true;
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
    if in_hunk_body {
        html.push_str("</div></div>");
    }
    html
}

fn render_empty_diff_card_ssr(sel: &DashboardFileDiff) -> String {
    let title = if sel.is_binary {
        "Binary Asset — No Textual Diff"
    } else {
        "No Content Changes to Display"
    };
    let subtitle = sel
        .note
        .as_deref()
        .unwrap_or("No unified diff lines available for this file.");
    let have_str = sel
        .have_rev
        .map(|r| format!("#{r}"))
        .unwrap_or_else(|| "#-".to_string());
    let head_str = sel
        .head_rev
        .map(|r| format!("#{r}"))
        .unwrap_or_else(|| "#-".to_string());
    let lock_str = if sel.other_lock {
        "Locked by another client"
    } else if sel.our_lock && sel.exclusive {
        "Exclusive lock (+l) held by you"
    } else if sel.our_lock {
        "Locked by you"
    } else if sel.exclusive {
        "Exclusive (+l) filetype"
    } else {
        "Unlocked"
    };
    let ovl_str = if sel.overlaps.is_empty() {
        "None".to_string()
    } else {
        sel.overlaps.join(", ")
    };
    let cl_lbl = if sel.cl == "default" {
        "default".to_string()
    } else {
        format!("CL #{}", sel.cl)
    };
    let icon = if sel.is_binary {
        "<svg class='empty-ico' viewBox='0 0 24 24' aria-hidden='true'><rect x='4' y='3' width='16' height='18' rx='2'/><path d='M8 8h3v3H8zM13 8h3M13 11h3M8 14h3M13 14h3v3h-3zM8 17h3'/></svg>"
    } else {
        "<svg class='empty-ico' viewBox='0 0 24 24' aria-hidden='true'><circle cx='12' cy='12' r='9'/><path d='M9 12.5l2 2 4.5-4.5'/></svg>"
    };
    format!(
        "<div class='diff-card-wrap'><div class='diff-meta-card'>
           <div class='diff-meta-head'>{icon}<div><div class='diff-meta-title'>{title}</div><div class='diff-meta-sub'>{}</div></div></div>
           <dl class='diff-meta-grid'>
             <div><dt>Depot Path</dt><dd><code>{}</code></dd></div>
             <div><dt>Action / Type</dt><dd><code>{}</code> · <code>{}</code></dd></div>
             <div><dt>Revisions</dt><dd><code>have {have_str} · head {head_str}</code></dd></div>
             <div><dt>Lock Status</dt><dd>{}</dd></div>
             <div><dt>Workspace / CL</dt><dd>{} (<code>{}</code>) · <code>{}</code></dd></div>
             <div><dt>Overlaps</dt><dd>{}</dd></div>
           </dl>
         </div></div>",
        escape_html(subtitle),
        escape_html(&sel.depot_path),
        escape_html(&sel.action),
        escape_html(&sel.file_type),
        escape_html(lock_str),
        escape_html(&sel.workspace_name),
        escape_html(&sel.p4client),
        escape_html(&cl_lbl),
        escape_html(&ovl_str),
    )
}

#[derive(Serialize)]
struct DashboardClientMeta<'a> {
    initial_key: Option<&'a str>,
    review_urls: HashMap<String, String>,
}

/// Render a self-contained interactive multi-workspace HTML companion dashboard.
/// Clicking any file row in any workspace immediately updates the always-visible Diff Stage.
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

    let mut review_urls: HashMap<String, String> = HashMap::new();
    let mut tree_html = String::new();
    let mut first_focus_assigned = selected_key.is_some();

    for ws in &snap.workspaces {
        let ws_files: Vec<&CachedOpenedFile> = snap
            .opened_files
            .iter()
            .filter(|f| f.p4client.eq_ignore_ascii_case(&ws.p4client))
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
            .unwrap_or_default();
        let active_cl_badge = ws_session
            .and_then(|s| s.active_cl)
            .map(|cl| format!("<span class='chip chip-accent'>CL #{cl}</span>"))
            .unwrap_or_default();
        let is_reviewer = ws.role.eq_ignore_ascii_case("reviewer");
        let role_norm = if is_reviewer { "reviewer" } else { "worker" };
        let role_class = if is_reviewer { "chip-purple" } else { "chip-ok" };

        let render_file_row = |f: &CachedOpenedFile| -> String {
            let key = dashboard_diff_key(&ws.id, &f.depot_path);
            let diff_entry = diff_map.get(key.as_str()).copied();
            let is_selected = selected_key == Some(key.as_str());
            let (act_class, act_letter) = action_class_and_letter(&f.action);
            let has_lock = f.exclusive || f.our_lock || f.other_lock;
            let lock_tag = if has_lock {
                let (lbl, cls) = if f.other_lock {
                    ("LOCK(other)", "ico-badge ico-danger")
                } else if f.exclusive {
                    ("+l", "ico-badge ico-warn")
                } else {
                    ("LOCK", "ico-badge ico-warn")
                };
                format!(
                    "<span class='{cls}' title='{}'><svg class='ico' viewBox='0 0 16 16' aria-hidden='true'><rect x='3.5' y='7' width='9' height='6.5' rx='1.4'/><path d='M5.5 7V5a2.5 2.5 0 0 1 5 0v2'/></svg><span>{lbl}</span></span>",
                    if f.other_lock {
                        "Locked by another client"
                    } else if f.exclusive {
                        "Exclusive lock (+l)"
                    } else {
                        "Locked"
                    }
                )
            } else {
                String::new()
            };

            let has_ovl = !is_reviewer
                && snap.active_overlaps.iter().any(|o| {
                    o.depot_path.eq_ignore_ascii_case(&f.depot_path)
                        && (o.primary_client.eq_ignore_ascii_case(&ws.p4client)
                            || o.conflicting_client.eq_ignore_ascii_case(&ws.p4client))
                });
            let ovl_tag = if has_ovl {
                "<span class='ico-badge ico-danger' title='Active cross-workspace overlap'><svg class='ico' viewBox='0 0 16 16' aria-hidden='true'><path d='M8 2.5L14 13H2L8 2.5z'/><path d='M8 6.5v3'/><circle cx='8' cy='11.2' r='.6' fill='currentColor'/></svg><span>OVL</span></span>"
            } else {
                ""
            };

            let outdated = match (f.have_rev, f.head_rev) {
                (Some(have), Some(head)) if have < head => true,
                _ => false,
            };
            let outdated_tag = if outdated {
                format!(
                    "<span class='ico-badge ico-warn' title='Outdated: have #{} < head #{}'><svg class='ico' viewBox='0 0 16 16' aria-hidden='true'><path d='M8 3v8.5M4.8 8.5L8 11.8l3.2-3.3M3.5 13.5h9'/></svg></span>",
                    f.have_rev.unwrap_or(0),
                    f.head_rev.unwrap_or(0)
                )
            } else {
                String::new()
            };

            let unresolved_tag = if f.unresolved {
                "<span class='ico-badge ico-danger' title='Unresolved integration'>UNRES</span>"
            } else {
                ""
            };

            let stat_tags = if let Some(d) = diff_entry {
                let mut s = String::new();
                if d.is_binary {
                    s.push_str("<span class='chip chip-muted'>bin</span>");
                } else if d.added > 0 || d.deleted > 0 {
                    s.push_str(&render_diffstat_pips_html(d.added, d.deleted));
                    if d.added > 0 {
                        s.push_str(&format!("<span class='stat-add'>+{}</span>", d.added));
                    }
                    if d.deleted > 0 {
                        s.push_str(&format!("<span class='stat-del'>−{}</span>", d.deleted));
                    }
                }
                s
            } else {
                String::new()
            };

            let (dir_part, file_part) = split_display_path(&f.depot_path);
            let dir_trimmed = dir_part.trim_end_matches('/');
            let dir_html = if dir_trimmed.is_empty() {
                String::new()
            } else {
                format!(
                    "<span class='file-dir'><bdi>{}</bdi></span><span class='file-sep'>/</span>",
                    escape_html(dir_trimmed)
                )
            };
            let is_alert = has_ovl || has_lock || f.unresolved || outdated;
            let search_hay = format!(
                "{} {} {} {} {} {}",
                f.depot_path, ws.name, ws.p4client, f.cl_number, f.action, f.file_type
            )
            .to_ascii_lowercase();

            let row_classes = if diff_entry.is_some() {
                if is_selected {
                    "tree-item file-row clickable selected"
                } else {
                    "tree-item file-row clickable"
                }
            } else {
                "tree-item file-row"
            };
            let tab_idx = if is_selected { "0" } else { "-1" };
            let aria_sel = if is_selected { "true" } else { "false" };
            let diff_attr = if diff_entry.is_some() {
                format!(" data-diff-key='{}'", escape_html(&key))
            } else {
                String::new()
            };

            format!(
                "<div class='{row_classes}' role='treeitem' aria-level='3' aria-selected='{aria_sel}' tabindex='{tab_idx}'{diff_attr} data-search='{}' data-role='{role_norm}' data-alert='{}'><span class='act {act_class}' title='{}'>{act_letter}</span><span class='file-path' title='{}'>{dir_html}<span class='file-name'>{}</span></span><span class='file-meta'>{stat_tags}{lock_tag}{ovl_tag}{outdated_tag}{unresolved_tag}</span></div>",
                escape_html(&search_hay),
                if is_alert { "1" } else { "0" },
                escape_html(&f.action),
                escape_html(&f.depot_path),
                escape_html(&file_part),
            )
        };

        let mut cl_blocks = String::new();
        let mut seen_cl_keys: BTreeSet<String> = BTreeSet::new();

        let mut append_numeric_cl_block =
            |cl_number: i64,
             description: &str,
             task_key: Option<&str>,
             shelved: bool,
             shelved_count: i64| {
                let cl_str = cl_number.to_string();
                let cl_files: Vec<&CachedOpenedFile> = ws_files
                    .iter()
                    .copied()
                    .filter(|f| f.cl_number == cl_str)
                    .collect();
                let shelve_badge = if shelved {
                    format!(
                        "<span class='chip chip-purple' title='{} shelved files'><svg class='ico' viewBox='0 0 16 16' aria-hidden='true'><path d='M2.5 5.5h11v7.5a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1V5.5zM2 3h12v2.5H2zM6 8.5h4'/></svg>{}</span>",
                        shelved_count.max(1),
                        shelved_count.max(1)
                    )
                } else {
                    String::new()
                };
                let task_badge = task_key
                    .map(|t| format!("<span class='chip chip-muted'>task:{}</span>", escape_html(t)))
                    .unwrap_or_default();

                let mut file_lis = String::new();
                for f in &cl_files {
                    file_lis.push_str(&render_file_row(f));
                }
                if cl_files.is_empty() {
                    file_lis.push_str(
                        "<div class='file-empty'>No opened files (shelved or empty)</div>",
                    );
                }

                let first_line = description.lines().next().unwrap_or("(no description)");
                let review_url = review_url_template.and_then(|tmpl| {
                    expand_review_url(
                        tmpl,
                        &ReviewTemplateContext {
                            cl: cl_str.clone(),
                            client: ws.p4client.clone(),
                            port: ws.p4port.clone(),
                            user: ws.p4user.clone(),
                            root: ws.root_path.clone(),
                            workspace: ws.id.clone(),
                            shelved,
                            diff_file: None,
                        },
                    )
                });
                if let Some(ref url) = review_url {
                    review_urls.insert(format!("{}::{}", ws.id, cl_number), url.clone());
                }
                let review_link = review_url
                    .map(|url| {
                        format!(
                            "<a class='review-link' href='{}' target='_blank' rel='noopener noreferrer'>Review ↗</a>",
                            escape_html(&url)
                        )
                    })
                    .unwrap_or_default();

                let cl_search = format!(
                    "cl {} {} {} {} {}",
                    cl_number,
                    first_line,
                    task_key.unwrap_or(""),
                    ws.name,
                    ws.p4client
                )
                .to_ascii_lowercase();

                cl_blocks.push_str(&format!(
                    "<div class='tree-cl' data-cl-search='{}'>
                       <div class='tree-item cl-node' role='treeitem' aria-level='2' aria-expanded='true' tabindex='-1'>
                         <svg class='ico ico-chev' viewBox='0 0 16 16' aria-hidden='true'><path d='M4.5 6l3.5 4 3.5-4'/></svg>
                         <span class='cl-num'>CL #{}</span>
                         <span class='cl-desc' title='{}'>{}</span>
                         <span class='cl-badges'>{task_badge}{shelve_badge}{review_link}<span class='count-pill'>{}</span></span>
                       </div>
                       <div class='tree-group cl-files' role='group'>{file_lis}</div>
                     </div>",
                    escape_html(&cl_search),
                    cl_number,
                    escape_html(first_line),
                    escape_html(first_line),
                    cl_files.len(),
                ));
            };

        for cl in &ws_cls {
            seen_cl_keys.insert(cl.cl_number.to_string());
            append_numeric_cl_block(
                cl.cl_number,
                &cl.description,
                cl.task_key.as_deref(),
                cl.shelved,
                cl.shelved_count,
            );
        }

        // Any numeric CLs referenced by opened files but absent from snap.changelists (sorted DESC)
        let mut extra_numeric: Vec<(i64, String)> = ws_files
            .iter()
            .filter(|f| !seen_cl_keys.contains(&f.cl_number))
            .filter_map(|f| f.cl_number.parse::<i64>().ok().map(|n| (n, f.cl_number.clone())))
            .collect();
        extra_numeric.sort_by(|a, b| b.0.cmp(&a.0));
        extra_numeric.dedup_by(|a, b| a.0 == b.0);
        for (cl_num, cl_key) in extra_numeric {
            if seen_cl_keys.insert(cl_key) {
                append_numeric_cl_block(cl_num, "", None, false, 0);
            }
        }

        // Default CL files if any
        let default_files: Vec<&CachedOpenedFile> = ws_files
            .iter()
            .copied()
            .filter(|f| f.cl_number == "default")
            .collect();
        if !default_files.is_empty() {
            let mut fl = String::new();
            for f in &default_files {
                fl.push_str(&render_file_row(f));
            }
            let def_search = format!("default unclaimed {} {}", ws.name, ws.p4client)
                .to_ascii_lowercase();
            cl_blocks.push_str(&format!(
                "<div class='tree-cl' data-cl-search='{}'>
                   <div class='tree-item cl-node' role='treeitem' aria-level='2' aria-expanded='true' tabindex='-1'>
                     <svg class='ico ico-chev' viewBox='0 0 16 16' aria-hidden='true'><path d='M4.5 6l3.5 4 3.5-4'/></svg>
                     <span class='cl-num cl-default'>default</span>
                     <span class='cl-desc'>Unclaimed edits</span>
                     <span class='cl-badges'><span class='count-pill'>{}</span></span>
                   </div>
                   <div class='tree-group cl-files' role='group'>{fl}</div>
                 </div>",
                escape_html(&def_search),
                default_files.len(),
            ));
        }

        if cl_blocks.is_empty() {
            cl_blocks.push_str(
                "<div class='file-empty'>Clean workspace — ready for task or review</div>",
            );
        }

        let ws_tab = if !first_focus_assigned {
            first_focus_assigned = true;
            "0"
        } else {
            "-1"
        };

        tree_html.push_str(&format!(
            "<div class='tree-ws' data-role='{role_norm}'>
               <div class='tree-item ws-node' role='treeitem' aria-level='1' aria-expanded='true' tabindex='{ws_tab}' title='client: {} · root: {}'>
                 <svg class='ico ico-chev' viewBox='0 0 16 16' aria-hidden='true'><path d='M4.5 6l3.5 4 3.5-4'/></svg>
                 <div class='ws-node-main'>
                   <div class='ws-node-top'>
                     <span class='ws-name'>{}</span>
                     <span class='chip {role_class}'>{}</span>
                     {active_cl_badge}{herdr_badge}
                   </div>
                   <div class='ws-node-sub'><code>{}</code></div>
                 </div>
                 <span class='count-pill ws-count'>{}</span>
               </div>
               <div class='tree-group ws-children' role='group'>{cl_blocks}</div>
             </div>",
            escape_html(&ws.p4client),
            escape_html(&ws.root_path),
            escape_html(&ws.name),
            escape_html(&ws.role),
            escape_html(&ws.p4client),
            ws_files.len(),
        ));
    }

    if tree_html.is_empty() {
        tree_html.push_str(
            "<div class='tree-blank'>No registered Perforce workspaces yet. Run <code>px init</code> to attach a workspace.</div>",
        );
    }

    // Guardrails drawer content (Overlaps & Policy Gates)
    let mut overlap_rows = String::new();
    for ov in &snap.active_overlaps {
        let sev_class = if ov.conflict_type.contains("lock") {
            "badge-danger"
        } else {
            "badge-warn"
        };
        overlap_rows.push_str(&format!(
            "<div class='gr-item'>
               <div class='gr-item-top'><span class='{sev_class}'>{}</span><code class='gr-path' title='{}'>{}</code></div>
               <div class='gr-item-sub'><code>{}</code> vs <code>{}</code> · {}</div>
             </div>",
            escape_html(&ov.conflict_type),
            escape_html(&ov.depot_path),
            escape_html(&ov.depot_path),
            escape_html(&ov.primary_client),
            escape_html(&ov.conflicting_client),
            escape_html(&ov.details),
        ));
    }
    if overlap_rows.is_empty() {
        overlap_rows.push_str(
            "<div class='gr-empty'>No active cross-workspace overlaps or lock collisions.</div>",
        );
    }

    let mut approval_rows = String::new();
    for ap in &snap.approvals {
        let st_class = match ap.status.as_str() {
            "pending" => "badge-warn",
            "approved" | "consumed" => "chip chip-ok",
            _ => "badge-danger",
        };
        approval_rows.push_str(&format!(
            "<div class='gr-item'>
               <div class='gr-item-top'><span class='{st_class}'>{}</span><code>{}</code></div>
               <div class='gr-item-sub'><code>{}</code></div>
               <div class='gr-item-reason'>{}</div>
             </div>",
            escape_html(&ap.status),
            escape_html(&ap.id),
            escape_html(&ap.command_preview),
            escape_html(&ap.reason),
        ));
    }
    if approval_rows.is_empty() {
        approval_rows.push_str(
            "<div class='gr-empty'>No policy gate approvals queued.</div>",
        );
    }

    // Initial Diff Stage SSR state
    let (
        init_act_html,
        init_path_dir,
        init_path_name,
        init_full_path,
        init_badges_html,
        init_revs_html,
        init_revs_cls,
        init_review_link_html,
        init_subbar_text,
        init_stat_html,
        init_hunk_pos,
        init_body_html,
    ) = if let Some(sel) = selected_diff {
        let (act_cls, act_ltr) = action_class_and_letter(&sel.action);
        let (dir_p, name_p) = split_display_path(&sel.depot_path);
        let cl_label = if sel.cl == "default" {
            "default".to_string()
        } else {
            format!("CL #{}", sel.cl)
        };
        let role_class = if sel.role.eq_ignore_ascii_case("reviewer") {
            "chip-purple"
        } else {
            "chip-ok"
        };
        let mut badges = format!(
            "<span class='chip {role_class}'>{}</span><span class='chip chip-info'>{}</span><span class='chip chip-accent'>{}</span>",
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
        let have_str = sel
            .have_rev
            .map(|r| format!("#{r}"))
            .unwrap_or_else(|| "#-".to_string());
        let head_str = sel
            .head_rev
            .map(|r| format!("#{r}"))
            .unwrap_or_else(|| "#-".to_string());
        let outdated = matches!((sel.have_rev, sel.head_rev), (Some(h), Some(hd)) if h < hd);
        let rev_cls = if outdated {
            "diff-revs rev-outdated"
        } else {
            "diff-revs"
        };
        let rev_html = format!("have {have_str} · head {head_str}");

        let rev_url_key = format!("{}::{}", sel.workspace_id, sel.cl);
        let review_link_html = match review_urls.get(&rev_url_key) {
            Some(url) => format!(
                "<a id='px-diff-review-link' class='review-link' href='{}' target='_blank' rel='noopener noreferrer'>Review ↗</a>",
                escape_html(url)
            ),
            None => "<a id='px-diff-review-link' class='review-link hidden' target='_blank' rel='noopener noreferrer'>Review ↗</a>".to_string(),
        };

        let mut stat_html = String::new();
        if sel.is_binary {
            stat_html.push_str(&format!(
                "<span class='chip chip-muted'>{}</span>",
                escape_html(&sel.file_type)
            ));
        } else if sel.added > 0 || sel.deleted > 0 {
            stat_html.push_str(&render_diffstat_pips_html(sel.added, sel.deleted));
            if sel.added > 0 {
                stat_html.push_str(&format!("<span class='stat-add'>+{}</span>", sel.added));
            }
            if sel.deleted > 0 {
                stat_html.push_str(&format!("<span class='stat-del'>−{}</span>", sel.deleted));
            }
        }

        let hunk_count = sel.lines.iter().filter(|l| l.starts_with("@@")).count();
        let hunk_pos = if hunk_count > 0 {
            format!("Hunk 1 / {hunk_count}")
        } else {
            "0 hunks".to_string()
        };

        let body = if !sel.lines.is_empty() {
            let mut b = render_diff_lines_html(&sel.lines);
            if let Some(ref note) = sel.note {
                b.push_str(&format!(
                    "<div class='diff-note'>{}</div>",
                    escape_html(note)
                ));
            }
            b
        } else {
            render_empty_diff_card_ssr(sel)
        };

        let desc_line = sel
            .cl_description
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} · {}", sel.action, sel.file_type));

        (
            format!("<span id='px-diff-act' class='act {act_cls}' title='{}'>{act_ltr}</span>", escape_html(&sel.action)),
            dir_p,
            name_p,
            sel.depot_path.clone(),
            badges,
            rev_html,
            rev_cls,
            review_link_html,
            desc_line,
            stat_html,
            hunk_pos,
            body,
        )
    } else if let Some(dtext) = fallback_diff_text {
        let lines_vec: Vec<String> = dtext.lines().take(200).map(|s| s.to_string()).collect();
        let hunk_count = lines_vec.iter().filter(|l| l.starts_with("@@")).count();
        let hunk_pos = if hunk_count > 0 {
            format!("Hunk 1 / {hunk_count}")
        } else {
            "Preview".to_string()
        };
        let title = fallback_diff_title.unwrap_or("p4 diff -du");
        let (dir_p, name_p) = split_display_path(title);
        (
            "<span id='px-diff-act' class='act act-edit'>M</span>".to_string(),
            dir_p,
            name_p,
            title.to_string(),
            "<span class='chip chip-info'>Preview</span>".to_string(),
            String::new(),
            "diff-revs",
            "<a id='px-diff-review-link' class='review-link hidden' target='_blank' rel='noopener noreferrer'>Review ↗</a>".to_string(),
            "Fallback diff preview".to_string(),
            String::new(),
            hunk_pos,
            render_diff_lines_html(&lines_vec),
        )
    } else {
        (
            "<span id='px-diff-act' class='act act-muted'>·</span>".to_string(),
            String::new(),
            "No file selected".to_string(),
            String::new(),
            String::new(),
            String::new(),
            "diff-revs",
            "<a id='px-diff-review-link' class='review-link hidden' target='_blank' rel='noopener noreferrer'>Review ↗</a>".to_string(),
            "Select any opened file from the sidecar tree to inspect its diff".to_string(),
            String::new(),
            "0 hunks".to_string(),
            "<div class='diff-card-wrap'><div class='diff-meta-card diff-empty-card'><div class='diff-meta-head'><svg class='empty-ico' viewBox='0 0 24 24' aria-hidden='true'><path d='M5 4h9l5 5v11a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1z'/><path d='M14 4v5h5M8 13h8M8 17h5'/></svg><div><div class='diff-meta-title'>Unified Diff Viewer Ready</div><div class='diff-meta-sub'>Pick any opened file in the workspace tree on the left, or press <kbd>/</kbd> to search and <kbd>j</kbd>/<kbd>k</kbd> to step through files.</div></div></div></div></div>".to_string(),
        )
    };

    // Always emit embedded JSON scripts (safely escaped) so client JS is always active
    let mut json_map: HashMap<&str, &DashboardFileDiff> = HashMap::new();
    for d in file_diffs {
        json_map.insert(d.key.as_str(), d);
    }
    let raw_diffs_json = serde_json::to_string(&json_map).unwrap_or_else(|_| "{}".to_string());
    let safe_diffs_json = escape_json_for_html_script(&raw_diffs_json);

    let client_meta = DashboardClientMeta {
        initial_key: selected_key,
        review_urls,
    };
    let raw_meta_json = serde_json::to_string(&client_meta).unwrap_or_else(|_| "{}".to_string());
    let safe_meta_json = escape_json_for_html_script(&raw_meta_json);

    let short_ts = format_short_timestamp(&snap.generated_at);
    let ovl_kpi_cls = if total_overlaps > 0 { "kpi-pill kpi-err" } else { "kpi-pill" };
    let gate_kpi_cls = if pending_gates > 0 { "kpi-pill kpi-warn" } else { "kpi-pill" };
    let copy_hidden = if init_full_path.is_empty() { " hidden" } else { "" };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>px · P4 Sidecar Workbench</title>
<style>{css}</style>
</head>
<body>
<header class="topbar" role="banner">
  <div class="tb-left">
    <span class="brand" title="Perforce Sidecar for Herdr">
      <svg class="brand-ico" viewBox="0 0 20 20" aria-hidden="true">
        <rect x="2.2" y="2.2" width="15.6" height="15.6" rx="4" />
        <path d="M6.5 14V6h3.4a2.4 2.4 0 0 1 0 4.8H6.5M11.8 10.2L14.5 14M14.5 10.2L11.8 14" />
      </svg>
      <span class="brand-title">px <span class="brand-sep">·</span> P4 Sidecar</span>
    </span>
    <span class="sync-pill" title="Synced at {full_ts}">synced {short_ts}</span>
  </div>

  <div class="tb-kpis" role="group" aria-label="Workspace telemetry">
    <button type="button" class="kpi-pill" data-kpi-action="all" title="Show all workspaces">
      <span class="kpi-lbl">Workspaces</span><span class="kpi-num">{total_ws}</span>
    </button>
    <button type="button" class="kpi-pill" data-kpi-action="all" title="Pending changelists">
      <span class="kpi-lbl">Pending CLs</span><span class="kpi-num">{total_cls}</span>
    </button>
    <button type="button" class="kpi-pill" data-kpi-action="all" title="Opened files across all workspaces">
      <span class="kpi-lbl">Opened</span><span class="kpi-num">{total_files}</span>
    </button>
    <button type="button" class="{ovl_kpi_cls}" id="px-kpi-overlaps" data-kpi-action="overlaps" title="Inspect cross-workspace overlaps">
      <span class="kpi-lbl">Overlaps</span><span class="kpi-num">{total_overlaps}</span>
    </button>
    <button type="button" class="{gate_kpi_cls}" id="px-kpi-gates" data-kpi-action="gates" title="Inspect human-in-the-loop policy gates">
      <span class="kpi-lbl">Gates</span><span class="kpi-num">{pending_gates}</span>
    </button>
  </div>

  <div class="tb-utils" role="group" aria-label="Display preferences">
    <button type="button" class="util-btn" id="px-btn-theme" aria-pressed="false" title="Toggle Dark / Light theme">
      <svg class="ico ico-sun" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="3"/><path d="M8 1.5v1.6M8 12.9v1.6M1.5 8h1.6M12.9 8h1.6M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M12.6 3.4l-1.1 1.1M4.5 11.5l-1.1 1.1"/></svg>
      <svg class="ico ico-moon" viewBox="0 0 16 16" aria-hidden="true"><path d="M13 9.7A5.3 5.3 0 0 1 6.3 3a5.3 5.3 0 1 0 6.7 6.7z"/></svg>
      <span id="px-theme-lbl">Dark</span>
    </button>
    <button type="button" class="util-btn" id="px-btn-cvd" aria-pressed="false" title="Toggle colorblind-safe Blue/Orange palette">
      <svg class="ico" viewBox="0 0 16 16" aria-hidden="true"><path d="M1.5 8s2.5-4.5 6.5-4.5S14.5 8 14.5 8s-2.5 4.5-6.5 4.5S1.5 8 1.5 8z"/><circle cx="8" cy="8" r="2"/></svg>
      <span>CVD</span>
    </button>
    <button type="button" class="util-btn util-icon" id="px-btn-help" aria-expanded="false" aria-controls="px-shortcuts-popover" title="Keyboard shortcuts (?)">?</button>
  </div>
</header>

<div id="px-shortcuts-popover" class="shortcuts-pop hidden" role="dialog" aria-modal="true" aria-label="Keyboard shortcuts">
  <div class="pop-hdr">
    <strong>Keyboard Shortcuts</strong>
    <button type="button" class="pop-close" id="px-pop-close" aria-label="Close shortcuts">×</button>
  </div>
  <div class="pop-grid">
    <div><kbd>/</kbd><span>Focus file &amp; CL search</span></div>
    <div><kbd>Esc</kbd><span>Clear search / filter / overlay</span></div>
    <div><kbd>j</kbd> <kbd>k</kbd> / <kbd>↑</kbd> <kbd>↓</kbd><span>Step through workspace tree</span></div>
    <div><kbd>←</kbd> <kbd>→</kbd><span>Collapse / expand tree node</span></div>
    <div><kbd>Home</kbd> / <kbd>End</kbd><span>Jump to first / last tree item</span></div>
    <div><kbd>[</kbd> <kbd>]</kbd> / <kbd>p</kbd> <kbd>n</kbd><span>Previous / next diff hunk</span></div>
    <div><kbd>u</kbd> / <kbd>s</kbd><span>Unified / Split diff view</span></div>
    <div><kbd>c</kbd><span>Toggle CVD-safe diff palette</span></div>
    <div><kbd>?</kbd><span>Toggle shortcuts reference</span></div>
  </div>
</div>

<div class="workbench" id="px-workbench">
  <aside class="rail" aria-label="Workspaces and guardrails">
    <div class="rail-controls">
      <div class="search-box">
        <svg class="ico search-ico" viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.5"/><path d="M10.5 10.5L14 14"/></svg>
        <input id="px-search" type="search" autocomplete="off" spellcheck="false" placeholder="Filter path, workspace, CL, action… ( / )" aria-label="Filter files, workspaces, changelists, and actions" />
        <span class="search-count" id="px-search-count" aria-live="polite"></span>
        <button type="button" class="search-clear hidden" id="px-search-clear" aria-label="Clear search" title="Clear search (Esc)">×</button>
      </div>
      <div class="filter-bar">
        <div class="filter-pills" role="group" aria-label="Tree filter">
          <button type="button" class="f-pill active" data-filter="all" aria-pressed="true">All</button>
          <button type="button" class="f-pill" data-filter="alerts" aria-pressed="false">Alerts</button>
          <button type="button" class="f-pill" data-filter="worker" aria-pressed="false">Workers</button>
          <button type="button" class="f-pill" data-filter="reviewer" aria-pressed="false">Reviewers</button>
        </div>
        <div class="tree-actions">
          <button type="button" class="ico-btn" id="px-expand-all" title="Expand all workspaces and CLs" aria-label="Expand all">
            <svg class="ico" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 6.5L8 3l3.5 3.5M4.5 9.5L8 13l3.5-3.5"/></svg>
          </button>
          <button type="button" class="ico-btn" id="px-collapse-all" title="Collapse all workspaces and CLs" aria-label="Collapse all">
            <svg class="ico" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 3.5L8 7l3.5-3.5M4.5 12.5L8 9l3.5 3.5"/></svg>
          </button>
        </div>
      </div>
    </div>

    <div class="tree-scroll">
      <div id="px-tree" class="tree" role="tree" aria-label="Workspaces, pending changelists, and opened files">{tree_html}</div>
      <div id="px-tree-empty" class="tree-empty hidden">
        <span>No files match the active filter.</span>
        <button type="button" class="link-btn" id="px-reset-filters">Reset filters</button>
      </div>
    </div>

    <section class="guardrails" id="px-guardrails" aria-label="Guardrails and policy gates">
      <div class="gr-bar">
        <button type="button" class="gr-toggle" id="px-gr-toggle" aria-expanded="false" aria-controls="px-gr-body">
          <svg class="ico ico-chev" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 10L8 6l3.5 4"/></svg>
          <span>Guardrails</span>
        </button>
        <div class="gr-tabs" role="tablist" aria-label="Guardrail views">
          <button type="button" class="gr-tab active" role="tab" id="px-tab-overlaps" data-gr-tab="overlaps" aria-selected="true" aria-controls="px-panel-overlaps">
            Overlaps <span class="gr-cnt {gr_ovl_cls}">{total_overlaps}</span>
          </button>
          <button type="button" class="gr-tab" role="tab" id="px-tab-gates" data-gr-tab="gates" aria-selected="false" aria-controls="px-panel-gates">
            Policy Gates <span class="gr-cnt {gr_gate_cls}">{pending_gates}</span>
          </button>
        </div>
      </div>
      <div class="gr-body" id="px-gr-body">
        <div class="gr-panel" id="px-panel-overlaps" role="tabpanel" aria-labelledby="px-tab-overlaps">{overlap_rows}</div>
        <div class="gr-panel hidden" id="px-panel-gates" role="tabpanel" aria-labelledby="px-tab-gates">{approval_rows}</div>
      </div>
    </section>
  </aside>

  <div class="splitter" id="px-splitter" role="separator" aria-orientation="vertical" aria-label="Resize workspace rail" aria-valuemin="260" aria-valuemax="640" aria-valuenow="380" tabindex="0" title="Drag to resize · Double-click to reset"></div>

  <main class="stage" id="px-diff-panel" aria-label="Unified Diff Viewer">
    <div class="diff-header">
      <div class="diff-tier-1">
        <div class="diff-id">
          {init_act_html}
          <div class="diff-breadcrumb" id="px-diff-path" title="{init_full_path_esc}">
            <span class="bc-dir" id="px-diff-dir">{init_path_dir_esc}</span><span class="bc-name" id="px-diff-name">{init_path_name_esc}</span>
          </div>
          <button type="button" class="copy-btn{copy_hidden}" id="px-copy-path" title="Copy depot path" aria-label="Copy depot path">
            <svg class="ico ico-copy" viewBox="0 0 16 16" aria-hidden="true"><rect x="5.5" y="5.5" width="8" height="8" rx="1.4"/><path d="M10.5 5.5V3.9a1.4 1.4 0 0 0-1.4-1.4H3.9a1.4 1.4 0 0 0-1.4 1.4v5.2a1.4 1.4 0 0 0 1.4 1.4h1.6"/></svg>
            <svg class="ico ico-check" viewBox="0 0 16 16" aria-hidden="true"><path d="M3 8.5l3.2 3.2L13 4.8"/></svg>
            <span class="copy-lbl">Copy</span>
          </button>
        </div>
        <div class="diff-ctx-meta">
          <div id="px-diff-badges" class="diff-badges">{init_badges_html}</div>
          <span id="px-diff-revs" class="{init_revs_cls}">{init_revs_html}</span>
          {init_review_link_html}
        </div>
      </div>

      <div class="diff-tier-2">
        <div class="diff-toolbar-left">
          <span class="stage-tag">Unified Diff Viewer</span>
          <span class="diff-subbar" id="px-diff-subbar" title="{init_subbar_esc}">{init_subbar_esc}</span>
          <span class="diff-stat-group" id="px-diff-stat">{init_stat_html}</span>
        </div>
        <div class="diff-toolbar-right">
          <div class="seg-group" role="group" aria-label="Diff layout">
            <button type="button" class="seg-btn active" id="px-mode-unified" data-diff-mode="unified" aria-pressed="true" title="Unified diff (u)">Unified</button>
            <button type="button" class="seg-btn" id="px-mode-split" data-diff-mode="split" aria-pressed="false" title="Side-by-side split diff (s)">Split</button>
          </div>
          <div class="seg-group" role="group" aria-label="Diff display options">
            <button type="button" class="seg-btn active" id="px-opt-word" aria-pressed="true" title="Toggle intra-line word diff">Word</button>
            <button type="button" class="seg-btn active" id="px-opt-syntax" aria-pressed="true" title="Toggle syntax highlighting">Syntax</button>
            <button type="button" class="seg-btn" id="px-opt-wrap" aria-pressed="false" title="Toggle line wrapping">Wrap</button>
          </div>
          <div class="hunk-nav" role="group" aria-label="Hunk navigation">
            <button type="button" class="ico-btn" id="px-hunk-prev" title="Previous hunk ([)" aria-label="Previous hunk">
              <svg class="ico" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 10L8 6l3.5 4"/></svg>
            </button>
            <span class="hunk-pos" id="px-hunk-pos">{init_hunk_pos}</span>
            <button type="button" class="ico-btn" id="px-hunk-next" title="Next hunk (])" aria-label="Next hunk">
              <svg class="ico" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 6l3.5 4 3.5-4"/></svg>
            </button>
          </div>
        </div>
      </div>
    </div>

    <div class="diff-viewport" id="px-diff-body" tabindex="0" data-mode="unified" data-wrap="false">{init_body_html}</div>
  </main>
</div>

<div class="hidden" aria-hidden="true">
  <svg id="px-tpl-chev" class="ico ico-chev" viewBox="0 0 16 16"><path d="M4.5 6l3.5 4 3.5-4"/></svg>
  <svg id="px-tpl-bin" class="empty-ico" viewBox="0 0 24 24"><rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 8h3v3H8zM13 8h3M13 11h3M8 14h3M13 14h3v3h-3zM8 17h3"/></svg>
  <svg id="px-tpl-ok" class="empty-ico" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M9 12.5l2 2 4.5-4.5"/></svg>
</div>

<script type='application/json' id='px-diffs-data'>{safe_diffs_json}</script>
<script type='application/json' id='px-meta-data'>{safe_meta_json}</script>
<script>(function () {{
{diff_engine_js}
{js}
pxInitWorkbench({{ parseHunkHeader, computeWordDiff, detectLanguage, tokenizeCode, mergeSpans, buildUnifiedRows, buildSplitRows, statRatio }});
}})();</script>
</body>
</html>"#,
        css = DASHBOARD_CSS,
        diff_engine_js = strip_esm_exports(DIFF_ENGINE_JS),
        js = DASHBOARD_JS,
        full_ts = escape_html(&snap.generated_at),
        short_ts = escape_html(&short_ts),
        gr_ovl_cls = if total_overlaps > 0 { "gr-cnt-err" } else { "" },
        gr_gate_cls = if pending_gates > 0 { "gr-cnt-warn" } else { "" },
        init_full_path_esc = escape_html(&init_full_path),
        init_path_dir_esc = escape_html(&init_path_dir),
        init_path_name_esc = escape_html(&init_path_name),
        init_subbar_esc = escape_html(&init_subbar_text),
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

/// Strip line-leading ES module `export ` keywords so canonical `diff-engine.js`
/// executes cleanly inside a classic offline `<script>` IIFE without leaking globals.
fn strip_esm_exports(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("export ") {
            if rest.starts_with("function ")
                || rest.starts_with("async function ")
                || rest.starts_with("const ")
                || rest.starts_with("let ")
                || rest.starts_with("var ")
            {
                out.push_str(rest);
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

const DASHBOARD_CSS: &str = include_str!("dashboard.css");
const DIFF_ENGINE_JS: &str =
    include_str!("../../herdr-mod/mods/perforce-sidecar/diff-engine.js");
const DASHBOARD_JS: &str = include_str!("dashboard.js");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        CachedOpenedFile, ChangelistRecord, OverlapEvent, PolicyApproval, SessionRecord,
        WorkspaceRecord,
    };

    fn sample_snapshot() -> DashboardSnapshot {
        DashboardSnapshot {
            generated_at: "2026-12-31T14:22:05Z".to_string(),
            workspaces: vec![
                WorkspaceRecord {
                    id: "ws-combat".into(),
                    name: "agent-combat".into(),
                    root_path: "/ws/combat".into(),
                    p4client: "dev_combat".into(),
                    p4port: "ssl:p4:1666".into(),
                    p4user: "alex".into(),
                    stream_or_depot: "//Game/main".into(),
                    role: "worker".into(),
                    updated_at: "2026-12-31T14:22:05Z".into(),
                },
                WorkspaceRecord {
                    id: "ws-review".into(),
                    name: "review-lead".into(),
                    root_path: "/ws/review".into(),
                    p4client: "dev_review".into(),
                    p4port: "ssl:p4:1666".into(),
                    p4user: "alex".into(),
                    stream_or_depot: "//Game/main".into(),
                    role: "reviewer".into(),
                    updated_at: "2026-12-31T14:22:05Z".into(),
                },
            ],
            sessions: vec![SessionRecord {
                session_id: "sess-1".into(),
                herdr_ref: Some("pane-combat".into()),
                workspace_id: "ws-combat".into(),
                agent_name: "claude".into(),
                task_key: Some("feat-dash".into()),
                state: "active".into(),
                active_cl: Some(420),
                started_at: "2026-12-31T14:00:00Z".into(),
                last_seen_at: "2026-12-31T14:22:05Z".into(),
            }],
            changelists: vec![ChangelistRecord {
                cl_number: 420,
                workspace_id: "ws-combat".into(),
                session_id: Some("sess-1".into()),
                task_key: Some("feat-dash".into()),
                status: "pending".into(),
                description: "Implement dash burst & stamina tuning".into(),
                shelved: true,
                shelved_count: 2,
                opened_count: 2,
                updated_at: "2026-12-31T14:22:05Z".into(),
            }],
            opened_files: vec![
                CachedOpenedFile {
                    depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
                    p4client: "dev_combat".into(),
                    p4user: "alex".into(),
                    action: "edit".into(),
                    cl_number: "420".into(),
                    file_type: "text".into(),
                    have_rev: Some(3),
                    head_rev: Some(5),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    local_path: None,
                    client_file: None,
                    updated_at: "2026-12-31T14:22:05Z".into(),
                },
                CachedOpenedFile {
                    depot_path: "//depot/Game/Content/Maps/Arena.umap".into(),
                    p4client: "dev_combat".into(),
                    p4user: "alex".into(),
                    action: "branch".into(),
                    cl_number: "420".into(),
                    file_type: "binary+l".into(),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    our_lock: true,
                    other_lock: false,
                    exclusive: true,
                    unresolved: false,
                    local_path: None,
                    client_file: None,
                    updated_at: "2026-12-31T14:22:05Z".into(),
                },
            ],
            active_overlaps: vec![OverlapEvent {
                id: 1,
                depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
                primary_client: "dev_combat".into(),
                conflicting_client: "dev_weapons".into(),
                conflict_type: "local_workspace_overlap".into(),
                details: "Both editing Dash.cpp".into(),
                detected_at: "2026-12-31T14:20:00Z".into(),
                resolved_at: None,
            }],
            approvals: vec![PolicyApproval {
                id: "apr-1".into(),
                command_fingerprint: "fp1".into(),
                command_preview: "p4 submit -c 420".into(),
                workspace_id: Some("ws-combat".into()),
                session_id: Some("sess-1".into()),
                agent_name: Some("claude".into()),
                reason: "Submit requires human gate".into(),
                status: "pending".into(),
                note: None,
                created_at: "2026-12-31T14:21:00Z".into(),
                decided_at: None,
            }],
            recent_audit: vec![],
        }
    }

    #[test]
    fn test_workbench_layout_aria_diff_controls_and_self_contained() {
        let snap = sample_snapshot();
        let k1 = dashboard_diff_key("ws-combat", "//depot/Game/Source/Player/Dash.cpp");
        let k2 = dashboard_diff_key("ws-combat", "//depot/Game/Content/Maps/Arena.umap");
        let diffs = vec![
            DashboardFileDiff {
                key: k1.clone(),
                workspace_id: "ws-combat".into(),
                workspace_name: "agent-combat".into(),
                p4client: "dev_combat".into(),
                role: "worker".into(),
                cl: "420".into(),
                cl_description: "Implement dash burst".into(),
                depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
                rel_path: "Game/Source/Player/Dash.cpp".into(),
                action: "edit".into(),
                file_type: "text".into(),
                have_rev: Some(3),
                head_rev: Some(5),
                exclusive: false,
                our_lock: false,
                other_lock: false,
                overlaps: vec!["dev_weapons".into()],
                is_binary: false,
                added: 4,
                deleted: 1,
                truncated: false,
                note: None,
                lines: vec![
                    "@@ -10,4 +10,7 @@ void UDash::Trigger()".into(),
                    " float Speed = 600.f;".into(),
                    "-float Cost = 25.f;".into(),
                    "+float Cost = 18.f;".into(),
                    "+bool bCanDash = true;".into(),
                ],
            },
            DashboardFileDiff {
                key: k2.clone(),
                workspace_id: "ws-combat".into(),
                workspace_name: "agent-combat".into(),
                p4client: "dev_combat".into(),
                role: "worker".into(),
                cl: "420".into(),
                cl_description: "Implement dash burst".into(),
                depot_path: "//depot/Game/Content/Maps/Arena.umap".into(),
                rel_path: "Game/Content/Maps/Arena.umap".into(),
                action: "branch".into(),
                file_type: "binary+l".into(),
                have_rev: Some(1),
                head_rev: Some(1),
                exclusive: true,
                our_lock: true,
                other_lock: false,
                overlaps: vec![],
                is_binary: true,
                added: 0,
                deleted: 0,
                truncated: false,
                note: Some("Binary asset locked by you".into()),
                lines: vec![],
            },
        ];

        let html = render_dashboard_html_interactive(&snap, &diffs, Some(&k1), None, None);

        // Self-contained: zero external URLs
        assert!(!html.contains("http://"), "unexpected http:// in HTML");
        assert!(!html.contains("https://"), "unexpected https:// in HTML");

        // No unsafe innerHTML anywhere in script
        assert!(!html.contains("innerHTML"));
        assert!(!html.contains("outerHTML"));
        assert!(!html.contains("insertAdjacentHTML"));

        // Core workbench & WAI-ARIA tree contracts
        assert!(html.contains("px <span class=\"brand-sep\">·</span> P4 Sidecar"));
        assert!(html.contains("role=\"tree\""));
        assert!(html.contains("role='treeitem'"));
        assert!(html.contains("aria-expanded='true'"));
        assert!(html.contains("aria-selected='true'"));
        assert!(html.contains("id=\"px-splitter\""));
        assert!(html.contains("id=\"px-guardrails\""));
        assert!(html.contains("Unified Diff Viewer"));
        assert!(html.contains("id='px-diffs-data'"));
        assert!(html.contains(&format!("data-diff-key='{k1}'")));
        assert!(html.contains(&format!("data-diff-key='{k2}'")));

        // Outdated revision highlight & structured hunk header
        assert!(html.contains("rev-outdated"));
        assert!(html.contains("void UDash::Trigger()"));
        assert!(html.contains("Hunk 1 / 1"));
        assert!(html.contains("stat-pips"));

        // Theme, CVD, Unified/Split, Word, Syntax, Wrap controls
        assert!(html.contains("data-theme=\"light\""));
        assert!(html.contains("data-cvd=\"true\""));
        assert!(html.contains("id=\"px-mode-unified\""));
        assert!(html.contains("id=\"px-mode-split\""));
        assert!(html.contains("id=\"px-opt-word\""));
        assert!(html.contains("id=\"px-opt-syntax\""));
        assert!(html.contains("id=\"px-opt-wrap\""));
        assert!(html.contains("prefers-reduced-motion"));
    }

    #[test]
    fn test_action_letters_cover_all_p4_actions() {
        assert_eq!(action_class_and_letter("edit"), ("act-edit", "M"));
        assert_eq!(action_class_and_letter("add"), ("act-add", "A"));
        assert_eq!(action_class_and_letter("import"), ("act-add", "A"));
        assert_eq!(action_class_and_letter("branch"), ("act-branch", "B"));
        assert_eq!(action_class_and_letter("delete"), ("act-del", "D"));
        assert_eq!(action_class_and_letter("move/add"), ("act-move", "R"));
        assert_eq!(action_class_and_letter("move/delete"), ("act-del", "R"));
        assert_eq!(action_class_and_letter("integrate"), ("act-int", "I"));
        assert_eq!(action_class_and_letter("purge"), ("act-del", "X"));
        assert_eq!(action_class_and_letter("archive"), ("act-muted", "X"));
    }

    #[test]
    fn test_unregistered_numeric_cls_rendered_and_default_chip_omitted() {
        let mut snap = sample_snapshot();
        snap.opened_files.push(CachedOpenedFile {
            depot_path: "//depot/Game/Source/Audio/Synth.cpp".into(),
            p4client: "dev_combat".into(),
            p4user: "alex".into(),
            action: "edit".into(),
            cl_number: "999".into(),
            file_type: "text".into(),
            have_rev: Some(1),
            head_rev: Some(1),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            local_path: None,
            client_file: None,
            updated_at: "2026-12-31T14:22:05Z".into(),
        });
        snap.opened_files.push(CachedOpenedFile {
            depot_path: "//depot/Game/Source/Audio/Mixer.cpp".into(),
            p4client: "dev_combat".into(),
            p4user: "alex".into(),
            action: "add".into(),
            cl_number: "888".into(),
            file_type: "text".into(),
            have_rev: None,
            head_rev: None,
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            local_path: None,
            client_file: None,
            updated_at: "2026-12-31T14:22:05Z".into(),
        });
        snap.opened_files.push(CachedOpenedFile {
            depot_path: "//depot/Game/Source/Misc/Scratch.cpp".into(),
            p4client: "dev_combat".into(),
            p4user: "alex".into(),
            action: "edit".into(),
            cl_number: "default".into(),
            file_type: "text".into(),
            have_rev: Some(2),
            head_rev: Some(2),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            local_path: None,
            client_file: None,
            updated_at: "2026-12-31T14:22:05Z".into(),
        });

        let html = render_dashboard_html_interactive(&snap, &[], None, None, None);

        // Numeric CLs absent from snap.changelists are rendered in descending order
        let pos_999 = html.find("CL #999").expect("CL #999 should be rendered");
        let pos_888 = html.find("CL #888").expect("CL #888 should be rendered");
        assert!(pos_999 < pos_888, "extra numeric CLs should be sorted DESC");
        assert!(html.contains("Synth.cpp"));
        assert!(html.contains("Mixer.cpp"));
        assert!(html.contains("Scratch.cpp"));

        // Redundant `default` chip is omitted from file rows inside the default CL
        assert!(!html.contains("<span class='chip chip-warn'>default</span>"));

        // Start-ellipsis directory path isolates inner text in `<bdi>` and keeps `/` outside `.file-dir`
        assert!(html.contains(
            "<span class='file-dir'><bdi>Game/Source/Player</bdi></span><span class='file-sep'>/</span><span class='file-name'>Dash.cpp</span>"
        ));

        // Case-insensitive p4client matching (Windows Helix Core parity with inspect.rs)
        let mut ci_snap = sample_snapshot();
        ci_snap.opened_files[0].p4client = "DEV_COMBAT".into();
        let ci_html = render_dashboard_html_interactive(&ci_snap, &[], None, None, None);
        assert!(ci_html.contains("Dash.cpp"));
    }

    #[test]
    fn test_dashboard_assets_modular_safe_and_accessible() {
        assert!(!DASHBOARD_JS.contains("</script>"));
        assert!(!DASHBOARD_JS.contains("innerHTML"));
        assert!(!DASHBOARD_JS.contains("outerHTML"));
        assert!(!DASHBOARD_JS.contains("insertAdjacentHTML"));
        assert!(!DASHBOARD_JS.contains("document.write"));
        assert!(!DASHBOARD_JS.contains("http://"));
        assert!(!DASHBOARD_JS.contains("https://"));
        assert!(!DASHBOARD_JS.contains("__PX_TEST_HOOK__"));

        let stripped_engine = strip_esm_exports(DIFF_ENGINE_JS);
        assert!(!stripped_engine.contains("</script>"));
        assert!(!stripped_engine.contains("innerHTML"));
        assert!(!stripped_engine.contains("outerHTML"));
        assert!(!stripped_engine.contains("insertAdjacentHTML"));
        assert!(!stripped_engine.contains("document.write"));
        assert!(!stripped_engine.contains("http://"));
        assert!(!stripped_engine.contains("https://"));
        assert!(
            !stripped_engine.lines().any(|l| l.starts_with("export ")),
            "stripped diff-engine.js must have no line-leading ESM exports"
        );
        assert!(stripped_engine.contains("function buildUnifiedRows("));
        assert!(stripped_engine.contains("function buildSplitRows("));
        assert!(stripped_engine.contains("function statRatio("));

        assert!(DASHBOARD_CSS.contains("--syn-kw: #d2a8ff;"));
        assert!(DASHBOARD_CSS.contains("--syn-kw: #6639ba;"));
        assert!(DASHBOARD_CSS.contains("--mut: #4b5563;"));
        assert!(DASHBOARD_CSS.contains("--syn-cmt: #b0bcc9;"));
        assert!(DASHBOARD_CSS.contains("--syn-cmt: #424a53;"));
        assert!(DASHBOARD_CSS.contains("direction: rtl;"));
        assert!(!DASHBOARD_CSS.contains("opacity: 0.8;"));
        assert!(!DASHBOARD_CSS.contains(".split-cell .diff-code { overflow-x: auto;"));
        assert!(DASHBOARD_CSS.contains(".split-panes"));
    }

    #[test]
    fn test_splitter_aria_omitted_zero_stats_and_scoped_overlaps() {
        let mut snap = sample_snapshot();
        // Add an unrelated third worker editing the same path that is NOT part of active_overlaps
        snap.workspaces.push(WorkspaceRecord {
            id: "ws-bystander".into(),
            name: "agent-bystander".into(),
            root_path: "/ws/bystander".into(),
            p4client: "dev_bystander".into(),
            p4port: "ssl:p4:1666".into(),
            p4user: "sam".into(),
            stream_or_depot: "//Game/main".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T14:22:05Z".into(),
        });
        snap.opened_files.push(CachedOpenedFile {
            depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
            p4client: "dev_bystander".into(),
            p4user: "sam".into(),
            action: "edit".into(),
            cl_number: "default".into(),
            file_type: "text".into(),
            have_rev: Some(5),
            head_rev: Some(5),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            local_path: None,
            client_file: None,
            updated_at: "2026-12-31T14:22:05Z".into(),
        });

        let k_add_only = dashboard_diff_key("ws-combat", "//depot/Game/Source/Player/Dash.cpp");
        let add_only_diff = DashboardFileDiff {
            key: k_add_only.clone(),
            workspace_id: "ws-combat".into(),
            workspace_name: "agent-combat".into(),
            p4client: "dev_combat".into(),
            role: "worker".into(),
            cl: "420".into(),
            cl_description: "Add-only change".into(),
            depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
            rel_path: "Game/Source/Player/Dash.cpp".into(),
            action: "edit".into(),
            file_type: "text".into(),
            have_rev: Some(5),
            head_rev: Some(5),
            exclusive: false,
            our_lock: false,
            other_lock: false,
            overlaps: vec!["dev_weapons".into()],
            is_binary: false,
            added: 3,
            deleted: 0,
            truncated: false,
            note: None,
            lines: vec!["@@ -1,1 +1,4 @@".into(), "+int a = 1;".into()],
        };

        let html = render_dashboard_html_interactive(&snap, &[add_only_diff], Some(&k_add_only), None, None);

        // #px-splitter ARIA range attributes
        assert!(html.contains("id=\"px-splitter\""));
        assert!(html.contains("aria-valuemin=\"260\" aria-valuemax=\"640\" aria-valuenow=\"380\""));

        // Diff header omits −0 when deleted == 0
        assert!(html.contains("<span class='stat-add'>+3</span>"));
        assert!(!html.contains("<span class='stat-del'>−0</span>"));
        assert!(!html.contains("<span class='stat-add'>+0</span>"));

        // Delete-only diff header omits +0 when added == 0
        let del_only_diff = DashboardFileDiff {
            key: k_add_only.clone(),
            workspace_id: "ws-combat".into(),
            workspace_name: "agent-combat".into(),
            p4client: "dev_combat".into(),
            role: "worker".into(),
            cl: "420".into(),
            cl_description: "Delete-only change".into(),
            depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
            rel_path: "Game/Source/Player/Dash.cpp".into(),
            action: "edit".into(),
            file_type: "text".into(),
            have_rev: Some(5),
            head_rev: Some(5),
            exclusive: false,
            our_lock: false,
            other_lock: false,
            overlaps: vec![],
            is_binary: false,
            added: 0,
            deleted: 2,
            truncated: false,
            note: None,
            lines: vec!["@@ -1,3 +1,1 @@".into(), "-int a = 1;".into()],
        };
        let html_del = render_dashboard_html_interactive(&snap, &[del_only_diff], Some(&k_add_only), None, None);
        assert!(html_del.contains("<span class='stat-del'>−2</span>"));
        assert!(!html_del.contains("<span class='stat-add'>+0</span>"));

        // has_ovl is client-scoped: only dev_combat (matching primary_client) gets the OVL badge,
        // NOT dev_bystander even though both have Dash.cpp opened.
        let ovl_badge_count = html.matches("<span>OVL</span>").count();
        assert_eq!(ovl_badge_count, 1, "only the participating client row should display OVL");
    }

    #[test]
    fn test_empty_snapshot_and_binary_ssr_card() {
        let snap = sample_snapshot();
        let k2 = dashboard_diff_key("ws-combat", "//depot/Game/Content/Maps/Arena.umap");
        let bin = DashboardFileDiff {
            key: k2.clone(),
            workspace_id: "ws-combat".into(),
            workspace_name: "agent-combat".into(),
            p4client: "dev_combat".into(),
            role: "worker".into(),
            cl: "420".into(),
            cl_description: String::new(),
            depot_path: "//depot/Game/Content/Maps/Arena.umap".into(),
            rel_path: "Game/Content/Maps/Arena.umap".into(),
            action: "edit".into(),
            file_type: "binary+l".into(),
            have_rev: Some(1),
            head_rev: Some(2),
            exclusive: true,
            our_lock: true,
            other_lock: false,
            overlaps: vec![],
            is_binary: true,
            added: 0,
            deleted: 0,
            truncated: false,
            note: Some("Binary asset locked".into()),
            lines: vec![],
        };
        let html = render_dashboard_html_interactive(&snap, &[bin], Some(&k2), None, None);
        assert!(html.contains("Binary Asset — No Textual Diff"));
        assert!(html.contains("Exclusive lock (+l) held by you"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
    }
}
