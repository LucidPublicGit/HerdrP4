use crate::cli::inspect::{compute_file_diff, derive_rel_path, is_binary_filetype};
use crate::cli::{AppContext, EXIT_OK};
use crate::recent::{
    now_ms, record_turn_end_with_budget, record_turn_start_with_budget, MAX_TURNS_PER_WORKSPACE,
};
use crate::store::{effective_cl_kind, Store};
use crate::ui::{
    collect_dashboard_snapshot, dashboard_diff_key, format_prompt_segment,
    render_dashboard_html_interactive_with_review_url, DashboardFileDiff,
};
use crate::watcher::{run_watch_once, spawn_hc_events_listener, HerdrTurnSignal};
use anyhow::Result;
use clap::Args;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Run a single throttled poll pass and exit
    #[arg(long)]
    pub once: bool,

    /// Poll interval in seconds (enforces a minimum of 5s to avoid hammering Helix Core)
    #[arg(long)]
    pub interval: Option<u64>,

    /// Optional JSON snapshot file path written each cycle (consumed by the Herdr mod)
    #[arg(long)]
    pub snapshot_out: Option<PathBuf>,

    /// Disable background `hc events --json` turn tracking for recent-change snapshots
    #[arg(long)]
    pub no_track_turns: bool,
}

struct TurnListenerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for TurnListenerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_turn_tracker(ctx: &AppContext) -> TurnListenerGuard {
    let stop = Arc::new(AtomicBool::new(false));
    let db_path = ctx.db_path.clone();
    let ignore_patterns = ctx.config.settings.ignore_patterns.clone();
    let retention_hours = ctx.config.settings.recent_retention_hours;
    let max_storage_mb = ctx.config.settings.recent_max_storage_mb;

    let mut thread_store: Option<Store> = None;
    let handle = spawn_hc_events_listener(Arc::clone(&stop), move |signal| {
        if thread_store.is_none() {
            match Store::open(&db_path) {
                Ok(s) => thread_store = Some(s),
                Err(_) => return,
            }
        }
        let Some(store) = thread_store.as_ref() else {
            return;
        };

        let find_ws = |cwd: &str| {
            if cwd.is_empty() {
                return None;
            }
            if let Ok(Some(ws)) = store.find_workspace_for_cwd(cwd) {
                return Some(ws);
            }
            fs::canonicalize(cwd)
                .ok()
                .and_then(|c| store.find_workspace_for_cwd(&c.to_string_lossy()).ok().flatten())
        };

        match signal {
            HerdrTurnSignal::TurnStarted {
                terminal_id,
                agent_name,
                cwd,
                raw_turn,
                timestamp_ms,
            } => {
                if let Some(ws) = find_ws(&cwd) {
                    let _ = record_turn_start_with_budget(
                        store,
                        &ws,
                        &ignore_patterns,
                        &terminal_id,
                        &agent_name,
                        raw_turn,
                        timestamp_ms,
                        retention_hours,
                        max_storage_mb,
                    );
                }
            }
            HerdrTurnSignal::TurnEnded {
                terminal_id,
                agent_name,
                cwd,
                raw_turn,
                end_state,
                timestamp_ms,
            } => {
                if let Some(ws) = find_ws(&cwd) {
                    let _ = record_turn_end_with_budget(
                        store,
                        &ws,
                        &ignore_patterns,
                        &terminal_id,
                        &agent_name,
                        raw_turn,
                        &end_state,
                        timestamp_ms,
                        retention_hours,
                        max_storage_mb,
                    );
                }
            }
        }
    });

    TurnListenerGuard {
        stop,
        handle: Some(handle),
    }
}

#[derive(Args, Debug)]
pub struct PromptArgs {
    /// Refresh from live Helix before emitting prompt (default: fast SQLite cache read)
    #[arg(long)]
    pub live: bool,
}

#[derive(Args, Debug)]
pub struct SnapshotHtmlArgs {
    /// Output HTML file path
    #[arg(long, short = 'o')]
    pub out: PathBuf,

    /// Optional workspace + CL to include a live unified diff preview
    #[arg(long)]
    pub diff_cl: Option<i64>,

    /// Refresh all workspaces from Helix before rendering
    #[arg(long)]
    pub refresh: bool,
}

