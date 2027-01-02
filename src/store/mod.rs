use crate::config::path_is_under;
use crate::p4::models::OpenedFile;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const INIT_SQL: &str = include_str!("../../migrations/001_init.sql");
const SCHEMA_VERSION: i64 = 6;

pub const PRUNE_INTERVAL_MS: i64 = 15 * 60 * 1000;
pub const MAX_REVISIONS_PER_FILE: usize = 30;
pub const MAX_DEPOT_REV_BLOBS: usize = 500;

const ABANDONED_TURN_AGE_MS: i64 = 24 * 3_600_000;
const PRUNE_CLOCK_SKEW_TOLERANCE_MS: i64 = 24 * 3_600_000;
const ZERO_EDIT_TURN_MIN_AGE_MS: i64 = 3_600_000;
const ZERO_EDIT_TURNS_KEEP_PER_TERM: i64 = 3;
const STALE_OPS_RETENTION_MS: i64 = 30 * 86_400_000;
const DEFAULT_MAX_STORAGE_BYTES: i64 = 32 * 1024 * 1024;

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
    #[serde(default)]
    pub cl_number: String,
    #[serde(default)]
    pub file_count: Option<i64>,
    #[serde(default)]
    pub added_total: i64,
    #[serde(default)]
    pub deleted_total: i64,
    #[serde(default)]
    pub materialized_at_ms: Option<i64>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackingMarkerRecord {
    pub workspace_id: String,
    pub started_at_ms: i64,
    pub label: String,
    pub anchor_turn_id: Option<i64>,
    pub anchor_logical_turn: Option<i64>,
    pub terminal_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackingMarkerBaselineRecord {
    pub workspace_id: String,
    pub rel_path: String,
    pub depot_path: Option<String>,
    pub local_path: String,
    pub baseline_sha: Option<String>,
    pub existed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFileChangeRecord {
    pub turn_id: i64,
    pub workspace_id: String,
    pub cl_number: String,
    pub rel_path: String,
    pub depot_path: Option<String>,
    pub local_path: String,
    pub action: String,
    pub file_type: String,
    pub is_opened: bool,
    pub is_binary: bool,
    pub existed_before: bool,
    pub existed_after: bool,
    pub added: usize,
    pub deleted: usize,
    pub modified_at_ms: Option<i64>,
    pub baseline_sha: Option<String>,
    pub current_sha: Option<String>,
    pub baseline_source: String,
    pub diff_lines_json: Option<String>,
    pub diff_truncated: bool,
    pub diff_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnClFacetAgg {
    pub workspace_id: String,
    pub cl: String,
    pub turn_count: usize,
    pub file_count: usize,
    pub last_activity_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PruneStats {
    pub abandoned_turns_closed: usize,
    pub turns_deleted: usize,
    pub zero_edit_turns_deleted: usize,
    pub revisions_deleted: usize,
    pub depot_blobs_deleted: usize,
    pub blobs_deleted: usize,
    #[serde(default)]
    pub diff_caches_cleared: usize,
    pub stale_overlaps_deleted: usize,
    pub stale_approvals_deleted: usize,
    pub remaining_blob_bytes: i64,
}

impl PruneStats {
    pub fn total_deleted(&self) -> usize {
        self.turns_deleted
            + self.zero_edit_turns_deleted
            + self.revisions_deleted
            + self.depot_blobs_deleted
            + self.blobs_deleted
            + self.stale_overlaps_deleted
            + self.stale_approvals_deleted
    }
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
            // Safe forward migration for existing DBs created before v4 turn CL/materialization columns
            let mut turn_stmt = self.conn.prepare("PRAGMA table_info(agent_turns)")?;
            let turn_cols: Vec<String> = turn_stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !turn_cols.iter().any(|c| c == "cl_number") {
                self.conn.execute(
                    "ALTER TABLE agent_turns ADD COLUMN cl_number TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
            if !turn_cols.iter().any(|c| c == "file_count") {
                self.conn.execute(
                    "ALTER TABLE agent_turns ADD COLUMN file_count INTEGER",
                    [],
                )?;
            }
            if !turn_cols.iter().any(|c| c == "added_total") {
                self.conn.execute(
                    "ALTER TABLE agent_turns ADD COLUMN added_total INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            if !turn_cols.iter().any(|c| c == "deleted_total") {
                self.conn.execute(
                    "ALTER TABLE agent_turns ADD COLUMN deleted_total INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            if !turn_cols.iter().any(|c| c == "materialized_at_ms") {
                self.conn.execute(
                    "ALTER TABLE agent_turns ADD COLUMN materialized_at_ms INTEGER",
                    [],
                )?;
            }
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_agent_turns_ws_cl_time
                     ON agent_turns(workspace_id, cl_number, started_at_ms DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_agent_turns_ws_status_time
                     ON agent_turns(workspace_id, status, started_at_ms DESC, id DESC);
                 DROP INDEX IF EXISTS idx_turn_fc_turn;
                 DROP INDEX IF EXISTS idx_turn_fc_turn_ws_cl;
                 CREATE INDEX idx_turn_fc_turn_ws_cl
                     ON turn_file_changes(turn_id, workspace_id, cl_number, is_opened, added, deleted);",
            )?;
            // Pre-v3 databases (both version == 0 pre-versioned DBs and version == 2 DBs)
            // were created with auto_vacuum = NONE (0). Setting PRAGMA auto_vacuum = INCREMENTAL
            // only takes effect after VACUUM (run outside any transaction). Brand-new DBs
            // already have auto_vacuum == 2 from INIT_SQL and skip VACUUM.
            // Stamp PRAGMA user_version AFTER VACUUM succeeds so any transient SQLITE_BUSY
            // during VACUUM remains cleanly retryable on the next Store::open().
            let auto_vac: i64 = self
                .conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .unwrap_or(0);
            if auto_vac != 2 {
                self.conn
                    .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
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

    pub fn count_opened_files_by_cl(&self, p4client: &str) -> Result<Vec<(String, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT cl_number, COUNT(*)
             FROM opened_files_cache
             WHERE p4client = ?1
             GROUP BY cl_number",
        )?;
        let rows = stmt.query_map(params![p4client], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as usize))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_cached_opened_file_by_depot(
        &self,
        p4client: &str,
        depot_path: &str,
    ) -> Result<Option<CachedOpenedFile>> {
        let exact = self
            .conn
            .query_row(
                "SELECT depot_path, p4client, p4user, action, cl_number, file_type,
                        have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 FROM opened_files_cache
                 WHERE depot_path = ?1 AND p4client = ?2",
                params![depot_path, p4client],
                row_to_cached_opened,
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT depot_path, p4client, p4user, action, cl_number, file_type,
                        have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 FROM opened_files_cache
                 WHERE LOWER(depot_path) = LOWER(?1) AND p4client = ?2
                 LIMIT 1",
                params![depot_path, p4client],
                row_to_cached_opened,
            )
            .optional()?;
        Ok(ci)
    }

    pub fn get_cached_opened_file_by_client_or_local(
        &self,
        p4client: &str,
        client_file: &str,
        local_path: &str,
    ) -> Result<Option<CachedOpenedFile>> {
        let hit = self
            .conn
            .query_row(
                "SELECT depot_path, p4client, p4user, action, cl_number, file_type,
                        have_rev, head_rev, our_lock, other_lock, exclusive, unresolved, local_path, client_file, updated_at
                 FROM opened_files_cache
                 WHERE p4client = ?1 AND (client_file = ?2 OR local_path = ?3)
                 LIMIT 1",
                params![p4client, client_file, local_path],
                row_to_cached_opened,
            )
            .optional()?;
        Ok(hit)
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
        self.latest_file_revision_at_or_before_ci(workspace_id, rel_path, cutoff_ms, false)
    }

    pub fn latest_file_revision_at_or_before_ci(
        &self,
        workspace_id: &str,
        rel_path: &str,
        cutoff_ms: i64,
        case_insensitive: bool,
    ) -> Result<Option<FileRevisionRecord>> {
        let exact = self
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
        if exact.is_some() || !case_insensitive {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND LOWER(rel_path) = LOWER(?2) AND observed_at_ms <= ?3
                 ORDER BY observed_at_ms DESC, id DESC
                 LIMIT 1",
                params![workspace_id, rel_path, cutoff_ms],
                row_to_file_revision,
            )
            .optional()?;
        Ok(ci)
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

    pub fn list_file_revisions_in_range(
        &self,
        workspace_id: &str,
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Vec<FileRevisionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                    existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                    terminal_id, turn_num, source
             FROM file_revisions
             WHERE workspace_id = ?1 AND observed_at_ms >= ?2 AND observed_at_ms <= ?3
             ORDER BY observed_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id, since_ms, until_ms], row_to_file_revision)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Path-scoped variant of `list_file_revisions_in_range` for single-file range diffs.
    /// Uses `idx_file_rev_ws_path_time` on POSIX and `LOWER(rel_path)` on Windows so case-variant
    /// renames mid-range are never missed.
    pub fn list_file_revisions_for_path_in_range_ci(
        &self,
        workspace_id: &str,
        rel_path: &str,
        since_ms: i64,
        until_ms: i64,
        case_insensitive: bool,
    ) -> Result<Vec<FileRevisionRecord>> {
        let sql = if case_insensitive {
            "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                    existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                    terminal_id, turn_num, source
             FROM file_revisions
             WHERE workspace_id = ?1 AND LOWER(rel_path) = LOWER(?2)
               AND observed_at_ms >= ?3 AND observed_at_ms <= ?4
             ORDER BY observed_at_ms ASC, id ASC"
        } else {
            "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                    existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                    terminal_id, turn_num, source
             FROM file_revisions
             WHERE workspace_id = ?1 AND rel_path = ?2
               AND observed_at_ms >= ?3 AND observed_at_ms <= ?4
             ORDER BY observed_at_ms ASC, id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![workspace_id, rel_path, since_ms, until_ms],
            row_to_file_revision,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn latest_file_revisions_at_or_before_all(
        &self,
        workspace_id: &str,
        cutoff_ms: i64,
    ) -> Result<Vec<FileRevisionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                    existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                    terminal_id, turn_num, source
             FROM (
                 SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source,
                        ROW_NUMBER() OVER (PARTITION BY rel_path ORDER BY observed_at_ms DESC, id DESC) AS rn
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND observed_at_ms <= ?2
             )
             WHERE rn = 1",
        )?;
        let rows = stmt.query_map(params![workspace_id, cutoff_ms], row_to_file_revision)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn earliest_hook_pre_revision(
        &self,
        workspace_id: &str,
        rel_path: &str,
        start_ms: i64,
        end_ms: i64,
        preferred_terminal: Option<&str>,
        case_insensitive: bool,
    ) -> Result<Option<FileRevisionRecord>> {
        if let Some(tid) = preferred_terminal {
            let hit = self
                .conn
                .query_row(
                    "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                            existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                            terminal_id, turn_num, source
                     FROM file_revisions
                     WHERE workspace_id = ?1 AND rel_path = ?2 AND source = 'hook_pre'
                       AND observed_at_ms >= ?3 AND observed_at_ms <= ?4 AND terminal_id = ?5
                     ORDER BY observed_at_ms ASC, id ASC
                     LIMIT 1",
                    params![workspace_id, rel_path, start_ms, end_ms, tid],
                    row_to_file_revision,
                )
                .optional()?;
            if hit.is_some() {
                return Ok(hit);
            }
            if case_insensitive {
                let ci_hit = self
                    .conn
                    .query_row(
                        "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                                existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                                terminal_id, turn_num, source
                         FROM file_revisions
                         WHERE workspace_id = ?1 AND LOWER(rel_path) = LOWER(?2) AND source = 'hook_pre'
                           AND observed_at_ms >= ?3 AND observed_at_ms <= ?4 AND terminal_id = ?5
                         ORDER BY observed_at_ms ASC, id ASC
                         LIMIT 1",
                        params![workspace_id, rel_path, start_ms, end_ms, tid],
                        row_to_file_revision,
                    )
                    .optional()?;
                if ci_hit.is_some() {
                    return Ok(ci_hit);
                }
            }
        }
        let exact = self
            .conn
            .query_row(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND rel_path = ?2 AND source = 'hook_pre'
                   AND observed_at_ms >= ?3 AND observed_at_ms <= ?4
                 ORDER BY observed_at_ms ASC, id ASC
                 LIMIT 1",
                params![workspace_id, rel_path, start_ms, end_ms],
                row_to_file_revision,
            )
            .optional()?;
        if exact.is_some() || !case_insensitive {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT id, workspace_id, depot_path, rel_path, local_path, blob_sha,
                        existed, is_binary, mtime_ms, byte_len, observed_at_ms,
                        terminal_id, turn_num, source
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND LOWER(rel_path) = LOWER(?2) AND source = 'hook_pre'
                   AND observed_at_ms >= ?3 AND observed_at_ms <= ?4
                 ORDER BY observed_at_ms ASC, id ASC
                 LIMIT 1",
                params![workspace_id, rel_path, start_ms, end_ms],
                row_to_file_revision,
            )
            .optional()?;
        Ok(ci)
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
                        logical_turn, status, end_state, started_at_ms, ended_at_ms,
                        cl_number, file_count, added_total, deleted_total, materialized_at_ms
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
                    cl_number: String::new(),
                    file_count: None,
                    added_total: 0,
                    deleted_total: 0,
                    materialized_at_ms: None,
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
                cl_number: String::new(),
                file_count: None,
                added_total: 0,
                deleted_total: 0,
                materialized_at_ms: None,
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
                        logical_turn, status, end_state, started_at_ms, ended_at_ms,
                        cl_number, file_count, added_total, deleted_total, materialized_at_ms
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
                cl_number: String::new(),
                file_count: None,
                added_total: 0,
                deleted_total: 0,
                materialized_at_ms: None,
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
            cl_number: String::new(),
            file_count: None,
            added_total: 0,
            deleted_total: 0,
            materialized_at_ms: None,
        })
    }

    pub fn get_turn_by_id(&self, turn_id: i64) -> Result<Option<AgentTurnRecord>> {
        let rec = self
            .conn
            .query_row(
                "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                        logical_turn, status, end_state, started_at_ms, ended_at_ms,
                        cl_number, file_count, added_total, deleted_total, materialized_at_ms
                 FROM agent_turns
                 WHERE id = ?1",
                params![turn_id],
                row_to_agent_turn,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn set_turn_cl_if_empty(&self, turn_id: i64, cl_number: &str) -> Result<bool> {
        let cl = cl_number.trim();
        if cl.is_empty() {
            return Ok(false);
        }
        let norm_cl = if cl.eq_ignore_ascii_case("default") {
            "default"
        } else {
            cl
        };
        let changed = self.conn.execute(
            "UPDATE agent_turns
             SET cl_number = ?1
             WHERE id = ?2
               AND (cl_number = '' OR (cl_number = 'default' AND ?1 != 'default'))",
            params![norm_cl, turn_id],
        )?;
        Ok(changed > 0)
    }

    pub fn list_turns(
        &self,
        terminal_id: Option<&str>,
        workspace_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentTurnRecord>> {
        self.list_turns_filtered(terminal_id, workspace_id, None, limit)
    }

    pub fn list_turns_filtered(
        &self,
        terminal_id: Option<&str>,
        workspace_id: Option<&str>,
        cl_number: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentTurnRecord>> {
        let mut out = Vec::new();
        let limit_i64 = limit as i64;
        if let Some(raw_cl) = cl_number.map(str::trim).filter(|s| !s.is_empty()) {
            let is_unopened = raw_cl.eq_ignore_ascii_case("unopened");
            let norm_cl = if raw_cl.eq_ignore_ascii_case("default") {
                "default"
            } else {
                raw_cl
            };

            let mut param_values: Vec<rusqlite::types::Value> = Vec::new();
            let mut sql = String::from(
                "SELECT t.id, t.terminal_id, t.agent_name, t.workspace_id, t.raw_turn_start, t.raw_turn_end,
                        t.logical_turn, t.status, t.end_state, t.started_at_ms, t.ended_at_ms,
                        t.cl_number, t.file_count, t.added_total, t.deleted_total, t.materialized_at_ms
                 FROM agent_turns t
                 WHERE (",
            );

            if is_unopened {
                sql.push_str(
                    "EXISTS (SELECT 1 FROM turn_file_changes fc WHERE fc.turn_id = t.id",
                );
                if let Some(wid) = workspace_id {
                    sql.push_str(" AND fc.workspace_id = ?");
                    param_values.push(rusqlite::types::Value::Text(wid.to_string()));
                }
                sql.push_str(
                    " AND (fc.is_opened = 0 OR fc.cl_number = '')) \
                     OR t.status IN ('working', 'blocked') \
                     OR t.materialized_at_ms IS NULL)",
                );
            } else {
                sql.push_str("t.cl_number = ?");
                param_values.push(rusqlite::types::Value::Text(norm_cl.to_string()));
                sql.push_str(
                    " OR EXISTS (SELECT 1 FROM turn_file_changes fc WHERE fc.turn_id = t.id",
                );
                if let Some(wid) = workspace_id {
                    sql.push_str(" AND fc.workspace_id = ?");
                    param_values.push(rusqlite::types::Value::Text(wid.to_string()));
                }
                sql.push_str(" AND fc.cl_number = ?)");
                param_values.push(rusqlite::types::Value::Text(norm_cl.to_string()));
                sql.push_str(
                    " OR t.status IN ('working', 'blocked') \
                     OR t.materialized_at_ms IS NULL)",
                );
            }

            if let Some(tid) = terminal_id {
                sql.push_str(" AND t.terminal_id = ?");
                param_values.push(rusqlite::types::Value::Text(tid.to_string()));
            }
            if let Some(wid) = workspace_id {
                sql.push_str(" AND t.workspace_id = ?");
                param_values.push(rusqlite::types::Value::Text(wid.to_string()));
            }
            sql.push_str(" ORDER BY t.started_at_ms DESC, t.id DESC LIMIT ?");
            param_values.push(rusqlite::types::Value::Integer(limit_i64));

            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(param_values.iter()),
                row_to_agent_turn,
            )?;
            for row in rows {
                out.push(row?);
            }
            return Ok(out);
        }

        match (terminal_id, workspace_id) {
            (Some(tid), Some(wid)) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                            logical_turn, status, end_state, started_at_ms, ended_at_ms,
                            cl_number, file_count, added_total, deleted_total, materialized_at_ms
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
                            logical_turn, status, end_state, started_at_ms, ended_at_ms,
                            cl_number, file_count, added_total, deleted_total, materialized_at_ms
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
                            logical_turn, status, end_state, started_at_ms, ended_at_ms,
                            cl_number, file_count, added_total, deleted_total, materialized_at_ms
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
                            logical_turn, status, end_state, started_at_ms, ended_at_ms,
                            cl_number, file_count, added_total, deleted_total, materialized_at_ms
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

    pub fn save_materialized_turn_changes(
        &self,
        turn_id: i64,
        cl_number: &str,
        added_total: i64,
        deleted_total: i64,
        materialized_at_ms: i64,
        changes: &[TurnFileChangeRecord],
    ) -> Result<()> {
        let tx = self.begin_immediate()?;
        tx.execute(
            "DELETE FROM turn_file_changes WHERE turn_id = ?1",
            params![turn_id],
        )?;
        for c in changes {
            tx.execute(
                "INSERT OR REPLACE INTO turn_file_changes (
                    turn_id, workspace_id, cl_number, rel_path, depot_path, local_path,
                    action, file_type, is_opened, is_binary, existed_before, existed_after,
                    added, deleted, modified_at_ms, baseline_sha, current_sha, baseline_source,
                    diff_lines_json, diff_truncated, diff_note
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
                params![
                    turn_id,
                    c.workspace_id,
                    c.cl_number,
                    c.rel_path,
                    c.depot_path,
                    c.local_path,
                    c.action,
                    c.file_type,
                    if c.is_opened { 1 } else { 0 },
                    if c.is_binary { 1 } else { 0 },
                    if c.existed_before { 1 } else { 0 },
                    if c.existed_after { 1 } else { 0 },
                    c.added as i64,
                    c.deleted as i64,
                    c.modified_at_ms,
                    c.baseline_sha,
                    c.current_sha,
                    c.baseline_source,
                    c.diff_lines_json,
                    if c.diff_truncated { 1 } else { 0 },
                    c.diff_note,
                ],
            )?;
        }
        tx.execute(
            "UPDATE agent_turns
             SET cl_number = CASE WHEN ?1 != '' THEN ?1 ELSE cl_number END,
                 file_count = ?2,
                 added_total = ?3,
                 deleted_total = ?4,
                 materialized_at_ms = ?5
             WHERE id = ?6",
            params![
                cl_number,
                changes.len() as i64,
                added_total,
                deleted_total,
                materialized_at_ms,
                turn_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_turn_file_changes(
        &self,
        turn_id: i64,
        workspace_id: Option<&str>,
        cl_number: Option<&str>,
    ) -> Result<Vec<TurnFileChangeRecord>> {
        let mut out = Vec::new();
        let mut sql = String::from(
            "SELECT turn_id, workspace_id, cl_number, rel_path, depot_path, local_path,
                    action, file_type, is_opened, is_binary, existed_before, existed_after,
                    added, deleted, modified_at_ms, baseline_sha, current_sha, baseline_source,
                    diff_lines_json, diff_truncated, diff_note
             FROM turn_file_changes
             WHERE turn_id = ?",
        );
        let mut param_values: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Integer(turn_id)];

        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        if let Some(raw_cl) = cl_number.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_cl.eq_ignore_ascii_case("unopened") {
                sql.push_str(" AND (is_opened = 0 OR cl_number = '')");
            } else if raw_cl.eq_ignore_ascii_case("default") {
                sql.push_str(" AND cl_number = 'default'");
            } else {
                sql.push_str(" AND cl_number = ?");
                param_values.push(rusqlite::types::Value::Text(raw_cl.to_string()));
            }
        }
        sql.push_str(" ORDER BY modified_at_ms DESC, rel_path ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_values.iter()),
            row_to_turn_file_change,
        )?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn summarize_turn_file_changes_batch(
        &self,
        turn_ids: &[i64],
        workspace_id: Option<&str>,
        cl_number: Option<&str>,
    ) -> Result<std::collections::HashMap<i64, (usize, usize, usize)>> {
        let mut out = std::collections::HashMap::new();
        if turn_ids.is_empty() {
            return Ok(out);
        }
        let placeholders = vec!["?"; turn_ids.len()].join(", ");
        let mut sql = format!(
            "SELECT turn_id, COUNT(*), COALESCE(SUM(added), 0), COALESCE(SUM(deleted), 0)
             FROM turn_file_changes INDEXED BY idx_turn_fc_turn_ws_cl
             WHERE turn_id IN ({placeholders})"
        );
        let mut param_values: Vec<rusqlite::types::Value> = turn_ids
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(id))
            .collect();

        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        if let Some(raw_cl) = cl_number.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_cl.eq_ignore_ascii_case("unopened") {
                sql.push_str(" AND (is_opened = 0 OR cl_number = '')");
            } else if raw_cl.eq_ignore_ascii_case("default") {
                sql.push_str(" AND cl_number = 'default'");
            } else {
                sql.push_str(" AND cl_number = ?");
                param_values.push(rusqlite::types::Value::Text(raw_cl.to_string()));
            }
        }
        sql.push_str(" GROUP BY turn_id");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(param_values.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (
                    r.get::<_, i64>(1)?.max(0) as usize,
                    r.get::<_, i64>(2)?.max(0) as usize,
                    r.get::<_, i64>(3)?.max(0) as usize,
                ),
            ))
        })?;
        for row in rows {
            let (tid, summary) = row?;
            out.insert(tid, summary);
        }
        Ok(out)
    }

    /// Batched preview of top changed file basenames per turn (ordered by delta size DESC,
    /// then recency DESC, then path ASC) without reading diff payloads or blobs.
    pub fn list_turn_file_previews_batch(
        &self,
        turn_ids: &[i64],
        workspace_id: Option<&str>,
        cl_number: Option<&str>,
        max_per_turn: usize,
    ) -> Result<std::collections::HashMap<i64, Vec<String>>> {
        let mut out: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
        if turn_ids.is_empty() || max_per_turn == 0 {
            return Ok(out);
        }
        let placeholders = vec!["?"; turn_ids.len()].join(", ");
        let mut sql = format!(
            "SELECT turn_id, rel_path
             FROM turn_file_changes
             WHERE turn_id IN ({placeholders})"
        );
        let mut param_values: Vec<rusqlite::types::Value> = turn_ids
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(id))
            .collect();

        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        if let Some(raw_cl) = cl_number.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_cl.eq_ignore_ascii_case("unopened") {
                sql.push_str(" AND (is_opened = 0 OR cl_number = '')");
            } else if raw_cl.eq_ignore_ascii_case("default") {
                sql.push_str(" AND cl_number = 'default'");
            } else {
                sql.push_str(" AND cl_number = ?");
                param_values.push(rusqlite::types::Value::Text(raw_cl.to_string()));
            }
        }
        sql.push_str(" ORDER BY turn_id ASC, (added + deleted) DESC, modified_at_ms DESC, rel_path ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(param_values.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (tid, rel_path) = row?;
            let list = out.entry(tid).or_default();
            if list.len() >= max_per_turn {
                continue;
            }
            let base = rel_path
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(&rel_path)
                .to_string();
            if !list.iter().any(|existing| existing == &base) {
                list.push(base);
            }
        }
        Ok(out)
    }

    /// Lightweight metadata & SHA projection of `turn_file_changes` across a set of turns
    /// (never loads `diff_lines_json`), ordered chronologically by `turn_id ASC, rel_path ASC`.
    pub fn list_turn_file_changes_meta_for_turns(
        &self,
        turn_ids: &[i64],
        workspace_id: Option<&str>,
    ) -> Result<Vec<TurnFileChangeRecord>> {
        if turn_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; turn_ids.len()].join(", ");
        let mut sql = format!(
            "SELECT turn_id, workspace_id, cl_number, rel_path, depot_path, local_path,
                    action, file_type, is_opened, is_binary, existed_before, existed_after,
                    added, deleted, modified_at_ms, baseline_sha, current_sha, baseline_source,
                    NULL AS diff_lines_json, 0 AS diff_truncated, NULL AS diff_note
             FROM turn_file_changes
             WHERE turn_id IN ({placeholders})"
        );
        let mut param_values: Vec<rusqlite::types::Value> = turn_ids
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(id))
            .collect();
        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        sql.push_str(" ORDER BY turn_id ASC, rel_path ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_values.iter()),
            row_to_turn_file_change,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// List turns in chronological order (`started_at_ms ASC, id ASC`) within the inclusive
    /// `(start_ms, start_id) ..= (end_ms, end_id)` tuple bounds.
    pub fn list_turns_in_range(
        &self,
        terminal_id: Option<&str>,
        workspace_id: Option<&str>,
        start_ms: i64,
        start_id: i64,
        end_ms: i64,
        end_id: i64,
    ) -> Result<Vec<AgentTurnRecord>> {
        let mut sql = String::from(
            "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                    logical_turn, status, end_state, started_at_ms, ended_at_ms,
                    cl_number, file_count, added_total, deleted_total, materialized_at_ms
             FROM agent_turns
             WHERE (started_at_ms > ? OR (started_at_ms = ? AND id >= ?))
               AND (started_at_ms < ? OR (started_at_ms = ? AND id <= ?))",
        );
        let mut param_values: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(start_ms),
            rusqlite::types::Value::Integer(start_ms),
            rusqlite::types::Value::Integer(start_id),
            rusqlite::types::Value::Integer(end_ms),
            rusqlite::types::Value::Integer(end_ms),
            rusqlite::types::Value::Integer(end_id),
        ];
        if let Some(tid) = terminal_id {
            sql.push_str(" AND terminal_id = ?");
            param_values.push(rusqlite::types::Value::Text(tid.to_string()));
        }
        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        sql.push_str(" ORDER BY started_at_ms ASC, id ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_values.iter()),
            row_to_agent_turn,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn has_file_revisions_after(&self, workspace_id: &str, after_ms: i64) -> Result<bool> {
        let exists: i64 = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM file_revisions
                WHERE workspace_id = ?1 AND observed_at_ms > ?2
             )",
            params![workspace_id, after_ms],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn list_file_revision_paths_after(
        &self,
        workspace_id: &str,
        after_ms: i64,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT rel_path
             FROM file_revisions
             WHERE workspace_id = ?1 AND observed_at_ms > ?2",
        )?;
        let rows = stmt.query_map(params![workspace_id, after_ms], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lightweight metadata projection of `turn_file_changes` for freshness verification
    /// without reading `diff_lines_json`.
    pub fn list_turn_file_change_freshness(
        &self,
        turn_id: i64,
        workspace_id: Option<&str>,
        cl_number: Option<&str>,
    ) -> Result<Vec<(String, String, String, bool, Option<i64>)>> {
        let mut out = Vec::new();
        let mut sql = String::from(
            "SELECT workspace_id, rel_path, local_path, existed_after, modified_at_ms
             FROM turn_file_changes
             WHERE turn_id = ?",
        );
        let mut param_values: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Integer(turn_id)];
        if let Some(wid) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            param_values.push(rusqlite::types::Value::Text(wid.to_string()));
        }
        if let Some(raw_cl) = cl_number.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_cl.eq_ignore_ascii_case("unopened") {
                sql.push_str(" AND (is_opened = 0 OR cl_number = '')");
            } else if raw_cl.eq_ignore_ascii_case("default") {
                sql.push_str(" AND cl_number = 'default'");
            } else {
                sql.push_str(" AND cl_number = ?");
                param_values.push(rusqlite::types::Value::Text(raw_cl.to_string()));
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(param_values.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Aggregate `(workspace_id, cl)` turn & file counts across `turn_file_changes` and `agent_turns`
    /// for cross-facet CL switching (ignoring any active CL filter).
    pub fn list_turn_cl_facet_aggregates(
        &self,
        workspace_id: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Result<Vec<TurnClFacetAgg>> {
        let mut turn_stmt = self.conn.prepare(
            "SELECT workspace_id, cl_key, COUNT(DISTINCT turn_id) AS turn_count, MAX(activity_ms) AS last_activity_ms
             FROM (
                 SELECT fc.workspace_id AS workspace_id,
                        CASE WHEN fc.is_opened = 0 OR fc.cl_number = '' THEN 'unopened' ELSE fc.cl_number END AS cl_key,
                        fc.turn_id AS turn_id,
                        COALESCE(fc.modified_at_ms, t.ended_at_ms, t.started_at_ms) AS activity_ms
                 FROM turn_file_changes fc
                 INNER JOIN agent_turns t ON t.id = fc.turn_id
                 WHERE (?1 IS NULL OR fc.workspace_id = ?1)
                   AND (?2 IS NULL OR t.terminal_id = ?2)
                 UNION ALL
                 SELECT t.workspace_id AS workspace_id,
                        t.cl_number AS cl_key,
                        t.id AS turn_id,
                        COALESCE(t.ended_at_ms, t.started_at_ms) AS activity_ms
                 FROM agent_turns t
                 WHERE t.workspace_id IS NOT NULL
                   AND t.cl_number != ''
                   AND (?1 IS NULL OR t.workspace_id = ?1)
                   AND (?2 IS NULL OR t.terminal_id = ?2)
             )
             GROUP BY workspace_id, cl_key",
        )?;
        let mut map: std::collections::HashMap<(String, String), TurnClFacetAgg> =
            std::collections::HashMap::new();
        let turn_rows = turn_stmt.query_map(params![workspace_id, terminal_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as usize,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        for row in turn_rows {
            let (ws_id, cl, turn_count, last_activity_ms) = row?;
            map.insert(
                (ws_id.clone(), cl.clone()),
                TurnClFacetAgg {
                    workspace_id: ws_id,
                    cl,
                    turn_count,
                    file_count: 0,
                    last_activity_ms,
                },
            );
        }

        let mut file_stmt = self.conn.prepare(
            "SELECT fc.workspace_id,
                    CASE WHEN fc.is_opened = 0 OR fc.cl_number = '' THEN 'unopened' ELSE fc.cl_number END AS cl_key,
                    COUNT(DISTINCT fc.rel_path) AS file_count
             FROM turn_file_changes fc
             INNER JOIN agent_turns t ON t.id = fc.turn_id
             WHERE (?1 IS NULL OR fc.workspace_id = ?1)
               AND (?2 IS NULL OR t.terminal_id = ?2)
             GROUP BY fc.workspace_id, cl_key",
        )?;
        let file_rows = file_stmt.query_map(params![workspace_id, terminal_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as usize,
            ))
        })?;
        for row in file_rows {
            let (ws_id, cl, file_count) = row?;
            if let Some(entry) = map.get_mut(&(ws_id, cl)) {
                entry.file_count = file_count;
            }
        }

        Ok(map.into_values().collect())
    }

    pub fn list_recent_unopened_revision_stats(
        &self,
        workspace_id: &str,
        since_ms: i64,
        terminal_id: Option<&str>,
    ) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT rel_path, MAX(observed_at_ms)
             FROM file_revisions
             WHERE workspace_id = ?1
               AND observed_at_ms >= ?2
               AND depot_path IS NULL
               AND (?3 IS NULL OR terminal_id = ?3)
             GROUP BY rel_path",
        )?;
        let rows = stmt.query_map(params![workspace_id, since_ms, terminal_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_turn_file_change(
        &self,
        turn_id: i64,
        workspace_id: &str,
        rel_path: &str,
        case_insensitive: bool,
    ) -> Result<Option<TurnFileChangeRecord>> {
        let exact = self
            .conn
            .query_row(
                "SELECT turn_id, workspace_id, cl_number, rel_path, depot_path, local_path,
                        action, file_type, is_opened, is_binary, existed_before, existed_after,
                        added, deleted, modified_at_ms, baseline_sha, current_sha, baseline_source,
                        diff_lines_json, diff_truncated, diff_note
                 FROM turn_file_changes
                 WHERE turn_id = ?1 AND workspace_id = ?2 AND rel_path = ?3",
                params![turn_id, workspace_id, rel_path],
                row_to_turn_file_change,
            )
            .optional()?;
        if exact.is_some() || !case_insensitive {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT turn_id, workspace_id, cl_number, rel_path, depot_path, local_path,
                        action, file_type, is_opened, is_binary, existed_before, existed_after,
                        added, deleted, modified_at_ms, baseline_sha, current_sha, baseline_source,
                        diff_lines_json, diff_truncated, diff_note
                 FROM turn_file_changes
                 WHERE turn_id = ?1 AND workspace_id = ?2 AND LOWER(rel_path) = LOWER(?3)
                 LIMIT 1",
                params![turn_id, workspace_id, rel_path],
                row_to_turn_file_change,
            )
            .optional()?;
        Ok(ci)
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

    pub fn get_turn_baseline(
        &self,
        turn_id: i64,
        rel_path: &str,
        case_insensitive: bool,
    ) -> Result<Option<TurnFileBaselineRecord>> {
        let exact = self
            .conn
            .query_row(
                "SELECT turn_id, rel_path, depot_path, local_path, baseline_sha, existed
                 FROM turn_file_baselines
                 WHERE turn_id = ?1 AND rel_path = ?2",
                params![turn_id, rel_path],
                row_to_turn_file_baseline,
            )
            .optional()?;
        if exact.is_some() || !case_insensitive {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT turn_id, rel_path, depot_path, local_path, baseline_sha, existed
                 FROM turn_file_baselines
                 WHERE turn_id = ?1 AND LOWER(rel_path) = LOWER(?2)
                 LIMIT 1",
                params![turn_id, rel_path],
                row_to_turn_file_baseline,
            )
            .optional()?;
        Ok(ci)
    }

    pub fn list_turn_baselines_for_turns(
        &self,
        turn_ids: &[i64],
    ) -> Result<Vec<TurnFileBaselineRecord>> {
        if turn_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; turn_ids.len()].join(", ");
        let sql = format!(
            "SELECT turn_id, rel_path, depot_path, local_path, baseline_sha, existed
             FROM turn_file_baselines
             WHERE turn_id IN ({placeholders})
             ORDER BY turn_id ASC, rel_path ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut out = Vec::new();
        let rows = stmt.query_map(rusqlite::params_from_iter(turn_ids.iter()), row_to_turn_file_baseline)?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_file_revision_mtime(
        &self,
        id: i64,
        mtime_ms: i64,
        depot_path: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE file_revisions
             SET mtime_ms = ?1, depot_path = COALESCE(?2, depot_path)
             WHERE id = ?3",
            params![mtime_ms, depot_path, id],
        )?;
        Ok(())
    }

    pub fn delete_turn_baselines_for_paths(
        &self,
        turn_id: i64,
        rel_paths: &[String],
    ) -> Result<usize> {
        if rel_paths.is_empty() {
            return Ok(0);
        }
        let tx = self.begin_immediate()?;
        let mut deleted = 0usize;
        for rel_path in rel_paths {
            deleted += tx.execute(
                "DELETE FROM turn_file_baselines WHERE turn_id = ?1 AND rel_path = ?2",
                params![turn_id, rel_path],
            )?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn set_tracking_marker(
        &self,
        marker: &TrackingMarkerRecord,
        baselines: &[TrackingMarkerBaselineRecord],
    ) -> Result<()> {
        let tx = self.begin_immediate()?;
        tx.execute(
            "DELETE FROM tracking_marker_baselines WHERE workspace_id = ?1",
            params![marker.workspace_id],
        )?;
        tx.execute(
            "INSERT INTO tracking_markers (
                workspace_id, started_at_ms, label, anchor_turn_id, anchor_logical_turn, terminal_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(workspace_id) DO UPDATE SET
                started_at_ms = excluded.started_at_ms,
                label = excluded.label,
                anchor_turn_id = excluded.anchor_turn_id,
                anchor_logical_turn = excluded.anchor_logical_turn,
                terminal_id = excluded.terminal_id",
            params![
                marker.workspace_id,
                marker.started_at_ms,
                marker.label,
                marker.anchor_turn_id,
                marker.anchor_logical_turn,
                marker.terminal_id,
            ],
        )?;
        for b in baselines {
            tx.execute(
                "INSERT OR REPLACE INTO tracking_marker_baselines (
                    workspace_id, rel_path, depot_path, local_path, baseline_sha, existed
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    marker.workspace_id,
                    b.rel_path,
                    b.depot_path,
                    b.local_path,
                    b.baseline_sha,
                    if b.existed { 1 } else { 0 },
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_tracking_marker(&self, workspace_id: &str) -> Result<Option<TrackingMarkerRecord>> {
        let rec = self
            .conn
            .query_row(
                "SELECT workspace_id, started_at_ms, label, anchor_turn_id, anchor_logical_turn, terminal_id
                 FROM tracking_markers
                 WHERE workspace_id = ?1",
                params![workspace_id],
                row_to_tracking_marker,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn list_tracking_markers(&self) -> Result<Vec<TrackingMarkerRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, started_at_ms, label, anchor_turn_id, anchor_logical_turn, terminal_id
             FROM tracking_markers
             ORDER BY started_at_ms ASC, workspace_id ASC",
        )?;
        let rows = stmt.query_map([], row_to_tracking_marker)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn clear_tracking_marker(&self, workspace_id: &str) -> Result<bool> {
        let tx = self.begin_immediate()?;
        tx.execute(
            "DELETE FROM tracking_marker_baselines WHERE workspace_id = ?1",
            params![workspace_id],
        )?;
        let deleted = tx.execute(
            "DELETE FROM tracking_markers WHERE workspace_id = ?1",
            params![workspace_id],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn clear_all_tracking_markers(&self) -> Result<usize> {
        let tx = self.begin_immediate()?;
        tx.execute("DELETE FROM tracking_marker_baselines", [])?;
        let deleted = tx.execute("DELETE FROM tracking_markers", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    pub fn list_tracking_marker_baselines(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<TrackingMarkerBaselineRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, rel_path, depot_path, local_path, baseline_sha, existed
             FROM tracking_marker_baselines
             WHERE workspace_id = ?1
             ORDER BY rel_path ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id], row_to_tracking_marker_baseline)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_tracking_marker_baseline_ci(
        &self,
        workspace_id: &str,
        rel_path: &str,
        case_insensitive: bool,
    ) -> Result<Option<TrackingMarkerBaselineRecord>> {
        let exact = self
            .conn
            .query_row(
                "SELECT workspace_id, rel_path, depot_path, local_path, baseline_sha, existed
                 FROM tracking_marker_baselines
                 WHERE workspace_id = ?1 AND rel_path = ?2
                 LIMIT 1",
                params![workspace_id, rel_path],
                row_to_tracking_marker_baseline,
            )
            .optional()?;
        if exact.is_some() || !case_insensitive {
            return Ok(exact);
        }
        let ci = self
            .conn
            .query_row(
                "SELECT workspace_id, rel_path, depot_path, local_path, baseline_sha, existed
                 FROM tracking_marker_baselines
                 WHERE workspace_id = ?1 AND LOWER(rel_path) = LOWER(?2)
                 LIMIT 1",
                params![workspace_id, rel_path],
                row_to_tracking_marker_baseline,
            )
            .optional()?;
        Ok(ci)
    }

    pub fn count_tracking_marker_baselines(&self, workspace_id: &str) -> Result<usize> {
        let cnt: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tracking_marker_baselines WHERE workspace_id = ?1",
            params![workspace_id],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as usize)
    }

    /// Count turns on `workspace_id` (or all workspaces if `None`) whose activity overlaps
    /// strictly after `since_ms` (started >= since_ms, or still live, or ended > since_ms).
    pub fn count_turns_since(&self, workspace_id: Option<&str>, since_ms: i64) -> Result<usize> {
        let cnt: i64 = if let Some(wid) = workspace_id {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM agent_turns
                 WHERE workspace_id = ?1
                   AND (started_at_ms >= ?2 OR ended_at_ms > ?2 OR status IN ('working', 'blocked'))",
                params![wid, since_ms],
                |r| r.get(0),
            )?
        } else {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM agent_turns
                 WHERE started_at_ms >= ?1 OR ended_at_ms > ?1 OR status IN ('working', 'blocked')",
                params![since_ms],
                |r| r.get(0),
            )?
        };
        Ok(cnt.max(0) as usize)
    }

    pub fn list_turns_started_at_or_after(
        &self,
        workspace_id: &str,
        since_ms: i64,
    ) -> Result<Vec<AgentTurnRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end,
                    logical_turn, status, end_state, started_at_ms, ended_at_ms,
                    cl_number, file_count, added_total, deleted_total, materialized_at_ms
             FROM agent_turns
             WHERE workspace_id = ?1 AND started_at_ms >= ?2
             ORDER BY started_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id, since_ms], row_to_agent_turn)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let val = self
            .conn
            .query_row(
                "SELECT value FROM maintenance_meta WHERE key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO maintenance_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn content_blobs_total_bytes(&self) -> Result<i64> {
        let total: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(byte_len), 0) FROM content_blobs",
            [],
            |r| r.get(0),
        )?;
        Ok(total)
    }

    pub fn diff_cache_total_bytes(&self) -> Result<i64> {
        let total: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(diff_lines_json AS BLOB))), 0)
             FROM turn_file_changes
             WHERE diff_lines_json IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(total)
    }

    pub fn prune_recent_history(
        &self,
        retention_hours: u64,
        max_turns_per_ws: usize,
        now_ms: i64,
    ) -> Result<usize> {
        let stats = self.prune_recent_history_with_budget(
            retention_hours,
            max_turns_per_ws,
            DEFAULT_MAX_STORAGE_BYTES,
            now_ms,
        )?;
        Ok(stats.total_deleted())
    }

    pub fn prune_recent_history_with_budget(
        &self,
        retention_hours: u64,
        max_turns_per_ws: usize,
        max_storage_bytes: i64,
        now_ms: i64,
    ) -> Result<PruneStats> {
        let tx = self.begin_immediate()?;
        let stats = prune_recent_history_in_tx(
            &tx,
            retention_hours,
            max_turns_per_ws,
            max_storage_bytes,
            now_ms,
        )?;
        tx.commit()?;

        self.reclaim_pages_after_prune(stats.blobs_deleted + stats.diff_caches_cleared);
        Ok(stats)
    }

    pub fn maybe_prune_recent_history(
        &self,
        retention_hours: u64,
        max_turns_per_ws: usize,
        max_storage_mb: u64,
        now_ms: i64,
    ) -> Result<Option<PruneStats>> {
        let is_throttled = |last_str: Option<String>| -> bool {
            if let Some(s) = last_str {
                if let Ok(last_ms) = s.parse::<i64>() {
                    let within_interval =
                        now_ms >= last_ms && now_ms.saturating_sub(last_ms) < PRUNE_INTERVAL_MS;
                    let minor_clock_skew = now_ms < last_ms
                        && last_ms.saturating_sub(now_ms) < PRUNE_CLOCK_SKEW_TOLERANCE_MS;
                    return within_interval || minor_clock_skew;
                }
            }
            false
        };

        // Unlocked fast-path pre-check to avoid taking a reserved write lock on throttled hot calls.
        if is_throttled(self.get_meta("last_prune_ms")?) {
            return Ok(None);
        }

        let tx = self.begin_immediate()?;
        let last_str: Option<String> = tx
            .query_row(
                "SELECT value FROM maintenance_meta WHERE key = 'last_prune_ms'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if is_throttled(last_str) {
            tx.commit()?;
            return Ok(None);
        }

        let max_storage_bytes = (max_storage_mb.max(1) as i64).saturating_mul(1024 * 1024);
        let stats = prune_recent_history_in_tx(
            &tx,
            retention_hours,
            max_turns_per_ws,
            max_storage_bytes,
            now_ms,
        )?;
        tx.execute(
            "INSERT INTO maintenance_meta (key, value) VALUES ('last_prune_ms', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![now_ms.to_string()],
        )?;
        tx.commit()?;

        self.reclaim_pages_after_prune(stats.blobs_deleted + stats.diff_caches_cleared);
        Ok(Some(stats))
    }

    fn reclaim_pages_after_prune(&self, blobs_deleted: usize) {
        // 10. Bounded page reclamation (outside BEGIN IMMEDIATE tx).
        // Run incremental_vacuum before wal_checkpoint so one passive checkpoint
        // covers both prune deletions and pages moved by incremental_vacuum.
        let freelist: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);
        let vacuumed = freelist >= 512;
        if vacuumed {
            let _ = self.conn.execute_batch("PRAGMA incremental_vacuum(256);");
        }
        if blobs_deleted > 0 || vacuumed {
            let _ = self
                .conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
        }
    }
}

fn prune_recent_history_in_tx(
    tx: &Transaction<'_>,
    retention_hours: u64,
    max_turns_per_ws: usize,
    max_storage_bytes: i64,
    now_ms: i64,
) -> Result<PruneStats> {
    let retention_ms = retention_hours
        .min((i64::MAX / 3_600_000) as u64) as i64
        * 3_600_000;
    let cutoff_ms = now_ms.saturating_sub(retention_ms);
    let abandoned_cutoff_ms = now_ms.saturating_sub(ABANDONED_TURN_AGE_MS);
    let zero_edit_cutoff_ms = now_ms.saturating_sub(ZERO_EDIT_TURN_MIN_AGE_MS);

    let mut stats = PruneStats::default();

    // 1. Auto-close abandoned `working` and `blocked` turns older than 24h while
    // preserving existing ended_at_ms on `blocked` turns and in-turn edit timestamps
    // on crashed `working` turns.
    stats.abandoned_turns_closed = tx.execute(
        "UPDATE agent_turns
         SET status = 'abandoned',
             end_state = 'abandoned',
             ended_at_ms = COALESCE(
                 ended_at_ms,
                 (SELECT MAX(fr.observed_at_ms)
                  FROM file_revisions fr
                  WHERE fr.workspace_id = agent_turns.workspace_id
                    AND (fr.terminal_id = agent_turns.terminal_id OR fr.terminal_id IS NULL)
                    AND fr.observed_at_ms >= agent_turns.started_at_ms
                    AND fr.observed_at_ms <= agent_turns.started_at_ms + ?2),
                 started_at_ms
             )
         WHERE status IN ('working', 'blocked')
           AND COALESCE(ended_at_ms, started_at_ms) < ?1",
        params![abandoned_cutoff_ms, ABANDONED_TURN_AGE_MS],
    )?;

    // 2. Age TTL prune (never deleting live working/blocked turns)
    stats.turns_deleted += tx.execute(
        "DELETE FROM agent_turns
         WHERE status NOT IN ('working', 'blocked')
           AND COALESCE(ended_at_ms, started_at_ms) < ?1",
        params![cutoff_ms],
    )?;
    stats.revisions_deleted += tx.execute(
        "DELETE FROM file_revisions WHERE observed_at_ms < ?1",
        params![cutoff_ms],
    )?;
    stats.depot_blobs_deleted += tx.execute(
        "DELETE FROM depot_rev_blobs WHERE fetched_at_ms < ?1",
        params![cutoff_ms],
    )?;

    // 3. Zero-edit turn compaction (>1h old, 0 baselines, 0 materialized changes, 0 in-turn revisions, keep 3 newest per (ws, terminal))
    stats.zero_edit_turns_deleted += tx.execute(
        "DELETE FROM agent_turns
         WHERE id IN (
             SELECT id FROM (
                 SELECT t.id,
                        COALESCE(t.ended_at_ms, t.started_at_ms) AS end_ts,
                        ROW_NUMBER() OVER (
                            PARTITION BY COALESCE(t.workspace_id, ''), t.terminal_id
                            ORDER BY t.started_at_ms DESC, t.id DESC
                        ) AS rn
                 FROM agent_turns t
                 WHERE t.status NOT IN ('working', 'blocked')
                   AND NOT EXISTS (
                       SELECT 1 FROM turn_file_baselines tb WHERE tb.turn_id = t.id
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM turn_file_changes fc WHERE fc.turn_id = t.id
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM file_revisions fr
                       WHERE fr.workspace_id = t.workspace_id
                         AND fr.observed_at_ms BETWEEN t.started_at_ms AND COALESCE(t.ended_at_ms, t.started_at_ms)
                   )
             )
             WHERE rn > ?1 AND end_ts < ?2
         )",
        params![ZERO_EDIT_TURNS_KEEP_PER_TERM, zero_edit_cutoff_ms],
    )?;

    // 4. Per-workspace turn cap (never deleting live working/blocked turns)
    stats.turns_deleted += tx.execute(
        "DELETE FROM agent_turns
         WHERE id IN (
             SELECT id FROM (
                 SELECT id,
                        ROW_NUMBER() OVER (
                            PARTITION BY workspace_id
                            ORDER BY started_at_ms DESC, id DESC
                        ) AS rn
                 FROM agent_turns
                 WHERE status NOT IN ('working', 'blocked')
             )
             WHERE rn > ?1
         )",
        params![max_turns_per_ws as i64],
    )?;

    // 5. Per-file revision cap (keep latest + top 30, evicting noisy poll/tick revisions first)
    stats.revisions_deleted += tx.execute(
        "DELETE FROM file_revisions
         WHERE id IN (
             SELECT id FROM (
                 SELECT id,
                        ROW_NUMBER() OVER (
                            PARTITION BY workspace_id, rel_path
                            ORDER BY
                                CASE WHEN is_latest = 1 THEN 0 ELSE 1 END ASC,
                                CASE WHEN source IN ('tree_poll', 'checkpoint_tick', 'poll') THEN 1 ELSE 0 END ASC,
                                observed_at_ms DESC,
                                id DESC
                        ) AS keep_rn
                 FROM (
                     SELECT id, workspace_id, rel_path, source, observed_at_ms,
                            CASE WHEN ROW_NUMBER() OVER (
                                PARTITION BY workspace_id, rel_path
                                ORDER BY observed_at_ms DESC, id DESC
                            ) = 1 THEN 1 ELSE 0 END AS is_latest
                     FROM file_revisions
                 )
             )
             WHERE keep_rn > ?1
         )",
        params![MAX_REVISIONS_PER_FILE as i64],
    )?;

    // 6. depot_rev_blobs LRU cap (keep 500 most recently fetched)
    stats.depot_blobs_deleted += tx.execute(
        "DELETE FROM depot_rev_blobs
         WHERE rowid IN (
             SELECT rowid FROM (
                 SELECT rowid,
                        ROW_NUMBER() OVER (
                            ORDER BY fetched_at_ms DESC, rowid DESC
                        ) AS rn
                 FROM depot_rev_blobs
             )
             WHERE rn > ?1
         )",
        params![MAX_DEPOT_REV_BLOBS as i64],
    )?;

    // 7. Stale non-recent operational table bounds (30 days; never touch active overlaps,
    // pending/approved approvals, workspaces, changelists, or hash-chained audit_events)
    if let Some(ops_cutoff_dt) =
        DateTime::<Utc>::from_timestamp_millis(now_ms.saturating_sub(STALE_OPS_RETENTION_MS))
    {
        let ops_cutoff = ops_cutoff_dt.to_rfc3339();
        stats.stale_overlaps_deleted += tx.execute(
            "DELETE FROM overlap_events
             WHERE resolved_at IS NOT NULL AND resolved_at < ?1",
            params![ops_cutoff],
        )?;
        stats.stale_approvals_deleted += tx.execute(
            "DELETE FROM policy_approvals
             WHERE status IN ('consumed', 'denied')
               AND COALESCE(decided_at, created_at) < ?1",
            params![ops_cutoff],
        )?;
    }

    // 8. GC unreferenced content_blobs
    stats.blobs_deleted += gc_unreferenced_blobs_tx(tx)?;

    // 9. Hard storage budget enforcement (accounts for content_blobs + cached diff_lines_json)
    if max_storage_bytes > 0 {
        // Stage A: evict oldest 50% of depot_rev_blobs + GC until empty or under budget
        while total_storage_bytes_tx(tx)? > max_storage_bytes {
            let depot_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM depot_rev_blobs",
                [],
                |r| r.get(0),
            )?;
            if depot_count <= 0 {
                break;
            }
            let to_delete = ((depot_count + 1) / 2).max(1);
            let deleted = tx.execute(
                "DELETE FROM depot_rev_blobs
                 WHERE rowid IN (
                     SELECT rowid FROM depot_rev_blobs
                     ORDER BY fetched_at_ms ASC, rowid ASC
                     LIMIT ?1
                 )",
                params![to_delete],
            )?;
            if deleted == 0 {
                break;
            }
            stats.depot_blobs_deleted += deleted;
            stats.blobs_deleted += gc_unreferenced_blobs_tx(tx)?;
        }

        // Stage A2: clear cached diff_lines_json on oldest completed turns' turn_file_changes
        // (keeps turn metadata, CL attribution, and file counts intact; diffs remain recomputable from content_blobs)
        while total_storage_bytes_tx(tx)? > max_storage_bytes {
            let oldest_turn_with_diffs: Option<i64> = tx
                .query_row(
                    "SELECT t.id
                     FROM agent_turns t
                     WHERE t.status NOT IN ('working', 'blocked')
                       AND EXISTS (
                           SELECT 1 FROM turn_file_changes fc
                           WHERE fc.turn_id = t.id AND fc.diff_lines_json IS NOT NULL
                       )
                     ORDER BY t.started_at_ms ASC, t.id ASC
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(turn_id) = oldest_turn_with_diffs else {
                break;
            };
            let cleared = tx.execute(
                "UPDATE turn_file_changes
                 SET diff_lines_json = NULL
                 WHERE turn_id = ?1 AND diff_lines_json IS NOT NULL",
                params![turn_id],
            )?;
            if cleared == 0 {
                break;
            }
            stats.diff_caches_cleared += cleared;
        }

        // Stage B: evict oldest file_revisions (always preserving single latest per
        // (workspace_id, rel_path) AND any revision belonging to newest/live turn per workspace)
        while total_storage_bytes_tx(tx)? > max_storage_bytes {
            let evictable_ids: Vec<i64> = {
                let mut stmt = tx.prepare(
                    "SELECT fr.id
                     FROM (
                         SELECT id, workspace_id, rel_path, observed_at_ms,
                                ROW_NUMBER() OVER (
                                    PARTITION BY workspace_id, rel_path
                                    ORDER BY observed_at_ms DESC, id DESC
                                ) AS latest_rn
                         FROM file_revisions
                     ) fr
                     WHERE fr.latest_rn > 1
                       AND NOT EXISTS (
                           SELECT 1
                           FROM (
                               SELECT id, workspace_id, started_at_ms, ended_at_ms, status,
                                      ROW_NUMBER() OVER (
                                          PARTITION BY workspace_id
                                          ORDER BY started_at_ms DESC, id DESC
                                      ) AS ws_rn
                               FROM agent_turns
                               WHERE workspace_id IS NOT NULL
                           ) pt
                           WHERE pt.workspace_id = fr.workspace_id
                             AND (pt.ws_rn = 1 OR pt.status IN ('working', 'blocked'))
                             AND fr.observed_at_ms >= pt.started_at_ms
                             AND (pt.ended_at_ms IS NULL OR fr.observed_at_ms <= pt.ended_at_ms)
                       )
                     ORDER BY fr.observed_at_ms ASC, fr.id ASC",
                )?;
                let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row?);
                }
                ids
            };
            if evictable_ids.is_empty() {
                break;
            }
            let batch_len = ((evictable_ids.len() + 1) / 2).max(1);
            let mut deleted = 0usize;
            for id in evictable_ids.into_iter().take(batch_len) {
                deleted += tx.execute("DELETE FROM file_revisions WHERE id = ?1", params![id])?;
            }
            if deleted == 0 {
                break;
            }
            stats.revisions_deleted += deleted;
            stats.blobs_deleted += gc_unreferenced_blobs_tx(tx)?;
        }

        // Stage C: evict oldest completed agent_turns (never working/blocked, always preserving
        // at least the 1 most recent completed turn per workspace_id) + GC
        while total_storage_bytes_tx(tx)? > max_storage_bytes {
            let oldest_evictable_turn: Option<i64> = tx
                .query_row(
                    "SELECT id FROM (
                         SELECT id, started_at_ms,
                                ROW_NUMBER() OVER (
                                    PARTITION BY workspace_id
                                    ORDER BY started_at_ms DESC, id DESC
                                ) AS rn
                         FROM agent_turns
                         WHERE status NOT IN ('working', 'blocked')
                     )
                     WHERE rn > 1
                     ORDER BY started_at_ms ASC, id ASC
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(turn_id) = oldest_evictable_turn else {
                break;
            };
            let deleted = tx.execute(
                "DELETE FROM agent_turns WHERE id = ?1",
                params![turn_id],
            )?;
            if deleted == 0 {
                break;
            }
            stats.turns_deleted += deleted;
            stats.blobs_deleted += gc_unreferenced_blobs_tx(tx)?;
        }
    }

    stats.remaining_blob_bytes = total_storage_bytes_tx(tx)?;
    Ok(stats)
}

fn gc_unreferenced_blobs_tx(tx: &Transaction<'_>) -> Result<usize> {
    let deleted = tx.execute(
        "DELETE FROM content_blobs
         WHERE NOT EXISTS (SELECT 1 FROM file_revisions fr WHERE fr.blob_sha = content_blobs.sha256)
           AND NOT EXISTS (SELECT 1 FROM depot_rev_blobs dr WHERE dr.blob_sha = content_blobs.sha256)
           AND NOT EXISTS (SELECT 1 FROM turn_file_baselines tb WHERE tb.baseline_sha = content_blobs.sha256)
           AND NOT EXISTS (SELECT 1 FROM turn_file_changes fc WHERE fc.baseline_sha = content_blobs.sha256 OR fc.current_sha = content_blobs.sha256)
           AND NOT EXISTS (SELECT 1 FROM tracking_marker_baselines mb WHERE mb.baseline_sha = content_blobs.sha256)",
        [],
    )?;
    Ok(deleted)
}

fn blob_bytes_tx(tx: &Transaction<'_>) -> Result<i64> {
    let total: i64 = tx.query_row(
        "SELECT COALESCE(SUM(byte_len), 0) FROM content_blobs",
        [],
        |r| r.get(0),
    )?;
    Ok(total)
}

fn total_storage_bytes_tx(tx: &Transaction<'_>) -> Result<i64> {
    let blob_bytes = blob_bytes_tx(tx)?;
    let diff_json_bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(LENGTH(CAST(diff_lines_json AS BLOB))), 0)
         FROM turn_file_changes
         WHERE diff_lines_json IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(blob_bytes.saturating_add(diff_json_bytes))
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
        cl_number: r.get(11)?,
        file_count: r.get(12)?,
        added_total: r.get(13)?,
        deleted_total: r.get(14)?,
        materialized_at_ms: r.get(15)?,
    })
}

fn row_to_turn_file_change(r: &rusqlite::Row<'_>) -> rusqlite::Result<TurnFileChangeRecord> {
    Ok(TurnFileChangeRecord {
        turn_id: r.get(0)?,
        workspace_id: r.get(1)?,
        cl_number: r.get(2)?,
        rel_path: r.get(3)?,
        depot_path: r.get(4)?,
        local_path: r.get(5)?,
        action: r.get(6)?,
        file_type: r.get(7)?,
        is_opened: r.get::<_, i64>(8)? != 0,
        is_binary: r.get::<_, i64>(9)? != 0,
        existed_before: r.get::<_, i64>(10)? != 0,
        existed_after: r.get::<_, i64>(11)? != 0,
        added: r.get::<_, i64>(12)?.max(0) as usize,
        deleted: r.get::<_, i64>(13)?.max(0) as usize,
        modified_at_ms: r.get(14)?,
        baseline_sha: r.get(15)?,
        current_sha: r.get(16)?,
        baseline_source: r.get(17)?,
        diff_lines_json: r.get(18)?,
        diff_truncated: r.get::<_, i64>(19)? != 0,
        diff_note: r.get(20)?,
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

fn row_to_tracking_marker(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrackingMarkerRecord> {
    Ok(TrackingMarkerRecord {
        workspace_id: r.get(0)?,
        started_at_ms: r.get(1)?,
        label: r.get(2)?,
        anchor_turn_id: r.get(3)?,
        anchor_logical_turn: r.get(4)?,
        terminal_id: r.get(5)?,
    })
}

fn row_to_tracking_marker_baseline(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<TrackingMarkerBaselineRecord> {
    Ok(TrackingMarkerBaselineRecord {
        workspace_id: r.get(0)?,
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

        let auto_vac: i64 = store
            .conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        assert_eq!(auto_vac, 2, "version==0 legacy DB must upgrade to INCREMENTAL auto_vacuum");
        let uv: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA_VERSION);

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

    #[test]
    fn test_migrate_v2_to_v3_creates_maintenance_meta_and_incremental_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v2_upgrade.db");
        {
            // Simulate a fresh v3 DB having auto_vacuum = INCREMENTAL (2)
            let fresh_path = dir.path().join("fresh.db");
            let fresh = Store::open(&fresh_path).unwrap();
            let auto_vac: i64 = fresh
                .conn
                .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .unwrap();
            assert_eq!(auto_vac, 2, "new DB should have auto_vacuum = INCREMENTAL (2)");
            fresh.set_meta("test_key", "v1").unwrap();
            assert_eq!(fresh.get_meta("test_key").unwrap().as_deref(), Some("v1"));
            fresh.set_meta("test_key", "v2").unwrap();
            assert_eq!(fresh.get_meta("test_key").unwrap().as_deref(), Some("v2"));
        }

        // Simulate an existing v2 DB missing maintenance_meta
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(INIT_SQL).unwrap();
            conn.execute_batch("DROP TABLE maintenance_meta; PRAGMA user_version = 2;")
                .unwrap();
        }
        let upgraded = Store::open(&db_path).unwrap();
        let ver: i64 = upgraded
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert!(upgraded.get_meta("last_prune_ms").unwrap().is_none());
        upgraded.set_meta("last_prune_ms", "12345").unwrap();
        assert_eq!(
            upgraded.get_meta("last_prune_ms").unwrap().as_deref(),
            Some("12345")
        );
    }

    #[test]
    fn test_prune_cross_session_ttl_and_abandoned_working_turn_autoclose() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let day_ms: i64 = 24 * hour_ms;
        let now_ms: i64 = 20 * day_ms;

        // 5-day-old completed turn (with a baseline so it's not a zero-edit turn) -> survives 7-day (168h) TTL
        let sha_5d = store.put_content_blob(b"friday edit").unwrap();
        let t_5d = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "done", now_ms - 5 * day_ms)
            .unwrap();
        store
            .upsert_turn_baselines(
                t_5d.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_5d.id,
                    rel_path: "src/fri.rs".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/src/fri.rs".into(),
                    baseline_sha: Some(sha_5d.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // 8-day-old completed turn -> pruned by 7-day TTL
        let t_8d = store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "done", now_ms - 8 * day_ms)
            .unwrap();

        // Abandoned working turn (>24h old, 30h ago) -> auto-closed as 'abandoned' and kept within 7-day TTL
        let (t_abandoned, _) = store
            .begin_or_continue_turn("term-crash", "claude", Some("ws-1"), 1, now_ms - 30 * hour_ms, 0)
            .unwrap();
        // Give it a baseline so zero-edit compaction won't delete it right away
        let sha_ab = store.put_content_blob(b"crashed edit").unwrap();
        store
            .upsert_turn_baselines(
                t_abandoned.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_abandoned.id,
                    rel_path: "src/crash.rs".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/src/crash.rs".into(),
                    baseline_sha: Some(sha_ab),
                    existed: true,
                }],
            )
            .unwrap();

        // Active working turn (2h old) -> stays 'working'
        let (t_live, _) = store
            .begin_or_continue_turn("term-live", "claude", Some("ws-1"), 1, now_ms - 2 * hour_ms, 0)
            .unwrap();

        let stats = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();

        assert_eq!(stats.abandoned_turns_closed, 1);
        assert!(store.get_turn_by_id(t_5d.id).unwrap().is_some(), "5-day turn should survive 7-day TTL");
        assert!(store.get_turn_by_id(t_8d.id).unwrap().is_none(), "8-day turn should be pruned");

        let closed = store.get_turn_by_id(t_abandoned.id).unwrap().unwrap();
        assert_eq!(closed.status, "abandoned");
        assert_eq!(closed.end_state.as_deref(), Some("abandoned"));
        assert_eq!(closed.ended_at_ms, Some(closed.started_at_ms));

        let live = store.get_turn_by_id(t_live.id).unwrap().unwrap();
        assert_eq!(live.status, "working");
    }

    #[test]
    fn test_prune_zero_edit_turn_compaction() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let now_ms: i64 = 100 * hour_ms;

        // 5 zero-edit completed turns >1h old for (ws-1, term-1)
        let mut zero_ids = Vec::new();
        for i in 1..=5i64 {
            let ts = now_ms - (10 - i) * hour_ms; // 9h, 8h, 7h, 6h, 5h ago
            let t = store
                .finish_turn("term-1", "claude", Some("ws-1"), i, "done", ts)
                .unwrap();
            zero_ids.push(t.id);
        }

        // 1 older editing turn (12h ago) with a baseline -> must be kept
        let sha = store.put_content_blob(b"edited").unwrap();
        let t_edit_base = store
            .finish_turn("term-1", "claude", Some("ws-1"), 99, "done", now_ms - 12 * hour_ms)
            .unwrap();
        store
            .upsert_turn_baselines(
                t_edit_base.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_edit_base.id,
                    rel_path: "src/edited.rs".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/src/edited.rs".into(),
                    baseline_sha: Some(sha.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // 1 older turn (11h ago) with 0 baselines but 1 in-turn file_revision -> must be kept
        let t_edit_rev = store
            .finish_turn("term-1", "claude", Some("ws-1"), 100, "done", now_ms - 11 * hour_ms)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: None,
                rel_path: "src/rev.rs".into(),
                local_path: "/tmp/ws-1/src/rev.rs".into(),
                blob_sha: Some(sha),
                existed: true,
                is_binary: false,
                mtime_ms: now_ms - 11 * hour_ms,
                byte_len: 6,
                observed_at_ms: now_ms - 11 * hour_ms,
                terminal_id: Some("term-1".into()),
                turn_num: Some(100),
                source: "hook_post".into(),
            })
            .unwrap();

        // 1 zero-edit turn <1h old (10m ago) -> never compacted even if >3 total
        let t_recent_zero = store
            .finish_turn("term-1", "claude", Some("ws-1"), 6, "done", now_ms - 600_000)
            .unwrap();

        let stats = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();

        // 6 total zero-edit turns (t_recent_zero + 5 older). Top 3 kept: t_recent_zero, zero_ids[4], zero_ids[3].
        // Older 3 (>1h old): zero_ids[0], zero_ids[1], zero_ids[2] are deleted.
        assert_eq!(stats.zero_edit_turns_deleted, 3);
        assert!(store.get_turn_by_id(zero_ids[0]).unwrap().is_none());
        assert!(store.get_turn_by_id(zero_ids[1]).unwrap().is_none());
        assert!(store.get_turn_by_id(zero_ids[2]).unwrap().is_none());
        assert!(store.get_turn_by_id(zero_ids[3]).unwrap().is_some());
        assert!(store.get_turn_by_id(zero_ids[4]).unwrap().is_some());
        assert!(store.get_turn_by_id(t_recent_zero.id).unwrap().is_some());
        assert!(store.get_turn_by_id(t_edit_base.id).unwrap().is_some());
        assert!(store.get_turn_by_id(t_edit_rev.id).unwrap().is_some());
    }

    #[test]
    fn test_prune_per_file_revision_cap_and_depot_blob_lru_cap() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let now_ms: i64 = 10_000_000;
        let mut important_ids = Vec::new();
        let mut latest_poll_id = 0i64;

        // Insert 20 turn_end/hook_post revisions + 20 tree_poll revisions (40 total for same file),
        // with the very newest revision being a tree_poll so we verify latest is ALWAYS kept.
        for i in 0..20i64 {
            let sha = store
                .put_content_blob(format!("important-{i}").as_bytes())
                .unwrap();
            let id = store
                .insert_file_revision(&FileRevisionRecord {
                    id: 0,
                    workspace_id: "ws-1".into(),
                    depot_path: None,
                    rel_path: "src/hot.rs".into(),
                    local_path: "/tmp/ws-1/src/hot.rs".into(),
                    blob_sha: Some(sha),
                    existed: true,
                    is_binary: false,
                    mtime_ms: now_ms - 500_000 + i * 1_000,
                    byte_len: 12,
                    observed_at_ms: now_ms - 500_000 + i * 1_000,
                    terminal_id: Some("term-1".into()),
                    turn_num: Some(i),
                    source: if i % 2 == 0 { "turn_end" } else { "hook_post" }.into(),
                })
                .unwrap();
            important_ids.push(id);
        }
        for i in 0..20i64 {
            let sha = store
                .put_content_blob(format!("poll-{i}").as_bytes())
                .unwrap();
            let id = store
                .insert_file_revision(&FileRevisionRecord {
                    id: 0,
                    workspace_id: "ws-1".into(),
                    depot_path: None,
                    rel_path: "src/hot.rs".into(),
                    local_path: "/tmp/ws-1/src/hot.rs".into(),
                    blob_sha: Some(sha),
                    existed: true,
                    is_binary: false,
                    mtime_ms: now_ms - 200_000 + i * 1_000,
                    byte_len: 7,
                    observed_at_ms: now_ms - 200_000 + i * 1_000,
                    terminal_id: None,
                    turn_num: None,
                    source: "tree_poll".into(),
                })
                .unwrap();
            latest_poll_id = id;
        }

        // Insert 520 depot_rev_blobs
        let depot_sha = store.put_content_blob(b"depot payload").unwrap();
        for i in 1..=520i64 {
            store
                .put_depot_rev_blob(&DepotRevBlobRecord {
                    depot_path: format!("//depot/Game/File{i}.cpp"),
                    have_rev: 1,
                    blob_sha: Some(depot_sha.clone()),
                    is_binary: false,
                    byte_len: 13,
                    fetched_at_ms: now_ms - 1_000_000 + i,
                })
                .unwrap();
        }

        let stats = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();

        assert_eq!(stats.revisions_deleted, 10);
        assert_eq!(stats.depot_blobs_deleted, 20);

        let remaining_revs = store.list_recent_file_revisions("ws-1", 0, None).unwrap();
        assert_eq!(remaining_revs.len(), MAX_REVISIONS_PER_FILE);
        // All 20 important revisions survived + the single newest tree_poll survived
        for imp_id in &important_ids {
            assert!(
                remaining_revs.iter().any(|r| r.id == *imp_id),
                "expected important revision #{imp_id} to survive before noisy poll revisions"
            );
        }
        assert!(
            remaining_revs.iter().any(|r| r.id == latest_poll_id),
            "expected newest revision to always be preserved"
        );

        let depot_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM depot_rev_blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(depot_count, MAX_DEPOT_REV_BLOBS as i64);
        assert!(store
            .get_depot_rev_blob("//depot/Game/File1.cpp", 1)
            .unwrap()
            .is_none());
        assert!(store
            .get_depot_rev_blob("//depot/Game/File520.cpp", 1)
            .unwrap()
            .is_some());
    }

    #[test]
    fn test_prune_hard_storage_budget_stage_a_b_c_preserves_latest_and_live() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let now_ms: i64 = 50_000_000;
        let mk_blob = |tag: u8, len: usize| -> String {
            let mut data = vec![tag; len];
            data[0] = tag;
            store.put_content_blob(&data).unwrap()
        };

        // Stage A candidates: 2 depot blobs (1000 bytes each)
        let sha_dep1 = mk_blob(b'A', 1000);
        let sha_dep2 = mk_blob(b'B', 1000);
        store
            .put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path: "//depot/Game/D1.cpp".into(),
                have_rev: 1,
                blob_sha: Some(sha_dep1.clone()),
                is_binary: false,
                byte_len: 1000,
                fetched_at_ms: now_ms - 50_000,
            })
            .unwrap();
        store
            .put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path: "//depot/Game/D2.cpp".into(),
                have_rev: 1,
                blob_sha: Some(sha_dep2.clone()),
                is_binary: false,
                byte_len: 1000,
                fetched_at_ms: now_ms - 40_000,
            })
            .unwrap();

        // Stage B candidates: 2 old revisions + 1 latest revision of same file (1000 bytes each)
        let sha_rev_old1 = mk_blob(b'C', 1000);
        let sha_rev_old2 = mk_blob(b'D', 1000);
        let sha_rev_latest = mk_blob(b'E', 1000);
        for (idx, sha) in [(&sha_rev_old1, 1), (&sha_rev_old2, 2), (&sha_rev_latest, 3)]
            .into_iter()
            .map(|(s, i)| (i, s))
        {
            store
                .insert_file_revision(&FileRevisionRecord {
                    id: 0,
                    workspace_id: "ws-1".into(),
                    depot_path: None,
                    rel_path: "src/main.rs".into(),
                    local_path: "/tmp/ws-1/src/main.rs".into(),
                    blob_sha: Some(sha.clone()),
                    existed: true,
                    is_binary: false,
                    mtime_ms: now_ms - 30_000 + idx * 1_000,
                    byte_len: 1000,
                    observed_at_ms: now_ms - 30_000 + idx * 1_000,
                    terminal_id: Some("term-1".into()),
                    turn_num: Some(idx),
                    source: "turn_end".into(),
                })
                .unwrap();
        }

        // Stage C candidates: 2 older completed turns + 1 newest completed turn + 1 working + 1 blocked (1000 bytes each)
        let sha_t1 = mk_blob(b'F', 1000);
        let sha_t2 = mk_blob(b'G', 1000);
        let sha_t3_newest_done = mk_blob(b'H', 1000);
        let sha_t_working = mk_blob(b'I', 1000);
        let sha_t_blocked = mk_blob(b'J', 1000);

        let t1 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "done", now_ms - 20_000)
            .unwrap();
        let t2 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "done", now_ms - 15_000)
            .unwrap();
        let t3 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 3, "done", now_ms - 10_000)
            .unwrap();
        let (t_working, _) = store
            .begin_or_continue_turn("term-live", "claude", Some("ws-1"), 1, now_ms - 5_000, 0)
            .unwrap();
        let (t_blocked_start, _) = store
            .begin_or_continue_turn("term-blk", "claude", Some("ws-1"), 1, now_ms - 4_000, 0)
            .unwrap();
        let t_blocked = store
            .finish_turn("term-blk", "claude", Some("ws-1"), 1, "blocked", now_ms - 3_000)
            .unwrap();
        assert_eq!(t_blocked.id, t_blocked_start.id);

        for (tid, rel, sha) in [
            (t1.id, "f1.rs", &sha_t1),
            (t2.id, "f2.rs", &sha_t2),
            (t3.id, "f3.rs", &sha_t3_newest_done),
            (t_working.id, "fw.rs", &sha_t_working),
            (t_blocked.id, "fb.rs", &sha_t_blocked),
        ] {
            store
                .upsert_turn_baselines(
                    tid,
                    &[TurnFileBaselineRecord {
                        turn_id: tid,
                        rel_path: rel.into(),
                        depot_path: None,
                        local_path: format!("/tmp/ws-1/{rel}"),
                        baseline_sha: Some(sha.clone()),
                        existed: true,
                    }],
                )
                .unwrap();
        }

        // Initial total: 10 blobs * 1000 bytes = 10,000 bytes
        assert_eq!(store.content_blobs_total_bytes().unwrap(), 10_000);

        // Set budget = 4,500 bytes: must evict Stage A (2000), Stage B (2000), and Stage C (t1 + t2 = 2000) -> 4,000 bytes left!
        // Protected: sha_rev_latest (1000) + t3 newest completed (1000) + t_working (1000) + t_blocked (1000) = 4,000 bytes.
        let stats = store
            .prune_recent_history_with_budget(168, 50, 4_500, now_ms)
            .unwrap();

        assert!(
            stats.remaining_blob_bytes <= 4_500,
            "expected remaining bytes <= 4500, got {}",
            stats.remaining_blob_bytes
        );
        assert_eq!(store.content_blobs_total_bytes().unwrap(), 4_000);

        // Stage A evicted
        assert!(store.get_content_blob(&sha_dep1).unwrap().is_none());
        assert!(store.get_content_blob(&sha_dep2).unwrap().is_none());
        // Stage B evicted old revs, preserved latest rev
        assert!(store.get_content_blob(&sha_rev_old1).unwrap().is_none());
        assert!(store.get_content_blob(&sha_rev_old2).unwrap().is_none());
        assert!(store.get_content_blob(&sha_rev_latest).unwrap().is_some());
        // Stage C evicted t1 & t2, ALWAYS preserved newest completed t3 + working + blocked
        assert!(store.get_turn_by_id(t1.id).unwrap().is_none());
        assert!(store.get_turn_by_id(t2.id).unwrap().is_none());
        assert!(store.get_turn_by_id(t3.id).unwrap().is_some());
        assert!(store.get_turn_by_id(t_working.id).unwrap().is_some());
        assert!(store.get_turn_by_id(t_blocked.id).unwrap().is_some());
        assert!(store.get_content_blob(&sha_t3_newest_done).unwrap().is_some());
        assert!(store.get_content_blob(&sha_t_working).unwrap().is_some());
        assert!(store.get_content_blob(&sha_t_blocked).unwrap().is_some());
    }

    #[test]
    fn test_maybe_prune_throttling_15m_window() {
        let store = Store::open_in_memory().unwrap();
        let t0: i64 = 100_000_000;

        // First call runs maintenance and records last_prune_ms
        let r1 = store.maybe_prune_recent_history(168, 50, 32, t0).unwrap();
        assert!(r1.is_some());
        assert_eq!(
            store.get_meta("last_prune_ms").unwrap().as_deref(),
            Some(t0.to_string().as_str())
        );

        // Call within 15m window skips immediately
        let r2 = store
            .maybe_prune_recent_history(168, 50, 32, t0 + PRUNE_INTERVAL_MS - 1)
            .unwrap();
        assert!(r2.is_none());

        // Call at/after 15m window runs again
        let t1 = t0 + PRUNE_INTERVAL_MS;
        let r3 = store.maybe_prune_recent_history(168, 50, 32, t1).unwrap();
        assert!(r3.is_some());
        assert_eq!(
            store.get_meta("last_prune_ms").unwrap().as_deref(),
            Some(t1.to_string().as_str())
        );
    }

    #[test]
    fn test_prune_stale_overlaps_and_approvals_preserves_active_pending_and_audit() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let now_ms = DateTime::parse_from_rfc3339("2027-03-01T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let old_ts = "2027-01-10T00:00:00+00:00"; // > 30 days before 2027-03-01
        let recent_ts = "2027-02-20T00:00:00+00:00"; // < 30 days before 2027-03-01

        // Insert old resolved overlap (should be pruned), recent resolved overlap (kept), active overlap (kept)
        store.conn.execute(
            "INSERT INTO overlap_events (depot_path, primary_client, conflicting_client, conflict_type, details, detected_at, resolved_at)
             VALUES ('//depot/Old.cpp', 'c1', 'c2', 'local_edit_overlap', 'old', ?1, ?1)",
            params![old_ts],
        ).unwrap();
        store.conn.execute(
            "INSERT INTO overlap_events (depot_path, primary_client, conflicting_client, conflict_type, details, detected_at, resolved_at)
             VALUES ('//depot/Recent.cpp', 'c1', 'c2', 'local_edit_overlap', 'recent', ?1, ?1)",
            params![recent_ts],
        ).unwrap();
        store.conn.execute(
            "INSERT INTO overlap_events (depot_path, primary_client, conflicting_client, conflict_type, details, detected_at, resolved_at)
             VALUES ('//depot/Active.cpp', 'c1', 'c2', 'local_edit_overlap', 'active', ?1, NULL)",
            params![old_ts],
        ).unwrap();

        // Insert old consumed & denied approvals (pruned), recent consumed (kept), old pending & approved (kept)
        for (id, status, ts, decided) in [
            ("app-old-cons", "consumed", old_ts, Some(old_ts)),
            ("app-old-deny", "denied", old_ts, Some(old_ts)),
            ("app-rec-cons", "consumed", recent_ts, Some(recent_ts)),
            ("app-old-pend", "pending", old_ts, None),
            ("app-old-appr", "approved", old_ts, Some(old_ts)),
        ] {
            store.conn.execute(
                "INSERT INTO policy_approvals (id, command_fingerprint, command_preview, reason, status, created_at, decided_at)
                 VALUES (?1, ?1, 'p4 submit', 'gated', ?2, ?3, ?4)",
                params![id, status, ts, decided],
            ).unwrap();
        }

        // Append an audit event -> NEVER touched
        store
            .append_audit(Some("ws-1"), None, "agent", "p4 submit", "human_gated", "pending_approval", "test")
            .unwrap();

        let stats = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();

        assert_eq!(stats.stale_overlaps_deleted, 1);
        assert_eq!(stats.stale_approvals_deleted, 2);

        let ov_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM overlap_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ov_count, 2);
        assert_eq!(store.list_active_overlaps().unwrap().len(), 1);

        let remaining_approvals = store.list_approvals(None).unwrap();
        let ids: Vec<&str> = remaining_approvals.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&"app-rec-cons"));
        assert!(ids.contains(&"app-old-pend"));
        assert!(ids.contains(&"app-old-appr"));

        assert_eq!(store.list_audit_events(10).unwrap().len(), 1);
    }

    #[test]
    fn test_migrate_legacy_v2_auto_vacuum_none_upgrades_to_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v2_none.db");

        // Create a true legacy v2 DB with PRAGMA auto_vacuum = NONE (0) baked into page 1
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA auto_vacuum = NONE;
                 PRAGMA journal_mode = WAL;
                 CREATE TABLE workspaces (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE,
                     root_path TEXT NOT NULL,
                     p4client TEXT NOT NULL UNIQUE,
                     p4port TEXT NOT NULL,
                     p4user TEXT NOT NULL,
                     stream_or_depot TEXT NOT NULL DEFAULT '',
                     role TEXT NOT NULL DEFAULT 'worker',
                     updated_at TEXT NOT NULL
                 );
                 PRAGMA user_version = 2;",
            )
            .unwrap();
            let pre_vac: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .unwrap();
            assert_eq!(pre_vac, 0, "legacy v2 DB must start with auto_vacuum = NONE (0)");
        }

        // Open via Store::open -> upgrades to v3 AND converts auto_vacuum to INCREMENTAL (2)
        let upgraded = Store::open(&db_path).unwrap();
        let ver: i64 = upgraded
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);

        let post_vac: i64 = upgraded
            .conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        assert_eq!(
            post_vac, 2,
            "upgraded v2 -> v3 DB must have auto_vacuum = INCREMENTAL (2)"
        );

        upgraded.set_meta("last_prune_ms", "999").unwrap();
        assert_eq!(
            upgraded.get_meta("last_prune_ms").unwrap().as_deref(),
            Some("999")
        );
    }

    #[test]
    fn test_prune_abandoned_blocked_turn_autocloses_and_becomes_prunable() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let day_ms: i64 = 24 * hour_ms;
        let now_ms: i64 = 20 * day_ms;

        // 1. Blocked turn older than 24h (30h start, 28h blocked) with baseline -> auto-closes preserving ended_at_ms
        let t_blk_start = now_ms - 30 * hour_ms;
        let t_blk_end = now_ms - 28 * hour_ms;
        let (t_old_blk, _) = store
            .begin_or_continue_turn("term-blk-old", "claude", Some("ws-1"), 1, t_blk_start, 0)
            .unwrap();
        store
            .finish_turn("term-blk-old", "claude", Some("ws-1"), 1, "blocked", t_blk_end)
            .unwrap();
        let sha_blk = store.put_content_blob(&vec![b'B'; 2000]).unwrap();
        store
            .upsert_turn_baselines(
                t_old_blk.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_old_blk.id,
                    rel_path: "src/blocked.rs".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/src/blocked.rs".into(),
                    baseline_sha: Some(sha_blk.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // 2. Ancient blocked turn (8 days ago) -> auto-closes AND gets pruned by 7-day TTL in the same pass
        let (t_ancient_blk, _) = store
            .begin_or_continue_turn(
                "term-blk-ancient",
                "claude",
                Some("ws-1"),
                1,
                now_ms - 8 * day_ms - hour_ms,
                0,
            )
            .unwrap();
        store
            .finish_turn(
                "term-blk-ancient",
                "claude",
                Some("ws-1"),
                1,
                "blocked",
                now_ms - 8 * day_ms,
            )
            .unwrap();

        // 3. Recent blocked turn (2h ago) -> stays 'blocked'
        let (t_fresh_blk, _) = store
            .begin_or_continue_turn("term-blk-fresh", "claude", Some("ws-1"), 1, now_ms - 3 * hour_ms, 0)
            .unwrap();
        store
            .finish_turn("term-blk-fresh", "claude", Some("ws-1"), 1, "blocked", now_ms - 2 * hour_ms)
            .unwrap();

        // 4. Newer completed turn so budget eviction can evict t_old_blk once abandoned
        let t_newest = store
            .finish_turn("term-done", "claude", Some("ws-1"), 1, "done", now_ms - hour_ms)
            .unwrap();
        let sha_newest = store.put_content_blob(&vec![b'N'; 1000]).unwrap();
        store
            .upsert_turn_baselines(
                t_newest.id,
                &[TurnFileBaselineRecord {
                    turn_id: t_newest.id,
                    rel_path: "src/newest.rs".into(),
                    depot_path: None,
                    local_path: "/tmp/ws-1/src/newest.rs".into(),
                    baseline_sha: Some(sha_newest.clone()),
                    existed: true,
                }],
            )
            .unwrap();

        // First prune with generous budget: closes both old blocked turns, TTL-deletes ancient one
        let stats = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();
        assert_eq!(stats.abandoned_turns_closed, 2);
        assert!(
            store.get_turn_by_id(t_ancient_blk.id).unwrap().is_none(),
            "8-day blocked turn should be auto-closed and TTL-pruned"
        );
        let closed_blk = store.get_turn_by_id(t_old_blk.id).unwrap().unwrap();
        assert_eq!(closed_blk.status, "abandoned");
        assert_eq!(closed_blk.end_state.as_deref(), Some("abandoned"));
        assert_eq!(
            closed_blk.ended_at_ms,
            Some(t_blk_end),
            "auto-closing blocked turn must preserve its original ended_at_ms"
        );
        assert_eq!(
            store.get_turn_by_id(t_fresh_blk.id).unwrap().unwrap().status,
            "blocked"
        );

        // Second prune with tight budget (1500 bytes): now-abandoned t_old_blk is eligible for Stage C eviction
        let stats_budget = store
            .prune_recent_history_with_budget(168, 50, 1_500, now_ms)
            .unwrap();
        assert!(stats_budget.remaining_blob_bytes <= 1_500);
        assert!(
            store.get_turn_by_id(t_old_blk.id).unwrap().is_none(),
            "abandoned blocked turn should be evicted under tight storage budget"
        );
        assert!(store.get_content_blob(&sha_blk).unwrap().is_none());
        assert!(store.get_turn_by_id(t_newest.id).unwrap().is_some());
        assert!(store.get_turn_by_id(t_fresh_blk.id).unwrap().is_some());
    }

    #[test]
    fn test_prune_abandoned_working_turn_preserves_in_turn_edits_and_survives_zero_edit_compaction() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let now_ms: i64 = 100 * hour_ms;

        // Crashed working turn (30h ago) with 0 baselines, but a file_revision recorded 10m after start
        let t_start = now_ms - 30 * hour_ms;
        let t_edit = t_start + 600_000;
        let (t_crashed, _) = store
            .begin_or_continue_turn("term-crash", "claude", Some("ws-1"), 1, t_start, 0)
            .unwrap();
        let sha_edit = store.put_content_blob(b"edit before crash").unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: "ws-1".into(),
                depot_path: None,
                rel_path: "src/work.rs".into(),
                local_path: "/tmp/ws-1/src/work.rs".into(),
                blob_sha: Some(sha_edit),
                existed: true,
                is_binary: false,
                mtime_ms: t_edit,
                byte_len: 17,
                observed_at_ms: t_edit,
                terminal_id: Some("term-crash".into()),
                turn_num: Some(1),
                source: "hook_post".into(),
            })
            .unwrap();

        // First prune at now_ms auto-closes the crashed working turn, preserving ended_at_ms = t_edit
        let stats1 = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms)
            .unwrap();
        assert_eq!(stats1.abandoned_turns_closed, 1);

        let closed = store
            .get_turn_by_id(t_crashed.id)
            .unwrap()
            .expect("abandoned working turn with in-turn edits must not be deleted");
        assert_eq!(closed.status, "abandoned");
        assert_eq!(closed.end_state.as_deref(), Some("abandoned"));
        assert_eq!(
            closed.ended_at_ms,
            Some(t_edit),
            "abandoned working turn ended_at_ms must span its in-turn edits"
        );

        // Now add 4 newer zero-edit completed turns on the same (ws, terminal) and prune again >1h later.
        // Step 3 zero-edit compaction would delete t_crashed (0 baselines, rn = 5 > 3) if ended_at_ms
        // had been collapsed to t_start (missing the t_edit revision).
        for i in 2..=5i64 {
            let ts = now_ms + i * 60_000;
            store
                .finish_turn("term-crash", "claude", Some("ws-1"), i, "done", ts)
                .unwrap();
        }
        let stats2 = store
            .prune_recent_history_with_budget(168, 50, 32 * 1024 * 1024, now_ms + 2 * hour_ms)
            .unwrap();
        // Only the oldest of the 4 zero-edit turns (i=2) is compacted; t_crashed survives!
        assert_eq!(stats2.zero_edit_turns_deleted, 1);
        assert!(
            store.get_turn_by_id(t_crashed.id).unwrap().is_some(),
            "abandoned working turn with in-turn edits must survive Step 3 zero-edit compaction"
        );
    }

    #[test]
    fn test_maybe_prune_clock_skew_does_not_bypass_or_rewind_last_prune_ms() {
        let store = Store::open_in_memory().unwrap();
        let t0: i64 = 100_000_000;

        let r1 = store.maybe_prune_recent_history(168, 50, 32, t0).unwrap();
        assert!(r1.is_some());
        assert_eq!(
            store.get_meta("last_prune_ms").unwrap().as_deref(),
            Some(t0.to_string().as_str())
        );

        // Out-of-order earlier timestamps (<24h behind last_prune_ms) must NOT bypass throttle or rewind last_prune_ms
        for skew_ms in [1i64, 5_000, 3_600_000, 23 * 3_600_000] {
            let earlier = t0 - skew_ms;
            let r = store
                .maybe_prune_recent_history(168, 50, 32, earlier)
                .unwrap();
            assert!(
                r.is_none(),
                "expected throttle on out-of-order timestamp (skew={skew_ms}ms)"
            );
            assert_eq!(
                store.get_meta("last_prune_ms").unwrap().as_deref(),
                Some(t0.to_string().as_str()),
                "last_prune_ms must never rewind on earlier timestamp"
            );
        }

        // Corrupted far-future last_prune_ms (>24h ahead of now_ms) recovers and resets last_prune_ms
        let future_corrupt = t0 + 25 * 3_600_000;
        store
            .set_meta("last_prune_ms", &future_corrupt.to_string())
            .unwrap();
        let recovered = store.maybe_prune_recent_history(168, 50, 32, t0).unwrap();
        assert!(
            recovered.is_some(),
            "corrupted >24h future last_prune_ms should recover"
        );
        assert_eq!(
            store.get_meta("last_prune_ms").unwrap().as_deref(),
            Some(t0.to_string().as_str())
        );
    }

    #[test]
    fn test_migrate_v4_to_v5_creates_covering_index_and_uses_it_in_query_plan() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v4_to_v5.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(INIT_SQL).unwrap();
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_turn_fc_turn ON turn_file_changes(turn_id);
                 DROP INDEX IF EXISTS idx_turn_fc_turn_ws_cl;
                 DROP INDEX IF EXISTS idx_agent_turns_ws_cl_time;
                 DROP INDEX IF EXISTS idx_agent_turns_ws_status_time;
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let ver: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 6);
        assert_eq!(ver, SCHEMA_VERSION);

        for tbl in ["tracking_markers", "tracking_marker_baselines"] {
            let found: Option<String> = store
                .conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![tbl],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(found.as_deref(), Some(tbl), "table {tbl} missing after migration");
        }

        for idx in [
            "idx_agent_turns_ws_cl_time",
            "idx_agent_turns_ws_status_time",
            "idx_turn_fc_turn_ws_cl",
        ] {
            let found: Option<String> = store
                .conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    params![idx],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(
                found.as_deref(),
                Some(idx),
                "expected index {idx} after v4->v5 migration"
            );
        }

        let redundant: Option<String> = store
            .conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_turn_fc_turn'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(
            redundant.is_none(),
            "redundant idx_turn_fc_turn should be dropped during v4->v5 migration"
        );

        // Verify EXPLAIN QUERY PLAN uses covering index idx_turn_fc_turn_ws_cl for turn-led batched CL counts
        // (without workspace_id, idx_turn_fc_ws_cl cannot be used, so idx_turn_fc_turn_ws_cl makes it covering!)
        let mut stmt = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*)
                 FROM turn_file_changes
                 WHERE turn_id IN (1, 2) AND cl_number = '101'
                 GROUP BY turn_id",
            )
            .unwrap();
        let plans: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = plans.join(" | ");
        assert!(
            joined.contains("COVERING INDEX idx_turn_fc_turn_ws_cl"),
            "expected covering index idx_turn_fc_turn_ws_cl in query plan, got: {joined}"
        );

        // With workspace_id + cl_number, SQLite also uses a covering index (zero table lookup)
        let mut stmt_ws = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*)
                 FROM turn_file_changes
                 WHERE turn_id IN (1, 2) AND workspace_id = 'ws-1' AND cl_number = '101'
                 GROUP BY turn_id",
            )
            .unwrap();
        let plans_ws: Vec<String> = stmt_ws
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined_ws = plans_ws.join(" | ");
        assert!(
            joined_ws.contains("COVERING INDEX"),
            "expected covering index for workspace-scoped batch count, got: {joined_ws}"
        );
    }

    #[test]
    fn test_count_turn_file_changes_batch_set_cl_and_list_turns_filtered() {
        let store = Store::open_in_memory().unwrap();
        let ws1 = sample_ws("ws-1", "client_1", "worker");
        let ws2 = sample_ws("ws-2", "client_2", "worker");
        store.upsert_workspace(&ws1).unwrap();
        store.upsert_workspace(&ws2).unwrap();

        let mk_fc = |turn_id: i64, ws_id: &str, cl: &str, rel: &str, is_opened: bool| {
            TurnFileChangeRecord {
                turn_id,
                workspace_id: ws_id.into(),
                cl_number: cl.into(),
                rel_path: rel.into(),
                depot_path: is_opened.then(|| format!("//depot/Game/{rel}")),
                local_path: format!("/tmp/{ws_id}/{rel}"),
                action: "edit".into(),
                file_type: "text".into(),
                is_opened,
                is_binary: false,
                existed_before: true,
                existed_after: true,
                added: 3,
                deleted: 1,
                modified_at_ms: Some(10_000),
                baseline_sha: None,
                current_sha: None,
                baseline_source: "turn_start".into(),
                diff_lines_json: Some("[\"+a\"]".into()),
                diff_truncated: false,
                diff_note: None,
            }
        };

        // Turn 1: materialized with 2 files in CL 101 + 1 unopened file
        let t1 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "done", 10_000)
            .unwrap();
        store
            .save_materialized_turn_changes(
                t1.id,
                "101",
                9,
                3,
                10_000,
                &[
                    mk_fc(t1.id, "ws-1", "101", "a.cpp", true),
                    mk_fc(t1.id, "ws-1", "101", "b.cpp", true),
                    mk_fc(t1.id, "ws-1", "", "scratch.md", false),
                ],
            )
            .unwrap();

        // Turn 2: materialized with 1 file in default CL (ws-1) + 1 file in CL 101 (ws-2)
        let t2 = store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "done", 20_000)
            .unwrap();
        store
            .save_materialized_turn_changes(
                t2.id,
                "default",
                6,
                2,
                20_000,
                &[
                    mk_fc(t2.id, "ws-1", "default", "c.cpp", true),
                    mk_fc(t2.id, "ws-2", "101", "d.cpp", true),
                ],
            )
            .unwrap();

        // Turn 3: live turn with empty cl_number (must NOT be dropped by any --cl filter!)
        let (t3_live, _) = store
            .begin_or_continue_turn("term-1", "claude", Some("ws-1"), 3, 30_000, 0)
            .unwrap();

        // Turn 4: completed unmaterialized turn with empty cl_number
        let t4_unmat = store
            .finish_turn("term-2", "claude", Some("ws-1"), 1, "done", 25_000)
            .unwrap();

        // Verify summarize_turn_file_changes_batch across filters
        let all_counts = store
            .summarize_turn_file_changes_batch(&[t1.id, t2.id, t3_live.id], None, None)
            .unwrap();
        assert_eq!(all_counts.get(&t1.id).map(|s| s.0), Some(3));
        assert_eq!(all_counts.get(&t2.id).map(|s| s.0), Some(2));
        assert_eq!(all_counts.get(&t3_live.id), None);

        let cl101_ws1 = store
            .summarize_turn_file_changes_batch(&[t1.id, t2.id], Some("ws-1"), Some("101"))
            .unwrap();
        assert_eq!(cl101_ws1.get(&t1.id).map(|s| s.0), Some(2));
        assert_eq!(cl101_ws1.get(&t2.id), None);

        let cl101_any_ws = store
            .summarize_turn_file_changes_batch(&[t1.id, t2.id], None, Some("101"))
            .unwrap();
        assert_eq!(cl101_any_ws.get(&t1.id).map(|s| s.0), Some(2));
        assert_eq!(cl101_any_ws.get(&t2.id).map(|s| s.0), Some(1));

        let unopened_counts = store
            .summarize_turn_file_changes_batch(&[t1.id, t2.id], Some("ws-1"), Some("UNOPENED"))
            .unwrap();
        assert_eq!(unopened_counts.get(&t1.id).map(|s| s.0), Some(1));
        assert_eq!(unopened_counts.get(&t2.id), None);

        let default_counts = store
            .summarize_turn_file_changes_batch(&[t1.id, t2.id], Some("ws-1"), Some("DEFAULT"))
            .unwrap();
        assert_eq!(default_counts.get(&t1.id), None);
        assert_eq!(default_counts.get(&t2.id).map(|s| s.0), Some(1));

        // Verify list_turns_filtered includes live/unmaterialized with empty CL and excludes mismatched materialized turns
        let turns_101 = store
            .list_turns_filtered(None, Some("ws-1"), Some("101"), 10)
            .unwrap();
        let ids_101: Vec<i64> = turns_101.iter().map(|t| t.id).collect();
        assert!(ids_101.contains(&t1.id));
        assert!(ids_101.contains(&t3_live.id));
        assert!(ids_101.contains(&t4_unmat.id));
        assert!(
            !ids_101.contains(&t2.id),
            "materialized ws-1 default turn must not match ws-1 CL 101"
        );

        let turns_unopened = store
            .list_turns_filtered(None, Some("ws-1"), Some("unopened"), 10)
            .unwrap();
        let ids_unopened: Vec<i64> = turns_unopened.iter().map(|t| t.id).collect();
        assert!(ids_unopened.contains(&t1.id));
        assert!(ids_unopened.contains(&t3_live.id));
        assert!(ids_unopened.contains(&t4_unmat.id));
        assert!(!ids_unopened.contains(&t2.id));

        // Verify set_turn_cl_if_empty: empty -> default -> 202 (promoted), then 202 NOT overwritten by 303
        assert!(store.set_turn_cl_if_empty(t3_live.id, "default").unwrap());
        assert_eq!(
            store.get_turn_by_id(t3_live.id).unwrap().unwrap().cl_number,
            "default"
        );
        assert!(store.set_turn_cl_if_empty(t3_live.id, "202").unwrap());
        assert_eq!(
            store.get_turn_by_id(t3_live.id).unwrap().unwrap().cl_number,
            "202"
        );
        assert!(!store.set_turn_cl_if_empty(t3_live.id, "303").unwrap());
        assert_eq!(
            store.get_turn_by_id(t3_live.id).unwrap().unwrap().cl_number,
            "202"
        );

        // Even once live turn has pre-seeded cl_number = '202', list_turns_filtered still
        // includes it for --cl 101 / --cl unopened so multi-CL and live+unopened edits are evaluated!
        let turns_101_after = store
            .list_turns_filtered(None, Some("ws-1"), Some("101"), 10)
            .unwrap();
        assert!(turns_101_after.iter().any(|t| t.id == t3_live.id));
        let turns_unopened_after = store
            .list_turns_filtered(None, Some("ws-1"), Some("unopened"), 10)
            .unwrap();
        assert!(turns_unopened_after.iter().any(|t| t.id == t3_live.id));
        let turns_202_after = store
            .list_turns_filtered(None, Some("ws-1"), Some("202"), 10)
            .unwrap();
        assert!(turns_202_after.iter().any(|t| t.id == t3_live.id));
    }

    #[test]
    fn test_migrate_v3_to_v5_pre_v4_schema_and_covering_index_plans() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v3_to_v5.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            // Genuine pre-v4 schema (user_version = 3): agent_turns has NO cl_number, file_count,
            // added_total, deleted_total, or materialized_at_ms; turn_file_changes does NOT exist yet.
            conn.execute_batch(
                "PRAGMA auto_vacuum = INCREMENTAL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE workspaces (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE,
                     root_path TEXT NOT NULL,
                     p4client TEXT NOT NULL UNIQUE,
                     p4port TEXT NOT NULL,
                     p4user TEXT NOT NULL,
                     stream_or_depot TEXT NOT NULL DEFAULT '',
                     role TEXT NOT NULL DEFAULT 'worker',
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE changelists (
                     cl_number INTEGER PRIMARY KEY,
                     workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                     session_id TEXT,
                     task_key TEXT,
                     status TEXT NOT NULL DEFAULT 'pending',
                     description TEXT NOT NULL DEFAULT '',
                     shelved INTEGER NOT NULL DEFAULT 0,
                     shelved_count INTEGER NOT NULL DEFAULT 0,
                     opened_count INTEGER NOT NULL DEFAULT 0,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE opened_files_cache (
                     depot_path TEXT NOT NULL,
                     p4client TEXT NOT NULL,
                     p4user TEXT NOT NULL,
                     action TEXT NOT NULL,
                     cl_number TEXT NOT NULL DEFAULT 'default',
                     file_type TEXT NOT NULL DEFAULT '',
                     have_rev INTEGER,
                     head_rev INTEGER,
                     our_lock INTEGER NOT NULL DEFAULT 0,
                     other_lock INTEGER NOT NULL DEFAULT 0,
                     exclusive INTEGER NOT NULL DEFAULT 0,
                     unresolved INTEGER NOT NULL DEFAULT 0,
                     local_path TEXT,
                     updated_at TEXT NOT NULL,
                     PRIMARY KEY (depot_path, p4client)
                 );
                 CREATE TABLE agent_turns (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     terminal_id TEXT NOT NULL,
                     agent_name TEXT NOT NULL DEFAULT '',
                     workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
                     raw_turn_start INTEGER NOT NULL DEFAULT 0,
                     raw_turn_end INTEGER,
                     logical_turn INTEGER NOT NULL DEFAULT 1,
                     status TEXT NOT NULL DEFAULT 'working',
                     end_state TEXT,
                     started_at_ms INTEGER NOT NULL,
                     ended_at_ms INTEGER
                 );
                 CREATE INDEX idx_agent_turns_term_time ON agent_turns(terminal_id, started_at_ms DESC);
                 CREATE INDEX idx_agent_turns_ws_time ON agent_turns(workspace_id, started_at_ms DESC);
                 INSERT INTO workspaces (id, name, root_path, p4client, p4port, p4user, updated_at)
                 VALUES ('ws-1', 'ws-1', '/tmp/ws-1', 'client_1', 'ssl:p4:1666', 'dev', '2026-01-01T00:00:00Z');
                 INSERT INTO agent_turns (terminal_id, agent_name, workspace_id, raw_turn_start, raw_turn_end, logical_turn, status, end_state, started_at_ms, ended_at_ms)
                 VALUES ('term-legacy', 'claude', 'ws-1', 1, 1, 1, 'done', 'done', 1000, 2000);
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }

        // Opening via Store::open() must cleanly upgrade v3 -> v5 without "no such column: cl_number"
        let store = Store::open(&db_path).unwrap();
        let ver: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 6);
        assert_eq!(ver, SCHEMA_VERSION);

        for tbl in ["tracking_markers", "tracking_marker_baselines"] {
            let found: Option<String> = store
                .conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![tbl],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(found.as_deref(), Some(tbl), "table {tbl} missing after migration");
        }

        // Existing pre-v4 turn is preserved with default values for new columns
        let legacy_turns = store.list_turns(Some("term-legacy"), Some("ws-1"), 10).unwrap();
        assert_eq!(legacy_turns.len(), 1);
        assert_eq!(legacy_turns[0].cl_number, "");
        assert_eq!(legacy_turns[0].file_count, None);
        assert_eq!(legacy_turns[0].materialized_at_ms, None);

        // Insert & materialize a new multi-CL turn (CL 100 + unopened) and verify summarize_turn_file_changes_batch
        let t2 = store
            .finish_turn("term-legacy", "claude", Some("ws-1"), 2, "done", 5_000)
            .unwrap();
        store
            .save_materialized_turn_changes(
                t2.id,
                "100",
                15,
                6,
                5_000,
                &[
                    TurnFileChangeRecord {
                        turn_id: t2.id,
                        workspace_id: "ws-1".into(),
                        cl_number: "100".into(),
                        rel_path: "src/a.cpp".into(),
                        depot_path: Some("//depot/Game/src/a.cpp".into()),
                        local_path: "/tmp/ws-1/src/a.cpp".into(),
                        action: "edit".into(),
                        file_type: "text".into(),
                        is_opened: true,
                        is_binary: false,
                        existed_before: true,
                        existed_after: true,
                        added: 10,
                        deleted: 4,
                        modified_at_ms: Some(5_000),
                        baseline_sha: None,
                        current_sha: None,
                        baseline_source: "turn_start".into(),
                        diff_lines_json: None,
                        diff_truncated: false,
                        diff_note: None,
                    },
                    TurnFileChangeRecord {
                        turn_id: t2.id,
                        workspace_id: "ws-1".into(),
                        cl_number: "".into(),
                        rel_path: "notes/local.md".into(),
                        depot_path: None,
                        local_path: "/tmp/ws-1/notes/local.md".into(),
                        action: "add".into(),
                        file_type: "text".into(),
                        is_opened: false,
                        is_binary: false,
                        existed_before: false,
                        existed_after: true,
                        added: 5,
                        deleted: 2,
                        modified_at_ms: Some(5_000),
                        baseline_sha: None,
                        current_sha: None,
                        baseline_source: "new_file".into(),
                        diff_lines_json: None,
                        diff_truncated: false,
                        diff_note: None,
                    },
                ],
            )
            .unwrap();

        let sum_100 = store
            .summarize_turn_file_changes_batch(&[t2.id], Some("ws-1"), Some("100"))
            .unwrap();
        assert_eq!(sum_100.get(&t2.id), Some(&(1, 10, 4)));

        let sum_unopened = store
            .summarize_turn_file_changes_batch(&[t2.id], Some("ws-1"), Some("unopened"))
            .unwrap();
        assert_eq!(sum_unopened.get(&t2.id), Some(&(1, 5, 2)));

        // EXPLAIN QUERY PLAN must use COVERING INDEX idx_turn_fc_turn_ws_cl for BOTH cl_number = '100'
        // AND --cl unopened (is_opened = 0 OR cl_number = '') with ZERO table seeks!
        for (label, sql) in [
            (
                "cl=100 (with workspace_id, summarize query)",
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*), COALESCE(SUM(added), 0), COALESCE(SUM(deleted), 0)
                 FROM turn_file_changes INDEXED BY idx_turn_fc_turn_ws_cl
                 WHERE turn_id IN (1, 2) AND workspace_id = 'ws-1' AND cl_number = '100'
                 GROUP BY turn_id",
            ),
            (
                "cl=100 (no workspace_id, natural planner)",
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*), COALESCE(SUM(added), 0), COALESCE(SUM(deleted), 0)
                 FROM turn_file_changes
                 WHERE turn_id IN (1, 2) AND cl_number = '100'
                 GROUP BY turn_id",
            ),
            (
                "cl=unopened (with workspace_id, natural planner)",
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*), COALESCE(SUM(added), 0), COALESCE(SUM(deleted), 0)
                 FROM turn_file_changes
                 WHERE turn_id IN (1, 2) AND workspace_id = 'ws-1' AND (is_opened = 0 OR cl_number = '')
                 GROUP BY turn_id",
            ),
            (
                "cl=unopened (no workspace_id, natural planner)",
                "EXPLAIN QUERY PLAN
                 SELECT turn_id, COUNT(*), COALESCE(SUM(added), 0), COALESCE(SUM(deleted), 0)
                 FROM turn_file_changes
                 WHERE turn_id IN (1, 2) AND (is_opened = 0 OR cl_number = '')
                 GROUP BY turn_id",
            ),
        ] {
            let mut stmt = store.conn.prepare(sql).unwrap();
            let plans: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = plans.join(" | ");
            assert!(
                joined.contains("COVERING INDEX idx_turn_fc_turn_ws_cl"),
                "expected COVERING INDEX idx_turn_fc_turn_ws_cl for {label}, got: {joined}"
            );
        }
    }

    #[test]
    fn test_prune_protects_materialized_turns_and_stage_a2_trims_diff_lines_json_before_eviction() {
        let store = Store::open_in_memory().unwrap();
        let ws = sample_ws("ws-1", "client_1", "worker");
        store.upsert_workspace(&ws).unwrap();

        let hour_ms: i64 = 3_600_000;
        let now_ms: i64 = 100 * hour_ms;

        // 1. Create an older materialized turn (12h ago) with 0 baselines & 0 file_revisions,
        //    plus 4 newer zero-edit turns (>1h old). Step 3 must NOT compact the materialized turn!
        let base_sha = store.put_content_blob(b"old\n").unwrap();
        let cur_sha = store.put_content_blob(b"new\n").unwrap();
        let huge_diff_json = format!("[\"+{}\"]", "x".repeat(4_000));

        let t_mat_old = store
            .finish_turn("term-1", "claude", Some("ws-1"), 1, "done", now_ms - 12 * hour_ms)
            .unwrap();
        store
            .save_materialized_turn_changes(
                t_mat_old.id,
                "101",
                1,
                1,
                now_ms - 12 * hour_ms,
                &[TurnFileChangeRecord {
                    turn_id: t_mat_old.id,
                    workspace_id: "ws-1".into(),
                    cl_number: "101".into(),
                    rel_path: "src/old.cpp".into(),
                    depot_path: Some("//depot/Game/src/old.cpp".into()),
                    local_path: "/tmp/ws-1/src/old.cpp".into(),
                    action: "edit".into(),
                    file_type: "text".into(),
                    is_opened: true,
                    is_binary: false,
                    existed_before: true,
                    existed_after: true,
                    added: 1,
                    deleted: 1,
                    modified_at_ms: Some(now_ms - 12 * hour_ms),
                    baseline_sha: Some(base_sha.clone()),
                    current_sha: Some(cur_sha.clone()),
                    baseline_source: "turn_start".into(),
                    diff_lines_json: Some(huge_diff_json.clone()),
                    diff_truncated: false,
                    diff_note: None,
                }],
            )
            .unwrap();

        // Newer materialized turn (2h ago) with a smaller diff cache
        let t_mat_new = store
            .finish_turn("term-1", "claude", Some("ws-1"), 2, "done", now_ms - 2 * hour_ms)
            .unwrap();
        store
            .save_materialized_turn_changes(
                t_mat_new.id,
                "202",
                1,
                0,
                now_ms - 2 * hour_ms,
                &[TurnFileChangeRecord {
                    turn_id: t_mat_new.id,
                    workspace_id: "ws-1".into(),
                    cl_number: "202".into(),
                    rel_path: "src/new.cpp".into(),
                    depot_path: Some("//depot/Game/src/new.cpp".into()),
                    local_path: "/tmp/ws-1/src/new.cpp".into(),
                    action: "edit".into(),
                    file_type: "text".into(),
                    is_opened: true,
                    is_binary: false,
                    existed_before: true,
                    existed_after: true,
                    added: 1,
                    deleted: 0,
                    modified_at_ms: Some(now_ms - 2 * hour_ms),
                    baseline_sha: Some(base_sha.clone()),
                    current_sha: Some(cur_sha.clone()),
                    baseline_source: "turn_start".into(),
                    diff_lines_json: Some("[\"+small\"]".into()),
                    diff_truncated: false,
                    diff_note: None,
                }],
            )
            .unwrap();

        // 4 zero-edit turns so t_mat_old would have rn > 3 if Step 3 didn't check turn_file_changes
        for i in 3..=6i64 {
            store
                .finish_turn("term-1", "claude", Some("ws-1"), i, "done", now_ms - (10 - i) * hour_ms)
                .unwrap();
        }

        // Budget = 500 bytes: blobs (8 bytes) + new diff (~10 bytes) = ~18 bytes,
        // while old diff_lines_json is ~4005 bytes -> Stage A2 must clear ONLY t_mat_old's diff_lines_json
        // without deleting t_mat_old, its metadata row, or content_blobs!
        assert!(store.diff_cache_total_bytes().unwrap() > 4_000);
        let stats = store
            .prune_recent_history_with_budget(168, 50, 500, now_ms)
            .unwrap();

        assert_eq!(stats.diff_caches_cleared, 1);
        assert_eq!(stats.turns_deleted, 0, "Stage A2 must avoid evicting turns when clearing diff JSON suffices");
        assert!(stats.remaining_blob_bytes <= 500);
        assert!(
            store.get_turn_by_id(t_mat_old.id).unwrap().is_some(),
            "Step 3 must protect materialized turns with turn_file_changes rows"
        );

        let old_fcs = store.list_turn_file_changes(t_mat_old.id, None, None).unwrap();
        assert_eq!(old_fcs.len(), 1);
        assert!(old_fcs[0].diff_lines_json.is_none(), "Stage A2 cleared oldest diff_lines_json");
        assert_eq!(old_fcs[0].added, 1);
        assert_eq!(old_fcs[0].cl_number, "101");

        // Newer turn's diff_lines_json and all content_blobs remain intact
        let new_fcs = store.list_turn_file_changes(t_mat_new.id, None, None).unwrap();
        assert_eq!(new_fcs[0].diff_lines_json.as_deref(), Some("[\"+small\"]"));
        assert!(store.get_content_blob(&base_sha).unwrap().is_some());
        assert!(store.get_content_blob(&cur_sha).unwrap().is_some());
    }
}
