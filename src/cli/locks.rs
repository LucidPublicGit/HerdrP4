use crate::cli::{AppContext, EXIT_LOCK_OR_OVERLAP, EXIT_OK};
use crate::config::build_ignore_globset;
use crate::p4::models::ReconcileItem;
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{Store, WorkspaceRecord};
use anyhow::Result;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct CheckLocksArgs {
    /// Depot or local file paths to check before editing (defaults to `//<client>/...`)
    pub paths: Vec<String>,

    /// Also inspect shelved changelists on other registered workspaces for overlaps
    #[arg(long, default_value_t = true)]
    pub check_shelved: bool,
}

#[derive(Args, Debug)]
pub struct ReconcilePreviewArgs {
    /// Optional depot/local subtrees to preview (defaults to `...`)
    pub paths: Vec<String>,

    /// Include filtered/ignored generated artifacts in human output
    #[arg(long)]
    pub show_ignored: bool,

    /// Additional glob patterns to ignore for this preview
    #[arg(long = "ignore")]
    pub extra_ignores: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockCollision {
    pub depot_path: String,
    pub conflict_type: String, // exclusive_lock | server_lock | local_workspace_overlap | remote_user_open | shelved_overlap
    pub primary_client: String,
    pub conflicting_client: String,
    pub conflicting_user: String,
    pub action: String,
    pub cl_number: String,
    pub file_type: String,
    pub details: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckLocksReport {
    pub workspace_id: String,
    pub p4client: String,
    pub checked_paths: Vec<String>,
    pub clean: bool,
    pub collisions: Vec<LockCollision>,
}

pub fn check_locks_core(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    paths: &[String],
    check_shelved: bool,
) -> Result<CheckLocksReport> {
    let query_paths = if paths.is_empty() {
        vec![format!("//{}/...", ws.p4client)]
    } else {
        paths.to_vec()
    };

    let scope = P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    };
    let p4 = P4Client::new(runner, scope);

    let mut collisions = Vec::new();
    let registered_workspaces = store.list_workspaces()?;
    let registered_clients: Vec<String> = registered_workspaces
        .iter()
        .map(|w| w.p4client.clone())
        .collect();

    // 1. Server-wide opened files (`p4 opened -a <paths...>`)
    let opened_all = p4.opened_all(&query_paths).unwrap_or_default();
    for entry in &opened_all {
        if entry.client.eq_ignore_ascii_case(&ws.p4client) {
            continue;
        }
        let is_local_registered = registered_clients
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&entry.client));
        let conflict_type = if entry.exclusive {
            "exclusive_lock"
        } else if entry.our_lock || entry.other_lock {
            "server_lock"
        } else if is_local_registered {
            "local_workspace_overlap"
        } else {
            "remote_user_open"
        };
        let details = format!(
            "open in {} (user={}, CL={}, action={}, type={})",
            entry.client, entry.user, entry.change, entry.action, entry.file_type
        );
        let _ = store.record_overlap_event(
            &entry.depot_file,
            &ws.p4client,
            &entry.client,
            conflict_type,
            &details,
        );
        collisions.push(LockCollision {
            depot_path: entry.depot_file.clone(),
            conflict_type: conflict_type.to_string(),
            primary_client: ws.p4client.clone(),
            conflicting_client: entry.client.clone(),
            conflicting_user: entry.user.clone(),
            action: entry.action.clone(),
            cl_number: entry.change.clone(),
            file_type: entry.file_type.clone(),
            details,
        });
    }

    // 2. Server-side `fstat -Op` for explicit lock flags / `+l` exclusive locks even when `opened -a` omits lock state
    if let Ok(fstats) = p4.fstat_paths(&query_paths) {
        for f in fstats {
            if f.other_lock || (f.exclusive && !f.other_opens.is_empty()) {
                for oo in &f.other_opens {
                    let conflicting_client = oo
                        .user_at_client
                        .split('@')
                        .nth(1)
                        .unwrap_or(&oo.user_at_client)
                        .to_string();
                    let conflicting_user = oo
                        .user_at_client
                        .split('@')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let already = collisions.iter().any(|c| {
                        c.depot_path == f.depot_file && c.conflicting_client == conflicting_client
                    });
                    if !already {
                        let ctype = if f.exclusive {
                            "exclusive_lock"
                        } else {
                            "server_lock"
                        };
                        let details = format!(
                            "locked by {} (action={}, type={})",
                            oo.user_at_client, oo.action, f.file_type
                        );
                        let _ = store.record_overlap_event(
                            &f.depot_file,
                            &ws.p4client,
                            &conflicting_client,
                            ctype,
                            &details,
                        );
                        collisions.push(LockCollision {
                            depot_path: f.depot_file.clone(),
                            conflict_type: ctype.to_string(),
                            primary_client: ws.p4client.clone(),
                            conflicting_client,
                            conflicting_user,
                            action: oo.action.clone(),
                            cl_number: oo.change.clone().unwrap_or_else(|| "unknown".into()),
                            file_type: f.file_type.clone(),
                            details,
                        });
                    }
                }
            }
        }
    }

    // 3. Cross-reference local SQLite cache across other registered workspaces
    let cached_hits = store.find_local_cached_overlaps(&ws.p4client, paths)?;
    for hit in cached_hits {
        let already = collisions.iter().any(|c| {
            c.depot_path.eq_ignore_ascii_case(&hit.depot_path)
                && c.conflicting_client.eq_ignore_ascii_case(&hit.p4client)
        });
        if !already {
            let ctype = if hit.exclusive {
                "exclusive_lock"
            } else {
                "local_workspace_overlap"
            };
            let details = format!(
                "cached open in local workspace {} (CL={}, action={})",
                hit.p4client, hit.cl_number, hit.action
            );
            let _ = store.record_overlap_event(
                &hit.depot_path,
                &ws.p4client,
                &hit.p4client,
                ctype,
                &details,
            );
            collisions.push(LockCollision {
                depot_path: hit.depot_path,
                conflict_type: ctype.to_string(),
                primary_client: ws.p4client.clone(),
                conflicting_client: hit.p4client,
                conflicting_user: hit.p4user,
                action: hit.action,
                cl_number: hit.cl_number,
                file_type: hit.file_type,
                details,
            });
        }
    }

    // 4. Optional shelved overlap check across other registered workspaces
    if check_shelved {
        for other_ws in &registered_workspaces {
            if other_ws.p4client.eq_ignore_ascii_case(&ws.p4client) {
                continue;
            }
            let other_scope = P4Scope {
                p4port: Some(other_ws.p4port.clone()),
                p4user: Some(other_ws.p4user.clone()),
                p4client: Some(other_ws.p4client.clone()),
                cwd: Some(PathBuf::from(&other_ws.root_path)),
            };
            let other_p4 = P4Client::new(runner, other_scope);
            if let Ok(shelved_cls) = other_p4.shelved_changes(&other_ws.p4client) {
                let nums: Vec<i64> = shelved_cls.iter().map(|c| c.change).collect();
                if let Ok(sfiles) = other_p4.describe_shelved(&nums) {
                    for sf in sfiles {
                        let matches_query = paths.is_empty()
                            || paths.iter().any(|q| {
                                sf.depot_file.eq_ignore_ascii_case(q)
                                    || sf
                                        .depot_file
                                        .to_ascii_lowercase()
                                        .ends_with(&format!(
                                            "/{}",
                                            q.replace('\\', "/").trim_start_matches("./").to_ascii_lowercase()
                                        ))
                            });
                        if matches_query {
                            let details = format!(
                                "shelved in CL #{} on client {} (action={})",
                                sf.cl_number, other_ws.p4client, sf.action
                            );
                            let _ = store.record_overlap_event(
                                &sf.depot_file,
                                &ws.p4client,
                                &other_ws.p4client,
                                "shelved_overlap",
                                &details,
                            );
                            collisions.push(LockCollision {
                                depot_path: sf.depot_file,
                                conflict_type: "shelved_overlap".to_string(),
                                primary_client: ws.p4client.clone(),
                                conflicting_client: other_ws.p4client.clone(),
                                conflicting_user: sf.user,
                                action: format!("shelved:{}", sf.action),
                                cl_number: sf.cl_number.to_string(),
                                file_type: sf.file_type,
                                details,
                            });
                        }
                    }
                }
            }
        }
    }

    Ok(CheckLocksReport {
        workspace_id: ws.id.clone(),
        p4client: ws.p4client.clone(),
        checked_paths: query_paths,
        clean: collisions.is_empty(),
        collisions,
    })
}

