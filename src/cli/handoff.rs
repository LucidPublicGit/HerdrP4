use crate::cli::{AppContext, EXIT_OK};
use crate::p4::P4Client;
use crate::store::WorkspaceRecord;
use crate::ui::{
    expand_review_template, expand_review_url, format_argv_preview, launch_external_diff,
    launch_review_command, ReviewTemplateContext,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::fs;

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

    /// Launch external diff/review tool: p4v | p4merge | vscode | review | cli
    #[arg(long)]
    pub tool: Option<String>,
}

#[derive(Args, Debug)]
pub struct ReviewArgs {
    /// Pending, shelved, or submitted changelist number (defaults to workspace active CL, or `default`)
    #[arg(long, short = 'c')]
    pub cl: Option<i64>,

    /// Prefer shelved diff when materializing `{diff_file}` or setting `{shelved}`
    #[arg(long)]
    pub shelved: bool,

    /// Override configured `settings.review_command` / `PX_REVIEW_CMD` for this invocation
    #[arg(long)]
    pub cmd: Option<String>,

    /// Print the expanded external review command without executing it
    #[arg(long)]
    pub dry_run: bool,

    /// Spawn the external review command detached in the background
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReport {
    pub workspace_id: String,
    pub workspace_name: String,
    pub p4client: String,
    pub cl: String,
    pub shelved: bool,
    pub argv: Vec<String>,
    pub command_preview: String,
    pub review_url: Option<String>,
    pub diff_file: Option<String>,
    pub dry_run: bool,
    pub detached: bool,
    pub output: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
    pub executed_unshelve: bool,
    pub review_cl: Option<i64>,
}

fn collect_diff_text(
    ctx: &AppContext,
    ws: &WorkspaceRecord,
    cl: Option<i64>,
    shelved: bool,
    paths: &[String],
) -> Result<String> {
    let p4 = P4Client::new(ctx.runner(), ctx.scope_for(ws));
    if let Some(cl_num) = cl {
        if shelved {
            p4.describe_diff(cl_num, true)
        } else {
            // For a pending (unshelved) CL, `p4 describe -du` lists header; combine with `p4 diff -du` on CL files
            let header = p4.describe_diff(cl_num, false).unwrap_or_default();
            let opened = p4.opened_client(&ws.p4client).unwrap_or_default();
            let cl_str = cl_num.to_string();
            let files: Vec<String> = opened
                .into_iter()
                .filter(|f| f.change == cl_str)
                .map(|f| f.depot_file)
                .collect();
            if files.is_empty() {
                Ok(header)
            } else {
                let body = p4.diff_files(&files).unwrap_or_default();
                Ok(format!("{header}\n{body}"))
            }
        }
    } else if !paths.is_empty() {
        p4.diff_files(paths)
    } else {
        p4.diff_files(&[format!("//{}/...", ws.p4client)])
    }
}

fn resolve_target_cl(
    ctx: &AppContext,
    ws: &WorkspaceRecord,
    explicit_cl: Option<i64>,
) -> Result<Option<i64>> {
    if explicit_cl.is_some() {
        return Ok(explicit_cl);
    }
    let sessions = ctx.store.list_sessions()?;
    if let Some(cl) = sessions
        .iter()
        .find(|s| s.workspace_id == ws.id)
        .and_then(|s| s.active_cl)
    {
        return Ok(Some(cl));
    }
    let cls = ctx.store.list_changelists(Some(&ws.id))?;
    Ok(cls.first().map(|c| c.cl_number))
}

pub fn cmd_diff(ctx: &AppContext, args: DiffArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let tool = args
        .tool
        .as_deref()
        .unwrap_or(&ctx.config.settings.diff_tool);

    if tool.eq_ignore_ascii_case("review") {
        return cmd_review(
            ctx,
            ReviewArgs {
                cl: args.cl,
                shelved: args.shelved,
                cmd: None,
                dry_run: false,
                detach: false,
            },
        );
    }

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
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "launched": tool, "message": msg }))?
            );
        } else {
            println!("{msg}");
        }
        return Ok(EXIT_OK);
    }

    let diff_text = collect_diff_text(ctx, &ws, args.cl, args.shelved, &args.paths)?;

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

