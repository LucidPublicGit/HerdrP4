use crate::cli::{
    AppContext, EXIT_APPROVAL_REQUIRED, EXIT_ENV_OR_POLICY_DRIFT, EXIT_OK,
};
use crate::config::{HerdrContext, PolicyConfig};
use crate::p4::{classify_p4_command, P4Runner};
use crate::p4::models::CommandTier;
use crate::store::Store;
use anyhow::Result;
use clap::Args;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Args, Debug)]
pub struct GuardArgs {
    /// Raw `p4` arguments to inspect (and optionally execute if --exec is passed)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
    pub p4_args: Vec<String>,

    /// Execute the real `p4` binary if policy allows (used by PATH shims)
    #[arg(long)]
    pub exec: bool,

    /// Actor / agent label for audit log
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Args, Debug)]
pub struct ApprovalsArgs {
    /// Filter by status: pending | approved | denied | consumed
    #[arg(long)]
    pub status: Option<String>,
}

#[derive(Args, Debug)]
pub struct DecideArgs {
    /// Approval request ID (8-char hex)
    pub id: String,

    /// Optional human decision note
    #[arg(long)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardDecision {
    pub allowed: bool,
    pub decision: String, // allow | warn | block | pending_approval
    pub subcommand: String,
    pub tier: CommandTier,
    pub reason: String,
    pub approval_id: Option<String>,
    pub exit_code: i32,
}

pub fn evaluate_guard(
    store: &Store,
    policy: &PolicyConfig,
    workspace_id: Option<&str>,
    p4_args: &[String],
    actor: &str,
) -> Result<GuardDecision> {
    let herdr = HerdrContext::from_env();
    let session_id = herdr.effective_herdr_ref();
    let (subcmd, tier) = classify_p4_command(p4_args);
    let preview = format!("p4 {}", p4_args.join(" "));

    // Deterministic fingerprint for one-shot approval matching
    let mut hasher = Sha256::new();
    hasher.update(workspace_id.unwrap_or("global").as_bytes());
    hasher.update(b"|");
    hasher.update(preview.as_bytes());
    let fingerprint = format!("{:x}", hasher.finalize());

    // 1. Hard-blocked administrative / destructive commands
    if policy
        .hard_block_subcommands
        .iter()
        .any(|s| s.eq_ignore_ascii_case(&subcmd))
    {
        let reason = format!("`p4 {subcmd}` is hard-blocked by policy for coding agents.");
        let _ = store.append_audit(
            workspace_id,
            session_id.as_deref(),
            actor,
            &preview,
            tier.as_str(),
            "block",
            &reason,
        );
        return Ok(GuardDecision {
            allowed: false,
            decision: "block".into(),
            subcommand: subcmd,
            tier,
            reason,
            approval_id: None,
            exit_code: EXIT_ENV_OR_POLICY_DRIFT,
        });
    }

    // 2. Human-gated operations (submit, unguarded sync, bulk reconcile, revert -k)
    let needs_gate = (subcmd == "submit" && policy.block_submit)
        || (subcmd == "sync" && tier == CommandTier::HumanGated && policy.gate_sync)
        || (subcmd == "reconcile" && tier == CommandTier::HumanGated && policy.gate_bulk_reconcile)
        || tier == CommandTier::HumanGated;

    if needs_gate {
        // Check if a human already approved this exact command fingerprint
        if let Some(approved) = store.consume_approved_request(&fingerprint)? {
            let reason = format!("Executed under human approval `{}`.", approved.id);
            let _ = store.append_audit(
                workspace_id,
                session_id.as_deref(),
                actor,
                &preview,
                tier.as_str(),
                "allow",
                &reason,
            );
            return Ok(GuardDecision {
                allowed: true,
                decision: "allow".into(),
                subcommand: subcmd,
                tier,
                reason,
                approval_id: Some(approved.id),
                exit_code: EXIT_OK,
            });
        }

        let reason = match subcmd.as_str() {
            "submit" => "Autonomous `p4 submit` is disabled; human review & approval required. Use `px shelve-handoff` instead or approve explicitly.".to_string(),
            "sync" => "Unguarded `p4 sync` can clobber workspace state; run `p4 sync -n` first or request human approval.".to_string(),
            "reconcile" => "Bulk `p4 reconcile` without `-n` can add generated build artifacts; run `px reconcile-preview` first or request human approval.".to_string(),
            _ => format!("`p4 {subcmd}` requires human approval under policy."),
        };

        let req = store.create_approval_request(
            &fingerprint,
            &preview,
            workspace_id,
            session_id.as_deref(),
            Some(actor),
            &reason,
        )?;

        let _ = store.append_audit(
            workspace_id,
            session_id.as_deref(),
            actor,
            &preview,
            tier.as_str(),
            "pending_approval",
            &format!("approval_id={} {}", req.id, reason),
        );

        return Ok(GuardDecision {
            allowed: false,
            decision: "pending_approval".into(),
            subcommand: subcmd,
            tier,
            reason,
            approval_id: Some(req.id),
            exit_code: EXIT_APPROVAL_REQUIRED,
        });
    }

    // 3. Warn if editing/adding without `-c <cl>` (default CL warning)
    let mut decision = "allow".to_string();
    let mut reason = format!("Allowed ({:?} tier).", tier);
    if policy.warn_default_cl
        && matches!(subcmd.as_str(), "edit" | "add" | "delete")
        && !p4_args.iter().any(|a| a == "-c")
    {
        decision = "warn".to_string();
        reason = "Modifying files without `-c <CL>` places them in `default`; prefer `px claim-cl` first.".to_string();
    }

    let _ = store.append_audit(
        workspace_id,
        session_id.as_deref(),
        actor,
        &preview,
        tier.as_str(),
        &decision,
        &reason,
    );

    Ok(GuardDecision {
        allowed: true,
        decision,
        subcommand: subcmd,
        tier,
        reason,
        approval_id: None,
        exit_code: EXIT_OK,
    })
}

