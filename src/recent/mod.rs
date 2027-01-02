pub mod diff;
mod marker;
mod range;

pub use marker::{record_tracking_marker, summarize_tracking_marker, TrackingMarkerSummary};
use range::{
    collect_span_turns, effective_span_terminal, evaluate_turn_range_files, order_turn_pair,
    resolve_range_file_baseline,
};

use crate::cli::inspect::{
    derive_rel_path, is_binary_filetype, resolve_local_disk_path, sanitize_diff_line,
    FileDiffResult,
};
use crate::config::{build_ignore_globset, is_windows_path};
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{
    effective_cl_kind, AgentTurnRecord, CachedOpenedFile, DepotRevBlobRecord, FileRevisionRecord,
    Store, TurnFileBaselineRecord, TurnFileChangeRecord, WorkspaceRecord,
};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const BLOCKED_COALESCE_MS: i64 = 60 * 60 * 1000;
pub const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;
pub const MAX_TURNS_PER_WORKSPACE: usize = 50;
pub const DEFAULT_MAX_STORAGE_MB: u64 = 32;
pub const DEFAULT_INLINE_DIFF_LIMIT: usize = 1500;
const MAX_TOTAL_INLINE_DIFF_LINES: usize = 6000;
const P4_PRINT_MAX_CONCURRENCY: usize = 6;
const LIVE_MTIME_SAFE_AGE_MS: i64 = 2_000;

const DEFAULT_PRUNE_RETENTION_HOURS: u64 = 168;
const RECENT_CANDIDATE_LOOKBACK_MS: i64 = 24 * 3600 * 1000;
const AVAILABLE_TURNS_LIMIT: usize = 25;
const TURN_PREVIEW_FILES_MAX: usize = 3;

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn metadata_mtime_ms(meta: &fs::Metadata) -> Option<i64> {
    let modified = meta.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).ok(),
        Err(e) => i64::try_from(e.duration().as_millis()).ok().map(|v| -v),
    }
}

pub fn file_mtime_ms(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    metadata_mtime_ms(&meta)
}

fn is_no_have_action(action: &str) -> bool {
    matches!(action, "add" | "branch" | "import")
}

fn normalize_cl_filter(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("unopened") {
        Some("unopened".to_string())
    } else if trimmed.eq_ignore_ascii_case("default") {
        Some("default".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

fn candidate_matches_cl_filter(
    opened: Option<&CachedOpenedFile>,
    cl_filter: Option<&str>,
) -> bool {
    let Some(want_cl) = cl_filter else {
        return true;
    };
    if want_cl.eq_ignore_ascii_case("unopened") {
        opened.is_none()
    } else {
        opened.is_some_and(|o| {
            let ocl = o.cl_number.trim();
            if want_cl.eq_ignore_ascii_case("default") {
                ocl.is_empty() || ocl.eq_ignore_ascii_case("default")
            } else {
                ocl == want_cl
            }
        })
    }
}

fn file_change_matches_cl_filter(f: &RecentFileChange, want_cl: &str) -> bool {
    if want_cl.eq_ignore_ascii_case("unopened") {
        !f.is_opened || f.cl.trim().is_empty()
    } else if want_cl.eq_ignore_ascii_case("default") {
        f.is_opened && (f.cl.trim().is_empty() || f.cl.trim().eq_ignore_ascii_case("default"))
    } else {
        f.is_opened && f.cl.trim() == want_cl
    }
}

fn turn_cl_matches_filter(turn_cl: &str, want_cl: &str) -> bool {
    if want_cl.eq_ignore_ascii_case("unopened") {
        false
    } else if want_cl.eq_ignore_ascii_case("default") {
        turn_cl.trim().eq_ignore_ascii_case("default")
    } else {
        turn_cl.trim() == want_cl
    }
}

fn infer_workspace_cl(store: &Store, ws: &WorkspaceRecord) -> Result<Option<String>> {
    let sessions = store.list_sessions()?;
    if let Some(cl) = sessions
        .iter()
        .find(|s| s.workspace_id == ws.id && s.state == "active" && s.active_cl.is_some())
        .or_else(|| {
            sessions
                .iter()
                .find(|s| s.workspace_id == ws.id && s.active_cl.is_some())
        })
        .and_then(|s| s.active_cl)
    {
        return Ok(Some(cl.to_string()));
    }
    let opened = store.list_cached_opened_files(Some(&ws.p4client))?;
    let mut distinct_cls: HashSet<&str> = HashSet::new();
    for o in &opened {
        let cl = o.cl_number.trim();
        if !cl.is_empty() {
            distinct_cls.insert(cl);
        }
    }
    if distinct_cls.len() == 1 {
        return Ok(distinct_cls.into_iter().next().map(str::to_string));
    }
    Ok(None)
}

fn scope_for_ws(ws: &WorkspaceRecord) -> P4Scope {
    P4Scope {
        p4port: Some(ws.p4port.clone()),
        p4user: Some(ws.p4user.clone()),
        p4client: Some(ws.p4client.clone()),
        cwd: Some(PathBuf::from(&ws.root_path)),
    }
}

fn resolve_lexical_segments(path_str: &str) -> Option<Vec<String>> {
    let normalized = path_str.replace('\\', "/");
    let mut segs: Vec<String> = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                segs.pop()?;
            }
            seg => segs.push(seg.to_string()),
        }
    }
    if segs.is_empty() {
        None
    } else {
        Some(segs)
    }
}

fn split_windows_prefix_and_segs(raw: &str) -> Option<(String, Vec<String>)> {
    let stripped = raw
        .strip_prefix("\\\\?\\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(raw);
    let norm = stripped.replace('/', "\\");
    let bytes = norm.as_bytes();

    let (prefix, rest) = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        (norm[..2].to_ascii_lowercase(), &norm[2..])
    } else if let Some(after_unc) = norm.strip_prefix("\\\\") {
        let mut parts = after_unc.splitn(3, '\\');
        let server = parts.next().filter(|s| !s.is_empty())?;
        let share = parts.next().filter(|s| !s.is_empty())?;
        let tail = parts.next().unwrap_or("");
        (
            format!(
                "\\\\{}\\{}",
                server.to_ascii_lowercase(),
                share.to_ascii_lowercase()
            ),
            tail,
        )
    } else {
        return None;
    };

    let mut segs: Vec<String> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => continue,
            ".." => {
                segs.pop()?;
            }
            seg => segs.push(seg.to_string()),
        }
    }
    Some((prefix, segs))
}

/// Best-effort canonicalization of the longest existing ancestor prefix of `path`,
/// so symlinks like macOS `/var` -> `/private/var` match even for non-existent files
/// or paths containing `..` after non-existent segments.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let cleaned = if path.to_string_lossy().starts_with('/') {
        if let Some(segs) = posix_abs_segments(path) {
            let mut pb = PathBuf::from("/");
            for s in segs {
                pb.push(s);
            }
            pb
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };
    if let Ok(c) = fs::canonicalize(&cleaned) {
        return c;
    }
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = cleaned.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing_tail.push(name.to_os_string());
        } else {
            break;
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in missing_tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cur = parent;
    }
    cleaned
}

fn posix_abs_segments(path: &Path) -> Option<Vec<String>> {
    let mut segs: Vec<String> = Vec::new();
    let mut saw_root = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => {
                saw_root = true;
                segs.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                segs.pop()?;
            }
            Component::Normal(s) => {
                segs.push(s.to_string_lossy().to_string());
            }
            Component::Prefix(_) => return None,
        }
    }
    if saw_root {
        Some(segs)
    } else {
        None
    }
}

/// Normalize an absolute or workspace-relative file path to a forward-slash relative path
/// strictly inside `ws.root_path`. Returns `None` if outside root, empty, or escaping via `..`.
pub fn normalize_rel_path(ws: &WorkspaceRecord, raw_path: &Path) -> Option<String> {
    NormalizedRoot::new(ws).normalize(raw_path)
}

fn rel_key(ws: &WorkspaceRecord, rel_path: &str) -> String {
    if is_windows_path(&ws.root_path) {
        rel_path.to_ascii_lowercase()
    } else {
        rel_path.to_string()
    }
}

/// Pre-canonicalized workspace root for normalizing many paths in a workspace without
/// calling `fs::canonicalize` on `ws.root_path` or clean lexical subpaths repeatedly.
struct NormalizedRoot {
    is_win: bool,
    raw_root_trimmed: String,
    canon_root_trimmed: String,
    win_prefix_segs: Option<(String, Vec<String>)>,
    posix_root_segs: Option<Vec<String>>,
}

impl NormalizedRoot {
    fn new(ws: &WorkspaceRecord) -> Self {
        let is_win = is_windows_path(&ws.root_path);
        if is_win {
            let root_str = if cfg!(windows) {
                canonicalize_best_effort(Path::new(&ws.root_path))
                    .to_string_lossy()
                    .to_string()
            } else {
                ws.root_path.clone()
            };
            let win_prefix_segs = split_windows_prefix_and_segs(&root_str);
            Self {
                is_win,
                raw_root_trimmed: ws.root_path.trim_end_matches(['\\', '/']).to_string(),
                canon_root_trimmed: root_str.trim_end_matches(['\\', '/']).to_string(),
                win_prefix_segs,
                posix_root_segs: None,
            }
        } else {
            let canon_root = if ws.root_path.starts_with('/') {
                canonicalize_best_effort(Path::new(&ws.root_path))
            } else {
                PathBuf::from(&ws.root_path)
            };
            let posix_root_segs = if ws.root_path.starts_with('/') {
                posix_abs_segments(&canon_root)
            } else {
                None
            };
            Self {
                is_win,
                raw_root_trimmed: ws.root_path.trim_end_matches('/').to_string(),
                canon_root_trimmed: canon_root.to_string_lossy().trim_end_matches('/').to_string(),
                win_prefix_segs: None,
                posix_root_segs,
            }
        }
    }

    fn key(&self, rel_path: &str) -> String {
        if self.is_win {
            rel_path.to_ascii_lowercase()
        } else {
            rel_path.to_string()
        }
    }

    fn normalize(&self, raw_path: &Path) -> Option<String> {
        let raw_str = raw_path.to_string_lossy();
        let trimmed = raw_str.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.is_win {
            if is_windows_path(trimmed) {
                let (root_prefix, root_segs) = self.win_prefix_segs.as_ref()?;
                let cand_str = if cfg!(windows) {
                    canonicalize_best_effort(Path::new(trimmed))
                        .to_string_lossy()
                        .to_string()
                } else {
                    trimmed.to_string()
                };
                let (raw_prefix, raw_segs) = split_windows_prefix_and_segs(&cand_str)?;
                if root_prefix != &raw_prefix || raw_segs.len() <= root_segs.len() {
                    return None;
                }
                for (a, b) in root_segs.iter().zip(raw_segs.iter()) {
                    if !a.eq_ignore_ascii_case(b) {
                        return None;
                    }
                }
                let rel = &raw_segs[root_segs.len()..];
                if rel.is_empty() {
                    None
                } else {
                    Some(rel.join("/"))
                }
            } else if trimmed.starts_with('/') {
                None
            } else {
                resolve_lexical_segments(trimmed).map(|segs| segs.join("/"))
            }
        } else {
            if is_windows_path(trimmed) {
                return None;
            }
            if trimmed.starts_with('/') {
                // Fast path: lexical prefix match under canon_root or raw_root with no `..`
                for base in [&self.canon_root_trimmed, &self.raw_root_trimmed] {
                    if !base.is_empty() {
                        if let Some(rest) = trimmed.strip_prefix(base.as_str()) {
                            if let Some(rel) = rest.strip_prefix('/') {
                                if !rel.is_empty()
                                    && rel != ".."
                                    && !rel.contains("/../")
                                    && !rel.ends_with("/..")
                                    && !rel.starts_with("../")
                                {
                                    return resolve_lexical_segments(rel).map(|segs| segs.join("/"));
                                }
                            }
                        }
                    }
                }
                let root_segs = self.posix_root_segs.as_ref()?;
                let canon_raw = canonicalize_best_effort(Path::new(trimmed));
                let raw_segs = posix_abs_segments(&canon_raw)?;
                if raw_segs.len() <= root_segs.len() || raw_segs[..root_segs.len()] != root_segs[..] {
                    return None;
                }
                let rel = &raw_segs[root_segs.len()..];
                if rel.is_empty() {
                    None
                } else {
                    Some(rel.join("/"))
                }
            } else {
                resolve_lexical_segments(trimmed).map(|segs| segs.join("/"))
            }
        }
    }

    fn normalized_rel_for_opened(&self, ws: &WorkspaceRecord, f: &CachedOpenedFile) -> Option<String> {
        if let Some(ref lp) = f.local_path {
            if !lp.is_empty() {
                if let Some(rel) = self.normalize(Path::new(lp)) {
                    return Some(rel);
                }
            }
        }
        let derived = derive_rel_path(
            ws,
            &f.depot_path,
            f.client_file.as_deref(),
            f.local_path.as_deref(),
        );
        self.normalize(Path::new(&derived))
    }
}

fn normalized_rel_for_opened(ws: &WorkspaceRecord, f: &CachedOpenedFile) -> Option<String> {
    NormalizedRoot::new(ws).normalized_rel_for_opened(ws, f)
}

#[derive(Debug, Clone)]
struct CandidateFile {
    rel_path: String,
    depot_path: Option<String>,
    local_path: String,
    file_type: Option<String>,
}

/// Snapshot the current on-disk state of candidate workspace files into `file_revisions` /
/// `content_blobs`, reusing unchanged revisions via `(existed, mtime_ms, byte_len)` fast-path.
pub fn snapshot_workspace_files(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: Option<&str>,
    turn_num: Option<i64>,
    source: &str,
    now_ms: i64,
) -> Result<Vec<FileRevisionRecord>> {
    let ignore_set = build_ignore_globset(ignore_patterns)?;
    let mut candidates: BTreeMap<String, CandidateFile> = BTreeMap::new();

    // 1. Opened files from cache
    for f in store.list_cached_opened_files(Some(&ws.p4client))? {
        let Some(rel_path) = normalized_rel_for_opened(ws, &f) else {
            continue;
        };
        let local_path = resolve_local_disk_path(ws, &rel_path, f.local_path.as_deref())
            .to_string_lossy()
            .to_string();
        let key = rel_key(ws, &rel_path);
        candidates.insert(
            key,
            CandidateFile {
                rel_path,
                depot_path: Some(f.depot_path),
                local_path,
                file_type: Some(f.file_type),
            },
        );
    }

    // 2. Distinct recent paths observed in the last 24h
    for (raw_rel, depot_path, local_path) in
        store.list_distinct_recent_paths(&ws.id, now_ms.saturating_sub(RECENT_CANDIDATE_LOOKBACK_MS))?
    {
        let Some(rel_path) = normalize_rel_path(ws, Path::new(&raw_rel)) else {
            continue;
        };
        let key = rel_key(ws, &rel_path);
        candidates
            .entry(key)
            .and_modify(|c| {
                if c.depot_path.is_none() && depot_path.is_some() {
                    c.depot_path = depot_path.clone();
                }
            })
            .or_insert_with(|| CandidateFile {
                local_path: if local_path.is_empty() {
                    Path::new(&ws.root_path)
                        .join(&rel_path)
                        .to_string_lossy()
                        .to_string()
                } else {
                    local_path
                },
                rel_path,
                depot_path,
                file_type: None,
            });
    }

    // 3. Latest turn's baselines for this workspace
    if let Some(latest_turn) = store.list_turns(None, Some(&ws.id), 1)?.into_iter().next() {
        for b in store.list_turn_baselines(latest_turn.id)? {
            let Some(rel_path) = normalize_rel_path(ws, Path::new(&b.rel_path)) else {
                continue;
            };
            let key = rel_key(ws, &rel_path);
            candidates
                .entry(key)
                .and_modify(|c| {
                    if c.depot_path.is_none() && b.depot_path.is_some() {
                        c.depot_path = b.depot_path.clone();
                    }
                })
                .or_insert_with(|| CandidateFile {
                    local_path: if b.local_path.is_empty() {
                        Path::new(&ws.root_path)
                            .join(&rel_path)
                            .to_string_lossy()
                            .to_string()
                    } else {
                        b.local_path
                    },
                    rel_path,
                    depot_path: b.depot_path,
                    file_type: None,
                });
        }
    }

    let mut out = Vec::with_capacity(candidates.len());

    for cand in candidates.into_values() {
        if ignore_set.is_match(&cand.rel_path) {
            continue;
        }
        let disk_path = resolve_local_disk_path(ws, &cand.rel_path, Some(&cand.local_path));
        let disk_path_str = disk_path.to_string_lossy().to_string();
        let latest = store.latest_file_revision(&ws.id, &cand.rel_path)?;

        match fs::metadata(&disk_path) {
            Ok(meta) if meta.is_file() => {
                let cur_mtime = metadata_mtime_ms(&meta).unwrap_or(now_ms);
                let cur_len = meta.len() as i64;

                // Fast-path: reuse latest revision when existed + mtime_ms + byte_len match
                if latest
                    .as_ref()
                    .is_some_and(|prev| prev.existed && prev.mtime_ms == cur_mtime && prev.byte_len == cur_len)
                {
                    out.push(latest.unwrap());
                    continue;
                }

                let known_binary = cand
                    .file_type
                    .as_deref()
                    .is_some_and(is_binary_filetype);
                let (blob_sha, is_binary, actual_len) =
                    if known_binary || meta.len() > MAX_SNAPSHOT_BYTES {
                        (None, true, cur_len)
                    } else {
                        match fs::read(&disk_path) {
                            Ok(bytes) => {
                                let blen = bytes.len() as i64;
                                if bytes.len() as u64 > MAX_SNAPSHOT_BYTES
                                    || bytes.contains(&0u8)
                                    || std::str::from_utf8(&bytes).is_err()
                                {
                                    (None, true, blen)
                                } else {
                                    let sha = store.put_content_blob(&bytes)?;
                                    (Some(sha), false, blen)
                                }
                            }
                            Err(_) => continue,
                        }
                    };

                // Content-identical mtime bump: update mtime_ms in place instead of inserting a duplicate row
                if let Some(mut prev) = latest {
                    if prev.existed
                        && !prev.is_binary
                        && !is_binary
                        && prev.blob_sha == blob_sha
                        && prev.byte_len == actual_len
                    {
                        store.update_file_revision_mtime(
                            prev.id,
                            cur_mtime,
                            cand.depot_path.as_deref(),
                        )?;
                        prev.mtime_ms = cur_mtime;
                        if let Some(dp) = cand.depot_path {
                            prev.depot_path = Some(dp);
                        }
                        out.push(prev);
                        continue;
                    }
                }

                let mut rec = FileRevisionRecord {
                    id: 0,
                    workspace_id: ws.id.clone(),
                    depot_path: cand.depot_path,
                    rel_path: cand.rel_path,
                    local_path: disk_path_str,
                    blob_sha,
                    existed: true,
                    is_binary,
                    mtime_ms: cur_mtime,
                    byte_len: actual_len,
                    observed_at_ms: now_ms,
                    terminal_id: terminal_id.map(str::to_string),
                    turn_num,
                    source: source.to_string(),
                };
                rec.id = store.insert_file_revision(&rec)?;
                out.push(rec);
            }
            _ => {
                // Missing on disk: record deletion if latest had existed == true or none
                if let Some(prev) = latest {
                    if !prev.existed {
                        out.push(prev);
                        continue;
                    }
                    let mut rec = FileRevisionRecord {
                        id: 0,
                        workspace_id: ws.id.clone(),
                        depot_path: cand.depot_path.or(prev.depot_path),
                        rel_path: cand.rel_path,
                        local_path: disk_path_str,
                        blob_sha: None,
                        existed: false,
                        is_binary: false,
                        mtime_ms: now_ms,
                        byte_len: 0,
                        observed_at_ms: now_ms,
                        terminal_id: terminal_id.map(str::to_string),
                        turn_num,
                        source: source.to_string(),
                    };
                    rec.id = store.insert_file_revision(&rec)?;
                    out.push(rec);
                } else {
                    let mut rec = FileRevisionRecord {
                        id: 0,
                        workspace_id: ws.id.clone(),
                        depot_path: cand.depot_path,
                        rel_path: cand.rel_path,
                        local_path: disk_path_str,
                        blob_sha: None,
                        existed: false,
                        is_binary: false,
                        mtime_ms: now_ms,
                        byte_len: 0,
                        observed_at_ms: now_ms,
                        terminal_id: terminal_id.map(str::to_string),
                        turn_num,
                        source: source.to_string(),
                    };
                    rec.id = store.insert_file_revision(&rec)?;
                    out.push(rec);
                }
            }
        }
    }

    Ok(out)
}

