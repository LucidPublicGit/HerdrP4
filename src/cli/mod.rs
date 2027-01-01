pub mod changelist;
pub mod handoff;
pub mod init_env;
pub mod inspect;
pub mod locks;
pub mod policy;
pub mod recent;
pub mod watch_ui;

use crate::config::{load_config, load_policy, resolve_db_path, AppConfig, PolicyConfig};
use crate::p4::{P4Runner, P4Scope, SystemP4Runner};
use crate::store::{Store, WorkspaceRecord};
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_ENV_OR_POLICY_DRIFT: i32 = 2;
pub const EXIT_LOCK_OR_OVERLAP: i32 = 3;
pub const EXIT_APPROVAL_REQUIRED: i32 = 4;

#[derive(Parser, Debug)]
#[command(
    name = "px",
    version,
    about = "Zero-fork Perforce sidecar CLI for Herdr multi-agent workspaces"
)]
pub struct Cli {
    /// Path to workspaces.toml config file (or PX_CONFIG)
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Path to policy.toml file (or PX_POLICY)
    #[arg(long, global = true)]
    pub policy: Option<PathBuf>,

    /// Path to SQLite state DB (or PX_DB)
    #[arg(long, global = true)]
    pub db: Option<PathBuf>,

    /// Explicit workspace id, name, or P4CLIENT override
    #[arg(long, short = 'w', global = true)]
    pub workspace: Option<String>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Register a Perforce workspace (or bulk import from TOML) and validate client root
    Init(init_env::InitArgs),

    /// Validate cwd against registered client root, detect .p4config/env drift, and optionally emit env exports
    Env(init_env::EnvArgs),

    /// Claim or reuse an idempotent numbered pending CL bound to this workspace + task/session
    ClaimCl(changelist::ClaimClArgs),

    /// Show workspace, active CL, opened counts, locks, overlaps, and pending gates
    Status(changelist::StatusArgs),

    /// Revert unchanged opened files (`p4 revert -a`, dry-run by default unless --apply)
    RevertUnchanged(changelist::RevertUnchangedArgs),

    /// Check server-side locks (`p4 opened -a`), exclusive `+l` files, and local cross-workspace overlaps
    CheckLocks(locks::CheckLocksArgs),

    /// Preview `p4 reconcile -n` (read-only) with generated/intermediate artifact ignore filters
    ReconcilePreview(locks::ReconcilePreviewArgs),

    /// Show unified diff (`p4 describe -du` / `p4 diff -du`) or launch P4V / P4Merge / IDE diff
    Diff(handoff::DiffArgs),

    /// Launch a user-configured external review tool for a pending or shelved CL (read-only toward Perforce)
    Review(handoff::ReviewArgs),

    /// Structured multi-workspace -> pending CL -> opened file hierarchy (read-only)
    Tree(inspect::TreeArgs),

    /// Structured unified diff for a single file in any registered workspace (read-only)
    FileDiff(inspect::FileDiffArgs),

    /// Shelve a worker CL without mutating active edits and print/run review workspace unshelve instructions
    ShelveHandoff(handoff::ShelveHandoffArgs),

    /// Policy gatekeeper for PATH shims and agent hooks (blocks submit/sync/bulk reconcile without approval)
    Guard(policy::GuardArgs),

    /// List pending or historical policy approvals
    Approvals(policy::ApprovalsArgs),

    /// Approve a human-gated command request by ID
    Approve(policy::DecideArgs),

    /// Deny a human-gated command request by ID
    Deny(policy::DecideArgs),

    /// Throttled background watcher / reconciler across all registered workspaces
    Watch(watch_ui::WatchArgs),

    /// Emit compact one-line terminal prompt status segment
    Prompt(watch_ui::PromptArgs),

    /// Render a self-contained HTML companion dashboard snapshot from current SQLite + Perforce state
    SnapshotHtml(watch_ui::SnapshotHtmlArgs),

    /// Record an agent turn boundary checkpoint (`start`, `end`, `tick`) for recent-change tracking
    Checkpoint(recent::CheckpointArgs),

    /// Record a pre/post file edit hook event for recent-change tracking
    RecordEdit(recent::RecordEditArgs),

    /// Show recently changed files scoped to an agent turn or rolling time window
    Recent(recent::RecentArgs),
}

