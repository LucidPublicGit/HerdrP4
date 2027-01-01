use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{ChangelistRecord, OverlapEvent, Store, WorkspaceRecord};
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrTerminalInfo {
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub status: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub where_label: Option<String>,
}

/// Run a single throttled poll pass across all registered workspaces.
/// Queries are strictly scoped to `-c <client>` and `//<client>/...` so Helix Core load stays minimal.
pub fn run_watch_once(store: &Store, runner: &dyn P4Runner) -> Result<WatchCycleSummary> {
    let workspaces = store.list_workspaces()?;
    let polled = poll_workspaces_parallel(runner, &workspaces, false);
    let mut results = Vec::with_capacity(workspaces.len());
    for (ws, data) in workspaces.iter().zip(polled.iter()) {
        results.push(apply_polled_workspace_data(store, ws, data));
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

pub struct PolledWorkspaceData {
    pub workspace_id: String,
    pub p4client: String,
    pub pending: Vec<crate::p4::models::PendingChangelist>,
    pub opened: Vec<crate::p4::models::OpenedFile>,
    pub shelved_cls_len: usize,
    pub shelved_counts: HashMap<i64, i64>,
    pub diff_stats: HashMap<String, (usize, usize)>,
    pub error: Option<String>,
}

fn is_stat_eligible_opened(f: &crate::p4::models::OpenedFile) -> bool {
    let ft = f.file_type.to_ascii_lowercase();
    let is_bin = ft.contains("binary") || ft.contains("apple") || ft.contains("resource");
    let no_have = matches!(f.action.as_str(), "add" | "branch" | "import");
    let is_del = matches!(
        f.action.as_str(),
        "delete" | "move/delete" | "purge" | "archive"
    );
    !is_bin && f.have_rev.is_some() && !no_have && !is_del
}

/// Fetch read-only Perforce state for a single workspace, running independent RPCs
/// (`changes -s pending`, `fstat -Ro -Op` + optional `diff -ds`, `changes -s shelved` + `describe -S`)
/// concurrently so wall-clock latency stays bounded to ~2 P4 round-trips.
pub fn fetch_workspace_p4_state(
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    include_diff_stats: bool,
) -> PolledWorkspaceData {
    let scope = P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    };

    let (pending_res, opened_and_stats_res, shelved_res) = std::thread::scope(|s| {
        let pending_h = s.spawn(|| {
            let p4 = P4Client::new(runner, scope.clone());
            p4.pending_changes(&ws.p4client)
        });
        let opened_h = s.spawn(|| {
            let p4 = P4Client::new(runner, scope.clone());
            let opened = p4.opened_client(&ws.p4client)?;
            let mut stats = HashMap::new();
            if include_diff_stats {
                let stat_paths: Vec<String> = opened
                    .iter()
                    .filter(|f| is_stat_eligible_opened(f))
                    .map(|f| f.depot_file.clone())
                    .collect();
                if !stat_paths.is_empty() {
                    if let Ok(map) = p4.diff_summary_stats(&stat_paths) {
                        stats = map;
                    }
                }
            }
            Ok::<_, anyhow::Error>((opened, stats))
        });
        let shelved_h = s.spawn(|| {
            let p4 = P4Client::new(runner, scope.clone());
            let shelved_cls = p4.shelved_changes(&ws.p4client).unwrap_or_default();
            let shelved_nums: Vec<i64> = shelved_cls.iter().map(|c| c.change).collect();
            let shelved_files = p4.describe_shelved(&shelved_nums).unwrap_or_default();
            let mut shelved_counts: HashMap<i64, i64> = HashMap::new();
            for sf in &shelved_files {
                *shelved_counts.entry(sf.cl_number).or_insert(0) += 1;
            }
            (shelved_cls.len(), shelved_counts)
        });

        let pending_res = pending_h
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("pending_changes thread panicked")));
        let opened_res = opened_h
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("opened_client thread panicked")));
        let shelved_res = shelved_h.join().unwrap_or_else(|_| (0, HashMap::new()));
        (pending_res, opened_res, shelved_res)
    });

    let pending = match pending_res {
        Ok(list) => list,
        Err(e) => {
            return PolledWorkspaceData {
                workspace_id: ws.id.clone(),
                p4client: ws.p4client.clone(),
                pending: Vec::new(),
                opened: Vec::new(),
                shelved_cls_len: 0,
                shelved_counts: HashMap::new(),
                diff_stats: HashMap::new(),
                error: Some(e.to_string()),
            };
        }
    };

    let (opened, diff_stats) = match opened_and_stats_res {
        Ok(pair) => pair,
        Err(e) => {
            return PolledWorkspaceData {
                workspace_id: ws.id.clone(),
                p4client: ws.p4client.clone(),
                pending,
                opened: Vec::new(),
                shelved_cls_len: 0,
                shelved_counts: HashMap::new(),
                diff_stats: HashMap::new(),
                error: Some(e.to_string()),
            };
        }
    };

    PolledWorkspaceData {
        workspace_id: ws.id.clone(),
        p4client: ws.p4client.clone(),
        pending,
        opened,
        shelved_cls_len: shelved_res.0,
        shelved_counts: shelved_res.1,
        diff_stats,
        error: None,
    }
}