pub fn cmd_check_locks(ctx: &AppContext, args: CheckLocksArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let report = check_locks_core(&ctx.store, ctx.runner(), &ws, &args.paths, args.check_shelved)?;

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.clean {
        println!(
            "OK: no server locks or cross-workspace overlaps for client `{}` ({})",
            report.p4client,
            report.checked_paths.join(", ")
        );
    } else {
        println!(
            "WARNING: {} lock/overlap collision(s) detected for client `{}`:",
            report.collisions.len(),
            report.p4client
        );
        for c in &report.collisions {
            println!(
                "  [{}] {} -> {} (user={}, CL={}, action={})",
                c.conflict_type,
                c.depot_path,
                c.conflicting_client,
                c.conflicting_user,
                c.cl_number,
                c.action
            );
        }
    }

    Ok(if report.clean {
        EXIT_OK
    } else {
        EXIT_LOCK_OR_OVERLAP
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcilePreviewReport {
    pub workspace_id: String,
    pub p4client: String,
    pub dry_run: bool,
    pub actionable: Vec<ReconcileItem>,
    pub ignored: Vec<ReconcileItem>,
    pub total_raw: usize,
}

pub fn filter_reconcile_items(
    items: Vec<ReconcileItem>,
    ignore_patterns: &[String],
) -> Result<(Vec<ReconcileItem>, Vec<ReconcileItem>)> {
    let globset = build_ignore_globset(ignore_patterns)?;
    let mut actionable = Vec::new();
    let mut ignored = Vec::new();

    for mut item in items {
        let candidate_depot = item.depot_file.replace('\\', "/");
        let candidate_client = item.client_file.replace('\\', "/");
        let candidate_local = item
            .local_path
            .as_deref()
            .unwrap_or("")
            .replace('\\', "/");

        let matched_indices = globset.matches(&candidate_depot);
        let matched_client = globset.matches(&candidate_client);
        let matched_local = globset.matches(&candidate_local);

        let first_match = matched_indices
            .first()
            .or_else(|| matched_client.first())
            .or_else(|| matched_local.first())
            .copied();

        if let Some(idx) = first_match {
            item.ignored = true;
            item.matched_pattern = ignore_patterns.get(idx).cloned();
            ignored.push(item);
        } else {
            actionable.push(item);
        }
    }

    Ok((actionable, ignored))
}

pub fn reconcile_preview_core(
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    paths: &[String],
    ignore_patterns: &[String],
) -> Result<ReconcilePreviewReport> {
    let scope = P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    };
    let p4 = P4Client::new(runner, scope);
    let raw = p4.reconcile_preview(paths)?;
    let total_raw = raw.len();
    let (actionable, ignored) = filter_reconcile_items(raw, ignore_patterns)?;

    Ok(ReconcilePreviewReport {
        workspace_id: ws.id.clone(),
        p4client: ws.p4client.clone(),
        dry_run: true,
        actionable,
        ignored,
        total_raw,
    })
}

pub fn cmd_reconcile_preview(ctx: &AppContext, args: ReconcilePreviewArgs) -> Result<i32> {
    let ws = ctx.resolve_workspace()?;
    let mut patterns = ctx.config.settings.ignore_patterns.clone();
    patterns.extend(args.extra_ignores);

    let report = reconcile_preview_core(ctx.runner(), &ws, &args.paths, &patterns)?;

    let _ = ctx.store.append_audit(
        Some(&ws.id),
        None,
        "px",
        "p4 reconcile -n",
        "dry_run",
        "allow",
        &format!(
            "actionable={}, ignored={}",
            report.actionable.len(),
            report.ignored.len()
        ),
    );

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "px reconcile-preview [DRY-RUN, zero depot mutation] client={}",
            report.p4client
        );
        println!(
            "  actionable: {} | filtered generated/ignored: {} | total scanned: {}",
            report.actionable.len(),
            report.ignored.len(),
            report.total_raw
        );
        for item in &report.actionable {
            println!("  [{}] {}", item.action.to_uppercase(), item.depot_file);
        }
        if args.show_ignored && !report.ignored.is_empty() {
            println!("  --- Ignored artifacts ---");
            for item in &report.ignored {
                println!(
                    "  [IGNORED:{}] {} (matched {})",
                    item.action,
                    item.depot_file,
                    item.matched_pattern.as_deref().unwrap_or("*")
                );
            }
        }
    }
    Ok(EXIT_OK)
}
