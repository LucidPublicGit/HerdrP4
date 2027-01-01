use crate::cli::{AppContext, EXIT_OK};
use crate::config::{is_windows_path, HerdrContext};
use crate::recent::{
    build_recent_report_with_options, normalize_rel_path, now_ms, record_hook_edit,
    record_turn_end_with_budget, record_turn_start_with_budget, snapshot_workspace_files,
    RecentReportOptions, DEFAULT_INLINE_DIFF_LIMIT, MAX_TURNS_PER_WORKSPACE,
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

    /// Turn lifecycle event: start, end, or tick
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

    /// Window mode: last-turn (default), live, 5m, 15m, 1h, all
    #[arg(long, default_value = "last-turn")]
    pub window: String,

    /// Inspect a specific logical turn ID
    #[arg(long)]
    pub turn_id: Option<i64>,

    /// Filter turns and files to a specific Perforce changelist number (or "default")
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

    let event = args.event.trim().to_ascii_lowercase();
    let now = now_ms();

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
            "unsupported --event `{other}`; expected one of: start, end, tick"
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
        },
    )?;

    if ctx.json {
        println!("{}", serde_json::to_string(&report)?);
        return Ok(EXIT_OK);
    }

    if let Some(ref turn) = report.turn {
        let live_tag = if turn.is_live { " LIVE" } else { "" };
        println!(
            "Recent changes · Turn #{} (id={}, {}, terminal={}, agent={}){}",
            turn.logical_turn, turn.id, turn.status, turn.terminal_id, turn.agent_name, live_tag
        );
    } else {
        println!(
            "Recent changes · window={}{}",
            report.effective_window,
            report
                .terminal_id
                .as_deref()
                .map(|t| format!(" terminal={t}"))
                .unwrap_or_default()
        );
    }

    if let Some(ref note) = report.fallback_note {
        println!("  note: {note}");
    }

    if report.files.is_empty() {
        println!("  (no changed files in this window)");
        return Ok(EXIT_OK);
    }

    for f in &report.files {
        let cl_tag = if !f.is_opened {
            "unopened".to_string()
        } else if f.cl.is_empty() {
            "default".to_string()
        } else {
            format!("CL#{}", f.cl)
        };
        let stat_tag = if f.is_binary {
            format!("[{}]", f.file_type)
        } else {
            format!("+{}/-{}", f.added, f.deleted)
        };
        println!(
            "  [{ws}] {action:7} {rel} ({cl}, {stat}, basis={basis})",
            ws = f.workspace_name,
            action = f.action,
            rel = f.rel_path,
            cl = cl_tag,
            stat = stat_tag,
            basis = f.baseline_source,
        );
    }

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