pub fn cmd_watch(ctx: &AppContext, args: WatchArgs) -> Result<i32> {
    let interval_secs = args
        .interval
        .unwrap_or(ctx.config.settings.poll_interval_secs)
        .max(5);

    let _turn_listener = if !args.once
        && !args.no_track_turns
        && ctx.config.settings.effective_recent_tracking_enabled()
    {
        Some(spawn_turn_tracker(ctx))
    } else {
        None
    };

    loop {
        let summary = run_watch_once(&ctx.store, ctx.runner())?;

        let _ = ctx.store.maybe_prune_recent_history(
            ctx.config.settings.recent_retention_hours,
            MAX_TURNS_PER_WORKSPACE,
            ctx.config.settings.recent_max_storage_mb,
            now_ms(),
        );

        if let Some(ref snap_path) = args.snapshot_out {
            let snap = collect_dashboard_snapshot(&ctx.store)?;
            if let Some(parent) = snap_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(snap_path, serde_json::to_string_pretty(&snap)?)?;
        }

        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        } else {
            println!(
                "[px watch {}] polled {} workspace(s), active_overlaps={}, herdr_terminals={}",
                summary.timestamp,
                summary.workspaces.len(),
                summary.active_overlaps.len(),
                summary.herdr_terminals.len()
            );
            for w in &summary.workspaces {
                if let Some(ref err) = w.error {
                    println!("  {} ({}) ERROR: {}", w.workspace_id, w.p4client, err);
                } else {
                    println!(
                        "  {} ({}) pending_cls={} opened={} shelved={}",
                        w.workspace_id, w.p4client, w.pending_cls, w.opened_files, w.shelved_cls
                    );
                }
            }
            for ov in &summary.active_overlaps {
                println!(
                    "  ! OVERLAP [{}] {} ({} <-> {})",
                    ov.conflict_type, ov.depot_path, ov.primary_client, ov.conflicting_client
                );
            }
        }

        if args.once {
            break;
        }
        thread::sleep(Duration::from_secs(interval_secs));
    }

    Ok(EXIT_OK)
}

pub fn cmd_prompt(ctx: &AppContext, args: PromptArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    if args.live {
        let _ = crate::watcher::poll_workspace(&ctx.store, ctx.runner(), &ws);
        let _ = ctx.store.recompute_local_overlaps();
    }

    let files = ctx.store.list_cached_opened_files(Some(&ws.p4client))?;
    let sessions = ctx.store.list_sessions()?;
    let active_cl = sessions
        .iter()
        .find(|s| s.workspace_id == ws.id)
        .and_then(|s| s.active_cl);
    let locked = files
        .iter()
        .filter(|f| f.our_lock || f.other_lock || f.exclusive)
        .count();
    let overlaps = ctx
        .store
        .list_active_overlaps()?
        .into_iter()
        .filter(|o| o.primary_client == ws.p4client || o.conflicting_client == ws.p4client)
        .count();
    let pending_approvals = ctx.store.list_approvals(Some("pending"))?.len();

    let seg = format_prompt_segment(
        &ws.p4client,
        active_cl,
        files.len(),
        locked,
        overlaps,
        pending_approvals,
    );

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "prompt": seg,
                "client": ws.p4client,
                "active_cl": active_cl,
                "opened": files.len(),
                "locked": locked,
                "overlaps": overlaps,
                "pending_approvals": pending_approvals,
            }))?
        );
    } else {
        println!("{seg}");
    }

    Ok(EXIT_OK)
}