pub struct AppContext {
    pub config: AppConfig,
    pub policy: PolicyConfig,
    pub db_path: PathBuf,
    pub store: Store,
    pub runner: SystemP4Runner,
    pub json: bool,
    pub workspace_override: Option<String>,
    pub cwd: PathBuf,
}

impl AppContext {
    pub fn resolve_workspace(&self) -> Result<WorkspaceRecord> {
        if let Some(ref key) = self.workspace_override {
            return self
                .store
                .get_workspace_by_id_or_name(key)?
                .ok_or_else(|| anyhow!("workspace `{key}` is not registered; run `px init` first"));
        }
        let cwd_str = self.cwd.to_string_lossy().to_string();
        if let Some(ws) = self.store.find_workspace_for_cwd(&cwd_str)? {
            return Ok(ws);
        }
        if let Ok(env_client) = std::env::var("P4CLIENT") {
            if !env_client.trim().is_empty() {
                if let Some(ws) = self.store.get_workspace_by_id_or_name(&env_client)? {
                    return Ok(ws);
                }
            }
        }
        Err(anyhow!(
            "current directory `{}` is not inside any registered Perforce workspace; run `px init` or pass `--workspace <id>`",
            cwd_str
        ))
    }

    pub fn scope_for(&self, ws: &WorkspaceRecord) -> P4Scope {
        P4Scope {
            p4port: Some(ws.p4port.clone()),
            p4user: Some(ws.p4user.clone()),
            p4client: Some(ws.p4client.clone()),
            cwd: Some(PathBuf::from(&ws.root_path)),
        }
    }

    pub fn runner(&self) -> &dyn P4Runner {
        &self.runner
    }
}

pub fn run() -> Result<i32> {
    let cli = Cli::parse();
    let config = load_config(cli.config.as_deref())?;
    let needs_policy = !matches!(
        cli.command,
        Commands::Tree(_)
            | Commands::FileDiff(_)
            | Commands::Recent(_)
            | Commands::Checkpoint(_)
            | Commands::RecordEdit(_)
            | Commands::Prompt(_)
    );
    let policy = if needs_policy {
        load_policy(cli.policy.as_deref())?
    } else {
        PolicyConfig::default()
    };
    let db_path = resolve_db_path(cli.db.as_deref(), &config);
    let store = Store::open(&db_path)?;
    let cwd = std::env::current_dir()?;

    let ctx = AppContext {
        config,
        policy,
        db_path,
        store,
        runner: SystemP4Runner::default(),
        json: cli.json,
        workspace_override: cli.workspace,
        cwd,
    };

    match cli.command {
        Commands::Init(args) => init_env::cmd_init(&ctx, args),
        Commands::Env(args) => init_env::cmd_env(&ctx, args),
        Commands::ClaimCl(args) => changelist::cmd_claim_cl(&ctx, args),
        Commands::Status(args) => changelist::cmd_status(&ctx, args),
        Commands::RevertUnchanged(args) => changelist::cmd_revert_unchanged(&ctx, args),
        Commands::CheckLocks(args) => locks::cmd_check_locks(&ctx, args),
        Commands::ReconcilePreview(args) => locks::cmd_reconcile_preview(&ctx, args),
        Commands::Diff(args) => handoff::cmd_diff(&ctx, args),
        Commands::Review(args) => handoff::cmd_review(&ctx, args),
        Commands::Tree(args) => inspect::cmd_tree(&ctx, args),
        Commands::FileDiff(args) => inspect::cmd_file_diff(&ctx, args),
        Commands::ShelveHandoff(args) => handoff::cmd_shelve_handoff(&ctx, args),
        Commands::Guard(args) => policy::cmd_guard(&ctx, args),
        Commands::Approvals(args) => policy::cmd_approvals(&ctx, args),
        Commands::Approve(args) => policy::cmd_decide(&ctx, args, true),
        Commands::Deny(args) => policy::cmd_decide(&ctx, args, false),
        Commands::Watch(args) => watch_ui::cmd_watch(&ctx, args),
        Commands::Prompt(args) => watch_ui::cmd_prompt(&ctx, args),
        Commands::SnapshotHtml(args) => watch_ui::cmd_snapshot_html(&ctx, args),
        Commands::Checkpoint(args) => recent::cmd_checkpoint(&ctx, args),
        Commands::RecordEdit(args) => recent::cmd_record_edit(&ctx, args),
        Commands::Recent(args) => recent::cmd_recent(&ctx, args),
    }
}
