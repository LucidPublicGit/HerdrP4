use crate::cli::{AppContext, EXIT_OK};
use crate::p4::P4Client;
use crate::ui::launch_external_diff;
use anyhow::{anyhow, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Pending or shelved changelist number to describe (`p4 describe -du`)
    #[arg(long, short = 'c')]
    pub cl: Option<i64>,

    /// Show diff of shelved files (`p4 describe -S -du`)
    #[arg(long)]
    pub shelved: bool,

    /// Optional specific file paths to diff (`p4 diff -du`)
    pub paths: Vec<String>,

    /// Launch external diff tool: p4v | p4merge | vscode | cli
    #[arg(long)]
    pub tool: Option<String>,
}

#[derive(Args, Debug)]
pub struct ShelveHandoffArgs {
    /// Worker changelist number to shelve (defaults to this workspace's active claimed CL)
    #[arg(long, short = 'c')]
    pub cl: Option<i64>,

    /// Designated reviewer workspace ID/name/client (defaults to first registered workspace with role="reviewer")
    #[arg(long)]
    pub reviewer: Option<String>,

    /// Replace already-shelved files (`p4 shelve -r`)
    #[arg(long, default_value_t = true)]
    pub replace: bool,

    /// Execute the unshelve immediately into the reviewer workspace (without touching worker edits)
    #[arg(long)]
    pub execute: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShelveHandoffReport {
    pub worker_workspace: String,
    pub worker_client: String,
    pub worker_cl: i64,
    pub worker_edits_preserved: bool,
    pub reviewer_workspace: Option<String>,
    pub reviewer_client: Option<String>,
    pub reviewer_root: Option<String>,
    pub shelved_files: usize,
    pub unshelve_commands: Vec<String>,
    pub executed_unshelve: bool,
    pub review_cl: Option<i64>,
}

pub fn cmd_diff(ctx: &AppContext, args: DiffArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let tool = args
        .tool
        .as_deref()
        .unwrap_or(&ctx.config.settings.diff_tool);

    if tool != "cli" && tool != "auto" {
        let msg = launch_external_diff(
            tool,
            &ws.p4port,
            &ws.p4user,
            &ws.p4client,
            args.cl,
            args.paths.first().map(|s| s.as_str()),
        )?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "launched": tool, "message": msg }))?);
        } else {
            println!("{msg}");
        }
        return Ok(EXIT_OK);
    }

    let p4 = P4Client::new(ctx.runner(), ctx.scope_for(&ws));
    let diff_text = if let Some(cl) = args.cl {
        if args.shelved {
            p4.describe_diff(cl, true)?
        } else {
            // For a pending (unshelved) CL, `p4 describe -du` lists header; combine with `p4 diff -du` on CL files
            let header = p4.describe_diff(cl, false).unwrap_or_default();
            let opened = p4.opened_client(&ws.p4client).unwrap_or_default();
            let cl_str = cl.to_string();
            let files: Vec<String> = opened
                .into_iter()
                .filter(|f| f.change == cl_str)
                .map(|f| f.depot_file)
                .collect();
            if files.is_empty() {
                header
            } else {
                let body = p4.diff_files(&files).unwrap_or_default();
                format!("{header}\n{body}")
            }
        }
    } else if !args.paths.is_empty() {
        p4.diff_files(&args.paths)?
    } else {
        p4.diff_files(&[format!("//{}/...", ws.p4client)])?
    };

    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "client": ws.p4client,
                "cl": args.cl,
                "shelved": args.shelved,
                "diff": diff_text,
            }))?
        );
    } else if diff_text.trim().is_empty() {
        println!("No unified diff output for client `{}`.", ws.p4client);
    } else {
        print!("{diff_text}");
    }

    Ok(EXIT_OK)
}

