-- 001_init.sql: Initial SQLite schema for p4-herdr-sidecar (px)

PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS workspaces (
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

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    herdr_ref TEXT,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_name TEXT NOT NULL DEFAULT 'agent',
    task_key TEXT,
    state TEXT NOT NULL DEFAULT 'active',
    active_cl INTEGER,
    started_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_workspace ON sessions(workspace_id);
CREATE INDEX IF NOT EXISTS idx_sessions_task_key ON sessions(workspace_id, task_key);

CREATE TABLE IF NOT EXISTS changelists (
    cl_number INTEGER PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    session_id TEXT REFERENCES sessions(session_id) ON DELETE SET NULL,
    task_key TEXT,
    kind TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending',
    description TEXT NOT NULL DEFAULT '',
    shelved INTEGER NOT NULL DEFAULT 0,
    shelved_count INTEGER NOT NULL DEFAULT 0,
    opened_count INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_changelists_workspace ON changelists(workspace_id);
CREATE INDEX IF NOT EXISTS idx_changelists_task ON changelists(workspace_id, task_key);

CREATE TABLE IF NOT EXISTS opened_files_cache (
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
    client_file TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (depot_path, p4client)
);

CREATE INDEX IF NOT EXISTS idx_opened_depot ON opened_files_cache(depot_path);
CREATE INDEX IF NOT EXISTS idx_opened_client ON opened_files_cache(p4client);

CREATE TABLE IF NOT EXISTS overlap_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    depot_path TEXT NOT NULL,
    primary_client TEXT NOT NULL,
    conflicting_client TEXT NOT NULL,
    conflict_type TEXT NOT NULL, -- 'exclusive_lock' | 'server_lock' | 'local_edit_overlap' | 'shelved_overlap' | 'other_user_open'
    details TEXT NOT NULL DEFAULT '',
    detected_at TEXT NOT NULL,
    resolved_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_overlap_active ON overlap_events(resolved_at, depot_path);

CREATE TABLE IF NOT EXISTS policy_approvals (
    id TEXT PRIMARY KEY,
    command_fingerprint TEXT NOT NULL,
    command_preview TEXT NOT NULL,
    workspace_id TEXT,
    session_id TEXT,
    agent_name TEXT,
    reason TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending', -- 'pending' | 'approved' | 'denied' | 'consumed'
    note TEXT,
    created_at TEXT NOT NULL,
    decided_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_approvals_status ON policy_approvals(status);

CREATE TABLE IF NOT EXISTS audit_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp TEXT NOT NULL,
    workspace_id TEXT,
    session_id TEXT,
    actor TEXT NOT NULL,
    command TEXT NOT NULL,
    tier TEXT NOT NULL, -- 'read' | 'dry_run' | 'write' | 'human_gated'
    decision TEXT NOT NULL, -- 'allow' | 'warn' | 'block' | 'pending_approval'
    details TEXT NOT NULL DEFAULT '',
    prev_hash TEXT NOT NULL,
    event_hash TEXT NOT NULL
);
