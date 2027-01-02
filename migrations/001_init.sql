-- 001_init.sql: Initial SQLite schema for p4-herdr-sidecar (px)

PRAGMA auto_vacuum = INCREMENTAL;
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
CREATE INDEX IF NOT EXISTS idx_opened_client_cl ON opened_files_cache(p4client, cl_number, depot_path);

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

CREATE TABLE IF NOT EXISTS content_blobs (
    sha256 TEXT PRIMARY KEY,
    content BLOB NOT NULL,
    byte_len INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS depot_rev_blobs (
    depot_path TEXT NOT NULL,
    have_rev INTEGER NOT NULL,
    blob_sha TEXT REFERENCES content_blobs(sha256),
    is_binary INTEGER NOT NULL DEFAULT 0,
    byte_len INTEGER NOT NULL DEFAULT 0,
    fetched_at_ms INTEGER NOT NULL,
    PRIMARY KEY (depot_path, have_rev)
);

CREATE TABLE IF NOT EXISTS file_revisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    depot_path TEXT,
    rel_path TEXT NOT NULL,
    local_path TEXT NOT NULL,
    blob_sha TEXT REFERENCES content_blobs(sha256),
    existed INTEGER NOT NULL DEFAULT 1,
    is_binary INTEGER NOT NULL DEFAULT 0,
    mtime_ms INTEGER NOT NULL,
    byte_len INTEGER NOT NULL,
    observed_at_ms INTEGER NOT NULL,
    terminal_id TEXT,
    turn_num INTEGER,
    source TEXT NOT NULL DEFAULT 'poll'
);

CREATE INDEX IF NOT EXISTS idx_file_rev_ws_path_time ON file_revisions(workspace_id, rel_path, observed_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_file_rev_term_time ON file_revisions(terminal_id, observed_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_file_rev_ws_time ON file_revisions(workspace_id, observed_at_ms DESC);

CREATE TABLE IF NOT EXISTS agent_turns (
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
    ended_at_ms INTEGER,
    cl_number TEXT NOT NULL DEFAULT '',
    file_count INTEGER,
    added_total INTEGER NOT NULL DEFAULT 0,
    deleted_total INTEGER NOT NULL DEFAULT 0,
    materialized_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_agent_turns_term_time ON agent_turns(terminal_id, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_agent_turns_ws_time ON agent_turns(workspace_id, started_at_ms DESC);

CREATE TABLE IF NOT EXISTS turn_file_baselines (
    turn_id INTEGER NOT NULL REFERENCES agent_turns(id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    depot_path TEXT,
    local_path TEXT NOT NULL,
    baseline_sha TEXT REFERENCES content_blobs(sha256),
    existed INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (turn_id, rel_path)
);

CREATE TABLE IF NOT EXISTS turn_file_changes (
    turn_id INTEGER NOT NULL REFERENCES agent_turns(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    cl_number TEXT NOT NULL DEFAULT '',
    rel_path TEXT NOT NULL,
    depot_path TEXT,
    local_path TEXT NOT NULL DEFAULT '',
    action TEXT NOT NULL DEFAULT 'edit',
    file_type TEXT NOT NULL DEFAULT '',
    is_opened INTEGER NOT NULL DEFAULT 0,
    is_binary INTEGER NOT NULL DEFAULT 0,
    existed_before INTEGER NOT NULL DEFAULT 1,
    existed_after INTEGER NOT NULL DEFAULT 1,
    added INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    modified_at_ms INTEGER,
    baseline_sha TEXT REFERENCES content_blobs(sha256),
    current_sha TEXT REFERENCES content_blobs(sha256),
    baseline_source TEXT NOT NULL DEFAULT 'turn_start',
    diff_lines_json TEXT,
    diff_truncated INTEGER NOT NULL DEFAULT 0,
    diff_note TEXT,
    PRIMARY KEY (turn_id, workspace_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_turn_fc_ws_cl ON turn_file_changes(workspace_id, cl_number, turn_id DESC);
-- Note: v4/v5 column-dependent indexes (`idx_agent_turns_ws_cl_time`,
-- `idx_agent_turns_ws_status_time`, `idx_turn_fc_turn_ws_cl`) are created
-- post-`ALTER TABLE` in `Store::migrate()` for safe upgrades from pre-v4 databases.

CREATE TABLE IF NOT EXISTS tracking_markers (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    started_at_ms INTEGER NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    anchor_turn_id INTEGER,
    anchor_logical_turn INTEGER,
    terminal_id TEXT
);

CREATE TABLE IF NOT EXISTS tracking_marker_baselines (
    workspace_id TEXT NOT NULL REFERENCES tracking_markers(workspace_id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    depot_path TEXT,
    local_path TEXT NOT NULL,
    baseline_sha TEXT REFERENCES content_blobs(sha256),
    existed INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (workspace_id, rel_path)
);

CREATE TABLE IF NOT EXISTS maintenance_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
