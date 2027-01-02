use super::{
    baseline_from_revision, baseline_from_turn_baseline_rec, build_file_change,
    candidate_matches_cl_filter, file_change_matches_cl_filter, prefetch_p4_have_baselines,
    read_live_after_state, read_live_after_state_with_hint, resolve_p4_have_baseline,
    snapshot_workspace_files, InlineDiffBudget, NormalizedRoot, RecentFileChange,
    RecentReportOptions, ResolvedBaseline, MAX_TOTAL_INLINE_DIFF_LINES,
};
use crate::cli::inspect::resolve_local_disk_path;
use crate::config::is_windows_path;
use crate::p4::P4Runner;
use crate::store::{
    CachedOpenedFile, FileRevisionRecord, Store, TrackingMarkerBaselineRecord,
    TrackingMarkerRecord, TurnFileBaselineRecord, WorkspaceRecord,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackingMarkerSummary {
    pub workspace_id: String,
    pub workspace_name: String,
    pub started_at_ms: i64,
    #[serde(default)]
    pub label: String,
    pub anchor_turn_id: Option<i64>,
    pub anchor_logical_turn: Option<i64>,
    pub turns_since: usize,
    pub baseline_file_count: usize,
    #[serde(default)]
    pub active_workspace_count: usize,
}

fn empty_new_file_baseline() -> ResolvedBaseline {
    ResolvedBaseline {
        sha: None,
        text: Some(String::new()),
        existed: false,
        is_binary: false,
        source: "new_file".to_string(),
        mtime_ms: None,
        byte_len: Some(0),
    }
}

fn baseline_from_marker_baseline_rec(
    b: &TrackingMarkerBaselineRecord,
    prior_rev: Option<&FileRevisionRecord>,
) -> ResolvedBaseline {
    if !b.existed {
        ResolvedBaseline {
            sha: None,
            text: Some(String::new()),
            existed: false,
            is_binary: false,
            source: "marker_start".to_string(),
            mtime_ms: None,
            byte_len: Some(0),
        }
    } else if b.baseline_sha.is_none() {
        ResolvedBaseline {
            sha: None,
            text: None,
            existed: true,
            is_binary: true,
            source: "marker_start".to_string(),
            mtime_ms: prior_rev.map(|r| r.mtime_ms),
            byte_len: prior_rev.map(|r| r.byte_len),
        }
    } else {
        ResolvedBaseline {
            sha: b.baseline_sha.clone(),
            text: None,
            existed: true,
            is_binary: false,
            source: "marker_start".to_string(),
            mtime_ms: prior_rev.map(|r| r.mtime_ms),
            byte_len: prior_rev.map(|r| r.byte_len),
        }
    }
}

/// Start (or reset) a persistent tracking marker for `ws` at `now_ms`.
/// Snapshots all opened and recently known workspace files into `tracking_marker_baselines`
/// so their blobs are pinned against GC until the user explicitly clears or resets the marker.
pub fn record_tracking_marker(
    store: &Store,
    ws: &WorkspaceRecord,
    ignore_patterns: &[String],
    terminal_id: Option<&str>,
    label: &str,
    now_ms: i64,
) -> Result<(TrackingMarkerSummary, usize)> {
    let revisions = snapshot_workspace_files(
        store,
        ws,
        ignore_patterns,
        terminal_id,
        None,
        "marker_start",
        now_ms,
    )?;

    let latest_turn = store.list_turns(None, Some(&ws.id), 1)?.into_iter().next();
    let baselines: Vec<TrackingMarkerBaselineRecord> = revisions
        .iter()
        .map(|rev| TrackingMarkerBaselineRecord {
            workspace_id: ws.id.clone(),
            rel_path: rev.rel_path.clone(),
            depot_path: rev.depot_path.clone(),
            local_path: rev.local_path.clone(),
            baseline_sha: rev.blob_sha.clone(),
            existed: rev.existed,
        })
        .collect();

    let marker = TrackingMarkerRecord {
        workspace_id: ws.id.clone(),
        started_at_ms: now_ms,
        label: label.trim().to_string(),
        anchor_turn_id: latest_turn.as_ref().map(|t| t.id),
        anchor_logical_turn: latest_turn.as_ref().map(|t| t.logical_turn),
        terminal_id: terminal_id.map(str::to_string),
    };
    store.set_tracking_marker(&marker, &baselines)?;

    let summary = TrackingMarkerSummary {
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        started_at_ms: marker.started_at_ms,
        label: marker.label,
        anchor_turn_id: marker.anchor_turn_id,
        anchor_logical_turn: marker.anchor_logical_turn,
        turns_since: 0,
        baseline_file_count: baselines.len(),
        active_workspace_count: 1,
    };
    Ok((summary, baselines.len()))
}

pub fn summarize_tracking_marker(
    store: &Store,
    ws_filter: Option<&WorkspaceRecord>,
) -> Result<Option<TrackingMarkerSummary>> {
    if let Some(ws) = ws_filter {
        let Some(marker) = store.get_tracking_marker(&ws.id)? else {
            return Ok(None);
        };
        let turns_since = store.count_turns_since(Some(&ws.id), marker.started_at_ms)?;
        let baseline_file_count = store.count_tracking_marker_baselines(&ws.id)?;
        return Ok(Some(TrackingMarkerSummary {
            workspace_id: ws.id.clone(),
            workspace_name: ws.name.clone(),
            started_at_ms: marker.started_at_ms,
            label: marker.label,
            anchor_turn_id: marker.anchor_turn_id,
            anchor_logical_turn: marker.anchor_logical_turn,
            turns_since,
            baseline_file_count,
            active_workspace_count: 1,
        }));
    }

    let markers = store.list_tracking_markers()?;
    if markers.is_empty() {
        return Ok(None);
    }
    let active_workspace_count = markers.len();
    let first = &markers[0];
    let first_ws_name = store
        .get_workspace_by_id_or_name(&first.workspace_id)?
        .map(|w| w.name)
        .unwrap_or_else(|| first.workspace_id.clone());

    let mut total_turns = 0usize;
    let mut total_baselines = 0usize;
    let mut latest_started_at_ms = first.started_at_ms;
    for m in &markers {
        total_turns += store.count_turns_since(Some(&m.workspace_id), m.started_at_ms)?;
        total_baselines += store.count_tracking_marker_baselines(&m.workspace_id)?;
        if m.started_at_ms > latest_started_at_ms {
            latest_started_at_ms = m.started_at_ms;
        }
    }

    Ok(Some(TrackingMarkerSummary {
        workspace_id: first.workspace_id.clone(),
        workspace_name: if active_workspace_count == 1 {
            first_ws_name
        } else {
            format!("{active_workspace_count} workspaces")
        },
        started_at_ms: latest_started_at_ms,
        label: first.label.clone(),
        anchor_turn_id: first.anchor_turn_id,
        anchor_logical_turn: first.anchor_logical_turn,
        turns_since: total_turns,
        baseline_file_count: total_baselines,
        active_workspace_count,
    }))
}

fn is_valid_post_marker_turn_baseline(b_started_ms: i64, first_rev_ms: Option<i64>) -> bool {
    first_rev_ms.is_none_or(|rev_ms| b_started_ms <= rev_ms)
}

fn is_valid_post_marker_hook_pre(rev: &FileRevisionRecord, first_rev_ms: Option<i64>) -> bool {
    first_rev_ms.is_none_or(|rev_ms| rev.observed_at_ms <= rev_ms)
}

fn has_local_marker_baseline(
    marker_baseline: Option<&TrackingMarkerBaselineRecord>,
    prior_rev: Option<&FileRevisionRecord>,
    post_turn_baseline: Option<(&TurnFileBaselineRecord, i64)>,
    hook_pre: Option<&FileRevisionRecord>,
    first_rev_ms: Option<i64>,
) -> bool {
    if marker_baseline.is_some() || prior_rev.is_some() {
        return true;
    }
    if let Some((_, b_started_ms)) = post_turn_baseline {
        if is_valid_post_marker_turn_baseline(b_started_ms, first_rev_ms) {
            return true;
        }
    }
    if let Some(rev) = hook_pre {
        if is_valid_post_marker_hook_pre(rev, first_rev_ms) {
            return true;
        }
    }
    false
}

/// Shared chronological baseline resolver for tracking-marker diffs used by BOTH
/// `evaluate_marker_files` (`px recent --window marker`) and `compute_marker_file_diff`
/// (`px file-diff --since-marker`).
///
/// Priority order:
/// 1. Exact `tracking_marker_baselines` snapshot captured at `marker.started_at_ms` (`marker_start`)
/// 2. `prior_rev` at or before `marker.started_at_ms` (`prior_rev`)
/// 3. Earliest chronologically valid pre-change baseline after `marker.started_at_ms`
///    (a post-marker turn's `turn_start` baseline or `hook_pre`, only if no earlier post-marker revision exists)
/// 4. `p4_have` fallback (for files opened after the marker was placed)
/// 5. `new_file`
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_marker_file_baseline(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    rel_path: &str,
    opened: Option<&CachedOpenedFile>,
    marker_baseline: Option<&TrackingMarkerBaselineRecord>,
    prior_rev: Option<&FileRevisionRecord>,
    post_turn_baseline: Option<(&TurnFileBaselineRecord, i64)>,
    hook_pre: Option<&FileRevisionRecord>,
    first_rev_ms: Option<i64>,
    now: i64,
) -> Result<ResolvedBaseline> {
    if let Some(b) = marker_baseline {
        return Ok(baseline_from_marker_baseline_rec(b, prior_rev));
    }
    if let Some(rev) = prior_rev {
        if let Some(res) = baseline_from_revision(store, rev, false, "prior_rev")? {
            return Ok(res);
        }
        return Ok(empty_new_file_baseline());
    }

    let mut best: Option<(i64, u8, ResolvedBaseline)> = None;
    let mut consider = |ts: i64, rank: u8, cand: ResolvedBaseline| {
        let replace = match &best {
            None => true,
            Some((best_ts, best_rank, _)) => (ts, rank) < (*best_ts, *best_rank),
        };
        if replace {
            best = Some((ts, rank, cand));
        }
    };

    if let Some((b, b_started_ms)) = post_turn_baseline {
        if is_valid_post_marker_turn_baseline(b_started_ms, first_rev_ms) {
            consider(b_started_ms, 0, baseline_from_turn_baseline_rec(b));
        }
    }

    if let Some(rev) = hook_pre {
        if is_valid_post_marker_hook_pre(rev, first_rev_ms) {
            let res = baseline_from_revision(store, rev, false, "hook_pre")?
                .unwrap_or_else(empty_new_file_baseline);
            consider(rev.observed_at_ms, 1, res);
        }
    }

    if let Some((_, _, chosen)) = best {
        return Ok(chosen);
    }

    if let Some(o) = opened {
        if let Some(res) = resolve_p4_have_baseline(store, runner, ws, rel_path, o, now, false)? {
            return Ok(res);
        }
    }

    Ok(empty_new_file_baseline())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_marker_files(
    store: &Store,
    runner: &dyn P4Runner,
    ws_filter: Option<&WorkspaceRecord>,
    cl_filter: Option<&str>,
    now: i64,
    real_now: i64,
    options: &RecentReportOptions,
) -> Result<(
    Vec<RecentFileChange>,
    Option<TrackingMarkerSummary>,
    Option<String>,
    Option<String>,
)> {
    let targets: Vec<(WorkspaceRecord, TrackingMarkerRecord)> = if let Some(ws) = ws_filter {
        if let Some(m) = store.get_tracking_marker(&ws.id)? {
            vec![(ws.clone(), m)]
        } else {
            Vec::new()
        }
    } else {
        let mut out = Vec::new();
        for m in store.list_tracking_markers()? {
            if let Some(ws) = store.get_workspace_by_id_or_name(&m.workspace_id)? {
                out.push((ws, m));
            }
        }
        out
    };

    if targets.is_empty() {
        return Ok((
            Vec::new(),
            None,
            ws_filter.map(|w| w.id.clone()),
            ws_filter.map(|w| w.name.clone()),
        ));
    }

    let summary = summarize_tracking_marker(store, ws_filter)?;
    let resolved_ws_id = if let Some(ws) = ws_filter {
        Some(ws.id.clone())
    } else if targets.len() == 1 {
        Some(targets[0].0.id.clone())
    } else {
        None
    };
    let resolved_ws_name = if let Some(ws) = ws_filter {
        Some(ws.name.clone())
    } else if targets.len() == 1 {
        Some(targets[0].0.name.clone())
    } else {
        None
    };

    let mut inline_budget = if options.include_diffs {
        Some(InlineDiffBudget {
            per_file_limit: options.diff_limit,
            remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
            diff_basis: "marker",
            basis_prefix: "Tracked".to_string(),
        })
    } else {
        None
    };

    let mut files: Vec<RecentFileChange> = Vec::new();

    for (ws, marker) in &targets {
        let norm_root = NormalizedRoot::new(ws);
        let opened_list = store.list_cached_opened_files(Some(&ws.p4client))?;
        let mut opened_map: HashMap<String, (String, CachedOpenedFile)> =
            HashMap::with_capacity(opened_list.len());
        for o in opened_list {
            if let Some(rel) = norm_root.normalized_rel_for_opened(ws, &o) {
                opened_map.insert(norm_root.key(&rel), (rel, o));
            }
        }

        let marker_baselines_vec = store.list_tracking_marker_baselines(&ws.id)?;
        let mut marker_baselines: HashMap<String, &TrackingMarkerBaselineRecord> =
            HashMap::with_capacity(marker_baselines_vec.len());
        for b in &marker_baselines_vec {
            marker_baselines.insert(norm_root.key(&b.rel_path), b);
        }

        let prior_revs =
            store.latest_file_revisions_at_or_before_all(&ws.id, marker.started_at_ms)?;
        let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
            HashMap::with_capacity(prior_revs.len());
        for r in prior_revs {
            prior_rev_map.insert(norm_root.key(&r.rel_path), r);
        }

        let post_revs = store.list_file_revisions_in_range(&ws.id, marker.started_at_ms, now)?;
        let mut first_rev_ms_map: HashMap<String, i64> = HashMap::new();
        let mut hook_pre_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        let mut latest_rev_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        for r in &post_revs {
            // Skip our own `marker_start` snapshot revision when tracking post-marker edits
            if r.source == "marker_start" && r.observed_at_ms <= marker.started_at_ms {
                continue;
            }
            let k = norm_root.key(&r.rel_path);
            first_rev_ms_map
                .entry(k.clone())
                .and_modify(|m| {
                    if r.observed_at_ms < *m {
                        *m = r.observed_at_ms;
                    }
                })
                .or_insert(r.observed_at_ms);
            if r.source == "hook_pre" {
                hook_pre_map.entry(k.clone()).or_insert(r);
            }
            latest_rev_map.insert(k, r);
        }

        // Batched lookup of baselines from any turns started at/after the marker
        let post_turns = store.list_turns_started_at_or_after(&ws.id, marker.started_at_ms)?;
        let post_turn_ids: Vec<i64> = post_turns.iter().map(|t| t.id).collect();
        let turn_started_by_id: HashMap<i64, (usize, i64)> = post_turns
            .iter()
            .enumerate()
            .map(|(idx, t)| (t.id, (idx, t.started_at_ms)))
            .collect();
        let mut post_turn_baselines_vec = store.list_turn_baselines_for_turns(&post_turn_ids)?;
        post_turn_baselines_vec.sort_by_key(|b| {
            turn_started_by_id
                .get(&b.turn_id)
                .map(|(idx, _)| *idx)
                .unwrap_or(usize::MAX)
        });
        let mut post_turn_baselines: HashMap<String, (&TurnFileBaselineRecord, i64)> =
            HashMap::new();
        for b in &post_turn_baselines_vec {
            if let Some(&(_, started_ms)) = turn_started_by_id.get(&b.turn_id) {
                post_turn_baselines
                    .entry(norm_root.key(&b.rel_path))
                    .or_insert((b, started_ms));
            }
        }

        let mut cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)> =
            BTreeMap::new();
        for (k, (rel, o)) in &opened_map {
            cand_paths.insert(
                k.clone(),
                (rel.clone(), Some(o.depot_path.clone()), o.local_path.clone()),
            );
        }
        for (k, b) in &marker_baselines {
            cand_paths
                .entry(k.clone())
                .and_modify(|e| {
                    if e.1.is_none() && b.depot_path.is_some() {
                        e.1 = b.depot_path.clone();
                    }
                })
                .or_insert_with(|| {
                    (
                        b.rel_path.clone(),
                        b.depot_path.clone(),
                        (!b.local_path.is_empty()).then(|| b.local_path.clone()),
                    )
                });
        }
        for r in &post_revs {
            if r.source == "marker_start" && r.observed_at_ms <= marker.started_at_ms {
                continue;
            }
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
                        (!r.local_path.is_empty()).then(|| r.local_path.clone()),
                    )
                });
        }

        if let Some(want_cl) = cl_filter {
            cand_paths.retain(|k, _| {
                let opened = opened_map.get(k).map(|(_, o)| o);
                candidate_matches_cl_filter(opened, Some(want_cl))
            });
        }

        let p4_fallback_items: Vec<(&str, &CachedOpenedFile)> = cand_paths
            .iter()
            .filter_map(|(k, (rel_path, _, _))| {
                if has_local_marker_baseline(
                    marker_baselines.get(k).copied(),
                    prior_rev_map.get(k),
                    post_turn_baselines.get(k).copied(),
                    hook_pre_map.get(k).copied(),
                    first_rev_ms_map.get(k).copied(),
                ) {
                    return None;
                }
                opened_map.get(k).map(|(_, o)| (rel_path.as_str(), o))
            })
            .collect();
        if p4_fallback_items.len() >= 2 {
            let _ = prefetch_p4_have_baselines(store, runner, ws, &p4_fallback_items, now);
        }

        for (k, (rel_path, depot_fallback, local_hint)) in &cand_paths {
            let opened = opened_map.get(k).map(|(_, o)| o);
            let baseline = resolve_marker_file_baseline(
                store,
                runner,
                ws,
                rel_path,
                opened,
                marker_baselines.get(k).copied(),
                prior_rev_map.get(k),
                post_turn_baselines.get(k).copied(),
                hook_pre_map.get(k).copied(),
                first_rev_ms_map.get(k).copied(),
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
            let known_rev = latest_rev_map
                .get(k)
                .copied()
                .or_else(|| prior_rev_map.get(k));
            let after = read_live_after_state_with_hint(&disk_path, ftype, known_rev, Some(real_now))?;

            if let Some(change) = build_file_change(
                store,
                ws,
                rel_path,
                &disk_path.to_string_lossy(),
                depot_fallback.as_deref(),
                opened,
                &baseline,
                &after,
                Some(marker.started_at_ms),
                inline_budget.as_mut(),
            )? {
                files.push(change);
            }
        }
    }

    if let Some(want_cl) = cl_filter {
        files.retain(|f| file_change_matches_cl_filter(f, want_cl));
    }

    Ok((files, summary, resolved_ws_id, resolved_ws_name))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_marker_file_diff_states(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    norm_root: &NormalizedRoot,
    rel_path: &str,
    disk_path: &std::path::Path,
    opened_meta: Option<&CachedOpenedFile>,
    ftype: Option<&str>,
    now: i64,
) -> Result<(ResolvedBaseline, super::AfterState, String, String)> {
    let marker = store
        .get_tracking_marker(&ws.id)?
        .ok_or_else(|| anyhow::anyhow!("no active tracking marker for workspace `{}`", ws.name))?;
    let is_win = is_windows_path(&ws.root_path);
    let target_key = norm_root.key(rel_path);

    let marker_baseline = store.get_tracking_marker_baseline_ci(&ws.id, rel_path, is_win)?;
    let prior_rev = store.latest_file_revision_at_or_before_ci(
        &ws.id,
        rel_path,
        marker.started_at_ms,
        is_win,
    )?;

    // Fast path: skip post-marker revision and turn-baseline queries when Priority 1/2 hits.
    let base = if marker_baseline.is_some() || prior_rev.is_some() {
        resolve_marker_file_baseline(
            store,
            runner,
            ws,
            rel_path,
            opened_meta,
            marker_baseline.as_ref(),
            prior_rev.as_ref(),
            None,
            None,
            None,
            now,
        )?
    } else {
        let post_revs = store.list_file_revisions_for_path_in_range_ci(
            &ws.id,
            rel_path,
            marker.started_at_ms,
            now,
            is_win,
        )?;
        let mut first_rev_ms: Option<i64> = None;
        let mut hook_pre: Option<&FileRevisionRecord> = None;
        for r in &post_revs {
            if r.source == "marker_start" && r.observed_at_ms <= marker.started_at_ms {
                continue;
            }
            first_rev_ms = Some(first_rev_ms.map_or(r.observed_at_ms, |m| m.min(r.observed_at_ms)));
            if r.source == "hook_pre" && hook_pre.is_none() {
                hook_pre = Some(r);
            }
        }

        let post_turns = store.list_turns_started_at_or_after(&ws.id, marker.started_at_ms)?;
        let post_turn_ids: Vec<i64> = post_turns.iter().map(|t| t.id).collect();
        let turn_started_by_id: HashMap<i64, (usize, i64)> = post_turns
            .iter()
            .enumerate()
            .map(|(idx, t)| (t.id, (idx, t.started_at_ms)))
            .collect();
        let mut all_post_baselines = store.list_turn_baselines_for_turns(&post_turn_ids)?;
        all_post_baselines.sort_by_key(|b| {
            turn_started_by_id
                .get(&b.turn_id)
                .map(|(idx, _)| *idx)
                .unwrap_or(usize::MAX)
        });
        let post_turn_baseline = all_post_baselines
            .iter()
            .find(|b| norm_root.key(&b.rel_path) == target_key)
            .and_then(|b| {
                turn_started_by_id
                    .get(&b.turn_id)
                    .map(|&(_, started_ms)| (b, started_ms))
            });

        resolve_marker_file_baseline(
            store,
            runner,
            ws,
            rel_path,
            opened_meta,
            None,
            None,
            post_turn_baseline,
            hook_pre,
            first_rev_ms,
            now,
        )?
    };
    let aft = read_live_after_state(disk_path, ftype)?;
    let label = format!("Tracked ({})", base.source);
    Ok((base, aft, "marker".to_string(), label))
}