/// Poll multiple workspaces concurrently (bounded to 8 concurrent workspaces) without touching SQLite.
pub fn poll_workspaces_parallel(
    runner: &dyn P4Runner,
    workspaces: &[WorkspaceRecord],
    include_diff_stats: bool,
) -> Vec<PolledWorkspaceData> {
    if workspaces.len() <= 1 {
        return workspaces
            .iter()
            .map(|ws| fetch_workspace_p4_state(runner, ws, include_diff_stats))
            .collect();
    }

    let worker_count = 8usize.min(workspaces.len());
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let results: Mutex<Vec<Option<PolledWorkspaceData>>> =
        Mutex::new((0..workspaces.len()).map(|_| None).collect());

    std::thread::scope(|s| {
        for _ in 0..worker_count {
            let next_ref = &next_idx;
            let res_ref = &results;
            s.spawn(move || loop {
                let i = next_ref.fetch_add(1, Ordering::Relaxed);
                if i >= workspaces.len() {
                    break;
                }
                let data = fetch_workspace_p4_state(runner, &workspaces[i], include_diff_stats);
                if let Ok(mut guard) = res_ref.lock() {
                    guard[i] = Some(data);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, opt)| {
            opt.unwrap_or_else(|| PolledWorkspaceData {
                workspace_id: workspaces[i].id.clone(),
                p4client: workspaces[i].p4client.clone(),
                pending: Vec::new(),
                opened: Vec::new(),
                shelved_cls_len: 0,
                shelved_counts: HashMap::new(),
                diff_stats: HashMap::new(),
                error: Some("workspace poll aborted".to_string()),
            })
        })
        .collect()
}

pub fn apply_polled_workspace_data(
    store: &Store,
    ws: &WorkspaceRecord,
    data: &PolledWorkspaceData,
) -> WorkspacePollResult {
    if let Some(ref err) = data.error {
        return WorkspacePollResult {
            workspace_id: ws.id.clone(),
            p4client: ws.p4client.clone(),
            pending_cls: data.pending.len(),
            opened_files: 0,
            shelved_cls: 0,
            error: Some(err.clone()),
        };
    }

    let mut opened_counts: HashMap<i64, i64> = HashMap::new();
    for of in &data.opened {
        if let Ok(cl_num) = of.change.parse::<i64>() {
            *opened_counts.entry(cl_num).or_insert(0) += 1;
        }
    }

    let _ = store.replace_opened_files_for_client(&ws.p4client, &data.opened);

    let now = Utc::now().to_rfc3339();
    for cl in &data.pending {
        let sc = *data.shelved_counts.get(&cl.change).unwrap_or(&0);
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
        pending_cls: data.pending.len(),
        opened_files: data.opened.len(),
        shelved_cls: data.shelved_cls_len,
        error: None,
    }
}

pub fn poll_workspace(store: &Store, runner: &dyn P4Runner, ws: &WorkspaceRecord) -> WorkspacePollResult {
    let data = fetch_workspace_p4_state(runner, ws, false);
    apply_polled_workspace_data(store, ws, &data)
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn program_basename(program: &str) -> Option<String> {
    program
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract effective status word from either `hc ls --json` (`short(t)` flattened string)
/// or full `Terminal` / `status` event payloads (`status.state` else blocked child in `records`).
fn extract_effective_state(item: &Value) -> Option<String> {
    if let Some(word) = non_empty_str(item.get("status")) {
        return Some(word);
    }
    if let Some(word) = non_empty_str(item.get("status").and_then(|s| s.get("state"))) {
        return Some(word);
    }
    if let Some(records) = item.get("records").and_then(|v| v.as_object()) {
        if records
            .values()
            .any(|r| r.get("state").and_then(|v| v.as_str()) == Some("blocked"))
        {
            return Some("blocked".to_string());
        }
    }
    None
}

fn extract_agent(item: &Value) -> Option<String> {
    non_empty_str(item.get("agent"))
        .or_else(|| non_empty_str(item.get("status").and_then(|s| s.get("app"))))
        .or_else(|| {
            item.get("argv")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|v| v.as_str())
                .and_then(program_basename)
        })
}

fn extract_cwd(item: &Value) -> Option<String> {
    non_empty_str(item.get("foreground").and_then(|f| f.get("cwd")))
        .or_else(|| non_empty_str(item.get("cwd")))
}

fn extract_where_label(item: &Value) -> Option<String> {
    non_empty_str(item.get("where"))
        .or_else(|| non_empty_str(item.get("labels").and_then(|l| l.get("where"))))
}

/// Parse `hc ls --json` (`short(t)`) or full `terminal.list` JSON into `HerdrTerminalInfo`.
pub fn parse_hc_ls_json(text: &str) -> Vec<HerdrTerminalInfo> {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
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
            let id = non_empty_str(item.get("address").or_else(|| item.get("id")))?;
            Some(HerdrTerminalInfo {
                id,
                name: non_empty_str(item.get("name")),
                cwd: extract_cwd(item),
                status: extract_effective_state(item),
                agent: extract_agent(item),
                template: non_empty_str(item.get("template")),
                turn: item.get("turn").and_then(|v| v.as_u64()).unwrap_or(0),
                state: non_empty_str(item.get("state")),
                where_label: extract_where_label(item),
            })
        })
        .collect()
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
    parse_hc_ls_json(&text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrTurnSignal {
    TurnStarted {
        terminal_id: String,
        agent_name: String,
        cwd: String,
        raw_turn: i64,
        timestamp_ms: i64,
    },
    TurnEnded {
        terminal_id: String,
        agent_name: String,
        cwd: String,
        raw_turn: i64,
        end_state: String,
        timestamp_ms: i64,
    },
}

#[derive(Debug, Clone, Default)]
struct LiveTerminal {
    address: String,
    name: Option<String>,
    agent: Option<String>,
    template: Option<String>,
    foreground_name: Option<String>,
    argv0_name: Option<String>,
    base_cwd: String,
    foreground_cwd: Option<String>,
    turn: i64,
    effective_state: Option<String>,
    status_ms: Option<i64>,
    in_turn: bool,
}

impl LiveTerminal {
    fn from_record(record: &Value, fallback_address: Option<&str>) -> Option<Self> {
        let address = non_empty_str(record.get("address"))
            .or_else(|| fallback_address.filter(|s| !s.is_empty()).map(str::to_string))?;
        let state = record.get("state").and_then(|v| v.as_str());
        let effective_state = extract_effective_state(record);
        let in_turn = state != Some("finished") && effective_state.as_deref() == Some("working");
        let agent = non_empty_str(record.get("agent"))
            .or_else(|| non_empty_str(record.get("status").and_then(|s| s.get("app"))));
        let argv0_name = record
            .get("argv")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .and_then(program_basename);
        let foreground = record.get("foreground").filter(|v| v.is_object());
        let foreground_cwd = foreground.and_then(|f| non_empty_str(f.get("cwd")));
        let foreground_name = foreground.and_then(|f| non_empty_str(f.get("name")));

        Some(Self {
            address,
            name: non_empty_str(record.get("name")),
            agent,
            template: non_empty_str(record.get("template")),
            foreground_name,
            argv0_name,
            base_cwd: record
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            foreground_cwd,
            turn: record.get("turn").and_then(|v| v.as_i64()).unwrap_or(0),
            effective_state,
            status_ms: record.get("status_ms").and_then(|v| v.as_i64()),
            in_turn,
        })
    }

    fn minimal(address: String) -> Self {
        Self {
            address,
            ..Self::default()
        }
    }

    fn cwd(&self) -> String {
        self.foreground_cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.base_cwd)
            .to_string()
    }

    fn agent_name(&self) -> String {
        self.agent
            .as_deref()
            .or(self.template.as_deref())
            .or(self.foreground_name.as_deref())
            .or(self.argv0_name.as_deref())
            .or(self.name.as_deref())
            .unwrap_or(&self.address)
            .to_string()
    }
}

fn is_remote_address(addr: &str) -> bool {
    addr.contains('/')
}

/// Pure, unit-testable state machine tracking `hc events --json` snapshots and notifications.
#[derive(Debug, Default)]
pub struct HerdrEventTracker {
    terminals: HashMap<String, LiveTerminal>,
}

impl HerdrEventTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn terminal_count(&self) -> usize {
        self.terminals.len()
    }

    pub fn effective_state(&self, terminal_id: &str) -> Option<&str> {
        self.terminals
            .get(terminal_id)
            .and_then(|t| t.effective_state.as_deref())
    }

    fn seed_from_snapshot(&mut self, terminals: &[Value]) {
        self.terminals.clear();
        for item in terminals {
            let Some(term) = LiveTerminal::from_record(item, None) else {
                continue;
            };
            if is_remote_address(&term.address) {
                continue;
            }
            self.terminals.insert(term.address.clone(), term);
        }
    }

    /// Apply one NDJSON line from `hc events --json` and return any emitted turn signals.
    pub fn apply_json_line(&mut self, line: &str, now_ms: i64) -> Vec<HerdrTurnSignal> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };

        // Line 1 from `hc events --json` is the `events.subscribe` snapshot (`{"seq": ..., "terminals": [...]}`).
        if val.get("method").is_none() {
            if let Some(terminals) = val
                .get("terminals")
                .or_else(|| val.get("result").and_then(|r| r.get("terminals")))
                .and_then(|v| v.as_array())
            {
                self.seed_from_snapshot(terminals);
            }
            return Vec::new();
        }

        let Some(method) = val.get("method").and_then(|v| v.as_str()) else {
            return Vec::new();
        };

        match method {
            "heartbeat" => Vec::new(),
            "missed" => {
                if let Some(terminals) = val
                    .get("params")
                    .and_then(|p| p.get("terminals"))
                    .and_then(|v| v.as_array())
                {
                    self.seed_from_snapshot(terminals);
                }
                Vec::new()
            }
            "event" => self.apply_event(val.get("params"), now_ms),
            _ => Vec::new(),
        }
    }

    fn apply_event(&mut self, params: Option<&Value>, now_ms: i64) -> Vec<HerdrTurnSignal> {
        let Some(params) = params else {
            return Vec::new();
        };
        let Some(event_type) = params.get("type").and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        let data = params.get("data").unwrap_or(&Value::Null);
        let param_terminal = params.get("terminal").and_then(|v| v.as_str());

        // Remote prefix rule: strictly ignore any terminal whose address contains '/'.
        if let Some(addr) = param_terminal {
            if is_remote_address(addr) {
                return Vec::new();
            }
        }
        if let Some(addr) = data.get("address").and_then(|v| v.as_str()) {
            if is_remote_address(addr) {
                return Vec::new();
            }
        }

        let mut signals = Vec::new();

        match event_type {
            "created" | "restarted" => {
                let Some(term) = LiveTerminal::from_record(data, param_terminal) else {
                    return Vec::new();
                };
                if is_remote_address(&term.address) {
                    return Vec::new();
                }
                if term.in_turn {
                    signals.push(HerdrTurnSignal::TurnStarted {
                        terminal_id: term.address.clone(),
                        agent_name: term.agent_name(),
                        cwd: term.cwd(),
                        raw_turn: term.turn,
                        timestamp_ms: term.status_ms.unwrap_or(now_ms),
                    });
                }
                self.terminals.insert(term.address.clone(), term);
            }
            "foreground" => {
                let Some(addr) = param_terminal.filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                let term = self
                    .terminals
                    .entry(addr.to_string())
                    .or_insert_with(|| LiveTerminal::minimal(addr.to_string()));
                if data.is_null() {
                    term.foreground_cwd = None;
                    term.foreground_name = None;
                } else if data.is_object() {
                    if let Some(cwd) = non_empty_str(data.get("cwd")) {
                        term.foreground_cwd = Some(cwd);
                    }
                    if let Some(name) = non_empty_str(data.get("name")) {
                        term.foreground_name = Some(name);
                    }
                }
            }
            "status" => {
                let Some(addr) = param_terminal.filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                let term = self
                    .terminals
                    .entry(addr.to_string())
                    .or_insert_with(|| LiveTerminal::minimal(addr.to_string()));
                let prev_is_working = term.effective_state.as_deref() == Some("working");
                let new_state = extract_effective_state(data);
                let new_status_ms = data.get("status_ms").and_then(|v| v.as_i64());

                if let Some(app) = non_empty_str(data.get("status").and_then(|s| s.get("app"))) {
                    term.agent = Some(app);
                }
                if let Some(ms) = new_status_ms {
                    term.status_ms = Some(ms);
                }
                term.effective_state = new_state;

                let now_is_working = term.effective_state.as_deref() == Some("working");
                if !prev_is_working && now_is_working {
                    term.in_turn = true;
                    signals.push(HerdrTurnSignal::TurnStarted {
                        terminal_id: term.address.clone(),
                        agent_name: term.agent_name(),
                        cwd: term.cwd(),
                        raw_turn: term.turn,
                        timestamp_ms: new_status_ms.unwrap_or(now_ms),
                    });
                }
            }
            "turn" => {
                let Some(addr) = param_terminal.filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                let term = self
                    .terminals
                    .entry(addr.to_string())
                    .or_insert_with(|| LiveTerminal::minimal(addr.to_string()));
                if let Some(turn) = data.get("turn").and_then(|v| v.as_i64()) {
                    term.turn = turn;
                }
                let end_state =
                    non_empty_str(data.get("state")).unwrap_or_else(|| "done".to_string());
                if term.effective_state.as_deref() == Some("working") {
                    term.effective_state = Some(end_state.clone());
                }
                term.in_turn = false;
                signals.push(HerdrTurnSignal::TurnEnded {
                    terminal_id: term.address.clone(),
                    agent_name: term.agent_name(),
                    cwd: term.cwd(),
                    raw_turn: term.turn,
                    end_state,
                    timestamp_ms: now_ms,
                });
            }
            "finished" | "removed" => {
                let Some(addr) = param_terminal.filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                if let Some(term) = self.terminals.get_mut(addr) {
                    if term.in_turn || term.effective_state.as_deref() == Some("working") {
                        let ts = if event_type == "finished" {
                            data.get("finished_ms")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(now_ms)
                        } else {
                            now_ms
                        };
                        signals.push(HerdrTurnSignal::TurnEnded {
                            terminal_id: term.address.clone(),
                            agent_name: term.agent_name(),
                            cwd: term.cwd(),
                            raw_turn: term.turn,
                            end_state: event_type.to_string(),
                            timestamp_ms: ts,
                        });
                    }
                    term.in_turn = false;
                    term.effective_state = None;
                    term.foreground_cwd = None;
                    term.foreground_name = None;
                }
                if event_type == "removed" {
                    self.terminals.remove(addr);
                }
            }
            "lost" => {
                if let Some(addr) = param_terminal.filter(|s| !s.is_empty()) {
                    if let Some(term) = self.terminals.get_mut(addr) {
                        term.foreground_cwd = None;
                        term.foreground_name = None;
                    }
                }
            }
            _ => {}
        }

        signals
    }
}

const RECONNECT_BACKOFF_SECS: [u64; 4] = [1, 2, 5, 15];
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn sleep_with_stop(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(STOP_POLL_INTERVAL));
    }
}

