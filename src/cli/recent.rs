use crate::cli::{AppContext, EXIT_OK};
use crate::config::{is_windows_path, HerdrContext};
use crate::recent::{
    build_recent_report_with_options, normalize_rel_path, now_ms, record_hook_edit,
    record_tracking_marker, record_turn_end_with_budget, record_turn_start_with_budget,
    snapshot_workspace_files, summarize_tracking_marker, RecentReportOptions,
    DEFAULT_INLINE_DIFF_LIMIT, MAX_TURNS_PER_WORKSPACE,
};
use crate::store::WorkspaceRecord;
use anyhow::{anyhow, Result};
use clap::Args;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Args, Debug)]
pub struct CheckpointArgs {
    /// Herdr terminal ID (defaults to HC_TERMINAL_ID)
    #[arg(long)]
    pub terminal: Option<String>,

    /// Turn lifecycle event: start, end, tick, mark, or clear-mark
    #[arg(long, default_value = "tick")]
    pub event: String,

    /// Raw agent turn number (default: 0)
    #[arg(long, default_value_t = 0)]
    pub turn: i64,

    /// Turn state (defaults to "working" for start, "done" for end)
    #[arg(long)]
    pub state: Option<String>,

    /// Agent name (defaults to PX_AGENT_NAME / CLAUDE_AGENT_NAME / CODEX_AGENT_NAME)
    #[arg(long)]
    pub agent: Option<String>,

    /// Working directory to resolve the registered workspace (defaults to current directory)
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Optional short label attached to a tracking marker (`--event mark`)
    #[arg(long)]
    pub label: Option<String>,

    /// Apply `--event mark` or `--event clear-mark` across all registered workspaces
    #[arg(long)]
    pub all_workspaces: bool,
}

#[derive(Args, Debug)]
pub struct RecordEditArgs {
    /// Edit hook phase: pre or post
    #[arg(long)]
    pub phase: String,

    /// Local file path being edited (absolute or workspace-relative)
    #[arg(long)]
    pub path: PathBuf,

    /// Herdr terminal ID (defaults to HC_TERMINAL_ID)
    #[arg(long)]
    pub terminal: Option<String>,

    /// Agent name metadata
    #[arg(long)]
    pub agent: Option<String>,

    /// Tool name metadata (e.g. Edit, Write)
    #[arg(long)]
    pub tool: Option<String>,
}

#[derive(Args, Debug)]
pub struct RecentArgs {
    /// Filter by Herdr terminal ID
    #[arg(long)]
    pub terminal: Option<String>,

    /// Window mode: last-turn (default), live, marker, 5m, 15m, 1h, all
    #[arg(long, default_value = "last-turn")]
    pub window: String,

    /// Inspect a specific logical turn ID
    #[arg(long)]
    pub turn_id: Option<i64>,

    /// Start of a multi-turn range (inclusive; baseline taken at start of this turn)
    #[arg(long)]
    pub from_turn: Option<i64>,

    /// End of a multi-turn range (inclusive; defaults to latest turn / working copy when omitted)
    #[arg(long)]
    pub to_turn: Option<i64>,

    /// Filter turns and files to a specific Perforce changelist number, "default", or "unopened"
    #[arg(long)]
    pub cl: Option<String>,

    /// Include pre-computed unified diffs inline for changed files (avoids extra `px file-diff` calls)
    #[arg(long)]
    pub include_diffs: bool,

    /// Maximum lines per inline diff when `--include-diffs` is enabled
    #[arg(long, default_value_t = DEFAULT_INLINE_DIFF_LIMIT)]
    pub diff_limit: usize,
}

fn resolve_workspace_for_dir(ctx: &AppContext, dir: &Path) -> Result<Option<WorkspaceRecord>> {
    if let Some(ref key) = ctx.workspace_override {
        return ctx.store.get_workspace_by_id_or_name(key);
    }
    let dir_str = dir.to_string_lossy().to_string();
    if let Some(ws) = ctx.store.find_workspace_for_cwd(&dir_str)? {
        return Ok(Some(ws));
    }
    if let Ok(canon) = fs::canonicalize(dir) {
        let canon_str = canon.to_string_lossy().to_string();
        if let Some(ws) = ctx.store.find_workspace_for_cwd(&canon_str)? {
            return Ok(Some(ws));
        }
    }
    Ok(None)
}

