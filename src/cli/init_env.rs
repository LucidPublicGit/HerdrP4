use crate::cli::{AppContext, EXIT_ENV_OR_POLICY_DRIFT, EXIT_OK};
use crate::config::{discover_p4config, load_config, path_is_under, HerdrContext};
use crate::p4::mcp::{probe_p4_mcp, P4McpProbe};
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{Store, WorkspaceRecord};
use anyhow::{anyhow, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Import all workspaces from a workspaces.toml file
    #[arg(long)]
    pub from_config: Option<PathBuf>,

    /// Workspace ID (defaults to `ws-<name>`)
    #[arg(long)]
    pub id: Option<String>,

    /// Human-friendly workspace name
    #[arg(long)]
    pub name: Option<String>,

    /// Local workspace root path (defaults to cwd or p4 info clientRoot)
    #[arg(long)]
    pub root: Option<PathBuf>,

    /// P4CLIENT name (defaults to p4 info / .p4config / P4CLIENT)
    #[arg(long)]
    pub client: Option<String>,

    /// P4PORT server address
    #[arg(long)]
    pub port: Option<String>,

    /// P4USER username
    #[arg(long)]
    pub user: Option<String>,

    /// Stream or depot path (e.g. //Game/main)
    #[arg(long)]
    pub stream: Option<String>,

    /// Optional workspace default role: worker | reviewer | integration (individual CLs can also be classified as work or review)
    #[arg(long, default_value = "worker")]
    pub role: String,

    /// Skip live `p4 info` verification (useful when offline or pre-registering)
    #[arg(long)]
    pub skip_verify: bool,
}

#[derive(Args, Debug)]
pub struct EnvArgs {
    /// Optional target directory to check instead of current working directory
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Emit pinned shell export statements: bash | powershell | cmd
    #[arg(long)]
    pub export: Option<String>,

