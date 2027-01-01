use crate::config::path_is_under;
use crate::p4::models::OpenedFile;
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const INIT_SQL: &str = include_str!("../../migrations/001_init.sql");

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
    pub status: String,
    pub description: String,
    pub shelved: bool,
    pub shelved_count: i64,
    pub opened_count: i64,
    pub updated_at: String,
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

    fn migrate(&self) -> Result<()> {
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
                "SELECT cl_number, workspace_id, session_id, task_key, status, description, shelved, shelved_count, opened_count, updated_at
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
                "SELECT cl_number, workspace_id, session_id, task_key, status, description, shelved, shelved_count, opened_count, updated_at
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
            "INSERT INTO changelists (cl_number, workspace_id, session_id, task_key, status, description, shelved, shelved_count, opened_count, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(cl_number) DO UPDATE SET
               workspace_id = excluded.workspace_id,
               session_id = COALESCE(excluded.session_id, changelists.session_id),
               task_key = COALESCE(excluded.task_key, changelists.task_key),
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
                "SELECT cl_number, workspace_id, session_id, task_key, status, description, shelved, shelved_count, opened_count, updated_at
                 FROM changelists WHERE workspace_id = ?1 ORDER BY cl_number DESC",
            )?;
            let rows = stmt.query_map(params![ws_id], row_to_cl)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT cl_number, workspace_id, session_id, task_key, status, description, shelved, shelved_count, opened_count, updated_at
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
    /// Reviewer workspaces unshelving CLs for inspection are excluded from worker-vs-worker collision alerts.
    pub fn recompute_local_overlaps(&self) -> Result<Vec<OverlapEvent>> {
        let reviewer_clients: std::collections::HashSet<String> = self
            .list_workspaces()?
            .into_iter()
            .filter(|w| w.role.eq_ignore_ascii_case("reviewer"))
            .map(|w| w.p4client.to_ascii_lowercase())
            .collect();

        let files = self.list_cached_opened_files(None)?;
        let mut by_depot: std::collections::BTreeMap<String, Vec<CachedOpenedFile>> =
            std::collections::BTreeMap::new();
        for f in files {
            if reviewer_clients.contains(&f.p4client.to_ascii_lowercase()) {
                continue;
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
}

fn row_to_cl(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChangelistRecord> {
    Ok(ChangelistRecord {
        cl_number: r.get(0)?,
        workspace_id: r.get(1)?,
        session_id: r.get(2)?,
        task_key: r.get(3)?,
        status: r.get(4)?,
        description: r.get(5)?,
        shelved: r.get::<_, i64>(6)? != 0,
        shelved_count: r.get(7)?,
        opened_count: r.get(8)?,
        updated_at: r.get(9)?,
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
