pub mod diff;

use crate::cli::inspect::{
    derive_rel_path, is_binary_filetype, resolve_local_disk_path, sanitize_diff_line,
    FileDiffResult,
};
use crate::config::{build_ignore_globset, is_windows_path};
use crate::p4::{P4Client, P4Runner, P4Scope};
use crate::store::{
    AgentTurnRecord, CachedOpenedFile, DepotRevBlobRecord, FileRevisionRecord, Store,
    TurnFileBaselineRecord, TurnFileChangeRecord, WorkspaceRecord,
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
    let raw_str = raw_path.to_string_lossy();
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return None;
    }

    if is_windows_path(&ws.root_path) {
        if is_windows_path(trimmed) {
            let (root_str, cand_str) = if cfg!(windows) {
                (
                    canonicalize_best_effort(Path::new(&ws.root_path))
                        .to_string_lossy()
                        .to_string(),
                    canonicalize_best_effort(Path::new(trimmed))
                        .to_string_lossy()
                        .to_string(),
                )
            } else {
                (ws.root_path.clone(), trimmed.to_string())
            };
            let (root_prefix, root_segs) = split_windows_prefix_and_segs(&root_str)?;
            let (raw_prefix, raw_segs) = split_windows_prefix_and_segs(&cand_str)?;
            if root_prefix != raw_prefix || raw_segs.len() <= root_segs.len() {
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
            // POSIX absolute path cannot live under a Windows root
            None
        } else {
            let segs = resolve_lexical_segments(trimmed)?;
            Some(segs.join("/"))
        }
    } else {
        if is_windows_path(trimmed) {
            return None;
        }
        if trimmed.starts_with('/') {
            if !ws.root_path.starts_with('/') {
                return None;
            }
            let canon_root = canonicalize_best_effort(Path::new(&ws.root_path));
            let canon_raw = canonicalize_best_effort(Path::new(trimmed));
            let root_segs = posix_abs_segments(&canon_root)?;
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
            let segs = resolve_lexical_segments(trimmed)?;
            Some(segs.join("/"))
        }
    }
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
                                if !rel.is_empty() && !rel.contains("/../") && !rel.ends_with("/..") && !rel.starts_with("../") {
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
    if let Some(ref lp) = f.local_path {
        if !lp.is_empty() {
            if let Some(rel) = normalize_rel_path(ws, Path::new(lp)) {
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
    normalize_rel_path(ws, Path::new(&derived))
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
    let (turn, created) = store.begin_or_continue_turn(
        terminal_id,
        agent_name,
        Some(&ws.id),
        raw_turn,
        now_ms,
        BLOCKED_COALESCE_MS,
    )?;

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
    baseline_map: &HashMap<String, TurnFileBaselineRecord>,
    prior_rev_map: &HashMap<String, FileRevisionRecord>,
    hook_pre_map: &HashMap<String, &FileRevisionRecord>,
    now: i64,
) -> Result<ResolvedBaseline> {
    // Step 1: turn_file_baselines entry
    if let Some(b) = baseline_map.get(target_key) {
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
        let prior_meta = prior_rev_map.get(target_key);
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
    if let Some(rev) = prior_rev_map.get(target_key) {
        if let Some(res) = baseline_from_revision(store, rev, false, "prior_rev")? {
            return Ok(res);
        }
    }

    // Step 3: Earliest source == "hook_pre" revision during this turn (preloaded map)
    if let Some(rev) = hook_pre_map.get(target_key) {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cl_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialized_at_ms: Option<i64>,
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
            cl_number: (!r.cl_number.is_empty()).then(|| r.cl_number.clone()),
            materialized_at_ms: r.materialized_at_ms,
        }
    }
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
}

impl Default for RecentReportOptions {
    fn default() -> Self {
        Self {
            include_diffs: false,
            diff_limit: DEFAULT_INLINE_DIFF_LIMIT,
            cl_filter: None,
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
    pub available_turns: Vec<RecentTurnSummary>,
    pub files: Vec<RecentFileChange>,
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

/// Materialize a completed turn's changed files, CL attribution, and cached unified diffs
/// at turn end using only local SQLite state (zero Perforce RPCs).
fn materialize_completed_turn_on_end(
    store: &Store,
    ws: &WorkspaceRecord,
    turn: &AgentTurnRecord,
    now_ms: i64,
) -> Result<()> {
    let cutoff = turn.ended_at_ms.unwrap_or(now_ms);
    let norm_root = NormalizedRoot::new(ws);
    let raw_baselines = store.list_turn_baselines(turn.id)?;
    let baseline_map: HashMap<String, TurnFileBaselineRecord> = raw_baselines
        .into_iter()
        .map(|b| (norm_root.key(&b.rel_path), b))
        .collect();

    let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
    let mut opened_map: HashMap<String, (String, CachedOpenedFile)> =
        HashMap::with_capacity(opened_list.len());
    for o in opened_list {
        if let Some(rel) = norm_root.normalized_rel_for_opened(ws, &o) {
            opened_map.insert(norm_root.key(&rel), (rel, o));
        }
    }

    let prior_revs = store.latest_file_revisions_at_or_before_all(&ws.id, turn.started_at_ms)?;
    let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
        HashMap::with_capacity(prior_revs.len());
    for r in prior_revs {
        prior_rev_map.insert(norm_root.key(&r.rel_path), r);
    }

    let turn_revs = store.list_file_revisions_in_range(&ws.id, turn.started_at_ms, cutoff)?;
    let mut this_term_hook_keys: HashSet<String> = HashSet::new();
    let mut other_term_hook_keys: HashSet<String> = HashSet::new();
    let mut hook_pre_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
    let mut latest_in_turn_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
    for r in &turn_revs {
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
            match hook_pre_map.entry(k.clone()) {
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
        latest_in_turn_map.insert(k, r);
    }

    let mut cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)> = BTreeMap::new();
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
    for (k, (_, o)) in &opened_map {
        cand_paths.entry(k.clone()).and_modify(|e| {
            if e.1.is_none() {
                e.1 = Some(o.depot_path.clone());
            }
            if e.2.is_none() {
                e.2 = o.local_path.clone();
            }
        });
    }

    let mut inline_budget = InlineDiffBudget {
        per_file_limit: DEFAULT_INLINE_DIFF_LIMIT,
        remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
        diff_basis: "turn",
        basis_prefix: format!("Turn #{}", turn.logical_turn),
    };
    let offline_runner = crate::p4::MockP4Runner::default();
    let mut files: Vec<RecentFileChange> = Vec::new();

    for (k, (rel_path, depot_fallback, local_hint)) in cand_paths {
        if other_term_hook_keys.contains(&k) && !this_term_hook_keys.contains(&k) {
            if !this_term_hook_keys.is_empty() || !opened_map.contains_key(&k) {
                continue;
            }
        }
        let opened = opened_map.get(&k).map(|(_, o)| o);
        // Never trigger network p4 print during turn_end materialization; if an opened file
        // has no local baseline/prior_rev/hook_pre/depot_rev_blob, skip materializing so it
        // can still resolve cleanly via p4_have on read.
        if !baseline_map.contains_key(&k)
            && !prior_rev_map.contains_key(&k)
            && !hook_pre_map.contains_key(&k)
        {
            if let Some(o) = opened {
                if let Some(rev) = o.have_rev {
                    if rev > 0
                        && !is_no_have_action(&o.action)
                        && store.get_depot_rev_blob(&o.depot_path, rev)?.is_none()
                    {
                        return Ok(());
                    }
                }
            }
        }

        let baseline = resolve_baseline_for_turn_cached(
            store,
            &offline_runner,
            ws,
            &rel_path,
            &k,
            opened,
            &baseline_map,
            &prior_rev_map,
            &hook_pre_map,
            now_ms,
        )?;
        let after_rev = latest_in_turn_map
            .get(&k)
            .copied()
            .or_else(|| prior_rev_map.get(&k));
        let after = after_state_from_revision_lazy(after_rev, Some(&baseline));
        let disk_path = resolve_local_disk_path(
            ws,
            &rel_path,
            opened
                .and_then(|o| o.local_path.as_deref())
                .or(local_hint.as_deref()),
        );
        if let Some(change) = build_file_change(
            store,
            ws,
            &rel_path,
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

    let ws_active_cl = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.workspace_id == ws.id)
        .and_then(|s| s.active_cl);
    persist_materialized_turn(store, turn.id, &files, ws_active_cl, now_ms)?;
    Ok(())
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
                serde_json::from_str::<Vec<String>>(json_lines)
                    .ok()
                    .map(|mut lines| {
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
                        InlineFileDiff {
                            lines,
                            truncated,
                            note,
                            diff_basis: "turn".to_string(),
                            basis_label,
                        }
                    })
            } else {
                None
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

    if explicit_turn_id.is_none()
        && !matches!(
            norm_window.as_str(),
            "last-turn" | "live" | "5m" | "15m" | "1h" | "all"
        )
    {
        return Err(anyhow!(
            "unsupported --window `{window}`; expected one of: last-turn, live, 5m, 15m, 1h, all"
        ));
    }

    let ws_id_filter = ws_filter.map(|w| w.id.as_str());
    let cl_filter = options
        .cl_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut raw_turns =
        store.list_turns_filtered(terminal_filter, ws_id_filter, cl_filter, AVAILABLE_TURNS_LIMIT)?;

    let is_turn_window =
        explicit_turn_id.is_some() || norm_window == "last-turn" || norm_window == "live";

    let mut selected_turn: Option<AgentTurnRecord> = if let Some(tid) = explicit_turn_id {
        let found = store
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
        Some(found)
    } else if norm_window == "live" {
        raw_turns
            .iter()
            .find(|t| t.status == "working" || t.status == "blocked")
            .or_else(|| raw_turns.first())
            .cloned()
    } else if norm_window == "last-turn" {
        raw_turns.first().cloned()
    } else {
        None
    };

    let mut effective_window = norm_window.clone();
    let mut fallback_note: Option<String> = None;

    let mut files: Vec<RecentFileChange> = Vec::new();
    let mut resolved_ws_id = ws_filter.map(|w| w.id.clone());
    let mut resolved_ws_name = ws_filter.map(|w| w.name.clone());
    let real_now = now_ms();

    if is_turn_window {
        if let Some(ref mut turn) = selected_turn {
            let is_latest_turn = raw_turns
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

            // O(1) materialized fast-path for frozen historical turns!
            if !use_live_disk && turn.materialized_at_ms.is_some() {
                let ws_by_id: HashMap<String, WorkspaceRecord> = target_workspaces
                    .into_iter()
                    .map(|w| (w.id.clone(), w))
                    .collect();
                files = load_materialized_turn_files(
                    store,
                    turn,
                    ws_id_filter,
                    cl_filter,
                    &ws_by_id,
                    &options,
                )?;
            } else {
                let raw_baselines = store.list_turn_baselines(turn.id)?;
                // When lazily materializing an unmaterialized historical turn, compute inline
                // diffs once so all subsequent reads and file-diff lookups hit SQLite cache.
                let can_materialize_hist = !use_live_disk
                    && turn.materialized_at_ms.is_none()
                    && cl_filter.is_none()
                    && (ws_filter.is_none()
                        || turn.workspace_id.as_deref() == ws_id_filter);
                let want_inline = options.include_diffs || can_materialize_hist;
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
                    let prior_revs =
                        store.latest_file_revisions_at_or_before_all(&ws.id, turn.started_at_ms)?;
                    let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
                        HashMap::with_capacity(prior_revs.len());
                    for r in prior_revs {
                        let k = norm_root.key(&r.rel_path);
                        prior_rev_map.insert(k, r);
                    }

                    // Bounded range query for revisions during [turn.started_at_ms, turn_end_cutoff]
                    let turn_revs = store.list_file_revisions_in_range(
                        &ws.id,
                        turn.started_at_ms,
                        turn_end_cutoff,
                    )?;

                    // Track hook-attributed edits, earliest hook_pre, and latest revision in turn
                    let mut this_term_hook_keys: HashSet<String> = HashSet::new();
                    let mut other_term_hook_keys: HashSet<String> = HashSet::new();
                    let mut hook_pre_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
                    let mut latest_in_turn_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
                    for r in &turn_revs {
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
                            match hook_pre_map.entry(k.clone()) {
                                std::collections::hash_map::Entry::Vacant(v) => {
                                    v.insert(r);
                                }
                                std::collections::hash_map::Entry::Occupied(mut o) => {
                                    if o.get().terminal_id.as_deref()
                                        != Some(turn.terminal_id.as_str())
                                        && r.terminal_id.as_deref()
                                            == Some(turn.terminal_id.as_str())
                                    {
                                        o.insert(r);
                                    }
                                }
                            }
                        }
                        latest_in_turn_map.insert(k, r);
                    }

                    // Candidate union: baselines + turn_revs (+ opened only for live/latest turns)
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
                        if use_live_disk {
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

                    // Parallel-prefetch any uncached p4_have baselines for files that will fall through to Step 4
                    let p4_fallback_items: Vec<(&str, &CachedOpenedFile)> = cand_paths
                        .iter()
                        .filter_map(|(k, (rel_path, _, _))| {
                            if other_term_hook_keys.contains(k) && !this_term_hook_keys.contains(k) {
                                if !this_term_hook_keys.is_empty() || !opened_map.contains_key(k) {
                                    return None;
                                }
                            }
                            if baseline_map.contains_key(k)
                                || prior_rev_map.contains_key(k)
                                || hook_pre_map.contains_key(k)
                            {
                                return None;
                            }
                            opened_map.get(k).map(|(_, o)| (rel_path.as_str(), o))
                        })
                        .collect();
                    if p4_fallback_items.len() >= 2 {
                        let _ = prefetch_p4_have_baselines(store, runner, ws, &p4_fallback_items, now);
                    }

                    for (k, (rel_path, depot_fallback, local_hint)) in cand_paths {
                        // Exclude paths claimed exclusively by a different terminal's hooks
                        if other_term_hook_keys.contains(&k) && !this_term_hook_keys.contains(&k) {
                            if !this_term_hook_keys.is_empty() || !opened_map.contains_key(&k) {
                                continue;
                            }
                        }

                        let opened = opened_map.get(&k).map(|(_, o)| o);
                        let baseline = resolve_baseline_for_turn_cached(
                            store,
                            runner,
                            ws,
                            &rel_path,
                            &k,
                            opened,
                            &baseline_map,
                            &prior_rev_map,
                            &hook_pre_map,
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
                        let after = if use_live_disk {
                            let known_rev = latest_in_turn_map
                                .get(&k)
                                .copied()
                                .or_else(|| prior_rev_map.get(&k));
                            read_live_after_state_with_hint(
                                &disk_path,
                                ftype,
                                known_rev,
                                Some(real_now),
                            )?
                        } else {
                            let after_rev = latest_in_turn_map
                                .get(&k)
                                .copied()
                                .or_else(|| prior_rev_map.get(&k));
                            after_state_from_revision_lazy(after_rev, Some(&baseline))
                        };

                        if let Some(change) = build_file_change(
                            store,
                            ws,
                            &rel_path,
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

                // Lazily materialize this frozen historical turn so every subsequent query is O(1)!
                if can_materialize_hist {
                    if let Ok(primary_cl) = persist_materialized_turn(store, turn.id, &files, None, now) {
                        if !primary_cl.is_empty() {
                            turn.cl_number = primary_cl;
                        }
                        turn.file_count = Some(files.len() as i64);
                        turn.materialized_at_ms = Some(now);
                        if let Some(rt) = raw_turns.iter_mut().find(|r| r.id == turn.id) {
                            rt.cl_number = turn.cl_number.clone();
                            rt.file_count = turn.file_count;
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
                    files.retain(|f| f.cl == want_cl);
                }
            }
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
                files.retain(|f| f.cl == want_cl);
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
            files.retain(|f| f.cl == want_cl);
        }
    }

    files.sort_by(|a, b| {
        b.modified_at_ms
            .cmp(&a.modified_at_ms)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let selected_id = selected_turn.as_ref().map(|t| t.id);
    let file_count = files.len();
    let turn_summary = selected_turn
        .as_ref()
        .map(|t| RecentTurnSummary::from_record(t, Some(file_count)));
    let estimated_counts =
        estimate_turn_file_counts_batch(store, &raw_turns, selected_id, ws_filter, cl_filter, now)?;
    let mut available_turns: Vec<RecentTurnSummary> = Vec::with_capacity(raw_turns.len());
    for t in &raw_turns {
        let fc = if Some(t.id) == selected_id {
            file_count
        } else {
            estimated_counts.get(&t.id).copied().unwrap_or(0)
        };
        available_turns.push(RecentTurnSummary::from_record(t, Some(fc)));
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
        available_turns,
        files,
    })
}

/// Batched O(R log R) file-count estimator across all `available_turns`.
/// Materialized turns read `agent_turns.file_count` directly in O(1) with ZERO SQL queries;
/// only unmaterialized turns fall back to the 3-query batched revision sweep.
fn estimate_turn_file_counts_batch(
    store: &Store,
    turns: &[AgentTurnRecord],
    selected_id: Option<i64>,
    ws_filter: Option<&WorkspaceRecord>,
    cl_filter: Option<&str>,
    now: i64,
) -> Result<HashMap<i64, usize>> {
    let mut counts: HashMap<i64, usize> = HashMap::with_capacity(turns.len());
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
                counts.insert(t.id, fc.max(0) as usize);
                continue;
            }
        }
        if t.materialized_at_ms.is_some() {
            // Even with ws/cl filter, indexed turn_file_changes count is instant
            let filtered = store.list_turn_file_changes(t.id, ws_id_filter, cl_filter)?;
            counts.insert(t.id, filtered.len());
            continue;
        }
        pending_turns.push(t);
    }

    if pending_turns.is_empty() {
        return Ok(counts);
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
                }
            }
        }

        counts.insert(turn.id, changed_count);
    }

    Ok(counts)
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
    if depot_opt.is_none() && rel_opt.is_none() {
        return Err(anyhow!("either --depot or --rel-path must be provided"));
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

    let (baseline, after, diff_basis, basis_label) = if let Some(turn_id) = since_turn_id {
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
                cl_filter: None,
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
                cl_filter: None,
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
                cl_filter: Some("101".to_string()),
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
}