pub fn cmd_snapshot_html(ctx: &AppContext, args: SnapshotHtmlArgs) -> Result<i32> {
    if args.refresh {
        let _ = run_watch_once(&ctx.store, ctx.runner());
    }
    let snap = collect_dashboard_snapshot(&ctx.store)?;

    let mut file_diffs: Vec<DashboardFileDiff> = Vec::new();
    for ws in &snap.workspaces {
        let is_reviewer = ws.role.eq_ignore_ascii_case("reviewer");
        let ws_files: Vec<_> = snap
            .opened_files
            .iter()
            .filter(|f| f.p4client.eq_ignore_ascii_case(&ws.p4client))
            .collect();

        for f in ws_files {
            let cl_rec = snap
                .changelists
                .iter()
                .find(|c| c.workspace_id == ws.id && c.cl_number.to_string() == f.cl_number);
            let cl_description = cl_rec
                .map(|c| c.description.clone())
                .unwrap_or_default();
            let cl_kind = match cl_rec {
                Some(c) => effective_cl_kind(
                    &c.kind,
                    &c.description,
                    c.task_key.as_deref(),
                    &ws.role,
                ),
                None => effective_cl_kind("", "", None, &ws.role),
            }
            .to_string();

            let mut overlaps_set: BTreeSet<String> = BTreeSet::new();
            if !is_reviewer && cl_kind != "review" {
                for ov in &snap.active_overlaps {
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
            let overlaps: Vec<String> = overlaps_set.into_iter().collect();

            let key = dashboard_diff_key(&ws.id, &f.depot_path);
            match compute_file_diff(&ctx.store, ctx.runner(), ws, &f.depot_path, None, 1500) {
                Ok(res) => {
                    file_diffs.push(DashboardFileDiff {
                        key,
                        workspace_id: ws.id.clone(),
                        workspace_name: ws.name.clone(),
                        p4client: ws.p4client.clone(),
                        role: ws.role.clone(),
                        cl: f.cl_number.clone(),
                        cl_description,
                        cl_kind,
                        depot_path: res.depot_path,
                        rel_path: res.rel_path,
                        action: res.action,
                        file_type: res.file_type,
                        have_rev: res.have_rev,
                        head_rev: res.head_rev,
                        exclusive: res.exclusive,
                        our_lock: res.our_lock,
                        other_lock: res.other_lock,
                        overlaps,
                        is_binary: res.is_binary,
                        added: res.added,
                        deleted: res.deleted,
                        truncated: res.truncated,
                        note: res.note,
                        lines: res.lines,
                    });
                }
                Err(err) => {
                    let rel_path = derive_rel_path(
                        ws,
                        &f.depot_path,
                        f.client_file.as_deref(),
                        f.local_path.as_deref(),
                    );
                    file_diffs.push(DashboardFileDiff {
                        key,
                        workspace_id: ws.id.clone(),
                        workspace_name: ws.name.clone(),
                        p4client: ws.p4client.clone(),
                        role: ws.role.clone(),
                        cl: f.cl_number.clone(),
                        cl_description,
                        cl_kind,
                        depot_path: f.depot_path.clone(),
                        rel_path,
                        action: f.action.clone(),
                        file_type: f.file_type.clone(),
                        have_rev: f.have_rev,
                        head_rev: f.head_rev,
                        exclusive: f.exclusive,
                        our_lock: f.our_lock,
                        other_lock: f.other_lock,
                        overlaps,
                        is_binary: is_binary_filetype(&f.file_type),
                        added: 0,
                        deleted: 0,
                        truncated: false,
                        note: Some(format!("Unable to load diff: {err}")),
                        lines: Vec::new(),
                    });
                }
            }
        }
    }

    let initial_key = args.diff_cl.and_then(|cl| {
        let cl_s = cl.to_string();
        file_diffs
            .iter()
            .find(|d| d.cl == cl_s && !d.lines.is_empty())
            .or_else(|| file_diffs.iter().find(|d| d.cl == cl_s))
            .map(|d| d.key.clone())
    });

    let review_url_tmpl = ctx.config.settings.effective_review_url_template();
    let html = render_dashboard_html_interactive_with_review_url(
        &snap,
        &file_diffs,
        initial_key.as_deref(),
        None,
        None,
        review_url_tmpl.as_deref(),
    );
    if let Some(parent) = args.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(&args.out, html)?;

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "html_path": args.out,
                "workspaces": snap.workspaces.len(),
                "changelists": snap.changelists.len(),
                "opened_files": snap.opened_files.len(),
                "diffs_collected": file_diffs.len(),
                "overlaps": snap.active_overlaps.len(),
            }))?
        );
    } else {
        println!(
            "Wrote live interactive HTML dashboard snapshot to {} ({} file diffs across {} workspaces)",
            args.out.display(),
            file_diffs.len(),
            snap.workspaces.len()
        );
    }

    Ok(EXIT_OK)
}
