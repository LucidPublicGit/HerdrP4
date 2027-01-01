use crate::cli::{AppContext, EXIT_OK};
use crate::p4::P4Client;
use crate::ui::{collect_dashboard_snapshot, format_prompt_segment, render_dashboard_html};
use crate::watcher::run_watch_once;
use anyhow::Result;
use clap::Args;
use std::fs;
use std::path::PathBuf;
use std::thread;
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

    loop {
        let summary = run_watch_once(&ctx.store, ctx.runner())?;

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

    let mut diff_title = None;
    let mut diff_text = None;
    if let Some(cl) = args.diff_cl {
        if let Some(cl_rec) = snap.changelists.iter().find(|c| c.cl_number == cl) {
            if let Some(ws) = snap.workspaces.iter().find(|w| w.id == cl_rec.workspace_id) {
                let p4 = P4Client::new(ctx.runner(), ctx.scope_for(ws));
                let files: Vec<String> = snap
                    .opened_files
                    .iter()
                    .filter(|f| f.p4client == ws.p4client && f.cl_number == cl.to_string())
                    .map(|f| f.depot_path.clone())
                    .collect();
                if let Ok(d) = p4.diff_files(&files) {
                    if !d.trim().is_empty() {
                        diff_title = Some(format!("CL #{cl} · {} ({})", ws.p4client, cl_rec.description));
                        diff_text = Some(d);
                    }
                }
            }
        }
    }

    let html = render_dashboard_html(&snap, diff_title.as_deref(), diff_text.as_deref());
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
                "overlaps": snap.active_overlaps.len(),
            }))?
        );
    } else {
        println!("Wrote live HTML dashboard snapshot to {}", args.out.display());
    }

    Ok(EXIT_OK)
}
