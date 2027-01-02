use super::{
    after_state_from_revision_lazy, after_state_from_turn_file_change, baseline_from_revision,
    baseline_from_turn_baseline_rec, baseline_from_turn_file_change, build_file_change,
    candidate_matches_cl_filter, file_change_matches_cl_filter, prefetch_p4_have_baselines,
    read_live_after_state_with_hint, resolve_p4_have_baseline, InlineDiffBudget, NormalizedRoot,
    RecentFileChange, RecentReportOptions, ResolvedBaseline, MAX_TOTAL_INLINE_DIFF_LINES,
};
use crate::cli::inspect::resolve_local_disk_path;
use crate::p4::P4Runner;
use crate::store::{
    AgentTurnRecord, CachedOpenedFile, FileRevisionRecord, Store, TurnFileBaselineRecord,
    TurnFileChangeRecord, WorkspaceRecord,
};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub(super) fn order_turn_pair(
    a: AgentTurnRecord,
    b: AgentTurnRecord,
) -> (AgentTurnRecord, AgentTurnRecord) {
    if (a.started_at_ms, a.id) <= (b.started_at_ms, b.id) {
        (a, b)
    } else {
        (b, a)
    }
}

/// Derive the terminal scope for a turn span so both `px recent` and `px file-diff` isolate
/// same-terminal spans even when `--terminal` is omitted on the CLI.
pub(super) fn effective_span_terminal<'a>(
    start_turn: &'a AgentTurnRecord,
    end_turn: &'a AgentTurnRecord,
    terminal_filter: Option<&'a str>,
) -> Option<&'a str> {
    terminal_filter.or_else(|| {
        (start_turn.terminal_id == end_turn.terminal_id).then_some(start_turn.terminal_id.as_str())
    })
}