/// Spawn a background listener streaming `hc events --json` (respecting `PX_HC_BIN`)
/// and invoking `on_signal` for every emitted `HerdrTurnSignal`.
pub fn spawn_hc_events_listener<F>(stop: Arc<AtomicBool>, on_signal: F) -> JoinHandle<()>
where
    F: FnMut(HerdrTurnSignal) + Send + 'static,
{
    let hc_bin = std::env::var("PX_HC_BIN").unwrap_or_else(|_| "hc".to_string());
    spawn_hc_events_listener_with_bin(hc_bin, stop, on_signal)
}

fn spawn_hc_events_listener_with_bin<F>(
    hc_bin: String,
    stop: Arc<AtomicBool>,
    mut on_signal: F,
) -> JoinHandle<()>
where
    F: FnMut(HerdrTurnSignal) + Send + 'static,
{
    std::thread::spawn(move || {
        let mut backoff_idx = 0usize;

        while !stop.load(Ordering::Relaxed) {
            let started_at = Instant::now();
            let mut child = match Command::new(&hc_bin)
                .args(["events", "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) if err.kind() == ErrorKind::NotFound => return,
                Err(_) => {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let delay = Duration::from_secs(RECONNECT_BACKOFF_SECS[backoff_idx]);
                    backoff_idx = (backoff_idx + 1).min(RECONNECT_BACKOFF_SECS.len() - 1);
                    sleep_with_stop(&stop, delay);
                    continue;
                }
            };

            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let delay = Duration::from_secs(RECONNECT_BACKOFF_SECS[backoff_idx]);
                backoff_idx = (backoff_idx + 1).min(RECONNECT_BACKOFF_SECS.len() - 1);
                sleep_with_stop(&stop, delay);
                continue;
            };

            let active_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(Some(child)));
            let child_done = Arc::new(AtomicBool::new(false));
            let stopper_child = Arc::clone(&active_child);
            let stopper_done = Arc::clone(&child_done);
            let stopper_stop = Arc::clone(&stop);

            let stopper = std::thread::spawn(move || {
                while !stopper_done.load(Ordering::Relaxed) {
                    if stopper_stop.load(Ordering::Relaxed) {
                        if let Ok(mut guard) = stopper_child.lock() {
                            if let Some(ref mut c) = *guard {
                                let _ = c.kill();
                            }
                        }
                        break;
                    }
                    std::thread::sleep(STOP_POLL_INTERVAL);
                }
            });

            let mut tracker = HerdrEventTracker::new();
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut received_lines = 0usize;

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        received_lines += 1;
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let now_ms = Utc::now().timestamp_millis();
                        for sig in tracker.apply_json_line(&line, now_ms) {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            on_signal(sig);
                        }
                    }
                    Err(_) => break,
                }
            }

            child_done.store(true, Ordering::Relaxed);
            if let Ok(mut guard) = active_child.lock() {
                if let Some(mut c) = guard.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            let _ = stopper.join();

            if stop.load(Ordering::Relaxed) {
                return;
            }

            // Reset backoff if the stream stayed healthy for a while; otherwise back off smoothly.
            if received_lines > 0 && started_at.elapsed() >= Duration::from_secs(5) {
                backoff_idx = 0;
            }
            let delay = Duration::from_secs(RECONNECT_BACKOFF_SECS[backoff_idx]);
            backoff_idx = (backoff_idx + 1).min(RECONNECT_BACKOFF_SECS.len() - 1);
            sleep_with_stop(&stop, delay);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_hc_ls_json_parses_short_and_object_status_formats() {
        let short_json = json!({
            "terminals": [
                {
                    "address": "t7",
                    "name": "auth-worker",
                    "template": "claude-code",
                    "state": "live",
                    "turn": 4,
                    "cwd": "/work/proj",
                    "status": "working",
                    "agent": "claude",
                    "where": "herdr-core / review"
                },
                {
                    "id": "t8",
                    "name": "codex-fix",
                    "template": "codex",
                    "state": "live",
                    "turn": 2,
                    "cwd": "/work/base",
                    "foreground": {
                        "pid": 1234,
                        "name": "codex",
                        "argv": ["codex"],
                        "cwd": "/work/sub"
                    },
                    "status": {
                        "state": "done",
                        "app": "codex-cli"
                    },
                    "labels": {
                        "where": "proj / fix"
                    }
                },
                {
                    "address": "t9",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/work/trust",
                    "argv": ["/usr/local/bin/aider"],
                    "status": null,
                    "records": {
                        "startup/trust": { "state": "blocked", "kind": "permission" }
                    }
                }
            ],
            "hidden_finished": 1
        })
        .to_string();

        let parsed = parse_hc_ls_json(&short_json);
        assert_eq!(parsed.len(), 3);

        assert_eq!(
            parsed[0],
            HerdrTerminalInfo {
                id: "t7".into(),
                name: Some("auth-worker".into()),
                cwd: Some("/work/proj".into()),
                status: Some("working".into()),
                agent: Some("claude".into()),
                template: Some("claude-code".into()),
                turn: 4,
                state: Some("live".into()),
                where_label: Some("herdr-core / review".into()),
            }
        );

        assert_eq!(
            parsed[1],
            HerdrTerminalInfo {
                id: "t8".into(),
                name: Some("codex-fix".into()),
                cwd: Some("/work/sub".into()),
                status: Some("done".into()),
                agent: Some("codex-cli".into()),
                template: Some("codex".into()),
                turn: 2,
                state: Some("live".into()),
                where_label: Some("proj / fix".into()),
            }
        );

        assert_eq!(
            parsed[2],
            HerdrTerminalInfo {
                id: "t9".into(),
                name: None,
                cwd: Some("/work/trust".into()),
                status: Some("blocked".into()),
                agent: Some("aider".into()),
                template: None,
                turn: 0,
                state: Some("live".into()),
                where_label: None,
            }
        );
    }

    #[test]
    fn tracker_initial_snapshot_seeds_without_emitting_false_signals() {
        let mut tracker = HerdrEventTracker::new();
        let snapshot = json!({
            "seq": 10,
            "terminals": [
                {
                    "address": "t1",
                    "name": "worker-1",
                    "template": "claude",
                    "state": "live",
                    "turn": 2,
                    "cwd": "/repo/root",
                    "foreground": { "pid": 99, "name": "claude", "argv": ["claude"], "cwd": "/repo/ws1" },
                    "status": { "state": "working", "app": "claude-code" },
                    "status_ms": 1000
                },
                {
                    "address": "t2",
                    "name": "idle-shell",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/repo/ws2",
                    "argv": ["/bin/zsh"],
                    "status": { "state": "idle", "app": "" },
                    "status_ms": 1000
                },
                {
                    "address": "vps/t7",
                    "name": "remote-worker",
                    "state": "live",
                    "turn": 5,
                    "cwd": "/remote/ws",
                    "status": { "state": "working", "app": "claude-code" },
                    "status_ms": 1000
                }
            ]
        })
        .to_string();

        // Snapshot never emits synthetic TurnStarted/TurnEnded
        let sigs = tracker.apply_json_line(&snapshot, 1500);
        assert!(sigs.is_empty());
        assert_eq!(tracker.terminal_count(), 2);
        assert_eq!(tracker.effective_state("t1"), Some("working"));
        assert_eq!(tracker.effective_state("t2"), Some("idle"));
        assert_eq!(tracker.effective_state("vps/t7"), None);

        // Because t1 was seeded as working, when its turn completes we get TurnEnded
        let turn_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 11,
                "type": "turn",
                "terminal": "t1",
                "data": { "turn": 3, "state": "done" }
            }
        })
        .to_string();
        let sigs = tracker.apply_json_line(&turn_ev, 2500);
        assert_eq!(
            sigs,
            vec![HerdrTurnSignal::TurnEnded {
                terminal_id: "t1".into(),
                agent_name: "claude-code".into(),
                cwd: "/repo/ws1".into(),
                raw_turn: 3,
                end_state: "done".into(),
                timestamp_ms: 2500,
            }]
        );
    }

    #[test]
    fn tracker_foreground_then_status_working_then_turn_ended() {
        let mut tracker = HerdrEventTracker::new();
        let snapshot = json!({
            "seq": 1,
            "terminals": [
                {
                    "address": "t3",
                    "name": "dev-shell",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/home/dev",
                    "argv": ["/bin/zsh"],
                    "status": null
                }
            ]
        })
        .to_string();
        assert!(tracker.apply_json_line(&snapshot, 1000).is_empty());

        // Foreground cwd & process updates before the turn starts
        let fg_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 2,
                "type": "foreground",
                "terminal": "t3",
                "data": { "pid": 4321, "name": "codex", "argv": ["codex"], "cwd": "/work/game-client" }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&fg_ev, 1100).is_empty());

        // Transition non-working -> working emits TurnStarted with updated cwd & agent
        let working_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 3,
                "type": "status",
                "terminal": "t3",
                "data": {
                    "status": { "state": "working", "app": "codex" },
                    "records": {},
                    "reported": true,
                    "status_ms": 1200
                }
            }
        })
        .to_string();
        assert_eq!(
            tracker.apply_json_line(&working_ev, 1250),
            vec![HerdrTurnSignal::TurnStarted {
                terminal_id: "t3".into(),
                agent_name: "codex".into(),
                cwd: "/work/game-client".into(),
                raw_turn: 0,
                timestamp_ms: 1200,
            }]
        );

        // Repeated working status must NOT emit duplicate TurnStarted
        assert!(tracker.apply_json_line(&working_ev, 1300).is_empty());

        // Status -> done followed by turn event emits TurnEnded
        let done_status_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 4,
                "type": "status",
                "terminal": "t3",
                "data": {
                    "status": { "state": "done", "app": "codex" },
                    "records": {},
                    "reported": true,
                    "status_ms": 2000
                }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&done_status_ev, 2000).is_empty());

        let turn_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 5,
                "type": "turn",
                "terminal": "t3",
                "data": { "turn": 1, "state": "done" }
            }
        })
        .to_string();
        assert_eq!(
            tracker.apply_json_line(&turn_ev, 2010),
            vec![HerdrTurnSignal::TurnEnded {
                terminal_id: "t3".into(),
                agent_name: "codex".into(),
                cwd: "/work/game-client".into(),
                raw_turn: 1,
                end_state: "done".into(),
                timestamp_ms: 2010,
            }]
        );
    }

    #[test]
    fn tracker_handles_records_blocked_child_state() {
        let mut tracker = HerdrEventTracker::new();
        let created = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 1,
                "type": "created",
                "terminal": "t4",
                "data": {
                    "address": "t4",
                    "template": "claude",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/work/proj",
                    "status": null,
                    "records": {
                        "startup/trust": { "state": "blocked", "kind": "permission" }
                    }
                }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&created, 1000).is_empty());
        assert_eq!(tracker.effective_state("t4"), Some("blocked"));

        // Child error without root does NOT set blocked
        let child_error = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 2,
                "type": "status",
                "terminal": "t4",
                "data": {
                    "status": null,
                    "records": { "sub": { "state": "error" } },
                    "reported": true,
                    "status_ms": 1100
                }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&child_error, 1100).is_empty());
        assert_eq!(tracker.effective_state("t4"), None);

        // Child blocked restores effective_state == "blocked"
        let child_blocked = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 3,
                "type": "status",
                "terminal": "t4",
                "data": {
                    "status": null,
                    "records": { "startup/trust": { "state": "blocked" } },
                    "reported": true,
                    "status_ms": 1200
                }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&child_blocked, 1200).is_empty());
        assert_eq!(tracker.effective_state("t4"), Some("blocked"));

        // Root working overrides blocked child and emits TurnStarted
        let root_working = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 4,
                "type": "status",
                "terminal": "t4",
                "data": {
                    "status": { "state": "working", "app": "claude-code" },
                    "records": { "startup/trust": { "state": "blocked" } },
                    "reported": true,
                    "status_ms": 1300
                }
            }
        })
        .to_string();
        let sigs = tracker.apply_json_line(&root_working, 1300);
        assert_eq!(tracker.effective_state("t4"), Some("working"));
        assert_eq!(
            sigs,
            vec![HerdrTurnSignal::TurnStarted {
                terminal_id: "t4".into(),
                agent_name: "claude-code".into(),
                cwd: "/work/proj".into(),
                raw_turn: 0,
                timestamp_ms: 1300,
            }]
        );
    }

    #[test]
    fn tracker_missed_snapshot_resync_replaces_state_cleanly() {
        let mut tracker = HerdrEventTracker::new();
        let init = json!({
            "seq": 1,
            "terminals": [
                { "address": "t1", "state": "live", "turn": 0, "cwd": "/old" }
            ]
        })
        .to_string();
        tracker.apply_json_line(&init, 100);
        assert_eq!(tracker.terminal_count(), 1);

        let missed = json!({
            "jsonrpc": "2.0",
            "method": "missed",
            "params": {
                "seq": 57,
                "terminals": [
                    {
                        "address": "t2",
                        "template": "claude",
                        "state": "live",
                        "turn": 3,
                        "cwd": "/new",
                        "status": { "state": "idle", "app": "claude-code" }
                    },
                    {
                        "address": "vps/t9",
                        "state": "live",
                        "turn": 1,
                        "cwd": "/remote"
                    }
                ]
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&missed, 200).is_empty());
        assert_eq!(tracker.terminal_count(), 1);
        assert_eq!(tracker.effective_state("t1"), None);
        assert_eq!(tracker.effective_state("t2"), Some("idle"));
        assert_eq!(tracker.effective_state("vps/t9"), None);
    }

    #[test]
    fn tracker_finished_while_working_emits_turn_ended_once() {
        let mut tracker = HerdrEventTracker::new();
        let created_working = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 1,
                "type": "created",
                "terminal": "t5",
                "data": {
                    "address": "t5",
                    "template": "claude",
                    "state": "live",
                    "turn": 1,
                    "cwd": "/work/ws",
                    "status": { "state": "working", "app": "claude-code" },
                    "status_ms": 5000
                }
            }
        })
        .to_string();
        let started = tracker.apply_json_line(&created_working, 5000);
        assert_eq!(
            started,
            vec![HerdrTurnSignal::TurnStarted {
                terminal_id: "t5".into(),
                agent_name: "claude-code".into(),
                cwd: "/work/ws".into(),
                raw_turn: 1,
                timestamp_ms: 5000,
            }]
        );

        let finished = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 2,
                "type": "finished",
                "terminal": "t5",
                "data": { "reason": "exited", "exit_code": 0, "signal": null, "finished_ms": 6000 }
            }
        })
        .to_string();
        let ended = tracker.apply_json_line(&finished, 6100);
        assert_eq!(
            ended,
            vec![HerdrTurnSignal::TurnEnded {
                terminal_id: "t5".into(),
                agent_name: "claude-code".into(),
                cwd: "/work/ws".into(),
                raw_turn: 1,
                end_state: "finished".into(),
                timestamp_ms: 6000,
            }]
        );

        // Subsequent removed event after already-ended turn must not emit a duplicate TurnEnded
        let removed = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 3,
                "type": "removed",
                "terminal": "t5",
                "data": {}
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&removed, 6200).is_empty());
        assert_eq!(tracker.terminal_count(), 0);
    }

    #[test]
    fn tracker_ignores_remote_terminals_across_all_events() {
        let mut tracker = HerdrEventTracker::new();

        let lines = [
            json!({
                "seq": 1,
                "terminals": [
                    { "address": "vps/t7", "state": "live", "turn": 0, "cwd": "/srv/repo" }
                ]
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "event",
                "params": {
                    "seq": 2,
                    "type": "created",
                    "terminal": "vps/t7",
                    "data": {
                        "address": "vps/t7",
                        "state": "live",
                        "turn": 0,
                        "cwd": "/srv/repo",
                        "status": { "state": "working", "app": "claude-code" }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "event",
                "params": {
                    "seq": 3,
                    "type": "status",
                    "terminal": "vps/t7",
                    "data": {
                        "status": { "state": "working", "app": "claude-code" },
                        "records": {},
                        "reported": true,
                        "status_ms": 1000
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "event",
                "params": {
                    "seq": 4,
                    "type": "turn",
                    "terminal": "vps/t7",
                    "data": { "turn": 1, "state": "done" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "event",
                "params": {
                    "seq": 5,
                    "type": "finished",
                    "terminal": "vps/t7",
                    "data": { "reason": "exited", "exit_code": 0, "signal": null, "finished_ms": 2000 }
                }
            }),
        ];

        for line in &lines {
            assert!(tracker.apply_json_line(&line.to_string(), 1500).is_empty());
        }
        assert_eq!(tracker.terminal_count(), 0);
    }

    #[test]
    fn tracker_reset_turn_null_state_defaults_to_done_and_dedups_finished() {
        let mut tracker = HerdrEventTracker::new();
        let created = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 1,
                "type": "restarted",
                "terminal": "t6",
                "data": {
                    "address": "t6",
                    "template": "claude",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/work/ws",
                    "status": { "state": "working", "app": "claude-code" },
                    "status_ms": 1000
                }
            }
        })
        .to_string();
        assert_eq!(
            tracker.apply_json_line(&created, 1000),
            vec![HerdrTurnSignal::TurnStarted {
                terminal_id: "t6".into(),
                agent_name: "claude-code".into(),
                cwd: "/work/ws".into(),
                raw_turn: 0,
                timestamp_ms: 1000,
            }]
        );

        // Real herdr-core record_finish emits status(null), then turn(1, null), then finished
        let status_clear = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 2,
                "type": "status",
                "terminal": "t6",
                "data": { "status": null, "records": {}, "reported": true, "status_ms": 2000 }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&status_clear, 2000).is_empty());

        let turn_null_state = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 3,
                "type": "turn",
                "terminal": "t6",
                "data": { "turn": 1, "state": null }
            }
        })
        .to_string();
        assert_eq!(
            tracker.apply_json_line(&turn_null_state, 2010),
            vec![HerdrTurnSignal::TurnEnded {
                terminal_id: "t6".into(),
                agent_name: "claude-code".into(),
                cwd: "/work/ws".into(),
                raw_turn: 1,
                end_state: "done".into(),
                timestamp_ms: 2010,
            }]
        );

        let finished = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 4,
                "type": "finished",
                "terminal": "t6",
                "data": { "reason": "exited", "exit_code": 0, "signal": null, "finished_ms": 2020 }
            }
        })
        .to_string();
        assert!(tracker.apply_json_line(&finished, 2020).is_empty());
    }

    #[test]
    fn tracker_removed_while_working_emits_turn_ended_with_removed() {
        let mut tracker = HerdrEventTracker::new();
        let created = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 1,
                "type": "created",
                "terminal": "t11",
                "data": {
                    "address": "t11",
                    "name": "ephemeral",
                    "state": "live",
                    "turn": 0,
                    "cwd": "/work/tmp",
                    "status": { "state": "working", "app": "codex" },
                    "status_ms": 3000
                }
            }
        })
        .to_string();
        assert_eq!(tracker.apply_json_line(&created, 3000).len(), 1);

        let removed = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": 2,
                "type": "removed",
                "terminal": "t11",
                "data": {}
            }
        })
        .to_string();
        assert_eq!(
            tracker.apply_json_line(&removed, 3500),
            vec![HerdrTurnSignal::TurnEnded {
                terminal_id: "t11".into(),
                agent_name: "codex".into(),
                cwd: "/work/tmp".into(),
                raw_turn: 0,
                end_state: "removed".into(),
                timestamp_ms: 3500,
            }]
        );
        assert_eq!(tracker.terminal_count(), 0);
    }

    #[test]
    fn listener_exits_gracefully_when_hc_binary_missing() {
        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);

        let handle = spawn_hc_events_listener_with_bin(
            "nonexistent-hc-binary-for-unit-test-9f8e7d".to_string(),
            stop,
            move |sig| {
                sink.lock().unwrap().push(sig);
            },
        );
        handle.join().expect("listener thread should exit cleanly");
        assert!(received.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn listener_streams_signals_and_kills_child_on_stop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake-hc.sh");
        let body = r#"#!/bin/sh
echo '{"seq":1,"terminals":[{"address":"t1","state":"live","turn":0,"cwd":"/work/repo","status":null}]}'
echo '{"jsonrpc":"2.0","method":"event","params":{"seq":2,"type":"status","terminal":"t1","data":{"status":{"state":"working","app":"claude-code"},"records":{},"reported":true,"status_ms":1000}}}'
echo '{"jsonrpc":"2.0","method":"event","params":{"seq":3,"type":"turn","terminal":"t1","data":{"turn":1,"state":"done"}}}'
exec sleep 30
"#;
        std::fs::write(&script, body).expect("write script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);

        let handle = spawn_hc_events_listener_with_bin(
            script.to_string_lossy().into_owned(),
            Arc::clone(&stop),
            move |sig| {
                sink.lock().unwrap().push(sig);
            },
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if received.lock().unwrap().len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let stop_started = Instant::now();
        stop.store(true, Ordering::Relaxed);
        handle.join().expect("listener should stop cleanly");
        assert!(
            stop_started.elapsed() < Duration::from_secs(3),
            "listener should promptly kill child and exit when stop becomes true"
        );

        let sigs = received.lock().unwrap();
        assert_eq!(sigs.len(), 2);
        assert!(matches!(
            &sigs[0],
            HerdrTurnSignal::TurnStarted {
                terminal_id,
                agent_name,
                cwd,
                raw_turn: 0,
                timestamp_ms: 1000,
            } if terminal_id == "t1" && agent_name == "claude-code" && cwd == "/work/repo"
        ));
        assert!(matches!(
            &sigs[1],
            HerdrTurnSignal::TurnEnded {
                terminal_id,
                agent_name,
                cwd,
                raw_turn: 1,
                end_state,
                ..
            } if terminal_id == "t1" && agent_name == "claude-code" && cwd == "/work/repo" && end_state == "done"
        ));
    }
}
