use crate::config::path_is_under;
use crate::p4::models::OpenedFile;
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const INIT_SQL: &str = include_str!("../../migrations/001_init.sql");
const SCHEMA_VERSION: i64 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub p4client: String,
    pub p4port: String,
    pub p4user: String,
    pub stream_or_depot: String,
    pub role: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub herdr_ref: Option<String>,
    pub workspace_id: String,
    pub agent_name: String,
    pub task_key: Option<String>,
    pub state: String,
    pub active_cl: Option<i64>,
    pub started_at: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangelistRecord {
    pub cl_number: i64,
    pub workspace_id: String,
    pub session_id: Option<String>,
    pub task_key: Option<String>,
    #[serde(default)]
    pub kind: String,
    pub status: String,
    pub description: String,
    pub shelved: bool,
    pub shelved_count: i64,
    pub opened_count: i64,
    pub updated_at: String,
}

/// Resolve the effective classification (`"work"` or `"review"`) for a changelist.
///
/// Priority:
/// 1. Explicit `explicit_kind` (`"review"` -> `"review"`, `"work"` -> `"work"`).
/// 2. Automatic Perforce conventions (case-insensitive):
///    - `task_key` starting with `"review"` or containing `"review-"`
///    - `description` containing `#review`, `[review]`, `review:` (at start of line or after whitespace),
///      `review handoff`, or `unshelved from`
/// 3. Workspace role fallback: `"reviewer"` -> `"review"`, otherwise `"work"`.
pub fn effective_cl_kind(
    explicit_kind: &str,
    description: &str,
    task_key: Option<&str>,
    ws_role: &str,
) -> &'static str {
    let trimmed = explicit_kind.trim();
    if trimmed.eq_ignore_ascii_case("review") {
        return "review";
    }
    if trimmed.eq_ignore_ascii_case("work") {
        return "work";
    }

    if let Some(tk) = task_key {
        let tk_lower = tk.trim().to_ascii_lowercase();
        if tk_lower.starts_with("review") || tk_lower.contains("review-") {
            return "review";
        }
    }

    if !description.is_empty() {
        let desc_lower = description.to_ascii_lowercase();
        if desc_lower.contains("#review")
            || desc_lower.contains("[review]")
            || desc_lower.contains("review handoff")
            || desc_lower.contains("unshelved from")
            || desc_lower
                .lines()
                .any(|line| line.split_whitespace().any(|tok| tok.starts_with("review:")))
        {
            return "review";
        }
    }

    if ws_role.trim().eq_ignore_ascii_case("reviewer") {
        "review"
    } else {
        "work"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlapEvent {
    pub id: i64,
    pub depot_path: String,
    pub primary_client: String,
    pub conflicting_client: String,
    pub conflict_type: String,
    pub details: String,
    pub detected_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedOpenedFile {
    pub depot_path: String,
    pub p4client: String,
    pub p4user: String,
    pub action: String,
    pub cl_number: String,
    pub file_type: String,
    pub have_rev: Option<i64>,
    pub head_rev: Option<i64>,
    pub our_lock: bool,
    pub other_lock: bool,
    pub exclusive: bool,
    pub unresolved: bool,
    pub local_path: Option<String>,
    #[serde(default)]
    pub client_file: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyApproval {
    pub id: String,
    pub command_fingerprint: String,
    pub command_preview: String,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_name: Option<String>,
    pub reason: String,
    pub status: String,
    pub note: Option<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: i64,
    pub timestamp: String,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub actor: String,
    pub command: String,
    pub tier: String,
    pub decision: String,
    pub details: String,
    pub prev_hash: String,
    pub event_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepotRevBlobRecord {
    pub depot_path: String,
    pub have_rev: i64,
    pub blob_sha: Option<String>,
    pub is_binary: bool,
    pub byte_len: i64,
    pub fetched_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRevisionRecord {
    pub id: i64,
    pub workspace_id: String,
    pub depot_path: Option<String>,
    pub rel_path: String,
    pub local_path: String,
    pub blob_sha: Option<String>,
    pub existed: bool,
    pub is_binary: bool,
    pub mtime_ms: i64,
    pub byte_len: i64,
    pub observed_at_ms: i64,
    pub terminal_id: Option<String>,
    pub turn_num: Option<i64>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTurnRecord {
    pub id: i64,
    pub terminal_id: String,
    pub agent_name: String,
    pub workspace_id: Option<String>,
    pub raw_turn_start: i64,
    pub raw_turn_end: Option<i64>,
    pub logical_turn: i64,
    pub status: String,
    pub end_state: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFileBaselineRecord {
    pub turn_id: i64,
    pub rel_path: String,
    pub depot_path: Option<String>,
    pub local_path: String,
    pub baseline_sha: Option<String>,
    pub existed: bool,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed creating DB dir {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed opening SQLite DB at {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn begin_immediate(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }

    fn migrate(&self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            self.conn.execute_batch(INIT_SQL)?;
            // Safe forward migration for existing DBs created before client_file was added
            let mut stmt = self
                .conn
                .prepare("PRAGMA table_info(opened_files_cache)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.iter().any(|c| c == "client_file") {
                self.conn.execute(
                    "ALTER TABLE opened_files_cache ADD COLUMN client_file TEXT",
                    [],
                )?;
            }
            // Safe forward migration for existing DBs created before changelists.kind was added
            let mut cl_stmt = self.conn.prepare("PRAGMA table_info(changelists)")?;
            let cl_cols: Vec<String> = cl_stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cl_cols.iter().any(|c| c == "kind") {
                self.conn.execute(
                    "ALTER TABLE changelists ADD COLUMN kind TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }
        Ok(())
    }

    pub fn upsert_workspace(&self, ws: &WorkspaceRecord) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO workspaces (id, name, root_path, p4client, p4port, p4user, stream_or_depot, role, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               root_path = excluded.root_path,
               p4client = excluded.p4client,
               p4port = excluded.p4port,
               p4user = excluded.p4user,
               stream_or_depot = excluded.stream_or_depot,
               role = excluded.role,
               updated_at = excluded.updated_at",
            params![
                ws.id,
                ws.name,
                ws.root_path,
                ws.p4client,
                ws.p4port,
                ws.p4user,
                ws.stream_or_depot,
                ws.role,
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, root_path, p4client, p4port, p4user, stream_or_depot, role, updated_at
             FROM workspaces ORDER BY role DESC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(WorkspaceRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                root_path: r.get(2)?,
                p4client: r.get(3)?,
                p4port: r.get(4)?,
                p4user: r.get(5)?,
                stream_or_depot: r.get(6)?,
                role: r.get(7)?,
                updated_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_workspace_by_id_or_name(&self, key: &str) -> Result<Option<WorkspaceRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, root_path, p4client, p4port, p4user, stream_or_depot, role, updated_at
             FROM workspaces WHERE id = ?1 OR name = ?1 OR p4client = ?1 LIMIT 1",
        )?;
        let rec = stmt
            .query_row(params![key], |r| {
                Ok(WorkspaceRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    root_path: r.get(2)?,
                    p4client: r.get(3)?,
                    p4port: r.get(4)?,
                    p4user: r.get(5)?,
                    stream_or_depot: r.get(6)?,
                    role: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            })
            .optional()?;
        Ok(rec)
    }

    pub fn find_workspace_for_cwd(&self, cwd: &str) -> Result<Option<WorkspaceRecord>> {
        let all = self.list_workspaces()?;
        // Pick deepest matching root_path
        let mut best: Option<WorkspaceRecord> = None;
        for ws in all {
            if path_is_under(cwd, &ws.root_path) {
                let replace = match &best {
                    None => true,
                    Some(prev) => ws.root_path.len() > prev.root_path.len(),
                };
                if replace {
                    best = Some(ws);
                }
            }
        }
        Ok(best)
    }

    pub fn upsert_session(&self, s: &SessionRecord) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO sessions (session_id, herdr_ref, workspace_id, agent_name, task_key, state, active_cl, started_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(session_id) DO UPDATE SET
               herdr_ref = COALESCE(excluded.herdr_ref, sessions.herdr_ref),
               workspace_id = excluded.workspace_id,
               agent_name = excluded.agent_name,
               task_key = COALESCE(excluded.task_key, sessions.task_key),
               state = excluded.state,
               active_cl = COALESCE(excluded.active_cl, sessions.active_cl),
               last_seen_at = excluded.last_seen_at",
            params![
                s.session_id,
                s.herdr_ref,
                s.workspace_id,
                s.agent_name,
                s.task_key,
                s.state,
                s.active_cl,
                if s.started_at.is_empty() { &now } else { &s.started_at },
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, herdr_ref, workspace_id, agent_name, task_key, state, active_cl, started_at, last_seen_at
             FROM sessions ORDER BY last_seen_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionRecord {
                session_id: r.get(0)?,
                herdr_ref: r.get(1)?,
                workspace_id: r.get(2)?,
                agent_name: r.get(3)?,
                task_key: r.get(4)?,
                state: r.get(5)?,
                active_cl: r.get(6)?,
                started_at: r.get(7)?,
                last_seen_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Find an existing pending CL claimed for `(workspace_id, task_key)` or `(workspace_id, session_id)`.
    pub fn find_claimed_cl(
        &self,
        workspace_id: &str,
        session_id: Option<&str>,
        task_key: Option<&str>,
    ) -> Result<Option<ChangelistRecord>> {
        if let Some(tk) = task_key {
            let mut stmt = self.conn.prepare(
                "SELECT cl_number, workspace_id, session_id, task_key, kind, status, description, shelved, shelved_count, opened_count, updated_at
                 FROM changelists
                 WHERE workspace_id = ?1 AND task_key = ?2 AND status = 'pending'
                 ORDER BY updated_at DESC LIMIT 1",
            )?;
            if let Some(rec) = stmt
                .query_row(params![workspace_id, tk], row_to_cl)
                .optional()?
            {
                return Ok(Some(rec));
            }
        }
        if let Some(sid) = session_id {
            let mut stmt = self.conn.prepare(
                "SELECT cl_number, workspace_id, session_id, task_key, kind, status, description, shelved, shelved_count, opened_count, updated_at
                 FROM changelists
                 WHERE workspace_id = ?1 AND session_id = ?2 AND status = 'pending'
                 ORDER BY updated_at DESC LIMIT 1",
            )?;
            if let Some(rec) = stmt
                .query_row(params![workspace_id, sid], row_to_cl)
                .optional()?
            {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }

    pub fn upsert_changelist(&self, cl: &ChangelistRecord) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO changelists (cl_number, workspace_id, session_id, task_key, kind, status, description, shelved, shelved_count, opened_count, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(cl_number) DO UPDATE SET
               workspace_id = excluded.workspace_id,
               session_id = COALESCE(excluded.session_id, changelists.session_id),
               task_key = COALESCE(excluded.task_key, changelists.task_key),
               kind = CASE WHEN excluded.kind != '' THEN excluded.kind ELSE changelists.kind END,
               status = excluded.status,
               description = excluded.description,
               shelved = excluded.shelved,
               shelved_count = excluded.shelved_count,
               opened_count = excluded.opened_count,
               updated_at = excluded.updated_at",
            params![
                cl.cl_number,
                cl.workspace_id,
                cl.session_id,
                cl.task_key,
                cl.kind,
                cl.status,
                cl.description,
                if cl.shelved { 1 } else { 0 },
                cl.shelved_count,
                cl.opened_count,
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_changelists(&self, workspace_id: Option<&str>) -> Result<Vec<ChangelistRecord>> {
        let mut out = Vec::new();
        if let Some(ws_id) = workspace_id {
            let mut stmt = self.conn.prepare(
                "SELECT cl_number, workspace_id, session_id, task_key, kind, status, description, shelved, shelved_count, opened_count, updated_at
                 FROM changelists WHERE workspace_id = ?1 ORDER BY cl_number DESC",
            )?;
            let rows = stmt.query_map(params![ws_id], row_to_cl)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT cl_number, workspace_id, session_id, task_key, kind, status, description, shelved, shelved_count, opened_count, updated_at
                 FROM changelists ORDER BY cl_number DESC",
            )?;
            let rows = stmt.query_map([], row_to_cl)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn replace_opened_files_for_client(
        &self,
        p4client: &str,
        files: &[OpenedFile],
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM opened_files_cache WHERE p4client = ?1",
            params![p4client],
        )?;
        for f in files {
            tx.execute(
                "INSERT INTO opened_files_cache (
                    depot_path, p4client, p4user, action, cl_number, file_type,
                    have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    f.depot_file,
                    if f.client.is_empty() { p4client } else { &f.client },
                    f.user,
                    f.action,
                    f.change,
                    f.file_type,
                    f.have_rev,
                    f.head_rev,
                    if f.our_lock { 1 } else { 0 },
                    if f.other_lock { 1 } else { 0 },
                    if f.exclusive { 1 } else { 0 },
                    if f.unresolved { 1 } else { 0 },
                    f.local_path,
                    f.client_file,
                    now
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_cached_opened_files(&self, p4client: Option<&str>) -> Result<Vec<CachedOpenedFile>> {
        let mut out = Vec::new();
        if let Some(c) = p4client {
            let mut stmt = self.conn.prepare(
                "SELECT depot_path, p4client, p4user, action, cl_number, file_type,
                        have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 FROM opened_files_cache WHERE p4client = ?1 ORDER BY cl_number ASC, depot_path ASC",
            )?;
            let rows = stmt.query_map(params![c], row_to_cached_opened)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT depot_path, p4client, p4user, action, cl_number, file_type,
                        have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 FROM opened_files_cache ORDER BY p4client ASC, cl_number ASC, depot_path ASC",
            )?;
            let rows = stmt.query_map([], row_to_cached_opened)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Detect files currently cached as open in OTHER registered local workspaces.
    pub fn find_local_cached_overlaps(
        &self,
        primary_client: &str,
        depot_paths: &[String],
    ) -> Result<Vec<CachedOpenedFile>> {
        let all = self.list_cached_opened_files(None)?;
        let mut hits = Vec::new();
        for f in all {
            if f.p4client.eq_ignore_ascii_case(primary_client) {
                continue;
            }
            if depot_paths.is_empty()
                || depot_paths
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&f.depot_path) || depot_path_matches(p, &f.depot_path))
            {
                hits.push(f);
            }
        }
        Ok(hits)
    }

    pub fn record_overlap_event(
        &self,
        depot_path: &str,
        primary_client: &str,
        conflicting_client: &str,
        conflict_type: &str,
        details: &str,
    ) -> Result<i64> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM overlap_events
                 WHERE depot_path = ?1 AND primary_client = ?2 AND conflicting_client = ?3
                   AND conflict_type = ?4 AND resolved_at IS NULL
                 LIMIT 1",
                params![depot_path, primary_client, conflicting_client, conflict_type],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            self.conn.execute(
                "UPDATE overlap_events SET details = ?1 WHERE id = ?2",
                params![details, id],
            )?;
            return Ok(id);
        }
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO overlap_events (depot_path, primary_client, conflicting_client, conflict_type, details, detected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![depot_path, primary_client, conflicting_client, conflict_type, details, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_active_overlaps(&self) -> Result<Vec<OverlapEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, depot_path, primary_client, conflicting_client, conflict_type, details, detected_at, resolved_at
             FROM overlap_events WHERE resolved_at IS NULL ORDER BY detected_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(OverlapEvent {
                id: r.get(0)?,
                depot_path: r.get(1)?,
                primary_client: r.get(2)?,
                conflicting_client: r.get(3)?,
                conflict_type: r.get(4)?,
                details: r.get(5)?,
                detected_at: r.get(6)?,
                resolved_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn resolve_stale_overlaps(&self, active_keys: &[(String, String, String, String)]) -> Result<usize> {
        let current = self.list_active_overlaps()?;
        let now = Utc::now().to_rfc3339();
        let mut resolved = 0usize;
        for ev in current {
            let still_active = active_keys.iter().any(|(d, p, c, t)| {
                d == &ev.depot_path
                    && p == &ev.primary_client
                    && c == &ev.conflicting_client
                    && t == &ev.conflict_type
            });
            if !still_active {
                self.conn.execute(
                    "UPDATE overlap_events SET resolved_at = ?1 WHERE id = ?2",
                    params![now, ev.id],
                )?;
                resolved += 1;
            }
        }
        Ok(resolved)
    }

    /// Recompute cross-workspace overlaps across all cached local workspaces.
    /// Reviewer workspaces and changelists effectively classified as `"review"` are excluded
    /// from worker-vs-worker collision alerts.
    pub fn recompute_local_overlaps(&self) -> Result<Vec<OverlapEvent>> {
        let workspaces = self.list_workspaces()?;
        let ws_by_client: std::collections::HashMap<String, WorkspaceRecord> = workspaces
            .into_iter()
            .map(|w| (w.p4client.to_ascii_lowercase(), w))
            .collect();

        let cls = self.list_changelists(None)?;
        let cl_by_ws_num: std::collections::HashMap<(String, String), ChangelistRecord> = cls
            .into_iter()
            .map(|c| ((c.workspace_id.clone(), c.cl_number.to_string()), c))
            .collect();

        let files = self.list_cached_opened_files(None)?;
        let mut by_depot: std::collections::BTreeMap<String, Vec<CachedOpenedFile>> =
            std::collections::BTreeMap::new();
        for f in files {
            if let Some(ws) = ws_by_client.get(&f.p4client.to_ascii_lowercase()) {
                if ws.role.eq_ignore_ascii_case("reviewer") {
                    continue;
                }
                let kind = match cl_by_ws_num.get(&(ws.id.clone(), f.cl_number.clone())) {
                    Some(cl) => effective_cl_kind(
                        &cl.kind,
                        &cl.description,
                        cl.task_key.as_deref(),
                        &ws.role,
                    ),
                    None => effective_cl_kind("", "", None, &ws.role),
                };
                if kind == "review" {
                    continue;
                }
            }
            by_depot
                .entry(f.depot_path.clone())
                .or_default()
                .push(f);
        }

        let mut active_keys = Vec::new();
        for (depot, entries) in by_depot {
            if entries.len() < 2 {
                // Also record exclusive/other locks if observed on a single entry
                for e in &entries {
                    if e.other_lock {
                        let ctype = if e.exclusive {
                            "exclusive_lock"
                        } else {
                            "server_lock"
                        };
                        let details = format!("{} locked by another user/client", e.depot_path);
                        self.record_overlap_event(
                            &depot,
                            &e.p4client,
                            "external",
                            ctype,
                            &details,
                        )?;
                        active_keys.push((
                            depot.clone(),
                            e.p4client.clone(),
                            "external".to_string(),
                            ctype.to_string(),
                        ));
                    }
                }
                continue;
            }
            for i in 0..entries.len() {
                for j in (i + 1)..entries.len() {
                    let a = &entries[i];
                    let b = &entries[j];
                    let ctype = if a.exclusive || b.exclusive || a.our_lock || b.our_lock {
                        "exclusive_lock"
                    } else {
                        "local_edit_overlap"
                    };
                    let details = format!(
                        "{} (CL {}, {}) <-> {} (CL {}, {})",
                        a.p4client, a.cl_number, a.action, b.p4client, b.cl_number, b.action
                    );
                    self.record_overlap_event(&depot, &a.p4client, &b.p4client, ctype, &details)?;
                    active_keys.push((
                        depot.clone(),
                        a.p4client.clone(),
                        b.p4client.clone(),
                        ctype.to_string(),
                    ));
                }
            }
        }
        self.resolve_stale_overlaps(&active_keys)?;
        self.list_active_overlaps()
    }

    // --- Policy Approval Queue (inspired by agent-sidecar) ---

    pub fn create_approval_request(
        &self,
        command_fingerprint: &str,
        command_preview: &str,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
        agent_name: Option<&str>,
        reason: &str,
    ) -> Result<PolicyApproval> {
        // Reuse existing pending request for identical fingerprint
        if let Some(existing) = self.find_approval_by_fingerprint(command_fingerprint, "pending")? {
            return Ok(existing);
        }
        let now = Utc::now().to_rfc3339();
        let mut hasher = Sha256::new();
        hasher.update(command_fingerprint.as_bytes());
        hasher.update(now.as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        let id = digest[..8].to_string();

        self.conn.execute(
            "INSERT INTO policy_approvals (id, command_fingerprint, command_preview, workspace_id, session_id, agent_name, reason, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
            params![
                id,
                command_fingerprint,
                command_preview,
                workspace_id,
                session_id,
                agent_name,
                reason,
                now
            ],
        )?;
        Ok(PolicyApproval {
            id,
            command_fingerprint: command_fingerprint.to_string(),
            command_preview: command_preview.to_string(),
            workspace_id: workspace_id.map(str::to_string),
            session_id: session_id.map(str::to_string),
            agent_name: agent_name.map(str::to_string),
            reason: reason.to_string(),
            status: "pending".to_string(),
            note: None,
            created_at: now,
            decided_at: None,
        })
    }

    pub fn find_approval_by_fingerprint(
        &self,
        fingerprint: &str,
        status: &str,
    ) -> Result<Option<PolicyApproval>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, command_fingerprint, command_preview, workspace_id, session_id, agent_name, reason, status, note, created_at, decided_at
             FROM policy_approvals WHERE command_fingerprint = ?1 AND status = ?2 ORDER BY created_at DESC LIMIT 1",
        )?;
        let rec = stmt
            .query_row(params![fingerprint, status], row_to_approval)
            .optional()?;
        Ok(rec)
    }

    pub fn consume_approved_request(&self, fingerprint: &str) -> Result<Option<PolicyApproval>> {
        if let Some(app) = self.find_approval_by_fingerprint(fingerprint, "approved")? {
            let now = Utc::now().to_rfc3339();
            self.conn.execute(
                "UPDATE policy_approvals SET status = 'consumed', decided_at = COALESCE(decided_at, ?1) WHERE id = ?2",
                params![now, app.id],
            )?;
            return Ok(Some(app));
        }
        Ok(None)
    }

    pub fn decide_approval(&self, id: &str, approve: bool, note: Option<&str>) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let status = if approve { "approved" } else { "denied" };
        let changed = self.conn.execute(
            "UPDATE policy_approvals SET status = ?1, note = ?2, decided_at = ?3 WHERE id = ?4 AND status = 'pending'",
            params![status, note, now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn list_approvals(&self, status_filter: Option<&str>) -> Result<Vec<PolicyApproval>> {
        let mut out = Vec::new();
        if let Some(st) = status_filter {
            let mut stmt = self.conn.prepare(
                "SELECT id, command_fingerprint, command_preview, workspace_id, session_id, agent_name, reason, status, note, created_at, decided_at
                 FROM policy_approvals WHERE status = ?1 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![st], row_to_approval)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, command_fingerprint, command_preview, workspace_id, session_id, agent_name, reason, status, note, created_at, decided_at
                 FROM policy_approvals ORDER BY created_at DESC LIMIT 50",
            )?;
            let rows = stmt.query_map([], row_to_approval)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    // --- Hash-chained Audit Log ---

    pub fn append_audit(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
        actor: &str,
        command: &str,
        tier: &str,
        decision: &str,
        details: &str,
    ) -> Result<AuditEvent> {
        let prev_hash: String = self
            .conn
            .query_row(
                "SELECT event_hash FROM audit_events ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "genesis".to_string());

        let ts = Utc::now().to_rfc3339();
        let mut hasher = Sha256::new();
        hasher.update(prev_hash.as_bytes());
        hasher.update(ts.as_bytes());
        hasher.update(actor.as_bytes());
        hasher.update(command.as_bytes());
        hasher.update(tier.as_bytes());
        hasher.update(decision.as_bytes());
        hasher.update(details.as_bytes());
        let event_hash = format!("{:x}", hasher.finalize());

        self.conn.execute(
            "INSERT INTO audit_events (timestamp, workspace_id, session_id, actor, command, tier, decision, details, prev_hash, event_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                ts,
                workspace_id,
                session_id,
                actor,
                command,
                tier,
                decision,
                details,
                prev_hash,
                event_hash
            ],
        )?;

        Ok(AuditEvent {
            id: self.conn.last_insert_rowid(),
            timestamp: ts,
            workspace_id: workspace_id.map(str::to_string),
            session_id: session_id.map(str::to_string),
            actor: actor.to_string(),
            command: command.to_string(),
            tier: tier.to_string(),
            decision: decision.to_string(),
            details: details.to_string(),
            prev_hash,
            event_hash,
        })
    }

    pub fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, timestamp, workspace_id, session_id, actor, command, tier, decision, details, prev_hash, event_hash
             FROM audit_events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(AuditEvent {
                id: r.get(0)?,
                timestamp: r.get(1)?,
                workspace_id: r.get(2)?,
                session_id: r.get(3)?,
                actor: r.get(4)?,
                command: r.get(5)?,
                tier: r.get(6)?,
                decision: r.get(7)?,
                details: r.get(8)?,
                prev_hash: r.get(9)?,
                event_hash: r.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    // --- Recent Activity: Content Blobs, Depot Revision Cache, File Revisions & Agent Turns ---

    pub fn put_content_blob(&self, bytes: &[u8]) -> Result<String> {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha256 = format!("{:x}", hasher.finalize());
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT OR IGNORE INTO content_blobs (sha256, content, byte_len, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![sha256, bytes, bytes.len() as i64, now],
        )?;
        Ok(sha256)
    }

    pub fn get_content_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        let blob = self
            .conn
            .query_row(
                "SELECT content FROM content_blobs WHERE sha256 = ?1",
                params![sha256],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        Ok(blob)
    }

    pub fn put_depot_rev_blob(&self, rec: &DepotRevBlobRecord) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO depot_rev_blobs (depot_path, have_rev, blob_sha, is_binary, byte_len, fetched_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                rec.depot_path,
                rec.have_rev,
                rec.blob_sha,
                if rec.is_binary { 1 } else { 0 },
                rec.byte_len,
                rec.fetched_at_ms
            ],
        )?;
        Ok(())
    }

    pub fn get_depot_rev_blob(
        &self,
        depot_path: &str,
        have_rev: i64,
    ) -> Result<Option<DepotRevBlobRecord>> {
        let exact = self
            .conn
            .query_row(
                "SELECT depot_path, have_rev, blob_sha, is_binary, byte_len, fetched_at_ms
                 FROM depot_rev_blobs
                 WHERE depot_path = ?1 AND have_rev = ?2",
                params![depot_path, have_rev],
                row_to_depot_rev_blob,
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT depot_path, have_rev, blob_sha, is_binary, byte_len, fetched_at_ms
                 FROM depot_rev_blobs
                 WHERE LOWER(depot_path) = LOWER(?1) AND have_rev = ?2
                 LIMIT 1",
                params![depot_path, have_rev],
                row_to_depot_rev_blob,
            )
            .optional()?;
        Ok(ci)
    }

    pub fn insert_file_revision(&self, rec: &FileRevisionRecord) -> Result<i64> {
        let source = if rec.source.is_empty() {
            "poll"
        } else {
            &rec.source
        };
        self.conn.execute(
            "INSERT INTO file_revisions (
                workspace_id, depot_path, rel_path, local_path, blob_sha,
                existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                terminal_id, turn_num, source
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                rec.workspace_id,
                rec.depot_path,
                rec.rel_path,
                rec.local_path,
                rec.blob_sha,
                if rec.existed { 1 } else { 0 },
                if rec.is_binary { 1 } else { 0 },
                rec.mtime_ms,
                rec.byte_len,
                rec.observed_at_ms,
                rec.terminal_id,
                rec.turn_num,
                source
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn latest_file_revision(
        &self,
        workspace_id: &str,
        rel_path: &str,
    ) -> Result<Option<FileRevisionRecord>> {
        let rec = self
            .conn
            .query_row(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND rel_path = ?2
                 ORDER BY observed_at_ms DESC, id DESC
                 LIMIT 1",
                params![workspace_id, rel_path],
                row_to_file_revision,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn latest_file_revision_at_or_before(
        &self,
        workspace_id: &str,
        rel_path: &str,
        cutoff_ms: i64,
    ) -> Result<Option<FileRevisionRecord>> {
        let rec = self
            .conn
            .query_row(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND rel_path = ?2 AND observed_at_ms <= ?3
                 ORDER BY observed_at_ms DESC, id DESC
                 LIMIT 1",
                params![workspace_id, rel_path, cutoff_ms],
                row_to_file_revision,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn list_recent_file_revisions(
        &self,
        workspace_id: &str,
        since_ms: i64,
        terminal_id: Option<&str>,
    ) -> Result<Vec<FileRevisionRecord>> {
        let mut out = Vec::new();
        if let Some(tid) = terminal_id {
            let mut stmt = self.conn.prepare(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND observed_at_ms >= ?2 AND terminal_id = ?3
                 ORDER BY observed_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![workspace_id, since_ms, tid], row_to_file_revision)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND observed_at_ms >= ?2
                 ORDER BY observed_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![workspace_id, since_ms], row_to_file_revision)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn list_distinct_recent_paths(
        &self,
        workspace_id: &str,
        since_ms: i64,
    ) -> Result<Vec<(String, Option<String>, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT rel_path, depot_path, local_path
             FROM (
                 SELECT rel_path, depot_path, local_path, observed_at_ms,
                        ROW_NUMBER() OVER (PARTITION BY rel_path ORDER BY observed_at_ms DESC, id DESC) AS rn
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND observed_at_ms >= ?2
             )
             WHERE rn = 1
             ORDER BY observed_at_ms DESC, rel_path ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id, since_ms], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn begin_or_continue_turn(
        &self,
        terminal_id: &str,
        agent_name: &str,
        workspace_id: Option<&str>,
        raw_turn: i64,
        now_ms: i64,
        blocked_coalesce_ms: i64,
    ) -> Result<(AgentTurnRecord, bool)> {
        let tx = self.begin_immediate()?;
        let latest: Option<AgentTurnRecord> = tx
            .query_row(
                "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                        logical_turn, status, end_state, started_at_ms, ended_at_ms
                 FROM agent_turns
                 WHERE terminal_id = ?1
                 ORDER BY id DESC
                 LIMIT 1",
                params![terminal_id],
                row_to_agent_turn,
            )
            .optional()?;

        if let Some(mut turn) = latest {
            if turn.status == "working" {
                let mut changed = false;
                if turn.agent_name.is_empty() && !agent_name.is_empty() {
                    turn.agent_name = agent_name.to_string();
                    changed = true;
                }
                if turn.workspace_id.is_none() && workspace_id.is_some() {
                    turn.workspace_id = workspace_id.map(str::to_string);
                    changed = true;
                }
                if changed {
                    tx.execute(
                        "UPDATE agent_turns SET agent_name = ?1, workspace_id = ?2 WHERE id = ?3",
                        params![turn.agent_name, turn.workspace_id, turn.id],
                    )?;
                }
                tx.commit()?;
                return Ok((turn, false));
            }

            let is_blocked = turn.end_state.as_deref() == Some("blocked");
            let within_window = blocked_coalesce_ms >= 0
                && turn.ended_at_ms.is_some_and(|ended| {
                    let delta = now_ms.saturating_sub(ended);
                    delta >= 0 && delta <= blocked_coalesce_ms
                });
            let same_ws = match (turn.workspace_id.as_deref(), workspace_id) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            };
            if is_blocked && within_window && same_ws {
                if turn.agent_name.is_empty() && !agent_name.is_empty() {
                    turn.agent_name = agent_name.to_string();
                }
                if turn.workspace_id.is_none() && workspace_id.is_some() {
                    turn.workspace_id = workspace_id.map(str::to_string);
                }
                turn.status = "working".to_string();
                turn.end_state = None;
                turn.ended_at_ms = None;
                turn.raw_turn_end = None;
                tx.execute(
                    "UPDATE agent_turns
                     SET agent_name = ?1, workspace_id = ?2, status = 'working',
                         end_state = NULL, ended_at_ms = NULL, raw_turn_end = NULL
                     WHERE id = ?3",
                    params![turn.agent_name, turn.workspace_id, turn.id],
                )?;
                tx.commit()?;
                return Ok((turn, false));
            }

            let logical_turn = turn.logical_turn + 1;
            tx.execute(
                "INSERT INTO agent_turns (
                    terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                    logical_turn, status, end_state, started_at_ms, ended_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, 'working', NULL, ?6, NULL)",
                params![
                    terminal_id,
                    agent_name,
                    workspace_id,
                    raw_turn,
                    logical_turn,
                    now_ms
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            return Ok((
                AgentTurnRecord {
                    id,
                    terminal_id: terminal_id.to_string(),
                    agent_name: agent_name.to_string(),
                    workspace_id: workspace_id.map(str::to_string),
                    raw_turn_start: raw_turn,
                    raw_turn_end: None,
                    logical_turn,
                    status: "working".to_string(),
                    end_state: None,
                    started_at_ms: now_ms,
                    ended_at_ms: None,
                },
                true,
            ));
        }

        tx.execute(
            "INSERT INTO agent_turns (
                terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                logical_turn, status, end_state, started_at_ms, ended_at_ms
             ) VALUES (?1, ?2, ?3, ?4, NULL, 1, 'working', NULL, ?5, NULL)",
            params![terminal_id, agent_name, workspace_id, raw_turn, now_ms],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((
            AgentTurnRecord {
                id,
                terminal_id: terminal_id.to_string(),
                agent_name: agent_name.to_string(),
                workspace_id: workspace_id.map(str::to_string),
                raw_turn_start: raw_turn,
                raw_turn_end: None,
                logical_turn: 1,
                status: "working".to_string(),
                end_state: None,
                started_at_ms: now_ms,
                ended_at_ms: None,
            },
            true,
        ))
    }

    pub fn finish_turn(
        &self,
        terminal_id: &str,
        agent_name: &str,
        workspace_id: Option<&str>,
        raw_turn: i64,
        end_state: &str,
        now_ms: i64,
    ) -> Result<AgentTurnRecord> {
        let tx = self.begin_immediate()?;
        let latest: Option<AgentTurnRecord> = tx
            .query_row(
                "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                        logical_turn, status, end_state, started_at_ms, ended_at_ms
                 FROM agent_turns
                 WHERE terminal_id = ?1
                 ORDER BY id DESC
                 LIMIT 1",
                params![terminal_id],
                row_to_agent_turn,
            )
            .optional()?;

        if let Some(mut turn) = latest {
            if turn.status == "working" {
                if turn.agent_name.is_empty() && !agent_name.is_empty() {
                    turn.agent_name = agent_name.to_string();
                }
                if turn.workspace_id.is_none() && workspace_id.is_some() {
                    turn.workspace_id = workspace_id.map(str::to_string);
                }
                turn.status = end_state.to_string();
                turn.end_state = Some(end_state.to_string());
                turn.raw_turn_end = Some(raw_turn);
                turn.ended_at_ms = Some(now_ms);
                tx.execute(
                    "UPDATE agent_turns
                     SET agent_name = ?1, workspace_id = ?2, status = ?3,
                         end_state = ?4, raw_turn_end = ?5, ended_at_ms = ?6
                     WHERE id = ?7",
                    params![
                        turn.agent_name,
                        turn.workspace_id,
                        turn.status,
                        turn.end_state,
                        turn.raw_turn_end,
                        turn.ended_at_ms,
                        turn.id
                    ],
                )?;
                tx.commit()?;
                return Ok(turn);
            }

            const FINISH_COALESCE_MS: i64 = 10_000;
            let same_positive_raw = raw_turn > 0 && turn.raw_turn_end == Some(raw_turn);
            let recently_ended = turn
                .ended_at_ms
                .is_some_and(|e| now_ms.saturating_sub(e).saturating_abs() <= FINISH_COALESCE_MS);
            let zero_turn_race = recently_ended && (raw_turn == 0 || turn.raw_turn_end == Some(0));
            if same_positive_raw || zero_turn_race {
                if raw_turn > 0 && turn.raw_turn_end == Some(0) {
                    tx.execute(
                        "UPDATE agent_turns SET raw_turn_end = ?1 WHERE id = ?2",
                        params![raw_turn, turn.id],
                    )?;
                    turn.raw_turn_end = Some(raw_turn);
                }
                tx.commit()?;
                return Ok(turn);
            }

            let logical_turn = turn.logical_turn + 1;
            tx.execute(
                "INSERT INTO agent_turns (
                    terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                    logical_turn, status, end_state, started_at_ms, ended_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?6, ?7, ?7)",
                params![
                    terminal_id,
                    agent_name,
                    workspace_id,
                    raw_turn,
                    logical_turn,
                    end_state,
                    now_ms
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            return Ok(AgentTurnRecord {
                id,
                terminal_id: terminal_id.to_string(),
                agent_name: agent_name.to_string(),
                workspace_id: workspace_id.map(str::to_string),
                raw_turn_start: raw_turn,
                raw_turn_end: Some(raw_turn),
                logical_turn,
                status: end_state.to_string(),
                end_state: Some(end_state.to_string()),
                started_at_ms: now_ms,
                ended_at_ms: Some(now_ms),
            });
        }

        tx.execute(
            "INSERT INTO agent_turns (
                terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                logical_turn, status, end_state, started_at_ms, ended_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?4, 1, ?5, ?5, ?6, ?6)",
            params![
                terminal_id,
                agent_name,
                workspace_id,
                raw_turn,
                end_state,
                now_ms
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(AgentTurnRecord {
            id,
            terminal_id: terminal_id.to_string(),
            agent_name: agent_name.to_string(),
            workspace_id: workspace_id.map(str::to_string),
            raw_turn_start: raw_turn,
            raw_turn_end: Some(raw_turn),
            logical_turn: 1,
            status: end_state.to_string(),
            end_state: Some(end_state.to_string()),
            started_at_ms: now_ms,
            ended_at_ms: Some(now_ms),
        })
    }

    pub fn get_turn_by_id(&self, turn_id: i64) -> Result<Option<AgentTurnRecord>> {
        let rec = self
            .conn
            .query_row(
                "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                        logical_turn, status, end_state, started_at_ms, ended_at_ms
                 FROM agent_turns
                 WHERE id = ?1",
                params![turn_id],
                row_to_agent_turn,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn list_turns(
        &self,
        terminal_id: Option<&str>,
        workspace_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentTurnRecord>> {
        let mut out = Vec::new();
        let limit_i64 = limit as i64;
        match (terminal_id, workspace_id) {
            (Some(tid), Some(wid)) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                            logical_turn, status, end_state, started_at_ms, ended_at_ms
                     FROM agent_turns
                     WHERE terminal_id = ?1 AND workspace_id = ?2
                     ORDER BY started_at_ms DESC, id DESC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![tid, wid, limit_i64], row_to_agent_turn)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(tid), None) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                            logical_turn, status, end_state, started_at_ms, ended_at_ms
                     FROM agent_turns
                     WHERE terminal_id = ?1
                     ORDER BY started_at_ms DESC, id DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![tid, limit_i64], row_to_agent_turn)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, Some(wid)) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                            logical_turn, status, end_state, started_at_ms, ended_at_ms
                     FROM agent_turns
                     WHERE workspace_id = ?1
                     ORDER BY started_at_ms DESC, id DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![wid, limit_i64], row_to_agent_turn)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, None) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                            logical_turn, status, end_state, started_at_ms, ended_at_ms
                     FROM agent_turns
                     ORDER BY started_at_ms DESC, id DESC
                     LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![limit_i64], row_to_agent_turn)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    pub fn upsert_turn_baselines(
        &self,
        turn_id: i64,
        baselines: &[TurnFileBaselineRecord],
    ) -> Result<()> {
        let tx = self.begin_immediate()?;
        for b in baselines {
            tx.execute(
                "INSERT OR IGNORE INTO turn_file_baselines (
                    turn_id, rel_path, depot_path, local_path, baseline_sha, existed
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    turn_id,
                    b.rel_path,
                    b.depot_path,
                    b.local_path,
                    b.baseline_sha,
                    if b.existed { 1 } else { 0 }
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_turn_baselines(&self, turn_id: i64) -> Result<Vec<TurnFileBaselineRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, rel_path, depot_path, local_path, baseline_sha, existed
             FROM turn_file_baselines
             WHERE turn_id = ?1
             ORDER BY rel_path ASC",
        )?;
        let rows = stmt.query_map(params![turn_id], row_to_turn_file_baseline)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn prune_recent_history(
        &self,
        retention_hours: u64,
        max_turns_per_ws: usize,
        now_ms: i64,
    ) -> Result<usize> {
        let retention_ms = retention_hours
            .min((i64::MAX / 3_600_000) as u64) as i64
            * 3_600_000;
        let cutoff_ms = now_ms.saturating_sub(retention_ms);

        let tx = self.begin_immediate()?;
        let deleted_turns_age = tx.execute(
            "DELETE FROM agent_turns WHERE COALESCE(ended_at_ms, started_at_ms) < ?1",
            params![cutoff_ms],
        )?;
        let deleted_turns_cap = tx.execute(
            "DELETE FROM agent_turns
             WHERE id IN (
                 SELECT id FROM (
                     SELECT id,
                            ROW_NUMBER() OVER (
                                PARTITION BY workspace_id
                                ORDER BY started_at_ms DESC, id DESC
                            ) AS rn
                     FROM agent_turns
                 )
                 WHERE rn > ?1
             )",
            params![max_turns_per_ws as i64],
        )?;
        let deleted_revs = tx.execute(
            "DELETE FROM file_revisions WHERE observed_at_ms < ?1",
            params![cutoff_ms],
        )?;
        let deleted_depot = tx.execute(
            "DELETE FROM depot_rev_blobs WHERE fetched_at_ms < ?1",
            params![cutoff_ms],
        )?;
        let deleted_blobs = tx.execute(
            "DELETE FROM content_blobs
             WHERE NOT EXISTS (SELECT 1 FROM file_revisions fr WHERE fr.blob_sha = content_blobs.sha256)
               AND NOT EXISTS (SELECT 1 FROM depot_rev_blobs dr WHERE dr.blob_sha = content_blobs.sha256)
               AND NOT EXISTS (SELECT 1 FROM turn_file_baselines tb WHERE tb.baseline_sha = content_blobs.sha256)",
            [],
        )?;
        tx.commit()?;

        Ok(deleted_turns_age + deleted_turns_cap + deleted_revs + deleted_depot + deleted_blobs)
    }
}

fn row_to_depot_rev_blob(r: &rusqlite::Row<'_>) -> rusqlite::Result<DepotRevBlobRecord> {
    Ok(DepotRevBlobRecord {
        depot_path: r.get(0)?,
        have_rev: r.get(1)?,
        blob_sha: r.get(2)?,
        is_binary: r.get::<_, i64>(3)? != 0,
        byte_len: r.get(4)?,
        fetched_at_ms: r.get(5)?,
    })
}

fn row_to_file_revision(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRevisionRecord> {
    Ok(FileRevisionRecord {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        depot_path: r.get(2)?,
        rel_path: r.get(3)?,
        local_path: r.get(4)?,
        blob_sha: r.get(5)?,
        existed: r.get::<_, i64>(6)? != 0,
        is_binary: r.get::<_, i64>(7)? != 0,
        mtime_ms: r.get(8)?,
        byte_len: r.get(9)?,
        observed_at_ms: r.get(10)?,
        terminal_id: r.get(11)?,
        turn_num: r.get(12)?,
        source: r.get(13)?,
    })
}

fn row_to_agent_turn(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentTurnRecord> {
    Ok(AgentTurnRecord {
        id: r.get(0)?,
        terminal_id: r.get(1)?,
        agent_name: r.get(2)?,
        workspace_id: r.get(3)?,
        raw_turn_start: r.get(4)?,
        raw_turn_end: r.get(5)?,
        logical_turn: r.get(6)?,
        status: r.get(7)?,
        end_state: r.get(8)?,
        started_at_ms: r.get(9)?,
        ended_at_ms: r.get(10)?,
    })
}

fn row_to_turn_file_baseline(r: &rusqlite::Row<'_>) -> rusqlite::Result<TurnFileBaselineRecord> {
    Ok(TurnFileBaselineRecord {
        turn_id: r.get(0)?,
        rel_path: r.get(1)?,
        depot_path: r.get(2)?,
        local_path: r.get(3)?,
        baseline_sha: r.get(4)?,
        existed: r.get::<_, i64>(5)? != 0,
    })
}

fn row_to_cl(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChangelistRecord> {
    Ok(ChangelistRecord {
        cl_number: r.get(0)?,
        workspace_id: r.get(1)?,
        session_id: r.get(2)?,
        task_key: r.get(3)?,
        kind: r.get(4)?,
        status: r.get(5)?,
        description: r.get(6)?,
        shelved: r.get::<_, i64>(7)? != 0,
        shelved_count: r.get(8)?,
        opened_count: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

fn row_to_cached_opened(r: &rusqlite::Row<'_>) -> rusqlite::Result<CachedOpenedFile> {
    Ok(CachedOpenedFile {
        depot_path: r.get(0)?,
        p4client: r.get(1)?,
        p4user: r.get(2)?,
        action: r.get(3)?,
        cl_number: r.get(4)?,
        file_type: r.get(5)?,
        have_rev: r.get(6)?,
        head_rev: r.get(7)?,
        our_lock: r.get::<_, i64>(8)? != 0,
        other_lock: r.get::<_, i64>(9)? != 0,
        exclusive: r.get::<_, i64>(10)? != 0,
        unresolved: r.get::<_, i64>(11)? != 0,
        local_path: r.get(12)?,
        client_file: r.get(13)?,
        updated_at: r.get(14)?,
    })
}

fn row_to_approval(r: &rusqlite::Row<'_>) -> rusqlite::Result<PolicyApproval> {
    Ok(PolicyApproval {
        id: r.get(0)?,
        command_fingerprint: r.get(1)?,
        command_preview: r.get(2)?,
        workspace_id: r.get(3)?,
        session_id: r.get(4)?,
        agent_name: r.get(5)?,
        reason: r.get(6)?,
        status: r.get(7)?,
        note: r.get(8)?,
        created_at: r.get(9)?,
        decided_at: r.get(10)?,
    })
}

fn depot_path_matches(query: &str, depot_path: &str) -> bool {
    if let Some(prefix) = query.strip_suffix("...") {
        depot_path
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase())
    } else {
        depot_path.eq_ignore_ascii_case(query)
            || depot_path
                .to_ascii_lowercase()
                .ends_with(&format!("/{}", query.replace('\\', "/").trim_start_matches("./").to_ascii_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ws(id: &str, client: &str, role: &str) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.into(),
            name: id.into(),
            root_path: format!("/tmp/{id}"),
            p4client: client.into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: role.into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        }
    }

    fn sample_opened(depot: &str, client: &str, cl: &str) -> OpenedFile {
        OpenedFile {
            depot_file: depot.into(),
            client_file: None,
            local_path: None,
            rev: Some(1),
            have_rev: Some(1),
            head_rev: Some(1),
            action: "edit".into(),
            change: cl.into(),
            file_type: "text".into(),
            user: "alex".into(),
            client: client.into(),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            other_opens: vec![],
        }
    }

    #[test]
    fn test_effective_cl_kind_priority_and_conventions() {
        // Explicit kind has top priority
        assert_eq!(effective_cl_kind("review", "normal work", None, "worker"), "review");
        assert_eq!(effective_cl_kind("REVIEW", "normal work", None, "worker"), "review");
        assert_eq!(
            effective_cl_kind("work", "[review] override", Some("review-cl-1"), "reviewer"),
            "work"
        );

        // Task key conventions
        assert_eq!(effective_cl_kind("", "", Some("review-cl-42"), "worker"), "review");
        assert_eq!(effective_cl_kind("", "", Some("ReviewTask"), "worker"), "review");
        assert_eq!(effective_cl_kind("", "", Some("peer-review-99"), "worker"), "review");

        // Description conventions
        assert_eq!(effective_cl_kind("", "Check player movement #Review", None, "worker"), "review");
        assert_eq!(effective_cl_kind("", "[REVIEW] Inspect shaders", None, "worker"), "review");
        assert_eq!(effective_cl_kind("", "Review: dash tuning", None, "worker"), "review");
        assert_eq!(effective_cl_kind("", "Notes:\n  review: check bounds", None, "worker"), "review");
        assert_eq!(effective_cl_kind("", "Review handoff of CL #10", None, "worker"), "review");
        assert_eq!(effective_cl_kind("", "Unshelved from CL 55", None, "worker"), "review");

        // Non-matching prefixes should not false-positive
        assert_eq!(effective_cl_kind("", "preview: lighting pass", None, "worker"), "work");
        assert_eq!(effective_cl_kind("", "code_review: not matched", None, "worker"), "work");

        // Workspace role fallback
        assert_eq!(effective_cl_kind("", "plain desc", None, "reviewer"), "review");
        assert_eq!(effective_cl_kind("", "plain desc", None, "worker"), "work");
        assert_eq!(effective_cl_kind("", "plain desc", None, "integration"), "work");
    }

    #[test]
    fn test_migrate_adds_kind_column_to_legacy_db() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE workspaces (
                id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, root_path TEXT NOT NULL,
                p4client TEXT NOT NULL UNIQUE, p4port TEXT NOT NULL, p4user TEXT NOT NULL,
                stream_or_depot TEXT NOT NULL DEFAULT '', role TEXT NOT NULL DEFAULT 'worker',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE sessions (
                session_id TEXT PRIMARY KEY, herdr_ref TEXT,
                workspace_id TEXT NOT NULL, agent_name TEXT NOT NULL DEFAULT 'agent',
                task_key TEXT, state TEXT NOT NULL DEFAULT 'active', active_cl INTEGER,
                started_at TEXT NOT NULL, last_seen_at TEXT NOT NULL
            );
            CREATE TABLE changelists (
                cl_number INTEGER PRIMARY KEY, workspace_id TEXT NOT NULL, session_id TEXT,
                task_key TEXT, status TEXT NOT NULL DEFAULT 'pending',
                description TEXT NOT NULL DEFAULT '', shelved INTEGER NOT NULL DEFAULT 0,
                shelved_count INTEGER NOT NULL DEFAULT 0, opened_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );",
        )
        .unwrap();
        let store = Store { conn };
        store.migrate().unwrap();

        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 50,
                workspace_id: "ws-1".into(),
                session_id: None,
                task_key: None,
                kind: "review".into(),
                status: "pending".into(),
                description: "Legacy migration check".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 0,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();
        let cls = store.list_changelists(Some("ws-1")).unwrap();
        assert_eq!(cls.len(), 1);
        assert_eq!(cls[0].kind, "review");
    }

    #[test]
    fn test_upsert_changelist_preserves_existing_kind_when_empty() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 77,
                workspace_id: "ws-1".into(),
                session_id: None,
                task_key: Some("feat-a".into()),
                kind: "review".into(),
                status: "pending".into(),
                description: "Initial".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        // Simulate watcher poll upserting with empty kind
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 77,
                workspace_id: "ws-1".into(),
                session_id: None,
                task_key: None,
                kind: String::new(),
                status: "pending".into(),
                description: "Updated by poll".into(),
                shelved: true,
                shelved_count: 1,
                opened_count: 1,
                updated_at: "2026-12-31T00:01:00Z".into(),
            })
            .unwrap();

        let cls = store.list_changelists(Some("ws-1")).unwrap();
        assert_eq!(cls[0].kind, "review");
        assert_eq!(cls[0].description, "Updated by poll");

        // Explicit non-empty kind overwrites
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 77,
                workspace_id: "ws-1".into(),
                session_id: None,
                task_key: None,
                kind: "work".into(),
                status: "pending".into(),
                description: "Promoted to work".into(),
                shelved: true,
                shelved_count: 1,
                opened_count: 1,
                updated_at: "2026-12-31T00:02:00Z".into(),
            })
            .unwrap();
        let cls = store.list_changelists(Some("ws-1")).unwrap();
        assert_eq!(cls[0].kind, "work");
    }

    #[test]
    fn test_recompute_local_overlaps_excludes_review_cls_in_worker_workspaces() {
        let store = Store::open_in_memory().unwrap();
        let ws_a = sample_ws("ws-a", "client_a", "worker");
        let ws_b = sample_ws("ws-b", "client_b", "worker");
        store.upsert_workspace(&ws_a).unwrap();
        store.upsert_workspace(&ws_b).unwrap();

        // ws-a has work CL 10 editing Foo.cpp and Bar.cpp
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 10,
                workspace_id: "ws-a".into(),
                session_id: None,
                task_key: Some("feat-a".into()),
                kind: "work".into(),
                status: "pending".into(),
                description: "Feature A".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 2,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        // ws-b has review CL 20 editing Foo.cpp AND work CL 21 editing Bar.cpp
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 20,
                workspace_id: "ws-b".into(),
                session_id: None,
                task_key: Some("review-cl-10".into()),
                kind: "review".into(),
                status: "pending".into(),
                description: "Review handoff of CL #10".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 21,
                workspace_id: "ws-b".into(),
                session_id: None,
                task_key: Some("feat-b".into()),
                kind: String::new(),
                status: "pending".into(),
                description: "Feature B".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        store
            .replace_opened_files_for_client(
                "client_a",
                &[
                    sample_opened("//depot/Game/Foo.cpp", "client_a", "10"),
                    sample_opened("//depot/Game/Bar.cpp", "client_a", "10"),
                ],
            )
            .unwrap();
        store
            .replace_opened_files_for_client(
                "client_b",
                &[
                    sample_opened("//depot/Game/Foo.cpp", "client_b", "20"),
                    sample_opened("//depot/Game/Bar.cpp", "client_b", "21"),
                ],
            )
            .unwrap();

        let overlaps = store.recompute_local_overlaps().unwrap();
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].depot_path, "//depot/Game/Bar.cpp");
    }

    #[test]
    fn test_migrate_user_version_and_idempotency() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        {
            let store = Store::open(&db_path).unwrap();
            let ver: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            let fk: i64 = store
                .conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            let sync: i64 = store
                .conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, SCHEMA_VERSION);
            assert_eq!(fk, 1);
            assert_eq!(sync, 1); // NORMAL

            // Re-running migrate on an already-migrated DB is idempotent
            store.migrate().unwrap();
            let ver2: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver2, SCHEMA_VERSION);
        }
        // Re-opening from disk preserves schema version and sets connection pragmas
        let reopened = Store::open(&db_path).unwrap();
        let ver: i64 = reopened
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let fk: i64 = reopened
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = reopened
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert_eq!(fk, 1);
        assert_eq!(sync, 1);
    }

    #[test]
    fn test_content_blob_dedup_and_depot_rev_cache() {
        let store = Store::open_in_memory().unwrap();
        let payload = b"int main() { return 0; }\n";
        let sha1 = store.put_content_blob(payload).unwrap();
        let sha2 = store.put_content_blob(payload).unwrap();
        assert_eq!(sha1, sha2);

        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM content_blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            store.get_content_blob(&sha1).unwrap().as_deref(),
            Some(payload.as_slice())
        );
        assert!(store.get_content_blob("deadbeef").unwrap().is_none());

        let rec = DepotRevBlobRecord {
            depot_path: "//depot/Game/Source/Player.cpp".into(),
            have_rev: 7,
            blob_sha: Some(sha1.clone()),
            is_binary: false,
            byte_len: payload.len() as i64,
            fetched_at_ms: 1_000,
        };
        store.put_depot_rev_blob(&rec).unwrap();

        // Exact lookup
        let got_exact = store
            .get_depot_rev_blob("//depot/Game/Source/Player.cpp", 7)
            .unwrap()
            .unwrap();
        assert_eq!(got_exact.blob_sha.as_deref(), Some(sha1.as_str()));
        assert_eq!(got_exact.byte_len, payload.len() as i64);

        // Case-insensitive fallback lookup
        let got_ci = store
            .get_depot_rev_blob("//depot/game/source/player.cpp", 7)
            .unwrap()
            .unwrap();
        assert_eq!(got_ci.depot_path, "//depot/Game/Source/Player.cpp");
        assert!(store
            .get_depot_rev_blob("//depot/Game/Source/Player.cpp", 8)
            .unwrap()
            .is_none());

        // INSERT OR REPLACE updates existing entry
        let updated = DepotRevBlobRecord {
            fetched_at_ms: 2_500,
            ..rec
        };
        store.put_depot_rev_blob(&updated).unwrap();
        let got_updated = store
            .get_depot_rev_blob("//depot/Game/Source/Player.cpp", 7)
            .unwrap()
            .unwrap();
        assert_eq!(got_updated.fetched_at_ms, 2_500);
    }

    #[test]
    fn test_file_revisions_queries_and_distinct_paths() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let s1 = store.put_content_blob(b"v1").unwrap();
        let s2 = store.put_content_blob(b"v2").unwrap();
        let s3 = store.put_content_blob(b"other").unwrap();

        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: None,
                rel_path: "src/a.rs".into(),
                local_path: "/tmp/ws-1/src/a.rs".into(),
                blob_sha: Some(s1.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: 100,
                byte_len: 2,
                observed_at_ms: 1_000,
                terminal_id: Some("term-1".into()),
                turn_num: Some(1),
                source: "poll".into(),
            })
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: Some("//depot/Game/src/a.rs".into()),
                rel_path: "src/a.rs".into(),
                local_path: "/tmp/ws-1/src/a.rs".into(),
                blob_sha: Some(s2.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: 200,
                byte_len: 2,
                observed_at_ms: 2_000,
                terminal_id: Some("term-2".into()),
                turn_num: Some(2),
                source: "turn_end".into(),
            })
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: Some("//depot/Game/src/b.rs".into()),
                rel_path: "src/b.rs".into(),
                local_path: "/tmp/ws-1/src/b.rs".into(),
                blob_sha: Some(s3.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: 150,
                byte_len: 5,
                observed_at_ms: 1_500,
                terminal_id: Some("term-1".into()),
                turn_num: Some(1),
                source: "poll".into(),
            })
            .unwrap();

        let latest_a = store.latest_file_revision("ws-1", "src/a.rs").unwrap().unwrap();
        assert_eq!(latest_a.blob_sha.as_deref(), Some(s2.as_str()));

        let at_1500 = store
            .latest_file_revision_at_or_before("ws-1", "src/a.rs", 1_500)
            .unwrap()
            .unwrap();
        assert_eq!(at_1500.blob_sha.as_deref(), Some(s1.as_str()));
        assert!(store
            .latest_file_revision_at_or_before("ws-1", "src/a.rs", 999)
            .unwrap()
            .is_none());

        let all_recent = store.list_recent_file_revisions("ws-1", 1_000, None).unwrap();
        assert_eq!(all_recent.len(), 3);
        assert_eq!(all_recent[0].observed_at_ms, 1_000);
        assert_eq!(all_recent[1].observed_at_ms, 1_500);
        assert_eq!(all_recent[2].observed_at_ms, 2_000);

        let term1_recent = store
            .list_recent_file_revisions("ws-1", 1_000, Some("term-1"))
            .unwrap();
        assert_eq!(term1_recent.len(), 2);
        assert_eq!(term1_recent[0].rel_path, "src/a.rs");
        assert_eq!(term1_recent[1].rel_path, "src/b.rs");

        let distinct = store.list_distinct_recent_paths("ws-1", 1_000).unwrap();
        assert_eq!(distinct.len(), 2);
        assert_eq!(distinct[0].0, "src/a.rs");
        assert_eq!(distinct[0].1.as_deref(), Some("//depot/Game/src/a.rs"));
        assert_eq!(distinct[1].0, "src/b.rs");
    }

    #[test]
    fn test_blocked_turn_coalescing_preserves_baselines() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        let ws2 = sample_ws("ws-2", "client_2", "worker");
        store.upsert_workspace(&ws).unwrap();
        store.upsert_workspace(&ws2).unwrap();

        let pre_sha = store.put_content_blob(b"original before block").unwrap();
        let mid_sha = store.put_content_blob(b"modified during block").unwrap();
        let other_sha = store.put_content_blob(b"new file").unwrap();

        // Start logical turn 1
        let (t1, created) = store
            .begin_or_continue_turn("term-1", "claude", Some("ws-1"), 1, 10_000, 60_000)
            .unwrap();
        assert!(created);
        assert_eq!(t1.logical_turn, 1);
        assert_eq!(t1.status, "working");

        store
            .upsert_turn_baselines(
                t1.id,
                &[TurnFileBaselineRecord {
                    turn_id: t1.id,
                    rel_path: "src/foo.cpp".into(),
                    depot_path: Some("//depot/Game/src/foo.cpp".into()),
                    local_path: "/tmp/ws-1/src/foo.cpp".into(),
                    baseline_sha: Some(pre_sha.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // Turn pauses as blocked (e.g., approval prompt)
        let blocked = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "blocked", 20_000)
            .unwrap();
        assert_eq!(blocked.id, t1.id);
        assert_eq!(blocked.status, "blocked");
        assert_eq!(blocked.end_state.as_deref(), Some("blocked"));
        assert_eq!(blocked.ended_at_ms, Some(20_000));

        // Agent resumes within blocked_coalesce_ms (25_000 - 20_000 = 5_000 <= 60_000)
        let (resumed, created2) = store
            .begin_or_continue_turn("term-1", "claude", Some("ws-1"), 2, 25_000, 60_000)
            .unwrap();
        assert!(!created2);
        assert_eq!(resumed.id, t1.id);
        assert_eq!(resumed.logical_turn, 1);
        assert_eq!(resumed.started_at_ms, 10_000);
        assert_eq!(resumed.status, "working");
        assert_eq!(resumed.end_state, None);
        assert_eq!(resumed.ended_at_ms, None);

        // Attempting to overwrite existing baseline uses INSERT OR IGNORE, preserving pre-block baseline
        store
            .upsert_turn_baselines(
                resumed.id,
                &[
                    TurnFileBaselineRecord {
                        turn_id: resumed.id,
                        rel_path: "src/foo.cpp".into(),
                        depot_path: Some("//depot/Game/src/foo.cpp".into()),
                        local_path: "/tmp/ws-1/src/foo.cpp".into(),
                        baseline_sha: Some(mid_sha.clone()),
                        existed: true,
                    },
                    TurnFileBaselineRecord {
                        turn_id: resumed.id,
                        rel_path: "src/bar.cpp".into(),
                        depot_path: None,
                        local_path: "/tmp/ws-1/src/bar.cpp".into(),
                        baseline_sha: Some(other_sha.clone()),
                        existed: false,
                    },
                ],
            )
            .unwrap();

        let baselines = store.list_turn_baselines(resumed.id).unwrap();
        assert_eq!(baselines.len(), 2);
        assert_eq!(baselines[0].rel_path, "src/bar.cpp");
        assert_eq!(baselines[0].baseline_sha.as_deref(), Some(other_sha.as_str()));
        assert!(!baselines[0].existed);
        assert_eq!(baselines[1].rel_path, "src/foo.cpp");
        assert_eq!(baselines[1].baseline_sha.as_deref(), Some(pre_sha.as_str()));

        // Finish as blocked again, then resume AFTER coalesce window -> starts logical turn 2
        store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "blocked", 30_000)
            .unwrap();
        let (t2, created3) = store
            .begin_or_continue_turn("term-1", "claude", Some("ws-1"), 3, 100_000, 60_000)
            .unwrap();
        assert!(created3);
        assert_ne!(t2.id, t1.id);
        assert_eq!(t2.logical_turn, 2);

        // Finish as blocked in ws-1, then resume immediately in ws-2 -> different workspace starts logical turn 3
        store
            .finish_turn("term-1", "claude", Some("ws-1"), 3, "blocked", 101_000)
            .unwrap();
        let (t3, created4) = store
            .begin_or_continue_turn("term-1", "claude", Some("ws-2"), 4, 102_000, 60_000)
            .unwrap();
        assert!(created4);
        assert_eq!(t3.logical_turn, 3);
        assert_eq!(t3.workspace_id.as_deref(), Some("ws-2"));
    }

    #[test]
    fn test_turn_begin_and_finish_idempotency() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        // First begin with empty agent_name and None workspace_id
        let (t1, created1) = store
            .begin_or_continue_turn("term-1", "", None, 1, 1_000, 30_000)
            .unwrap();
        assert!(created1);
        assert_eq!(t1.agent_name, "");
        assert_eq!(t1.workspace_id, None);

        // Duplicate begin while working returns same turn (created=false) and backfills metadata
        let (t1_dup, created2) = store
            .begin_or_continue_turn("term-1", "codex", Some("ws-1"), 1, 1_500, 30_000)
            .unwrap();
        assert!(!created2);
        assert_eq!(t1_dup.id, t1.id);
        assert_eq!(t1_dup.agent_name, "codex");
        assert_eq!(t1_dup.workspace_id.as_deref(), Some("ws-1"));

        // Finish turn 1
        let f1 = store
            .finish_turn("term-1", "codex", Some("ws-1"), 1, "completed", 2_000)
            .unwrap();
        assert_eq!(f1.id, t1.id);
        assert_eq!(f1.status, "completed");
        assert_eq!(f1.raw_turn_end, Some(1));

        // Duplicate finish with same raw_turn and end_state is idempotent
        let f1_dup = store
            .finish_turn("term-1", "codex", Some("ws-1"), 1, "completed", 2_500)
            .unwrap();
        assert_eq!(f1_dup.id, f1.id);
        assert_eq!(f1_dup.ended_at_ms, Some(2_000));

        // Duplicate finish with same positive raw_turn even with different end_state is idempotent
        let f1_dup2 = store
            .finish_turn("term-1", "codex", Some("ws-1"), 1, "idle", 2_600)
            .unwrap();
        assert_eq!(f1_dup2.id, f1.id);

        // Finish with new raw_turn when no working turn exists creates completed turn 2
        let f2 = store
            .finish_turn("term-1", "codex", Some("ws-1"), 2, "completed", 3_000)
            .unwrap();
        assert_ne!(f2.id, f1.id);
        assert_eq!(f2.logical_turn, 2);
        assert_eq!(f2.started_at_ms, 3_000);
        assert_eq!(f2.ended_at_ms, Some(3_000));

        // Verify get_turn_by_id & list_turns DESC ordering
        let fetched = store.get_turn_by_id(f2.id).unwrap().unwrap();
        assert_eq!(fetched.logical_turn, 2);
        let turns = store.list_turns(Some("term-1"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, f2.id);
        assert_eq!(turns[1].id, f1.id);
    }

    #[test]
    fn test_finish_turn_zero_turn_race_coalescing() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        // Order A: hc finishes with raw_turn=1 first, then Stop hook fires with raw_turn=0 50ms later
        let (ta, created_a) = store
            .begin_or_continue_turn("term-a", "claude", Some("ws-1"), 1, 10_000, 60_000)
            .unwrap();
        assert!(created_a);
        let fa_hc = store
            .finish_turn("term-a", "claude", Some("ws-1"), 1, "completed", 20_000)
            .unwrap();
        let fa_stop = store
            .finish_turn("term-a", "claude", Some("ws-1"), 0, "done", 20_050)
            .unwrap();
        assert_eq!(fa_hc.id, ta.id);
        assert_eq!(fa_stop.id, ta.id);
        assert_eq!(fa_stop.raw_turn_end, Some(1));
        let turns_a = store.list_turns(Some("term-a"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns_a.len(), 1);
        assert_eq!(turns_a[0].raw_turn_end, Some(1));

        // Order B: Stop hook finishes with raw_turn=0 first, then hc fires with raw_turn=1 50ms later
        let (tb, created_b) = store
            .begin_or_continue_turn("term-b", "claude", Some("ws-1"), 1, 10_000, 60_000)
            .unwrap();
        assert!(created_b);
        let fb_stop = store
            .finish_turn("term-b", "claude", Some("ws-1"), 0, "done", 20_000)
            .unwrap();
        assert_eq!(fb_stop.id, tb.id);
        assert_eq!(fb_stop.raw_turn_end, Some(0));
        let fb_hc = store
            .finish_turn("term-b", "claude", Some("ws-1"), 1, "completed", 20_050)
            .unwrap();
        assert_eq!(fb_hc.id, tb.id);
        assert_eq!(fb_hc.raw_turn_end, Some(1));
        let turns_b = store.list_turns(Some("term-b"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns_b.len(), 1);
        assert_eq!(turns_b[0].raw_turn_end, Some(1));

        // Later distinct turn (> 10_000ms after turn end) still records normally
        let fa_later = store
            .finish_turn("term-a", "claude", Some("ws-1"), 0, "done", 35_000)
            .unwrap();
        assert_ne!(fa_later.id, ta.id);
        assert_eq!(fa_later.logical_turn, 2);
        let turns_a_after = store.list_turns(Some("term-a"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns_a_after.len(), 2);

        let fb_later = store
            .finish_turn("term-b", "claude", Some("ws-1"), 2, "completed", 35_000)
            .unwrap();
        assert_ne!(fb_later.id, tb.id);
        assert_eq!(fb_later.logical_turn, 2);
        let turns_b_after = store.list_turns(Some("term-b"), Some("ws-1"), 10).unwrap();
        assert_eq!(turns_b_after.len(), 2);

        // Stop-hook-only mode (raw_turn = 0, end_state = "done", no positive raw_turn):
        // duplicate within <= 10_000ms coalesces, while a subsequent turn > 10_000ms later creates logical turn #2
        let s1 = store
            .finish_turn("term-stop-only", "claude", Some("ws-1"), 0, "done", 100_000)
            .unwrap();
        assert_eq!(s1.logical_turn, 1);
        assert_eq!(s1.raw_turn_end, Some(0));
        let s1_dup = store
            .finish_turn("term-stop-only", "claude", Some("ws-1"), 0, "done", 105_000)
            .unwrap();
        assert_eq!(s1_dup.id, s1.id);
        assert_eq!(s1_dup.logical_turn, 1);
        let s2 = store
            .finish_turn("term-stop-only", "claude", Some("ws-1"), 0, "done", 400_000)
            .unwrap();
        assert_ne!(s2.id, s1.id);
        assert_eq!(s2.logical_turn, 2);
        let s3 = store
            .finish_turn("term-stop-only", "claude", Some("ws-1"), 0, "done", 420_000)
            .unwrap();
        assert_ne!(s3.id, s2.id);
        assert_eq!(s3.logical_turn, 3);
        let stop_only_turns = store
            .list_turns(Some("term-stop-only"), Some("ws-1"), 10)
            .unwrap();
        assert_eq!(stop_only_turns.len(), 3);
        assert_eq!(stop_only_turns[0].logical_turn, 3);
        assert_eq!(stop_only_turns[1].logical_turn, 2);
        assert_eq!(stop_only_turns[2].logical_turn, 1);
    }

    #[test]
    fn test_prune_recent_history_gc_unreferenced_blobs() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let now_ms: i64 = 100 * hour_ms;
        let old_ms: i64 = now_ms - 72 * hour_ms; // older than 48h
        let fresh_ms: i64 = now_ms - 2 * hour_ms; // within 48h

        let blob_orphan = store.put_content_blob(b"orphan").unwrap();
        let blob_old_rev = store.put_content_blob(b"old rev").unwrap();
        let blob_fresh_rev = store.put_content_blob(b"fresh rev").unwrap();
        let blob_old_depot = store.put_content_blob(b"old depot").unwrap();
        let blob_fresh_depot = store.put_content_blob(b"fresh depot").unwrap();
        let blob_pruned_turn = store.put_content_blob(b"pruned turn baseline").unwrap();
        let blob_kept_turn = store.put_content_blob(b"kept turn baseline").unwrap();

        // 1 old turn + 3 fresh turns (with max_turns_per_ws = 2, oldest fresh turn is also pruned)
        let t_old = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "completed", old_ms)
            .unwrap();
        let t_f1 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "completed", fresh_ms)
            .unwrap();
        let t_f2 = store
            .finish_turn(
                "term-1",
                "claude",
                Some("ws-1"),
                3,
                "completed",
                fresh_ms + 1_000,
            )
            .unwrap();
        let t_f3 = store
            .finish_turn(
                "term-1",
                "claude",
                Some("ws-1"),
                4,
                "completed",
                fresh_ms + 2_000,
            )
            .unwrap();

        store
            .upsert_turn_baselines(
                t_f1.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_f1.id,
                    rel_path: "a.cpp".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/a.cpp".into(),
                    baseline_sha: Some(blob_pruned_turn.clone()),
                    existed: true,
                }],
            )
            .unwrap();
        store
            .upsert_turn_baselines(
                t_f3.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_f3.id,
                    rel_path: "b.cpp".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/b.cpp".into(),
                    baseline_sha: Some(blob_kept_turn.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // Old & fresh file revisions
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: None,
                rel_path: "old.cpp".into(),
                local_path: "/tmp/ws-1/old.cpp".into(),
                blob_sha: Some(blob_old_rev.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: old_ms,
                byte_len: 7,
                observed_at_ms: old_ms,
                terminal_id: None,
                turn_num: None,
                source: "poll".into(),
            })
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: None,
                rel_path: "fresh.cpp".into(),
                local_path: "/tmp/ws-1/fresh.cpp".into(),
                blob_sha: Some(blob_fresh_rev.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: fresh_ms,
                byte_len: 9,
                observed_at_ms: fresh_ms,
                terminal_id: None,
                turn_num: None,
                source: "poll".into(),
            })
            .unwrap();

        // Old & fresh depot rev blobs
        store
            .put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path: "//depot/Game/Old.cpp".into(),
                have_rev: 1,
                blob_sha: Some(blob_old_depot.clone()),
                is_binary: false,
                byte_len: 9,
                fetched_at_ms: old_ms,
            })
            .unwrap();
        store
            .put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path: "//depot/Game/Fresh.cpp".into(),
                have_rev: 1,
                blob_sha: Some(blob_fresh_depot.clone()),
                is_binary: false,
                byte_len: 11,
                fetched_at_ms: fresh_ms,
            })
            .unwrap();

        let deleted = store.prune_recent_history(48, 2, now_ms).unwrap();
        assert!(deleted > 0);

        // Surviving turns: only t_f3 and t_f2
        let remaining_turns = store.list_turns(None, Some("ws-1"), 10).unwrap();
        assert_eq!(remaining_turns.len(), 2);
        assert_eq!(remaining_turns[0].id, t_f3.id);
        assert_eq!(remaining_turns[1].id, t_f2.id);
        assert!(store.get_turn_by_id(t_old.id).unwrap().is_none());
        assert!(store.get_turn_by_id(t_f1.id).unwrap().is_none());
        assert!(store.list_turn_baselines(t_f1.id).unwrap().is_empty());
        assert_eq!(store.list_turn_baselines(t_f3.id).unwrap().len(), 1);

        // Surviving revisions & depot cache
        assert!(store.latest_file_revision("ws-1", "old.cpp").unwrap().is_none());
        assert!(store.latest_file_revision("ws-1", "fresh.cpp").unwrap().is_some());
        assert!(store
            .get_depot_rev_blob("//depot/Game/Old.cpp", 1)
            .unwrap()
            .is_none());
        assert!(store
            .get_depot_rev_blob("//depot/Game/Fresh.cpp", 1)
            .unwrap()
            .is_some());

        // Garbage-collected unreferenced blobs vs surviving referenced blobs
        assert!(store.get_content_blob(&blob_orphan).unwrap().is_none());
        assert!(store.get_content_blob(&blob_old_rev).unwrap().is_none());
        assert!(store.get_content_blob(&blob_old_depot).unwrap().is_none());
        assert!(store.get_content_blob(&blob_pruned_turn).unwrap().is_none());

        assert!(store.get_content_blob(&blob_fresh_rev).unwrap().is_some());
        assert!(store.get_content_blob(&blob_fresh_depot).unwrap().is_some());
        assert!(store.get_content_blob(&blob_kept_turn).unwrap().is_some());
    }
}