pub(super) fn collect_span_turns(
    store: &Store,
    start_turn: &AgentTurnRecord,
    end_turn: &AgentTurnRecord,
    terminal_filter: Option<&str>,
    ws_id_filter: Option<&str>,
) -> Result<Vec<AgentTurnRecord>> {
    let mut span = store.list_turns_in_range(
        terminal_filter,
        ws_id_filter,
        start_turn.started_at_ms,
        start_turn.id,
        end_turn.started_at_ms,
        end_turn.id,
    )?;
    if !span.iter().any(|t| t.id == start_turn.id) {
        span.push(start_turn.clone());
    }
    if !span.iter().any(|t| t.id == end_turn.id) {
        span.push(end_turn.clone());
    }
    span.sort_by(|a, b| a.started_at_ms.cmp(&b.started_at_ms).then_with(|| a.id.cmp(&b.id)));
    span.dedup_by_key(|t| t.id);
    Ok(span)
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

/// Shared validity predicates for mid-range pre-change baseline candidates.
/// Used by both `has_local_range_baseline` (for `p4 print` prefetch filtering)
/// and `resolve_range_file_baseline` so prefetch and resolution never drift.
fn is_valid_later_baseline(
    b_started_ms: i64,
    b_order: usize,
    earliest_fc: Option<(&TurnFileChangeRecord, i64, usize)>,
    first_rev_ms: Option<i64>,
) -> bool {
    first_rev_ms.is_none_or(|rev_ms| b_started_ms <= rev_ms)
        && earliest_fc.is_none_or(|(_, _, fc_order)| b_order <= fc_order)
}

fn is_valid_hook_pre(rev: &FileRevisionRecord, first_rev_ms: Option<i64>) -> bool {
    first_rev_ms.is_none_or(|rev_ms| rev.observed_at_ms <= rev_ms)
}

fn is_valid_fc_baseline(
    fc: &TurnFileChangeRecord,
    fc_started_ms: i64,
    first_rev_ms: Option<i64>,
) -> bool {
    first_rev_ms.is_none_or(|rev_ms| fc_started_ms <= rev_ms)
        && baseline_from_turn_file_change(fc).is_some()
}

fn has_local_range_baseline(
    start_baseline: Option<&TurnFileBaselineRecord>,
    prior_rev: Option<&FileRevisionRecord>,
    later_baseline: Option<(&TurnFileBaselineRecord, i64, usize)>,
    hook_pre: Option<&FileRevisionRecord>,
    earliest_fc: Option<(&TurnFileChangeRecord, i64, usize)>,
    first_rev_ms: Option<i64>,
) -> bool {
    if start_baseline.is_some() || prior_rev.is_some() {
        return true;
    }
    if let Some((_, b_started_ms, b_order)) = later_baseline {
        if is_valid_later_baseline(b_started_ms, b_order, earliest_fc, first_rev_ms) {
            return true;
        }
    }
    if let Some(rev) = hook_pre {
        if is_valid_hook_pre(rev, first_rev_ms) {
            return true;
        }
    }
    if let Some((fc, fc_started_ms, _)) = earliest_fc {
        if is_valid_fc_baseline(fc, fc_started_ms, first_rev_ms) {
            return true;
        }
    }
    false
}

/// Shared chronological range baseline resolver used by BOTH `evaluate_turn_range_files`
/// and `compute_recent_file_diff_with_range`.
///
/// Priority order:
/// 1. `start_turn` baseline (`turn_start`)
/// 2. `prior_rev` at or before `start_turn.started_at_ms` (`prior_rev`)
/// 3. Earliest chronologically valid mid-range pre-change baseline (`hook_pre`, `earliest_fc`,
///    or a later turn's `turn_start` baseline ONLY when no earlier revision or materialized change
///    already touched the file before that later turn started)
/// 4. `p4_have` fallback (for opened files)
/// 5. `new_file`
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_range_file_baseline(
    store: &Store,
    runner: &dyn P4Runner,
    ws: &WorkspaceRecord,
    rel_path: &str,
    opened: Option<&CachedOpenedFile>,
    start_baseline: Option<&TurnFileBaselineRecord>,
    prior_rev: Option<&FileRevisionRecord>,
    later_baseline: Option<(&TurnFileBaselineRecord, i64, usize)>,
    hook_pre: Option<&FileRevisionRecord>,
    earliest_fc: Option<(&TurnFileChangeRecord, i64, usize)>,
    first_rev_ms: Option<i64>,
    now: i64,
) -> Result<ResolvedBaseline> {
    if let Some(b) = start_baseline {
        return Ok(baseline_from_turn_baseline_rec(b));
    }
    if let Some(rev) = prior_rev {
        if let Some(res) = baseline_from_revision(store, rev, false, "prior_rev")? {
            return Ok(res);
        }
        return Ok(empty_new_file_baseline());
    }

    // Collect valid mid-range candidates with `(timestamp_ms, rank, ResolvedBaseline)`
    // where smaller `(timestamp_ms, rank)` wins.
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

    if let Some((b, b_started_ms, b_order)) = later_baseline {
        if is_valid_later_baseline(b_started_ms, b_order, earliest_fc, first_rev_ms) {
            consider(b_started_ms, 0, baseline_from_turn_baseline_rec(b));
        }
    }

    if let Some(rev) = hook_pre {
        if is_valid_hook_pre(rev, first_rev_ms) {
            let res = baseline_from_revision(store, rev, false, "hook_pre")?
                .unwrap_or_else(empty_new_file_baseline);
            consider(rev.observed_at_ms, 1, res);
        }
    }

    if let Some((fc, fc_started_ms, _)) = earliest_fc {
        if is_valid_fc_baseline(fc, fc_started_ms, first_rev_ms) {
            if let Some(res) = baseline_from_turn_file_change(fc) {
                consider(fc_started_ms, 2, res);
            }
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
pub(super) fn evaluate_turn_range_files(
    store: &Store,
    runner: &dyn P4Runner,
    start_turn: &AgentTurnRecord,
    end_turn: &AgentTurnRecord,
    raw_turns: &[AgentTurnRecord],
    ws_filter: Option<&WorkspaceRecord>,
    terminal_filter: Option<&str>,
    ws_id_filter: Option<&str>,
    cl_filter: Option<&str>,
    now: i64,
    real_now: i64,
    options: &RecentReportOptions,
) -> Result<(
    Vec<RecentFileChange>,
    Option<String>,
    Option<String>,
    usize,
    bool,
)> {
    let span_term = effective_span_terminal(start_turn, end_turn, terminal_filter);
    let span_turns = collect_span_turns(
        store,
        start_turn,
        end_turn,
        span_term,
        ws_id_filter,
    )?;
    let turn_count = span_turns.len().max(2);

    // Check workspace-wide latest turn (not just per-terminal) so a bounded historical range
    // on terminal t1 never reads live disk after terminal t2 wrote a newer turn on the same ws.
    let is_latest_for_ws = store
        .list_turns(None, end_turn.workspace_id.as_deref(), 1)?
        .first()
        .map(|t| t.id == end_turn.id)
        .unwrap_or(true);
    let is_to_latest = raw_turns
        .first()
        .map(|t| t.id == end_turn.id)
        .unwrap_or(is_latest_for_ws)
        && is_latest_for_ws;
    let end_is_live = end_turn.status == "working" || end_turn.status == "blocked";
    let use_live_disk = end_is_live || is_to_latest;
    let range_cutoff = if use_live_disk {
        now
    } else {
        end_turn.ended_at_ms.unwrap_or(now)
    };

    let mut resolved_ws_id = ws_filter.map(|w| w.id.clone());
    let mut resolved_ws_name = ws_filter.map(|w| w.name.clone());

    let target_workspaces: Vec<WorkspaceRecord> = if let Some(ws) = ws_filter {
        vec![ws.clone()]
    } else {
        let mut ws_ids: Vec<String> = Vec::new();
        let mut any_unscoped = false;
        for t in &span_turns {
            if let Some(ref wid) = t.workspace_id {
                if !ws_ids.iter().any(|x| x == wid) {
                    ws_ids.push(wid.clone());
                }
            } else {
                any_unscoped = true;
            }
        }
        if any_unscoped || ws_ids.is_empty() {
            store.list_workspaces()?
        } else {
            let mut found = Vec::with_capacity(ws_ids.len());
            for wid in &ws_ids {
                if let Some(ws) = store.get_workspace_by_id_or_name(wid)? {
                    found.push(ws);
                }
            }
            if found.len() == 1 {
                resolved_ws_id = Some(found[0].id.clone());
                resolved_ws_name = Some(found[0].name.clone());
            }
            if found.is_empty() {
                store.list_workspaces()?
            } else {
                found
            }
        }
    };

    let span_turn_ids: Vec<i64> = span_turns.iter().map(|t| t.id).collect();
    let turn_meta_by_id: HashMap<i64, (usize, i64)> = span_turns
        .iter()
        .enumerate()
        .map(|(idx, t)| (t.id, (idx, t.started_at_ms)))
        .collect();
    let mut all_baselines = store.list_turn_baselines_for_turns(&span_turn_ids)?;
    all_baselines.sort_by_key(|b| {
        turn_meta_by_id
            .get(&b.turn_id)
            .map(|(idx, _)| *idx)
            .unwrap_or(usize::MAX)
    });

    let mut all_span_changes =
        store.list_turn_file_changes_meta_for_turns(&span_turn_ids, ws_id_filter)?;
    all_span_changes.sort_by_key(|fc| {
        turn_meta_by_id
            .get(&fc.turn_id)
            .map(|(idx, _)| *idx)
            .unwrap_or(usize::MAX)
    });

    // Only exclude hooks from other terminals if the entire span belongs to a single terminal.
    let single_terminal_id: Option<&str> = {
        let first = span_turns.first().map(|t| t.terminal_id.as_str());
        if let Some(tid) = first {
            if span_turns.iter().all(|t| t.terminal_id == tid) {
                Some(tid)
            } else {
                None
            }
        } else {
            None
        }
    };

    let multi_ws = target_workspaces.len() > 1;
    let mut inline_budget = if options.include_diffs {
        Some(InlineDiffBudget {
            per_file_limit: options.diff_limit,
            remaining_total_lines: MAX_TOTAL_INLINE_DIFF_LINES,
            diff_basis: "turn_range",
            basis_prefix: format!(
                "Turns #{}–#{}",
                start_turn.logical_turn, end_turn.logical_turn
            ),
        })
    } else {
        None
    };

    let mut files: Vec<RecentFileChange> = Vec::new();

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

        let prior_revs =
            store.latest_file_revisions_at_or_before_all(&ws.id, start_turn.started_at_ms)?;
        let mut prior_rev_map: HashMap<String, FileRevisionRecord> =
            HashMap::with_capacity(prior_revs.len());
        for r in prior_revs {
            prior_rev_map.insert(norm_root.key(&r.rel_path), r);
        }

        let range_revs =
            store.list_file_revisions_in_range(&ws.id, start_turn.started_at_ms, range_cutoff)?;

        let mut start_baselines: HashMap<String, &TurnFileBaselineRecord> = HashMap::new();
        let mut earliest_later_baselines: HashMap<String, &TurnFileBaselineRecord> = HashMap::new();
        for b in &all_baselines {
            if multi_ws
                && !b.local_path.is_empty()
                && norm_root.normalize(Path::new(&b.local_path)).is_none()
            {
                continue;
            }
            let k = norm_root.key(&b.rel_path);
            if b.turn_id == start_turn.id {
                start_baselines.entry(k).or_insert(b);
            } else {
                earliest_later_baselines.entry(k).or_insert(b);
            }
        }

        let mut earliest_fc: HashMap<String, &TurnFileChangeRecord> = HashMap::new();
        let mut latest_fc: HashMap<String, &TurnFileChangeRecord> = HashMap::new();
        for fc in &all_span_changes {
            if fc.workspace_id != ws.id {
                continue;
            }
            let k = norm_root.key(&fc.rel_path);
            earliest_fc.entry(k.clone()).or_insert(fc);
            latest_fc.insert(k, fc);
        }

        let mut this_term_hook_keys: HashSet<String> = HashSet::new();
        let mut other_term_hook_keys: HashSet<String> = HashSet::new();
        let mut hook_pre_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        let mut first_rev_ms_map: HashMap<String, i64> = HashMap::new();
        let mut latest_rev_map: HashMap<String, &FileRevisionRecord> = HashMap::new();
        for r in &range_revs {
            let k = norm_root.key(&r.rel_path);
            first_rev_ms_map
                .entry(k.clone())
                .and_modify(|m| {
                    if r.observed_at_ms < *m {
                        *m = r.observed_at_ms;
                    }
                })
                .or_insert(r.observed_at_ms);
            if let Some(tid) = single_terminal_id {
                if r.source.starts_with("hook_") {
                    match r.terminal_id.as_deref() {
                        Some(rt) if rt == tid => {
                            this_term_hook_keys.insert(k.clone());
                        }
                        Some(_) => {
                            other_term_hook_keys.insert(k.clone());
                        }
                        None => {}
                    }
                }
            }
            if r.source == "hook_pre" {
                match hook_pre_map.entry(k.clone()) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(r);
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        if let Some(tid) = single_terminal_id {
                            if o.get().terminal_id.as_deref() != Some(tid)
                                && r.terminal_id.as_deref() == Some(tid)
                                && r.observed_at_ms <= o.get().observed_at_ms
                            {
                                o.insert(r);
                            }
                        }
                    }
                }
            }
            latest_rev_map.insert(k, r);
        }

        let mut cand_paths: BTreeMap<String, (String, Option<String>, Option<String>)> =
            BTreeMap::new();
        if use_live_disk {
            for (k, (rel, o)) in &opened_map {
                cand_paths.insert(
                    k.clone(),
                    (rel.clone(), Some(o.depot_path.clone()), o.local_path.clone()),
                );
            }
        }
        for (k, b) in start_baselines.iter().chain(earliest_later_baselines.iter()) {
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
        for (k, fc) in &latest_fc {
            cand_paths
                .entry(k.clone())
                .and_modify(|e| {
                    if e.1.is_none() && fc.depot_path.is_some() {
                        e.1 = fc.depot_path.clone();
                    }
                })
                .or_insert_with(|| {
                    (
                        fc.rel_path.clone(),
                        fc.depot_path.clone(),
                        (!fc.local_path.is_empty()).then(|| fc.local_path.clone()),
                    )
                });
        }
        for r in &range_revs {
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
                if let Some((_, o)) = opened_map.get(k) {
                    candidate_matches_cl_filter(Some(o), Some(want_cl))
                } else if let Some(fc) = latest_fc.get(k) {
                    if want_cl.eq_ignore_ascii_case("unopened") {
                        !fc.is_opened || fc.cl_number.trim().is_empty()
                    } else if want_cl.eq_ignore_ascii_case("default") {
                        fc.is_opened
                            && (fc.cl_number.trim().is_empty()
                                || fc.cl_number.trim().eq_ignore_ascii_case("default"))
                    } else {
                        fc.is_opened && fc.cl_number.trim() == want_cl
                    }
                } else {
                    candidate_matches_cl_filter(None, Some(want_cl))
                }
            });
        }

        let p4_fallback_items: Vec<(&str, &CachedOpenedFile)> = cand_paths
            .iter()
            .filter_map(|(k, (rel_path, _, _))| {
                if other_term_hook_keys.contains(k) && !this_term_hook_keys.contains(k) {
                    return None;
                }
                let later_b = earliest_later_baselines.get(k).and_then(|b| {
                    turn_meta_by_id
                        .get(&b.turn_id)
                        .map(|&(order, started_ms)| (*b, started_ms, order))
                });
                let first_fc = earliest_fc.get(k).and_then(|fc| {
                    turn_meta_by_id
                        .get(&fc.turn_id)
                        .map(|&(order, started_ms)| (*fc, started_ms, order))
                });
                if has_local_range_baseline(
                    start_baselines.get(k).copied(),
                    prior_rev_map.get(k),
                    later_b,
                    hook_pre_map.get(k).copied(),
                    first_fc,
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
            if other_term_hook_keys.contains(k) && !this_term_hook_keys.contains(k) {
                continue;
            }

            let opened = opened_map.get(k).map(|(_, o)| o);
            let later_b = earliest_later_baselines.get(k).and_then(|b| {
                turn_meta_by_id
                    .get(&b.turn_id)
                    .map(|&(order, started_ms)| (*b, started_ms, order))
            });
            let first_fc = earliest_fc.get(k).and_then(|fc| {
                turn_meta_by_id
                    .get(&fc.turn_id)
                    .map(|&(order, started_ms)| (*fc, started_ms, order))
            });
            let baseline = resolve_range_file_baseline(
                store,
                runner,
                ws,
                rel_path,
                opened,
                start_baselines.get(k).copied(),
                prior_rev_map.get(k),
                later_b,
                hook_pre_map.get(k).copied(),
                first_fc,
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
            let after = if use_live_disk {
                let known_rev = latest_rev_map
                    .get(k)
                    .copied()
                    .or_else(|| prior_rev_map.get(k));
                read_live_after_state_with_hint(&disk_path, ftype, known_rev, Some(real_now))?
            } else if let Some(rev) = latest_rev_map.get(k).copied() {
                after_state_from_revision_lazy(Some(rev), Some(&baseline))
            } else if let Some(fc) = latest_fc.get(k) {
                after_state_from_turn_file_change(fc)
            } else if let Some(rev) = prior_rev_map.get(k) {
                after_state_from_revision_lazy(Some(rev), Some(&baseline))
            } else {
                after_state_from_revision_lazy(None, Some(&baseline))
            };

            if let Some(mut change) = build_file_change(
                store,
                ws,
                rel_path,
                &disk_path.to_string_lossy(),
                depot_fallback.as_deref(),
                opened,
                &baseline,
                &after,
                Some(start_turn.started_at_ms),
                inline_budget.as_mut(),
            )? {
                if !change.is_opened {
                    if let Some(fc) = latest_fc.get(k) {
                        if fc.is_opened && !fc.cl_number.is_empty() {
                            change.is_opened = true;
                            change.cl = fc.cl_number.clone();
                        }
                    }
                }
                files.push(change);
            }
        }
    }

    if let Some(want_cl) = cl_filter {
        files.retain(|f| file_change_matches_cl_filter(f, want_cl));
    }

    Ok((files, resolved_ws_id, resolved_ws_name, turn_count, is_to_latest))
}
