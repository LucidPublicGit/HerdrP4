use crate::cli::{AppContext, EXIT_OK};
use crate::config::{is_windows_path, Settings};
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{
    effective_cl_kind, CachedOpenedFile, ChangelistRecord, OverlapEvent, PolicyApproval, Store,
    WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_LOCAL_PREVIEW_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_LINE_CHARS: usize = 4000;

#[derive(Args, Debug)]
pub struct TreeArgs {
    /// Skip live Helix Core refresh and read from local SQLite cache only
    #[arg(long)]
    pub cached: bool,
}

#[derive(Args, Debug)]
pub struct FileDiffArgs {
    /// Depot path of the file to inspect (e.g. //depot/Game/Source/Player/PlayerCharacter.h)
    #[arg(long)]
    pub depot: Option<String>,

    /// Workspace-relative file path (supports both opened and unopened files)
    #[arg(long)]
    pub rel_path: Option<String>,

    /// Diff against the baseline captured at the start of a specific tracked agent turn ID
    #[arg(long)]
    pub since_turn: Option<i64>,

    /// Diff against the baseline captured at or before a specific epoch timestamp (ms)
    #[arg(long)]
    pub since_ms: Option<i64>,

    /// Inspect shelved diff from a specific changelist (`p4 describe -S -du <cl>`)
    #[arg(long)]
    pub shelved: Option<i64>,

    /// Maximum number of diff lines to emit (default: 1500)
    #[arg(long, default_value_t = 1500)]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeReport {
    pub generated_at: String,
    pub cached: bool,
    #[serde(default)]
    pub review_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_url_template: Option<String>,
    pub workspaces: Vec<TreeWorkspace>,
    pub active_overlaps: Vec<OverlapEvent>,
    pub pending_approvals: Vec<PolicyApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeWorkspace {
    pub workspace_id: String,
    pub name: String,
    pub p4client: String,
    pub p4port: String,
    pub p4user: String,
    pub root_path: String,
    pub stream_or_depot: String,
    pub role: String,
    pub active_cl: Option<i64>,
    pub herdr_ref: Option<String>,
    pub opened_total: usize,
    pub changelists: Vec<TreeChangelist>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeChangelist {
    pub change: String,
    pub cl_number: Option<i64>,
    pub description: String,
    pub task_key: Option<String>,
    #[serde(default)]
    pub kind: String,
    pub status: String,
    pub shelved: bool,
    pub shelved_count: i64,
    pub files: Vec<TreeFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeFile {
    pub depot_path: String,
    pub client_file: Option<String>,
    pub local_path: Option<String>,
    pub rel_path: String,
    pub action: String,
    pub file_type: String,
    pub have_rev: Option<i64>,
    pub head_rev: Option<i64>,
    pub exclusive: bool,
    pub our_lock: bool,
    pub other_lock: bool,
    pub unresolved: bool,
    pub overlaps: Vec<String>,
    pub added: Option<usize>,
    pub deleted: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDiffResult {
    pub workspace_id: String,
    pub workspace_name: String,
    pub p4client: String,
    pub depot_path: String,
    pub rel_path: String,
    pub change: String,
    pub action: String,
    pub file_type: String,
    pub have_rev: Option<i64>,
    pub head_rev: Option<i64>,
    pub exclusive: bool,
    pub our_lock: bool,
    pub other_lock: bool,
    pub is_binary: bool,
    pub added: usize,
    pub deleted: usize,
    pub truncated: bool,
    pub note: Option<String>,
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis_label: Option<String>,
}

pub fn is_binary_filetype(file_type: &str) -> bool {
    let lower = file_type.to_ascii_lowercase();
    lower.contains("binary") || lower.contains("apple") || lower.contains("resource")
}

fn is_no_have_action(action: &str) -> bool {
    matches!(action, "add" | "branch" | "import")
}

fn is_delete_action(action: &str) -> bool {
    matches!(action, "delete" | "move/delete" | "purge" | "archive")
}

pub fn derive_rel_path(
    ws: &WorkspaceRecord,
    depot_path: &str,
    client_file: Option<&str>,
    local_path: Option<&str>,
) -> String {
    if let Some(cf) = client_file {
        let prefix = format!("//{}/", ws.p4client);
        if let Some(rest) = cf.strip_prefix(&prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    if let Some(lp) = local_path {
        if !ws.root_path.is_empty() {
            if is_windows_path(&ws.root_path) {
                let norm_lp = lp.replace('/', "\\");
                let norm_root = ws.root_path.replace('/', "\\");
                let trimmed_root = norm_root.trim_end_matches('\\');
                if norm_lp
                    .to_ascii_lowercase()
                    .starts_with(&(trimmed_root.to_ascii_lowercase() + "\\"))
                {
                    let rel = &norm_lp[trimmed_root.len() + 1..];
                    if !rel.is_empty() {
                        return rel.replace('\\', "/");
                    }
                }
            } else {
                let trimmed_root = ws.root_path.trim_end_matches('/');
                if let Some(rest) = lp.strip_prefix(trimmed_root) {
                    let rel = rest.trim_start_matches('/');
                    if !rel.is_empty() {
                        return rel.to_string();
                    }
                }
            }
        }
    }
    if !ws.stream_or_depot.is_empty() {
        let stream_prefix = format!("{}/", ws.stream_or_depot.trim_end_matches('/'));
        if let Some(rest) = depot_path.strip_prefix(&stream_prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    depot_path
        .strip_prefix("//depot/")
        .or_else(|| depot_path.strip_prefix("//"))
        .unwrap_or(depot_path)
        .to_string()
}

fn scope_for_ws(ws: &WorkspaceRecord) -> P4Scope {
    P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    }
}

fn split_text_lines(text: &str) -> Vec<&str> {
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let trimmed = clean
        .strip_suffix("\r\n")
        .or_else(|| clean.strip_suffix('\n'))
        .unwrap_or(clean);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect()
}

pub(crate) fn sanitize_diff_line(line: &str) -> String {
    let s = line.trim_end_matches('\r');
    if s.chars().count() > MAX_LINE_CHARS {
        let truncated: String = s.chars().take(MAX_LINE_CHARS).collect();
        format!("{truncated}… (line truncated)")
    } else {
        s.to_string()
    }
}

fn count_local_text_lines(path: &Path) -> Option<usize> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_LOCAL_PREVIEW_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0u8) {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    Some(split_text_lines(text).len())
}

pub(crate) fn resolve_local_disk_path(
    ws: &WorkspaceRecord,
    rel_path: &str,
    local_path: Option<&str>,
) -> PathBuf {
    if let Some(lp) = local_path {
        if !lp.is_empty() {
            return PathBuf::from(lp);
        }
    }
    Path::new(&ws.root_path).join(rel_path)
}

pub fn build_tree_report(
    store: &Store,
    runner: &dyn P4Runner,
    cached: bool,
) -> Result<TreeReport> {
    build_tree_report_with_settings(store, runner, cached, None)
}

pub fn build_tree_report_with_settings(
    store: &Store,
    runner: &dyn P4Runner,
    cached: bool,
    settings: Option<&Settings>,
) -> Result<TreeReport> {
    let workspaces = store.list_workspaces()?;
    let mut poll_errors: HashMap<String, String> = HashMap::new();

    if !cached {
        for ws in &workspaces {
            let res = crate::watcher::poll_workspace(store, runner, ws);
            if let Some(err) = res.error {
                poll_errors.insert(ws.id.clone(), err);
            }
        }
        let _ = store.recompute_local_overlaps();
        if let Some(s) = settings.filter(|s| s.effective_recent_tracking_enabled()) {
            let now = crate::recent::now_ms();
            for ws in &workspaces {
                let _ = crate::recent::snapshot_workspace_files(
                    store,
                    ws,
                    &s.ignore_patterns,
                    None,
                    None,
                    "tree_poll",
                    now,
                );
            }
            let _ = store.maybe_prune_recent_history(
                s.recent_retention_hours,
                crate::recent::MAX_TURNS_PER_WORKSPACE,
                s.recent_max_storage_mb,
                now,
            );
        }
    }

    let sessions = store.list_sessions()?;
    let all_opened = store.list_cached_opened_files(None)?;
    let all_cls = store.list_changelists(None)?;
    let active_overlaps = store.list_active_overlaps()?;
    let pending_approvals = store.list_approvals(Some("pending"))?;

    let ws_by_client: HashMap<String, &WorkspaceRecord> = workspaces
        .iter()
        .map(|w| (w.p4client.to_ascii_lowercase(), w))
        .collect();
    let cl_by_ws_num: HashMap<(String, String), &ChangelistRecord> = all_cls
        .iter()
        .map(|c| ((c.workspace_id.clone(), c.cl_number.to_string()), c))
        .collect();

    // Map worker clients per depot path (excluding reviewer workspaces and review CLs)
    let mut worker_opens_by_depot: HashMap<String, BTreeSet<String>> = HashMap::new();
    for f in &all_opened {
        if let Some(ws) = ws_by_client.get(&f.p4client.to_ascii_lowercase()) {
            if ws.role.eq_ignore_ascii_case("reviewer") {
                continue;
            }
            let kind = match cl_by_ws_num.get(&(ws.id.clone(), f.cl_number.clone())) {
                Some(cl) => effective_cl_kind(
                    &cl.kind,
                    &cl.description,
                    cl.task_key.as_deref(),
                    &ws.role,
                ),
                None => effective_cl_kind("", "", None, &ws.role),
            };
            if kind == "review" {
                continue;
            }
        }
        worker_opens_by_depot
            .entry(f.depot_path.to_ascii_lowercase())
            .or_default()
            .insert(f.p4client.clone());
    }

    let mut tree_workspaces = Vec::with_capacity(workspaces.len());
    for ws in &workspaces {
        let ws_files: Vec<&CachedOpenedFile> = all_opened
            .iter()
            .filter(|f| f.p4client.eq_ignore_ascii_case(&ws.p4client))
            .collect();
        let ws_cls = store.list_changelists(Some(&ws.id))?;
        let ws_sess = sessions.iter().find(|s| s.workspace_id == ws.id);
        let is_reviewer = ws.role.eq_ignore_ascii_case("reviewer");

        // Optionally collect +added / -deleted stats when live
        let mut diff_stats: HashMap<String, (usize, usize)> = HashMap::new();
        if !cached {
            let p4 = P4Client::new(runner, scope_for_ws(ws));
            let stat_paths: Vec<String> = ws_files
                .iter()
                .filter(|f| {
                    !is_binary_filetype(&f.file_type)
                        && f.have_rev.is_some()
                        && !is_no_have_action(&f.action)
                        && !is_delete_action(&f.action)
                })
                .map(|f| f.depot_path.clone())
                .collect();
            if !stat_paths.is_empty() {
                if let Ok(map) = p4.diff_summary_stats(&stat_paths) {
                    diff_stats = map;
                }
            }
            // Local line count for newly added text files
            for f in &ws_files {
                if !is_binary_filetype(&f.file_type)
                    && !is_delete_action(&f.action)
                    && (is_no_have_action(&f.action) || f.have_rev.is_none())
                {
                    let rel = derive_rel_path(
                        ws,
                        &f.depot_path,
                        f.client_file.as_deref(),
                        f.local_path.as_deref(),
                    );
                    let disk_path = resolve_local_disk_path(ws, &rel, f.local_path.as_deref());
                    if let Some(n) = count_local_text_lines(&disk_path) {
                        diff_stats.insert(f.depot_path.clone(), (n, 0));
                    }
                }
            }
        }

        // Group opened files by changelist key ("default" or numeric string)
        let mut files_by_cl: BTreeMap<String, Vec<TreeFile>> = BTreeMap::new();
        for f in &ws_files {
            let rel_path = derive_rel_path(
                ws,
                &f.depot_path,
                f.client_file.as_deref(),
                f.local_path.as_deref(),
            );
            let client_file = f
                .client_file
                .clone()
                .or_else(|| Some(format!("//{}/{}", ws.p4client, rel_path)));

            let file_cl_kind = match cl_by_ws_num.get(&(ws.id.clone(), f.cl_number.clone())) {
                Some(cl) => effective_cl_kind(
                    &cl.kind,
                    &cl.description,
                    cl.task_key.as_deref(),
                    &ws.role,
                ),
                None => effective_cl_kind("", "", None, &ws.role),
            };
            let mut overlaps_set: BTreeSet<String> = BTreeSet::new();
            if !is_reviewer && file_cl_kind != "review" {
                if let Some(clients) = worker_opens_by_depot.get(&f.depot_path.to_ascii_lowercase())
                {
                    for c in clients {
                        if !c.eq_ignore_ascii_case(&ws.p4client) {
                            overlaps_set.insert(c.clone());
                        }
                    }
                }
                for ov in &active_overlaps {
                    if ov.depot_path.eq_ignore_ascii_case(&f.depot_path) {
                        if ov.primary_client.eq_ignore_ascii_case(&ws.p4client)
                            && !ov.conflicting_client.eq_ignore_ascii_case(&ws.p4client)
                        {
                            overlaps_set.insert(ov.conflicting_client.clone());
                        } else if ov.conflicting_client.eq_ignore_ascii_case(&ws.p4client)
                            && !ov.primary_client.eq_ignore_ascii_case(&ws.p4client)
                        {
                            overlaps_set.insert(ov.primary_client.clone());
                        }
                    }
                }
            }

            let stat = diff_stats.get(&f.depot_path).copied();
            let disk_path = resolve_local_disk_path(ws, &rel_path, f.local_path.as_deref());
            let modified_at_ms = crate::recent::file_mtime_ms(&disk_path);
            let tf = TreeFile {
                depot_path: f.depot_path.clone(),
                client_file,
                local_path: f.local_path.clone(),
                rel_path,
                action: f.action.clone(),
                file_type: f.file_type.clone(),
                have_rev: f.have_rev,
                head_rev: f.head_rev,
                exclusive: f.exclusive,
                our_lock: f.our_lock,
                other_lock: f.other_lock,
                unresolved: f.unresolved,
                overlaps: overlaps_set.into_iter().collect(),
                added: stat.map(|(a, _)| a),
                deleted: stat.map(|(_, d)| d),
                modified_at_ms,
            };
            files_by_cl
                .entry(f.cl_number.clone())
                .or_default()
                .push(tf);
        }

        for list in files_by_cl.values_mut() {
            list.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        }

        let mut changelists = Vec::new();
        let mut seen_cl_keys: BTreeSet<String> = BTreeSet::new();

        // Numbered pending CLs from SQLite (already sorted DESC)
        for cl in &ws_cls {
            let key = cl.cl_number.to_string();
            seen_cl_keys.insert(key.clone());
            let files = files_by_cl.remove(&key).unwrap_or_default();
            let kind = effective_cl_kind(
                &cl.kind,
                &cl.description,
                cl.task_key.as_deref(),
                &ws.role,
            )
            .to_string();
            changelists.push(TreeChangelist {
                change: key,
                cl_number: Some(cl.cl_number),
                description: cl.description.clone(),
                task_key: cl.task_key.clone(),
                kind,
                status: cl.status.clone(),
                shelved: cl.shelved,
                shelved_count: cl.shelved_count,
                files,
            });
        }

        // Any numeric CLs referenced by opened files but not yet in changelists table
        let extra_numeric: Vec<(i64, String)> = files_by_cl
            .keys()
            .filter_map(|k| k.parse::<i64>().ok().map(|n| (n, k.clone())))
            .collect();
        let fallback_kind = effective_cl_kind("", "", None, &ws.role).to_string();
        for (cl_num, key) in extra_numeric {
            if seen_cl_keys.insert(key.clone()) {
                let files = files_by_cl.remove(&key).unwrap_or_default();
                changelists.push(TreeChangelist {
                    change: key,
                    cl_number: Some(cl_num),
                    description: String::new(),
                    task_key: None,
                    kind: fallback_kind.clone(),
                    status: "pending".to_string(),
                    shelved: false,
                    shelved_count: 0,
                    files,
                });
            }
        }

        // Default CL only if files are opened in default
        if let Some(default_files) = files_by_cl.remove("default") {
            if !default_files.is_empty() {
                changelists.push(TreeChangelist {
                    change: "default".to_string(),
                    cl_number: None,
                    description: "Default changelist".to_string(),
                    task_key: None,
                    kind: fallback_kind,
                    status: "pending".to_string(),
                    shelved: false,
                    shelved_count: 0,
                    files: default_files,
                });
            }
        }

        tree_workspaces.push(TreeWorkspace {
            workspace_id: ws.id.clone(),
            name: ws.name.clone(),
            p4client: ws.p4client.clone(),
            p4port: ws.p4port.clone(),
            p4user: ws.p4user.clone(),
            root_path: ws.root_path.clone(),
            stream_or_depot: ws.stream_or_depot.clone(),
            role: ws.role.clone(),
            active_cl: ws_sess.and_then(|s| s.active_cl),
            herdr_ref: ws_sess.and_then(|s| s.herdr_ref.clone()),
            opened_total: ws_files.len(),
            changelists,
            error: poll_errors.remove(&ws.id),
        });
    }

    Ok(TreeReport {
        generated_at: Utc::now().to_rfc3339(),
        cached,
        review_configured: false,
        review_url_template: None,
        workspaces: tree_workspaces,
        active_overlaps,
        pending_approvals,
    })
}

pub fn cmd_tree(ctx: &AppContext, args: TreeArgs) -> Result<i32> {
    let mut report = build_tree_report_with_settings(
        &ctx.store,
        ctx.runner(),
        args.cached,
        Some(&ctx.config.settings),
    )?;
    report.review_configured = ctx.config.settings.effective_review_command().is_some();
    report.review_url_template = ctx.config.settings.effective_review_url_template();

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(EXIT_OK);
    }

    if report.workspaces.is_empty() {
        println!("No workspaces registered in px yet. Run `px init` inside a P4 client root.");
        return Ok(EXIT_OK);
    }

    for ws in &report.workspaces {
        let active = ws
            .active_cl
            .map(|c| format!(" CL#{c}"))
            .unwrap_or_default();
        println!(
            "[{}] ({}, client={}, {}f{})",
            ws.name, ws.role, ws.p4client, ws.opened_total, active
        );
        if let Some(ref err) = ws.error {
            println!("  ! poll error: {err}");
        }
        if ws.changelists.is_empty() {
            println!("  (clean)");
            continue;
        }
        for cl in &ws.changelists {
            let label = match cl.cl_number {
                Some(n) => format!("CL #{n}"),
                None => "default".to_string(),
            };
            let first_line = cl.description.lines().next().unwrap_or("");
            let shelf = if cl.shelved {
                format!(" [{} shelved]", cl.shelved_count.max(1))
            } else {
                String::new()
            };
            println!(
                "  ├── {label}{shelf} ({} files) {}",
                cl.files.len(),
                first_line
            );
            for f in &cl.files {
                let mut tags = Vec::new();
                if f.exclusive {
                    tags.push("+l".to_string());
                }
                if f.our_lock {
                    tags.push("LOCKED".to_string());
                }
                if f.other_lock {
                    tags.push("LOCKED(other)".to_string());
                }
                if !f.overlaps.is_empty() {
                    tags.push(format!("OVERLAP({})", f.overlaps.join(",")));
                }
                if let (Some(a), Some(d)) = (f.added, f.deleted) {
                    if a > 0 || d > 0 {
                        tags.push(format!("+{a}/-{d}"));
                    }
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(" "))
                };
                println!(
                    "  │   ├── {:11} {} ({}){}",
                    f.action, f.rel_path, f.file_type, tag_str
                );
            }
        }
    }

    if !report.active_overlaps.is_empty() {
        println!(
            "\n! {} active cross-workspace overlap / lock alert(s)",
            report.active_overlaps.len()
        );
    }
    if !report.pending_approvals.is_empty() {
        println!(
            "! {} pending policy gate approval(s) (run `px approvals`)",
            report.pending_approvals.len()
        );
    }

    Ok(EXIT_OK)
}

/// Extract the unified diff section for a single `depot_path` from `p4 describe -S -du <cl>`.
/// Returns `(Option<header_filetype>, Vec<diff_lines_starting_at_hunk>)`.
fn extract_shelved_depot_section(describe_out: &str, depot_path: &str) -> (Option<String>, Vec<String>) {
    let lines: Vec<&str> = describe_out.lines().collect();
    let mut in_target = false;
    let mut header_type: Option<String> = None;
    let mut section_lines: Vec<&str> = Vec::new();

    for line in &lines {
        if let Some(rest) = line.strip_prefix("==== ") {
            if in_target {
                break;
            }
            let body = rest.strip_suffix(" ====").unwrap_or(rest);
            // Format: "//depot/Game/Path/File.cpp#1 (text)" or "//depot/Path#1 (binary+l)"
            let (before_paren, ftype) = match body.rsplit_once(" (") {
                Some((left, right)) => (left, Some(right.trim_end_matches(')').to_string())),
                None => (body, None),
            };
            let depot_only = before_paren
                .rsplit_once('#')
                .map(|(d, _)| d)
                .unwrap_or(before_paren)
                .trim();
            if depot_only.eq_ignore_ascii_case(depot_path) {
                in_target = true;
                header_type = ftype;
            }
            continue;
        }
        if in_target {
            section_lines.push(*line);
        }
    }

    let first_hunk = section_lines.iter().position(|l| l.starts_with("@@"));
    let diff_lines = match first_hunk {
        Some(idx) => section_lines[idx..].iter().map(|s| (*s).to_string()).collect(),
        None => Vec::new(),
    };
    (header_type, diff_lines)
}

fn format_binary_note(
    file_type: &str,
    action: &str,
    exclusive: bool,
    our_lock: bool,
    other_lock: bool,
    have_rev: Option<i64>,
    head_rev: Option<i64>,
) -> String {
    let lock_desc = if other_lock {
        "locked by another user"
    } else if our_lock {
        "locked by you"
    } else if exclusive {
        "exclusive checkout (+l)"
    } else {
        "unlocked"
    };
    let have = have_rev
        .map(|r| format!("#{r}"))
        .unwrap_or_else(|| "#-".to_string());
    let head = head_rev
        .map(|r| format!("#{r}"))
        .unwrap_or_else(|| "#-".to_string());
    let ft = if file_type.is_empty() {
        "binary"
    } else {
        file_type
    };
    format!("Binary file ({ft}) · {action} · {lock_desc} · have {have} · head {head}")
}

/// Core read-only per-file unified diff computation shared by `px file-diff` and `px snapshot-html`.
pub fn compute_file_diff(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    depot_path: &str,
    shelved_cl: Option<i64>,
    limit: usize,
) -> Result<FileDiffResult> {
    let p4 = P4Client::new(runner, scope_for_ws(ws));

    // Resolve file metadata from local SQLite cache first, falling back to read-only `p4 fstat -Op` / `describe -S -s`
    let cached = store
        .list_cached_opened_files(Some(&ws.p4client))?
        .into_iter()
        .find(|f| f.depot_path.eq_ignore_ascii_case(depot_path));

    let (
        mut action,
        mut file_type,
        mut have_rev,
        mut head_rev,
        mut exclusive,
        mut our_lock,
        mut other_lock,
        mut change,
        mut local_path,
        mut client_file,
    ) = if let Some(ref c) = cached {
        (
            c.action.clone(),
            c.file_type.clone(),
            c.have_rev,
            c.head_rev,
            c.exclusive,
            c.our_lock,
            c.other_lock,
            c.cl_number.clone(),
            c.local_path.clone(),
            c.client_file.clone(),
        )
    } else {
        (
            "edit".to_string(),
            String::new(),
            None,
            None,
            false,
            false,
            false,
            "default".to_string(),
            None,
            None,
        )
    };

    if cached.is_none() {
        if let Ok(fstats) = p4.fstat_paths(&[depot_path.to_string()]) {
            if let Some(f) = fstats
                .into_iter()
                .find(|x| x.depot_file.eq_ignore_ascii_case(depot_path))
            {
                action = f.action;
                file_type = f.file_type;
                have_rev = f.have_rev;
                head_rev = f.head_rev;
                exclusive = f.exclusive;
                our_lock = f.our_lock;
                other_lock = f.other_lock;
                change = f.change;
                local_path = f.local_path;
                client_file = f.client_file;
            }
        } else if let Some(cl) = shelved_cl {
            if let Ok(shelved) = p4.describe_shelved(&[cl]) {
                if let Some(sf) = shelved
                    .into_iter()
                    .find(|x| x.depot_file.eq_ignore_ascii_case(depot_path))
                {
                    action = sf.action;
                    file_type = sf.file_type;
                    have_rev = sf.rev;
                    exclusive = crate::p4::models::is_exclusive_type(&file_type);
                    change = cl.to_string();
                }
            }
        }
    }

    let rel_path = derive_rel_path(
        ws,
        depot_path,
        client_file.as_deref(),
        local_path.as_deref(),
    );

    let make_res = |is_binary: bool,
                    raw_lines: Vec<String>,
                    note: Option<String>,
                    resolved_type: String|
     -> FileDiffResult {
        let mut added = 0usize;
        let mut deleted = 0usize;
        for l in &raw_lines {
            if l.starts_with('+') {
                added += 1;
            } else if l.starts_with('-') {
                deleted += 1;
            }
        }
        let total = raw_lines.len();
        let truncated = limit > 0 && total > limit;
        let final_lines: Vec<String> = if truncated {
            raw_lines
                .into_iter()
                .take(limit)
                .map(|l| sanitize_diff_line(&l))
                .collect()
        } else {
            raw_lines
                .into_iter()
                .map(|l| sanitize_diff_line(&l))
                .collect()
        };
        let final_note = if truncated {
            Some(format!("Showing first {limit} of {total} diff lines"))
        } else {
            note
        };
        FileDiffResult {
            workspace_id: ws.id.clone(),
            workspace_name: ws.name.clone(),
            p4client: ws.p4client.clone(),
            depot_path: depot_path.to_string(),
            rel_path: rel_path.clone(),
            change: shelved_cl
                .map(|c| c.to_string())
                .unwrap_or_else(|| change.clone()),
            action: action.clone(),
            file_type: resolved_type,
            have_rev,
            head_rev,
            exclusive,
            our_lock,
            other_lock,
            is_binary,
            added,
            deleted,
            truncated,
            note: final_note,
            lines: final_lines,
            diff_basis: None,
            basis_label: None,
        }
    };

    // Shelved diff mode (`p4 describe -S -du <cl>`)
    if let Some(cl) = shelved_cl {
        let desc_out = p4.describe_diff(cl, true)?;
        let (hdr_type, section_lines) = extract_shelved_depot_section(&desc_out, depot_path);
        let eff_type = hdr_type
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| file_type.clone());
        let eff_exclusive = exclusive || crate::p4::models::is_exclusive_type(&eff_type);
        if is_binary_filetype(&eff_type) {
            let note = format_binary_note(
                &eff_type,
                &action,
                eff_exclusive,
                our_lock,
                other_lock,
                have_rev,
                head_rev,
            );
            return Ok(make_res(true, Vec::new(), Some(note), eff_type));
        }
        if section_lines.is_empty() {
            return Ok(make_res(
                false,
                Vec::new(),
                Some(format!("No content changes in shelved CL #{cl}")),
                eff_type,
            ));
        }
        return Ok(make_res(false, section_lines, None, eff_type));
    }

    // Binary filetype check
    if is_binary_filetype(&file_type) {
        let note = format_binary_note(
            &file_type,
            &action,
            exclusive,
            our_lock,
            other_lock,
            have_rev,
            head_rev,
        );
        return Ok(make_res(true, Vec::new(), Some(note), file_type));
    }

    // Delete / move/delete -> `p4 print -q <depot>#<have_rev>`
    if is_delete_action(&action) {
        let Some(rev) = have_rev else {
            return Ok(make_res(
                false,
                Vec::new(),
                Some(format!("{action} · no have revision to show")),
                file_type,
            ));
        };
        let printed = p4.print_file(&format!("{depot_path}#{rev}"))?;
        if printed.as_bytes().contains(&0u8) {
            return Ok(make_res(
                true,
                Vec::new(),
                Some(format_binary_note(
                    &file_type, &action, exclusive, our_lock, other_lock, have_rev, head_rev,
                )),
                file_type,
            ));
        }
        let body = split_text_lines(&printed);
        if body.is_empty() {
            return Ok(make_res(
                false,
                Vec::new(),
                Some("Deleted empty file (0 lines)".to_string()),
                file_type,
            ));
        }
        let mut lines = Vec::with_capacity(body.len() + 1);
        lines.push(format!("@@ -1,{} +0,0 @@", body.len()));
        for l in body {
            lines.push(format!("-{l}"));
        }
        return Ok(make_res(false, lines, None, file_type));
    }

    // Add / branch / import (or no have revision) -> read local file from disk (UTF-8 up to 1 MiB)
    if is_no_have_action(&action) || have_rev.is_none() {
        let disk_path = resolve_local_disk_path(ws, &rel_path, local_path.as_deref());
        let meta = match fs::metadata(&disk_path) {
            Ok(m) if m.is_file() => m,
            _ => {
                return Ok(make_res(
                    false,
                    Vec::new(),
                    Some(format!(
                        "Cannot preview local file (missing or unreadable: {})",
                        rel_path
                    )),
                    file_type,
                ));
            }
        };
        if meta.len() > MAX_LOCAL_PREVIEW_BYTES {
            return Ok(make_res(
                false,
                Vec::new(),
                Some(format!(
                    "File exceeds 1 MiB preview limit ({} bytes)",
                    meta.len()
                )),
                file_type,
            ));
        }
        let bytes = fs::read(&disk_path)?;
        if bytes.contains(&0u8) {
            return Ok(make_res(
                true,
                Vec::new(),
                Some(format!(
                    "Binary or UTF-16 file ({}) · contains NUL bytes",
                    if file_type.is_empty() { "binary" } else { &file_type }
                )),
                file_type,
            ));
        }
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(_) => {
                return Ok(make_res(
                    true,
                    Vec::new(),
                    Some("Non-UTF-8 binary file".to_string()),
                    file_type,
                ));
            }
        };
        let body = split_text_lines(&text);
        if body.is_empty() {
            return Ok(make_res(
                false,
                Vec::new(),
                Some("Empty new file (0 bytes)".to_string()),
                file_type,
            ));
        }
        let mut lines = Vec::with_capacity(body.len() + 1);
        lines.push(format!("@@ -0,0 +1,{} @@", body.len()));
        for l in body {
            lines.push(format!("+{l}"));
        }
        return Ok(make_res(false, lines, None, file_type));
    }

    // Edit / integrate / move/add -> `p4 diff -du <depot>`
    let diff_out = p4.diff_files(&[depot_path.to_string()])?;
    let all_lines: Vec<&str> = diff_out
        .trim_end_matches(|c| c == '\n' || c == '\r')
        .lines()
        .collect();
    let first_hunk = all_lines.iter().position(|l| l.starts_with("@@"));
    match first_hunk {
        None => Ok(make_res(
            false,
            Vec::new(),
            Some("No content changes against have revision".to_string()),
            file_type,
        )),
        Some(idx) => {
            let lines: Vec<String> = all_lines[idx..].iter().map(|s| (*s).to_string()).collect();
            Ok(make_res(false, lines, None, file_type))
        }
    }
}

pub fn cmd_file_diff(ctx: &AppContext, args: FileDiffArgs) -> Result<i32> {
    if args.depot.is_none() && args.rel_path.is_none() {
        return Err(anyhow!(
            "either --depot <depot_path> or --rel-path <path> must be provided"
        ));
    }

    let ws = ctx.resolve_workspace()?;
    let result = if args.since_turn.is_some() || args.since_ms.is_some() {
        crate::recent::compute_recent_file_diff(
            &ctx.store,
            ctx.runner(),
            &ws,
            args.depot.as_deref(),
            args.rel_path.as_deref(),
            args.since_turn,
            args.since_ms,
            args.limit,
        )?
    } else if let Some(ref depot) = args.depot {
        compute_file_diff(
            &ctx.store,
            ctx.runner(),
            &ws,
            depot,
            args.shelved,
            args.limit,
        )?
    } else {
        // `--depot` is None and `--rel-path` is Some: use P4 diff if opened, else recent local diff
        let rel = args.rel_path.as_deref().unwrap_or_default();
        let norm_rel = crate::recent::normalize_rel_path(&ws, Path::new(rel));
        let opened_depot = norm_rel.as_deref().and_then(|nr| {
            let is_win = is_windows_path(&ws.root_path);
            ctx.store
                .list_cached_opened_files(Some(&ws.p4client))
                .ok()
                .and_then(|files| {
                    files.into_iter().find_map(|f| {
                        let derived = derive_rel_path(
                            &ws,
                            &f.depot_path,
                            f.client_file.as_deref(),
                            f.local_path.as_deref(),
                        );
                        let cand = crate::recent::normalize_rel_path(&ws, Path::new(&derived))
                            .unwrap_or(derived);
                        let matches = if is_win {
                            cand.eq_ignore_ascii_case(nr)
                        } else {
                            cand == nr
                        };
                        if matches {
                            Some(f.depot_path)
                        } else {
                            None
                        }
                    })
                })
        });
        if let Some(depot) = opened_depot {
            compute_file_diff(
                &ctx.store,
                ctx.runner(),
                &ws,
                &depot,
                args.shelved,
                args.limit,
            )?
        } else {
            crate::recent::compute_recent_file_diff(
                &ctx.store,
                ctx.runner(),
                &ws,
                None,
                args.rel_path.as_deref(),
                None,
                None,
                args.limit,
            )?
        }
    };

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(EXIT_OK);
    }

    let display_path = if result.depot_path.is_empty() {
        &result.rel_path
    } else {
        &result.depot_path
    };
    let cl_label = if result.change.is_empty() {
        "unopened".to_string()
    } else {
        format!("CL {}", result.change)
    };
    let basis_suffix = result
        .basis_label
        .as_deref()
        .map(|b| format!(" · {b}"))
        .unwrap_or_default();
    println!(
        "{} · {} ({}) · {} [{}] +{} -{}{}",
        result.p4client,
        display_path,
        cl_label,
        result.action,
        if result.file_type.is_empty() {
            "?"
        } else {
            &result.file_type
        },
        result.added,
        result.deleted,
        basis_suffix
    );
    if result.lines.is_empty() {
        if let Some(ref note) = result.note {
            println!("  {note}");
        }
    } else {
        for line in &result.lines {
            println!("{line}");
        }
        if let Some(ref note) = result.note {
            println!("  [{note}]");
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p4::models::OpenedFile;
    use crate::p4::MockP4Runner;

    #[test]
    fn test_build_tree_report_populates_cl_kind_and_excludes_review_cl_overlaps() {
        let store = Store::open_in_memory().unwrap();
        let ws_a = WorkspaceRecord {
            id: "ws-a".into(),
            name: "peer-a".into(),
            root_path: "/tmp/peer-a".into(),
            p4client: "client_a".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        };
        let ws_b = WorkspaceRecord {
            id: "ws-b".into(),
            name: "peer-b".into(),
            root_path: "/tmp/peer-b".into(),
            p4client: "client_b".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws_a).unwrap();
        store.upsert_workspace(&ws_b).unwrap();

        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 100,
                workspace_id: "ws-a".into(),
                session_id: None,
                task_key: Some("feat-dash".into()),
                kind: "work".into(),
                status: "pending".into(),
                description: "Dash work".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 200,
                workspace_id: "ws-b".into(),
                session_id: None,
                task_key: None,
                kind: String::new(),
                status: "pending".into(),
                description: "[review] Inspect Dash.cpp".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        let mk_file = |client: &str, cl: &str| OpenedFile {
            depot_file: "//depot/Game/Source/Dash.cpp".into(),
            client_file: Some(format!("//{client}/Game/Source/Dash.cpp")),
            local_path: None,
            rev: Some(1),
            have_rev: Some(1),
            head_rev: Some(1),
            action: "edit".into(),
            change: cl.into(),
            file_type: "text".into(),
            user: "alex".into(),
            client: client.into(),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            other_opens: vec![],
        };
        store
            .replace_opened_files_for_client("client_a", &[mk_file("client_a", "100")])
            .unwrap();
        store
            .replace_opened_files_for_client("client_b", &[mk_file("client_b", "200")])
            .unwrap();
        store.recompute_local_overlaps().unwrap();

        let tree = build_tree_report(&store, &MockP4Runner::default(), true).unwrap();
        assert!(tree.active_overlaps.is_empty());

        let a = tree.workspaces.iter().find(|w| w.workspace_id == "ws-a").unwrap();
        assert_eq!(a.changelists[0].kind, "work");
        assert!(a.changelists[0].files[0].overlaps.is_empty());

        let b = tree.workspaces.iter().find(|w| w.workspace_id == "ws-b").unwrap();
        assert_eq!(b.changelists[0].kind, "review");
        assert!(b.changelists[0].files[0].overlaps.is_empty());
        assert!(b.changelists[0].files[0].modified_at_ms.is_none());
    }

    #[test]
    fn test_build_tree_report_populates_modified_at_ms_and_snapshots_when_live() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = WorkspaceRecord {
            id: "ws-1".into(),
            name: "worker-1".into(),
            root_path: dir.path().to_string_lossy().to_string(),
            p4client: "client_1".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws).unwrap();

        let existing = dir.path().join("Source/Player.cpp");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, "int hp = 100;\n").unwrap();

        let mk_file = |rel: &str, local: Option<String>| OpenedFile {
            depot_file: format!("//depot/Game/{rel}"),
            client_file: Some(format!("//client_1/{rel}")),
            local_path: local,
            rev: Some(1),
            have_rev: Some(1),
            head_rev: Some(1),
            action: "edit".into(),
            change: "100".into(),
            file_type: "text".into(),
            user: "alex".into(),
            client: "client_1".into(),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            other_opens: vec![],
        };
        store
            .replace_opened_files_for_client(
                "client_1",
                &[
                    mk_file(
                        "Source/Player.cpp",
                        Some(existing.to_string_lossy().to_string()),
                    ),
                    mk_file("Source/Missing.cpp", None),
                ],
            )
            .unwrap();

        // Cached report still reads local mtime when present, None when missing
        let tree = build_tree_report(&store, &MockP4Runner::default(), true).unwrap();
        let files = &tree.workspaces[0].changelists[0].files;
        let player = files.iter().find(|f| f.rel_path == "Source/Player.cpp").unwrap();
        let missing = files.iter().find(|f| f.rel_path == "Source/Missing.cpp").unwrap();
        assert!(player.modified_at_ms.is_some());
        assert!(missing.modified_at_ms.is_none());

        // Live report with recent tracking enabled opportunistically records tree_poll revisions
        let settings = Settings::default();
        let runner = MockP4Runner::default()
            .with_response("changes", "")
            .with_response(
                "fstat",
                format!(
                    "... depotFile //depot/Game/Source/Player.cpp\n\
                     ... clientFile //client_1/Source/Player.cpp\n\
                     ... path {}\n\
                     ... haveRev 1\n\
                     ... headRev 1\n\
                     ... action edit\n\
                     ... change 100\n\
                     ... type text\n\n",
                    existing.to_string_lossy()
                ),
            )
            .with_response("diff", "");
        let _live = build_tree_report_with_settings(&store, &runner, false, Some(&settings)).unwrap();
        let rev = store
            .latest_file_revision("ws-1", "Source/Player.cpp")
            .unwrap()
            .expect("tree_poll revision should be recorded");
        assert_eq!(rev.source, "tree_poll");
        assert!(rev.existed);
    }
}