    /// Also run live `p4 info` to verify Helix server & clientRoot match
    #[arg(long)]
    pub verify_server: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvCheckReport {
    pub ok: bool,
    pub cwd: String,
    pub workspace: Option<WorkspaceRecord>,
    pub herdr: HerdrContext,
    pub p4config_file: Option<String>,
    pub env_p4client: Option<String>,
    pub env_p4port: Option<String>,
    pub env_p4user: Option<String>,
    pub issues: Vec<EnvIssue>,
    pub p4_mcp: Option<P4McpProbe>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvIssue {
    pub severity: String, // "error" | "warning"
    pub code: String,
    pub message: String,
    pub remediation: String,
}

pub fn normalize_workspace_role(role: &str) -> Result<String> {
    match role.trim().to_ascii_lowercase().as_str() {
        "worker" => Ok("worker".to_string()),
        "reviewer" => Ok("reviewer".to_string()),
        "integration" => Ok("integration".to_string()),
        other => Err(anyhow!(
            "invalid --role `{other}`: expected `worker`, `reviewer`, or `integration`"
        )),
    }
}

pub fn cmd_init(ctx: &AppContext, args: InitArgs) -> Result<i32> {
    let mut registered = Vec::new();

    if let Some(cfg_path) = args.from_config {
        let imported = load_config(Some(&cfg_path))?;
        for w in imported.workspaces {
            let role = normalize_workspace_role(&w.role)?;
            let rec = WorkspaceRecord {
                id: w.id,
                name: w.name,
                root_path: w.root_path,
                p4client: w.p4client,
                p4port: w.p4port,
                p4user: w.p4user,
                stream_or_depot: w.stream_or_depot,
                role,
                updated_at: Utc::now().to_rfc3339(),
            };
            ctx.store.upsert_workspace(&rec)?;
            registered.push(rec);
        }
    } else {
        let role = normalize_workspace_role(&args.role)?;
        let root_candidate = args.root.clone().unwrap_or_else(|| ctx.cwd.clone());
        let p4cfg = discover_p4config(&root_candidate);

        let mut port = args
            .port
            .or_else(|| env::var("P4PORT").ok().filter(|s| !s.is_empty()))
            .or_else(|| p4cfg.as_ref().and_then(|c| c.values.get("P4PORT").cloned()));
        let mut user = args
            .user
            .or_else(|| env::var("P4USER").ok().filter(|s| !s.is_empty()))
            .or_else(|| p4cfg.as_ref().and_then(|c| c.values.get("P4USER").cloned()));
        let mut client = args
            .client
            .or_else(|| env::var("P4CLIENT").ok().filter(|s| !s.is_empty()))
            .or_else(|| p4cfg.as_ref().and_then(|c| c.values.get("P4CLIENT").cloned()));
        let mut stream = args.stream.clone().unwrap_or_default();
        let mut root_str = root_candidate.to_string_lossy().to_string();

        if !args.skip_verify {
            let scope = P4Scope {
                p4port: port.clone(),
                p4user: user.clone(),
                p4client: client.clone(),
                cwd: Some(root_candidate.clone()),
            };
            let p4 = P4Client::new(ctx.runner(), scope);
            if let Ok(info) = p4.info() {
                if client.is_none() && !info.client_name.is_empty() && info.client_name != "*unknown*" {
                    client = Some(info.client_name.clone());
                }
                if port.is_none() && !info.server_address.is_empty() {
                    port = Some(info.server_address.clone());
                }
                if user.is_none() && !info.user_name.is_empty() {
                    user = Some(info.user_name.clone());
                }
                if stream.is_empty() {
                    if let Some(s) = info.client_stream {
                        stream = s;
                    }
                }
                if !info.client_root.is_empty() && info.client_root != "null" {
                    if !path_is_under(&root_str, &info.client_root) {
                        return Err(anyhow!(
                            "root mismatch: `{root_str}` is not under Perforce clientRoot `{}` for client `{}`",
                            info.client_root,
                            info.client_name
                        ));
                    }
                    if args.root.is_none() {
                        root_str = info.client_root;
                    }
                }
            }
        }

        let p4client = client.ok_or_else(|| {
            anyhow!("missing P4CLIENT: pass --client, set P4CLIENT, or add a .p4config in the workspace root")
        })?;
        let p4port = port.ok_or_else(|| {
            anyhow!("missing P4PORT: pass --port, set P4PORT, or add a .p4config in the workspace root")
        })?;
        let p4user = user.ok_or_else(|| {
            anyhow!("missing P4USER: pass --user, set P4USER, or add a .p4config in the workspace root")
        })?;

        let name = args.name.unwrap_or_else(|| p4client.clone());
        let id = args.id.unwrap_or_else(|| format!("ws-{name}"));

        let rec = WorkspaceRecord {
            id,
            name,
            root_path: root_str,
            p4client,
            p4port,
            p4user,
            stream_or_depot: stream,
            role,
            updated_at: Utc::now().to_rfc3339(),
        };
        ctx.store.upsert_workspace(&rec)?;
        registered.push(rec);
    }

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&registered)?);
    } else {
        for w in &registered {
            println!(
                "Registered workspace {} ({}) -> client={} root={} port={} user={} role={}",
                w.id, w.name, w.p4client, w.root_path, w.p4port, w.p4user, w.role
            );
        }
    }

    Ok(EXIT_OK)
}