fn resolve_workspace_for_file(ctx: &AppContext, file_path: &Path) -> Result<Option<WorkspaceRecord>> {
    if let Some(ref key) = ctx.workspace_override {
        return ctx.store.get_workspace_by_id_or_name(key);
    }
    let raw = file_path.to_string_lossy();
    let is_abs = file_path.is_absolute() || is_windows_path(&raw);
    if is_abs {
        let all = ctx.store.list_workspaces()?;
        let mut best: Option<WorkspaceRecord> = None;
        for ws in all {
            if normalize_rel_path(&ws, file_path).is_some() {
                let replace = match &best {
                    None => true,
                    Some(prev) => ws.root_path.len() > prev.root_path.len(),
                };
                if replace {
                    best = Some(ws);
                }
            }
        }
        return Ok(best);
    }
    resolve_workspace_for_dir(ctx, &ctx.cwd)
}

fn emit_skipped(json_mode: bool, reason: &str) -> Result<i32> {
    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "recorded": false,
                "reason": reason,
            }))?
        );
    }
    Ok(EXIT_OK)
}

pub fn cmd_checkpoint(ctx: &AppContext, args: CheckpointArgs) -> Result<i32> {
    if !ctx.config.settings.effective_recent_tracking_enabled() {
        return emit_skipped(ctx.json, "recent_tracking_disabled");
    }

    let event = args.event.trim().to_ascii_lowercase();
    let now = now_ms();

    if event == "mark" || event == "clear-mark" {
        let herdr = HerdrContext::from_env();
        let terminal_id = args
            .terminal
            .filter(|s| !s.trim().is_empty())
            .or(herdr.terminal_id);
        let label = args.label.as_deref().unwrap_or("");

        if event == "mark" {
            let target_workspaces: Vec<WorkspaceRecord> = if args.all_workspaces {
                ctx.store.list_workspaces()?
            } else {
                let target_cwd = args.cwd.as_deref().unwrap_or(&ctx.cwd);
                match resolve_workspace_for_dir(ctx, target_cwd)? {
                    Some(ws) => vec![ws],
                    None => return emit_skipped(ctx.json, "outside_registered_workspace"),
                }
            };
            if target_workspaces.is_empty() {
                return emit_skipped(ctx.json, "no_registered_workspaces");
            }

            let mut summaries = Vec::with_capacity(target_workspaces.len());
            let mut total_snapshotted = 0usize;
            for ws in &target_workspaces {
                let (summary, snap_count) = record_tracking_marker(
                    &ctx.store,
                    ws,
                    &ctx.config.settings.ignore_patterns,
                    terminal_id.as_deref(),
                    label,
                    now,
                )?;
                total_snapshotted += snap_count;
                summaries.push(summary);
            }

            if ctx.json {
                let primary = if summaries.len() > 1 {
                    summarize_tracking_marker(&ctx.store, None)?
                } else {
                    summaries.first().cloned()
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "recorded": true,
                        "event": "mark",
                        "workspace_id": if summaries.len() == 1 { Some(summaries[0].workspace_id.as_str()) } else { None },
                        "workspace_count": summaries.len(),
                        "files_snapshotted": total_snapshotted,
                        "marker": primary,
                        "markers": summaries,
                    }))?
                );
            } else if summaries.len() == 1 {
                println!(
                    "checkpoint mark: ws={} snapshotted {} file(s)",
                    summaries[0].workspace_name, total_snapshotted
                );
            } else {
                println!(
                    "checkpoint mark: {} workspaces, snapshotted {} file(s)",
                    summaries.len(),
                    total_snapshotted
                );
            }
            return Ok(EXIT_OK);
        }

        // event == "clear-mark"
        if args.all_workspaces {
            let cleared_count = ctx.store.clear_all_tracking_markers()?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "recorded": true,
                        "event": "clear-mark",
                        "cleared": cleared_count > 0,
                        "cleared_count": cleared_count,
                        "all_workspaces": true,
                    }))?
                );
            } else {
                println!("checkpoint clear-mark: cleared {cleared_count} workspace marker(s)");
            }
            return Ok(EXIT_OK);
        }

        let target_cwd = args.cwd.as_deref().unwrap_or(&ctx.cwd);
        let Some(ws) = resolve_workspace_for_dir(ctx, target_cwd)? else {
            return emit_skipped(ctx.json, "outside_registered_workspace");
        };
        let cleared = ctx.store.clear_tracking_marker(&ws.id)?;
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "recorded": true,
                    "event": "clear-mark",
                    "workspace_id": ws.id,
                    "cleared": cleared,
                    "cleared_count": if cleared { 1 } else { 0 },
                }))?
            );
        } else {
            println!(
                "checkpoint clear-mark: ws={} cleared={}",
                ws.name, cleared
            );
        }
        return Ok(EXIT_OK);
    }

    let target_cwd = args.cwd.as_deref().unwrap_or(&ctx.cwd);
    let Some(ws) = resolve_workspace_for_dir(ctx, target_cwd)? else {
        return emit_skipped(ctx.json, "outside_registered_workspace");
    };

    let herdr = HerdrContext::from_env();
    let terminal_id = args
        .terminal
        .filter(|s| !s.trim().is_empty())
        .or(herdr.terminal_id)
        .unwrap_or_else(|| "default".to_string());
    let agent_name = args
        .agent
        .filter(|s| !s.trim().is_empty())
        .or(herdr.agent_name)
        .unwrap_or_else(|| "agent".to_string());

    match event.as_str() {
        "start" => {
            let state = args.state.as_deref().unwrap_or("working");
            let (turn, created) = record_turn_start_with_budget(
                &ctx.store,
                &ws,
                &ctx.config.settings.ignore_patterns,
                &terminal_id,
                &agent_name,
                args.turn,
                now,
                ctx.config.settings.recent_retention_hours,
                ctx.config.settings.recent_max_storage_mb,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "recorded": true,
                        "event": "start",
                        "state": state,
                        "created": created,
                        "workspace_id": ws.id,
                        "turn": turn,
                    }))?
                );
            } else {
                println!(
                    "checkpoint start: ws={} terminal={} logical_turn={} (id={}, created={})",
                    ws.name, terminal_id, turn.logical_turn, turn.id, created
                );
            }
            Ok(EXIT_OK)
        }
        "end" => {
            let end_state = args.state.as_deref().unwrap_or("done");
            let turn = record_turn_end_with_budget(
                &ctx.store,
                &ws,
                &ctx.config.settings.ignore_patterns,
                &terminal_id,
                &agent_name,
                args.turn,
                end_state,
                now,
                ctx.config.settings.recent_retention_hours,
                ctx.config.settings.recent_max_storage_mb,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "recorded": true,
                        "event": "end",
                        "state": end_state,
                        "workspace_id": ws.id,
                        "turn": turn,
                    }))?
                );
            } else {
                println!(
                    "checkpoint end: ws={} terminal={} logical_turn={} state={}",
                    ws.name, terminal_id, turn.logical_turn, end_state
                );
            }
            Ok(EXIT_OK)
        }
        "tick" => {
            let revs = snapshot_workspace_files(
                &ctx.store,
                &ws,
                &ctx.config.settings.ignore_patterns,
                Some(&terminal_id),
                Some(args.turn),
                "checkpoint_tick",
                now,
            )?;
            let _ = ctx.store.maybe_prune_recent_history(
                ctx.config.settings.recent_retention_hours,
                MAX_TURNS_PER_WORKSPACE,
                ctx.config.settings.recent_max_storage_mb,
                now,
            );
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "recorded": true,
                        "event": "tick",
                        "workspace_id": ws.id,
                        "terminal_id": terminal_id,
                        "files_snapshotted": revs.len(),
                    }))?
                );
            } else {
                println!(
                    "checkpoint tick: ws={} terminal={} snapshotted {} file(s)",
                    ws.name,
                    terminal_id,
                    revs.len()
                );
            }
            Ok(EXIT_OK)
        }
        other => Err(anyhow!(
            "unsupported --event `{other}`; expected one of: start, end, tick, mark, clear-mark"
        )),
    }
}