pub fn cmd_review(ctx: &AppContext, args: ReviewArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let template = args
        .cmd
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .or_else(|| ctx.config.settings.effective_review_command())
        .ok_or_else(|| {
            anyhow!(
                "no external review command configured; set `settings.review_command` in workspaces.toml, `PX_REVIEW_CMD`, or pass `--cmd <template>`"
            )
        })?;

    let target_cl = resolve_target_cl(ctx, &ws, args.cl)?;
    let cl_label = target_cl
        .map(|n| n.to_string())
        .unwrap_or_else(|| "default".to_string());

    let shelved = if args.shelved {
        true
    } else if let Some(cl_num) = target_cl {
        ctx.store
            .list_changelists(Some(&ws.id))?
            .into_iter()
            .find(|c| c.cl_number == cl_num)
            .map(|c| c.shelved)
            .unwrap_or(false)
    } else {
        false
    };

    // Only materialize a unified diff file if the configured template asks for `{diff_file}`.
    let diff_file = if template.contains("{diff_file}") {
        let out_path = std::env::temp_dir().join(format!(
            "px-review-{}-{}.diff",
            ws.id, cl_label
        ));
        if !args.dry_run {
            let diff_text = collect_diff_text(ctx, &ws, target_cl, shelved, &[])?;
            fs::write(&out_path, diff_text)?;
        }
        Some(out_path.to_string_lossy().to_string())
    } else {
        None
    };

    let tmpl_ctx = ReviewTemplateContext {
        cl: cl_label.clone(),
        client: ws.p4client.clone(),
        port: ws.p4port.clone(),
        user: ws.p4user.clone(),
        root: ws.root_path.clone(),
        workspace: ws.id.clone(),
        shelved,
        diff_file: diff_file.clone(),
    };

    let argv = expand_review_template(&template, &tmpl_ctx)?;
    let command_preview = format_argv_preview(&argv);
    let review_url = ctx
        .config
        .settings
        .effective_review_url_template()
        .and_then(|u| expand_review_url(&u, &tmpl_ctx));

    let output = if args.dry_run {
        None
    } else {
        Some(launch_review_command(&argv, Some(&ws.root_path), args.detach)?)
    };

    let report = ReviewReport {
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        p4client: ws.p4client.clone(),
        cl: cl_label,
        shelved,
        argv,
        command_preview,
        review_url,
        diff_file,
        dry_run: args.dry_run,
        detached: args.detach,
        output,
    };

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if args.dry_run {
        println!("Review command (dry-run): {}", report.command_preview);
        if let Some(ref url) = report.review_url {
            println!("Review URL: {url}");
        }
    } else {
        if let Some(ref out) = report.output {
            println!("{out}");
        }
        if let Some(ref url) = report.review_url {
            println!("Review URL: {url}");
        }
    }

    Ok(EXIT_OK)
}

pub fn cmd_shelve_handoff(ctx: &AppContext, args: ShelveHandoffArgs) -> Result<i32> {
    let worker_ws = ctx.resolve_workspace()?;

    // Resolve CL: explicit flag -> session active CL -> most recent pending CL for workspace
    let worker_cl = resolve_target_cl(ctx, &worker_ws, args.cl)?.ok_or_else(|| {
        anyhow!(
            "no active CL found for workspace `{}`; pass `--cl <num>` or run `px claim-cl`",
            worker_ws.name
        )
    })?;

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
        kind: existing_cl
            .as_ref()
            .map(|c| c.kind.clone())
            .unwrap_or_default(),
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
            "px claim-cl --workspace {} --task review-cl-{} --kind review --description \"Review handoff of CL #{}\"",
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
            let claimed = crate::cli::changelist::claim_cl_core_with_kind(
                &ctx.store,
                ctx.runner(),
                rev,
                &format!("review-cl-{worker_cl}"),
                Some(&format!("Review handoff of CL #{worker_cl} from {}", worker_ws.name)),
                None,
                Some("reviewer"),
                false,
                Some("review"),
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

    let review_ctx = ReviewTemplateContext {
        cl: worker_cl.to_string(),
        client: worker_ws.p4client.clone(),
        port: worker_ws.p4port.clone(),
        user: worker_ws.p4user.clone(),
        root: worker_ws.root_path.clone(),
        workspace: worker_ws.id.clone(),
        shelved: true,
        diff_file: None,
    };
    let review_command = ctx
        .config
        .settings
        .effective_review_command()
        .and_then(|tmpl| expand_review_template(&tmpl, &review_ctx).ok())
        .map(|argv| format_argv_preview(&argv));
    let review_url = ctx
        .config
        .settings
        .effective_review_url_template()
        .and_then(|tmpl| expand_review_url(&tmpl, &review_ctx));

    if review_command.is_some() {
        unshelve_commands.push(format!(
            "px review --workspace {} --cl {} --shelved",
            worker_ws.id, worker_cl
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
        review_command,
        review_url,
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
        if let Some(ref url) = report.review_url {
            println!("  External review URL: {url}");
        }
    }

    Ok(EXIT_OK)
}