pub fn evaluate_env(
    store: &Store,
    runner: Option<&dyn P4Runner>,
    cwd: &Path,
    workspace_override: Option<&str>,
    p4_mcp_enabled: bool,
    p4_mcp_cmd: &str,
) -> Result<EnvCheckReport> {
    let cwd_str = cwd.to_string_lossy().to_string();
    let herdr = HerdrContext::from_env();
    let p4cfg = discover_p4config(cwd);
    let env_p4client = env::var("P4CLIENT").ok().filter(|s| !s.is_empty());
    let env_p4port = env::var("P4PORT").ok().filter(|s| !s.is_empty());
    let env_p4user = env::var("P4USER").ok().filter(|s| !s.is_empty());

    let mut issues = Vec::new();

    let workspace = if let Some(key) = workspace_override {
        store.get_workspace_by_id_or_name(key)?
    } else {
        store.find_workspace_for_cwd(&cwd_str)?
    };

    let Some(ref ws) = workspace else {
        issues.push(EnvIssue {
            severity: "error".into(),
            code: "UNREGISTERED_WORKSPACE".into(),
            message: format!("Directory `{cwd_str}` is not inside any registered px workspace."),
            remediation: "Run `px init` inside your Perforce workspace root or pass `--workspace <id>`.".into(),
        });
        return Ok(EnvCheckReport {
            ok: false,
            cwd: cwd_str,
            workspace: None,
            herdr,
            p4config_file: p4cfg.map(|c| c.file_path),
            env_p4client,
            env_p4port,
            env_p4user,
            issues,
            p4_mcp: None,
        });
    };

    // Check cwd under registered root
    if !path_is_under(&cwd_str, &ws.root_path) {
        issues.push(EnvIssue {
            severity: "error".into(),
            code: "ROOT_MISMATCH".into(),
            message: format!(
                "Working directory `{cwd_str}` is outside registered root `{}` for client `{}`.",
                ws.root_path, ws.p4client
            ),
            remediation: format!("`cd \"{}\"` before running Perforce commands.", ws.root_path),
        });
    }

    // Check env P4CLIENT drift
    if let Some(ref ec) = env_p4client {
        if ec != &ws.p4client {
            issues.push(EnvIssue {
                severity: "error".into(),
                code: "P4CLIENT_ENV_DRIFT".into(),
                message: format!(
                    "Shell P4CLIENT=`{ec}` disagrees with registered workspace client `{}`.",
                    ws.p4client
                ),
                remediation: format!("Run `eval \"$(px env --export bash)\"` or `set P4CLIENT={}`.", ws.p4client),
            });
        }
    }

    if let Some(ref ep) = env_p4port {
        if ep != &ws.p4port {
            issues.push(EnvIssue {
                severity: "warning".into(),
                code: "P4PORT_ENV_DRIFT".into(),
                message: format!(
                    "Shell P4PORT=`{ep}` disagrees with registered `{}`.",
                    ws.p4port
                ),
                remediation: format!("Pin P4PORT=`{}`.", ws.p4port),
            });
        }
    }

    // Check .p4config drift
    if let Some(ref cfg) = p4cfg {
        if let Some(cfg_client) = cfg.values.get("P4CLIENT") {
            if cfg_client != &ws.p4client {
                issues.push(EnvIssue {
                    severity: "error".into(),
                    code: "P4CONFIG_CLIENT_DRIFT".into(),
                    message: format!(
                        "`{}` specifies P4CLIENT=`{cfg_client}`, expected `{}`.",
                        cfg.file_path, ws.p4client
                    ),
                    remediation: format!("Update `{}` to `P4CLIENT={}` or re-run `px init`.", cfg.file_path, ws.p4client),
                });
            }
        }
        if let Some(cfg_port) = cfg.values.get("P4PORT") {
            if cfg_port != &ws.p4port {
                issues.push(EnvIssue {
                    severity: "warning".into(),
                    code: "P4CONFIG_PORT_DRIFT".into(),
                    message: format!(
                        "`{}` specifies P4PORT=`{cfg_port}`, expected `{}`.",
                        cfg.file_path, ws.p4port
                    ),
                    remediation: format!("Align P4PORT in `{}`.", cfg.file_path),
                });
            }
        }
    } else if env_p4client.is_none() {
        issues.push(EnvIssue {
            severity: "warning".into(),
            code: "MISSING_P4CONFIG".into(),
            message: "No .p4config found in workspace hierarchy and P4CLIENT is unset in shell.".into(),
            remediation: format!(
                "Create `{}/.p4config` with P4CLIENT={} or invoke `px env --export`.",
                ws.root_path, ws.p4client
            ),
        });
    }

    // Optional live server verification
    let mut p4_mcp = None;
    if let Some(r) = runner {
        let scope = P4Scope {
            p4port: Some(ws.p4port.clone()),
            p4user: Some(ws.p4user.clone()),
            p4client: Some(ws.p4client.clone()),
            cwd: Some(cwd.to_path_buf()),
        };
        let p4 = P4Client::new(r, scope);
        match p4.info() {
            Ok(info) => {
                if info.client_name.is_empty() || info.client_name == "*unknown*" {
                    issues.push(EnvIssue {
                        severity: "error".into(),
                        code: "UNKNOWN_SERVER_CLIENT".into(),
                        message: format!("Helix server does not recognize client `{}`.", ws.p4client),
                        remediation: format!("Create or verify client spec `{}` on {}.", ws.p4client, ws.p4port),
                    });
                } else if !info.client_root.is_empty()
                    && info.client_root != "null"
                    && !path_is_under(&cwd_str, &info.client_root)
                {
                    issues.push(EnvIssue {
                        severity: "error".into(),
                        code: "SERVER_CLIENT_ROOT_MISMATCH".into(),
                        message: format!(
                            "Helix client `{}` has clientRoot `{}`, which does not contain `{cwd_str}`.",
                            info.client_name, info.client_root
                        ),
                        remediation: "Switch to the matching workspace folder or fix client Root in `p4 client`.".into(),
                    });
                }
                p4_mcp = Some(probe_p4_mcp(
                    p4_mcp_enabled,
                    p4_mcp_cmd,
                    info.server_version.as_deref(),
                ));
            }
            Err(e) => {
                issues.push(EnvIssue {
                    severity: "error".into(),
                    code: "P4_SERVER_UNREACHABLE".into(),
                    message: format!("Failed querying Helix server `{}`: {e}", ws.p4port),
                    remediation: "Check P4PORT connectivity and `p4 login` status.".into(),
                });
            }
        }
    }

    let ok = !issues.iter().any(|i| i.severity == "error");
    Ok(EnvCheckReport {
        ok,
        cwd: cwd_str,
        workspace,
        herdr,
        p4config_file: p4cfg.map(|c| c.file_path),
        env_p4client,
        env_p4port,
        env_p4user,
        issues,
        p4_mcp,
    })
}