pub fn cmd_shelve_handoff(ctx: &AppContext, args: ShelveHandoffArgs) -> Result<i32> {
    let worker_ws = ctx.resolve_workspace()?;

    // Resolve CL: explicit flag -> session active CL -> most recent pending CL for workspace
    let worker_cl = if let Some(cl) = args.cl {
        cl
    } else {
        let sessions = ctx.store.list_sessions()?;
        let from_sess = sessions
            .iter()
            .find(|s| s.workspace_id == worker_ws.id)
            .and_then(|s| s.active_cl);
        if let Some(cl) = from_sess {
            cl
        } else {
            let cls = ctx.store.list_changelists(Some(&worker_ws.id))?;
            cls.first()
                .map(|c| c.cl_number)
                .ok_or_else(|| anyhow!("no active CL found for workspace `{}`; pass `--cl <num>` or run `px claim-cl`", worker_ws.name))?
        }
    };

    let worker_p4 = P4Client::new(ctx.runner(), ctx.scope_for(&worker_ws));
    // Shelve worker CL (non-destructive: worker keeps all active edits intact!)
    let _shelve_out = worker_p4.shelve_cl(worker_cl, args.replace)?;
    let shelved_files = worker_p4
        .describe_shelved(&[worker_cl])
        .map(|v| v.len())
        .unwrap_or(0);

    // Update SQLite changelist record as shelved
    let existing_cl = ctx
        .store
        .list_changelists(Some(&worker_ws.id))?
        .into_iter()
        .find(|c| c.cl_number == worker_cl);
    let desc = existing_cl
        .as_ref()
        .map(|c| c.description.clone())
        .unwrap_or_else(|| format!("Shelved handoff from {}", worker_ws.name));
    ctx.store.upsert_changelist(&crate::store::ChangelistRecord {
        cl_number: worker_cl,
        workspace_id: worker_ws.id.clone(),
        session_id: existing_cl.as_ref().and_then(|c| c.session_id.clone()),
        task_key: existing_cl.as_ref().and_then(|c| c.task_key.clone()),
        status: "pending".to_string(),
        description: desc,
        shelved: true,
        shelved_count: shelved_files as i64,
        opened_count: existing_cl.as_ref().map(|c| c.opened_count).unwrap_or(0),
        updated_at: Utc::now().to_rfc3339(),
    })?;

    // Find reviewer workspace
    let reviewer_ws = if let Some(ref key) = args.reviewer {
        ctx.store.get_workspace_by_id_or_name(key)?
    } else {
        ctx.store
            .list_workspaces()?
            .into_iter()
            .find(|w| w.role.eq_ignore_ascii_case("reviewer") && w.id != worker_ws.id)
    };

    let mut unshelve_commands = Vec::new();
    let mut executed_unshelve = false;
    let mut review_cl = None;

    if let Some(ref rev) = reviewer_ws {
        unshelve_commands.push(format!("cd \"{}\"", rev.root_path));
        unshelve_commands.push(format!(
            "px claim-cl --workspace {} --task review-cl-{} --description \"Review handoff of CL #{}\"",
            rev.id, worker_cl, worker_cl
        ));
        unshelve_commands.push(format!(
            "p4 -p {} -u {} -c {} unshelve -s {} -c <REVIEW_CL>",
            rev.p4port, rev.p4user, rev.p4client, worker_cl
        ));
        unshelve_commands.push(format!(
            "px diff --workspace {} --cl {} --shelved",
            rev.id, worker_cl
        ));

        if args.execute {
            let claimed = crate::cli::changelist::claim_cl_core(
                &ctx.store,
                ctx.runner(),
                rev,
                &format!("review-cl-{worker_cl}"),
                Some(&format!("Review handoff of CL #{worker_cl} from {}", worker_ws.name)),
                None,
                Some("reviewer"),
                false,
            )?;
            let rev_p4 = P4Client::new(ctx.runner(), ctx.scope_for(rev));
            rev_p4.unshelve_cl(worker_cl, Some(claimed.cl_number))?;
            executed_unshelve = true;
            review_cl = Some(claimed.cl_number);
        }
    } else {
        unshelve_commands.push(format!(
            "p4 -p {} -u {} -c <REVIEW_CLIENT> unshelve -s {}",
            worker_ws.p4port, worker_ws.p4user, worker_cl
        ));
    }

    let _ = ctx.store.append_audit(
        Some(&worker_ws.id),
        None,
        "px",
        &format!("px shelve-handoff --cl {worker_cl}"),
        "write",
        "allow",
        &format!(
            "shelved_files={shelved_files}, executed_unshelve={executed_unshelve}"
        ),
    );

    let report = ShelveHandoffReport {
        worker_workspace: worker_ws.name.clone(),
        worker_client: worker_ws.p4client.clone(),
        worker_cl,
        worker_edits_preserved: true,
        reviewer_workspace: reviewer_ws.as_ref().map(|r| r.name.clone()),
        reviewer_client: reviewer_ws.as_ref().map(|r| r.p4client.clone()),
        reviewer_root: reviewer_ws.as_ref().map(|r| r.root_path.clone()),
        shelved_files,
        unshelve_commands,
        executed_unshelve,
        review_cl,
    };

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Shelved worker CL #{} ({} file(s)) on client `{}` (active worker edits preserved).",
            report.worker_cl, report.shelved_files, report.worker_client
        );
        if report.executed_unshelve {
            println!(
                "  Unshelved into reviewer workspace `{}` (client={}, review CL #{})",
                report.reviewer_workspace.as_deref().unwrap_or("?"),
                report.reviewer_client.as_deref().unwrap_or("?"),
                report.review_cl.unwrap_or(0)
            );
        } else {
            println!("  Reviewer handoff commands:");
            for cmd in &report.unshelve_commands {
                println!("    {cmd}");
            }
        }
    }

    Ok(EXIT_OK)
}