pub fn cmd_record_edit(ctx: &AppContext, args: RecordEditArgs) -> Result<i32> {
    if !ctx.config.settings.effective_recent_tracking_enabled() {
        return emit_skipped(ctx.json, "recent_tracking_disabled");
    }

    let phase = args.phase.trim().to_ascii_lowercase();
    if phase != "pre" && phase != "post" {
        return emit_skipped(ctx.json, "invalid_phase");
    }

    let Some(ws) = resolve_workspace_for_file(ctx, &args.path)? else {
        return emit_skipped(ctx.json, "outside_registered_workspace");
    };

    let herdr = HerdrContext::from_env();
    let terminal_id = args
        .terminal
        .filter(|s| !s.trim().is_empty())
        .or(herdr.terminal_id);

    let now = now_ms();
    let recorded = record_hook_edit(
        &ctx.store,
        &ws,
        &ctx.config.settings.ignore_patterns,
        &args.path,
        &phase,
        terminal_id.as_deref(),
        now,
    )?;

    let _ = ctx.store.maybe_prune_recent_history(
        ctx.config.settings.recent_retention_hours,
        MAX_TURNS_PER_WORKSPACE,
        ctx.config.settings.recent_max_storage_mb,
        now,
    );

    let Some(rev) = recorded else {
        return emit_skipped(ctx.json, "ignored_or_outside_workspace");
    };

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "recorded": true,
                "phase": phase,
                "workspace_id": ws.id,
                "rel_path": rev.rel_path,
                "revision_id": rev.id,
                "existed": rev.existed,
                "is_binary": rev.is_binary,
                "terminal_id": rev.terminal_id,
                "agent": args.agent,
                "tool": args.tool,
            }))?
        );
    } else {
        println!(
            "record-edit ({}): ws={} {} (rev #{})",
            phase, ws.name, rev.rel_path, rev.id
        );
    }

    Ok(EXIT_OK)
}

