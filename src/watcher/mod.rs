use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{ChangelistRecord, OverlapEvent, Store, WorkspaceRecord};
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspacePollResult {
    pub workspace_id: String,
    pub p4client: String,
    pub pending_cls: usize,
    pub opened_files: usize,
    pub shelved_cls: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchCycleSummary {
    pub timestamp: String,
    pub workspaces: Vec<WorkspacePollResult>,
    pub active_overlaps: Vec<OverlapEvent>,
    pub herdr_terminals: Vec<HerdrTerminalInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HerdrTerminalInfo {
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub status: Option<String>,
}

/// Run a single throttled poll pass across all registered workspaces.
/// Queries are strictly scoped to `-c <client>` and `//<client>/...` so Helix Core load stays minimal.
pub fn run_watch_once(store: &Store, runner: &dyn P4Runner) -> Result<WatchCycleSummary> {
    let workspaces = store.list_workspaces()?;
    let mut results = Vec::new();

    for ws in &workspaces {
        results.push(poll_workspace(store, runner, ws));
    }

    let active_overlaps = store.recompute_local_overlaps()?;
    let herdr_terminals = probe_herdr_terminals();

    Ok(WatchCycleSummary {
        timestamp: Utc::now().to_rfc3339(),
        workspaces: results,
        active_overlaps,
        herdr_terminals,
    })
}

pub fn poll_workspace(store: &Store, runner: &dyn P4Runner, ws: &WorkspaceRecord) -> WorkspacePollResult {
    let scope = P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    };
    let p4 = P4Client::new(runner, scope);

    let pending = match p4.pending_changes(&ws.p4client) {
        Ok(list) => list,
        Err(e) => {
            return WorkspacePollResult {
                workspace_id: ws.id.clone(),
                p4client: ws.p4client.clone(),
                pending_cls: 0,
                opened_files: 0,
                shelved_cls: 0,
                error: Some(e.to_string()),
            };
        }
    };

    let opened = match p4.opened_client(&ws.p4client) {
        Ok(list) => list,
        Err(e) => {
            return WorkspacePollResult {
                workspace_id: ws.id.clone(),
                p4client: ws.p4client.clone(),
                pending_cls: pending.len(),
                opened_files: 0,
                shelved_cls: 0,
                error: Some(e.to_string()),
            };
        }
    };

    let shelved_cls = p4.shelved_changes(&ws.p4client).unwrap_or_default();
    let shelved_nums: Vec<i64> = shelved_cls.iter().map(|c| c.change).collect();
    let shelved_files = p4.describe_shelved(&shelved_nums).unwrap_or_default();

    let mut shelved_counts: HashMap<i64, i64> = HashMap::new();
    for sf in &shelved_files {
        *shelved_counts.entry(sf.cl_number).or_insert(0) += 1;
    }

    let mut opened_counts: HashMap<i64, i64> = HashMap::new();
    for of in &opened {
        if let Ok(cl_num) = of.change.parse::<i64>() {
            *opened_counts.entry(cl_num).or_insert(0) += 1;
        }
    }

    let _ = store.replace_opened_files_for_client(&ws.p4client, &opened);

    let now = Utc::now().to_rfc3339();
    for cl in &pending {
        let sc = *shelved_counts.get(&cl.change).unwrap_or(&0);
        let oc = *opened_counts.get(&cl.change).unwrap_or(&0);
        let rec = ChangelistRecord {
            cl_number: cl.change,
            workspace_id: ws.id.clone(),
            session_id: None,
            task_key: None,
            kind: String::new(),
            status: cl.status.clone(),
            description: cl.description.clone(),
            shelved: sc > 0,
            shelved_count: sc,
            opened_count: oc,
            updated_at: now.clone(),
        };
        let _ = store.upsert_changelist(&rec);
    }

    WorkspacePollResult {
        workspace_id: ws.id.clone(),
        p4client: ws.p4client.clone(),
        pending_cls: pending.len(),
        opened_files: opened.len(),
        shelved_cls: shelved_cls.len(),
        error: None,
    }
}

/// Optional zero-fork probe of Herdr's `hc ls --json` if `hc` is available.
pub fn probe_herdr_terminals() -> Vec<HerdrTerminalInfo> {
    let hc_bin = std::env::var("PX_HC_BIN").unwrap_or_else(|_| "hc".to_string());
    let out = Command::new(&hc_bin).args(["ls", "--json"]).output();
    let Ok(output) = out else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let arr = val
        .as_array()
        .or_else(|| val.get("terminals").and_then(|v| v.as_array()));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("address"))
                .and_then(|v| v.as_str())?
                .to_string();
            Some(HerdrTerminalInfo {
                id,
                name: item.get("name").and_then(|v| v.as_str()).map(str::to_string),
                cwd: item.get("cwd").and_then(|v| v.as_str()).map(str::to_string),
                status: item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            })
        })
        .collect()
}
