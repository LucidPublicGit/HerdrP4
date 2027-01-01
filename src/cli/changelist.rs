use crate::cli::{AppContext, EXIT_OK};
use crate::config::HerdrContext;
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{
    effective_cl_kind, ChangelistRecord, OverlapEvent, SessionRecord, Store, WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Args, Debug)]
pub struct ClaimClArgs {
    /// Task key for idempotent CL claiming (e.g. "feat-dash-ability" or ticket ID)
    #[arg(long, short = 't')]
    pub task: String,

    /// Pending changelist description (defaults to `[px:<task>] <agent> workspace task`)
    #[arg(long, short = 'd')]
    pub description: Option<String>,

    /// Explicit session ID (defaults to HC_TERMINAL_ID or `<workspace>-<task>`)
    #[arg(long)]
    pub session: Option<String>,

    /// Agent name label (e.g. "claude-code", "codex")
    #[arg(long)]
    pub agent: Option<String>,

    /// Optional changelist kind: work | review (defaults to workspace role or convention)
    #[arg(long)]
    pub kind: Option<String>,

    /// Move any files currently in `default` CL into the claimed numbered CL
    #[arg(long)]
    pub reopen_default: bool,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Show status across ALL registered workspaces
    #[arg(long)]
    pub all: bool,

    /// Skip live Helix Core refresh and read from local SQLite cache only
    #[arg(long)]
    pub cached: bool,
}

#[derive(Args, Debug)]
pub struct RevertUnchangedArgs {
    /// Scope revert to a specific pending changelist number
    #[arg(long, short = 'c')]
    pub cl: Option<i64>,

    /// Actually execute `p4 revert -a` (defaults to safe dry-run `-n`)
    #[arg(long)]
    pub apply: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimClResult {
    pub cl_number: i64,
    pub created: bool,
    pub workspace_id: String,
    pub p4client: String,
    pub session_id: String,
    pub task_key: String,
    #[serde(default)]
    pub kind: String,
    pub description: String,
    pub reopened_from_default: usize,
}

pub fn normalize_cl_kind(kind: Option<&str>) -> Result<String> {
    match kind.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(String::new()),
        Some(s) if s.eq_ignore_ascii_case("work") => Ok("work".to_string()),
        Some(s) if s.eq_ignore_ascii_case("review") => Ok("review".to_string()),
        Some(other) => Err(anyhow!(
            "invalid --kind `{other}`: expected `work` or `review`"
        )),
    }
}