fn format_recent_report_output(report: &crate::recent::RecentReport, json_mode: bool) -> Result<String> {
    use std::fmt::Write as _;

    if json_mode {
        return Ok(format!("{}\n", serde_json::to_string(report)?));
    }

    let mut out = String::new();
    let cl_header_tag = report
        .cl_filter
        .as_deref()
        .map(|cl| {
            if cl.eq_ignore_ascii_case("default") || cl.eq_ignore_ascii_case("unopened") {
                format!(" · cl={cl}")
            } else {
                format!(" · CL#{cl}")
            }
        })
        .unwrap_or_default();

    if report.effective_window == "marker" {
        if let Some(ref m) = report.tracking_marker {
            let lbl = if m.label.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", m.label)
            };
            let _ = writeln!(
                out,
                "Recent changes · Tracked{} ({} turn{}, ws={}){}",
                lbl,
                m.turns_since,
                if m.turns_since == 1 { "" } else { "s" },
                m.workspace_name,
                cl_header_tag
            );
        } else {
            let _ = writeln!(out, "Recent changes · Tracked (no active marker){cl_header_tag}");
        }
    } else if let Some(ref tr) = report.turn_range {
        let live_tag = if tr.to_turn.is_live { " LIVE" } else { "" };
        let _ = writeln!(
            out,
            "Recent changes · Turns #{}–#{} ({} turns, terminal={}, agent={}){}{}",
            tr.from_turn.logical_turn,
            tr.to_turn.logical_turn,
            tr.turn_count,
            tr.to_turn.terminal_id,
            tr.to_turn.agent_name,
            live_tag,
            cl_header_tag
        );
    } else if let Some(ref turn) = report.turn {
        let live_tag = if turn.is_live { " LIVE" } else { "" };
        let _ = writeln!(
            out,
            "Recent changes · Turn #{} (id={}, {}, terminal={}, agent={}){}{}",
            turn.logical_turn,
            turn.id,
            turn.status,
            turn.terminal_id,
            turn.agent_name,
            live_tag,
            cl_header_tag
        );
    } else {
        let _ = writeln!(
            out,
            "Recent changes · window={}{}{}",
            report.effective_window,
            report
                .terminal_id
                .as_deref()
                .map(|t| format!(" terminal={t}"))
                .unwrap_or_default(),
            cl_header_tag
        );
    }

    if let Some(ref note) = report.fallback_note {
        let _ = writeln!(out, "  note: {note}");
    }

    if report.files.is_empty() {
        let _ = writeln!(out, "  (no changed files in this window)");
        return Ok(out);
    }

    for f in &report.files {
        let cl_tag = if !f.is_opened {
            "unopened".to_string()
        } else if f.cl.is_empty() || f.cl.eq_ignore_ascii_case("default") {
            "default".to_string()
        } else {
            format!("CL#{}", f.cl)
        };
        let stat_tag = if f.is_binary {
            format!("[{}]", f.file_type)
        } else {
            format!("+{}/-{}", f.added, f.deleted)
        };
        let _ = writeln!(
            out,
            "  [{ws}] {action:7} {rel} ({cl}, {stat}, basis={basis})",
            ws = f.workspace_name,
            action = f.action,
            rel = f.rel_path,
            cl = cl_tag,
            stat = stat_tag,
            basis = f.baseline_source,
        );
    }

    Ok(out)
}