/// Begin or continue a logical agent turn, snapshot candidate workspace files, record
/// `INSERT OR IGNORE` turn baselines (preserving pre-block baselines), and opportunistically prune.
pub fn record_turn_start(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: &str,
    agent_name: &str,
    raw_turn: i64,
    now_ms: i64,
) -> Result<(AgentTurnRecord, bool)> {
    record_turn_start_with_retention(
        store,
        ws,
        ignore_patterns,
        terminal_id,
        agent_name,
        raw_turn,
        now_ms,
        DEFAULT_PRUNE_RETENTION_HOURS,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_turn_start_with_retention(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: &str,
    agent_name: &str,
    raw_turn: i64,
    now_ms: i64,
    retention_hours: u64,
) -> Result<(AgentTurnRecord, bool)> {
    record_turn_start_with_budget(
        store,
        ws,
        ignore_patterns,
        terminal_id,
        agent_name,
        raw_turn,
        now_ms,
        retention_hours,
        DEFAULT_MAX_STORAGE_MB,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_turn_start_with_budget(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: &str,
    agent_name: &str,
    raw_turn: i64,
    now_ms: i64,
    retention_hours: u64,
    max_storage_mb: u64,
) -> Result<(AgentTurnRecord, bool)> {
    let (mut turn, created) = store.begin_or_continue_turn(
        terminal_id,
        agent_name,
        Some(&ws.id),
        raw_turn,
        now_ms,
        BLOCKED_COALESCE_MS,
    )?;

    if turn.cl_number.is_empty() || turn.cl_number == "default" {
        if let Ok(Some(seed_cl)) = infer_workspace_cl(store, ws) {
            if store.set_turn_cl_if_empty(turn.id, &seed_cl).unwrap_or(false) {
                turn.cl_number = seed_cl;
            }
        }
    }

    let revisions = snapshot_workspace_files(
        store,
        ws,
        ignore_patterns,
        Some(terminal_id),
        Some(turn.logical_turn),
        "turn_start",
        now_ms,
    )?;

    let baselines: Vec<TurnFileBaselineRecord> = revisions
        .iter()
        .map(|rev| TurnFileBaselineRecord {
            turn_id: turn.id,
            rel_path: rev.rel_path.clone(),
            depot_path: rev.depot_path.clone(),
            local_path: rev.local_path.clone(),
            baseline_sha: rev.blob_sha.clone(),
            existed: rev.existed,
        })
        .collect();
    if !baselines.is_empty() {
        store.upsert_turn_baselines(turn.id, &baselines)?;
    }

    let _ = store.maybe_prune_recent_history(
        retention_hours,
        MAX_TURNS_PER_WORKSPACE,
        max_storage_mb,
        now_ms,
    );

    Ok((turn, created))
}

/// Finish an agent turn, snapshot candidate workspace files with source `"turn_end"`,
/// compact untouched baseline rows (when not `"blocked"`), and run throttled maintenance.
#[allow(clippy::too_many_arguments)]
pub fn record_turn_end(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: &str,
    agent_name: &str,
    raw_turn: i64,
    end_state: &str,
    now_ms: i64,
) -> Result<AgentTurnRecord> {
    record_turn_end_with_budget(
        store,
        ws,
        ignore_patterns,
        terminal_id,
        agent_name,
        raw_turn,
        end_state,
        now_ms,
        DEFAULT_PRUNE_RETENTION_HOURS,
        DEFAULT_MAX_STORAGE_MB,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_turn_end_with_budget(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: &str,
    agent_name: &str,
    raw_turn: i64,
    end_state: &str,
    now_ms: i64,
    retention_hours: u64,
    max_storage_mb: u64,
) -> Result<AgentTurnRecord> {
    let turn = store.finish_turn(
        terminal_id,
        agent_name,
        Some(&ws.id),
        raw_turn,
        end_state,
        now_ms,
    )?;
    let post_revs = snapshot_workspace_files(
        store,
        ws,
        ignore_patterns,
        Some(terminal_id),
        Some(turn.logical_turn),
        "turn_end",
        now_ms,
    )?;

    if !end_state.eq_ignore_ascii_case("blocked") {
        let baselines = store.list_turn_baselines(turn.id)?;
        if !baselines.is_empty() {
            let post_by_key: HashMap<String, &FileRevisionRecord> = post_revs
                .iter()
                .map(|r| (rel_key(ws, &r.rel_path), r))
                .collect();
            let mut unchanged_paths: Vec<String> = Vec::new();
            for b in &baselines {
                let k = rel_key(ws, &b.rel_path);
                if let Some(post) = post_by_key.get(&k) {
                    let unchanged = b.existed == post.existed
                        && ((!post.is_binary && b.baseline_sha == post.blob_sha)
                            || (b.baseline_sha.is_none()
                                && post.is_binary
                                && post.mtime_ms < turn.started_at_ms));
                    if unchanged {
                        unchanged_paths.push(b.rel_path.clone());
                    }
                }
            }
            if !unchanged_paths.is_empty() {
                store.delete_turn_baselines_for_paths(turn.id, &unchanged_paths)?;
            }
        }
        // Materialize frozen turn changes + CL attribution + cached diffs for O(1) past-turn queries
        let _ = materialize_completed_turn_on_end(store, ws, &turn, now_ms);
    }

    let _ = store.maybe_prune_recent_history(
        retention_hours,
        MAX_TURNS_PER_WORKSPACE,
        max_storage_mb,
        now_ms,
    );

    Ok(store.get_turn_by_id(turn.id)?.unwrap_or(turn))
}

/// Record a pre- or post-edit hook snapshot for a single file (opened or unopened).
/// On `phase == "pre"` during an active `working` turn, also inserts an `INSERT OR IGNORE`
/// baseline so first-touched unopened files get exact pre-edit baselines.
pub fn record_hook_edit(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    path: &Path,
    phase: &str,
    terminal_id: Option<&str>,
    now_ms: i64,
) -> Result<Option<FileRevisionRecord>> {
    let Some(rel_path) = normalize_rel_path(ws, path) else {
        return Ok(None);
    };
    let ignore_set = build_ignore_globset(ignore_patterns)?;
    if ignore_set.is_match(&rel_path) {
        return Ok(None);
    }

    let target_key = rel_key(ws, &rel_path);
    let opened_match = store
        .list_cached_opened_files(Some(&ws.p4client))?
        .into_iter()
        .find(|f| {
            normalized_rel_for_opened(ws, f)
                .map(|r| rel_key(ws, &r) == target_key)
                .unwrap_or(false)
        });

    let depot_path = opened_match
        .as_ref()
        .map(|o| o.depot_path.clone())
        .or_else(|| {
            store
                .latest_file_revision(&ws.id, &rel_path)
                .ok()
                .flatten()
                .and_then(|r| r.depot_path)
        });
    let file_type = opened_match.as_ref().map(|o| o.file_type.as_str());

    let disk_path = resolve_local_disk_path(
        ws,
        &rel_path,
        opened_match.as_ref().and_then(|o| o.local_path.as_deref()),
    );
    let disk_path_str = disk_path.to_string_lossy().to_string();

    let (existed, is_binary, blob_sha, mtime_ms, byte_len) = match fs::metadata(&disk_path) {
        Ok(meta) if meta.is_file() => {
            let mtime = metadata_mtime_ms(&meta).unwrap_or(now_ms);
            let len = meta.len() as i64;
            if file_type.is_some_and(is_binary_filetype) || meta.len() > MAX_SNAPSHOT_BYTES {
                (true, true, None, mtime, len)
            } else {
                match fs::read(&disk_path) {
                    Ok(bytes) => {
                        let blen = bytes.len() as i64;
                        if bytes.len() as u64 > MAX_SNAPSHOT_BYTES
                            || bytes.contains(&0u8)
                            || std::str::from_utf8(&bytes).is_err()
                        {
                            (true, true, None, mtime, blen)
                        } else {
                            let sha = store.put_content_blob(&bytes)?;
                            (true, false, Some(sha), mtime, blen)
                        }
                    }
                    Err(_) => (false, false, None, now_ms, 0),
                }
            }
        }
        _ => (false, false, None, now_ms, 0),
    };

    let active_turn = if let Some(tid) = terminal_id {
        store
            .list_turns(Some(tid), None, 1)?
            .into_iter()
            .next()
            .filter(|t| {
                t.status == "working"
                    && t.workspace_id
                        .as_deref()
                        .map_or(true, |wid| wid == ws.id)
            })
    } else {
        None
    };

    if let (Some(turn), Some(opened)) = (&active_turn, &opened_match) {
        let opened_cl = opened.cl_number.trim();
        if !opened_cl.is_empty()
            && (turn.cl_number.is_empty()
                || (turn.cl_number == "default" && !opened_cl.eq_ignore_ascii_case("default")))
        {
            let _ = store.set_turn_cl_if_empty(turn.id, opened_cl);
        }
    }

    let norm_phase = phase.trim().to_ascii_lowercase();
    let latest = store.latest_file_revision(&ws.id, &rel_path)?;

    if norm_phase == "post" {
        if let Some(prev) = latest {
            if prev.terminal_id.as_deref() == terminal_id
                && prev.existed == existed
                && prev.is_binary == is_binary
                && prev.blob_sha == blob_sha
                && prev.byte_len == byte_len
                && (!is_binary || prev.mtime_ms == mtime_ms)
            {
                return Ok(Some(prev));
            }
        }
    } else if norm_phase == "pre" {
        if let Some(prev) = latest {
            if prev.source == "hook_pre"
                && prev.terminal_id.as_deref() == terminal_id
                && prev.existed == existed
                && prev.is_binary == is_binary
                && prev.blob_sha == blob_sha
                && prev.byte_len == byte_len
                && (!is_binary || prev.mtime_ms == mtime_ms)
            {
                if let Some(ref turn) = active_turn {
                    store.upsert_turn_baselines(
                        turn.id,
                        &[TurnFileBaselineRecord {
                            turn_id: turn.id,
                            rel_path,
                            depot_path,
                            local_path: disk_path_str,
                            baseline_sha: blob_sha,
                            existed,
                        }],
                    )?;
                }
                return Ok(Some(prev));
            }
        }
    }

    let mut rec = FileRevisionRecord {
        id: 0,
        workspace_id: ws.id.clone(),
        depot_path: depot_path.clone(),
        rel_path: rel_path.clone(),
        local_path: disk_path_str.clone(),
        blob_sha: blob_sha.clone(),
        existed,
        is_binary,
        mtime_ms,
        byte_len,
        observed_at_ms: now_ms,
        terminal_id: terminal_id.map(str::to_string),
        turn_num: active_turn.as_ref().map(|t| t.logical_turn),
        source: format!("hook_{norm_phase}"),
    };
    rec.id = store.insert_file_revision(&rec)?;

    if norm_phase == "pre" {
        if let Some(ref turn) = active_turn {
            store.upsert_turn_baselines(
                turn.id,
                &[TurnFileBaselineRecord {
                    turn_id: turn.id,
                    rel_path,
                    depot_path,
                    local_path: disk_path_str,
                    baseline_sha: blob_sha,
                    existed,
                }],
            )?;
        }
    }

    Ok(Some(rec))
}

#[derive(Debug, Clone)]
pub struct ResolvedBaseline {
    pub sha: Option<String>,
    pub text: Option<String>,
    pub existed: bool,
    pub is_binary: bool,
    pub source: String,
    pub mtime_ms: Option<i64>,
    pub byte_len: Option<i64>,
}

fn load_blob_text(store: &Store, sha: &str) -> Result<Option<String>> {
    match store.get_content_blob(sha)? {
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(s) => Ok(Some(s)),
            Err(_) => Ok(None),
        },
        None => Ok(None),
    }
}

fn resolve_p4_have_baseline(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    rel_path: &str,
    opened: &CachedOpenedFile,
    now_ms: i64,
    eager_text: bool,
) -> Result<Option<ResolvedBaseline>> {
    let Some(rev) = opened.have_rev else {
        return Ok(None);
    };
    if rev <= 0 || is_no_have_action(&opened.action) {
        return Ok(None);
    }

    if let Some(cached) = store.get_depot_rev_blob(&opened.depot_path, rev)? {
        if cached.is_binary || cached.blob_sha.is_none() {
            return Ok(Some(ResolvedBaseline {
                sha: None,
                text: None,
                existed: true,
                is_binary: true,
                source: "p4_have".to_string(),
                mtime_ms: None,
                byte_len: Some(cached.byte_len),
            }));
        }
        if let Some(ref sha) = cached.blob_sha {
            if !eager_text {
                return Ok(Some(ResolvedBaseline {
                    sha: Some(sha.clone()),
                    text: None,
                    existed: true,
                    is_binary: false,
                    source: "p4_have".to_string(),
                    mtime_ms: None,
                    byte_len: Some(cached.byte_len),
                }));
            }
            if let Some(text) = load_blob_text(store, sha)? {
                return Ok(Some(ResolvedBaseline {
                    sha: Some(sha.clone()),
                    text: Some(text),
                    existed: true,
                    is_binary: false,
                    source: "p4_have".to_string(),
                    mtime_ms: None,
                    byte_len: Some(cached.byte_len),
                }));
            }
        }
    }

    // Cache miss: enforce binary filetype & 1 MiB local size OOM guard before calling `p4 print`
    let disk_path = resolve_local_disk_path(ws, rel_path, opened.local_path.as_deref());
    let local_len = fs::metadata(&disk_path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());

    if is_binary_filetype(&opened.file_type) || local_len.is_some_and(|l| l > MAX_SNAPSHOT_BYTES) {
        store.put_depot_rev_blob(&DepotRevBlobRecord {
            depot_path: opened.depot_path.clone(),
            have_rev: rev,
            blob_sha: None,
            is_binary: true,
            byte_len: local_len.unwrap_or(0) as i64,
            fetched_at_ms: now_ms,
        })?;
        return Ok(Some(ResolvedBaseline {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            source: "p4_have".to_string(),
            mtime_ms: None,
            byte_len: local_len.map(|l| l as i64),
        }));
    }

    let p4 = P4Client::new(runner, scope_for_ws(ws));
    let rev_spec = format!("{}#{}", opened.depot_path, rev);
    match p4.print_file(&rev_spec) {
        Ok(printed) => {
            let bytes = printed.as_bytes();
            let blen = bytes.len() as i64;
            if bytes.len() as u64 > MAX_SNAPSHOT_BYTES || bytes.contains(&0u8) {
                store.put_depot_rev_blob(&DepotRevBlobRecord {
                    depot_path: opened.depot_path.clone(),
                    have_rev: rev,
                    blob_sha: None,
                    is_binary: true,
                    byte_len: blen,
                    fetched_at_ms: now_ms,
                })?;
                Ok(Some(ResolvedBaseline {
                    sha: None,
                    text: None,
                    existed: true,
                    is_binary: true,
                    source: "p4_have".to_string(),
                    mtime_ms: None,
                    byte_len: Some(blen),
                }))
            } else {
                let sha = store.put_content_blob(bytes)?;
                store.put_depot_rev_blob(&DepotRevBlobRecord {
                    depot_path: opened.depot_path.clone(),
                    have_rev: rev,
                    blob_sha: Some(sha.clone()),
                    is_binary: false,
                    byte_len: blen,
                    fetched_at_ms: now_ms,
                })?;
                Ok(Some(ResolvedBaseline {
                    sha: Some(sha),
                    text: Some(printed),
                    existed: true,
                    is_binary: false,
                    source: "p4_have".to_string(),
                    mtime_ms: None,
                    byte_len: Some(blen),
                }))
            }
        }
        Err(_) => Ok(None),
    }
}

/// Pre-fetch uncached `p4 print` baselines in parallel (bounded concurrency) and persist them
/// into `content_blobs` / `depot_rev_blobs` so subsequent baseline lookups hit SQLite cache.
fn prefetch_p4_have_baselines(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    items: &[(&str, &CachedOpenedFile)],
    now_ms: i64,
) -> Result<()> {
    let mut to_fetch: Vec<(String, i64)> = Vec::new();
    let mut seen: HashSet<(String, i64)> = HashSet::new();

    for &(rel_path, opened) in items {
        let Some(rev) = opened.have_rev else {
            continue;
        };
        if rev <= 0 || is_no_have_action(&opened.action) {
            continue;
        }
        let dedup_key = (opened.depot_path.to_ascii_lowercase(), rev);
        if !seen.insert(dedup_key) {
            continue;
        }
        if store.get_depot_rev_blob(&opened.depot_path, rev)?.is_some() {
            continue;
        }
        let disk_path = resolve_local_disk_path(ws, rel_path, opened.local_path.as_deref());
        let local_len = fs::metadata(&disk_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        if is_binary_filetype(&opened.file_type) || local_len.is_some_and(|l| l > MAX_SNAPSHOT_BYTES)
        {
            store.put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path: opened.depot_path.clone(),
                have_rev: rev,
                blob_sha: None,
                is_binary: true,
                byte_len: local_len.unwrap_or(0) as i64,
                fetched_at_ms: now_ms,
            })?;
            continue;
        }
        to_fetch.push((opened.depot_path.clone(), rev));
    }

    if to_fetch.len() < 2 {
        return Ok(());
    }

    let scope = scope_for_ws(ws);
    let worker_count = P4_PRINT_MAX_CONCURRENCY.min(to_fetch.len());
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(String, i64, Option<String>)>> =
        std::sync::Mutex::new(Vec::with_capacity(to_fetch.len()));

    std::thread::scope(|s| {
        for _ in 0..worker_count {
            let to_fetch_ref = &to_fetch;
            let scope_ref = &scope;
            let next_idx_ref = &next_idx;
            let results_ref = &results;
            s.spawn(move || {
                let p4 = P4Client::new(runner, scope_ref.clone());
                loop {
                    let i = next_idx_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= to_fetch_ref.len() {
                        break;
                    }
                    let (ref depot_path, rev) = to_fetch_ref[i];
                    let rev_spec = format!("{depot_path}#{rev}");
                    let printed = p4.print_file(&rev_spec).ok();
                    if let Ok(mut guard) = results_ref.lock() {
                        guard.push((depot_path.clone(), rev, printed));
                    }
                }
            });
        }
    });

    for (depot_path, rev, printed_opt) in results.into_inner().unwrap_or_default() {
        let Some(printed) = printed_opt else {
            continue;
        };
        let bytes = printed.as_bytes();
        let blen = bytes.len() as i64;
        if bytes.len() as u64 > MAX_SNAPSHOT_BYTES || bytes.contains(&0u8) {
            store.put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path,
                have_rev: rev,
                blob_sha: None,
                is_binary: true,
                byte_len: blen,
                fetched_at_ms: now_ms,
            })?;
        } else {
            let sha = store.put_content_blob(bytes)?;
            store.put_depot_rev_blob(&DepotRevBlobRecord {
                depot_path,
                have_rev: rev,
                blob_sha: Some(sha),
                is_binary: false,
                byte_len: blen,
                fetched_at_ms: now_ms,
            })?;
        }
    }

    Ok(())
}

fn baseline_from_revision(
    store: &Store,
    rev: &FileRevisionRecord,
    eager_text: bool,
    source_label: &str,
) -> Result<Option<ResolvedBaseline>> {
    if !rev.existed {
        return Ok(Some(ResolvedBaseline {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            source: "new_file".to_string(),
            mtime_ms: Some(rev.mtime_ms),
            byte_len: Some(0),
        }));
    }
    if rev.is_binary || rev.blob_sha.is_none() {
        return Ok(Some(ResolvedBaseline {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            source: source_label.to_string(),
            mtime_ms: Some(rev.mtime_ms),
            byte_len: Some(rev.byte_len),
        }));
    }
    if let Some(ref sha) = rev.blob_sha {
        if !eager_text {
            return Ok(Some(ResolvedBaseline {
                sha: Some(sha.clone()),
                text: None,
                existed: true,
                is_binary: false,
                source: source_label.to_string(),
                mtime_ms: Some(rev.mtime_ms),
                byte_len: Some(rev.byte_len),
            }));
        }
        if let Some(text) = load_blob_text(store, sha)? {
            return Ok(Some(ResolvedBaseline {
                sha: Some(sha.clone()),
                text: Some(text),
                existed: true,
                is_binary: false,
                source: source_label.to_string(),
                mtime_ms: Some(rev.mtime_ms),
                byte_len: Some(rev.byte_len),
            }));
        }
    }
    Ok(None)
}

/// 5-step baseline resolution for a file within a specific agent turn:
/// 1. `turn_file_baselines` entry (`"turn_start"`, or `"new_file"` if `existed == false`)
/// 2. Latest `file_revisions` at or before `turn.started_at_ms` (`"prior_rev"`)
/// 3. Earliest `hook_pre` revision during this turn (`"hook_pre"`)
/// 4. Guarded/cached `p4 print <depot>#<have_rev>` (`"p4_have"`)
/// 5. Empty baseline (`"new_file"`)
pub fn resolve_baseline_for_turn(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    turn: &AgentTurnRecord,
    rel_path: &str,
    opened_meta: Option<&CachedOpenedFile>,
) -> Result<ResolvedBaseline> {
    resolve_baseline_for_turn_single(store, runner, ws, turn, rel_path, opened_meta, now_ms(), true)
}

/// Targeted O(1)/O(log N) single-file baseline resolution for `px file-diff --since-turn`.
/// Avoids loading all workspace baselines and all workspace revisions.
#[allow(clippy::too_many_arguments)]
fn resolve_baseline_for_turn_single(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    turn: &AgentTurnRecord,
    rel_path: &str,
    opened_meta: Option<&CachedOpenedFile>,
    now: i64,
    eager_text: bool,
) -> Result<ResolvedBaseline> {
    let is_win = is_windows_path(&ws.root_path);

    // Step 1: O(1) primary-key lookup in turn_file_baselines
    if let Some(b) = store.get_turn_baseline(turn.id, rel_path, is_win)? {
        if !b.existed {
            return Ok(ResolvedBaseline {
                sha: None,
                text: Some(String::new()),
                existed: false,
                is_binary: false,
                source: "new_file".to_string(),
                mtime_ms: None,
                byte_len: Some(0),
            });
        }
        if let Some(ref sha) = b.baseline_sha {
            if !eager_text {
                return Ok(ResolvedBaseline {
                    sha: Some(sha.clone()),
                    text: None,
                    existed: true,
                    is_binary: false,
                    source: "turn_start".to_string(),
                    mtime_ms: None,
                    byte_len: None,
                });
            }
            if let Some(text) = load_blob_text(store, sha)? {
                return Ok(ResolvedBaseline {
                    sha: Some(sha.clone()),
                    text: Some(text),
                    existed: true,
                    is_binary: false,
                    source: "turn_start".to_string(),
                    mtime_ms: None,
                    byte_len: None,
                });
            }
        } else {
            let prior_meta = store
                .latest_file_revision_at_or_before(&ws.id, rel_path, turn.started_at_ms)
                .ok()
                .flatten();
            return Ok(ResolvedBaseline {
                sha: None,
                text: None,
                existed: true,
                is_binary: true,
                source: "turn_start".to_string(),
                mtime_ms: prior_meta.as_ref().map(|r| r.mtime_ms),
                byte_len: prior_meta.as_ref().map(|r| r.byte_len),
            });
        }
    }

    // Step 2: Latest file_revisions with observed_at_ms <= turn.started_at_ms
    if let Some(rev) = store.latest_file_revision_at_or_before(&ws.id, rel_path, turn.started_at_ms)?
    {
        if let Some(res) = baseline_from_revision(store, &rev, eager_text, "prior_rev")? {
            return Ok(res);
        }
    }

    // Step 3: Targeted earliest hook_pre revision during this turn
    let end_cutoff = turn.ended_at_ms.unwrap_or(i64::MAX);
    if let Some(rev) = store.earliest_hook_pre_revision(
        &ws.id,
        rel_path,
        turn.started_at_ms,
        end_cutoff,
        Some(&turn.terminal_id),
        is_win,
    )? {
        if let Some(res) = baseline_from_revision(store, &rev, eager_text, "hook_pre")? {
            return Ok(res);
        }
    }

    // Step 4: Guarded/cached p4 print #<have_rev>
    if let Some(opened) = opened_meta {
        if let Some(res) =
            resolve_p4_have_baseline(store, runner, ws, rel_path, opened, now, eager_text)?
        {
            return Ok(res);
        }
    }

    // Step 5: Empty baseline ("new_file")
    Ok(ResolvedBaseline {
        sha: None,
        text: Some(String::new()),
        existed: false,
        is_binary: false,
        source: "new_file".to_string(),
        mtime_ms: None,
        byte_len: Some(0),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_baseline_for_turn_cached(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    rel_path: &str,
    target_key: &str,
    opened_meta: Option<&CachedOpenedFile>,
    inputs: &TurnWorkspaceInputs,
    now: i64,
) -> Result<ResolvedBaseline> {
    // Step 1: turn_file_baselines entry
    if let Some(b) = inputs.baseline_map.get(target_key) {
        if !b.existed {
            return Ok(ResolvedBaseline {
                sha: None,
                text: Some(String::new()),
                existed: false,
                is_binary: false,
                source: "new_file".to_string(),
                mtime_ms: None,
                byte_len: Some(0),
            });
        }
        let prior_meta = inputs.prior_rev_map.get(target_key);
        if let Some(ref sha) = b.baseline_sha {
            return Ok(ResolvedBaseline {
                sha: Some(sha.clone()),
                text: None,
                existed: true,
                is_binary: false,
                source: "turn_start".to_string(),
                mtime_ms: prior_meta.map(|r| r.mtime_ms),
                byte_len: prior_meta.map(|r| r.byte_len),
            });
        } else {
            return Ok(ResolvedBaseline {
                sha: None,
                text: None,
                existed: true,
                is_binary: true,
                source: "turn_start".to_string(),
                mtime_ms: prior_meta.map(|r| r.mtime_ms),
                byte_len: prior_meta.map(|r| r.byte_len),
            });
        }
    }

    // Step 2: Latest file_revisions with observed_at_ms <= turn.started_at_ms (preloaded map)
    if let Some(rev) = inputs.prior_rev_map.get(target_key) {
        if let Some(res) = baseline_from_revision(store, rev, false, "prior_rev")? {
            return Ok(res);
        }
    }

    // Step 3: Earliest source == "hook_pre" revision during this turn (preloaded map)
    if let Some(rev) = inputs.hook_pre(target_key) {
        if let Some(res) = baseline_from_revision(store, rev, false, "hook_pre")? {
            return Ok(res);
        }
    }

    // Step 4: Guarded/cached p4 print #<have_rev>
    if let Some(opened) = opened_meta {
        if let Some(res) =
            resolve_p4_have_baseline(store, runner, ws, rel_path, opened, now, false)?
        {
            return Ok(res);
        }
    }

    // Step 5: Empty baseline ("new_file")
    Ok(ResolvedBaseline {
        sha: None,
        text: Some(String::new()),
        existed: false,
        is_binary: false,
        source: "new_file".to_string(),
        mtime_ms: None,
        byte_len: Some(0),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_baseline_for_since_ms(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    since_ms: i64,
    rel_path: &str,
    target_key: &str,
    opened_meta: Option<&CachedOpenedFile>,
    prior_rev_map: Option<&HashMap<String, FileRevisionRecord>>,
    hook_pre_map: Option<&HashMap<String, &FileRevisionRecord>>,
    now: i64,
) -> Result<ResolvedBaseline> {
    if let Some(map) = prior_rev_map {
        if let Some(rev) = map.get(target_key) {
            if let Some(res) = baseline_from_revision(store, rev, false, "prior_rev")? {
                return Ok(res);
            }
        }
    } else if let Some(rev) = store.latest_file_revision_at_or_before(&ws.id, rel_path, since_ms)? {
        if let Some(res) = baseline_from_revision(store, &rev, false, "prior_rev")? {
            return Ok(res);
        }
    }

    if let Some(map) = hook_pre_map {
        if let Some(rev) = map.get(target_key) {
            if let Some(res) = baseline_from_revision(store, rev, false, "hook_pre")? {
                return Ok(res);
            }
        }
    } else {
        let is_win = is_windows_path(&ws.root_path);
        if let Some(rev) =
            store.earliest_hook_pre_revision(&ws.id, rel_path, since_ms, i64::MAX, None, is_win)?
        {
            if let Some(res) = baseline_from_revision(store, &rev, false, "hook_pre")? {
                return Ok(res);
            }
        }
    }

    if let Some(opened) = opened_meta {
        if let Some(res) =
            resolve_p4_have_baseline(store, runner, ws, rel_path, opened, now, false)?
        {
            return Ok(res);
        }
    }

    Ok(ResolvedBaseline {
        sha: None,
        text: Some(String::new()),
        existed: false,
        is_binary: false,
        source: "new_file".to_string(),
        mtime_ms: None,
        byte_len: Some(0),
    })
}

#[derive(Debug, Clone)]
struct AfterState {
    sha: Option<String>,
    text: Option<String>,
    existed: bool,
    is_binary: bool,
    mtime_ms: Option<i64>,
    byte_len: Option<i64>,
}

fn ensure_baseline_text<'a>(
    store: &Store,
    baseline: &'a ResolvedBaseline,
    buf: &'a mut Option<String>,
) -> Result<&'a str> {
    if let Some(ref text) = baseline.text {
        return Ok(text.as_str());
    }
    if !baseline.existed {
        return Ok("");
    }
    if let Some(ref sha) = baseline.sha {
        if let Some(text) = load_blob_text(store, sha)? {
            *buf = Some(text);
            return Ok(buf.as_deref().unwrap_or(""));
        }
    }
    Ok("")
}

fn ensure_after_text<'a>(
    store: &Store,
    after: &'a AfterState,
    buf: &'a mut Option<String>,
) -> Result<&'a str> {
    if let Some(ref text) = after.text {
        return Ok(text.as_str());
    }
    if !after.existed {
        return Ok("");
    }
    if let Some(ref sha) = after.sha {
        if let Some(text) = load_blob_text(store, sha)? {
            *buf = Some(text);
            return Ok(buf.as_deref().unwrap_or(""));
        }
    }
    Ok("")
}

fn read_live_after_state(
    disk_path: &Path,
    file_type: Option<&str>,
) -> Result<AfterState> {
    read_live_after_state_with_hint(disk_path, file_type, None, None)
}

/// Read live on-disk file state, optionally skipping disk read + SHA-256 when `known_rev`
/// already matches `(existed=true, !is_binary, mtime_ms, byte_len)` and the file's mtime is
/// safely older than `LIVE_MTIME_SAFE_AGE_MS` relative to wall-clock `real_now_ms`.
fn read_live_after_state_with_hint(
    disk_path: &Path,
    file_type: Option<&str>,
    known_rev: Option<&FileRevisionRecord>,
    real_now_ms: Option<i64>,
) -> Result<AfterState> {
    match fs::metadata(disk_path) {
        Ok(meta) if meta.is_file() => {
            let mtime = metadata_mtime_ms(&meta);
            let len = meta.len() as i64;
            if file_type.is_some_and(is_binary_filetype) || meta.len() > MAX_SNAPSHOT_BYTES {
                return Ok(AfterState {
                    sha: None,
                    text: None,
                    existed: true,
                    is_binary: true,
                    mtime_ms: mtime,
                    byte_len: Some(len),
                });
            }
            if let (Some(rev), Some(cur_mtime), Some(rnow)) = (known_rev, mtime, real_now_ms) {
                if rev.existed
                    && !rev.is_binary
                    && rev.blob_sha.is_some()
                    && rev.mtime_ms == cur_mtime
                    && rev.byte_len == len
                    && rnow.saturating_sub(cur_mtime) >= LIVE_MTIME_SAFE_AGE_MS
                {
                    return Ok(AfterState {
                        sha: rev.blob_sha.clone(),
                        text: None,
                        existed: true,
                        is_binary: false,
                        mtime_ms: Some(cur_mtime),
                        byte_len: Some(len),
                    });
                }
            }
            match fs::read(disk_path) {
                Ok(bytes) => {
                    let blen = bytes.len() as i64;
                    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES || bytes.contains(&0u8) {
                        return Ok(AfterState {
                            sha: None,
                            text: None,
                            existed: true,
                            is_binary: true,
                            mtime_ms: mtime,
                            byte_len: Some(blen),
                        });
                    }
                    match String::from_utf8(bytes) {
                        Ok(text) => {
                            use sha2::{Digest, Sha256};
                            let mut hasher = Sha256::new();
                            hasher.update(text.as_bytes());
                            let sha = format!("{:x}", hasher.finalize());
                            Ok(AfterState {
                                sha: Some(sha),
                                text: Some(text),
                                existed: true,
                                is_binary: false,
                                mtime_ms: mtime,
                                byte_len: Some(blen),
                            })
                        }
                        Err(_) => Ok(AfterState {
                            sha: None,
                            text: None,
                            existed: true,
                            is_binary: true,
                            mtime_ms: mtime,
                            byte_len: Some(blen),
                        }),
                    }
                }
                Err(_) => Ok(AfterState {
                    sha: None,
                    text: Some(String::new()),
                    existed: false,
                    is_binary: false,
                    mtime_ms: None,
                    byte_len: Some(0),
                }),
            }
        }
        _ => Ok(AfterState {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            mtime_ms: None,
            byte_len: Some(0),
        }),
    }
}

fn after_state_from_revision_lazy(
    rev_opt: Option<&FileRevisionRecord>,
    baseline: Option<&ResolvedBaseline>,
) -> AfterState {
    if let Some(rev) = rev_opt {
        if !rev.existed {
            return AfterState {
                sha: None,
                text: Some(String::new()),
                existed: false,
                is_binary: false,
                mtime_ms: Some(rev.mtime_ms),
                byte_len: Some(0),
            };
        }
        if rev.is_binary || rev.blob_sha.is_none() {
            return AfterState {
                sha: None,
                text: None,
                existed: true,
                is_binary: true,
                mtime_ms: Some(rev.mtime_ms),
                byte_len: Some(rev.byte_len),
            };
        }
        if let Some(ref sha) = rev.blob_sha {
            return AfterState {
                sha: Some(sha.clone()),
                text: None,
                existed: true,
                is_binary: false,
                mtime_ms: Some(rev.mtime_ms),
                byte_len: Some(rev.byte_len),
            };
        }
    }
    // Never fall back to live disk for historical turns: if no revision existed at or
    // before cutoff_ms, mirror the baseline so unchanged/future files are omitted.
    if let Some(base) = baseline {
        return AfterState {
            sha: base.sha.clone(),
            text: base.text.clone(),
            existed: base.existed,
            is_binary: base.is_binary,
            mtime_ms: base.mtime_ms,
            byte_len: base.byte_len,
        };
    }
    AfterState {
        sha: None,
        text: None,
        existed: false,
        is_binary: false,
        mtime_ms: None,
        byte_len: None,
    }
}

fn read_revision_after_state_lazy(
    store: &Store,
    ws: &WorkspaceRecord,
    rel_path: &str,
    cutoff_ms: i64,
    baseline: Option<&ResolvedBaseline>,
) -> Result<AfterState> {
    let rev = store.latest_file_revision_at_or_before(&ws.id, rel_path, cutoff_ms)?;
    Ok(after_state_from_revision_lazy(rev.as_ref(), baseline))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentTurnSummary {
    pub id: i64,
    pub logical_turn: i64,
    pub terminal_id: String,
    pub agent_name: String,
    pub workspace_id: Option<String>,
    pub status: String,
    pub end_state: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub is_live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    #[serde(default)]
    pub added_total: usize,
    #[serde(default)]
    pub deleted_total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cl_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialized_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_preview: Vec<String>,
}

impl RecentTurnSummary {
    fn from_record(r: &AgentTurnRecord, file_count: Option<usize>) -> Self {
        let is_live = r.status == "working" || r.status == "blocked";
        Self {
            id: r.id,
            logical_turn: r.logical_turn,
            terminal_id: r.terminal_id.clone(),
            agent_name: r.agent_name.clone(),
            workspace_id: r.workspace_id.clone(),
            status: r.status.clone(),
            end_state: r.end_state.clone(),
            started_at_ms: r.started_at_ms,
            ended_at_ms: r.ended_at_ms,
            is_live,
            file_count,
            added_total: r.added_total.max(0) as usize,
            deleted_total: r.deleted_total.max(0) as usize,
            cl_number: (!r.cl_number.is_empty()).then(|| r.cl_number.clone()),
            materialized_at_ms: r.materialized_at_ms,
            files_preview: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentTurnRange {
    pub from_turn: RecentTurnSummary,
    pub to_turn: RecentTurnSummary,
    pub turn_count: usize,
    pub is_to_latest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentClFacet {
    pub cl: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub description: String,
    pub kind: String,
    pub turn_count: usize,
    pub file_count: usize,
    pub is_unopened: bool,
    pub last_activity_ms: Option<i64>,
}

/// Optional pre-computed unified diff attached to `RecentFileChange` when `--include-diffs` is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineFileDiff {
    pub lines: Vec<String>,
    pub truncated: bool,
    pub note: Option<String>,
    pub diff_basis: String,
    pub basis_label: String,
}

#[derive(Debug, Clone)]
pub struct RecentReportOptions {
    pub include_diffs: bool,
    pub diff_limit: usize,
    pub cl_filter: Option<String>,
    pub from_turn_id: Option<i64>,
    pub to_turn_id: Option<i64>,
}

impl Default for RecentReportOptions {
    fn default() -> Self {
        Self {
            include_diffs: false,
            diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
            cl_filter: None,
            from_turn_id: None,
            to_turn_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentFileChange {
    pub workspace_id: String,
    pub workspace_name: String,
    pub p4client: String,
    pub depot_path: Option<String>,
    pub rel_path: String,
    pub local_path: String,
    pub action: String,
    pub cl: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<InlineFileDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentReport {
    pub generated_at: String,
    pub window: String,
    pub effective_window: String,
    pub fallback_note: Option<String>,
    pub terminal_id: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub turn: Option<RecentTurnSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_range: Option<RecentTurnRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking_marker: Option<TrackingMarkerSummary>,
    pub available_turns: Vec<RecentTurnSummary>,
    #[serde(default)]
    pub available_cls: Vec<RecentClFacet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cl_filter: Option<String>,
    pub files: Vec<RecentFileChange>,
}

fn file_basename(rel_path: &str) -> String {
    rel_path
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(rel_path)
        .to_string()
}

fn derive_files_preview_from_changes(files: &[RecentFileChange], max_items: usize) -> Vec<String> {
    if files.is_empty() || max_items == 0 {
        return Vec::new();
    }
    let mut idxs: Vec<usize> = (0..files.len()).collect();
    idxs.sort_by(|&a, &b| {
        let da = files[a].added.saturating_add(files[a].deleted);
        let db = files[b].added.saturating_add(files[b].deleted);
        db.cmp(&da)
            .then_with(|| files[b].modified_at_ms.cmp(&files[a].modified_at_ms))
            .then_with(|| files[a].rel_path.cmp(&files[b].rel_path))
    });
    let mut out = Vec::with_capacity(max_items);
    for idx in idxs {
        if out.len() >= max_items {
            break;
        }
        let base = file_basename(&files[idx].rel_path);
        if !out.iter().any(|existing| existing == &base) {
            out.push(base);
        }
    }
    out
}

fn infer_action(
    opened: Option<&CachedOpenedFile>,
    existed_before: bool,
    existed_after: bool,
) -> String {
    if let Some(o) = opened {
        return o.action.clone();
    }
    match (existed_before, existed_after) {
        (false, true) => "add".to_string(),
        (true, false) => "delete".to_string(),
        _ => "edit".to_string(),
    }
}

struct InlineDiffBudget<'a> {
    per_file_limit: usize,
    remaining_total_lines: usize,
    diff_basis: &'a str,
    basis_prefix: String,
}

#[allow(clippy::too_many_arguments)]
fn build_file_change(
    store: &Store,
    ws: &WorkspaceRecord,
    rel_path: &str,
    local_path: &str,
    depot_fallback: Option<&str>,
    opened: Option<&CachedOpenedFile>,
    baseline: &ResolvedBaseline,
    after: &AfterState,
    window_start_ms: Option<i64>,
    mut inline_budget: Option<&mut InlineDiffBudget<'_>>,
) -> Result<Option<RecentFileChange>> {
    if !baseline.existed && !after.existed {
        return Ok(None);
    }

    let is_binary = baseline.is_binary || after.is_binary;
    let mut inline_diff: Option<InlineFileDiff> = None;

    let (added, deleted) = if is_binary {
        if baseline.existed == after.existed {
            let same_meta = baseline.mtime_ms.is_some()
                && baseline.mtime_ms == after.mtime_ms
                && baseline.byte_len == after.byte_len;
            if same_meta {
                return Ok(None);
            }
            if baseline.mtime_ms.is_none() {
                if after.mtime_ms.is_none() && baseline.byte_len == after.byte_len {
                    return Ok(None);
                }
                if let (Some(start), Some(cur_m)) = (window_start_ms, after.mtime_ms) {
                    if cur_m < start {
                        return Ok(None);
                    }
                }
            }
        }
        if let Some(budget) = inline_budget.as_deref() {
            let ftype = opened
                .map(|o| o.file_type.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("binary");
            let basis_label = format!("{} ({})", budget.basis_prefix, baseline.source);
            inline_diff = Some(InlineFileDiff {
                lines: Vec::new(),
                truncated: false,
                note: Some(format!("Binary or >1 MiB file ({ftype}) · {basis_label}")),
                diff_basis: budget.diff_basis.to_string(),
                basis_label,
            });
        }
        (0, 0)
    } else {
        // Fast cryptographic unchanged short-circuit BEFORE reading blobs from SQLite!
        if baseline.existed == after.existed
            && baseline.sha.is_some()
            && baseline.sha == after.sha
        {
            return Ok(None);
        }

        let mut old_buf: Option<String> = None;
        let mut new_buf: Option<String> = None;
        let old_text = ensure_baseline_text(store, baseline, &mut old_buf)?;
        let new_text = ensure_after_text(store, after, &mut new_buf)?;

        if let Some(budget) = inline_budget.as_deref_mut().filter(|b| b.remaining_total_lines > 0) {
            let unified = diff::compute_unified_diff(old_text, new_text, 3);
            if baseline.existed == after.existed
                && unified.added == 0
                && unified.deleted == 0
                && unified.lines.is_empty()
            {
                return Ok(None);
            }
            let total = unified.lines.len();
            let limit = budget.per_file_limit;
            let truncated = limit > 0 && total > limit;
            let emit_count = if truncated { limit } else { total };
            if emit_count <= budget.remaining_total_lines {
                budget.remaining_total_lines -= emit_count;
                let final_lines: Vec<String> = unified
                    .lines
                    .into_iter()
                    .take(emit_count)
                    .map(|l| sanitize_diff_line(&l))
                    .collect();
                let basis_label = format!("{} ({})", budget.basis_prefix, baseline.source);
                let note = if truncated {
                    Some(format!("Showing first {limit} of {total} diff lines"))
                } else if final_lines.is_empty() {
                    Some(format!("No content changes ({basis_label})"))
                } else {
                    None
                };
                inline_diff = Some(InlineFileDiff {
                    lines: final_lines,
                    truncated,
                    note,
                    diff_basis: budget.diff_basis.to_string(),
                    basis_label,
                });
            }
            (unified.added, unified.deleted)
        } else {
            let (a, d) = diff::compute_diff_stats(old_text, new_text);
            if baseline.existed == after.existed && a == 0 && d == 0 {
                return Ok(None);
            }
            (a, d)
        }
    };

    let depot_path = opened
        .map(|o| o.depot_path.clone())
        .or_else(|| depot_fallback.map(str::to_string));
    let cl = opened.map(|o| o.cl_number.clone()).unwrap_or_default();
    let file_type = opened
        .map(|o| o.file_type.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if is_binary {
                "binary".to_string()
            } else {
                "text".to_string()
            }
        });
    let action = infer_action(opened, baseline.existed, after.existed);

    Ok(Some(RecentFileChange {
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        p4client: ws.p4client.clone(),
        depot_path,
        rel_path: rel_path.to_string(),
        local_path: local_path.to_string(),
        action,
        cl,
        file_type,
        is_opened: opened.is_some(),
        is_binary,
        existed_before: baseline.existed,
        existed_after: after.existed,
        added,
        deleted,
        modified_at_ms: after.mtime_ms,
        baseline_sha: baseline.sha.clone(),
        current_sha: after.sha.clone(),
        baseline_source: baseline.source.clone(),
        diff: inline_diff,
    }))
}

fn rolling_window_since_ms(window: &str, now: i64, retention_hours: u64) -> Option<i64> {
    match window {
        "5m" => Some(now.saturating_sub(5 * 60 * 1000)),
        "15m" => Some(now.saturating_sub(15 * 60 * 1000)),
        "1h" => Some(now.saturating_sub(60 * 60 * 1000)),
        "all" => {
            let ret_ms = retention_hours.min((i64::MAX / 3_600_000) as u64) as i64 * 3_600_000;
            Some(now.saturating_sub(ret_ms))
        }
        _ => None,
    }
}

/// Build a structured recent-changes report for either an agent turn (`last-turn`, `live`,
/// or explicit `turn_id`) or a rolling time window (`5m`, `15m`, `1h`, `all`).
pub fn build_recent_report(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    window: &str,
    explicit_turn_id: Option<i64>,
    retention_hours: u64,
) -> Result<RecentReport> {
    build_recent_report_with_options(
        store,
        runner,
        ws_filter,
        terminal_filter,
        window,
        explicit_turn_id,
        retention_hours,
        RecentReportOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_recent_report_with_options(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    window: &str,
    explicit_turn_id: Option<i64>,
    retention_hours: u64,
    options: RecentReportOptions,
) -> Result<RecentReport> {
    build_recent_report_at_with_options(
        store,
        runner,
        ws_filter,
        terminal_filter,
        window,
        explicit_turn_id,
        retention_hours,
        now_ms(),
        options,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_recent_report_at(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    window: &str,
    explicit_turn_id: Option<i64>,
    retention_hours: u64,
    now: i64,
) -> Result<RecentReport> {
    build_recent_report_at_with_options(
        store,
        runner,
        ws_filter,
        terminal_filter,
        window,
        explicit_turn_id,
        retention_hours,
        now,
        RecentReportOptions::default(),
    )
}

fn determine_primary_cl(files: &[RecentFileChange], fallback_active_cl: Option<i64>) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for f in files {
        let cl = f.cl.trim();
        if !cl.is_empty() && cl != "default" {
            *counts.entry(cl).or_insert(0) += 1;
        }
    }
    if let Some((best_cl, _)) = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
    {
        return best_cl.to_string();
    }
    if let Some(cl) = fallback_active_cl {
        return cl.to_string();
    }
    if files.iter().any(|f| f.cl == "default") {
        return "default".to_string();
    }
    String::new()
}

fn persist_materialized_turn(
    store: &Store,
    turn_id: i64,
    files: &[RecentFileChange],
    ws_active_cl: Option<i64>,
    now_ms: i64,
) -> Result<String> {
    let primary_cl = determine_primary_cl(files, ws_active_cl);
    let mut added_total: i64 = 0;
    let mut deleted_total: i64 = 0;
    let mut records: Vec<TurnFileChangeRecord> = Vec::with_capacity(files.len());
    for f in files {
        added_total += f.added as i64;
        deleted_total += f.deleted as i64;
        let (diff_lines_json, diff_truncated, diff_note) = match &f.diff {
            Some(d) => (
                serde_json::to_string(&d.lines).ok(),
                d.truncated,
                d.note.clone(),
            ),
            None => (None, false, None),
        };
        records.push(TurnFileChangeRecord {
            turn_id,
            workspace_id: f.workspace_id.clone(),
            cl_number: f.cl.clone(),
            rel_path: f.rel_path.clone(),
            depot_path: f.depot_path.clone(),
            local_path: f.local_path.clone(),
            action: f.action.clone(),
            file_type: f.file_type.clone(),
            is_opened: f.is_opened,
            is_binary: f.is_binary,
            existed_before: f.existed_before,
            existed_after: f.existed_after,
            added: f.added,
            deleted: f.deleted,
            modified_at_ms: f.modified_at_ms,
            baseline_sha: f.baseline_sha.clone(),
            current_sha: f.current_sha.clone(),
            baseline_source: f.baseline_source.clone(),
            diff_lines_json,
            diff_truncated,
            diff_note,
        });
    }
    store.save_materialized_turn_changes(
        turn_id,
        &primary_cl,
        added_total,
        deleted_total,
        now_ms,
        &records,
    )?;
    Ok(primary_cl)
}

struct TurnWorkspaceInputs {
    baseline_map: HashMap<String, TurnFileBaselineRecord>,
    opened_map: HashMap<String, (String, CachedOpenedFile)>,
    prior_rev_map: HashMap<String, FileRevisionRecord>,
    turn_revs: Vec<FileRevisionRecord>,
    this_term_hook_keys: HashSet<String>,
    other_term_hook_keys: HashSet<String>,
    hook_pre_indices: HashMap<String, usize>,
    latest_in_turn_indices: HashMap<String, usize>,
    cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)>,
}

impl TurnWorkspaceInputs {
    fn hook_pre(&self, key: &str) -> Option<&FileRevisionRecord> {
        self.hook_pre_indices.get(key).map(|&i| &self.turn_revs[i])
    }

    fn latest_in_turn(&self, key: &str) -> Option<&FileRevisionRecord> {
        self.latest_in_turn_indices
            .get(key)
            .map(|&i| &self.turn_revs[i])
    }

    fn is_excluded_by_other_terminal(&self, key: &str) -> bool {
        self.other_term_hook_keys.contains(key)
            && !self.this_term_hook_keys.contains(key)
            && (!self.this_term_hook_keys.is_empty() || !self.opened_map.contains_key(key))
    }
}

fn load_turn_workspace_inputs(
    store: &Store,
    ws: &WorkspaceRecord,
    turn: &AgentTurnRecord,
    raw_baselines: &[TurnFileBaselineRecord],
    cutoff_ms: i64,
    include_opened_candidates: bool,
) -> Result<TurnWorkspaceInputs> {
    let norm_root = NormalizedRoot::new(ws);
    let baseline_map: HashMap<String, TurnFileBaselineRecord> = raw_baselines
        .iter()
        .map(|b| (norm_root.key(&b.rel_path), b.clone()))
        .collect();

    let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
    let mut opened_map: HashMap<String, (String, CachedOpenedFile)> =
        HashMap::with_capacity(opened_list.len());
    for o in opened_list {
        if let Some(rel) = norm_root.normalized_rel_for_opened(ws, &o) {
            opened_map.insert(norm_root.key(&rel), (rel, o));
        }
    }

    // Batch-load all prior revisions at or before turn.started_at_ms (1 query)
    let prior_revs = store.latest_file_revisions_at_or_before_all(&ws.id, turn.started_at_ms)?;
    let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
        HashMap::with_capacity(prior_revs.len());
    for r in prior_revs {
        prior_rev_map.insert(norm_root.key(&r.rel_path), r);
    }

    // Bounded range query for revisions during [turn.started_at_ms, cutoff_ms]
    let turn_revs = store.list_file_revisions_in_range(&ws.id, turn.started_at_ms, cutoff_ms)?;

    // Track hook-attributed edits, earliest hook_pre, and latest revision in turn
    let mut this_term_hook_keys: HashSet<String> = HashSet::new();
    let mut other_term_hook_keys: HashSet<String> = HashSet::new();
    let mut hook_pre_indices: HashMap<String, usize> = HashMap::new();
    let mut latest_in_turn_indices: HashMap<String, usize> = HashMap::new();
    for (idx, r) in turn_revs.iter().enumerate() {
        let k = norm_root.key(&r.rel_path);
        if r.source.starts_with("hook_") {
            match r.terminal_id.as_deref() {
                Some(tid) if tid == turn.terminal_id => {
                    this_term_hook_keys.insert(k.clone());
                }
                Some(_) => {
                    other_term_hook_keys.insert(k.clone());
                }
                None => {}
            }
        }
        if r.source == "hook_pre" {
            match hook_pre_indices.entry(k.clone()) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(idx);
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    if turn_revs[*o.get()].terminal_id.as_deref() != Some(turn.terminal_id.as_str())
                        && r.terminal_id.as_deref() == Some(turn.terminal_id.as_str())
                    {
                        o.insert(idx);
                    }
                }
            }
        }
        latest_in_turn_indices.insert(k, idx);
    }

    // Candidate union: baselines + turn_revs (+ opened only when include_opened_candidates is true)
    let mut cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)> =
        BTreeMap::new();
    for (k, b) in &baseline_map {
        cand_paths.insert(
            k.clone(),
            (
                b.rel_path.clone(),
                b.depot_path.clone(),
                Some(b.local_path.clone()),
            ),
        );
    }
    for r in &turn_revs {
        let k = norm_root.key(&r.rel_path);
        cand_paths
            .entry(k)
            .and_modify(|e| {
                if e.1.is_none() && r.depot_path.is_some() {
                    e.1 = r.depot_path.clone();
                }
            })
            .or_insert_with(|| {
                (
                    r.rel_path.clone(),
                    r.depot_path.clone(),
                    Some(r.local_path.clone()),
                )
            });
    }
    for (k, (rel, o)) in &opened_map {
        if include_opened_candidates {
            cand_paths
                .entry(k.clone())
                .and_modify(|e| {
                    if e.1.is_none() {
                        e.1 = Some(o.depot_path.clone());
                    }
                    if e.2.is_none() {
                        e.2 = o.local_path.clone();
                    }
                })
                .or_insert_with(|| {
                    (rel.clone(), Some(o.depot_path.clone()), o.local_path.clone())
                });
        } else {
            cand_paths.entry(k.clone()).and_modify(|e| {
                if e.1.is_none() {
                    e.1 = Some(o.depot_path.clone());
                }
                if e.2.is_none() {
                    e.2 = o.local_path.clone();
                }
            });
        }
    }

    Ok(TurnWorkspaceInputs {
        baseline_map,
        opened_map,
        prior_rev_map,
        turn_revs,
        this_term_hook_keys,
        other_term_hook_keys,
        hook_pre_indices,
        latest_in_turn_indices,
        cand_paths,
    })
}

/// Materialize a completed turn's changed files, CL attribution, and cached unified diffs
/// at turn end using only local SQLite state (zero Perforce RPCs).
fn materialize_completed_turn_on_end(
    store: &Store,
    ws: &WorkspaceRecord,
    turn: &AgentTurnRecord,
    now_ms: i64,
) -> Result<()> {
    let cutoff = turn.ended_at_ms.unwrap_or(now_ms);
    let raw_baselines = store.list_turn_baselines(turn.id)?;
    let inputs = load_turn_workspace_inputs(store, ws, turn, &raw_baselines, cutoff, false)?;

    let mut inline_budget = InlineDiffBudget {
        per_file_limit: DEFAULT_INLINE_DIFF_LIMIT,
        remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
        diff_basis: "turn",
        basis_prefix: format!("Turn #{}", turn.logical_turn),
    };
    let offline_runner = crate::p4::MockP4Runner::default();
    let mut files: Vec<RecentFileChange> = Vec::new();

    for (k, (rel_path, depot_fallback, local_hint)) in &inputs.cand_paths {
        if inputs.is_excluded_by_other_terminal(k) {
            continue;
        }
        let opened = inputs.opened_map.get(k).map(|(_, o)| o);
        // Never trigger network p4 print during turn_end materialization; if an opened file
        // has no local baseline/prior_rev/hook_pre/depot_rev_blob, stamp agent_turns.cl_number
        // from opened files / session active CL and skip full materialization so subsequent read
        // can lazily resolve p4_have and materialize cleanly.
        if !inputs.baseline_map.contains_key(k)
            && !inputs.prior_rev_map.contains_key(k)
            && !inputs.hook_pre_indices.contains_key(k)
        {
            if let Some(o) = opened {
                if let Some(rev) = o.have_rev {
                    if rev > 0
                        && !is_no_have_action(&o.action)
                        && store.get_depot_rev_blob(&o.depot_path, rev)?.is_none()
                    {
                        let mut cl_counts: HashMap<&str, usize> = HashMap::new();
                        let mut saw_default = false;
                        for ck in inputs.cand_paths.keys() {
                            if inputs.is_excluded_by_other_terminal(ck) {
                                continue;
                            }
                            if let Some((_, co)) = inputs.opened_map.get(ck) {
                                let c = co.cl_number.trim();
                                if c.eq_ignore_ascii_case("default") {
                                    saw_default = true;
                                } else if !c.is_empty() {
                                    *cl_counts.entry(c).or_insert(0) += 1;
                                }
                            }
                        }
                        let best_cl = cl_counts
                            .into_iter()
                            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
                            .map(|(c, _)| c.to_string())
                            .or_else(|| {
                                store
                                    .list_sessions()
                                    .ok()?
                                    .into_iter()
                                    .find(|s| s.workspace_id == ws.id && s.active_cl.is_some())
                                    .and_then(|s| s.active_cl)
                                    .map(|c| c.to_string())
                            })
                            .or_else(|| saw_default.then(|| "default".to_string()));
                        if let Some(cl) = best_cl {
                            let _ = store.set_turn_cl_if_empty(turn.id, &cl);
                        }
                        return Ok(());
                    }
                }
            }
        }

        let baseline = resolve_baseline_for_turn_cached(
            store,
            &offline_runner,
            ws,
            rel_path,
            k,
            opened,
            &inputs,
            now_ms,
        )?;
        let after_rev = inputs
            .latest_in_turn(k)
            .or_else(|| inputs.prior_rev_map.get(k));
        let after = after_state_from_revision_lazy(after_rev, Some(&baseline));
        let disk_path = resolve_local_disk_path(
            ws,
            rel_path,
            opened
                .and_then(|o| o.local_path.as_deref())
                .or(local_hint.as_deref()),
        );
        if let Some(change) = build_file_change(
            store,
            ws,
            rel_path,
            &disk_path.to_string_lossy(),
            depot_fallback.as_deref(),
            opened,
            &baseline,
            &after,
            Some(turn.started_at_ms),
            Some(&mut inline_budget),
        )? {
            files.push(change);
        }
    }

    let sessions = store.list_sessions()?;
    let ws_active_cl = sessions
        .iter()
        .find(|s| s.workspace_id == ws.id && s.state == "active" && s.active_cl.is_some())
        .or_else(|| sessions.iter().find(|s| s.workspace_id == ws.id && s.active_cl.is_some()))
        .and_then(|s| s.active_cl);
    persist_materialized_turn(store, turn.id, &files, ws_active_cl, now_ms)?;
    Ok(())
}

fn recompute_inline_diff_from_blobs(
    store: &Store,
    rec: &TurnFileChangeRecord,
    basis_label: String,
    diff_limit: usize,
    remaining_total_lines: &mut usize,
) -> Result<Option<InlineFileDiff>> {
    if *remaining_total_lines == 0 {
        return Ok(None);
    }
    let old_text = if !rec.existed_before {
        Some(String::new())
    } else if let Some(ref sha) = rec.baseline_sha {
        load_blob_text(store, sha)?
    } else {
        None
    };
    let new_text = if !rec.existed_after {
        Some(String::new())
    } else if let Some(ref sha) = rec.current_sha {
        load_blob_text(store, sha)?
    } else {
        None
    };
    let (Some(old_s), Some(new_s)) = (old_text, new_text) else {
        return Ok(None);
    };
    let unified = diff::compute_unified_diff(&old_s, &new_s, 3);
    let total = unified.lines.len();
    let truncated = diff_limit > 0 && total > diff_limit;
    let emit_count = if truncated { diff_limit } else { total };
    if emit_count > *remaining_total_lines {
        return Ok(None);
    }
    *remaining_total_lines -= emit_count;
    let final_lines: Vec<String> = unified
        .lines
        .into_iter()
        .take(emit_count)
        .map(|l| sanitize_diff_line(&l))
        .collect();
    let note = if truncated {
        Some(format!("Showing first {diff_limit} of {total} diff lines"))
    } else if final_lines.is_empty() {
        Some(format!("No content changes ({basis_label})"))
    } else {
        None
    };
    Ok(Some(InlineFileDiff {
        lines: final_lines,
        truncated,
        note,
        diff_basis: "turn".to_string(),
        basis_label,
    }))
}

fn load_materialized_turn_files(
    store: &Store,
    turn: &AgentTurnRecord,
    ws_id_filter: Option<&str>,
    cl_filter: Option<&str>,
    ws_by_id: &HashMap<String, WorkspaceRecord>,
    options: &RecentReportOptions,
) -> Result<Vec<RecentFileChange>> {
    let rows = store.list_turn_file_changes(turn.id, ws_id_filter, cl_filter)?;
    let mut out = Vec::with_capacity(rows.len());
    let mut remaining_total_lines = MAX_TOTAL_INLINE_DIFF_LINES;
    for rec in rows {
        let ws_meta = ws_by_id.get(&rec.workspace_id);
        let ws_name = ws_meta
            .map(|w| w.name.clone())
            .unwrap_or_else(|| rec.workspace_id.clone());
        let p4client = ws_meta.map(|w| w.p4client.clone()).unwrap_or_default();
        let diff = if options.include_diffs {
            let basis_label = format!("Turn #{} ({})", turn.logical_turn, rec.baseline_source);
            if rec.is_binary {
                Some(InlineFileDiff {
                    lines: Vec::new(),
                    truncated: false,
                    note: rec.diff_note.clone().or_else(|| {
                        Some(format!(
                            "Binary or >1 MiB file ({}) · {basis_label}",
                            if rec.file_type.is_empty() {
                                "binary"
                            } else {
                                &rec.file_type
                            }
                        ))
                    }),
                    diff_basis: "turn".to_string(),
                    basis_label,
                })
            } else if let Some(ref json_lines) = rec.diff_lines_json {
                let parsed = serde_json::from_str::<Vec<String>>(json_lines).ok();
                match parsed {
                    Some(mut lines) => {
                        let covers_limit = !rec.diff_truncated
                            || (options.diff_limit > 0 && lines.len() >= options.diff_limit);
                        if !covers_limit {
                            recompute_inline_diff_from_blobs(
                                store,
                                &rec,
                                basis_label,
                                options.diff_limit,
                                &mut remaining_total_lines,
                            )?
                        } else {
                            let mut truncated = rec.diff_truncated;
                            let mut note = rec.diff_note.clone();
                            if options.diff_limit > 0 && lines.len() > options.diff_limit {
                                let orig = lines.len();
                                lines.truncate(options.diff_limit);
                                truncated = true;
                                note = Some(format!(
                                    "Showing first {} of {orig} diff lines",
                                    options.diff_limit
                                ));
                            }
                            remaining_total_lines =
                                remaining_total_lines.saturating_sub(lines.len());
                            Some(InlineFileDiff {
                                lines,
                                truncated,
                                note,
                                diff_basis: "turn".to_string(),
                                basis_label,
                            })
                        }
                    }
                    None => recompute_inline_diff_from_blobs(
                        store,
                        &rec,
                        basis_label,
                        options.diff_limit,
                        &mut remaining_total_lines,
                    )?,
                }
            } else {
                // diff_lines_json was cleared (e.g. by Stage A2 storage budget); recompute from content_blobs
                recompute_inline_diff_from_blobs(
                    store,
                    &rec,
                    basis_label,
                    options.diff_limit,
                    &mut remaining_total_lines,
                )?
            }
        } else {
            None
        };

        out.push(RecentFileChange {
            workspace_id: rec.workspace_id,
            workspace_name: ws_name,
            p4client,
            depot_path: rec.depot_path,
            rel_path: rec.rel_path,
            local_path: rec.local_path,
            action: rec.action,
            cl: rec.cl_number,
            file_type: rec.file_type,
            is_opened: rec.is_opened,
            is_binary: rec.is_binary,
            existed_before: rec.existed_before,
            existed_after: rec.existed_after,
            added: rec.added,
            deleted: rec.deleted,
            modified_at_ms: rec.modified_at_ms,
            baseline_sha: rec.baseline_sha,
            current_sha: rec.current_sha,
            baseline_source: rec.baseline_source,
            diff,
        });
    }
    Ok(out)
}

/// Lightweight O(1)-per-file freshness check for a completed, materialized latest turn
/// (scoped to `cl_filter` when active so unrelated CL edits do not invalidate the cache):
/// 1. No `file_revisions` matching `cl_filter` exist in target workspace(s) with `observed_at_ms > mat_ms`.
/// 2. Every materialized file matching `cl_filter` still matches disk `(existed, mtime_ms)`.
/// 3. No currently opened file matching `cl_filter` in `opened_files_cache` has a post-turn disk edit
///    (skipped completely when `cl_filter == Some("unopened")`).
fn is_materialized_latest_turn_fresh(
    store: &Store,
    turn_id: i64,
    mat_ms: i64,
    target_workspaces: &[WorkspaceRecord],
    ws_id_filter: Option<&str>,
    cl_filter: Option<&str>,
) -> Result<bool> {
    let ws_by_id: HashMap<&str, &WorkspaceRecord> = target_workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();

    // Lazily cached per-workspace normalized root + opened files so we never query
    // opened_files_cache twice when both Step (1) and Step (3) inspect a workspace,
    // and only build `opened_by_key` when Step (1) actually has post-mat_ms revisions.
    struct WsOpenedCache {
        norm_root: NormalizedRoot,
        opened_list: Vec<CachedOpenedFile>,
        opened_by_key: Option<HashMap<String, usize>>,
    }
    fn get_or_load_opened<'a>(
        store: &Store,
        cache: &'a mut HashMap<String, WsOpenedCache>,
        ws: &WorkspaceRecord,
        need_key_map: bool,
    ) -> Result<&'a WsOpenedCache> {
        if !cache.contains_key(&ws.id) {
            let norm_root = NormalizedRoot::new(ws);
            let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
            cache.insert(
                ws.id.clone(),
                WsOpenedCache {
                    norm_root,
                    opened_list,
                    opened_by_key: None,
                },
            );
        }
        let entry = cache.get_mut(&ws.id).unwrap();
        if need_key_map && entry.opened_by_key.is_none() {
            let mut map = HashMap::with_capacity(entry.opened_list.len());
            for (idx, o) in entry.opened_list.iter().enumerate() {
                if let Some(rel) = entry.norm_root.normalized_rel_for_opened(ws, o) {
                    map.insert(entry.norm_root.key(&rel), idx);
                }
            }
            entry.opened_by_key = Some(map);
        }
        Ok(entry)
    }
    let mut ws_opened_cache: HashMap<String, WsOpenedCache> = HashMap::new();

    // (1) Verify no relevant file_revisions were recorded after mat_ms
    for ws in target_workspaces {
        if !store.has_file_revisions_after(&ws.id, mat_ms)? {
            continue;
        }
        let Some(want_cl) = cl_filter else {
            return Ok(false);
        };
        let rev_paths = store.list_file_revision_paths_after(&ws.id, mat_ms)?;
        if rev_paths.is_empty() {
            continue;
        }
        let cached = get_or_load_opened(store, &mut ws_opened_cache, ws, true)?;
        let key_map = cached.opened_by_key.as_ref().unwrap();
        for rel_path in rev_paths {
            let k = cached.norm_root.key(&rel_path);
            let opened = key_map
                .get(&k)
                .map(|&idx| &cached.opened_list[idx]);
            if candidate_matches_cl_filter(opened, Some(want_cl)) {
                return Ok(false);
            }
        }
    }

    // (2) Verify every materialized file (scoped to cl_filter) still matches disk state at mat_ms
    let mat_entries = store.list_turn_file_change_freshness(turn_id, ws_id_filter, cl_filter)?;
    let mut checked_keys: HashSet<(String, String)> = HashSet::with_capacity(mat_entries.len());
    for (ws_id, rel_path, local_path, existed_after, modified_at_ms) in mat_entries {
        let Some(ws) = ws_by_id.get(ws_id.as_str()) else {
            continue;
        };
        let disk_path = resolve_local_disk_path(
            ws,
            &rel_path,
            (!local_path.is_empty()).then_some(local_path.as_str()),
        );
        match fs::metadata(&disk_path) {
            Ok(meta) if meta.is_file() => {
                if !existed_after {
                    return Ok(false);
                }
                let Some(disk_mtime) = metadata_mtime_ms(&meta) else {
                    return Ok(false);
                };
                if let Some(expected_mtime) = modified_at_ms {
                    if disk_mtime != expected_mtime {
                        return Ok(false);
                    }
                } else if disk_mtime > mat_ms {
                    return Ok(false);
                }
            }
            _ => {
                if existed_after {
                    return Ok(false);
                }
            }
        }
        checked_keys.insert((ws_id, rel_key(ws, &rel_path)));
    }

    // (3) Verify no currently opened file matching cl_filter was edited on disk after mat_ms.
    // For --cl unopened, skip opened_files_cache disk-statting completely!
    if cl_filter.is_some_and(|c| c.eq_ignore_ascii_case("unopened")) {
        return Ok(true);
    }

    for ws in target_workspaces {
        let cached = get_or_load_opened(store, &mut ws_opened_cache, ws, false)?;
        let mut prior_revs_cache: Option<HashMap<String, FileRevisionRecord>> = None;
        for o in &cached.opened_list {
            if !candidate_matches_cl_filter(Some(o), cl_filter) {
                continue;
            }
            let Some(rel) = cached.norm_root.normalized_rel_for_opened(ws, o) else {
                continue;
            };
            let k = cached.norm_root.key(&rel);
            if checked_keys.contains(&(ws.id.clone(), k.clone())) {
                continue;
            }
            let disk_path = resolve_local_disk_path(ws, &rel, o.local_path.as_deref());
            if let Some(disk_mtime) = file_mtime_ms(&disk_path) {
                if disk_mtime > mat_ms {
                    // Check if mat_ms is a synthetic clock older than real OS mtime while the exact
                    // disk_mtime was already snapshotted at or before mat_ms.
                    let prior_map = match prior_revs_cache {
                        Some(ref m) => m,
                        None => {
                            let revs = store.latest_file_revisions_at_or_before_all(&ws.id, mat_ms)?;
                            let map: HashMap<String, FileRevisionRecord> = revs
                                .into_iter()
                                .map(|r| (cached.norm_root.key(&r.rel_path), r))
                                .collect();
                            prior_revs_cache = Some(map);
                            prior_revs_cache.as_ref().unwrap()
                        }
                    };
                    let already_observed = prior_map
                        .get(&k)
                        .is_some_and(|r| r.existed && r.mtime_ms == disk_mtime);
                    if !already_observed {
                        return Ok(false);
                    }
                }
            }
        }
    }

    Ok(true)
}

/// Populate sibling CL facets (`available_cls`) across `turn_file_changes`, `agent_turns`,
/// `opened_files_cache`, `changelists`, and recent unopened files — always ignoring `cl_filter`
/// so the UI can switch between CLs without losing sibling pills.
fn collect_available_cl_facets(
    store: &Store,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    report_files: &[RecentFileChange],
    now: i64,
) -> Result<Vec<RecentClFacet>> {
    let target_workspaces: Vec<WorkspaceRecord> = match ws_filter {
        Some(ws) => vec![ws.clone()],
        None => store.list_workspaces()?,
    };
    let ws_by_id: HashMap<&str, &WorkspaceRecord> = target_workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();
    let ws_id_filter = ws_filter.map(|w| w.id.as_str());

    let changelists = store.list_changelists(ws_id_filter)?;
    let cl_meta_map: HashMap<(String, String), &crate::store::ChangelistRecord> = changelists
        .iter()
        .map(|c| ((c.workspace_id.clone(), c.cl_number.to_string()), c))
        .collect();

    let mut facets: HashMap<(String, String), RecentClFacet> = HashMap::new();

    fn ensure_facet<'a>(
        facets: &'a mut HashMap<(String, String), RecentClFacet>,
        cl_meta_map: &HashMap<(String, String), &crate::store::ChangelistRecord>,
        ws: &WorkspaceRecord,
        raw_cl: &str,
    ) -> &'a mut RecentClFacet {
        let norm_cl = if raw_cl.trim().is_empty() || raw_cl.eq_ignore_ascii_case("unopened") {
            "unopened".to_string()
        } else if raw_cl.eq_ignore_ascii_case("default") {
            "default".to_string()
        } else {
            raw_cl.trim().to_string()
        };
        let key = (ws.id.clone(), norm_cl.clone());
        facets.entry(key).or_insert_with(|| {
            let is_unopened = norm_cl == "unopened";
            let (description, kind) = if is_unopened {
                ("Unopened local files".to_string(), "local".to_string())
            } else if let Some(cl_rec) = cl_meta_map.get(&(ws.id.clone(), norm_cl.clone())) {
                (
                    cl_rec.description.clone(),
                    effective_cl_kind(
                        &cl_rec.kind,
                        &cl_rec.description,
                        cl_rec.task_key.as_deref(),
                        &ws.role,
                    )
                    .to_string(),
                )
            } else if norm_cl == "default" {
                (
                    "Default changelist".to_string(),
                    effective_cl_kind("", "", None, &ws.role).to_string(),
                )
            } else {
                (
                    String::new(),
                    effective_cl_kind("", "", None, &ws.role).to_string(),
                )
            };
            RecentClFacet {
                cl: norm_cl,
                workspace_id: ws.id.clone(),
                workspace_name: ws.name.clone(),
                description,
                kind,
                turn_count: 0,
                file_count: 0,
                is_unopened,
                last_activity_ms: None,
            }
        })
    }

    // 1. Aggregated turns + turn_file_changes (scoped by ws_filter & terminal_filter, ignoring cl_filter)
    for agg in store.list_turn_cl_facet_aggregates(ws_id_filter, terminal_filter)? {
        let Some(ws) = ws_by_id.get(agg.workspace_id.as_str()) else {
            continue;
        };
        let entry = ensure_facet(&mut facets, &cl_meta_map, ws, &agg.cl);
        entry.turn_count = entry.turn_count.max(agg.turn_count);
        entry.file_count = entry.file_count.max(agg.file_count);
        if let Some(ts) = agg.last_activity_ms {
            entry.last_activity_ms = Some(entry.last_activity_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }

    // 2. Currently opened files (grouped index-only SQL counts) + recent unopened revisions
    let since_unopened = now.saturating_sub(RECENT_CANDIDATE_LOOKBACK_MS);
    for ws in &target_workspaces {
        let mut opened_counts_by_cl: HashMap<String, usize> = HashMap::new();
        let mut has_any_opened = false;
        for (raw_cl, cnt) in store.count_opened_files_by_cl(&ws.p4client)? {
            if cnt == 0 {
                continue;
            }
            has_any_opened = true;
            let trimmed = raw_cl.trim();
            let cl_key = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
                "default".to_string()
            } else {
                trimmed.to_string()
            };
            *opened_counts_by_cl.entry(cl_key).or_insert(0) += cnt;
        }
        for (cl_key, cnt) in opened_counts_by_cl {
            let entry = ensure_facet(&mut facets, &cl_meta_map, ws, &cl_key);
            entry.file_count = entry.file_count.max(cnt);
        }

        // Skip unopened revision scan + full opened-file load for idle workspaces with no recent revisions
        if !store.has_file_revisions_after(&ws.id, since_unopened.saturating_sub(1))? {
            continue;
        }

        // Detect recent unopened files from file_revisions (depot_path IS NULL & not currently opened)
        let unopened_revs =
            store.list_recent_unopened_revision_stats(&ws.id, since_unopened, terminal_filter)?;
        if unopened_revs.is_empty() {
            continue;
        }
        let (unopened_count, max_unopened_ts) = if !has_any_opened {
            let max_ts = unopened_revs.iter().map(|(_, ts)| *ts).max();
            (unopened_revs.len(), max_ts)
        } else {
            let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
            let norm_root = NormalizedRoot::new(ws);
            let mut opened_keys: HashSet<String> = HashSet::with_capacity(opened_list.len());
            for o in &opened_list {
                if let Some(rel) = norm_root.normalized_rel_for_opened(ws, o) {
                    opened_keys.insert(norm_root.key(&rel));
                }
            }
            let mut count = 0usize;
            let mut max_ts: Option<i64> = None;
            for (rel_path, obs_ts) in unopened_revs {
                let k = norm_root.key(&rel_path);
                if !opened_keys.contains(&k) {
                    count += 1;
                    max_ts = Some(max_ts.map_or(obs_ts, |prev| prev.max(obs_ts)));
                }
            }
            (count, max_ts)
        };
        if unopened_count > 0 {
            let entry = ensure_facet(&mut facets, &cl_meta_map, ws, "unopened");
            entry.file_count = entry.file_count.max(unopened_count);
            if let Some(ts) = max_unopened_ts {
                entry.last_activity_ms =
                    Some(entry.last_activity_ms.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }

    // 3. Pending changelists with opened_count > 0 (in case opened_files_cache was not yet refreshed)
    for cl_rec in &changelists {
        if cl_rec.status == "pending" && cl_rec.opened_count > 0 {
            if let Some(ws) = ws_by_id.get(cl_rec.workspace_id.as_str()) {
                let entry =
                    ensure_facet(&mut facets, &cl_meta_map, ws, &cl_rec.cl_number.to_string());
                entry.file_count = entry.file_count.max(cl_rec.opened_count as usize);
            }
        }
    }

    // 4. Current report files (ensures live-turn edits including unopened files always appear as facets)
    let mut live_counts: HashMap<(String, String), (usize, Option<i64>)> = HashMap::new();
    for f in report_files {
        let cl_key = if !f.is_opened || f.cl.trim().is_empty() {
            "unopened".to_string()
        } else if f.cl.trim().eq_ignore_ascii_case("default") {
            "default".to_string()
        } else {
            f.cl.trim().to_string()
        };
        let entry = live_counts
            .entry((f.workspace_id.clone(), cl_key))
            .or_insert((0, None));
        entry.0 += 1;
        if let Some(ts) = f.modified_at_ms {
            entry.1 = Some(entry.1.map_or(ts, |prev| prev.max(ts)));
        }
    }
    for ((ws_id, cl_key), (cnt, ts_opt)) in live_counts {
        if let Some(ws) = ws_by_id.get(ws_id.as_str()) {
            let entry = ensure_facet(&mut facets, &cl_meta_map, ws, &cl_key);
            entry.file_count = entry.file_count.max(cnt);
            if let Some(ts) = ts_opt {
                entry.last_activity_ms =
                    Some(entry.last_activity_ms.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }

    let mut out: Vec<RecentClFacet> = facets.into_values().collect();
    out.sort_by(|a, b| {
        a.is_unopened
            .cmp(&b.is_unopened)
            .then_with(|| b.last_activity_ms.cmp(&a.last_activity_ms))
            .then_with(|| b.turn_count.cmp(&a.turn_count))
            .then_with(|| b.cl.cmp(&a.cl))
            .then_with(|| a.workspace_name.cmp(&b.workspace_name))
    });
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_turn_files(
    store: &Store,
    runner: &dyn P4Runner,
    turn: &mut AgentTurnRecord,
    raw_turns: &mut [AgentTurnRecord],
    ws_filter: Option<&WorkspaceRecord>,
    ws_id_filter: Option<&str>,
    cl_filter: Option<&str>,
    now: i64,
    real_now: i64,
    options: &RecentReportOptions,
) -> Result<(Vec<RecentFileChange>, Option<String>, Option<String>)> {
    let mut resolved_ws_id = ws_filter.map(|w| w.id.clone());
    let mut resolved_ws_name = ws_filter.map(|w| w.name.clone());

    let is_latest_turn = store
        .list_turns(Some(&turn.terminal_id), turn.workspace_id.as_deref(), 1)?
        .first()
        .map(|t| t.id == turn.id)
        .unwrap_or(true);
    let turn_is_live = turn.status == "working" || turn.status == "blocked";
    let use_live_disk = turn_is_live || is_latest_turn;
    let turn_end_cutoff = if use_live_disk {
        now
    } else {
        turn.ended_at_ms.unwrap_or(now)
    };

    let target_workspaces: Vec<WorkspaceRecord> = if let Some(ws) = ws_filter {
        vec![ws.clone()]
    } else if let Some(ref wid) = turn.workspace_id {
        match store.get_workspace_by_id_or_name(wid)? {
            Some(ws) => {
                resolved_ws_id = Some(ws.id.clone());
                resolved_ws_name = Some(ws.name.clone());
                vec![ws]
            }
            None => store.list_workspaces()?,
        }
    } else {
        store.list_workspaces()?
    };

    // O(1) materialized fast-path:
    // 1. Frozen historical turns (not live, not latest) with materialized_at_ms.is_some()
    // 2. Completed latest turns with materialized_at_ms.is_some() passing lightweight freshness check
    let use_materialized_fast_path = if !turn_is_live {
        if let Some(mat_ms) = turn.materialized_at_ms {
            if !is_latest_turn {
                true
            } else {
                is_materialized_latest_turn_fresh(
                    store,
                    turn.id,
                    mat_ms,
                    &target_workspaces,
                    ws_id_filter,
                    cl_filter,
                )?
            }
        } else {
            false
        }
    } else {
        false
    };

    if use_materialized_fast_path {
        let ws_by_id: HashMap<String, WorkspaceRecord> = target_workspaces
            .into_iter()
            .map(|w| (w.id.clone(), w))
            .collect();
        let files = load_materialized_turn_files(
            store,
            turn,
            ws_id_filter,
            cl_filter,
            &ws_by_id,
            options,
        )?;
        return Ok((files, resolved_ws_id, resolved_ws_name));
    }

    let mut files: Vec<RecentFileChange> = Vec::new();
    let raw_baselines = store.list_turn_baselines(turn.id)?;
    // When lazily materializing an unmaterialized completed turn, compute inline
    // diffs once so all subsequent reads and file-diff lookups hit SQLite cache.
    let can_materialize = !turn_is_live
        && turn.materialized_at_ms.is_none()
        && cl_filter.is_none()
        && (ws_filter.is_none() || turn.workspace_id.as_deref() == ws_id_filter);
    let want_inline = options.include_diffs || can_materialize;
    let mut inline_budget = if want_inline {
        Some(InlineDiffBudget {
            per_file_limit: if options.include_diffs {
                options.diff_limit
            } else {
                DEFAULT_INLINE_DIFF_LIMIT
            },
            remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
            diff_basis: "turn",
            basis_prefix: format!("Turn #{}", turn.logical_turn),
        })
    } else {
        None
    };

    for ws in &target_workspaces {
        let mut inputs = load_turn_workspace_inputs(
            store,
            ws,
            turn,
            &raw_baselines,
            turn_end_cutoff,
            use_live_disk,
        )?;

        // True pre-filtering BEFORE p4 print prefetch, baseline resolution, disk I/O, and Myers diff!
        if let Some(want_cl) = cl_filter {
            let opened_map = &inputs.opened_map;
            inputs.cand_paths.retain(|k, _| {
                let opened = opened_map.get(k).map(|(_, o)| o);
                candidate_matches_cl_filter(opened, Some(want_cl))
            });
        }

        // Parallel-prefetch any uncached p4_have baselines for files that will fall through to Step 4
        let p4_fallback_items: Vec<(&str, &CachedOpenedFile)> = inputs
            .cand_paths
            .iter()
            .filter_map(|(k, (rel_path, _, _))| {
                if inputs.is_excluded_by_other_terminal(k) {
                    return None;
                }
                if inputs.baseline_map.contains_key(k)
                    || inputs.prior_rev_map.contains_key(k)
                    || inputs.hook_pre_indices.contains_key(k)
                {
                    return None;
                }
                inputs.opened_map.get(k).map(|(_, o)| (rel_path.as_str(), o))
            })
            .collect();
        if p4_fallback_items.len() >= 2 {
            let _ = prefetch_p4_have_baselines(store, runner, ws, &p4_fallback_items, now);
        }

        for (k, (rel_path, depot_fallback, local_hint)) in &inputs.cand_paths {
            // Exclude paths claimed exclusively by a different terminal's hooks
            if inputs.is_excluded_by_other_terminal(k) {
                continue;
            }

            let opened = inputs.opened_map.get(k).map(|(_, o)| o);
            let baseline = resolve_baseline_for_turn_cached(
                store,
                runner,
                ws,
                rel_path,
                k,
                opened,
                &inputs,
                now,
            )?;

            let disk_path = resolve_local_disk_path(
                ws,
                rel_path,
                opened
                    .and_then(|o| o.local_path.as_deref())
                    .or(local_hint.as_deref()),
            );
            let ftype = opened.map(|o| o.file_type.as_str());
            let after = if use_live_disk {
                let known_rev = inputs
                    .latest_in_turn(k)
                    .or_else(|| inputs.prior_rev_map.get(k));
                read_live_after_state_with_hint(&disk_path, ftype, known_rev, Some(real_now))?
            } else {
                let after_rev = inputs
                    .latest_in_turn(k)
                    .or_else(|| inputs.prior_rev_map.get(k));
                after_state_from_revision_lazy(after_rev, Some(&baseline))
            };

            if let Some(change) = build_file_change(
                store,
                ws,
                rel_path,
                &disk_path.to_string_lossy(),
                depot_fallback.as_deref(),
                opened,
                &baseline,
                &after,
                Some(turn.started_at_ms),
                inline_budget.as_mut(),
            )? {
                files.push(change);
            }
        }
    }

    // Lazily materialize this completed turn so every subsequent query is O(1)!
    if can_materialize {
        let added_sum: i64 = files.iter().map(|f| f.added as i64).sum();
        let deleted_sum: i64 = files.iter().map(|f| f.deleted as i64).sum();
        if let Ok(primary_cl) = persist_materialized_turn(store, turn.id, &files, None, now) {
            if !primary_cl.is_empty() {
                turn.cl_number = primary_cl;
            }
            turn.file_count = Some(files.len() as i64);
            turn.added_total = added_sum;
            turn.deleted_total = deleted_sum;
            turn.materialized_at_ms = Some(now);
            if let Some(rt) = raw_turns.iter_mut().find(|r| r.id == turn.id) {
                rt.cl_number = turn.cl_number.clone();
                rt.file_count = turn.file_count;
                rt.added_total = turn.added_total;
                rt.deleted_total = turn.deleted_total;
                rt.materialized_at_ms = turn.materialized_at_ms;
            }
        }
        if !options.include_diffs {
            for f in &mut files {
                f.diff = None;
            }
        }
    }

    if let Some(want_cl) = cl_filter {
        files.retain(|f| file_change_matches_cl_filter(f, want_cl));
    }

    Ok((files, resolved_ws_id, resolved_ws_name))
}

fn baseline_from_turn_baseline_rec(b: &TurnFileBaselineRecord) -> ResolvedBaseline {
    if !b.existed {
        ResolvedBaseline {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            source: "turn_start".to_string(),
            mtime_ms: None,
            byte_len: Some(0),
        }
    } else if let Some(ref sha) = b.baseline_sha {
        ResolvedBaseline {
            sha: Some(sha.clone()),
            text: None,
            existed: true,
            is_binary: false,
            source: "turn_start".to_string(),
            mtime_ms: None,
            byte_len: None,
        }
    } else {
        ResolvedBaseline {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            source: "turn_start".to_string(),
            mtime_ms: None,
            byte_len: None,
        }
    }
}

fn baseline_from_turn_file_change(fc: &TurnFileChangeRecord) -> Option<ResolvedBaseline> {
    if !fc.existed_before {
        return Some(ResolvedBaseline {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            source: fc.baseline_source.clone(),
            mtime_ms: None,
            byte_len: Some(0),
        });
    }
    if fc.is_binary {
        return Some(ResolvedBaseline {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            source: fc.baseline_source.clone(),
            mtime_ms: None,
            byte_len: None,
        });
    }
    fc.baseline_sha.as_ref().map(|sha| ResolvedBaseline {
        sha: Some(sha.clone()),
        text: None,
        existed: true,
        is_binary: false,
        source: fc.baseline_source.clone(),
        mtime_ms: None,
        byte_len: None,
    })
}

fn after_state_from_turn_file_change(fc: &TurnFileChangeRecord) -> AfterState {
    if !fc.existed_after {
        AfterState {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            mtime_ms: fc.modified_at_ms,
            byte_len: Some(0),
        }
    } else if fc.is_binary {
        AfterState {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            mtime_ms: fc.modified_at_ms,
            byte_len: None,
        }
    } else {
        AfterState {
            sha: fc.current_sha.clone(),
            text: None,
            existed: true,
            is_binary: false,
            mtime_ms: fc.modified_at_ms,
            byte_len: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_recent_report_at_with_options(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    window: &str,
    explicit_turn_id: Option<i64>,
    retention_hours: u64,
    now: i64,
    options: RecentReportOptions,
) -> Result<RecentReport> {
    let norm_window = {
        let trimmed = window.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            "last-turn".to_string()
        } else {
            trimmed
        }
    };

    if explicit_turn_id.is_some()
        && (options.from_turn_id.is_some() || options.to_turn_id.is_some())
    {
        return Err(anyhow!(
            "--turn-id cannot be combined with --from-turn or --to-turn"
        ));
    }
    if options.to_turn_id.is_some() && options.from_turn_id.is_none() {
        return Err(anyhow!("--to-turn requires --from-turn"));
    }

    if explicit_turn_id.is_none()
        && options.from_turn_id.is_none()
        && !matches!(
            norm_window.as_str(),
            "last-turn" | "live" | "marker" | "5m" | "15m" | "1h" | "all"
        )
    {
        return Err(anyhow!(
            "unsupported --window `{window}`; expected one of: last-turn, live, marker, 5m, 15m, 1h, all"
        ));
    }

    let ws_id_filter = ws_filter.map(|w| w.id.as_str());
    let cl_filter_owned = normalize_cl_filter(options.cl_filter.as_deref());
    let cl_filter = cl_filter_owned.as_deref();
    let mut raw_turns =
        store.list_turns_filtered(terminal_filter, ws_id_filter, cl_filter, AVAILABLE_TURNS_LIMIT)?;

    let is_range_request = options.from_turn_id.is_some();
    let is_marker_window =
        !is_range_request && explicit_turn_id.is_none() && norm_window == "marker";
    let is_turn_window =
        is_range_request || explicit_turn_id.is_some() || norm_window == "last-turn" || norm_window == "live";

    let mut selected_turn: Option<AgentTurnRecord> = None;
    let mut range_meta: Option<(AgentTurnRecord, AgentTurnRecord, usize, bool)> = None;
    let mut tracking_marker: Option<TrackingMarkerSummary> = None;
    let mut effective_window = norm_window.clone();
    let mut fallback_note: Option<String> = None;

    let mut files: Vec<RecentFileChange> = Vec::new();
    let mut resolved_ws_id = ws_filter.map(|w| w.id.clone());
    let mut resolved_ws_name = ws_filter.map(|w| w.name.clone());
    let real_now = now_ms();

    if is_marker_window {
        let (m_files, m_summary, m_ws_id, m_ws_name) =
            marker::evaluate_marker_files(store, runner, ws_filter, cl_filter, now, real_now, &options)?;
        files = m_files;
        tracking_marker = m_summary;
        resolved_ws_id = m_ws_id;
        resolved_ws_name = m_ws_name;
        if tracking_marker.is_none() {
            fallback_note = Some(
                "No active tracking marker — click Track or run `px checkpoint --event mark`"
                    .to_string(),
            );
        }
    } else if is_turn_window {
        if let Some(from_id) = options.from_turn_id {
            let from_rec = store
                .get_turn_by_id(from_id)?
                .ok_or_else(|| anyhow!("turn #{from_id} not found"))?;
            let to_rec = match options.to_turn_id {
                Some(to_id) => store
                    .get_turn_by_id(to_id)?
                    .ok_or_else(|| anyhow!("turn #{to_id} not found"))?,
                None => raw_turns
                    .iter()
                    .find(|t| t.terminal_id == from_rec.terminal_id)
                    .or_else(|| raw_turns.first())
                    .cloned()
                    .unwrap_or_else(|| from_rec.clone()),
            };
            let (start_turn, mut end_turn) = order_turn_pair(from_rec, to_rec);
            for t_ref in [&start_turn, &end_turn] {
                if !raw_turns.iter().any(|t| t.id == t_ref.id) {
                    raw_turns.push(t_ref.clone());
                }
            }
            raw_turns.sort_by(|a, b| {
                b.started_at_ms
                    .cmp(&a.started_at_ms)
                    .then_with(|| b.id.cmp(&a.id))
            });
            if raw_turns.len() > AVAILABLE_TURNS_LIMIT {
                let keep_ids = [start_turn.id, end_turn.id];
                let mut trimmed: Vec<AgentTurnRecord> = Vec::with_capacity(AVAILABLE_TURNS_LIMIT);
                for t in &raw_turns {
                    if trimmed.len() < AVAILABLE_TURNS_LIMIT {
                        trimmed.push(t.clone());
                    }
                }
                for kid in keep_ids {
                    if !trimmed.iter().any(|t| t.id == kid) {
                        if let Some(rec) = raw_turns.iter().find(|t| t.id == kid) {
                            if let Some(drop_idx) = trimmed.iter().rposition(|t| !keep_ids.contains(&t.id)) {
                                trimmed[drop_idx] = rec.clone();
                            } else {
                                trimmed.push(rec.clone());
                            }
                        }
                    }
                }
                trimmed.sort_by(|a, b| {
                    b.started_at_ms
                        .cmp(&a.started_at_ms)
                        .then_with(|| b.id.cmp(&a.id))
                });
                raw_turns = trimmed;
            }

            if start_turn.id == end_turn.id {
                let (turn_files, r_ws_id, r_ws_name) = evaluate_turn_files(
                    store,
                    runner,
                    &mut end_turn,
                    &mut raw_turns,
                    ws_filter,
                    ws_id_filter,
                    cl_filter,
                    now,
                    real_now,
                    &options,
                )?;
                files = turn_files;
                resolved_ws_id = r_ws_id;
                resolved_ws_name = r_ws_name;
                effective_window = "last-turn".to_string();
                selected_turn = Some(end_turn);
            } else {
                let (range_files, r_ws_id, r_ws_name, turn_count, is_to_latest) =
                    evaluate_turn_range_files(
                        store,
                        runner,
                        &start_turn,
                        &end_turn,
                        &raw_turns,
                        ws_filter,
                        terminal_filter,
                        ws_id_filter,
                        cl_filter,
                        now,
                        real_now,
                        &options,
                    )?;
                files = range_files;
                resolved_ws_id = r_ws_id;
                resolved_ws_name = r_ws_name;
                effective_window = "turn-range".to_string();
                selected_turn = Some(end_turn.clone());
                range_meta = Some((start_turn, end_turn, turn_count, is_to_latest));
            }
        } else if let Some(tid) = explicit_turn_id {
            let mut found = store
                .get_turn_by_id(tid)?
                .ok_or_else(|| anyhow!("turn #{tid} not found"))?;
            if !raw_turns.iter().any(|t| t.id == found.id) {
                raw_turns.push(found.clone());
                raw_turns.sort_by(|a, b| {
                    b.started_at_ms
                        .cmp(&a.started_at_ms)
                        .then_with(|| b.id.cmp(&a.id))
                });
                raw_turns.truncate(AVAILABLE_TURNS_LIMIT);
            }
            let (turn_files, r_ws_id, r_ws_name) = evaluate_turn_files(
                store,
                runner,
                &mut found,
                &mut raw_turns,
                ws_filter,
                ws_id_filter,
                cl_filter,
                now,
                real_now,
                &options,
            )?;
            files = turn_files;
            resolved_ws_id = r_ws_id;
            resolved_ws_name = r_ws_name;
            selected_turn = Some(found);
        } else if let Some(want_cl) = cl_filter {
            let candidate_ids: Vec<i64> = if norm_window == "live" {
                let mut ids: Vec<i64> = raw_turns
                    .iter()
                    .filter(|t| t.status == "working" || t.status == "blocked")
                    .map(|t| t.id)
                    .collect();
                for t in &raw_turns {
                    if t.status != "working" && t.status != "blocked" {
                        ids.push(t.id);
                    }
                }
                ids
            } else {
                raw_turns.iter().map(|t| t.id).collect()
            };

            let mut fallback_live_match: Option<(
                AgentTurnRecord,
                Vec<RecentFileChange>,
                Option<String>,
                Option<String>,
            )> = None;
            let mut dropped_turn_ids: HashSet<i64> = HashSet::new();

            for cand_id in candidate_ids {
                let Some(mut cand) = raw_turns.iter().find(|t| t.id == cand_id).cloned() else {
                    continue;
                };
                let cand_is_live = cand.status == "working" || cand.status == "blocked";
                let cand_is_unmat = cand.materialized_at_ms.is_none();

                let (turn_files, r_ws_id, r_ws_name) = evaluate_turn_files(
                    store,
                    runner,
                    &mut cand,
                    &mut raw_turns,
                    ws_filter,
                    ws_id_filter,
                    cl_filter,
                    now,
                    real_now,
                    &options,
                )?;

                if !cand_is_live && !cand_is_unmat {
                    files = turn_files;
                    resolved_ws_id = r_ws_id;
                    resolved_ws_name = r_ws_name;
                    selected_turn = Some(cand);
                    break;
                }

                if !turn_files.is_empty() {
                    files = turn_files;
                    resolved_ws_id = r_ws_id;
                    resolved_ws_name = r_ws_name;
                    selected_turn = Some(cand);
                    break;
                }

                if cand_is_live && turn_cl_matches_filter(&cand.cl_number, want_cl) {
                    if norm_window == "live" {
                        files = turn_files;
                        resolved_ws_id = r_ws_id;
                        resolved_ws_name = r_ws_name;
                        selected_turn = Some(cand);
                        break;
                    }
                    if fallback_live_match.is_none() {
                        fallback_live_match = Some((cand, turn_files, r_ws_id, r_ws_name));
                    } else {
                        dropped_turn_ids.insert(cand.id);
                    }
                } else {
                    dropped_turn_ids.insert(cand.id);
                }
            }

            if selected_turn.is_none() {
                if let Some((cand, turn_files, r_ws_id, r_ws_name)) = fallback_live_match {
                    files = turn_files;
                    resolved_ws_id = r_ws_id;
                    resolved_ws_name = r_ws_name;
                    selected_turn = Some(cand);
                }
            } else if let Some((fallback_live, _, _, _)) = fallback_live_match {
                if selected_turn
                    .as_ref()
                    .is_some_and(|st| st.id != fallback_live.id)
                {
                    dropped_turn_ids.insert(fallback_live.id);
                }
            }

            if !dropped_turn_ids.is_empty() {
                raw_turns.retain(|t| !dropped_turn_ids.contains(&t.id));
            }
        } else {
            let candidate_idx = if norm_window == "live" {
                raw_turns
                    .iter()
                    .position(|t| t.status == "working" || t.status == "blocked")
                    .or_else(|| (!raw_turns.is_empty()).then_some(0))
            } else {
                (!raw_turns.is_empty()).then_some(0)
            };

            if let Some(idx) = candidate_idx {
                let mut cand = raw_turns[idx].clone();
                let (turn_files, r_ws_id, r_ws_name) = evaluate_turn_files(
                    store,
                    runner,
                    &mut cand,
                    &mut raw_turns,
                    ws_filter,
                    ws_id_filter,
                    cl_filter,
                    now,
                    real_now,
                    &options,
                )?;
                files = turn_files;
                resolved_ws_id = r_ws_id;
                resolved_ws_name = r_ws_name;
                selected_turn = Some(cand);
            }
        }

        if selected_turn.is_none() {
            let has_any_turns = cl_filter.is_some()
                && !store
                    .list_turns(terminal_filter, ws_id_filter, 1)?
                    .is_empty();
            if let Some(want_cl) = cl_filter.filter(|_| has_any_turns) {
                fallback_note = Some(format!("No turns matched CL filter `{want_cl}`"));
            } else {
                effective_window = "15m".to_string();
                fallback_note = Some("No turn signal yet — showing last 15m window".to_string());
                let since_ms = now.saturating_sub(15 * 60 * 1000);
                collect_rolling_window_changes(
                    store,
                    runner,
                    ws_filter,
                    terminal_filter,
                    "15m",
                    since_ms,
                    now,
                    real_now,
                    &options,
                    &mut files,
                )?;
                if let Some(want_cl) = cl_filter {
                    files.retain(|f| file_change_matches_cl_filter(f, want_cl));
                }
            }
        }
    } else {
        let since_ms = rolling_window_since_ms(&effective_window, now, retention_hours)
            .ok_or_else(|| anyhow!("unsupported window `{window}`"))?;
        collect_rolling_window_changes(
            store,
            runner,
            ws_filter,
            terminal_filter,
            &effective_window,
            since_ms,
            now,
            real_now,
            &options,
            &mut files,
        )?;
        if let Some(want_cl) = cl_filter {
            files.retain(|f| file_change_matches_cl_filter(f, want_cl));
        }
    }

    files.sort_by(|a, b| {
        b.modified_at_ms
            .cmp(&a.modified_at_ms)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let is_range_active = range_meta.is_some();
    let selected_id = if is_range_active {
        None
    } else {
        selected_turn.as_ref().map(|t| t.id)
    };
    let file_count = files.len();
    let selected_added: usize = files.iter().map(|f| f.added).sum();
    let selected_deleted: usize = files.iter().map(|f| f.deleted).sum();
    let selected_preview = derive_files_preview_from_changes(&files, TURN_PREVIEW_FILES_MAX);

    let (estimated_counts, unmat_previews) =
        estimate_turn_file_counts_batch(store, &raw_turns, selected_id, ws_filter, cl_filter, now)?;

    let materialized_preview_ids: Vec<i64> = raw_turns
        .iter()
        .filter(|t| t.materialized_at_ms.is_some() && Some(t.id) != selected_id)
        .map(|t| t.id)
        .collect();
    let mat_previews = store.list_turn_file_previews_batch(
        &materialized_preview_ids,
        ws_id_filter,
        cl_filter,
        TURN_PREVIEW_FILES_MAX,
    )?;

    let mut available_turns: Vec<RecentTurnSummary> = Vec::with_capacity(raw_turns.len());
    for t in &raw_turns {
        let is_selected = Some(t.id) == selected_id;
        let is_live = t.status == "working" || t.status == "blocked";
        let (fc, line_totals_opt) = if is_selected {
            (file_count, Some((selected_added, selected_deleted)))
        } else {
            estimated_counts.get(&t.id).copied().unwrap_or((0, None))
        };
        if !is_selected {
            if let Some(want_cl) = cl_filter {
                if (t.materialized_at_ms.is_none() || is_live)
                    && fc == 0
                    && !turn_cl_matches_filter(&t.cl_number, want_cl)
                {
                    continue;
                }
            }
        }
        let mut summary = RecentTurnSummary::from_record(t, Some(fc));
        if let Some((added, deleted)) = line_totals_opt {
            summary.added_total = added;
            summary.deleted_total = deleted;
        }
        if is_selected {
            summary.files_preview = selected_preview.clone();
        } else if let Some(prev) = mat_previews.get(&t.id) {
            summary.files_preview = prev.clone();
        } else if let Some(prev) = unmat_previews.get(&t.id) {
            summary.files_preview = prev.clone();
        }
        available_turns.push(summary);
    }

    let turn_range = range_meta.map(|(from_rec, to_rec, turn_count, is_to_latest)| {
        let from_summary = available_turns
            .iter()
            .find(|s| s.id == from_rec.id)
            .cloned()
            .unwrap_or_else(|| {
                RecentTurnSummary::from_record(
                    &from_rec,
                    from_rec.file_count.map(|c| c.max(0) as usize),
                )
            });
        let to_summary = available_turns
            .iter()
            .find(|s| s.id == to_rec.id)
            .cloned()
            .unwrap_or_else(|| {
                RecentTurnSummary::from_record(
                    &to_rec,
                    to_rec.file_count.map(|c| c.max(0) as usize),
                )
            });
        RecentTurnRange {
            from_turn: from_summary,
            to_turn: to_summary,
            turn_count,
            is_to_latest,
        }
    });

    let turn_summary = if let Some(ref tr) = turn_range {
        Some(tr.to_turn.clone())
    } else {
        selected_turn.as_ref().map(|t| {
            let mut s = RecentTurnSummary::from_record(t, Some(file_count));
            s.added_total = selected_added;
            s.deleted_total = selected_deleted;
            s.files_preview = selected_preview.clone();
            s
        })
    };

    let available_cls =
        collect_available_cl_facets(store, ws_filter, terminal_filter, &files, now)?;

    if !is_marker_window {
        tracking_marker = summarize_tracking_marker(store, ws_filter)?;
    }

    Ok(RecentReport {
        generated_at: Utc::now().to_rfc3339(),
        window: norm_window,
        effective_window,
        fallback_note,
        terminal_id: terminal_filter
            .map(str::to_string)
            .or_else(|| selected_turn.as_ref().map(|t| t.terminal_id.clone())),
        workspace_id: resolved_ws_id,
        workspace_name: resolved_ws_name,
        turn: turn_summary,
        turn_range,
        tracking_marker,
        available_turns,
        available_cls,
        cl_filter: cl_filter_owned,
        files,
    })
}

/// Batched O(R log R) file-count (and filtered line-total + unmaterialized preview) estimator across all `available_turns`.
/// Materialized turns read `agent_turns.file_count` directly in O(1) when unfiltered, or use
/// a single batched covering-index `summarize_turn_file_changes_batch` query when ws/cl filtered
/// (returning CL-scoped `(file_count, Some((added_total, deleted_total)))` with zero N+1 blob loads);
/// only unmaterialized turns fall back to the batched revision sweep.
#[allow(clippy::type_complexity)]
fn estimate_turn_file_counts_batch(
    store: &Store,
    turns: &[AgentTurnRecord],
    selected_id: Option<i64>,
    ws_filter: Option<&WorkspaceRecord>,
    cl_filter: Option<&str>,
    now: i64,
) -> Result<(
    HashMap<i64, (usize, Option<(usize, usize)>)>,
    HashMap<i64, Vec<String>>,
)> {
    let mut counts: HashMap<i64, (usize, Option<(usize, usize)>)> =
        HashMap::with_capacity(turns.len());
    let mut previews: HashMap<i64, Vec<String>> = HashMap::new();
    let mut materialized_filtered_ids: Vec<i64> = Vec::new();
    let mut pending_turns: Vec<&AgentTurnRecord> = Vec::new();
    let ws_id_filter = ws_filter.map(|w| w.id.as_str());

    for t in turns {
        if Some(t.id) == selected_id {
            continue;
        }
        // Fast path: materialized turns already carry exact file_count in agent_turns!
        if t.materialized_at_ms.is_some()
            && cl_filter.is_none()
            && (ws_id_filter.is_none() || t.workspace_id.as_deref() == ws_id_filter)
        {
            if let Some(fc) = t.file_count {
                counts.insert(t.id, (fc.max(0) as usize, None));
                continue;
            }
        }
        if t.materialized_at_ms.is_some() {
            materialized_filtered_ids.push(t.id);
            continue;
        }
        pending_turns.push(t);
    }

    if !materialized_filtered_ids.is_empty() {
        let batched = store.summarize_turn_file_changes_batch(
            &materialized_filtered_ids,
            ws_id_filter,
            cl_filter,
        )?;
        for tid in materialized_filtered_ids {
            let (cnt, added, deleted) = batched.get(&tid).copied().unwrap_or((0, 0, 0));
            counts.insert(tid, (cnt, Some((added, deleted))));
        }
    }

    if pending_turns.is_empty() {
        return Ok((counts, previews));
    }

    // Load workspaces once
    let all_workspaces: Vec<WorkspaceRecord> = match ws_filter {
        Some(ws) => vec![ws.clone()],
        None => store.list_workspaces()?,
    };
    let ws_by_id: HashMap<&str, &WorkspaceRecord> = all_workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();
    let norm_roots: HashMap<&str, NormalizedRoot> = all_workspaces
        .iter()
        .map(|w| (w.id.as_str(), NormalizedRoot::new(w)))
        .collect();

    // When cl_filter is set, preload opened_files_cache per workspace once so unmaterialized turn counts match cl_filter
    let mut ws_opened_maps: HashMap<&str, HashMap<String, CachedOpenedFile>> = HashMap::new();
    if cl_filter.is_some() {
        for ws in &all_workspaces {
            let norm = &norm_roots[ws.id.as_str()];
            let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
            let mut map = HashMap::with_capacity(opened_list.len());
            for o in opened_list {
                if let Some(rel) = norm.normalized_rel_for_opened(ws, &o) {
                    map.insert(norm.key(&rel), o);
                }
            }
            ws_opened_maps.insert(ws.id.as_str(), map);
        }
    }

    // Load all baselines for all pending turns in ONE SQL query
    let turn_ids: Vec<i64> = pending_turns.iter().map(|t| t.id).collect();
    let all_baselines = store.list_turn_baselines_for_turns(&turn_ids)?;
    let mut baselines_by_turn: HashMap<i64, Vec<TurnFileBaselineRecord>> = HashMap::new();
    for b in all_baselines {
        baselines_by_turn.entry(b.turn_id).or_default().push(b);
    }

    // Determine [min_start, max_cutoff] per workspace across pending turns
    let mut ws_ranges: HashMap<&str, (i64, i64)> = HashMap::new();
    let resolve_turn_ws_ids = |t: &AgentTurnRecord| -> Vec<&str> {
        if let Some(ws) = ws_filter {
            vec![ws.id.as_str()]
        } else if let Some(ref wid) = t.workspace_id {
            if let Some(ws) = ws_by_id.get(wid.as_str()) {
                vec![ws.id.as_str()]
            } else {
                all_workspaces.iter().map(|w| w.id.as_str()).collect()
            }
        } else {
            all_workspaces.iter().map(|w| w.id.as_str()).collect()
        }
    };

    for t in &pending_turns {
        let cutoff = t.ended_at_ms.unwrap_or(now);
        for wid in resolve_turn_ws_ids(t) {
            ws_ranges
                .entry(wid)
                .and_modify(|(mn, mx)| {
                    if t.started_at_ms < *mn {
                        *mn = t.started_at_ms;
                    }
                    if cutoff > *mx {
                        *mx = cutoff;
                    }
                })
                .or_insert((t.started_at_ms, cutoff));
        }
    }

    // Per workspace, load:
    // 1. Latest revision per file at or before min_start
    // 2. All revisions in [min_start, max_cutoff]
    // Build a sorted revision timeline per file key for O(log R) point-in-time lookups.
    struct WsRevIndex {
        in_range: Vec<FileRevisionRecord>,
        by_key: HashMap<String, Vec<FileRevisionRecord>>,
    }

    impl WsRevIndex {
        fn latest_at_or_before(&self, key: &str, ts: i64) -> Option<&FileRevisionRecord> {
            let list = self.by_key.get(key)?;
            let idx = list.partition_point(|r| r.observed_at_ms <= ts);
            if idx == 0 {
                None
            } else {
                Some(&list[idx - 1])
            }
        }
    }

    let mut ws_indices: HashMap<&str, WsRevIndex> = HashMap::with_capacity(ws_ranges.len());
    for (wid, (min_start, max_cutoff)) in ws_ranges {
        let norm = &norm_roots[wid];
        let prior = store.latest_file_revisions_at_or_before_all(wid, min_start)?;
        let in_range = store.list_file_revisions_in_range(wid, min_start, max_cutoff)?;

        let mut by_key: HashMap<String, Vec<FileRevisionRecord>> = HashMap::new();
        for r in prior {
            let k = norm.key(&r.rel_path);
            by_key.entry(k).or_default().push(r);
        }
        for r in &in_range {
            let k = norm.key(&r.rel_path);
            let entry = by_key.entry(k).or_default();
            if entry.last().is_none_or(|prev| prev.id != r.id) {
                entry.push(r.clone());
            }
        }
        ws_indices.insert(wid, WsRevIndex { in_range, by_key });
    }

    for turn in pending_turns {
        let cutoff_ms = turn.ended_at_ms.unwrap_or(now);
        let turn_ws_ids = resolve_turn_ws_ids(turn);
        let multi_ws = turn_ws_ids.len() > 1;
        let raw_baselines = baselines_by_turn
            .get(&turn.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut changed_count = 0usize;
        let mut changed_preview_paths: Vec<(i64, String)> = Vec::new();

        for wid in turn_ws_ids {
            let norm = &norm_roots[wid];
            let Some(ws_idx) = ws_indices.get(wid) else {
                continue;
            };

            let baseline_map: HashMap<String, &TurnFileBaselineRecord> = raw_baselines
                .iter()
                .filter(|b| {
                    !multi_ws
                        || b.local_path.is_empty()
                        || norm.normalize(Path::new(&b.local_path)).is_some()
                })
                .map(|b| (norm.key(&b.rel_path), b))
                .collect();

            // Binary-search exact slice of revisions in [turn.started_at_ms, cutoff_ms]
            let start_pos = ws_idx
                .in_range
                .partition_point(|r| r.observed_at_ms < turn.started_at_ms);
            let end_pos = ws_idx
                .in_range
                .partition_point(|r| r.observed_at_ms <= cutoff_ms);
            let turn_revs = &ws_idx.in_range[start_pos..end_pos];

            let mut this_term_hook_keys: HashSet<String> = HashSet::new();
            let mut other_term_hook_keys: HashSet<String> = HashSet::new();
            let mut latest_in_turn: HashMap<String, &FileRevisionRecord> = HashMap::new();
            let mut first_hook_pre: HashMap<String, &FileRevisionRecord> = HashMap::new();

            for r in turn_revs {
                let k = norm.key(&r.rel_path);
                if r.source.starts_with("hook_") {
                    match r.terminal_id.as_deref() {
                        Some(tid) if tid == turn.terminal_id => {
                            this_term_hook_keys.insert(k.clone());
                        }
                        Some(_) => {
                            other_term_hook_keys.insert(k.clone());
                        }
                        None => {}
                    }
                }
                if r.source == "hook_pre" {
                    match first_hook_pre.entry(k.clone()) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert(r);
                        }
                        std::collections::hash_map::Entry::Occupied(mut o) => {
                            if o.get().terminal_id.as_deref() != Some(turn.terminal_id.as_str())
                                && r.terminal_id.as_deref() == Some(turn.terminal_id.as_str())
                            {
                                o.insert(r);
                            }
                        }
                    }
                }
                latest_in_turn.insert(k, r);
            }

            let mut cand_keys: HashSet<String> =
                HashSet::with_capacity(baseline_map.len() + latest_in_turn.len());
            for k in baseline_map.keys() {
                cand_keys.insert(k.clone());
            }
            for k in latest_in_turn.keys() {
                cand_keys.insert(k.clone());
            }

            for k in cand_keys {
                if other_term_hook_keys.contains(&k) && !this_term_hook_keys.contains(&k) {
                    continue;
                }
                if let Some(want_cl) = cl_filter {
                    let opened = ws_opened_maps.get(wid).and_then(|m| m.get(&k));
                    if !candidate_matches_cl_filter(opened, Some(want_cl)) {
                        continue;
                    }
                }

                let after_opt = latest_in_turn
                    .get(&k)
                    .copied()
                    .or_else(|| ws_idx.latest_at_or_before(&k, cutoff_ms));

                let Some(after) = after_opt else {
                    continue;
                };

                let changed = if let Some(b) = baseline_map.get(&k) {
                    if b.existed != after.existed {
                        true
                    } else if !b.existed && !after.existed {
                        false
                    } else if after.is_binary || b.baseline_sha.is_none() {
                        match ws_idx.latest_at_or_before(&k, turn.started_at_ms) {
                            Some(prior) => {
                                after.mtime_ms != prior.mtime_ms
                                    || after.byte_len != prior.byte_len
                            }
                            None => after.mtime_ms >= turn.started_at_ms,
                        }
                    } else {
                        b.baseline_sha != after.blob_sha
                    }
                } else {
                    let prior = ws_idx.latest_at_or_before(&k, turn.started_at_ms);
                    let ref_rev = prior.or_else(|| first_hook_pre.get(&k).copied());
                    match ref_rev {
                        Some(base_rev) => {
                            if base_rev.existed != after.existed {
                                true
                            } else if !base_rev.existed && !after.existed {
                                false
                            } else if base_rev.is_binary || after.is_binary {
                                after.mtime_ms != base_rev.mtime_ms
                                    || after.byte_len != base_rev.byte_len
                            } else {
                                base_rev.blob_sha != after.blob_sha
                            }
                        }
                        None => after.existed,
                    }
                };

                if changed {
                    changed_count += 1;
                    changed_preview_paths.push((after.mtime_ms, after.rel_path.clone()));
                }
            }
        }

        if !changed_preview_paths.is_empty() {
            changed_preview_paths.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let mut turn_prev: Vec<String> = Vec::with_capacity(TURN_PREVIEW_FILES_MAX);
            for (_, rel) in changed_preview_paths {
                if turn_prev.len() >= TURN_PREVIEW_FILES_MAX {
                    break;
                }
                let base = file_basename(&rel);
                if !turn_prev.iter().any(|existing| existing == &base) {
                    turn_prev.push(base);
                }
            }
            if !turn_prev.is_empty() {
                previews.insert(turn.id, turn_prev);
            }
        }

        counts.insert(turn.id, (changed_count, None));
    }

    Ok((counts, previews))
}

#[allow(clippy::too_many_arguments)]
fn collect_rolling_window_changes(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    effective_window: &str,
    since_ms: i64,
    now: i64,
    real_now: i64,
    options: &RecentReportOptions,
    out: &mut Vec<RecentFileChange>,
) -> Result<()> {
    let target_workspaces: Vec<WorkspaceRecord> = match ws_filter {
        Some(ws) => vec![ws.clone()],
        None => store.list_workspaces()?,
    };
    let is_all = effective_window == "all";
    let cl_filter_owned = normalize_cl_filter(options.cl_filter.as_deref());
    let cl_filter = cl_filter_owned.as_deref();
    let mut inline_budget = if options.include_diffs {
        Some(InlineDiffBudget {
            per_file_limit: options.diff_limit,
            remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
            diff_basis: "window",
            basis_prefix: format!("Since {}", format_epoch_ms_label(since_ms)),
        })
    } else {
        None
    };

    for ws in &target_workspaces {
        let norm_root = NormalizedRoot::new(ws);
        let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
        let mut opened_map: HashMap<String, (String, CachedOpenedFile)> =
            HashMap::with_capacity(opened_list.len());
        for o in opened_list {
            if let Some(rel) = norm_root.normalized_rel_for_opened(ws, &o) {
                opened_map.insert(norm_root.key(&rel), (rel, o));
            }
        }

        // Batch-load latest revisions at or before since_ms (1 query)
        let prior_revs = store.latest_file_revisions_at_or_before_all(&ws.id, since_ms)?;
        let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
            HashMap::with_capacity(prior_revs.len());
        for r in prior_revs {
            let k = norm_root.key(&r.rel_path);
            prior_rev_map.insert(k, r);
        }

        // Fetch ALL recent workspace revisions so workspace-level tree_poll / checkpoint_tick
        // snapshots (`terminal_id IS NULL`) remain visible even when `--terminal` is set.
        let recent_revs = store.list_recent_file_revisions(&ws.id, since_ms, None)?;

        let mut this_term_hook_keys: HashSet<String> = HashSet::new();
        let mut other_term_hook_keys: HashSet<String> = HashSet::new();
        let mut hook_pre_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        let mut latest_recent_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        for r in &recent_revs {
            let k = norm_root.key(&r.rel_path);
            if r.source == "hook_pre" {
                hook_pre_map.entry(k.clone()).or_insert(r);
            }
            latest_recent_map.insert(k.clone(), r);
            if let Some(want_term) = terminal_filter {
                if r.source.starts_with("hook_") {
                    match r.terminal_id.as_deref() {
                        Some(tid) if tid == want_term => {
                            this_term_hook_keys.insert(k);
                        }
                        Some(_) => {
                            other_term_hook_keys.insert(k);
                        }
                        None => {}
                    }
                }
            }
        }
        let is_claimed_by_other = |k: &str| -> bool {
            other_term_hook_keys.contains(k) && !this_term_hook_keys.contains(k)
        };

        let mut rev_keys: HashSet<String> = HashSet::new();
        let mut cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)> =
            BTreeMap::new();

        for r in &recent_revs {
            let k = norm_root.key(&r.rel_path);
            if is_claimed_by_other(&k) {
                continue;
            }
            if let Some(want_term) = terminal_filter {
                if r.terminal_id
                    .as_deref()
                    .is_some_and(|tid| tid != want_term)
                {
                    continue;
                }
            }
            rev_keys.insert(k.clone());
            cand_paths
                .entry(k)
                .and_modify(|e| {
                    if e.1.is_none() && r.depot_path.is_some() {
                        e.1 = r.depot_path.clone();
                    }
                })
                .or_insert_with(|| {
                    (
                        r.rel_path.clone(),
                        r.depot_path.clone(),
                        Some(r.local_path.clone()),
                    )
                });
        }

        for (k, (rel, o)) in &opened_map {
            if is_claimed_by_other(k) {
                continue;
            }
            if !candidate_matches_cl_filter(Some(o), cl_filter) {
                continue;
            }
            let disk_path = resolve_local_disk_path(ws, rel, o.local_path.as_deref());
            let disk_recent = file_mtime_ms(&disk_path).is_some_and(|m| m >= since_ms);
            if is_all || rev_keys.contains(k) || disk_recent {
                cand_paths
                    .entry(k.clone())
                    .and_modify(|e| {
                        if e.1.is_none() {
                            e.1 = Some(o.depot_path.clone());
                        }
                        if e.2.is_none() {
                            e.2 = o.local_path.clone();
                        }
                    })
                    .or_insert_with(|| {
                        (rel.clone(), Some(o.depot_path.clone()), o.local_path.clone())
                    });
            }
        }

        // True pre-filtering BEFORE p4 print prefetch, baseline resolution, disk I/O, and Myers diff!
        if let Some(want_cl) = cl_filter {
            cand_paths.retain(|k, _| {
                let opened = opened_map.get(k).map(|(_, o)| o);
                candidate_matches_cl_filter(opened, Some(want_cl))
            });
        }

        // Parallel-prefetch uncached p4_have baselines for rolling window fallback
        let p4_fallback_items: Vec<(&str, &CachedOpenedFile)> = cand_paths
            .iter()
            .filter_map(|(k, (rel_path, _, _))| {
                if prior_rev_map.contains_key(k) || hook_pre_map.contains_key(k) {
                    return None;
                }
                opened_map.get(k).map(|(_, o)| (rel_path.as_str(), o))
            })
            .collect();
        if p4_fallback_items.len() >= 2 {
            let _ = prefetch_p4_have_baselines(store, runner, ws, &p4_fallback_items, now);
        }

        for (k, (rel_path, depot_fallback, local_hint)) in cand_paths {
            let opened = opened_map.get(&k).map(|(_, o)| o);
            let baseline = resolve_baseline_for_since_ms(
                store,
                runner,
                ws,
                since_ms,
                &rel_path,
                &k,
                opened,
                Some(&prior_rev_map),
                Some(&hook_pre_map),
                now,
            )?;

            let disk_path = resolve_local_disk_path(
                ws,
                &rel_path,
                opened
                    .and_then(|o| o.local_path.as_deref())
                    .or(local_hint.as_deref()),
            );
            let ftype = opened.map(|o| o.file_type.as_str());
            let known_rev = latest_recent_map
                .get(&k)
                .copied()
                .or_else(|| prior_rev_map.get(&k));
            let after =
                read_live_after_state_with_hint(&disk_path, ftype, known_rev, Some(real_now))?;

            // When no prior_rev existed before since_ms in a bounded window, require an in-window
            // revision or in-window disk mtime so stale opened files don't leak into 5m/15m/1h.
            if !is_all
                && baseline.source != "prior_rev"
                && !rev_keys.contains(&k)
                && !after.mtime_ms.is_some_and(|m| m >= since_ms)
            {
                continue;
            }

            if let Some(change) = build_file_change(
                store,
                ws,
                &rel_path,
                &disk_path.to_string_lossy(),
                depot_fallback.as_deref(),
                opened,
                &baseline,
                &after,
                Some(since_ms),
                inline_budget.as_mut(),
            )? {
                out.push(change);
            }
        }
    }

    Ok(())
}

fn format_epoch_ms_label(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.format("%H:%M:%S UTC").to_string())
        .unwrap_or_else(|| format!("{ms}ms"))
}

/// Compute a unified diff for a single file against a turn baseline, a rolling timestamp
/// (`since_ms`), or local baseline for unopened files, using the Myers diff engine.
#[allow(clippy::too_many_arguments)]
pub fn compute_recent_file_diff(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    depot_opt: Option<&str>,
    rel_opt: Option<&str>,
    since_turn_id: Option<i64>,
    since_ms: Option<i64>,
    limit: usize,
) -> Result<FileDiffResult> {
    compute_recent_file_diff_with_range(
        store,
        runner,
        ws,
        depot_opt,
        rel_opt,
        since_turn_id,
        None,
        None,
        since_ms,
        limit,
    )
}

/// Compute a unified diff for a single file against a single turn (`since_turn_id`),
/// a multi-turn range (`from_turn_id` ..= optional `to_turn_id`), a rolling timestamp
/// (`since_ms`), or local baseline for unopened files.
#[allow(clippy::too_many_arguments)]
pub fn compute_recent_file_diff_with_range(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    depot_opt: Option<&str>,
    rel_opt: Option<&str>,
    since_turn_id: Option<i64>,
    from_turn_id: Option<i64>,
    to_turn_id: Option<i64>,
    since_ms: Option<i64>,
    limit: usize,
) -> Result<FileDiffResult> {
    compute_recent_file_diff_full(
        store,
        runner,
        ws,
        depot_opt,
        rel_opt,
        since_turn_id,
        from_turn_id,
        to_turn_id,
        since_ms,
        false,
        limit,
    )
}

/// Compute a unified diff for a single file against the workspace's active tracking marker
/// (`px checkpoint --event mark`), using the exact same baseline resolver as `px recent --window marker`.
#[allow(clippy::too_many_arguments)]
pub fn compute_recent_file_diff_with_marker(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    depot_opt: Option<&str>,
    rel_opt: Option<&str>,
    since_turn_id: Option<i64>,
    from_turn_id: Option<i64>,
    to_turn_id: Option<i64>,
    since_ms: Option<i64>,
    since_marker: bool,
    limit: usize,
) -> Result<FileDiffResult> {
    compute_recent_file_diff_full(
        store,
        runner,
        ws,
        depot_opt,
        rel_opt,
        since_turn_id,
        from_turn_id,
        to_turn_id,
        since_ms,
        since_marker,
        limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_recent_file_diff_full(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    depot_opt: Option<&str>,
    rel_opt: Option<&str>,
    since_turn_id: Option<i64>,
    from_turn_id: Option<i64>,
    to_turn_id: Option<i64>,
    since_ms: Option<i64>,
    since_marker: bool,
    limit: usize,
) -> Result<FileDiffResult> {
    if depot_opt.is_none() && rel_opt.is_none() {
        return Err(anyhow!("either --depot or --rel-path must be provided"));
    }
    if since_marker
        && (since_turn_id.is_some()
            || from_turn_id.is_some()
            || to_turn_id.is_some()
            || since_ms.is_some())
    {
        return Err(anyhow!(
            "--since-marker cannot be combined with --since-turn, --from-turn, --to-turn, or --since-ms"
        ));
    }
    if since_turn_id.is_some() && (from_turn_id.is_some() || to_turn_id.is_some()) {
        return Err(anyhow!(
            "--since-turn cannot be combined with --from-turn or --to-turn"
        ));
    }
    if to_turn_id.is_some() && from_turn_id.is_none() {
        return Err(anyhow!("--to-turn requires --from-turn"));
    }

    let norm_root = NormalizedRoot::new(ws);
    let norm_rel_opt = match rel_opt {
        Some(rp) => Some(
            norm_root
                .normalize(Path::new(rp))
                .ok_or_else(|| anyhow!("path `{rp}` is outside workspace `{}`", ws.name))?,
        ),
        None => None,
    };

    // O(1) lookup when depot_opt is supplied, or indexed client_file/local_path match when rel_opt is supplied
    let opened_meta: Option<CachedOpenedFile> = if let Some(dp) = depot_opt {
        store.get_cached_opened_file_by_depot(&ws.p4client, dp)?
    } else if let Some(ref target_rel) = norm_rel_opt {
        let expected_client = format!("//{}/{}", ws.p4client, target_rel);
        let expected_local = Path::new(&ws.root_path)
            .join(target_rel)
            .to_string_lossy()
            .to_string();
        if let Some(hit) = store.get_cached_opened_file_by_client_or_local(
            &ws.p4client,
            &expected_client,
            &expected_local,
        )? {
            Some(hit)
        } else {
            let tk = norm_root.key(target_rel);
            store
                .list_cached_opened_files(Some(&ws.p4client))?
                .into_iter()
                .find(|f| {
                    norm_root
                        .normalized_rel_for_opened(ws, f)
                        .map(|r| norm_root.key(&r) == tk)
                        .unwrap_or(false)
                })
        }
    } else {
        None
    };

    let rel_path = if let Some(rp) = norm_rel_opt {
        rp
    } else if let Some(ref o) = opened_meta {
        norm_root.normalized_rel_for_opened(ws, o).unwrap_or_else(|| {
            derive_rel_path(
                ws,
                &o.depot_path,
                o.client_file.as_deref(),
                o.local_path.as_deref(),
            )
        })
    } else if let Some(dp) = depot_opt {
        let derived = derive_rel_path(ws, dp, None, None);
        norm_root.normalize(Path::new(&derived)).unwrap_or(derived)
    } else {
        return Err(anyhow!("unable to resolve workspace-relative path"));
    };

    let depot_path = depot_opt
        .map(str::to_string)
        .or_else(|| opened_meta.as_ref().map(|o| o.depot_path.clone()))
        .unwrap_or_default();

    let disk_path = resolve_local_disk_path(
        ws,
        &rel_path,
        opened_meta.as_ref().and_then(|o| o.local_path.as_deref()),
    );
    let ftype = opened_meta.as_ref().map(|o| o.file_type.as_str());
    let now = now_ms();

    let effective_single_turn_id = if let Some(tid) = since_turn_id {
        Some(tid)
    } else if let Some(fid) = from_turn_id {
        if to_turn_id == Some(fid) {
            Some(fid)
        } else {
            None
        }
    } else {
        None
    };

    let (baseline, after, diff_basis, basis_label) = if since_marker {
        marker::resolve_marker_file_diff_states(
            store,
            runner,
            ws,
            &norm_root,
            &rel_path,
            &disk_path,
            opened_meta.as_ref(),
            ftype,
            now,
        )?
    } else if let Some(from_id) =
        from_turn_id.filter(|_| effective_single_turn_id.is_none())
    {
        let from_rec = store
            .get_turn_by_id(from_id)?
            .ok_or_else(|| anyhow!("turn #{from_id} not found"))?;
        let to_rec = match to_turn_id {
            Some(tid) => store
                .get_turn_by_id(tid)?
                .ok_or_else(|| anyhow!("turn #{tid} not found"))?,
            None => store
                .list_turns(
                    Some(&from_rec.terminal_id),
                    from_rec.workspace_id.as_deref().or(Some(&ws.id)),
                    1,
                )?
                .into_iter()
                .next()
                .unwrap_or_else(|| from_rec.clone()),
        };
        let (start_turn, end_turn) = order_turn_pair(from_rec, to_rec);
        let span_term = effective_span_terminal(&start_turn, &end_turn, None);
        let span_turns = collect_span_turns(
            store,
            &start_turn,
            &end_turn,
            span_term,
            Some(&ws.id),
        )?;
        let span_ids: Vec<i64> = span_turns.iter().map(|t| t.id).collect();
        let turn_meta_by_id: HashMap<i64, (usize, i64)> = span_turns
            .iter()
            .enumerate()
            .map(|(idx, t)| (t.id, (idx, t.started_at_ms)))
            .collect();
        let is_win = is_windows_path(&ws.root_path);
        let target_key = norm_root.key(&rel_path);

        let is_latest_for_ws = store
            .list_turns(None, Some(&ws.id), 1)?
            .first()
            .map(|t| t.id == end_turn.id)
            .unwrap_or(true);
        let end_is_live = end_turn.status == "working" || end_turn.status == "blocked";
        let use_live_disk = end_is_live || is_latest_for_ws;
        let range_cutoff = if use_live_disk {
            now
        } else {
            end_turn.ended_at_ms.unwrap_or(now)
        };

        // Batched SQL lookups (zero per-turn loops, zero diff_lines_json reads!)
        let mut all_baselines = store.list_turn_baselines_for_turns(&span_ids)?;
        all_baselines.sort_by_key(|b| {
            turn_meta_by_id
                .get(&b.turn_id)
                .map(|(idx, _)| *idx)
                .unwrap_or(usize::MAX)
        });
        let start_baseline = all_baselines
            .iter()
            .find(|b| b.turn_id == start_turn.id && norm_root.key(&b.rel_path) == target_key);
        let later_baseline = all_baselines
            .iter()
            .find(|b| b.turn_id != start_turn.id && norm_root.key(&b.rel_path) == target_key)
            .and_then(|b| {
                turn_meta_by_id
                    .get(&b.turn_id)
                    .map(|&(order, started_ms)| (b, started_ms, order))
            });

        let mut all_span_changes =
            store.list_turn_file_changes_meta_for_turns(&span_ids, Some(&ws.id))?;
        all_span_changes.sort_by_key(|fc| {
            turn_meta_by_id
                .get(&fc.turn_id)
                .map(|(idx, _)| *idx)
                .unwrap_or(usize::MAX)
        });
        let matching_fcs: Vec<&TurnFileChangeRecord> = all_span_changes
            .iter()
            .filter(|fc| norm_root.key(&fc.rel_path) == target_key)
            .collect();
        let earliest_fc = matching_fcs.first().copied().and_then(|fc| {
            turn_meta_by_id
                .get(&fc.turn_id)
                .map(|&(order, started_ms)| (fc, started_ms, order))
        });

        let prior_rev = store.latest_file_revision_at_or_before_ci(
            &ws.id,
            &rel_path,
            start_turn.started_at_ms,
            is_win,
        )?;
        let range_revs = store.list_file_revisions_for_path_in_range_ci(
            &ws.id,
            &rel_path,
            start_turn.started_at_ms,
            range_cutoff,
            is_win,
        )?;
        let mut first_rev_ms: Option<i64> = None;
        let mut hook_pre: Option<&FileRevisionRecord> = None;
        let mut latest_in_range_rev: Option<&FileRevisionRecord> = None;
        for r in &range_revs {
            first_rev_ms = Some(first_rev_ms.map_or(r.observed_at_ms, |m| m.min(r.observed_at_ms)));
            if r.source == "hook_pre" {
                match hook_pre {
                    None => hook_pre = Some(r),
                    Some(prev) => {
                        if let Some(tid) = span_term {
                            if prev.terminal_id.as_deref() != Some(tid)
                                && r.terminal_id.as_deref() == Some(tid)
                                && r.observed_at_ms <= prev.observed_at_ms
                            {
                                hook_pre = Some(r);
                            }
                        }
                    }
                }
            }
            latest_in_range_rev = Some(r);
        }

        let base = resolve_range_file_baseline(
            store,
            runner,
            ws,
            &rel_path,
            opened_meta.as_ref(),
            start_baseline,
            prior_rev.as_ref(),
            later_baseline,
            hook_pre,
            earliest_fc,
            first_rev_ms,
            now,
        )?;

        let aft = if use_live_disk {
            read_live_after_state(&disk_path, ftype)?
        } else if let Some(rev) = latest_in_range_rev {
            after_state_from_revision_lazy(Some(rev), Some(&base))
        } else if let Some(fc) = matching_fcs.last().copied() {
            after_state_from_turn_file_change(fc)
        } else if let Some(rev) = prior_rev.as_ref() {
            after_state_from_revision_lazy(Some(rev), Some(&base))
        } else {
            after_state_from_revision_lazy(None, Some(&base))
        };

        let label = if start_turn.id == end_turn.id {
            format!("Turn #{} ({})", start_turn.logical_turn, base.source)
        } else {
            format!(
                "Turns #{}–#{} ({})",
                start_turn.logical_turn, end_turn.logical_turn, base.source
            )
        };
        let basis_kind = if start_turn.id == end_turn.id {
            "turn".to_string()
        } else {
            "turn_range".to_string()
        };
        (base, aft, basis_kind, label)
    } else if let Some(turn_id) = effective_single_turn_id {
        let turn = store
            .get_turn_by_id(turn_id)?
            .ok_or_else(|| anyhow!("turn #{turn_id} not found"))?;

        let latest_for_term = store
            .list_turns(Some(&turn.terminal_id), turn.workspace_id.as_deref(), 1)?
            .into_iter()
            .next();
        let is_latest = latest_for_term
            .as_ref()
            .map(|t| t.id == turn.id)
            .unwrap_or(true);
        let turn_is_live = turn.status == "working" || turn.status == "blocked";

        // O(1) materialized fast-path for frozen historical turns!
        if !turn_is_live && !is_latest && turn.materialized_at_ms.is_some() {
            let is_win = is_windows_path(&ws.root_path);
            if let Some(rec) = store.get_turn_file_change(turn.id, &ws.id, &rel_path, is_win)? {
                let label = format!("Turn #{} ({})", turn.logical_turn, rec.baseline_source);
                if rec.is_binary {
                    let ft = if rec.file_type.is_empty() {
                        "binary".to_string()
                    } else {
                        rec.file_type
                    };
                    return Ok(FileDiffResult {
                        workspace_id: ws.id.clone(),
                        workspace_name: ws.name.clone(),
                        p4client: ws.p4client.clone(),
                        depot_path: rec.depot_path.unwrap_or(depot_path),
                        rel_path: rec.rel_path,
                        change: rec.cl_number,
                        action: rec.action,
                        file_type: ft.clone(),
                        have_rev: opened_meta.as_ref().and_then(|o| o.have_rev),
                        head_rev: opened_meta.as_ref().and_then(|o| o.head_rev),
                        exclusive: opened_meta.as_ref().is_some_and(|o| o.exclusive),
                        our_lock: opened_meta.as_ref().is_some_and(|o| o.our_lock),
                        other_lock: opened_meta.as_ref().is_some_and(|o| o.other_lock),
                        is_binary: true,
                        added: 0,
                        deleted: 0,
                        truncated: false,
                        note: rec
                            .diff_note
                            .or_else(|| Some(format!("Binary or >1 MiB file ({ft}) · {label}"))),
                        lines: Vec::new(),
                        diff_basis: Some("turn".to_string()),
                        basis_label: Some(label),
                    });
                }
                if let Some(ref json_lines) = rec.diff_lines_json {
                    if let Ok(mut cached_lines) = serde_json::from_str::<Vec<String>>(json_lines) {
                        let covers_limit =
                            !rec.diff_truncated || (limit > 0 && cached_lines.len() >= limit);
                        if covers_limit {
                            let mut truncated = rec.diff_truncated;
                            let mut note = rec.diff_note;
                            if limit > 0 && cached_lines.len() > limit {
                                let orig = cached_lines.len();
                                cached_lines.truncate(limit);
                                truncated = true;
                                note = Some(format!("Showing first {limit} of {orig} diff lines"));
                            }
                            return Ok(FileDiffResult {
                                workspace_id: ws.id.clone(),
                                workspace_name: ws.name.clone(),
                                p4client: ws.p4client.clone(),
                                depot_path: rec.depot_path.unwrap_or(depot_path),
                                rel_path: rec.rel_path,
                                change: rec.cl_number,
                                action: rec.action,
                                file_type: if rec.file_type.is_empty() {
                                    "text".to_string()
                                } else {
                                    rec.file_type
                                },
                                have_rev: opened_meta.as_ref().and_then(|o| o.have_rev),
                                head_rev: opened_meta.as_ref().and_then(|o| o.head_rev),
                                exclusive: opened_meta.as_ref().is_some_and(|o| o.exclusive),
                                our_lock: opened_meta.as_ref().is_some_and(|o| o.our_lock),
                                other_lock: opened_meta.as_ref().is_some_and(|o| o.other_lock),
                                is_binary: false,
                                added: rec.added,
                                deleted: rec.deleted,
                                truncated,
                                note,
                                lines: cached_lines,
                                diff_basis: Some("turn".to_string()),
                                basis_label: Some(label),
                            });
                        }
                    }
                }
            }
        }

        let base = resolve_baseline_for_turn_single(
            store,
            runner,
            ws,
            &turn,
            &rel_path,
            opened_meta.as_ref(),
            now,
            false,
        )?;

        let aft = if turn_is_live || is_latest {
            read_live_after_state(&disk_path, ftype)?
        } else {
            read_revision_after_state_lazy(
                store,
                ws,
                &rel_path,
                turn.ended_at_ms.unwrap_or(now),
                Some(&base),
            )?
        };
        let label = format!("Turn #{} ({})", turn.logical_turn, base.source);
        (base, aft, "turn".to_string(), label)
    } else if let Some(ms) = since_ms {
        let tk = norm_root.key(&rel_path);
        let base = resolve_baseline_for_since_ms(
            store,
            runner,
            ws,
            ms,
            &rel_path,
            &tk,
            opened_meta.as_ref(),
            None,
            None,
            now,
        )?;
        let aft = read_live_after_state(&disk_path, ftype)?;
        let label = format!("Since {} ({})", format_epoch_ms_label(ms), base.source);
        (base, aft, "window".to_string(), label)
    } else {
        let base = if let Some(ref o) = opened_meta {
            resolve_p4_have_baseline(store, runner, ws, &rel_path, o, now, false)?.unwrap_or(
                ResolvedBaseline {
                    sha: None,
                    text: Some(String::new()),
                    existed: false,
                    is_binary: false,
                    source: "new_file".to_string(),
                    mtime_ms: None,
                    byte_len: Some(0),
                },
            )
        } else {
            ResolvedBaseline {
                sha: None,
                text: Some(String::new()),
                existed: false,
                is_binary: false,
                source: "new_file".to_string(),
                mtime_ms: None,
                byte_len: Some(0),
            }
        };
        let aft = read_live_after_state(&disk_path, ftype)?;
        let label = format!("Local file ({})", base.source);
        (base, aft, "unopened".to_string(), label)
    };

    let is_binary = baseline.is_binary || after.is_binary;
    let action = infer_action(opened_meta.as_ref(), baseline.existed, after.existed);
    let change = opened_meta
        .as_ref()
        .map(|o| o.cl_number.clone())
        .unwrap_or_default();
    let file_type = opened_meta
        .as_ref()
        .map(|o| o.file_type.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if is_binary {
                "binary".to_string()
            } else {
                "text".to_string()
            }
        });

    if is_binary {
        return Ok(FileDiffResult {
            workspace_id: ws.id.clone(),
            workspace_name: ws.name.clone(),
            p4client: ws.p4client.clone(),
            depot_path,
            rel_path,
            change,
            action,
            file_type: file_type.clone(),
            have_rev: opened_meta.as_ref().and_then(|o| o.have_rev),
            head_rev: opened_meta.as_ref().and_then(|o| o.head_rev),
            exclusive: opened_meta.as_ref().is_some_and(|o| o.exclusive),
            our_lock: opened_meta.as_ref().is_some_and(|o| o.our_lock),
            other_lock: opened_meta.as_ref().is_some_and(|o| o.other_lock),
            is_binary: true,
            added: 0,
            deleted: 0,
            truncated: false,
            note: Some(format!("Binary or >1 MiB file ({file_type}) · {basis_label}")),
            lines: Vec::new(),
            diff_basis: Some(diff_basis),
            basis_label: Some(basis_label),
        });
    }

    // Fast unchanged short-circuit before fetching content_blobs or running Myers diff
    if baseline.existed == after.existed
        && baseline.sha.is_some()
        && baseline.sha == after.sha
    {
        return Ok(FileDiffResult {
            workspace_id: ws.id.clone(),
            workspace_name: ws.name.clone(),
            p4client: ws.p4client.clone(),
            depot_path,
            rel_path,
            change,
            action,
            file_type,
            have_rev: opened_meta.as_ref().and_then(|o| o.have_rev),
            head_rev: opened_meta.as_ref().and_then(|o| o.head_rev),
            exclusive: opened_meta.as_ref().is_some_and(|o| o.exclusive),
            our_lock: opened_meta.as_ref().is_some_and(|o| o.our_lock),
            other_lock: opened_meta.as_ref().is_some_and(|o| o.other_lock),
            is_binary: false,
            added: 0,
            deleted: 0,
            truncated: false,
            note: Some(format!("No content changes ({basis_label})")),
            lines: Vec::new(),
            diff_basis: Some(diff_basis),
            basis_label: Some(basis_label),
        });
    }

    let mut old_buf: Option<String> = None;
    let mut new_buf: Option<String> = None;
    let old_text = ensure_baseline_text(store, &baseline, &mut old_buf)?;
    let new_text = ensure_after_text(store, &after, &mut new_buf)?;
    let unified = diff::compute_unified_diff(old_text, new_text, 3);
    let total = unified.lines.len();
    let truncated = limit > 0 && total > limit;
    let final_lines: Vec<String> = if truncated {
        unified
            .lines
            .into_iter()
            .take(limit)
            .map(|l| sanitize_diff_line(&l))
            .collect()
    } else {
        unified
            .lines
            .into_iter()
            .map(|l| sanitize_diff_line(&l))
            .collect()
    };

    let note = if truncated {
        Some(format!("Showing first {limit} of {total} diff lines"))
    } else if final_lines.is_empty() {
        Some(format!("No content changes ({basis_label})"))
    } else {
        None
    };

    Ok(FileDiffResult {
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        p4client: ws.p4client.clone(),
        depot_path,
        rel_path,
        change,
        action,
        file_type,
        have_rev: opened_meta.as_ref().and_then(|o| o.have_rev),
        head_rev: opened_meta.as_ref().and_then(|o| o.head_rev),
        exclusive: opened_meta.as_ref().is_some_and(|o| o.exclusive),
        our_lock: opened_meta.as_ref().is_some_and(|o| o.our_lock),
        other_lock: opened_meta.as_ref().is_some_and(|o| o.other_lock),
        is_binary: false,
        added: unified.added,
        deleted: unified.deleted,
        truncated,
        note,
        lines: final_lines,
        diff_basis: Some(diff_basis),
        basis_label: Some(basis_label),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_ignore_patterns;
    use crate::p4::models::OpenedFile;
    use crate::p4::MockP4Runner;

    fn make_ws(root: &str) -> WorkspaceRecord {
        WorkspaceRecord {
            id: "ws-1".into(),
            name: "worker-1".into(),
            root_path: root.into(),
            p4client: "client_1".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2026-12-31T00:00:00Z".into(),
        }
    }

    fn make_opened(
        ws: &WorkspaceRecord,
        rel: &str,
        action: &str,
        file_type: &str,
        have_rev: Option<i64>,
    ) -> OpenedFile {
        OpenedFile {
            depot_file: format!("//depot/Game/{rel}"),
            client_file: Some(format!("//{}/{rel}", ws.p4client)),
            local_path: Some(Path::new(&ws.root_path).join(rel).to_string_lossy().to_string()),
            rev: have_rev,
            have_rev,
            head_rev: have_rev,
            action: action.into(),
            change: "100".into(),
            file_type: file_type.into(),
            user: "alex".into(),
            client: ws.p4client.clone(),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            other_opens: vec![],
        }
    }

    #[test]
    fn test_normalize_rel_path_posix_and_windows() {
        let dir = tempfile::tempdir().unwrap();
        let ws_posix = make_ws(&dir.path().to_string_lossy());

        let src_dir = dir.path().join("Source");
        fs::create_dir_all(&src_dir).unwrap();
        let existing_file = src_dir.join("Player.cpp");
        fs::write(&existing_file, "int x = 1;\n").unwrap();

        // Absolute existing & non-existing inside POSIX root
        assert_eq!(
            normalize_rel_path(&ws_posix, &existing_file).as_deref(),
            Some("Source/Player.cpp")
        );
        assert_eq!(
            normalize_rel_path(&ws_posix, &src_dir.join("NewFile.h")).as_deref(),
            Some("Source/NewFile.h")
        );
        // Relative with ./ and internal ..
        assert_eq!(
            normalize_rel_path(&ws_posix, Path::new("./Source/Sub/../Player.cpp")).as_deref(),
            Some("Source/Player.cpp")
        );
        // Escaping root rejected
        assert!(normalize_rel_path(&ws_posix, Path::new("../outside.cpp")).is_none());
        assert!(normalize_rel_path(&ws_posix, Path::new("Source/../../outside.cpp")).is_none());
        assert!(normalize_rel_path(&ws_posix, dir.path()).is_none());
        assert!(normalize_rel_path(&ws_posix, Path::new("/etc/passwd")).is_none());

        // Windows root case-insensitive prefix & slash normalization
        let ws_win = make_ws(r"C:\Work\Game");
        assert_eq!(
            normalize_rel_path(&ws_win, Path::new(r"c:/work/game/Source\Player.cpp")).as_deref(),
            Some("Source/Player.cpp")
        );
        assert_eq!(
            normalize_rel_path(&ws_win, Path::new(r"C:\Work\Game\Source\..\Config\App.ini"))
                .as_deref(),
            Some("Config/App.ini")
        );
        assert_eq!(
            normalize_rel_path(&ws_win, Path::new(r".\Source\Main.cpp")).as_deref(),
            Some("Source/Main.cpp")
        );
        assert!(normalize_rel_path(&ws_win, Path::new(r"C:\Work\Game2\Player.cpp")).is_none());
        assert!(normalize_rel_path(&ws_win, Path::new(r"D:\Work\Game\Player.cpp")).is_none());
        assert!(normalize_rel_path(&ws_win, Path::new(r"C:\Work\Game\..\Other\X.cpp")).is_none());
        assert!(normalize_rel_path(&ws_win, Path::new("/unix/abs/file.cpp")).is_none());
    }

    #[test]
    fn test_snapshot_workspace_files_fast_path_delete_and_ignore() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let src_file = dir.path().join("Source/Player.cpp");
        let tmp_file = dir.path().join("Intermediate/Build.obj");
        fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        fs::create_dir_all(tmp_file.parent().unwrap()).unwrap();
        fs::write(&src_file, "line1\n").unwrap();
        fs::write(&tmp_file, "ignored obj").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Player.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Intermediate/Build.obj", "add", "text", None),
                ],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        let first = snapshot_workspace_files(&store, &ws, &ignores, None, None, "poll", 1_000)
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].rel_path, "Source/Player.cpp");
        assert!(first[0].existed);
        let first_id = first[0].id;

        // Second snapshot with unchanged mtime & size hits fast-path and reuses exact revision ID
        let second = snapshot_workspace_files(&store, &ws, &ignores, None, None, "poll", 2_000)
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, first_id);

        // Delete file -> records existed = false once
        fs::remove_file(&src_file).unwrap();
        let third = snapshot_workspace_files(&store, &ws, &ignores, None, None, "poll", 3_000)
            .unwrap();
        assert_eq!(third.len(), 1);
        assert!(!third[0].existed);
        assert!(third[0].blob_sha.is_none());
        let deleted_id = third[0].id;
        assert_ne!(deleted_id, first_id);

        // Repeated snapshot while still deleted does not insert duplicate row
        let fourth = snapshot_workspace_files(&store, &ws, &ignores, None, None, "poll", 4_000)
            .unwrap();
        assert_eq!(fourth.len(), 1);
        assert_eq!(fourth[0].id, deleted_id);
    }

    #[test]
    fn test_turn_delta_excludes_prior_cl_edits_and_supports_historical_step() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let player = dir.path().join("Source/Player.cpp");
        fs::create_dir_all(player.parent().unwrap()).unwrap();
        // Prior CL edit already on disk BEFORE turn 1 starts
        fs::write(&player, "line1\nprior_cl_edit\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[make_opened(&ws, "Source/Player.cpp", "edit", "text", Some(1))],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        let (t1, created) =
            record_turn_start(&store, &ws, &ignores, "t7", "claude", 1, 10_000).unwrap();
        assert!(created);

        // Agent edits Player.cpp during turn 1
        fs::write(&player, "line1\nprior_cl_edit\nturn1_line\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t7", "claude", 1, "done", 20_000).unwrap();

        let runner = MockP4Runner::default();
        let rep1 = build_recent_report_at(
            &store,
            &runner,
            Some(&ws),
            Some("t7"),
            "last-turn",
            None,
            48,
            25_000,
        )
        .unwrap();
        assert_eq!(rep1.files.len(), 1);
        assert_eq!(rep1.files[0].rel_path, "Source/Player.cpp");
        assert_eq!(rep1.files[0].added, 1);
        assert_eq!(rep1.files[0].deleted, 0);
        assert_eq!(rep1.files[0].baseline_source, "turn_start");

        // Turn-scoped unified diff only shows turn1_line, NOT prior_cl_edit
        let diff1 = compute_recent_file_diff(
            &store,
            &runner,
            &ws,
            Some("//depot/Game/Source/Player.cpp"),
            None,
            Some(t1.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(diff1.added, 1);
        assert_eq!(diff1.deleted, 0);
        assert!(diff1.lines.iter().any(|l| l == "+turn1_line"));
        assert!(!diff1.lines.iter().any(|l| l == "+prior_cl_edit"));

        // Start & finish turn 2 editing another line
        let (t2, _) = record_turn_start(&store, &ws, &ignores, "t7", "claude", 2, 30_000).unwrap();
        fs::write(&player, "line1\nprior_cl_edit\nturn1_line\nturn2_line\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t7", "claude", 2, "done", 40_000).unwrap();

        // Latest turn report shows ONLY turn2_line
        let rep2 = build_recent_report_at(
            &store,
            &runner,
            Some(&ws),
            Some("t7"),
            "last-turn",
            None,
            48,
            45_000,
        )
        .unwrap();
        assert_eq!(rep2.turn.as_ref().unwrap().id, t2.id);
        assert_eq!(rep2.available_turns.len(), 2);
        assert_eq!(rep2.files[0].added, 1);

        // Stepping back to historical turn 1 via explicit_turn_id shows ONLY turn 1's delta
        let hist = build_recent_report_at(
            &store,
            &runner,
            Some(&ws),
            Some("t7"),
            "last-turn",
            Some(t1.id),
            48,
            45_000,
        )
        .unwrap();
        assert_eq!(hist.turn.as_ref().unwrap().id, t1.id);
        assert_eq!(hist.files.len(), 1);
        assert_eq!(hist.files[0].added, 1);

        let hist_diff = compute_recent_file_diff(
            &store,
            &runner,
            &ws,
            None,
            Some("Source/Player.cpp"),
            Some(t1.id),
            None,
            1500,
        )
        .unwrap();
        assert!(hist_diff.lines.iter().any(|l| l == "+turn1_line"));
        assert!(!hist_diff.lines.iter().any(|l| l == "+turn2_line"));
    }

    #[test]
    fn test_blocked_turn_coalescing_preserves_pre_block_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let file = dir.path().join("Source/Combat.cpp");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "v0\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(2))],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        let (t1, created1) =
            record_turn_start(&store, &ws, &ignores, "t9", "claude", 1, 10_000).unwrap();
        assert!(created1);

        // Edit before approval block
        fs::write(&file, "v0\nbefore_block\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t9", "claude", 1, "blocked", 20_000).unwrap();

        // Resume within 60m coalesce window
        let (t1_resumed, created2) =
            record_turn_start(&store, &ws, &ignores, "t9", "claude", 2, 25_000).unwrap();
        assert!(!created2);
        assert_eq!(t1_resumed.id, t1.id);

        // Edit after resume
        fs::write(&file, "v0\nbefore_block\nafter_resume\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t9", "claude", 2, "done", 35_000).unwrap();

        let report = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t9"),
            "last-turn",
            None,
            48,
            40_000,
        )
        .unwrap();
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].added, 2); // Both before_block and after_resume preserved!
        assert_eq!(report.files[0].deleted, 0);
    }

    #[test]
    fn test_p4_have_baseline_caching_and_binary_oom_guard() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let text_file = dir.path().join("Source/Skill.cpp");
        let bin_file = dir.path().join("Content/Hero.uasset");
        let huge_file = dir.path().join("Source/Huge.txt");
        fs::create_dir_all(text_file.parent().unwrap()).unwrap();
        fs::create_dir_all(bin_file.parent().unwrap()).unwrap();
        fs::write(&text_file, "base_line\nnew_line\n").unwrap();
        fs::write(&bin_file, b"\x00\x01\x02\x03").unwrap();
        fs::write(&huge_file, vec![b'a'; (MAX_SNAPSHOT_BYTES + 16) as usize]).unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Skill.cpp", "edit", "text", Some(3)),
                    make_opened(&ws, "Content/Hero.uasset", "edit", "binary+l", Some(5)),
                    make_opened(&ws, "Source/Huge.txt", "edit", "text", Some(2)),
                ],
            )
            .unwrap();

        // Create turn WITHOUT snapshotting baselines (simulating mid-turn attach)
        let (turn, _) = store
            .begin_or_continue_turn("t5", "codex", Some(&ws.id), 1, 50_000, BLOCKED_COALESCE_MS)
            .unwrap();

        // Runner only mocks print for Skill.cpp#3; if Hero.uasset or Huge.txt ever called p4 print, it would fail!
        let runner = MockP4Runner::default()
            .with_response("print -q //depot/Game/Source/Skill.cpp#3", "base_line\n");

        let opened_all = store.list_cached_opened_files(Some(&ws.p4client)).unwrap();
        let skill_open = opened_all
            .iter()
            .find(|f| f.depot_path.ends_with("Skill.cpp"))
            .unwrap();
        let bin_open = opened_all
            .iter()
            .find(|f| f.depot_path.ends_with("Hero.uasset"))
            .unwrap();
        let huge_open = opened_all
            .iter()
            .find(|f| f.depot_path.ends_with("Huge.txt"))
            .unwrap();

        // 1. First resolution calls p4 print and caches in depot_rev_blobs
        let b1 = resolve_baseline_for_turn(
            &store,
            &runner,
            &ws,
            &turn,
            "Source/Skill.cpp",
            Some(skill_open),
        )
        .unwrap();
        assert_eq!(b1.source, "p4_have");
        assert_eq!(b1.text.as_deref(), Some("base_line\n"));

        // 2. Second resolution with empty runner succeeds strictly from SQLite depot_rev_blobs cache
        let empty_runner = MockP4Runner::default();
        let b1_cached = resolve_baseline_for_turn(
            &store,
            &empty_runner,
            &ws,
            &turn,
            "Source/Skill.cpp",
            Some(skill_open),
        )
        .unwrap();
        assert_eq!(b1_cached.source, "p4_have");
        assert_eq!(b1_cached.text.as_deref(), Some("base_line\n"));

        // 3. Binary filetype never calls p4 print and caches is_binary = true
        let b_bin = resolve_baseline_for_turn(
            &store,
            &empty_runner,
            &ws,
            &turn,
            "Content/Hero.uasset",
            Some(bin_open),
        )
        .unwrap();
        assert!(b_bin.is_binary);
        assert_eq!(b_bin.source, "p4_have");
        assert!(store
            .get_depot_rev_blob("//depot/Game/Content/Hero.uasset", 5)
            .unwrap()
            .unwrap()
            .is_binary);

        // 4. Oversized >1 MiB local file never calls p4 print (OOM guard) and caches is_binary = true
        let b_huge = resolve_baseline_for_turn(
            &store,
            &empty_runner,
            &ws,
            &turn,
            "Source/Huge.txt",
            Some(huge_open),
        )
        .unwrap();
        assert!(b_huge.is_binary);
        assert_eq!(b_huge.source, "p4_have");
    }

    #[test]
    fn test_record_hook_edit_tracks_unopened_file_with_exact_pre_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let unopened = dir.path().join("Notes/Scratch.md");
        fs::create_dir_all(unopened.parent().unwrap()).unwrap();
        fs::write(&unopened, "heading\nold_body\n").unwrap();

        let ignores = default_ignore_patterns();
        // Start turn before Scratch.md is opened or previously known
        let (turn, _) =
            record_turn_start(&store, &ws, &ignores, "t3", "claude", 1, 100_000).unwrap();

        // Pre-edit hook captures exact pre-edit baseline
        let pre = record_hook_edit(
            &store,
            &ws,
            &ignores,
            &unopened,
            "pre",
            Some("t3"),
            101_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(pre.source, "hook_pre");
        assert!(pre.existed);

        // Agent edits the unopened file
        fs::write(&unopened, "heading\nnew_body\nextra\n").unwrap();
        let post = record_hook_edit(
            &store,
            &ws,
            &ignores,
            &unopened,
            "post",
            Some("t3"),
            102_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(post.source, "hook_post");

        // Ignored file returns Ok(None)
        let ignored_path = dir.path().join("Saved/Debug.log");
        assert!(record_hook_edit(
            &store,
            &ws,
            &ignores,
            &ignored_path,
            "pre",
            Some("t3"),
            103_000
        )
        .unwrap()
        .is_none());

        let report = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t3"),
            "last-turn",
            None,
            48,
            105_000,
        )
        .unwrap();
        assert_eq!(report.turn.as_ref().unwrap().id, turn.id);
        assert!(report.turn.as_ref().unwrap().is_live);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].rel_path, "Notes/Scratch.md");
        assert!(!report.files[0].is_opened);
        assert_eq!(report.files[0].added, 2);
        assert_eq!(report.files[0].deleted, 1);

        let diff_res = compute_recent_file_diff(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Notes/Scratch.md"),
            Some(turn.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(diff_res.diff_basis.as_deref(), Some("turn"));
        assert!(diff_res.lines.iter().any(|l| l == "-old_body"));
        assert!(diff_res.lines.iter().any(|l| l == "+new_body"));
        assert!(diff_res.lines.iter().any(|l| l == "+extra"));
    }

    #[test]
    fn test_last_turn_falls_back_to_15m_window_when_no_turns_exist() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let report = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-none"),
            "last-turn",
            None,
            48,
            200_000,
        )
        .unwrap();
        assert_eq!(report.window, "last-turn");
        assert_eq!(report.effective_window, "15m");
        assert_eq!(
            report.fallback_note.as_deref(),
            Some("No turn signal yet — showing last 15m window")
        );
        assert!(report.turn.is_none());
    }

    #[test]
    fn test_rolling_window_since_ms_diff_and_multi_agent_hook_scoping() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let file_a = dir.path().join("Source/Alpha.cpp");
        let file_b = dir.path().join("Source/Beta.cpp");
        fs::create_dir_all(file_a.parent().unwrap()).unwrap();
        fs::write(&file_a, "alpha_v0\n").unwrap();
        fs::write(&file_b, "beta_v0\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Alpha.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/Beta.cpp", "edit", "text", Some(1)),
                ],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        // Baseline snapshot at t = 1_000_000
        snapshot_workspace_files(&store, &ws, &ignores, None, None, "tree_poll", 1_000_000)
            .unwrap();

        // Two agents start working concurrently in the same workspace
        record_turn_start(&store, &ws, &ignores, "tA", "claude", 1, 1_100_000).unwrap();
        record_turn_start(&store, &ws, &ignores, "tB", "codex", 1, 1_100_500).unwrap();

        // Agent A hooks Alpha.cpp; Agent B hooks Beta.cpp
        record_hook_edit(&store, &ws, &ignores, &file_a, "pre", Some("tA"), 1_101_000).unwrap();
        fs::write(&file_a, "alpha_v0\nalpha_v1\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &file_a, "post", Some("tA"), 1_102_000).unwrap();

        record_hook_edit(&store, &ws, &ignores, &file_b, "pre", Some("tB"), 1_103_000).unwrap();
        fs::write(&file_b, "beta_v0\nbeta_v1\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &file_b, "post", Some("tB"), 1_104_000).unwrap();

        let runner = MockP4Runner::default();
        // Agent A's recent report excludes Agent B's exclusively-hooked Beta.cpp
        let rep_a = build_recent_report_at(
            &store,
            &runner,
            Some(&ws),
            Some("tA"),
            "live",
            None,
            48,
            1_110_000,
        )
        .unwrap();
        assert_eq!(rep_a.files.len(), 1);
        assert_eq!(rep_a.files[0].rel_path, "Source/Alpha.cpp");

        // Rolling 5m window (since 1_110_000 - 300_000 = 810_000) shows both Alpha and Beta
        let rep_5m = build_recent_report_at(
            &store,
            &runner,
            Some(&ws),
            None,
            "5m",
            None,
            48,
            1_110_000,
        )
        .unwrap();
        assert_eq!(rep_5m.effective_window, "5m");
        assert_eq!(rep_5m.files.len(), 2);

        // Diff with --since-ms compares against prior_rev at 1_000_000
        let diff_ms = compute_recent_file_diff(
            &store,
            &runner,
            &ws,
            Some("//depot/Game/Source/Alpha.cpp"),
            None,
            None,
            Some(1_050_000),
            1500,
        )
        .unwrap();
        assert_eq!(diff_ms.diff_basis.as_deref(), Some("window"));
        assert_eq!(diff_ms.added, 1);
        assert!(diff_ms.lines.iter().any(|l| l == "+alpha_v1"));
    }

    #[test]
    fn test_post_turn_baseline_compaction_done_vs_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let untouched = dir.path().join("Source/Untouched.cpp");
        let edited = dir.path().join("Source/Edited.cpp");
        let resumed_edit = dir.path().join("Source/ResumedEdit.cpp");
        fs::create_dir_all(untouched.parent().unwrap()).unwrap();
        fs::write(&untouched, "int untouched = 1;\n").unwrap();
        fs::write(&edited, "int edited = 1;\n").unwrap();
        fs::write(&resumed_edit, "int resumed = 1;\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Untouched.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/Edited.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/ResumedEdit.cpp", "edit", "text", Some(1)),
                ],
            )
            .unwrap();

        let ignores = default_ignore_patterns();

        // Turn 1: edits Edited.cpp, pauses as blocked -> ALL 3 baselines must remain intact!
        let (t1, _) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, 10_000).unwrap();
        assert_eq!(store.list_turn_baselines(t1.id).unwrap().len(), 3);

        fs::write(&edited, "int edited = 2;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "blocked", 20_000).unwrap();
        assert_eq!(
            store.list_turn_baselines(t1.id).unwrap().len(),
            3,
            "blocked turn must preserve all baselines until resumed and finished"
        );

        // Resume Turn 1, also edit ResumedEdit.cpp, leave Untouched.cpp untouched, finish with "done"
        let (t1_resumed, created) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 2, 25_000).unwrap();
        assert!(!created);
        assert_eq!(t1_resumed.id, t1.id);

        fs::write(&resumed_edit, "int resumed = 2;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 2, "done", 35_000).unwrap();

        // Untouched.cpp baseline compacted away; Edited.cpp and ResumedEdit.cpp baselines preserved
        let kept_baselines = store.list_turn_baselines(t1.id).unwrap();
        let kept_paths: Vec<&str> = kept_baselines.iter().map(|b| b.rel_path.as_str()).collect();
        assert_eq!(kept_paths.len(), 2);
        assert!(kept_paths.contains(&"Source/Edited.cpp"));
        assert!(kept_paths.contains(&"Source/ResumedEdit.cpp"));
        assert!(!kept_paths.contains(&"Source/Untouched.cpp"));

        // Verify untouched baseline blob can now be GC'd once revisions are aged out
        let untouched_sha = store.put_content_blob(b"int untouched = 1;\n").unwrap();
        // Force-prune old revisions while keeping turn 1 (simulate TTL > rev age or manual check)
        // Here we verify the report still accurately sees 2 edited files and 0 false positives
        let report = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            40_000,
        )
        .unwrap();
        assert_eq!(report.files.len(), 2);
        assert!(report.files.iter().all(|f| f.rel_path != "Source/Untouched.cpp"));
        // And verify no turn_file_baselines row references untouched_sha
        assert!(kept_baselines
            .iter()
            .all(|b| b.baseline_sha.as_deref() != Some(untouched_sha.as_str())));
    }

    #[test]
    fn test_snapshot_content_identical_mtime_bump_and_noop_hook_dedup() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let src_file = dir.path().join("Source/Stable.cpp");
        fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        fs::write(&src_file, "int stable = 42;\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[make_opened(&ws, "Source/Stable.cpp", "edit", "text", Some(1))],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        let first =
            snapshot_workspace_files(&store, &ws, &ignores, None, None, "tree_poll", 10_000)
                .unwrap();
        assert_eq!(first.len(), 1);
        let first_id = first[0].id;
        let first_mtime = first[0].mtime_ms;

        // Bump mtime without changing content
        let bumped_time = SystemTime::now() + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&src_file)
            .unwrap()
            .set_modified(bumped_time)
            .unwrap();

        let second =
            snapshot_workspace_files(&store, &ws, &ignores, None, None, "tree_poll", 20_000)
                .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].id, first_id,
            "content-identical mtime bump must reuse existing revision row in place"
        );
        assert_ne!(second[0].mtime_ms, first_mtime);

        let all_revs = store.list_recent_file_revisions(&ws.id, 0, None).unwrap();
        assert_eq!(all_revs.len(), 1, "expected 0 new file_revisions rows on mtime-only bump");
        assert_eq!(all_revs[0].mtime_ms, second[0].mtime_ms);

        // Now test hook dedup: pre -> repeated identical pre -> no-op post -> real edit -> post
        let (turn, _) =
            record_turn_start(&store, &ws, &ignores, "t4", "claude", 1, 30_000).unwrap();

        let pre1 =
            record_hook_edit(&store, &ws, &ignores, &src_file, "pre", Some("t4"), 31_000)
                .unwrap()
                .unwrap();
        assert_eq!(pre1.source, "hook_pre");

        // Repeated identical hook_pre does not insert a duplicate row and ensures baseline exists
        let pre2 =
            record_hook_edit(&store, &ws, &ignores, &src_file, "pre", Some("t4"), 32_000)
                .unwrap()
                .unwrap();
        assert_eq!(pre2.id, pre1.id);
        assert!(store
            .list_turn_baselines(turn.id)
            .unwrap()
            .iter()
            .any(|b| b.rel_path == "Source/Stable.cpp"));

        // No-op hook_post (content unchanged since pre1 from same terminal) skips inserting duplicate row
        let noop_post =
            record_hook_edit(&store, &ws, &ignores, &src_file, "post", Some("t4"), 33_000)
                .unwrap()
                .unwrap();
        assert_eq!(noop_post.id, pre1.id);

        let revs_before_edit = store.list_recent_file_revisions(&ws.id, 0, None).unwrap();
        assert_eq!(
            revs_before_edit.len(),
            2,
            "expected only initial tree_poll + single hook_pre before real edit"
        );

        // Real edit -> hook_post inserts new row, repeated post dedups
        fs::write(&src_file, "int stable = 99;\n").unwrap();
        let real_post =
            record_hook_edit(&store, &ws, &ignores, &src_file, "post", Some("t4"), 34_000)
                .unwrap()
                .unwrap();
        assert_eq!(real_post.source, "hook_post");
        assert_ne!(real_post.id, pre1.id);

        let dup_post =
            record_hook_edit(&store, &ws, &ignores, &src_file, "post", Some("t4"), 35_000)
                .unwrap()
                .unwrap();
        assert_eq!(dup_post.id, real_post.id);
    }

    #[test]
    fn test_record_hook_edit_inplace_same_size_binary_edit_not_deduped() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let bin_file = dir.path().join("Content/Hero.uasset");
        fs::create_dir_all(bin_file.parent().unwrap()).unwrap();
        fs::write(&bin_file, b"\x00\x01\x02\x03\x04\x05\x06\x07").unwrap();
        let t1 = SystemTime::now() - Duration::from_secs(30);
        fs::OpenOptions::new()
            .write(true)
            .open(&bin_file)
            .unwrap()
            .set_modified(t1)
            .unwrap();

        let ignores = default_ignore_patterns();
        record_turn_start(&store, &ws, &ignores, "t-bin", "claude", 1, 100_000).unwrap();

        let pre = record_hook_edit(&store, &ws, &ignores, &bin_file, "pre", Some("t-bin"), 101_000)
            .unwrap()
            .unwrap();
        assert_eq!(pre.source, "hook_pre");
        assert!(pre.is_binary);
        assert_eq!(pre.byte_len, 8);

        // Overwrite in place with identical byte_len (8 bytes) and newer mtime
        fs::write(&bin_file, b"\x00\xFF\xFE\xFD\xFC\xFB\xFA\x07").unwrap();
        let t2 = t1 + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&bin_file)
            .unwrap()
            .set_modified(t2)
            .unwrap();

        let post =
            record_hook_edit(&store, &ws, &ignores, &bin_file, "post", Some("t-bin"), 102_000)
                .unwrap()
                .unwrap();
        assert_eq!(post.source, "hook_post");
        assert!(post.is_binary);
        assert_eq!(post.byte_len, pre.byte_len);
        assert_ne!(
            post.id, pre.id,
            "same-size in-place binary edit with newer mtime must NOT be deduplicated"
        );
        assert!(post.mtime_ms > pre.mtime_ms);

        // Repeated identical post with same mtime DOES deduplicate
        let post_dup =
            record_hook_edit(&store, &ws, &ignores, &bin_file, "post", Some("t-bin"), 103_000)
                .unwrap()
                .unwrap();
        assert_eq!(post_dup.id, post.id);

        // Another same-size binary edit before next hook_pre also records a fresh hook_pre revision
        let pre_initial =
            record_hook_edit(&store, &ws, &ignores, &bin_file, "pre", Some("t-bin"), 104_000)
                .unwrap()
                .unwrap();
        assert_eq!(pre_initial.source, "hook_pre");
        assert_ne!(pre_initial.id, post.id);

        fs::write(&bin_file, b"\x00\xAA\xBB\xCC\xDD\xEE\xFF\x07").unwrap();
        let t3 = t2 + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&bin_file)
            .unwrap()
            .set_modified(t3)
            .unwrap();
        let pre_after_edit =
            record_hook_edit(&store, &ws, &ignores, &bin_file, "pre", Some("t-bin"), 105_000)
                .unwrap()
                .unwrap();
        assert_eq!(pre_after_edit.source, "hook_pre");
        assert_ne!(
            pre_after_edit.id, pre_initial.id,
            "hook_pre after same-size binary edit with newer mtime must NOT be deduplicated"
        );
    }

    #[test]
    fn test_post_turn_baseline_compaction_edge_cases() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let deleted_path = dir.path().join("Source/Deleted.cpp");
        let reverted_path = dir.path().join("Source/Reverted.cpp");
        let text_to_bin_path = dir.path().join("Source/TextToBin.dat");
        let untouched_bin_path = dir.path().join("Content/Untouched.bin");
        fs::create_dir_all(deleted_path.parent().unwrap()).unwrap();
        fs::create_dir_all(untouched_bin_path.parent().unwrap()).unwrap();

        fs::write(&deleted_path, "int gone = 1;\n").unwrap();
        fs::write(&reverted_path, "int orig = 1;\n").unwrap();
        fs::write(&text_to_bin_path, "plain text before replacement\n").unwrap();
        fs::write(&untouched_bin_path, b"\x00\x01\x02BIN_UNTOUCHED").unwrap();

        // Set older mtime (60s before turn start) on Untouched.bin so it is cleanly < turn.started_at_ms
        let now_sys = SystemTime::now();
        let older_sys = now_sys - Duration::from_secs(60);
        let turn_start_ms = now_sys
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        fs::OpenOptions::new()
            .write(true)
            .open(&untouched_bin_path)
            .unwrap()
            .set_modified(older_sys)
            .unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Deleted.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/Reverted.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/TextToBin.dat", "edit", "text", Some(1)),
                    make_opened(&ws, "Content/Untouched.bin", "edit", "binary", Some(1)),
                ],
            )
            .unwrap();

        let ignores = default_ignore_patterns();
        let (turn, _) =
            record_turn_start(&store, &ws, &ignores, "t-edge", "claude", 1, turn_start_ms).unwrap();
        assert_eq!(store.list_turn_baselines(turn.id).unwrap().len(), 4);

        // 1. Delete Deleted.cpp
        fs::remove_file(&deleted_path).unwrap();

        // 2. Edit and revert Reverted.cpp back to original content
        fs::write(&reverted_path, "int temp = 2;\n").unwrap();
        fs::write(&reverted_path, "int orig = 1;\n").unwrap();

        // 3. Replace text file TextToBin.dat with binary bytes AND set its mtime OLDER than turn_start_ms
        fs::write(&text_to_bin_path, b"\x00\x01\x02BINARY_REPLACEMENT").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&text_to_bin_path)
            .unwrap()
            .set_modified(older_sys)
            .unwrap();

        // 4. Leave Content/Untouched.bin completely untouched (mtime < turn_start_ms)

        record_turn_end(
            &store,
            &ws,
            &ignores,
            "t-edge",
            "claude",
            1,
            "done",
            turn_start_ms + 5_000,
        )
        .unwrap();

        let kept = store.list_turn_baselines(turn.id).unwrap();
        let kept_paths: Vec<&str> = kept.iter().map(|b| b.rel_path.as_str()).collect();
        assert_eq!(
            kept_paths.len(),
            2,
            "expected only Deleted.cpp and TextToBin.dat baselines kept, got: {:?}",
            kept_paths
        );
        assert!(
            kept_paths.contains(&"Source/Deleted.cpp"),
            "deleted file baseline must be kept"
        );
        assert!(
            kept_paths.contains(&"Source/TextToBin.dat"),
            "text->binary replacement with older mtime must keep its text baseline"
        );
        assert!(
            !kept_paths.contains(&"Source/Reverted.cpp"),
            "reverted file baseline should be compacted"
        );
        assert!(
            !kept_paths.contains(&"Content/Untouched.bin"),
            "untouched binary file baseline should be compacted"
        );
        // Verify TextToBin.dat still holds its original text baseline_sha
        let ttb = kept
            .iter()
            .find(|b| b.rel_path == "Source/TextToBin.dat")
            .unwrap();
        assert!(ttb.baseline_sha.is_some());

        let report = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-edge"),
            "last-turn",
            None,
            168,
            turn_start_ms + 10_000,
        )
        .unwrap();
        let report_paths: Vec<&str> = report.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(report_paths.contains(&"Source/Deleted.cpp"));
        assert!(report_paths.contains(&"Source/TextToBin.dat"));
        assert!(!report_paths.contains(&"Source/Reverted.cpp"));
        assert!(!report_paths.contains(&"Content/Untouched.bin"));
    }

    #[test]
    fn test_build_recent_report_include_diffs_matches_file_diff_and_parallel_p4_prefetch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f1 = dir.path().join("Source/Combat.cpp");
        let f2 = dir.path().join("Source/Movement.cpp");
        fs::create_dir_all(f1.parent().unwrap()).unwrap();
        fs::write(&f1, "int a = 1;\nint b = 2;\nint c = 3;\n").unwrap();
        fs::write(&f2, "float speed = 10.0f;\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1)),
                    make_opened(&ws, "Source/Movement.cpp", "edit", "text", Some(1)),
                ],
            )
            .unwrap();

        let t0 = 1_700_000_000_000i64;
        let (turn1, _) = record_turn_start(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            1,
            t0,
        )
        .unwrap();
        fs::write(&f1, "int a = 1;\nint b = 20;\nint c = 3;\nint d = 4;\n").unwrap();
        fs::write(&f2, "float speed = 25.0f;\n").unwrap();
        record_turn_end(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            1,
            "done",
            t0 + 2_000,
        )
        .unwrap();

        // Without include_diffs: diff field is None
        let plain = build_recent_report_at(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 3_000,
        )
        .unwrap();
        assert_eq!(plain.files.len(), 2);
        assert!(plain.files.iter().all(|f| f.diff.is_none()));

        // With include_diffs: inline diff lines match compute_recent_file_diff verbatim
        let with_diffs = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 3_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(with_diffs.files.len(), 2);
        for rf in &with_diffs.files {
            let inline = rf.diff.as_ref().expect("inline diff must be populated");
            let single = compute_recent_file_diff(
                &store,
                &MockP4Runner::default(),
                &ws,
                rf.depot_path.as_deref(),
                Some(&rf.rel_path),
                Some(turn1.id),
                None,
                1500,
            )
            .unwrap();
            assert_eq!(inline.lines, single.lines);
            assert_eq!(inline.diff_basis, "turn");
            assert_eq!(inline.basis_label, single.basis_label.unwrap());
            assert_eq!(rf.added, single.added);
            assert_eq!(rf.deleted, single.deleted);
        }

        // Verify parallel p4_have prefetch populates depot_rev_blobs for multiple cold files
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Store::open_in_memory().unwrap();
        let ws2 = make_ws(&dir2.path().to_string_lossy());
        store2.upsert_workspace(&ws2).unwrap();
        let mut opened = Vec::new();
        for i in 0..4 {
            let rel = format!("Source/Cold_{i}.cpp");
            let p = dir2.path().join(&rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("int v = {i};\n")).unwrap();
            opened.push(make_opened(&ws2, &rel, "edit", "text", Some(1)));
        }
        store2
            .replace_opened_files_for_client(&ws2.p4client, &opened)
            .unwrap();
        store2
            .begin_or_continue_turn("t2", "claude", Some(&ws2.id), 1, t0, BLOCKED_COALESCE_MS)
            .unwrap();
        let runner = MockP4Runner::default().with_response("print", "int v = -1;\n");
        let cold_rep = build_recent_report_at_with_options(
            &store2,
            &runner,
            Some(&ws2),
            Some("t2"),
            "last-turn",
            None,
            168,
            t0 + 1_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cold_rep.files.len(), 4);
        for i in 0..4 {
            let cached = store2
                .get_depot_rev_blob(&format!("//depot/Game/Source/Cold_{i}.cpp"), 1)
                .unwrap();
            assert!(cached.is_some(), "parallel prefetch must cache Cold_{i}.cpp#1");
        }
    }

    #[test]
    fn test_v4_materialized_turn_cl_organization_and_fast_queries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f_cl101 = dir.path().join("Source/Combat.cpp");
        let f_cl202 = dir.path().join("Source/Audio.cpp");
        fs::create_dir_all(f_cl101.parent().unwrap()).unwrap();
        fs::write(&f_cl101, "int dmg = 10;\n").unwrap();
        fs::write(&f_cl202, "float vol = 0.5f;\n").unwrap();

        let mut o1 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o1.change = "101".into();
        let mut o2 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o2.change = "202".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o1, o2])
            .unwrap();

        let t0 = 1_700_000_000_000i64;
        let (turn1, _) = record_turn_start(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            1,
            t0,
        )
        .unwrap();
        fs::write(&f_cl101, "int dmg = 25;\nint crit = 2;\n").unwrap();
        let done1 = record_turn_end(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            1,
            "done",
            t0 + 2_000,
        )
        .unwrap();

        // Turn 1 must be eagerly materialized with CL #101 and file_count = 1
        assert_eq!(done1.cl_number, "101");
        assert_eq!(done1.file_count, Some(1));
        assert!(done1.materialized_at_ms.is_some());

        // Turn 2 edits CL #202 so Turn 1 becomes a frozen historical turn
        let (_turn2, _) = record_turn_start(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            2,
            t0 + 5_000,
        )
        .unwrap();
        fs::write(&f_cl202, "float vol = 0.9f;\n").unwrap();
        let done2 = record_turn_end(
            &store,
            &ws,
            &default_ignore_patterns(),
            "t1",
            "claude",
            2,
            "done",
            t0 + 7_000,
        )
        .unwrap();
        assert_eq!(done2.cl_number, "202");
        assert_eq!(done2.file_count, Some(1));

        // CL-scoped query returns only Turn 1 (CL #101) with materialized inline diffs
        let cl101_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            Some(turn1.id),
            168,
            t0 + 10_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("101".to_string()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cl101_rep.available_turns.len(), 1);
        assert_eq!(cl101_rep.available_turns[0].id, turn1.id);
        assert_eq!(cl101_rep.available_turns[0].cl_number.as_deref(), Some("101"));
        assert!(cl101_rep.available_turns[0].materialized_at_ms.is_some());
        assert_eq!(cl101_rep.files.len(), 1);
        assert_eq!(cl101_rep.files[0].rel_path, "Source/Combat.cpp");
        assert_eq!(cl101_rep.files[0].cl, "101");
        let inline = cl101_rep.files[0].diff.as_ref().expect("cached inline diff");
        assert!(inline.lines.iter().any(|l| l == "+int dmg = 25;"));

        // Single-file diff on frozen historical Turn 1 hits materialized cache directly
        let fd = compute_recent_file_diff(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/Combat.cpp"),
            Some(turn1.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(fd.change, "101");
        assert_eq!(fd.lines, inline.lines);
    }

    #[test]
    fn test_live_turn_cl_attribution_and_cl_filtering_numbered_default_unopened() {
        use crate::store::SessionRecord;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f101 = dir.path().join("Source/Combat.cpp");
        let fdef = dir.path().join("Source/Config.cpp");
        let funopen = dir.path().join("Notes/Scratch.md");
        fs::create_dir_all(f101.parent().unwrap()).unwrap();
        fs::create_dir_all(funopen.parent().unwrap()).unwrap();
        fs::write(&f101, "int dmg = 1;\n").unwrap();
        fs::write(&fdef, "int cfg = 1;\n").unwrap();
        fs::write(&funopen, "todo v1\n").unwrap();

        let mut o101 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o101.change = "101".into();
        let mut odef = make_opened(&ws, "Source/Config.cpp", "edit", "text", Some(1));
        odef.change = "default".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o101.clone()])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t0 = 1_700_000_000_000i64;

        // 1. Single-CL opened files seed agent_turns.cl_number at turn start when no active session CL exists
        let (t1, _) = record_turn_start(&store, &ws, &ignores, "t-single", "claude", 1, t0).unwrap();
        assert_eq!(t1.cl_number, "101");

        // 2. Active session CL takes precedence at turn start
        store
            .upsert_session(&SessionRecord {
                session_id: "sess-1".into(),
                herdr_ref: None,
                workspace_id: ws.id.clone(),
                agent_name: "claude".into(),
                task_key: Some("feat-a".into()),
                state: "active".into(),
                active_cl: Some(555),
                started_at: "2026-12-31T00:00:00Z".into(),
                last_seen_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();
        let (t2, _) = record_turn_start(&store, &ws, &ignores, "t-sess", "claude", 1, t0 + 1_000).unwrap();
        assert_eq!(t2.cl_number, "555");

        // 3. Multi-CL workspace without session active_cl starts with cl_number == "", then hook edit promotes default -> 101
        let store2 = Store::open_in_memory().unwrap();
        store2.upsert_workspace(&ws).unwrap();
        store2
            .replace_opened_files_for_client(&ws.p4client, &[o101, odef])
            .unwrap();

        // First: a completed unmaterialized turn with cl_number == "" that edited ONLY default CL
        let (t_unmat_def, _) =
            store2
                .begin_or_continue_turn("t-live", "claude", Some(&ws.id), 1, t0, BLOCKED_COALESCE_MS)
                .unwrap();
        let (t_mat_101, _) =
            record_turn_start(&store2, &ws, &ignores, "t-other", "claude", 1, t0 - 10_000).unwrap();
        fs::write(&f101, "int dmg = 2;\n").unwrap();
        record_turn_end(&store2, &ws, &ignores, "t-other", "claude", 1, "done", t0 - 5_000).unwrap();
        // Finish t_unmat_def without materializing (by finishing directly in store)
        store2
            .finish_turn("t-live", "claude", Some(&ws.id), 1, "done", t0 + 1_000)
            .unwrap();
        assert_eq!(
            store2.get_turn_by_id(t_unmat_def.id).unwrap().unwrap().materialized_at_ms,
            None
        );

        // Speculative unmaterialized completed turn with cl_number == "" and 0 matching files for CL 101
        // must NOT block selecting the materialized CL 101 turn behind it!
        let rep_skip_spec = build_recent_report_at_with_options(
            &store2,
            &MockP4Runner::default(),
            Some(&ws),
            None,
            "last-turn",
            None,
            168,
            t0 + 2_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("101".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_skip_spec.turn.as_ref().unwrap().id, t_mat_101.id);
        assert_eq!(rep_skip_spec.files.len(), 1);
        assert_eq!(rep_skip_spec.files[0].rel_path, "Source/Combat.cpp");

        // Now start a live turn on multi-CL workspace (cl_number starts empty)
        let (t_live, _) =
            record_turn_start(&store2, &ws, &ignores, "t-live", "claude", 2, t0 + 5_000).unwrap();
        assert_eq!(t_live.cl_number, "");

        // Edit unopened file via hooks during live turn -> visible under --cl UNOPENED
        record_hook_edit(&store2, &ws, &ignores, &funopen, "pre", Some("t-live"), t0 + 5_500)
            .unwrap();
        fs::write(&funopen, "todo v1\ntodo v2\n").unwrap();
        record_hook_edit(&store2, &ws, &ignores, &funopen, "post", Some("t-live"), t0 + 6_000)
            .unwrap();

        let rep_unopened = build_recent_report_at_with_options(
            &store2,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-live"),
            "live",
            None,
            168,
            t0 + 6_500,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("UNOPENED".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_unopened.cl_filter.as_deref(), Some("unopened"));
        assert_eq!(rep_unopened.turn.as_ref().unwrap().id, t_live.id);
        assert_eq!(rep_unopened.files.len(), 1);
        assert_eq!(rep_unopened.files[0].rel_path, "Notes/Scratch.md");
        assert!(!rep_unopened.files[0].is_opened);

        // Edit default-CL file via hook -> live turn gets cl_number = "default"
        record_hook_edit(&store2, &ws, &ignores, &fdef, "pre", Some("t-live"), t0 + 7_000).unwrap();
        fs::write(&fdef, "int cfg = 2;\n").unwrap();
        record_hook_edit(&store2, &ws, &ignores, &fdef, "post", Some("t-live"), t0 + 7_500)
            .unwrap();
        assert_eq!(
            store2.get_turn_by_id(t_live.id).unwrap().unwrap().cl_number,
            "default"
        );

        let rep_def = build_recent_report_at_with_options(
            &store2,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-live"),
            "live",
            None,
            168,
            t0 + 7_800,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("default".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_def.files.len(), 1);
        assert_eq!(rep_def.files[0].rel_path, "Source/Config.cpp");

        // Edit numbered CL 101 file via hook -> live turn promotes "default" -> "101"!
        record_hook_edit(&store2, &ws, &ignores, &f101, "pre", Some("t-live"), t0 + 8_000).unwrap();
        fs::write(&f101, "int dmg = 99;\n").unwrap();
        record_hook_edit(&store2, &ws, &ignores, &f101, "post", Some("t-live"), t0 + 8_500)
            .unwrap();
        assert_eq!(
            store2.get_turn_by_id(t_live.id).unwrap().unwrap().cl_number,
            "101"
        );

        let rep_101 = build_recent_report_at_with_options(
            &store2,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-live"),
            "live",
            None,
            168,
            t0 + 9_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("101".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_101.turn.as_ref().unwrap().id, t_live.id);
        assert_eq!(rep_101.files.len(), 1);
        assert_eq!(rep_101.files[0].rel_path, "Source/Combat.cpp");
    }

    #[test]
    fn test_pre_diff_short_circuit_zero_p4_print_on_unrelated_cls() {
        use crate::p4::models::CommandTier;
        use crate::p4::{P4Output, P4Scope};
        use std::sync::Mutex;

        struct CountingP4Runner {
            calls: Mutex<Vec<String>>,
            forbid_substr: String,
        }

        impl P4Runner for CountingP4Runner {
            fn run_raw(
                &self,
                _scope: &P4Scope,
                args: &[String],
                _stdin_data: Option<&str>,
                _tier: CommandTier,
            ) -> Result<P4Output> {
                let joined = args.join(" ");
                self.calls.lock().unwrap().push(joined.clone());
                if !self.forbid_substr.is_empty() && joined.contains(&self.forbid_substr) {
                    return Err(anyhow!("forbidden p4 print on unrelated CL: {joined}"));
                }
                Ok(P4Output {
                    stdout: "int base = 0;\n".to_string(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let files_101 = ["Source/Combat.cpp", "Source/Weapon.cpp"];
        let files_202 = ["Source/Audio.cpp", "Source/Mixer.cpp"];
        let mut opened = Vec::new();
        for rel in files_101 {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "int base = 0;\nint cl101 = 1;\n").unwrap();
            let mut o = make_opened(&ws, rel, "edit", "text", Some(1));
            o.change = "101".into();
            opened.push(o);
        }
        for rel in files_202 {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "int base = 0;\nint cl202 = 2;\n").unwrap();
            let mut o = make_opened(&ws, rel, "edit", "text", Some(1));
            o.change = "202".into();
            opened.push(o);
        }
        store
            .replace_opened_files_for_client(&ws.p4client, &opened)
            .unwrap();

        let unopened_path = dir.path().join("Notes/Local.md");
        fs::create_dir_all(unopened_path.parent().unwrap()).unwrap();
        fs::write(&unopened_path, "local scratch\n").unwrap();

        let t0 = now_ms() - 5_000;
        // Start live turn WITHOUT baselines so every opened file would require `p4 print` if not pre-filtered!
        let (turn, _) = store
            .begin_or_continue_turn("t-pre", "claude", Some(&ws.id), 1, t0, BLOCKED_COALESCE_MS)
            .unwrap();
        record_hook_edit(
            &store,
            &ws,
            &default_ignore_patterns(),
            &unopened_path,
            "post",
            Some("t-pre"),
            t0 + 1_000,
        )
        .unwrap();

        // 1. Live turn with --cl 101 must NEVER invoke p4 print on CL 202 files!
        let runner_101 = CountingP4Runner {
            calls: Mutex::new(Vec::new()),
            forbid_substr: "Audio".into(),
        };
        let rep_101 = build_recent_report_at_with_options(
            &store,
            &runner_101,
            Some(&ws),
            Some("t-pre"),
            "live",
            Some(turn.id),
            168,
            now_ms(),
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("101".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_101.files.len(), 2);
        assert!(rep_101.files.iter().all(|f| f.cl == "101"));
        let calls_101 = runner_101.calls.lock().unwrap().clone();
        assert_eq!(calls_101.len(), 2, "expected p4 print ONLY for the 2 CL 101 files");
        assert!(calls_101.iter().all(|c| !c.contains("Audio") && !c.contains("Mixer")));
        assert!(store
            .get_depot_rev_blob("//depot/Game/Source/Audio.cpp", 1)
            .unwrap()
            .is_none());

        // 2. Rolling window `all` with --cl 101 must ALSO never print CL 202 files!
        let runner_win = CountingP4Runner {
            calls: Mutex::new(Vec::new()),
            forbid_substr: "Mixer".into(),
        };
        let rep_win = build_recent_report_at_with_options(
            &store,
            &runner_win,
            Some(&ws),
            None,
            "all",
            None,
            168,
            now_ms(),
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("101".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_win.files.len(), 2);
        assert!(runner_win.calls.lock().unwrap().is_empty(), "CL 101 already cached; CL 202 skipped");

        // 3. --cl unopened invokes ZERO p4 print calls and returns only Notes/Local.md!
        let runner_unopened = CountingP4Runner {
            calls: Mutex::new(Vec::new()),
            forbid_substr: "print".into(),
        };
        let rep_unopened = build_recent_report_at_with_options(
            &store,
            &runner_unopened,
            Some(&ws),
            Some("t-pre"),
            "live",
            Some(turn.id),
            168,
            now_ms(),
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("unopened".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert!(runner_unopened.calls.lock().unwrap().is_empty());
        assert_eq!(rep_unopened.files.len(), 1);
        assert_eq!(rep_unopened.files[0].rel_path, "Notes/Local.md");
    }

    #[test]
    fn test_completed_latest_turn_materialized_fast_path_invalidation_and_partial_cl_stamp() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let combat = dir.path().join("Source/Combat.cpp");
        fs::create_dir_all(combat.parent().unwrap()).unwrap();
        fs::write(&combat, "int hp = 100;\n").unwrap();

        let mut o1 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o1.change = "101".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o1])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t_start = now_ms() - 5_000;
        let (t1, _) = record_turn_start(&store, &ws, &ignores, "t-fast", "claude", 1, t_start).unwrap();
        fs::write(&combat, "int hp = 150;\nint shield = 50;\n").unwrap();
        let t_end = now_ms() + 1_000;
        let done1 = record_turn_end(&store, &ws, &ignores, "t-fast", "claude", 1, "done", t_end).unwrap();
        assert!(done1.materialized_at_ms.is_some());

        // Inject a sentinel diff_note into materialized turn_file_changes so we can prove
        // the completed latest turn serves straight from turn_file_changes (O(1) fast-path, ZERO Myers diff!)
        let mut fcs = store.list_turn_file_changes(t1.id, None, None).unwrap();
        assert_eq!(fcs.len(), 1);
        fcs[0].diff_note = Some("SERVED_FROM_MATERIALIZED_CACHE".into());
        store
            .save_materialized_turn_changes(
                t1.id,
                "101",
                fcs[0].added as i64,
                fcs[0].deleted as i64,
                done1.materialized_at_ms.unwrap(),
                &fcs,
            )
            .unwrap();

        let fast_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-fast"),
            "last-turn",
            None,
            168,
            t_end + 1_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fast_rep.files.len(), 1);
        assert_eq!(
            fast_rep.files[0].diff.as_ref().unwrap().note.as_deref(),
            Some("SERVED_FROM_MATERIALIZED_CACHE"),
            "idle completed latest turn must hit O(1) materialized fast-path"
        );

        // Lossless Stage A2 recomputation: clear diff_lines_json = NULL, still fresh -> recomputes diff from content_blobs!
        fcs[0].diff_lines_json = None;
        fcs[0].diff_note = None;
        store
            .save_materialized_turn_changes(
                t1.id,
                "101",
                fcs[0].added as i64,
                fcs[0].deleted as i64,
                done1.materialized_at_ms.unwrap(),
                &fcs,
            )
            .unwrap();
        let recomp_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-fast"),
            "last-turn",
            None,
            168,
            t_end + 1_500,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            recomp_rep.files[0]
                .diff
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|l| l == "+int shield = 50;"),
            "cleared diff_lines_json must cleanly recompute from content_blobs"
        );

        // Now edit Combat.cpp on disk AFTER turn_end with a newer mtime -> freshness invalidates -> falls through to live disk!
        fs::write(&combat, "int hp = 150;\nint shield = 50;\nint post_turn_edit = 1;\n").unwrap();
        let future_time = SystemTime::now() + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&combat)
            .unwrap()
            .set_modified(future_time)
            .unwrap();

        let stale_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-fast"),
            "last-turn",
            None,
            168,
            t_end + 2_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(stale_rep.files.len(), 1);
        assert_eq!(stale_rep.files[0].added, 3);
        assert!(stale_rep.files[0]
            .diff
            .as_ref()
            .unwrap()
            .lines
            .iter()
            .any(|l| l == "+int post_turn_edit = 1;"));

        // Partial materialization resilience: mid-turn attach with missing p4_have still stamps cl_number on turn_end!
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Store::open_in_memory().unwrap();
        let ws2 = make_ws(&dir2.path().to_string_lossy());
        store2.upsert_workspace(&ws2).unwrap();
        let cold = dir2.path().join("Source/ColdSkill.cpp");
        fs::create_dir_all(cold.parent().unwrap()).unwrap();
        fs::write(&cold, "int base = 1;\nint added = 2;\n").unwrap();
        let mut o_cold = make_opened(&ws2, "Source/ColdSkill.cpp", "edit", "text", Some(4));
        o_cold.change = "303".into();
        store2
            .replace_opened_files_for_client(&ws2.p4client, &[o_cold])
            .unwrap();
        // Create working turn WITHOUT snapshotting baselines (so p4_have is needed at end)
        store2
            .begin_or_continue_turn("t-cold", "claude", Some(&ws2.id), 1, t_start, BLOCKED_COALESCE_MS)
            .unwrap();
        let ended_cold =
            record_turn_end(&store2, &ws2, &ignores, "t-cold", "claude", 1, "done", t_end).unwrap();
        assert_eq!(
            ended_cold.cl_number, "303",
            "partial materialization bailout must still stamp agent_turns.cl_number"
        );
        assert!(
            ended_cold.materialized_at_ms.is_none(),
            "materialized_at_ms stays None until p4_have is resolved on read"
        );

        // Subsequent read resolves p4_have and lazily materializes the completed turn!
        let runner_cold = MockP4Runner::default()
            .with_response("print -q //depot/Game/Source/ColdSkill.cpp#4", "int base = 1;\n");
        let rep_cold = build_recent_report_at_with_options(
            &store2,
            &runner_cold,
            Some(&ws2),
            Some("t-cold"),
            "last-turn",
            None,
            168,
            t_end + 1_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_cold.files.len(), 1);
        assert_eq!(rep_cold.files[0].added, 1);
        assert!(
            store2
                .get_turn_by_id(ended_cold.id)
                .unwrap()
                .unwrap()
                .materialized_at_ms
                .is_some(),
            "subsequent read must lazily materialize after resolving p4_have"
        );
    }

    #[test]
    fn test_available_cls_cross_facet_and_turn_added_deleted_totals() {
        use crate::store::ChangelistRecord;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 101,
                workspace_id: ws.id.clone(),
                session_id: None,
                task_key: Some("combat".into()),
                kind: "work".into(),
                status: "pending".into(),
                description: "Combat tuning".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();
        store
            .upsert_changelist(&ChangelistRecord {
                cl_number: 202,
                workspace_id: ws.id.clone(),
                session_id: None,
                task_key: Some("review-cl-99".into()),
                kind: "review".into(),
                status: "pending".into(),
                description: "Review audio mix".into(),
                shelved: false,
                shelved_count: 0,
                opened_count: 1,
                updated_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        let f101 = dir.path().join("Source/Combat.cpp");
        let f202 = dir.path().join("Source/Audio.cpp");
        let fdef = dir.path().join("Source/Default.cpp");
        let funopen = dir.path().join("Notes/Local.md");
        fs::create_dir_all(f101.parent().unwrap()).unwrap();
        fs::create_dir_all(funopen.parent().unwrap()).unwrap();
        fs::write(&f101, "a\nb\nc\n").unwrap();
        fs::write(&f202, "x\ny\n").unwrap();
        fs::write(&fdef, "d1\n").unwrap();
        fs::write(&funopen, "n1\n").unwrap();

        let mut o101 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o101.change = "101".into();
        let mut o202 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o202.change = "202".into();
        let mut odef = make_opened(&ws, "Source/Default.cpp", "edit", "text", Some(1));
        odef.change = "default".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o101, o202, odef])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t0 = 1_700_000_000_000i64;

        // Turn 1: edits Combat.cpp (+2/-1) and Local.md (unopened, +1/-0)
        let (t1, _) = record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, t0).unwrap();
        fs::write(&f101, "a\nb_mod\nc\nd_new\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &funopen, "pre", Some("t1"), t0 + 500).unwrap();
        fs::write(&funopen, "n1\nn2\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &funopen, "post", Some("t1"), t0 + 800).unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "done", t0 + 2_000).unwrap();

        // Turn 2: edits Audio.cpp (+3/-1)
        let (t2, _) = record_turn_start(&store, &ws, &ignores, "t1", "claude", 2, t0 + 5_000).unwrap();
        fs::write(&f202, "x\ny_mod\nz1\nz2\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 2, "done", t0 + 7_000).unwrap();

        // Query scoped to --cl 101:
        // - report.files has ONLY CL 101
        // - report.turn carries CL-scoped added_total=2 / deleted_total=1
        // - report.available_cls STILL exposes ALL sibling CLs (101, 202, default, unopened)!
        let rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 10_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("101".into()),                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(rep.cl_filter.as_deref(), Some("101"));
        assert_eq!(rep.turn.as_ref().unwrap().id, t1.id);
        assert_eq!(rep.turn.as_ref().unwrap().added_total, 2);
        assert_eq!(rep.turn.as_ref().unwrap().deleted_total, 1);
        assert_eq!(rep.files.len(), 1);
        assert_eq!(rep.files[0].rel_path, "Source/Combat.cpp");

        let cls: Vec<&str> = rep.available_cls.iter().map(|c| c.cl.as_str()).collect();
        assert!(cls.contains(&"101"), "missing CL 101 facet: {cls:?}");
        assert!(cls.contains(&"202"), "missing sibling CL 202 facet: {cls:?}");
        assert!(cls.contains(&"default"), "missing default CL facet: {cls:?}");
        assert!(cls.contains(&"unopened"), "missing unopened facet: {cls:?}");

        let f_101 = rep.available_cls.iter().find(|c| c.cl == "101").unwrap();
        assert_eq!(f_101.description, "Combat tuning");
        assert_eq!(f_101.kind, "work");
        assert_eq!(f_101.turn_count, 1);
        assert!(!f_101.is_unopened);

        let f_202 = rep.available_cls.iter().find(|c| c.cl == "202").unwrap();
        assert_eq!(f_202.description, "Review audio mix");
        assert_eq!(f_202.kind, "review");
        assert_eq!(f_202.turn_count, 1);

        let f_un = rep.available_cls.iter().find(|c| c.cl == "unopened").unwrap();
        assert!(f_un.is_unopened);
        assert_eq!(f_un.turn_count, 1);
        assert!(f_un.file_count >= 1);

        // Unfiltered query also populates added_total/deleted_total on both selected turn & historical available_turns
        let rep_all = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 10_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert_eq!(rep_all.turn.as_ref().unwrap().id, t2.id);
        assert_eq!(rep_all.turn.as_ref().unwrap().added_total, 3);
        assert_eq!(rep_all.turn.as_ref().unwrap().deleted_total, 1);
        let hist_t1 = rep_all.available_turns.iter().find(|t| t.id == t1.id).unwrap();
        assert_eq!(hist_t1.added_total, 3); // 2 (Combat.cpp) + 1 (Local.md)
        assert_eq!(hist_t1.deleted_total, 1);
    }

    #[test]
    fn test_cl_filter_no_matching_turns_does_not_fallback_to_15m() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f100 = dir.path().join("Source/Combat.cpp");
        let f999 = dir.path().join("Source/Other.cpp");
        fs::create_dir_all(f100.parent().unwrap()).unwrap();
        fs::write(&f100, "int a = 1;\n").unwrap();
        fs::write(&f999, "int b = 1;\n").unwrap();

        let mut o100 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o100.change = "100".into();
        let mut o999 = make_opened(&ws, "Source/Other.cpp", "edit", "text", Some(1));
        o999.change = "999".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o100, o999])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t0 = now_ms() - 10_000;

        // Turn 1 edits ONLY CL 100
        let (_t1, _) = record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, t0).unwrap();
        fs::write(&f100, "int a = 2;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "done", t0 + 2_000).unwrap();

        // Query --cl 999 --window last-turn: turns DO exist for this workspace/terminal (CL 100),
        // so it must NOT fall back to 15m rolling window!
        let rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            now_ms(),
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("999".into()),                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(rep.effective_window, "last-turn");
        assert!(rep.turn.is_none());
        assert!(rep.files.is_empty());
        assert!(
            rep.fallback_note
                .as_deref()
                .is_some_and(|n| n.contains("999")),
            "expected honest CL filter fallback note, got: {:?}",
            rep.fallback_note
        );
    }

    #[test]
    fn test_live_turn_preseeded_cl_surfaces_unopened_and_other_cl_edits_and_skips_unrelated_live() {
        use crate::store::SessionRecord;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f100 = dir.path().join("Source/Combat.cpp");
        let f200 = dir.path().join("Source/Audio.cpp");
        let funopen = dir.path().join("Notes/Local.md");
        fs::create_dir_all(f100.parent().unwrap()).unwrap();
        fs::create_dir_all(funopen.parent().unwrap()).unwrap();
        fs::write(&f100, "int hp = 1;\n").unwrap();
        fs::write(&f200, "int vol = 1;\n").unwrap();
        fs::write(&funopen, "scratch v1\n").unwrap();

        let mut o100 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o100.change = "100".into();
        let mut o200 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o200.change = "200".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o100, o200])
            .unwrap();

        // Active session seeds active_cl = 100 on every new turn start
        store
            .upsert_session(&SessionRecord {
                session_id: "sess-100".into(),
                herdr_ref: None,
                workspace_id: ws.id.clone(),
                agent_name: "claude".into(),
                task_key: Some("combat".into()),
                state: "active".into(),
                active_cl: Some(100),
                started_at: "2026-12-31T00:00:00Z".into(),
                last_seen_at: "2026-12-31T00:00:00Z".into(),
            })
            .unwrap();

        let ignores = default_ignore_patterns();
        let t0 = 1_700_000_000_000i64;

        // Turn 1 (completed, materialized): edits CL 100
        let (t1_done, _) = record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, t0).unwrap();
        fs::write(&f100, "int hp = 2;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "done", t0 + 2_000).unwrap();

        // Turn 2 (live): pre-seeded cl_number = "100", edits ONLY unopened Local.md AND CL 200 Audio.cpp!
        let (t2_live, _) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 2, t0 + 5_000).unwrap();
        assert_eq!(t2_live.cl_number, "100");
        assert_eq!(t2_live.status, "working");

        record_hook_edit(&store, &ws, &ignores, &funopen, "pre", Some("t1"), t0 + 5_200).unwrap();
        fs::write(&funopen, "scratch v1\nscratch v2\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &funopen, "post", Some("t1"), t0 + 5_400).unwrap();

        record_hook_edit(&store, &ws, &ignores, &f200, "pre", Some("t1"), t0 + 5_600).unwrap();
        fs::write(&f200, "int vol = 9;\n").unwrap();
        record_hook_edit(&store, &ws, &ignores, &f200, "post", Some("t1"), t0 + 5_800).unwrap();

        // 1. --cl unopened MUST find live turn t2_live and return Notes/Local.md!
        let rep_un = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 6_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("unopened".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_un.turn.as_ref().unwrap().id, t2_live.id);
        assert_eq!(rep_un.files.len(), 1);
        assert_eq!(rep_un.files[0].rel_path, "Notes/Local.md");

        // 2. --cl 200 MUST find live turn t2_live and return Source/Audio.cpp!
        let rep_200 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 6_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("200".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_200.turn.as_ref().unwrap().id, t2_live.id);
        assert_eq!(rep_200.files.len(), 1);
        assert_eq!(rep_200.files[0].rel_path, "Source/Audio.cpp");

        // 3. --cl 100 sees t2_live has 0 CL-100 edits, so it selects older turn t1_done which actually edited CL 100!
        let rep_100 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 6_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("100".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_100.turn.as_ref().unwrap().id, t1_done.id);
        assert_eq!(
            rep_100.available_turns[0].id, t1_done.id,
            "selected older turn must sit at available_turns[0] under --cl"
        );
        assert!(
            !rep_100.available_turns.iter().any(|t| t.id == t2_live.id),
            "0-edit pre-seeded live turn must be omitted from available_turns when an older turn matched"
        );
        assert_eq!(rep_100.files.len(), 1);
        assert_eq!(rep_100.files[0].rel_path, "Source/Combat.cpp");

        // 4. Explicit --window live --cl 100 selects active live turn t2_live pre-seeded to CL 100!
        let rep_live_100 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "live",
            None,
            168,
            t0 + 6_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("100".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_live_100.turn.as_ref().unwrap().id, t2_live.id);
        assert_eq!(rep_live_100.available_turns[0].id, t2_live.id);
        assert!(rep_live_100.files.is_empty());
    }

    #[test]
    fn test_multi_terminal_unfiltered_turn_id_matches_compute_recent_file_diff() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f_t1 = dir.path().join("Source/Combat.cpp");
        let f_t2 = dir.path().join("Source/Audio.cpp");
        fs::create_dir_all(f_t1.parent().unwrap()).unwrap();
        fs::write(&f_t1, "int hp = 100;\n").unwrap();
        fs::write(&f_t2, "int vol = 10;\n").unwrap();

        let mut o100 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o100.change = "100".into();
        let mut o200 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o200.change = "200".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o100, o200])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t_base = now_ms() - 10_000;

        // Terminal t1 completes Turn 1 editing CL 100 (Combat.cpp)
        let (t1_turn1, _) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, t_base).unwrap();
        fs::write(&f_t1, "int hp = 150;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "done", t_base + 2_000).unwrap();

        // Terminal t2 starts & completes a NEWER turn in the same workspace (so t2 sits at raw_turns[0]
        // in unfiltered workspace queries, while t1_turn1 is STILL t1's latest turn!)
        let (_t2_turn1, _) =
            record_turn_start(&store, &ws, &ignores, "t2", "codex", 1, t_base + 4_000).unwrap();
        fs::write(&f_t2, "int vol = 20;\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t2", "codex", 1, "done", t_base + 6_000).unwrap();

        // Post-turn edit to Combat.cpp on disk with a newer mtime after t1_turn1's materialization
        fs::write(&f_t1, "int hp = 150;\nint shield = 75;\n").unwrap();
        let future_time = SystemTime::now() + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&f_t1)
            .unwrap()
            .set_modified(future_time)
            .unwrap();

        // 1. Unfiltered --turn-id <t1_turn1.id> (terminal_filter = None, cl_filter = None)
        let rep_unfiltered = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            None,
            "last-turn",
            Some(t1_turn1.id),
            168,
            t_base + 8_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();

        // 2. CL-filtered --turn-id <t1_turn1.id> --cl 100
        let rep_cl100 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            None,
            "last-turn",
            Some(t1_turn1.id),
            168,
            t_base + 8_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("100".into()),                ..Default::default()
            },
        )
        .unwrap();

        // 3. compute_recent_file_diff --since-turn <t1_turn1.id>
        let file_diff = compute_recent_file_diff(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/Combat.cpp"),
            Some(t1_turn1.id),
            None,
            1500,
        )
        .unwrap();

        let unf_combat = rep_unfiltered
            .files
            .iter()
            .find(|f| f.rel_path == "Source/Combat.cpp")
            .expect("Combat.cpp must appear in unfiltered --turn-id report");
        let cl_combat = rep_cl100
            .files
            .iter()
            .find(|f| f.rel_path == "Source/Combat.cpp")
            .expect("Combat.cpp must appear in CL-filtered --turn-id report");

        assert_eq!(unf_combat.added, file_diff.added);
        assert_eq!(unf_combat.deleted, file_diff.deleted);
        assert_eq!(cl_combat.added, file_diff.added);
        assert_eq!(cl_combat.deleted, file_diff.deleted);
        assert_eq!(unf_combat.added, 2);
        assert!(unf_combat
            .diff
            .as_ref()
            .unwrap()
            .lines
            .iter()
            .any(|l| l == "+int shield = 75;"));
        assert!(file_diff.lines.iter().any(|l| l == "+int shield = 75;"));

        // Once terminal t1 itself starts & finishes a newer Turn 2, t1_turn1 is frozen historical
        // and ALL THREE paths agree on the frozen Turn 1 state (+1/-1, without shield)!
        let (_t1_turn2, _) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 2, t_base + 12_000).unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 2, "done", t_base + 13_000).unwrap();

        let rep_frozen = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            None,
            "last-turn",
            Some(t1_turn1.id),
            168,
            t_base + 14_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,                ..Default::default()
            },
        )
        .unwrap();
        let frozen_diff = compute_recent_file_diff(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/Combat.cpp"),
            Some(t1_turn1.id),
            None,
            1500,
        )
        .unwrap();

        let frozen_combat = rep_frozen
            .files
            .iter()
            .find(|f| f.rel_path == "Source/Combat.cpp")
            .unwrap();
        assert_eq!(frozen_combat.added, 1);
        assert_eq!(frozen_diff.added, 1);
        assert!(!frozen_combat
            .diff
            .as_ref()
            .unwrap()
            .lines
            .iter()
            .any(|l| l == "+int shield = 75;"));
        assert!(!frozen_diff.lines.iter().any(|l| l == "+int shield = 75;"));
    }

    #[test]
    fn test_available_turns_cl_filtered_added_deleted_totals_for_non_selected_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f100 = dir.path().join("Source/Combat.cpp");
        let f200 = dir.path().join("Source/Audio.cpp");
        fs::create_dir_all(f100.parent().unwrap()).unwrap();
        fs::write(&f100, "a\nb\n").unwrap();
        fs::write(&f200, "x\ny\nz\n").unwrap();

        let mut o100 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o100.change = "100".into();
        let mut o200 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o200.change = "200".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o100, o200])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t0 = 1_700_000_000_000i64;

        // Turn 1 (multi-CL materialized): CL 100 (+2/-1), CL 200 (+5/-2) -> unfiltered totals (+7/-3)
        let (t1, _) = record_turn_start(&store, &ws, &ignores, "t1", "claude", 1, t0).unwrap();
        fs::write(&f100, "a\nb_mod\nc_new\n").unwrap();
        fs::write(&f200, "x\ny_mod\nz_mod\nw1\nw2\nw3\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 1, "done", t0 + 2_000).unwrap();

        // Turn 2 (newer, materialized): CL 100 (+1/-0) -> becomes the selected turn under --cl 100!
        let (t2, _) =
            record_turn_start(&store, &ws, &ignores, "t1", "claude", 2, t0 + 5_000).unwrap();
        fs::write(&f100, "a\nb_mod\nc_new\nd_new\n").unwrap();
        record_turn_end(&store, &ws, &ignores, "t1", "claude", 2, "done", t0 + 7_000).unwrap();

        let rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 10_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("100".into()),                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(rep.turn.as_ref().unwrap().id, t2.id);
        assert_eq!(rep.turn.as_ref().unwrap().added_total, 1);
        assert_eq!(rep.turn.as_ref().unwrap().deleted_total, 0);

        // Non-selected historical turn t1 in available_turns MUST report ONLY CL 100's (+2/-1), NOT unfiltered (+7/-3)!
        let hist_t1 = rep
            .available_turns
            .iter()
            .find(|t| t.id == t1.id)
            .expect("t1 should be present in available_turns");
        assert_eq!(hist_t1.file_count, Some(1));
        assert_eq!(hist_t1.added_total, 2);
        assert_eq!(hist_t1.deleted_total, 1);
    }

    #[test]
    fn test_unrelated_cl_edit_does_not_invalidate_materialized_latest_turn_fast_path() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let ws = make_ws(&dir.path().to_string_lossy());
        store.upsert_workspace(&ws).unwrap();

        let f100 = dir.path().join("Source/Combat.cpp");
        let f200 = dir.path().join("Source/Audio.cpp");
        fs::create_dir_all(f100.parent().unwrap()).unwrap();
        fs::write(&f100, "int hp = 100;\n").unwrap();
        fs::write(&f200, "int vol = 10;\n").unwrap();

        let mut o100 = make_opened(&ws, "Source/Combat.cpp", "edit", "text", Some(1));
        o100.change = "100".into();
        let mut o200 = make_opened(&ws, "Source/Audio.cpp", "edit", "text", Some(1));
        o200.change = "200".into();
        store
            .replace_opened_files_for_client(&ws.p4client, &[o100, o200])
            .unwrap();

        let ignores = default_ignore_patterns();
        let t_start = now_ms() - 5_000;
        let (t1, _) = record_turn_start(&store, &ws, &ignores, "t-iso", "claude", 1, t_start).unwrap();
        fs::write(&f100, "int hp = 150;\n").unwrap();
        fs::write(&f200, "int vol = 20;\n").unwrap();
        let t_end = now_ms() + 1_000;
        let done1 = record_turn_end(&store, &ws, &ignores, "t-iso", "claude", 1, "done", t_end).unwrap();
        let mat_ms = done1.materialized_at_ms.unwrap();

        // Inject sentinel diff_note on CL 100's materialized row to verify O(1) cache hits
        let mut fcs = store.list_turn_file_changes(t1.id, None, None).unwrap();
        assert_eq!(fcs.len(), 2);
        for fc in &mut fcs {
            if fc.cl_number == "100" {
                fc.diff_note = Some("CL100_FAST_PATH_HIT".into());
            }
        }
        store
            .save_materialized_turn_changes(t1.id, "100", 2, 2, mat_ms, &fcs)
            .unwrap();

        // Post-turn edit ONLY to CL 200 (both newer disk mtime AND post-mat_ms file_revision row!)
        fs::write(&f200, "int vol = 999;\nint extra = 1;\n").unwrap();
        let future_time = SystemTime::now() + Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&f200)
            .unwrap()
            .set_modified(future_time)
            .unwrap();
        record_hook_edit(&store, &ws, &ignores, &f200, "post", Some("t-other"), mat_ms + 500)
            .unwrap();

        // Querying --cl 100 MUST still hit the O(1) materialized fast-path!
        let rep_100 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-iso"),
            "last-turn",
            None,
            168,
            mat_ms + 1_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("100".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_100.files.len(), 1);
        assert_eq!(rep_100.files[0].rel_path, "Source/Combat.cpp");
        assert_eq!(
            rep_100.files[0].diff.as_ref().unwrap().note.as_deref(),
            Some("CL100_FAST_PATH_HIT"),
            "CL 200 post-turn edit must NOT invalidate CL 100's O(1) materialized fast-path"
        );

        // Meanwhile, querying --cl 200 MUST invalidate and pick up the post-turn edit on disk!
        let rep_200 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t-iso"),
            "last-turn",
            None,
            168,
            mat_ms + 1_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: Some("200".into()),                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_200.files.len(), 1);
        assert_eq!(rep_200.files[0].rel_path, "Source/Audio.cpp");
        assert!(
            rep_200.files[0]
                .diff
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|l| l == "+int extra = 1;"),
            "CL 200 query must reflect the post-turn edit on CL 200"
        );
    }

    #[test]
    fn test_turn_files_preview_and_multi_turn_range_interdiff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("Source")).unwrap();

        let store = Store::open_in_memory().unwrap();
        let ws = WorkspaceRecord {
            id: "ws-range".into(),
            name: "worker-range".into(),
            root_path: root.to_string_lossy().to_string(),
            p4client: "client_range".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws).unwrap();

        let fa = root.join("Source/Alpha.cpp");
        let fb = root.join("Source/Beta.cpp");
        let fc = root.join("Source/Gamma.cpp");
        fs::write(&fa, "int a = 1;\n").unwrap();
        fs::write(&fb, "int b = 1;\n").unwrap();

        let open_rec = |rel: &str, cl: &str| crate::p4::models::OpenedFile {
            depot_file: format!("//depot/Game/{rel}"),
            client_file: Some(format!("//client_range/{rel}")),
            local_path: Some(root.join(rel).to_string_lossy().to_string()),
            rev: Some(1),
            have_rev: Some(1),
            head_rev: Some(1),
            action: "edit".into(),
            change: cl.into(),
            file_type: "text".into(),
            user: "alex".into(),
            client: "client_range".into(),
            our_lock: false,
            other_lock: false,
            exclusive: false,
            unresolved: false,
            other_opens: vec![],
        };
        store
            .replace_opened_files_for_client(
                &ws.p4client,
                &[
                    open_rec("Source/Alpha.cpp", "100"),
                    open_rec("Source/Beta.cpp", "100"),
                ],
            )
            .unwrap();

        let t0 = 1_700_000_000_000i64;
        // Turn 1: edit Alpha (+2 lines) and Beta (+1 line)
        let (turn1, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 1, t0).unwrap();
        fs::write(&fa, "int a = 1;\nint a2 = 2;\nint a3 = 3;\n").unwrap();
        fs::write(&fb, "int b = 1;\nint b2 = 2;\n").unwrap();
        record_turn_end(&store, &ws, &[], "t1", "claude", 1, "done", t0 + 10_000).unwrap();

        // Turn 2: edit Alpha (+1 line), revert Beta back to original, and create unopened Gamma via hook
        let (turn2, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 2, t0 + 20_000).unwrap();
        fs::write(&fa, "int a = 1;\nint a2 = 2;\nint a3 = 3;\nint a4 = 4;\n").unwrap();
        fs::write(&fb, "int b = 1;\n").unwrap();
        record_hook_edit(&store, &ws, &[], &fc, "pre", Some("t1"), t0 + 22_000).unwrap();
        fs::write(&fc, "int g = 9;\n").unwrap();
        record_hook_edit(&store, &ws, &[], &fc, "post", Some("t1"), t0 + 23_000).unwrap();
        record_turn_end(&store, &ws, &[], "t1", "claude", 2, "done", t0 + 30_000).unwrap();

        // Turn 3: edit Gamma (+1 line)
        let (turn3, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 3, t0 + 40_000).unwrap();
        fs::write(&fc, "int g = 9;\nint g2 = 10;\n").unwrap();
        record_turn_end(&store, &ws, &[], "t1", "claude", 3, "done", t0 + 50_000).unwrap();

        // 1. Standard report populates files_preview for every turn in available_turns
        let latest = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert_eq!(latest.available_turns.len(), 3);
        let t1_sum = latest.available_turns.iter().find(|t| t.id == turn1.id).unwrap();
        assert_eq!(t1_sum.files_preview, vec!["Alpha.cpp".to_string(), "Beta.cpp".to_string()]);
        let t3_sum = latest.available_turns.iter().find(|t| t.id == turn3.id).unwrap();
        assert_eq!(t3_sum.files_preview, vec!["Gamma.cpp".to_string()]);

        // 2. Bounded range Turn 1 -> Turn 2 (also testing reversed order args turn2, turn1):
        //    Alpha has net +3 lines; Beta was edited in T1 and reverted in T2 so net diff is 0 (omitted!);
        //    Gamma was created in T2 so net +1 line (not T3's +2 line!).
        let range_1_2 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,
                from_turn_id: Some(turn2.id),
                to_turn_id: Some(turn1.id),
            },
        )
        .unwrap();
        assert_eq!(range_1_2.effective_window, "turn-range");
        let tr = range_1_2.turn_range.as_ref().expect("expected turn_range");
        assert_eq!(tr.from_turn.id, turn1.id);
        assert_eq!(tr.to_turn.id, turn2.id);
        assert_eq!(tr.turn_count, 2);
        assert_eq!(tr.is_to_latest, false);
        assert!(
            !range_1_2.files.iter().any(|f| f.rel_path == "Source/Beta.cpp"),
            "reverted Beta.cpp must be omitted from net Turn 1..2 interdiff"
        );
        let alpha_1_2 = range_1_2.files.iter().find(|f| f.rel_path == "Source/Alpha.cpp").unwrap();
        assert_eq!(alpha_1_2.added, 3);
        assert_eq!(alpha_1_2.deleted, 0);
        assert_eq!(alpha_1_2.baseline_source, "turn_start");
        let gamma_1_2 = range_1_2.files.iter().find(|f| f.rel_path == "Source/Gamma.cpp").unwrap();
        assert_eq!(gamma_1_2.added, 1);
        assert!(!gamma_1_2.is_opened);

        // 3. Open-ended range `--from-turn turn1` (to latest Turn 3 / working copy) + CL filter
        let range_to_latest = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions {
                include_diffs: true,
                diff_limit: 1500,
                cl_filter: None,
                from_turn_id: Some(turn1.id),
                to_turn_id: None,
            },
        )
        .unwrap();
        let tr_latest = range_to_latest.turn_range.as_ref().unwrap();
        assert_eq!(tr_latest.from_turn.id, turn1.id);
        assert_eq!(tr_latest.to_turn.id, turn3.id);
        assert_eq!(tr_latest.turn_count, 3);
        assert_eq!(tr_latest.is_to_latest, true);
        let gamma_1_3 = range_to_latest.files.iter().find(|f| f.rel_path == "Source/Gamma.cpp").unwrap();
        assert_eq!(gamma_1_3.added, 2);

        // 4. CL filter works cleanly with turn range
        let range_cl100 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions {
                include_diffs: false,
                diff_limit: 1500,
                cl_filter: Some("100".into()),
                from_turn_id: Some(turn1.id),
                to_turn_id: Some(turn3.id),
            },
        )
        .unwrap();
        assert_eq!(range_cl100.files.len(), 1);
        assert_eq!(range_cl100.files[0].rel_path, "Source/Alpha.cpp");

        // 5. Same from_turn == to_turn normalizes to single turn (turn_range == None)
        let same_turn = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions {
                from_turn_id: Some(turn2.id),
                to_turn_id: Some(turn2.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(same_turn.turn_range.is_none());
        assert_eq!(same_turn.turn.as_ref().unwrap().id, turn2.id);

        // 6. compute_recent_file_diff_with_range matches report inline diff for Turn 1..2
        let fdiff = compute_recent_file_diff_with_range(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/Alpha.cpp"),
            None,
            Some(turn1.id),
            Some(turn2.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(fdiff.diff_basis.as_deref(), Some("turn_range"));
        assert_eq!(fdiff.basis_label.as_deref(), Some("Turns #1–#2 (turn_start)"));
        assert_eq!(fdiff.added, 3);
        assert_eq!(fdiff.lines, alpha_1_2.diff.as_ref().unwrap().lines);

        // 7. Invalid flag combinations error cleanly
        assert!(build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            Some(turn1.id),
            168,
            t0 + 55_000,
            RecentReportOptions {
                from_turn_id: Some(turn1.id),
                ..Default::default()
            },
        )
        .is_err());
        assert!(build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 55_000,
            RecentReportOptions {
                to_turn_id: Some(turn2.id),
                ..Default::default()
            },
        )
        .is_err());
    }

    #[test]
    fn test_range_mid_span_non_hook_edit_multi_terminal_isolation_same_ms_bounds_and_win_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("Source")).unwrap();

        let store = Store::open_in_memory().unwrap();
        let ws = WorkspaceRecord {
            id: "ws-edge".into(),
            name: "worker-edge".into(),
            root_path: root.to_string_lossy().to_string(),
            p4client: "client_edge".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws).unwrap();

        let f_mid = root.join("Source/MidCreated.cpp");
        let f_shared = root.join("Source/Shared.cpp");
        fs::write(&f_shared, "int s = 1;\n").unwrap();

        let t0 = 1_700_100_000_000i64;
        // Turn 1 (t1): touches Shared.cpp; MidCreated.cpp does not exist yet
        let (t1_1, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 1, t0).unwrap();
        fs::write(&f_shared, "int s = 2;\n").unwrap();
        record_turn_end(&store, &ws, &[], "t1", "claude", 1, "done", t0 + 5_000).unwrap();

        // Turn 2 (t1): non-hook creation of MidCreated.cpp (no turn2 baseline, no hook_pre; only revision at turn2 end)
        let (_t1_2, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 2, t0 + 10_000).unwrap();
        fs::write(&f_mid, "int mid_v1 = 10;\n").unwrap();
        let _ = store.insert_file_revision(&FileRevisionRecord {
            id: 0,
            workspace_id: ws.id.clone(),
            depot_path: None,
            rel_path: "Source/MidCreated.cpp".into(),
            local_path: f_mid.to_string_lossy().to_string(),
            blob_sha: Some(store.put_content_blob(b"int mid_v1 = 10;\n").unwrap()),
            existed: true,
            is_binary: false,
            mtime_ms: t0 + 12_000,
            byte_len: 17,
            observed_at_ms: t0 + 12_000,
            terminal_id: Some("t1".into()),
            turn_num: Some(2),
            source: "tree_poll".into(),
        });
        record_turn_end(&store, &ws, &[], "t1", "claude", 2, "done", t0 + 15_000).unwrap();

        // Turn 3 (t1): starts AFTER MidCreated.cpp exists -> records Turn 3 turn_start baseline with mid_v1!
        // Then adds mid_v2.
        let (t1_3, _) = record_turn_start(&store, &ws, &[], "t1", "claude", 3, t0 + 20_000).unwrap();
        fs::write(&f_mid, "int mid_v1 = 10;\nint mid_v2 = 20;\n").unwrap();
        record_turn_end(&store, &ws, &[], "t1", "claude", 3, "done", t0 + 25_000).unwrap();

        // Range T1..T3 MUST NOT use Turn 3's polluted turn_start baseline (which would drop mid_v1)!
        let rep_1_3 = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            Some("t1"),
            "last-turn",
            None,
            168,
            t0 + 26_000,
            RecentReportOptions {
                include_diffs: true,
                from_turn_id: Some(t1_1.id),
                to_turn_id: Some(t1_3.id),
                ..Default::default()
            },
        )
        .unwrap();
        let mid_change = rep_1_3
            .files
            .iter()
            .find(|f| f.rel_path == "Source/MidCreated.cpp")
            .expect("MidCreated.cpp must appear in T1..T3 range");
        assert_eq!(
            mid_change.added, 2,
            "Turn 3 baseline must NOT swallow Turn 2's mid_v1 line (got added={})",
            mid_change.added
        );

        let mid_fdiff = compute_recent_file_diff_with_range(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/MidCreated.cpp"),
            None,
            Some(t1_1.id),
            Some(t1_3.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(mid_fdiff.added, 2);

        // Multi-terminal isolation: terminal t2 runs a newer Turn 1 on the SAME workspace + modifies disk
        let (t2_1, _) = record_turn_start(&store, &ws, &[], "t2", "codex", 1, t0 + 30_000).unwrap();
        fs::write(&f_mid, "int mid_v1 = 10;\nint mid_v2 = 20;\nint from_t2 = 99;\n").unwrap();
        record_turn_end(&store, &ws, &[], "t2", "codex", 1, "done", t0 + 35_000).unwrap();

        // Bounded range t1: T1..T3 must NOT leak t2's post-T3 live disk edit AND must report is_to_latest=false!
        let rep_bounded = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws),
            None,
            "last-turn",
            None,
            168,
            t0 + 40_000,
            RecentReportOptions {
                include_diffs: true,
                from_turn_id: Some(t1_1.id),
                to_turn_id: Some(t1_3.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_bounded.turn_range.as_ref().unwrap().is_to_latest, false);
        let mid_bounded = rep_bounded
            .files
            .iter()
            .find(|f| f.rel_path == "Source/MidCreated.cpp")
            .unwrap();
        assert_eq!(
            mid_bounded.added, 2,
            "bounded t1 range must not leak t2's live disk line"
        );
        assert!(
            !mid_bounded
                .diff
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|l| l.contains("from_t2")),
            "post-T3 t2 edit must not appear in T1..T3 diff"
        );

        // Open-ended file-diff --from-turn t1_1 stays scoped to t1 (resolves to t1_3, NOT t2_1!)
        let open_ended_fdiff = compute_recent_file_diff_with_range(
            &store,
            &MockP4Runner::default(),
            &ws,
            None,
            Some("Source/MidCreated.cpp"),
            None,
            Some(t1_1.id),
            None,
            None,
            1500,
        )
        .unwrap();
        assert!(
            open_ended_fdiff
                .basis_label
                .as_deref()
                .unwrap_or("")
                .starts_with("Turns #1–#3"),
            "open-ended file-diff must stay scoped to t1 (Turns #1–#3), got {:?}",
            open_ended_fdiff.basis_label
        );
        let _ = t2_1;

        // Same-millisecond tuple bounding in list_turns_in_range:
        let same_ms = t0 + 100_000;
        let (a, _) = store
            .begin_or_continue_turn("t-ms", "claude", Some(&ws.id), 1, same_ms, 0)
            .unwrap();
        store
            .finish_turn("t-ms", "claude", Some(&ws.id), 1, "done", same_ms)
            .unwrap();
        let (b, _) = store
            .begin_or_continue_turn("t-ms", "claude", Some(&ws.id), 2, same_ms, 0)
            .unwrap();
        store
            .finish_turn("t-ms", "claude", Some(&ws.id), 2, "done", same_ms)
            .unwrap();
        let (_c, _) = store
            .begin_or_continue_turn("t-ms", "claude", Some(&ws.id), 3, same_ms, 0)
            .unwrap();
        store
            .finish_turn("t-ms", "claude", Some(&ws.id), 3, "done", same_ms)
            .unwrap();
        let span = store
            .list_turns_in_range(Some("t-ms"), Some(&ws.id), same_ms, a.id, same_ms, b.id)
            .unwrap();
        assert_eq!(
            span.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![a.id, b.id],
            "same-ms tuple range [a..b] must exclude turn c"
        );

        // Windows case-insensitive end-to-end range diff via compute_recent_file_diff_with_range
        let ws_win = WorkspaceRecord {
            id: "ws-win".into(),
            name: "win-ws".into(),
            root_path: r"C:\Work\Game".into(),
            p4client: "client_win".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws_win).unwrap();
        let sha_v1 = store.put_content_blob(b"line1\n").unwrap();
        let sha_v2 = store.put_content_blob(b"line1\nline2\n").unwrap();
        let sha_v3 = store.put_content_blob(b"line1\nline2\nline3\n").unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_win.id.clone(),
                depot_path: None,
                rel_path: "Source/Player.cpp".into(),
                local_path: r"C:\Work\Game\Source\Player.cpp".into(),
                blob_sha: Some(sha_v1),
                existed: true,
                is_binary: false,
                mtime_ms: t0 - 1_000,
                byte_len: 6,
                observed_at_ms: t0 - 1_000,
                terminal_id: Some("tw".into()),
                turn_num: Some(0),
                source: "tree_poll".into(),
            })
            .unwrap();
        let (tw1, _) = store
            .begin_or_continue_turn("tw", "claude", Some(&ws_win.id), 1, t0, 0)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_win.id.clone(),
                depot_path: None,
                rel_path: "Source/Player.cpp".into(),
                local_path: r"C:\Work\Game\Source\Player.cpp".into(),
                blob_sha: Some(sha_v2),
                existed: true,
                is_binary: false,
                mtime_ms: t0 + 500,
                byte_len: 12,
                observed_at_ms: t0 + 500,
                terminal_id: Some("tw".into()),
                turn_num: Some(1),
                source: "hook_post".into(),
            })
            .unwrap();
        store
            .finish_turn("tw", "claude", Some(&ws_win.id), 1, "done", t0 + 1_000)
            .unwrap();
        let (tw2, _) = store
            .begin_or_continue_turn("tw", "claude", Some(&ws_win.id), 2, t0 + 2_000, 0)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_win.id.clone(),
                depot_path: None,
                rel_path: "Source/Player.cpp".into(),
                local_path: r"C:\Work\Game\Source\Player.cpp".into(),
                blob_sha: Some(sha_v3),
                existed: true,
                is_binary: false,
                mtime_ms: t0 + 2_500,
                byte_len: 18,
                observed_at_ms: t0 + 2_500,
                terminal_id: Some("tw".into()),
                turn_num: Some(2),
                source: "hook_post".into(),
            })
            .unwrap();
        store
            .finish_turn("tw", "claude", Some(&ws_win.id), 2, "done", t0 + 3_000)
            .unwrap();
        // Add a newer turn tw3 so tw1..tw2 is a frozen bounded range (no disk I/O on C:\Work\Game)
        let (_tw3, _) = store
            .begin_or_continue_turn("tw", "claude", Some(&ws_win.id), 3, t0 + 4_000, 0)
            .unwrap();
        store
            .finish_turn("tw", "claude", Some(&ws_win.id), 3, "done", t0 + 5_000)
            .unwrap();

        let win_diff = compute_recent_file_diff_with_range(
            &store,
            &MockP4Runner::default(),
            &ws_win,
            None,
            Some("source/player.cpp"),
            None,
            Some(tw1.id),
            Some(tw2.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(win_diff.diff_basis.as_deref(), Some("turn_range"));
        assert_eq!(win_diff.basis_label.as_deref(), Some("Turns #1–#2 (prior_rev)"));
        assert_eq!(win_diff.added, 2);
        assert_eq!(win_diff.deleted, 0);
        assert!(win_diff.lines.iter().any(|l| l == "+line2"));
        assert!(win_diff.lines.iter().any(|l| l == "+line3"));

        // 4. Interleaved multi-terminal turn inside a same-terminal span with terminal_filter=None:
        //    t-a turn 1 -> t-b interleaved turn editing Interleaved.cpp -> t-a turn 2 -> t-a turn 3
        let ws_mt = WorkspaceRecord {
            id: "ws-mt-interleave".into(),
            name: "mt-ws".into(),
            root_path: root.to_string_lossy().into_owned(),
            p4client: "client_mt".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws_mt).unwrap();
        let sha_a0 = store.put_content_blob(b"a0\n").unwrap();
        let sha_a1 = store.put_content_blob(b"a0\na1\n").unwrap();
        let sha_a2 = store.put_content_blob(b"a0\na1\na2\n").unwrap();
        let sha_b1 = store.put_content_blob(b"b1\n").unwrap();
        let mt0 = t0 + 100_000;
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_mt.id.clone(),
                depot_path: None,
                rel_path: "Source/A.cpp".into(),
                local_path: root.join("Source/A.cpp").to_string_lossy().into_owned(),
                blob_sha: Some(sha_a0.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: mt0 - 1_000,
                byte_len: 3,
                observed_at_ms: mt0 - 1_000,
                terminal_id: Some("t-a".into()),
                turn_num: Some(0),
                source: "tree_poll".into(),
            })
            .unwrap();
        let (ta1, _) = store
            .begin_or_continue_turn("t-a", "claude", Some(&ws_mt.id), 1, mt0, 0)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_mt.id.clone(),
                depot_path: None,
                rel_path: "Source/A.cpp".into(),
                local_path: root.join("Source/A.cpp").to_string_lossy().into_owned(),
                blob_sha: Some(sha_a1),
                existed: true,
                is_binary: false,
                mtime_ms: mt0 + 200,
                byte_len: 6,
                observed_at_ms: mt0 + 200,
                terminal_id: Some("t-a".into()),
                turn_num: Some(1),
                source: "hook_post".into(),
            })
            .unwrap();
        store
            .finish_turn("t-a", "claude", Some(&ws_mt.id), 1, "done", mt0 + 500)
            .unwrap();

        // Interleaved turn on t-b strictly between ta1 and ta2!
        let (_tb1, _) = store
            .begin_or_continue_turn("t-b", "claude", Some(&ws_mt.id), 1, mt0 + 1_000, 0)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_mt.id.clone(),
                depot_path: None,
                rel_path: "Source/OtherTerm.cpp".into(),
                local_path: root.join("Source/OtherTerm.cpp").to_string_lossy().into_owned(),
                blob_sha: Some(sha_b1),
                existed: true,
                is_binary: false,
                mtime_ms: mt0 + 1_200,
                byte_len: 3,
                observed_at_ms: mt0 + 1_200,
                terminal_id: Some("t-b".into()),
                turn_num: Some(1),
                source: "hook_post".into(),
            })
            .unwrap();
        store
            .finish_turn("t-b", "claude", Some(&ws_mt.id), 1, "done", mt0 + 1_500)
            .unwrap();

        let (ta2, _) = store
            .begin_or_continue_turn("t-a", "claude", Some(&ws_mt.id), 2, mt0 + 2_000, 0)
            .unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_mt.id.clone(),
                depot_path: None,
                rel_path: "Source/A.cpp".into(),
                local_path: root.join("Source/A.cpp").to_string_lossy().into_owned(),
                blob_sha: Some(sha_a2.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: mt0 + 2_200,
                byte_len: 9,
                observed_at_ms: mt0 + 2_200,
                terminal_id: Some("t-a".into()),
                turn_num: Some(2),
                source: "hook_post".into(),
            })
            .unwrap();
        store
            .finish_turn("t-a", "claude", Some(&ws_mt.id), 2, "done", mt0 + 2_500)
            .unwrap();
        let (_ta3, _) = store
            .begin_or_continue_turn("t-a", "claude", Some(&ws_mt.id), 3, mt0 + 3_000, 0)
            .unwrap();
        store
            .finish_turn("t-a", "claude", Some(&ws_mt.id), 3, "done", mt0 + 3_500)
            .unwrap();

        // Query ta1..ta2 with terminal_filter = None: must isolate t-a and exclude t-b's turn & file!
        let mt_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws_mt),
            None,
            "last-turn",
            None,
            168,
            mt0 + 4_000,
            RecentReportOptions {
                from_turn_id: Some(ta1.id),
                to_turn_id: Some(ta2.id),
                ..Default::default()
            },
        )
        .unwrap();
        let mt_range = mt_rep.turn_range.as_ref().expect("expected turn_range");
        assert_eq!(
            mt_range.turn_count, 2,
            "same-terminal range without --terminal must exclude interleaved t-b turn"
        );
        assert!(
            mt_rep.files.iter().any(|f| f.rel_path == "Source/A.cpp"),
            "expected Source/A.cpp in range report"
        );
        assert!(
            !mt_rep.files.iter().any(|f| f.rel_path == "Source/OtherTerm.cpp"),
            "interleaved t-b hook edit must NOT leak into t-a range report"
        );

        // 5. Materialized-only frozen range (no in-range file_revisions, only prior_rev + turn_file_changes):
        //    both px recent and px file-diff must recover materialized after-state instead of prior_rev!
        let sha_m0 = store.put_content_blob(b"m0\n").unwrap();
        let sha_m2 = store.put_content_blob(b"m0\nm1\nm2\n").unwrap();
        store
            .insert_file_revision(&FileRevisionRecord {
                id: 0,
                workspace_id: ws_mt.id.clone(),
                depot_path: None,
                rel_path: "Source/MaterializedOnly.cpp".into(),
                local_path: root
                    .join("Source/MaterializedOnly.cpp")
                    .to_string_lossy()
                    .into_owned(),
                blob_sha: Some(sha_m0.clone()),
                existed: true,
                is_binary: false,
                mtime_ms: mt0 - 500,
                byte_len: 3,
                observed_at_ms: mt0 - 500,
                terminal_id: Some("t-a".into()),
                turn_num: Some(0),
                source: "tree_poll".into(),
            })
            .unwrap();
        store
            .save_materialized_turn_changes(
                ta2.id,
                "",
                2,
                0,
                mt0 + 2_500,
                &[TurnFileChangeRecord {
                    turn_id: ta2.id,
                    workspace_id: ws_mt.id.clone(),
                    depot_path: None,
                    rel_path: "Source/MaterializedOnly.cpp".into(),
                    local_path: root
                        .join("Source/MaterializedOnly.cpp")
                        .to_string_lossy()
                        .into_owned(),
                    cl_number: "".into(),
                    is_opened: false,
                    action: "edit".into(),
                    file_type: "text".into(),
                    added: 2,
                    deleted: 0,
                    is_binary: false,
                    baseline_source: "prior_rev".into(),
                    baseline_sha: Some(sha_m0),
                    existed_before: true,
                    current_sha: Some(sha_m2),
                    existed_after: true,
                    modified_at_ms: Some(mt0 + 2_200),
                    diff_truncated: false,
                    diff_lines_json: None,
                    diff_note: None,
                }],
            )
            .unwrap();

        let mat_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws_mt),
            None,
            "last-turn",
            None,
            168,
            mt0 + 4_000,
            RecentReportOptions {
                from_turn_id: Some(ta1.id),
                to_turn_id: Some(ta2.id),
                ..Default::default()
            },
        )
        .unwrap();
        let mat_file = mat_rep
            .files
            .iter()
            .find(|f| f.rel_path == "Source/MaterializedOnly.cpp")
            .expect("materialized-only file must appear even when prior_rev exists and in-range revisions were evicted");
        assert_eq!(mat_file.added, 2);
        assert_eq!(mat_file.deleted, 0);

        let mat_diff = compute_recent_file_diff_with_range(
            &store,
            &MockP4Runner::default(),
            &ws_mt,
            None,
            Some("Source/MaterializedOnly.cpp"),
            None,
            Some(ta1.id),
            Some(ta2.id),
            None,
            1500,
        )
        .unwrap();
        assert_eq!(mat_diff.added, 2);
        assert!(mat_diff.lines.iter().any(|l| l == "+m2"));

        // 6. Degenerate --from-turn X --to-turn X normalizes effective_window to "last-turn"
        let same_turn_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws_mt),
            None,
            "bogus-window",
            None,
            168,
            mt0 + 4_000,
            RecentReportOptions {
                from_turn_id: Some(ta1.id),
                to_turn_id: Some(ta1.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            same_turn_rep.effective_window, "last-turn",
            "--from-turn X --to-turn X must normalize effective_window to last-turn"
        );

        // 7. CL-filtered files_preview & >25-turn range truncation preservation
        store
            .save_materialized_turn_changes(
                ta1.id,
                "777",
                1,
                0,
                mt0 + 500,
                &[
                    TurnFileChangeRecord {
                        turn_id: ta1.id,
                        workspace_id: ws_mt.id.clone(),
                        depot_path: Some("//depot/Game/Source/Cl777.cpp".into()),
                        rel_path: "Source/Cl777.cpp".into(),
                        local_path: root.join("Source/Cl777.cpp").to_string_lossy().into_owned(),
                        cl_number: "777".into(),
                        is_opened: true,
                        action: "edit".into(),
                        file_type: "text".into(),
                        added: 1,
                        deleted: 0,
                        is_binary: false,
                        baseline_source: "turn_start".into(),
                        baseline_sha: None,
                        existed_before: false,
                        current_sha: Some(sha_a0.clone()),
                        existed_after: true,
                        modified_at_ms: Some(mt0 + 250),
                        diff_truncated: false,
                        diff_lines_json: None,
                        diff_note: None,
                    },
                    TurnFileChangeRecord {
                        turn_id: ta1.id,
                        workspace_id: ws_mt.id.clone(),
                        depot_path: Some("//depot/Game/Source/Cl888.cpp".into()),
                        rel_path: "Source/Cl888.cpp".into(),
                        local_path: root.join("Source/Cl888.cpp").to_string_lossy().into_owned(),
                        cl_number: "888".into(),
                        is_opened: true,
                        action: "edit".into(),
                        file_type: "text".into(),
                        added: 5,
                        deleted: 0,
                        is_binary: false,
                        baseline_source: "turn_start".into(),
                        baseline_sha: None,
                        existed_before: false,
                        current_sha: Some(sha_a0.clone()),
                        existed_after: true,
                        modified_at_ms: Some(mt0 + 260),
                        diff_truncated: false,
                        diff_lines_json: None,
                        diff_note: None,
                    },
                ],
            )
            .unwrap();
        // Add 26 newer turns on t-a so ta1 falls outside the newest 25 (AVAILABLE_TURNS_LIMIT)
        for idx in 4..=29 {
            let ts = mt0 + (idx as i64) * 1_000;
            let _ = store
                .begin_or_continue_turn("t-a", "claude", Some(&ws_mt.id), idx, ts, 0)
                .unwrap();
            store
                .finish_turn("t-a", "claude", Some(&ws_mt.id), idx, "done", ts + 500)
                .unwrap();
        }
        let deep_cl_rep = build_recent_report_at_with_options(
            &store,
            &MockP4Runner::default(),
            Some(&ws_mt),
            Some("t-a"),
            "last-turn",
            None,
            168,
            mt0 + 40_000,
            RecentReportOptions {
                from_turn_id: Some(ta1.id),
                to_turn_id: Some(ta2.id),
                cl_filter: Some("777".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let deep_range = deep_cl_rep.turn_range.as_ref().expect("expected deep turn_range");
        assert_eq!(
            deep_range.from_turn.files_preview,
            vec!["Cl777.cpp".to_string()],
            "CL-filtered >25th-turn --from-turn must preserve CL-scoped files_preview"
        );
    }

    #[test]
    fn test_tracking_marker_lifecycle_gc_pinning_multi_turn_reset_clear_and_file_diff() {
        let dir = tempfile::tempdir().unwrap();
        let ws1_root = dir.path().join("ws1");
        let ws2_root = dir.path().join("ws2");
        fs::create_dir_all(ws1_root.join("Source")).unwrap();
        fs::create_dir_all(ws2_root.join("Source")).unwrap();

        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let ws1 = WorkspaceRecord {
            id: "ws-mark-1".into(),
            name: "mark-ws-1".into(),
            root_path: ws1_root.to_string_lossy().into_owned(),
            p4client: "client_mark_1".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        let ws2 = WorkspaceRecord {
            id: "ws-mark-2".into(),
            name: "mark-ws-2".into(),
            root_path: ws2_root.to_string_lossy().into_owned(),
            p4client: "client_mark_2".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Tools".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws1).unwrap();
        store.upsert_workspace(&ws2).unwrap();

        let f_existing = ws1_root.join("Source/Combat.cpp");
        let f_revert = ws1_root.join("Source/Scratch.cpp");
        let f_new = ws1_root.join("Source/AddedAfterMark.cpp");
        let f_ws2 = ws2_root.join("Source/Tool.cpp");
        fs::write(&f_existing, "int hp = 1;\nint pre_mark_edit = 2;\n").unwrap();
        fs::write(&f_revert, "int temp = 0;\n").unwrap();
        fs::write(&f_ws2, "int tool = 1;\n").unwrap();

        store
            .replace_opened_files_for_client(
                &ws1.p4client,
                &[
                    crate::p4::models::OpenedFile {
                        depot_file: "//depot/Game/Source/Combat.cpp".into(),
                        client_file: Some(format!("//{}/Source/Combat.cpp", ws1.p4client)),
                        local_path: Some(f_existing.to_string_lossy().into_owned()),
                        rev: Some(1),
                        action: "edit".into(),
                        change: "100".into(),
                        file_type: "text".into(),
                        user: "alex".into(),
                        client: ws1.p4client.clone(),
                        have_rev: Some(1),
                        head_rev: Some(1),
                        our_lock: false,
                        other_lock: false,
                        exclusive: false,
                        unresolved: false,
                        other_opens: Vec::new(),
                    },
                    crate::p4::models::OpenedFile {
                        depot_file: "//depot/Game/Source/Scratch.cpp".into(),
                        client_file: Some(format!("//{}/Source/Scratch.cpp", ws1.p4client)),
                        local_path: Some(f_revert.to_string_lossy().into_owned()),
                        rev: Some(1),
                        action: "edit".into(),
                        change: "200".into(),
                        file_type: "text".into(),
                        user: "alex".into(),
                        client: ws1.p4client.clone(),
                        have_rev: Some(1),
                        head_rev: Some(1),
                        our_lock: false,
                        other_lock: false,
                        exclusive: false,
                        unresolved: false,
                        other_opens: Vec::new(),
                    },
                ],
            )
            .unwrap();
        store
            .replace_opened_files_for_client(
                &ws2.p4client,
                &[crate::p4::models::OpenedFile {
                    depot_file: "//depot/Tools/Source/Tool.cpp".into(),
                    client_file: Some(format!("//{}/Source/Tool.cpp", ws2.p4client)),
                    local_path: Some(f_ws2.to_string_lossy().into_owned()),
                    rev: Some(1),
                    action: "edit".into(),
                    change: "300".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: ws2.p4client.clone(),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: Vec::new(),
                }],
            )
            .unwrap();

        let runner = MockP4Runner::default();
        let t_base = 1_750_000_000_000i64;

        // Pre-marker turn #1 (must NOT appear in marker diff!)
        let _ = record_turn_start_with_budget(&store, &ws1, &[], "t1", "claude", 1, t_base - 10_000, 168, 32).unwrap();
        let _ = record_turn_end_with_budget(&store, &ws1, &[], "t1", "claude", 1, "done", t_base - 5_000, 168, 32).unwrap();

        // 1. Place tracking marker on ws1 right now -> 0 files changed immediately!
        let (summary, snap_n) =
            record_tracking_marker(&store, &ws1, &[], Some("t1"), "sprint", t_base).unwrap();
        assert_eq!(snap_n, 2);
        assert_eq!(summary.label, "sprint");
        assert_eq!(summary.anchor_logical_turn, Some(1));
        assert_eq!(summary.turns_since, 0);

        let rep0 = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_base + 500,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert_eq!(rep0.effective_window, "marker");
        assert!(rep0.files.is_empty(), "pre-marker edits must NOT appear immediately after setting marker");
        assert!(rep0.tracking_marker.is_some());

        // 2. Two post-marker turns: edit Combat.cpp twice, edit+revert Scratch.cpp (net-0), create unopened AddedAfterMark.cpp
        let _ = record_turn_start_with_budget(&store, &ws1, &[], "t1", "claude", 2, t_base + 1_000, 168, 32).unwrap();
        fs::write(&f_existing, "int hp = 1;\nint pre_mark_edit = 2;\nint after1 = 3;\n").unwrap();
        fs::write(&f_revert, "int temp = 999;\n").unwrap();
        let _ = record_turn_end_with_budget(&store, &ws1, &[], "t1", "claude", 2, "done", t_base + 2_000, 168, 32).unwrap();

        let _ = record_turn_start_with_budget(&store, &ws1, &[], "t1", "claude", 3, t_base + 3_000, 168, 32).unwrap();
        fs::write(&f_existing, "int hp = 1;\nint pre_mark_edit = 2;\nint after1 = 3;\nint after2 = 4;\n").unwrap();
        // Revert Scratch.cpp back to exact marker baseline -> net-0!
        fs::write(&f_revert, "int temp = 0;\n").unwrap();
        let _ = record_hook_edit(&store, &ws1, &[], &f_new, "pre", Some("t1"), t_base + 3_400).unwrap();
        fs::write(&f_new, "int added_new = 7;\n").unwrap();
        let _ = record_hook_edit(&store, &ws1, &[], &f_new, "post", Some("t1"), t_base + 3_500).unwrap();
        let _ = record_turn_end_with_budget(&store, &ws1, &[], "t1", "claude", 3, "done", t_base + 4_000, 168, 32).unwrap();

        let rep_after = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_base + 5_000,
            RecentReportOptions {
                include_diffs: true,
                ..Default::default()
            },
        )
        .unwrap();
        let m_info = rep_after.tracking_marker.as_ref().expect("expected tracking_marker");
        assert_eq!(m_info.turns_since, 2);
        let paths: Vec<&str> = rep_after.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(paths.contains(&"Source/Combat.cpp"), "paths={paths:?}");
        assert!(paths.contains(&"Source/AddedAfterMark.cpp"), "paths={paths:?}");
        assert!(!paths.contains(&"Source/Scratch.cpp"), "reverted net-0 file must be omitted: paths={paths:?}");
        let combat = rep_after.files.iter().find(|f| f.rel_path == "Source/Combat.cpp").unwrap();
        assert_eq!(combat.added, 2);
        assert_eq!(combat.deleted, 0);
        assert_eq!(combat.baseline_source, "marker_start");
        let inline = combat.diff.as_ref().expect("expected inline marker diff");
        assert_eq!(inline.diff_basis, "marker");
        assert_eq!(inline.basis_label, "Tracked (marker_start)");
        assert!(inline.lines.iter().any(|l| l == "+int after1 = 3;"));
        assert!(inline.lines.iter().any(|l| l == "+int after2 = 4;"));
        assert!(!inline.lines.iter().any(|l| l == "+int pre_mark_edit = 2;"));

        // CL filter on marker window restricts strictly to CL 100
        let rep_cl = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_base + 5_000,
            RecentReportOptions {
                cl_filter: Some("100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_cl.files.len(), 1);
        assert_eq!(rep_cl.files[0].rel_path, "Source/Combat.cpp");

        // Regular last-turn report ALSO surfaces active tracking_marker metadata!
        let rep_last_turn = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            Some("t1"),
            "last-turn",
            None,
            168,
            t_base + 5_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert_eq!(rep_last_turn.tracking_marker.as_ref().map(|m| m.turns_since), Some(2));

        // 3. Aggressive prune (30 days later) MUST keep marker baseline blobs pinned!
        let _ = store
            .prune_recent_history_with_budget(1, 1, 1024, t_base + 30 * 86_400_000)
            .unwrap();
        let file_diff = compute_recent_file_diff_with_marker(
            &store,
            &runner,
            &ws1,
            None,
            Some("Source/Combat.cpp"),
            None,
            None,
            None,
            None,
            true,
            1500,
        )
        .unwrap();
        assert_eq!(file_diff.diff_basis.as_deref(), Some("marker"));
        assert_eq!(file_diff.basis_label.as_deref(), Some("Tracked (marker_start)"));
        assert_eq!(file_diff.added, 2);
        assert!(file_diff.lines.iter().any(|l| l == "+int after2 = 4;"));

        // 4. Multi-workspace marker evaluation when ws_filter = None
        let _ = record_tracking_marker(&store, &ws2, &[], None, "", t_base + 5_500).unwrap();
        fs::write(&f_ws2, "int tool = 1;\nint tool2 = 2;\n").unwrap();
        let rep_all_ws = build_recent_report_at_with_options(
            &store,
            &runner,
            None,
            None,
            "marker",
            None,
            168,
            t_base + 6_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert_eq!(rep_all_ws.tracking_marker.as_ref().map(|m| m.active_workspace_count), Some(2));
        assert!(rep_all_ws.files.iter().any(|f| f.rel_path == "Source/Combat.cpp"));
        assert!(rep_all_ws.files.iter().any(|f| f.rel_path == "Source/Tool.cpp"));

        // 5. Reset marker on ws1 -> snaps baseline to current working copy -> 0 files changed on ws1
        let _ = record_tracking_marker(&store, &ws1, &[], Some("t1"), "", t_base + 7_000).unwrap();
        let rep_reset = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_base + 7_500,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert!(rep_reset.files.is_empty(), "resetting marker must snap baseline to current disk");

        // 6. Clear markers -> empty report with clean fallback note & file-diff --since-marker errors cleanly
        assert_eq!(store.clear_all_tracking_markers().unwrap(), 2);
        let rep_cleared = build_recent_report_at_with_options(
            &store,
            &runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_base + 8_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        assert!(rep_cleared.tracking_marker.is_none());
        assert!(rep_cleared.files.is_empty());
        assert!(rep_cleared.fallback_note.as_deref().unwrap_or("").contains("No active tracking marker"));

        let err = compute_recent_file_diff_with_marker(
            &store,
            &runner,
            &ws1,
            None,
            Some("Source/Combat.cpp"),
            None,
            None,
            None,
            None,
            true,
            1500,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no active tracking marker"));

        // 7. Post-clear GC reclamation: marker baseline blob is now unreferenced and deleted by prune!
        let orphan_sha = store.put_content_blob(b"marker_pinned_only_content\n").unwrap();
        let m_gc = crate::store::TrackingMarkerRecord {
            workspace_id: ws1.id.clone(),
            started_at_ms: t_base + 9_000,
            label: "gc-test".into(),
            anchor_turn_id: None,
            anchor_logical_turn: None,
            terminal_id: None,
        };
        store
            .set_tracking_marker(
                &m_gc,
                &[crate::store::TrackingMarkerBaselineRecord {
                    workspace_id: ws1.id.clone(),
                    rel_path: "Source/GcPinned.cpp".into(),
                    depot_path: None,
                    local_path: ws1_root.join("Source/GcPinned.cpp").to_string_lossy().into_owned(),
                    baseline_sha: Some(orphan_sha.clone()),
                    existed: true,
                }],
            )
            .unwrap();
        let _ = store
            .prune_recent_history_with_budget(1, 1, 1024, t_base + 60 * 86_400_000)
            .unwrap();
        assert!(
            store.get_content_blob(&orphan_sha).unwrap().is_some(),
            "blob referenced by active tracking_marker_baselines must survive GC"
        );
        assert!(store.clear_tracking_marker(&ws1.id).unwrap());
        let _ = store
            .prune_recent_history_with_budget(1, 1, 1024, t_base + 61 * 86_400_000)
            .unwrap();
        assert!(
            store.get_content_blob(&orphan_sha).unwrap().is_none(),
            "blob must be reclaimed by GC after clearing tracking marker"
        );

        // 8. Priority 3 (post-marker hook_pre) & Priority 4 (p4_have fallback) for files opened AFTER marker
        let f_hook_late = ws1_root.join("Source/OpenedAfterHook.cpp");
        let f_p4_late = ws1_root.join("Source/OpenedAfterP4Have.cpp");
        fs::write(&f_hook_late, "int orig = 1;\n").unwrap();
        fs::write(&f_p4_late, "int have_v1 = 1;\nint post_mark = 2;\n").unwrap();
        let t_late = t_base + 100_000;
        let _ = record_tracking_marker(&store, &ws1, &[], Some("t1"), "late", t_late).unwrap();
        // Register f_p4_late as opened AFTER marker was placed (no marker_baseline, no prior_rev, no hook_pre -> p4_have!)
        store
            .replace_opened_files_for_client(
                &ws1.p4client,
                &[crate::p4::models::OpenedFile {
                    depot_file: "//depot/Game/Source/OpenedAfterP4Have.cpp".into(),
                    client_file: Some(format!("//{}/Source/OpenedAfterP4Have.cpp", ws1.p4client)),
                    local_path: Some(f_p4_late.to_string_lossy().into_owned()),
                    rev: Some(1),
                    action: "edit".into(),
                    change: "100".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: ws1.p4client.clone(),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: Vec::new(),
                }],
            )
            .unwrap();
        // Hook-edit f_hook_late AFTER marker -> Priority 3 hook_pre baseline!
        let _ = record_hook_edit(&store, &ws1, &[], &f_hook_late, "pre", Some("t1"), t_late + 500).unwrap();
        fs::write(&f_hook_late, "int orig = 1;\nint hook_added = 9;\n").unwrap();
        let _ = record_hook_edit(&store, &ws1, &[], &f_hook_late, "post", Some("t1"), t_late + 600).unwrap();

        let p4_runner = MockP4Runner::default().with_response(
            "print -q //depot/Game/Source/OpenedAfterP4Have.cpp#1",
            "int have_v1 = 1;\n",
        );
        let rep_late = build_recent_report_at_with_options(
            &store,
            &p4_runner,
            Some(&ws1),
            None,
            "marker",
            None,
            168,
            t_late + 2_000,
            RecentReportOptions::default(),
        )
        .unwrap();
        let hook_f = rep_late
            .files
            .iter()
            .find(|f| f.rel_path == "Source/OpenedAfterHook.cpp")
            .expect("expected hook_pre post-marker file");
        assert_eq!(hook_f.baseline_source, "hook_pre");
        assert_eq!(hook_f.added, 1);

        let p4_f = rep_late
            .files
            .iter()
            .find(|f| f.rel_path == "Source/OpenedAfterP4Have.cpp")
            .expect("expected p4_have fallback post-marker file");
        assert_eq!(p4_f.baseline_source, "p4_have");
        assert_eq!(p4_f.added, 1);

        // 9. Windows case-insensitive marker baseline lookup
        let ws_win = WorkspaceRecord {
            id: "ws-mark-win".into(),
            name: "mark-win".into(),
            root_path: r"C:\Work\Game".into(),
            p4client: "client_mark_win".into(),
            p4port: "localhost:1666".into(),
            p4user: "alex".into(),
            stream_or_depot: "//depot/Game".into(),
            role: "worker".into(),
            updated_at: "2027-01-01T00:00:00Z".into(),
        };
        store.upsert_workspace(&ws_win).unwrap();
        let win_sha = store.put_content_blob(b"win_v1\n").unwrap();
        store
            .set_tracking_marker(
                &crate::store::TrackingMarkerRecord {
                    workspace_id: ws_win.id.clone(),
                    started_at_ms: t_late,
                    label: "win".into(),
                    anchor_turn_id: None,
                    anchor_logical_turn: None,
                    terminal_id: None,
                },
                &[crate::store::TrackingMarkerBaselineRecord {
                    workspace_id: ws_win.id.clone(),
                    rel_path: "Source/Player.cpp".into(),
                    depot_path: None,
                    local_path: r"C:\Work\Game\Source\Player.cpp".into(),
                    baseline_sha: Some(win_sha),
                    existed: true,
                }],
            )
            .unwrap();
        assert!(
            store
                .get_tracking_marker_baseline_ci(&ws_win.id, "source/player.cpp", true)
                .unwrap()
                .is_some(),
            "Windows CI lookup must match Source/Player.cpp with lowercase query"
        );
        assert!(
            store
                .get_tracking_marker_baseline_ci(&ws_win.id, "source/player.cpp", false)
                .unwrap()
                .is_none(),
            "POSIX case-sensitive lookup must not match different casing"
        );
    }
}