pub fn claim_cl_core(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    task_key: &str,
    description: Option<&str>,
    session_id: Option<&str>,
    agent_name: Option<&str>,
    reopen_default: bool,
) -> Result<ClaimClResult> {
    claim_cl_core_with_kind(
        store,
        runner,
        ws,
        task_key,
        description,
        session_id,
        agent_name,
        reopen_default,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn claim_cl_core_with_kind(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    task_key: &str,
    description: Option<&str>,
    session_id: Option<&str>,
    agent_name: Option<&str>,
    reopen_default: bool,
    kind: Option<&str>,
) -> Result<ClaimClResult> {
    let normalized_kind = normalize_cl_kind(kind)?;
    let herdr = HerdrContext::from_env();
    let effective_session = session_id
        .map(str::to_string)
        .or_else(|| herdr.effective_herdr_ref())
        .unwrap_or_else(|| format!("{}:{}", ws.id, task_key));
    let effective_agent = agent_name
        .map(str::to_string)
        .or(herdr.agent_name.clone())
        .unwrap_or_else(|| "agent".to_string());

    let scope = P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(std::path::PathBuf::from(&ws.root_path)),
    };
    let p4 = P4Client::new(runner, scope);

    // Idempotent check: reuse an existing pending CL for this (workspace, task_key) if still pending on server
    let existing = store.find_claimed_cl(&ws.id, Some(&effective_session), Some(task_key))?;
    let prev_kind = existing
        .as_ref()
        .map(|p| p.kind.clone())
        .unwrap_or_default();
    let (cl_number, created, final_desc) = if let Some(prev) = existing {
        // Verify against pending list if reachable; if mock/offline or still pending, reuse it
        let server_pending = p4.pending_changes(&ws.p4client).ok();
        let still_exists = server_pending
            .as_ref()
            .map(|list| list.is_empty() || list.iter().any(|c| c.change == prev.cl_number))
            .unwrap_or(true);
        if still_exists {
            (prev.cl_number, false, prev.description)
        } else {
            let desc = description
                .map(str::to_string)
                .unwrap_or_else(|| format!("[px:{task_key}] {effective_agent} work in {}", ws.name));
            let new_cl = p4.create_pending_cl(&ws.p4client, &ws.p4user, &desc)?;
            (new_cl, true, desc)
        }
    } else {
        let desc = description
            .map(str::to_string)
            .unwrap_or_else(|| format!("[px:{task_key}] {effective_agent} work in {}", ws.name));
        let new_cl = p4.create_pending_cl(&ws.p4client, &ws.p4user, &desc)?;
        (new_cl, true, desc)
    };

    let now = Utc::now().to_rfc3339();
    store.upsert_session(&SessionRecord {
        session_id: effective_session.clone(),
        herdr_ref: herdr.effective_herdr_ref(),
        workspace_id: ws.id.clone(),
        agent_name: effective_agent.clone(),
        task_key: Some(task_key.to_string()),
        state: "active".to_string(),
        active_cl: Some(cl_number),
        started_at: now.clone(),
        last_seen_at: now.clone(),
    })?;

    store.upsert_changelist(&ChangelistRecord {
        cl_number,
        workspace_id: ws.id.clone(),
        session_id: Some(effective_session.clone()),
        task_key: Some(task_key.to_string()),
        kind: normalized_kind.clone(),
        status: "pending".to_string(),
        description: final_desc.clone(),
        shelved: false,
        shelved_count: 0,
        opened_count: 0,
        updated_at: now,
    })?;

    let persisted_kind = if !normalized_kind.is_empty() {
        normalized_kind.as_str()
    } else if !created {
        prev_kind.as_str()
    } else {
        ""
    };
    let resolved_kind = effective_cl_kind(persisted_kind, &final_desc, Some(task_key), &ws.role);

    let mut reopened = 0usize;
    if reopen_default {
        let out = runner.run_raw(
            &p4.scope,
            &[
                "reopen".into(),
                "-c".into(),
                cl_number.to_string(),
                format!("//{}/...", ws.p4client),
            ],
            None,
            crate::p4::models::CommandTier::Write,
        )?;
        if out.success() {
            reopened = out
                .stdout
                .lines()
                .filter(|l| l.contains("reopened;"))
                .count();
        }
    }

    let _ = store.append_audit(
        Some(&ws.id),
        Some(&effective_session),
        &effective_agent,
        &format!("px claim-cl --task {task_key}"),
        "write",
        "allow",
        &format!("CL #{cl_number} (created={created})"),
    );

    Ok(ClaimClResult {
        cl_number,
        created,
        workspace_id: ws.id.clone(),
        p4client: ws.p4client.clone(),
        session_id: effective_session,
        task_key: task_key.to_string(),
        kind: resolved_kind.to_string(),
        description: final_desc,
        reopened_from_default: reopened,
    })
}

pub fn cmd_claim_cl(ctx: &AppContext, args: ClaimClArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let res = claim_cl_core_with_kind(
        &ctx.store,
        ctx.runner(),
        &ws,
        &args.task,
        args.description.as_deref(),
        args.session.as_deref(),
        args.agent.as_deref(),
        args.reopen_default,
        args.kind.as_deref(),
    )?;

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        let verb = if res.created { "Created" } else { "Reused" };
        println!(
            "{verb} pending CL #{} for client `{}` (task=`{}`, session=`{}`)",
            res.cl_number, res.p4client, res.task_key, res.session_id
        );
        if res.reopened_from_default > 0 {
            println!("  Reopened {} file(s) from default CL into #{}", res.reopened_from_default, res.cl_number);
        }
        println!("  Next: p4 -c {} edit -c {} <file>", res.p4client, res.cl_number);
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusSummary {
    pub workspace_id: String,
    pub name: String,
    pub p4client: String,
    pub role: String,
    pub root_path: String,
    pub active_cl: Option<i64>,
    pub herdr_ref: Option<String>,
    pub pending_cls: usize,
    pub opened_total: usize,
    pub counts_by_action: BTreeMap<String, usize>,
    pub locked_count: usize,
    pub exclusive_count: usize,
    pub shelved_cls: usize,
    pub overlaps: Vec<OverlapEvent>,
    pub pending_approvals: usize,
}

pub fn cmd_status(ctx: &AppContext, args: StatusArgs) -> Result<i32> {
    let workspaces = if args.all {
        ctx.store.list_workspaces()?
    } else {
        vec![ctx.resolve_workspace()?]
    };

    if !args.cached {
        for ws in &workspaces {
            let _ = crate::watcher::poll_workspace(&ctx.store, ctx.runner(), ws);
        }
        let _ = ctx.store.recompute_local_overlaps();
    }

    let sessions = ctx.store.list_sessions()?;
    let all_overlaps = ctx.store.list_active_overlaps()?;
    let pending_approvals = ctx.store.list_approvals(Some("pending"))?.len();

    let mut summaries = Vec::new();
    for ws in workspaces {
        let files = ctx.store.list_cached_opened_files(Some(&ws.p4client))?;
        let cls = ctx.store.list_changelists(Some(&ws.id))?;
        let sess = sessions.iter().find(|s| s.workspace_id == ws.id);

        let mut by_action: BTreeMap<String, usize> = BTreeMap::new();
        let mut locked = 0usize;
        let mut exclusive = 0usize;
        for f in &files {
            *by_action.entry(f.action.clone()).or_insert(0) += 1;
            if f.our_lock || f.other_lock {
                locked += 1;
            }
            if f.exclusive {
                exclusive += 1;
            }
        }

        let ws_overlaps: Vec<OverlapEvent> = all_overlaps
            .iter()
            .filter(|o| o.primary_client == ws.p4client || o.conflicting_client == ws.p4client)
            .cloned()
            .collect();

        summaries.push(WorkspaceStatusSummary {
            workspace_id: ws.id.clone(),
            name: ws.name.clone(),
            p4client: ws.p4client.clone(),
            role: ws.role.clone(),
            root_path: ws.root_path.clone(),
            active_cl: sess.and_then(|s| s.active_cl),
            herdr_ref: sess.and_then(|s| s.herdr_ref.clone()),
            pending_cls: cls.len(),
            opened_total: files.len(),
            counts_by_action: by_action,
            locked_count: locked,
            exclusive_count: exclusive,
            shelved_cls: cls.iter().filter(|c| c.shelved).count(),
            overlaps: ws_overlaps,
            pending_approvals,
        });
    }

    if ctx.json {
        if args.all {
            println!("{}", serde_json::to_string_pretty(&summaries)?);
        } else if let Some(first) = summaries.first() {
            println!("{}", serde_json::to_string_pretty(first)?);
        }
    } else {
        for s in &summaries {
            let cl_str = s
                .active_cl
                .map(|c| format!("CL #{c}"))
                .unwrap_or_else(|| "no claimed CL".to_string());
            let herdr_str = s
                .herdr_ref
                .as_deref()
                .map(|r| format!(" herdr={r}"))
                .unwrap_or_default();
            println!(
                "[{}] client={} role={} active={}{}",
                s.name, s.p4client, s.role, cl_str, herdr_str
            );
            println!(
                "  opened={} (edit={} add={} delete={}) | pending_cls={} | shelved_cls={} | locks={} (+l:{}) | overlaps={} | gates={}",
                s.opened_total,
                s.counts_by_action.get("edit").copied().unwrap_or(0),
                s.counts_by_action.get("add").copied().unwrap_or(0),
                s.counts_by_action.get("delete").copied().unwrap_or(0),
                s.pending_cls,
                s.shelved_cls,
                s.locked_count,
                s.exclusive_count,
                s.overlaps.len(),
                s.pending_approvals
            );
            for ov in &s.overlaps {
                println!(
                    "  ! OVERLAP [{}] {} ({} vs {})",
                    ov.conflict_type, ov.depot_path, ov.primary_client, ov.conflicting_client
                );
            }
        }
    }

    Ok(EXIT_OK)
}

pub fn cmd_revert_unchanged(ctx: &AppContext, args: RevertUnchangedArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let p4 = P4Client::new(ctx.runner(), ctx.scope_for(&ws));
    let dry_run = !args.apply;
    let out = p4.revert_unchanged(args.cl, dry_run)?;

    let lines: Vec<String> = out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    let _ = ctx.store.append_audit(
        Some(&ws.id),
        None,
        "px",
        &format!(
            "p4 revert -a {} {}",
            if dry_run { "-n" } else { "" },
            args.cl.map(|c| format!("-c {c}")).unwrap_or_default()
        ),
        if dry_run { "dry_run" } else { "write" },
        "allow",
        &format!("{} line(s)", lines.len()),
    );

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "client": ws.p4client,
                "cl": args.cl,
                "dry_run": dry_run,
                "exit_code": out.exit_code,
                "lines": lines,
            }))?
        );
    } else {
        let mode = if dry_run { "DRY-RUN (pass --apply to execute)" } else { "APPLIED" };
        println!("px revert-unchanged [{mode}] client={}", ws.p4client);
        if lines.is_empty() {
            println!("  No unchanged opened files to revert.");
        } else {
            for l in &lines {
                println!("  {l}");
            }
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p4::MockP4Runner;

    #[test]
    fn test_normalize_cl_kind_and_claim_persists_kind() {
        assert_eq!(normalize_cl_kind(None).unwrap(), "");
        assert_eq!(normalize_cl_kind(Some("work")).unwrap(), "work");
        assert_eq!(normalize_cl_kind(Some("REVIEW")).unwrap(), "review");
        assert!(normalize_cl_kind(Some("bogus")).is_err());

        let store = Store::open_in_memory().unwrap();
        let ws = WorkspaceRecord {
            id: "ws-peer".into(),
            name: "peer-1".into(),
            root_path: "/tmp/peer-1".into(),
            p4client: "dev_peer_1".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws).unwrap();

        let runner = MockP4Runner::default().with_response("change -i", "Change 310 created.\n");
        let res = claim_cl_core_with_kind(
            &store,
            &runner,
            &ws,
            "inspect-peer",
            Some("Checking teammate patch"),
            None,
            Some("claude"),
            false,
            Some("REVIEW"),
        )
        .unwrap();
        assert_eq!(res.cl_number, 310);
        assert_eq!(res.kind, "review");

        let cls = store.list_changelists(Some("ws-peer")).unwrap();
        assert_eq!(cls.len(), 1);
        assert_eq!(cls[0].kind, "review");
    }
}