pub fn cmd_env(ctx: &AppContext, args: EnvArgs) -> Result<i32> {
    let target_cwd = args.cwd.unwrap_or_else(|| ctx.cwd.clone());
    let runner = if args.verify_server {
        Some(ctx.runner())
    } else {
        None
    };
    let report = evaluate_env(
        &ctx.store,
        runner,
        &target_cwd,
        ctx.workspace_override.as_deref(),
        ctx.config.settings.p4_mcp_enabled,
        &ctx.config.settings.p4_mcp_server_cmd,
    )?;

    if let Some(shell) = args.export {
        let Some(ref ws) = report.workspace else {
            eprintln!("Cannot export env: workspace not resolved.");
            return Ok(EXIT_ENV_OR_POLICY_DRIFT);
        };
        match shell.to_ascii_lowercase().as_str() {
            "powershell" | "pwsh" => {
                println!("$env:P4PORT = '{}'", ws.p4port);
                println!("$env:P4USER = '{}'", ws.p4user);
                println!("$env:P4CLIENT = '{}'", ws.p4client);
                println!("$env:PX_WORKSPACE_ID = '{}'", ws.id);
            }
            "cmd" => {
                println!("set P4PORT={}", ws.p4port);
                println!("set P4USER={}", ws.p4user);
                println!("set P4CLIENT={}", ws.p4client);
                println!("set PX_WORKSPACE_ID={}", ws.id);
            }
            _ => {
                println!("export P4PORT='{}'", ws.p4port);
                println!("export P4USER='{}'", ws.p4user);
                println!("export P4CLIENT='{}'", ws.p4client);
                println!("export PX_WORKSPACE_ID='{}'", ws.id);
            }
        }
        return Ok(if report.ok { EXIT_OK } else { EXIT_ENV_OR_POLICY_DRIFT });
    }

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let status = if report.ok { "OK" } else { "DRIFT / ERROR" };
        println!("px env check: {status}");
        println!("  cwd        : {}", report.cwd);
        if let Some(ref ws) = report.workspace {
            println!("  workspace  : {} ({}) [role={}]", ws.name, ws.id, ws.role);
            println!("  P4CLIENT   : {}", ws.p4client);
            println!("  P4PORT     : {}", ws.p4port);
            println!("  P4USER     : {}", ws.p4user);
            println!("  root_path  : {}", ws.root_path);
        }
        if let Some(ref h) = report.herdr.effective_herdr_ref() {
            println!("  herdr_ref  : {h}");
        }
        if let Some(ref cfg) = report.p4config_file {
            println!("  p4config   : {cfg}");
        }
        if let Some(ref mcp) = report.p4_mcp {
            println!(
                "  p4-mcp     : {} (binary_found={}, helix_2026+={})",
                mcp.recommended_mode, mcp.binary_found, mcp.server_supports_2026_plus
            );
        }
        if !report.issues.is_empty() {
            println!("  diagnostics:");
            for iss in &report.issues {
                println!("    [{}] {}: {}", iss.severity.to_uppercase(), iss.code, iss.message);
                println!("      fix: {}", iss.remediation);
            }
        }
    }

    Ok(if report.ok {
        EXIT_OK
    } else {
        EXIT_ENV_OR_POLICY_DRIFT
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_workspace_role() {
        assert_eq!(normalize_workspace_role("worker").unwrap(), "worker");
        assert_eq!(normalize_workspace_role("REVIEWER").unwrap(), "reviewer");
        assert_eq!(normalize_workspace_role(" Integration ").unwrap(), "integration");
        let err = normalize_workspace_role("admin").unwrap_err().to_string();
        assert!(err.contains("invalid --role"));
    }
}