pub fn cmd_recent(ctx: &AppContext, args: RecentArgs) -> Result<i32> {
    let ws_filter = match ctx.workspace_override {
        Some(ref key) => Some(
            ctx.store
                .get_workspace_by_id_or_name(key)?
                .ok_or_else(|| anyhow!("workspace `{key}` is not registered; run `px init` first"))?,
        ),
        None => None,
    };

    let report = build_recent_report_with_options(
        &ctx.store,
        ctx.runner(),
        ws_filter.as_ref(),
        args.terminal.as_deref(),
        &args.window,
        args.turn_id,
        ctx.config.settings.recent_retention_hours,
        RecentReportOptions {
            include_diffs: args.include_diffs,
            diff_limit: args.diff_limit,
            cl_filter: args.cl,
            from_turn_id: args.from_turn,
            to_turn_id: args.to_turn,
        },
    )?;

    let rendered = format_recent_report_output(&report, ctx.json)?;
    print!("{rendered}");
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, PolicyConfig};
    use crate::p4::SystemP4Runner;
    use crate::store::Store;

    fn test_ctx(dir: &Path, enabled: bool) -> AppContext {
        let mut config = AppConfig::default();
        config.settings.recent_tracking_enabled = enabled;
        let db_path = dir.join("state.db");
        let store = Store::open(&db_path).unwrap();
        AppContext {
            config,
            policy: PolicyConfig::default(),
            db_path,
            store,
            runner: SystemP4Runner::default(),
            json: true,
            workspace_override: None,
            cwd: dir.to_path_buf(),
        }
    }

    #[test]
    fn test_checkpoint_and_record_edit_exit_zero_when_disabled_or_outside_ws() {
        let dir = tempfile::tempdir().unwrap();
        let ws_root = dir.path().join("ws");
        fs::create_dir_all(&ws_root).unwrap();

        // Disabled tracking exits 0 without writing turns
        let ctx_disabled = test_ctx(dir.path(), false);
        let code = cmd_checkpoint(
            &ctx_disabled,
            CheckpointArgs {
                terminal: Some("t1".into()),
                event: "start".into(),
                turn: 1,
                state: None,
                agent: Some("claude".into()),
                cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
            },
        )
        .unwrap();
        assert_eq!(code, EXIT_OK);
        assert!(ctx_disabled.store.list_turns(None, None, 10).unwrap().is_empty());

        // Enabled tracking outside registered workspace exits 0
        let ctx = test_ctx(dir.path(), true);
        let code2 = cmd_checkpoint(
            &ctx,
            CheckpointArgs {
                terminal: Some("t1".into()),
                event: "start".into(),
                turn: 1,
                state: None,
                agent: Some("claude".into()),
                cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
            },
        )
        .unwrap();
        assert_eq!(code2, EXIT_OK);
        assert!(ctx.store.list_turns(None, None, 10).unwrap().is_empty());

        let code3 = cmd_record_edit(
            &ctx,
            RecordEditArgs {
                phase: "pre".into(),
                path: ws_root.join("Source/Foo.cpp"),
                terminal: Some("t1".into()),
                agent: Some("claude".into()),
                tool: Some("Edit".into()),
            },
        )
        .unwrap();
        assert_eq!(code3, EXIT_OK);

        // Register workspace and run full start -> record-edit pre -> write -> record-edit post -> end -> recent
        ctx.store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-1".into(),
                name: "worker-1".into(),
                root_path: ws_root.to_string_lossy().to_string(),
                p4client: "client_1".into(),
                p4port: "localhost:1666".into(),
                p4user: "alex".into(),
                stream_or_depot: "//depot/Game".into(),
                role: "worker".into(),
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        let target = ws_root.join("Source/NewHelper.cpp");
        fs::create_dir_all(target.parent().unwrap()).unwrap();

        assert_eq!(
            cmd_checkpoint(
                &ctx,
                CheckpointArgs {
                    terminal: Some("t1".into()),
                    event: "start".into(),
                    turn: 1,
                    state: None,
                    agent: Some("claude".into()),
                    cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
                }
            )
            .unwrap(),
            EXIT_OK
        );
        assert_eq!(
            cmd_record_edit(
                &ctx,
                RecordEditArgs {
                    phase: "pre".into(),
                    path: target.clone(),
                    terminal: Some("t1".into()),
                    agent: Some("claude".into()),
                    tool: Some("Write".into()),
                }
            )
            .unwrap(),
            EXIT_OK
        );
        fs::write(&target, "int helper() { return 42; }\n").unwrap();
        assert_eq!(
            cmd_record_edit(
                &ctx,
                RecordEditArgs {
                    phase: "post".into(),
                    path: target.clone(),
                    terminal: Some("t1".into()),
                    agent: Some("claude".into()),
                    tool: Some("Write".into()),
                }
            )
            .unwrap(),
            EXIT_OK
        );
        // Ignored file still exits 0
        assert_eq!(
            cmd_record_edit(
                &ctx,
                RecordEditArgs {
                    phase: "post".into(),
                    path: ws_root.join("Intermediate/Temp.obj"),
                    terminal: Some("t1".into()),
                    agent: Some("claude".into()),
                    tool: Some("Write".into()),
                }
            )
            .unwrap(),
            EXIT_OK
        );
        assert_eq!(
            cmd_checkpoint(
                &ctx,
                CheckpointArgs {
                    terminal: Some("t1".into()),
                    event: "end".into(),
                    turn: 1,
                    state: Some("done".into()),
                    agent: Some("claude".into()),
                    cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
                }
            )
            .unwrap(),
            EXIT_OK
        );

        let turns = ctx.store.list_turns(Some("t1"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, "done");

        assert_eq!(
            cmd_recent(
                &ctx,
                RecentArgs {
                    terminal: Some("t1".into()),
                    window: "last-turn".into(),
                    turn_id: None,
                    from_turn: None,
                    to_turn: None,
                    cl: None,
                    include_diffs: false,
                    diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                }
            )
            .unwrap(),
            EXIT_OK
        );
    }

    #[test]
    fn test_cmd_recent_with_cl_filter_json_and_text() {
        use crate::p4::models::OpenedFile;

        let dir = tempfile::tempdir().unwrap();
        let ws_root = dir.path().join("ws");
        fs::create_dir_all(ws_root.join("Source")).unwrap();
        fs::create_dir_all(ws_root.join("Notes")).unwrap();

        let mut ctx = test_ctx(dir.path(), true);
        let ws = WorkspaceRecord {
            id: "ws-cl".into(),
            name: "worker-cl".into(),
            root_path: ws_root.to_string_lossy().to_string(),
            p4client: "client_cl".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        };
        ctx.store.upsert_workspace(&ws).unwrap();

        let f100 = ws_root.join("Source/Combat.cpp");
        let funopen = ws_root.join("Notes/Local.md");
        fs::write(&f100, "int hp = 1;\n").unwrap();
        fs::write(&funopen, "note v1\n").unwrap();

        ctx.store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[OpenedFile {
                    depot_file: "//depot/Game/Source/Combat.cpp".into(),
                    client_file: Some(format!("//{}/Source/Combat.cpp", ws.p4client)),
                    local_path: Some(f100.to_string_lossy().to_string()),
                    rev: Some(1),
                    action: "edit".into(),
                    change: "100".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: ws.p4client.clone(),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: Vec::new(),
                }],
            )
            .unwrap();

        assert_eq!(
            cmd_checkpoint(
                &ctx,
                CheckpointArgs {
                    terminal: Some("t-cl".into()),
                    event: "start".into(),
                    turn: 1,
                    state: None,
                    agent: Some("claude".into()),
                    cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
                }
            )
            .unwrap(),
            EXIT_OK
        );

        // Edit both CL 100 opened file and unopened file in the same turn
        fs::write(&f100, "int hp = 2;\nint bonus = 5;\n").unwrap();
        assert_eq!(
            cmd_record_edit(
                &ctx,
                RecordEditArgs {
                    phase: "pre".into(),
                    path: funopen.clone(),
                    terminal: Some("t-cl".into()),
                    agent: Some("claude".into()),
                    tool: Some("Edit".into()),
                }
            )
            .unwrap(),
            EXIT_OK
        );
        fs::write(&funopen, "note v1\nnote v2\n").unwrap();
        assert_eq!(
            cmd_record_edit(
                &ctx,
                RecordEditArgs {
                    phase: "post".into(),
                    path: funopen.clone(),
                    terminal: Some("t-cl".into()),
                    agent: Some("claude".into()),
                    tool: Some("Edit".into()),
                }
            )
            .unwrap(),
            EXIT_OK
        );
        assert_eq!(
            cmd_checkpoint(
                &ctx,
                CheckpointArgs {
                    terminal: Some("t-cl".into()),
                    event: "end".into(),
                    turn: 1,
                    state: Some("done".into()),
                    agent: Some("claude".into()),
                    cwd: Some(ws_root.clone()),
                label: None,
                all_workspaces: false,
                }
            )
            .unwrap(),
            EXIT_OK
        );

        // Verify underlying filtered reports contain exact expected files
        let rep_100 = build_recent_report_with_options(
            &ctx.store,
            ctx.runner(),
            Some(&ws),
            Some("t-cl"),
            "last-turn",
            None,
            ctx.config.settings.recent_retention_hours,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                cl_filter: Some("100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_100.cl_filter.as_deref(), Some("100"));
        assert_eq!(rep_100.files.len(), 1);
        assert_eq!(rep_100.files[0].rel_path, "Source/Combat.cpp");

        let rep_unopened = build_recent_report_with_options(
            &ctx.store,
            ctx.runner(),
            Some(&ws),
            Some("t-cl"),
            "last-turn",
            None,
            ctx.config.settings.recent_retention_hours,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                cl_filter: Some("unopened".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_unopened.cl_filter.as_deref(), Some("unopened"));
        assert_eq!(rep_unopened.files.len(), 1);
        assert_eq!(rep_unopened.files[0].rel_path, "Notes/Local.md");

        // Verify exact formatted text & JSON outputs emitted by cmd_recent
        let text_100 = format_recent_report_output(&rep_100, false).unwrap();
        assert!(text_100.contains("· CL#100"), "text_100={text_100}");
        assert!(text_100.contains("Source/Combat.cpp (CL#100,"), "text_100={text_100}");
        assert!(!text_100.contains("Notes/Local.md"), "text_100={text_100}");

        let json_100 = format_recent_report_output(&rep_100, true).unwrap();
        let parsed_100: serde_json::Value = serde_json::from_str(&json_100).unwrap();
        assert_eq!(parsed_100["cl_filter"], "100");
        assert_eq!(parsed_100["files"].as_array().unwrap().len(), 1);
        assert_eq!(parsed_100["files"][0]["rel_path"], "Source/Combat.cpp");

        let text_unopened = format_recent_report_output(&rep_unopened, false).unwrap();
        assert!(text_unopened.contains("· cl=unopened"), "text_unopened={text_unopened}");
        assert!(text_unopened.contains("Notes/Local.md (unopened,"), "text_unopened={text_unopened}");
        assert!(!text_unopened.contains("Source/Combat.cpp"), "text_unopened={text_unopened}");

        let json_unopened = format_recent_report_output(&rep_unopened, true).unwrap();
        let parsed_unopened: serde_json::Value = serde_json::from_str(&json_unopened).unwrap();
        assert_eq!(parsed_unopened["cl_filter"], "unopened");
        assert_eq!(parsed_unopened["files"][0]["rel_path"], "Notes/Local.md");

        // Verify default CL text formatting prints "(default," rather than "(CL#default,"
        let mut rep_default = rep_100.clone();
        rep_default.cl_filter = Some("default".into());
        rep_default.files[0].cl = "default".into();
        let text_default = format_recent_report_output(&rep_default, false).unwrap();
        assert!(text_default.contains("· cl=default"), "text_default={text_default}");
        assert!(text_default.contains("Source/Combat.cpp (default,"), "text_default={text_default}");
        assert!(!text_default.contains("CL#default"), "text_default={text_default}");

        // Verify range text header output from format_recent_report_output
        let mut rep_range = rep_100.clone();
        let t_one = rep_100.turn.clone().unwrap();
        let mut t_two = t_one.clone();
        t_two.id += 1;
        t_two.logical_turn = 2;
        rep_range.effective_window = "turn-range".into();
        rep_range.turn_range = Some(crate::recent::RecentTurnRange {
            from_turn: t_one,
            to_turn: t_two,
            turn_count: 2,
            is_to_latest: true,
        });
        let text_range = format_recent_report_output(&rep_range, false).unwrap();
        assert!(
            text_range.contains("Recent changes · Turns #1–#2 (2 turns,"),
            "text_range={text_range}"
        );

        // Add a second turn so cmd_recent exercises end-to-end --from-turn / --to-turn (bounded + open-ended)
        let t1_id = rep_100.turn.as_ref().unwrap().id;
        let t2_start_ms = rep_100.turn.as_ref().unwrap().started_at_ms + 5_000;
        let (t2_rec, _) = ctx
            .store
            .begin_or_continue_turn("t-cl", "claude", Some(&ws.id), 2, t2_start_ms, 0)
            .unwrap();
        fs::write(&f100, "int hp = 1;\nint hp2 = 2;\nint hp3 = 3;\n").unwrap();
        ctx.store
            .finish_turn("t-cl", "claude", Some(&ws.id), 2, "done", t2_start_ms + 1_000)
            .unwrap();

        // Exercise cmd_recent with cl: Some("100") and cl: Some("unopened"), plus end-to-end range flags in JSON and text modes
        ctx.workspace_override = Some(ws.name.clone());
        for json_mode in [true, false] {
            ctx.json = json_mode;
            for cl in ["100", "unopened"] {
                assert_eq!(
                    cmd_recent(
                        &ctx,
                        RecentArgs {
                            terminal: Some("t-cl".into()),
                            window: "last-turn".into(),
                            turn_id: None,
                            from_turn: None,
                            to_turn: None,
                            cl: Some(cl.into()),
                            include_diffs: false,
                            diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                        }
                    )
                    .unwrap(),
                    EXIT_OK
                );
            }
            for to_turn in [Some(t2_rec.id), None] {
                assert_eq!(
                    cmd_recent(
                        &ctx,
                        RecentArgs {
                            terminal: Some("t-cl".into()),
                            window: "last-turn".into(),
                            turn_id: None,
                            from_turn: Some(t1_id),
                            to_turn,
                            cl: None,
                            include_diffs: false,
                            diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                        }
                    )
                    .unwrap(),
                    EXIT_OK
                );
            }
        }

        // End-to-end CLI tracking marker: checkpoint --event mark -> edit -> recent --window marker -> clear-mark
        for json_mode in [true, false] {
            ctx.json = json_mode;
            assert_eq!(
                cmd_checkpoint(
                    &ctx,
                    CheckpointArgs {
                        terminal: Some("t-cl".into()),
                        event: "mark".into(),
                        turn: 0,
                        state: None,
                        agent: Some("claude".into()),
                        cwd: Some(ws_root.clone()),
                        label: Some("feature-check".into()),
                        all_workspaces: false,
                    }
                )
                .unwrap(),
                EXIT_OK
            );
            assert!(ctx.store.get_tracking_marker(&ws.id).unwrap().is_some());
            assert_eq!(
                cmd_recent(
                    &ctx,
                    RecentArgs {
                        terminal: None,
                        window: "marker".into(),
                        turn_id: None,
                        from_turn: None,
                        to_turn: None,
                        cl: None,
                        include_diffs: true,
                        diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
                    }
                )
                .unwrap(),
                EXIT_OK
            );
            assert_eq!(
                cmd_checkpoint(
                    &ctx,
                    CheckpointArgs {
                        terminal: None,
                        event: "clear-mark".into(),
                        turn: 0,
                        state: None,
                        agent: None,
                        cwd: Some(ws_root.clone()),
                        label: None,
                        all_workspaces: true,
                    }
                )
                .unwrap(),
                EXIT_OK
            );
            assert!(ctx.store.get_tracking_marker(&ws.id).unwrap().is_none());
        }
    }
}