pub fn cmd_guard(ctx: &AppContext, args: GuardArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace().ok();
    let actor = args
        .actor
        .or_else(|| HerdrContext::from_env().agent_name)
        .unwrap_or_else(|| "agent".to_string());

    let res = evaluate_guard(
        &ctx.store,
        &ctx.policy,
        ws.as_ref().map(|w| w.id.as_str()),
        &args.p4_args,
        &actor,
    )?;

    if !res.allowed {
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else {
            eprintln!("px guard [{}]: {}", res.decision.to_uppercase(), res.reason);
            if let Some(ref id) = res.approval_id {
                eprintln!("  Human approval queued -> ID: {id}");
                eprintln!("  To allow once: px approve {id} --note \"reviewed\"");
                eprintln!("  To reject    : px deny {id}");
            }
        }
        return Ok(res.exit_code);
    }

    if res.decision == "warn" && !ctx.json {
        eprintln!("px guard [WARN]: {}", res.reason);
    }

    if args.exec {
        let scope = ws
            .as_ref()
            .map(|w| ctx.scope_for(w))
            .unwrap_or_default();
        let out = ctx
            .runner
            .run_raw(&scope, &args.p4_args, None, res.tier)?;
        print!("{}", out.stdout);
        eprint!("{}", out.stderr);
        return Ok(out.exit_code);
    }

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        println!("px guard [{}]: {}", res.decision.to_uppercase(), res.reason);
    }

    Ok(EXIT_OK)
}

pub fn cmd_approvals(ctx: &AppContext, args: ApprovalsArgs) -> Result<i32> {
    let list = ctx.store.list_approvals(args.status.as_deref())?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if list.is_empty() {
        println!("No policy approval requests found.");
    } else {
        for a in list {
            println!(
                "[{}] {} | {} | {} {}",
                a.id,
                a.status.to_uppercase(),
                a.command_preview,
                a.reason,
                a.note
                    .as_deref()
                    .map(|n| format!("(note: {n})"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(EXIT_OK)
}

pub fn cmd_decide(ctx: &AppContext, args: DecideArgs, approve: bool) -> Result<i32> {
    let ok = ctx
        .store
        .decide_approval(&args.id, approve, args.note.as_deref())?;
    let verb = if approve { "approved" } else { "denied" };
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "id": args.id,
                "status": verb,
                "updated": ok,
            }))?
        );
    } else if ok {
        println!("Approval request `{}` marked {verb}.", args.id);
    } else {
        println!("Approval request `{}` not found or no longer pending.", args.id);
    }
    Ok(if ok { EXIT_OK } else { 1 })
}
