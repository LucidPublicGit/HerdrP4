//! Zero-dependency pure-Rust Myers O(ND) line-based unified diff generator.
//!
//! Emits standard unified diff hunks (`@@ -a,b +c,d @@` followed by `' '`, `'-'`, and `'+'`
//! lines) compatible with `herdr-mod/mods/perforce-sidecar/diff-engine.js`.

/// Maximum edit distance `D` explored by Myers O(ND) before falling back to a single
/// replacement hunk.
pub const MAX_D: usize = 1500;

/// Maximum combined differing line count (`old_mid.len() + new_mid.len()`) allowed for
/// Myers O(ND) before falling back to a single replacement hunk.
pub const MAX_TOTAL_LINES: usize = 20_000;

/// Result of computing a line-based unified diff between two text snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnifiedDiffOutput {
    pub lines: Vec<String>,
    pub added: usize,
    pub deleted: usize,
    pub fallback_whole_file: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditChunk {
    Equal {
        old_start: usize,
        new_start: usize,
        len: usize,
    },
    Delete {
        old_start: usize,
        len: usize,
    },
    Insert {
        new_start: usize,
        len: usize,
    },
}

/// Normalize UTF-8 BOM and CRLF/LF line endings identically to `split_text_lines`
/// in `src/cli/inspect.rs` so `p4 print` (LF) vs Windows disk (CRLF) produces zero false diffs.
fn split_text_lines(text: &str) -> Vec<&str> {
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let trimmed = clean
        .strip_suffix("\r\n")
        .or_else(|| clean.strip_suffix('\n'))
        .unwrap_or(clean);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect()
}

/// Intern `old_mid` and `new_mid` lines into compact `u32` IDs so Myers inner loops
/// compare integers with exact equality and zero string dereferences.
/// Any line in `new_mid` not present in `old_mid` receives `u32::MAX` (never equal to any `old_id`).
fn intern_mid_lines(old_mid: &[&str], new_mid: &[&str]) -> (Vec<u32>, Vec<u32>) {
    use std::collections::HashMap;

    let mut table: HashMap<&str, u32> = HashMap::with_capacity(old_mid.len());
    let mut old_ids = Vec::with_capacity(old_mid.len());
    let mut next_id: u32 = 0;

    for &line in old_mid {
        let id = *table.entry(line).or_insert_with(|| {
            let assigned = next_id;
            next_id += 1;
            assigned
        });
        old_ids.push(id);
    }

    let mut new_ids = Vec::with_capacity(new_mid.len());
    for &line in new_mid {
        new_ids.push(table.get(line).copied().unwrap_or(u32::MAX));
    }

    (old_ids, new_ids)
}

/// Fast linear-space `(added, deleted)` line-count computation matching `compute_unified_diff`
/// exactly without allocating an O(D²) trace buffer, backtracking, or formatting hunk strings.
pub fn compute_diff_stats(old_text: &str, new_text: &str) -> (usize, usize) {
    let old_lines = split_text_lines(old_text);
    let new_lines = split_text_lines(new_text);
    let old_len = old_lines.len();
    let new_len = new_lines.len();

    if old_len == 0 && new_len == 0 {
        return (0, 0);
    }
    if old_len == 0 {
        return (new_len, 0);
    }
    if new_len == 0 {
        return (0, old_len);
    }

    let min_len = old_len.min(new_len);
    let mut prefix = 0;
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    if prefix == old_len && prefix == new_len {
        return (0, 0);
    }

    let mut suffix = 0;
    while suffix < min_len - prefix
        && old_lines[old_len - 1 - suffix] == new_lines[new_len - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_len - suffix];
    let new_mid = &new_lines[prefix..new_len - suffix];
    let n = old_mid.len();
    let m = new_mid.len();

    if n == 0 {
        return (m, 0);
    }
    if m == 0 {
        return (0, n);
    }
    if n + m > MAX_TOTAL_LINES {
        return (m, n);
    }

    let (old_ids, new_ids) = intern_mid_lines(old_mid, new_mid);
    let max_d = MAX_D.min(n + m);
    let offset = max_d as isize;
    let mut v: Vec<u32> = vec![0; 2 * max_d + 1];

    // Step d = 0 (diagonal k = 0)
    let mut x = 0usize;
    let mut y = 0usize;
    while x < n && y < m && old_ids[x] == new_ids[y] {
        x += 1;
        y += 1;
    }
    v[offset as usize] = x as u32;
    if x == n && y == m {
        return (0, 0);
    }

    for d in 1..=max_d {
        let d_isize = d as isize;
        let mut k = -d_isize;
        while k <= d_isize {
            let idx = (k + offset) as usize;
            let mut cur_x = if k == -d_isize || (k != d_isize && v[idx - 1] < v[idx + 1]) {
                v[idx + 1] as usize
            } else {
                v[idx - 1] as usize + 1
            };
            let mut cur_y = (cur_x as isize - k) as usize;
            while cur_x < n && cur_y < m && old_ids[cur_x] == new_ids[cur_y] {
                cur_x += 1;
                cur_y += 1;
            }
            v[idx] = cur_x as u32;
            if cur_x == n && cur_y == m {
                let added = (d + m - n) / 2;
                let deleted = (d + n - m) / 2;
                return (added, deleted);
            }
            k += 2;
        }
    }

    // Exceeded MAX_D: match `compute_unified_diff` whole-file fallback.
    (m, n)
}

/// Compute a line-based unified diff between `old_text` and `new_text`.
pub fn compute_unified_diff(
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> UnifiedDiffOutput {
    let old_lines = split_text_lines(old_text);
    let new_lines = split_text_lines(new_text);
    let old_len = old_lines.len();
    let new_len = new_lines.len();

    if old_len == 0 && new_len == 0 {
        return UnifiedDiffOutput::default();
    }

    // Pure new file: single `@@ -0,0 +1,N @@` hunk
    if old_len == 0 {
        let mut lines = Vec::with_capacity(new_len + 1);
        lines.push(format!("@@ -0,0 +1,{new_len} @@"));
        for line in &new_lines {
            lines.push(format!("+{line}"));
        }
        return UnifiedDiffOutput {
            lines,
            added: new_len,
            deleted: 0,
            fallback_whole_file: false,
        };
    }

    // Pure deleted file: single `@@ -1,M +0,0 @@` hunk
    if new_len == 0 {
        let mut lines = Vec::with_capacity(old_len + 1);
        lines.push(format!("@@ -1,{old_len} +0,0 @@"));
        for line in &old_lines {
            lines.push(format!("-{line}"));
        }
        return UnifiedDiffOutput {
            lines,
            added: 0,
            deleted: old_len,
            fallback_whole_file: false,
        };
    }

    // Trim identical leading prefix and trailing suffix before running Myers O(ND).
    let min_len = old_len.min(new_len);
    let mut prefix = 0;
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    if prefix == old_len && prefix == new_len {
        return UnifiedDiffOutput::default();
    }

    let mut suffix = 0;
    while suffix < min_len - prefix
        && old_lines[old_len - 1 - suffix] == new_lines[new_len - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_len - suffix;
    let new_mid_end = new_len - suffix;
    let old_mid = &old_lines[prefix..old_mid_end];
    let new_mid = &new_lines[prefix..new_mid_end];

    let mut chunks = Vec::new();
    if prefix > 0 {
        chunks.push(EditChunk::Equal {
            old_start: 0,
            new_start: 0,
            len: prefix,
        });
    }

    let mut fallback_whole_file = false;
    if old_mid.is_empty() {
        chunks.push(EditChunk::Insert {
            new_start: prefix,
            len: new_mid.len(),
        });
    } else if new_mid.is_empty() {
        chunks.push(EditChunk::Delete {
            old_start: prefix,
            len: old_mid.len(),
        });
    } else if old_mid.len() + new_mid.len() > MAX_TOTAL_LINES {
        fallback_whole_file = true;
        chunks.push(EditChunk::Delete {
            old_start: prefix,
            len: old_mid.len(),
        });
        chunks.push(EditChunk::Insert {
            new_start: prefix,
            len: new_mid.len(),
        });
    } else if let Some(mid_chunks) = myers_diff_chunks(old_mid, new_mid, prefix, prefix) {
        chunks.extend(mid_chunks);
    } else {
        fallback_whole_file = true;
        chunks.push(EditChunk::Delete {
            old_start: prefix,
            len: old_mid.len(),
        });
        chunks.push(EditChunk::Insert {
            new_start: prefix,
            len: new_mid.len(),
        });
    }

    if suffix > 0 {
        chunks.push(EditChunk::Equal {
            old_start: old_mid_end,
            new_start: new_mid_end,
            len: suffix,
        });
    }

    let normalized = normalize_chunks(chunks);
    format_unified_hunks(
        &old_lines,
        &new_lines,
        &normalized,
        context_lines,
        fallback_whole_file,
    )
}

/// Myers O(ND) shortest edit script over `old_mid` and `new_mid`.
///
/// Uses a compact triangular trace buffer (`(d + 1) * (d + 2) / 2` `u32` entries) and
/// interned `u32` line IDs for exact zero-indirection comparisons. Returns `None` if edit
/// distance exceeds `MAX_D`.
fn myers_diff_chunks(
    old_mid: &[&str],
    new_mid: &[&str],
    old_offset: usize,
    new_offset: usize,
) -> Option<Vec<EditChunk>> {
    let n = old_mid.len();
    let m = new_mid.len();
    let max_d = MAX_D.min(n + m);

    let (old_ids, new_ids) = intern_mid_lines(old_mid, new_mid);

    // Triangular trace: step `d` occupies `d + 1` slots starting at `d * (d + 1) / 2`,
    // storing the furthest-reaching `x` on diagonals `k = -d, -d + 2, ..., d`.
    let init_d = max_d.min(64);
    let mut trace: Vec<u32> = Vec::with_capacity((init_d + 1) * (init_d + 2) / 2);

    // Step d = 0 (diagonal k = 0)
    let mut x = 0usize;
    let mut y = 0usize;
    while x < n && y < m && old_ids[x] == new_ids[y] {
        x += 1;
        y += 1;
    }
    trace.push(x as u32);
    if x == n && y == m {
        return Some(vec![EditChunk::Equal {
            old_start: old_offset,
            new_start: new_offset,
            len: n,
        }]);
    }

    let mut found: Option<(usize, usize, isize)> = None;

    'outer: for d in 1..=max_d {
        let prev_base = (d - 1) * d / 2;
        trace.reserve(d + 1);
        for slot in 0..=d {
            let k = (2 * slot as isize) - (d as isize);
            let mut cur_x = if slot == 0
                || (slot < d && trace[prev_base + slot - 1] < trace[prev_base + slot])
            {
                // Downward step from diagonal k + 1 (insert from new_mid)
                trace[prev_base + slot] as usize
            } else {
                // Rightward step from diagonal k - 1 (delete from old_mid)
                trace[prev_base + slot - 1] as usize + 1
            };
            let mut cur_y = (cur_x as isize - k) as usize;
            while cur_x < n && cur_y < m && old_ids[cur_x] == new_ids[cur_y] {
                cur_x += 1;
                cur_y += 1;
            }
            trace.push(cur_x as u32);
            if cur_x == n && cur_y == m {
                found = Some((d, slot, k));
                break 'outer;
            }
        }
    }

    let (found_d, mut slot, mut k) = found?;

    // Backtrack from (n, m) to (0, 0), accumulating reverse-ordered chunks.
    let mut rev_chunks: Vec<EditChunk> = Vec::new();
    let mut cur_x = n;
    let mut cur_y = m;

    for d in (1..=found_d).rev() {
        let prev_base = (d - 1) * d / 2;
        let go_down =
            slot == 0 || (slot < d && trace[prev_base + slot - 1] < trace[prev_base + slot]);
        let (prev_slot, prev_k) = if go_down {
            (slot, k + 1)
        } else {
            (slot - 1, k - 1)
        };
        let prev_x = trace[prev_base + prev_slot] as usize;
        let prev_y = (prev_x as isize - prev_k) as usize;

        let (mid_x, mid_y) = if go_down {
            (prev_x, prev_y + 1)
        } else {
            (prev_x + 1, prev_y)
        };

        if cur_x > mid_x {
            let snake_len = cur_x - mid_x;
            push_rev_chunk(
                &mut rev_chunks,
                EditChunk::Equal {
                    old_start: old_offset + mid_x,
                    new_start: new_offset + mid_y,
                    len: snake_len,
                },
            );
        }

        if go_down {
            push_rev_chunk(
                &mut rev_chunks,
                EditChunk::Insert {
                    new_start: new_offset + prev_y,
                    len: 1,
                },
            );
        } else {
            push_rev_chunk(
                &mut rev_chunks,
                EditChunk::Delete {
                    old_start: old_offset + prev_x,
                    len: 1,
                },
            );
        }

        cur_x = prev_x;
        cur_y = prev_y;
        slot = prev_slot;
        k = prev_k;
    }

    if cur_x > 0 && cur_y > 0 {
        push_rev_chunk(
            &mut rev_chunks,
            EditChunk::Equal {
                old_start: old_offset,
                new_start: new_offset,
                len: cur_x,
            },
        );
    }

    rev_chunks.reverse();
    Some(rev_chunks)
}

/// Append a chunk during reverse backtracking, coalescing adjacent compatible runs.
fn push_rev_chunk(rev_chunks: &mut Vec<EditChunk>, chunk: EditChunk) {
    match (rev_chunks.last_mut(), chunk) {
        (
            Some(EditChunk::Equal {
                old_start: prev_old,
                new_start: prev_new,
                len: prev_len,
            }),
            EditChunk::Equal {
                old_start,
                new_start,
                len,
            },
        ) if old_start + len == *prev_old && new_start + len == *prev_new => {
            *prev_old = old_start;
            *prev_new = new_start;
            *prev_len += len;
        }
        (
            Some(EditChunk::Delete {
                old_start: prev_old,
                len: prev_len,
            }),
            EditChunk::Delete { old_start, len },
        ) if old_start + len == *prev_old => {
            *prev_old = old_start;
            *prev_len += len;
        }
        (
            Some(EditChunk::Insert {
                new_start: prev_new,
                len: prev_len,
            }),
            EditChunk::Insert { new_start, len },
        ) if new_start + len == *prev_new => {
            *prev_new = new_start;
            *prev_len += len;
        }
        _ => rev_chunks.push(chunk),
    }
}

/// Normalize edit chunks: drop empty runs, coalesce adjacent same-kind runs, and order all
/// `Delete` runs before `Insert` runs within every contiguous changed region so `-`/`+`
/// blocks pair cleanly for intra-line word diffs and split view.
fn normalize_chunks(chunks: Vec<EditChunk>) -> Vec<EditChunk> {
    let mut out: Vec<EditChunk> = Vec::with_capacity(chunks.len());
    let mut i = 0;

    while i < chunks.len() {
        match chunks[i] {
            EditChunk::Equal {
                old_start,
                new_start,
                len,
            } => {
                if len > 0 {
                    if let Some(EditChunk::Equal {
                        old_start: p_old,
                        new_start: p_new,
                        len: p_len,
                    }) = out.last_mut()
                    {
                        if *p_old + *p_len == old_start && *p_new + *p_len == new_start {
                            *p_len += len;
                            i += 1;
                            continue;
                        }
                    }
                    out.push(EditChunk::Equal {
                        old_start,
                        new_start,
                        len,
                    });
                }
                i += 1;
            }
            EditChunk::Delete { .. } | EditChunk::Insert { .. } => {
                let mut del_start: Option<usize> = None;
                let mut del_len: usize = 0;
                let mut ins_start: Option<usize> = None;
                let mut ins_len: usize = 0;

                while i < chunks.len() {
                    match chunks[i] {
                        EditChunk::Delete { old_start, len } => {
                            if len > 0 {
                                if del_start.is_none() {
                                    del_start = Some(old_start);
                                }
                                del_len += len;
                            }
                            i += 1;
                        }
                        EditChunk::Insert { new_start, len } => {
                            if len > 0 {
                                if ins_start.is_none() {
                                    ins_start = Some(new_start);
                                }
                                ins_len += len;
                            }
                            i += 1;
                        }
                        EditChunk::Equal { .. } => break,
                    }
                }

                if let Some(old_start) = del_start {
                    if del_len > 0 {
                        out.push(EditChunk::Delete {
                            old_start,
                            len: del_len,
                        });
                    }
                }
                if let Some(new_start) = ins_start {
                    if ins_len > 0 {
                        out.push(EditChunk::Insert {
                            new_start,
                            len: ins_len,
                        });
                    }
                }
            }
        }
    }

    out
}

/// Group normalized edit chunks into unified diff hunks with `context_lines` of surrounding
/// context, merging adjacent hunks whenever their context overlaps or touches.
fn format_unified_hunks(
    old_lines: &[&str],
    new_lines: &[&str],
    chunks: &[EditChunk],
    context_lines: usize,
    fallback_whole_file: bool,
) -> UnifiedDiffOutput {
    // Identify indices of non-Equal chunks (change groups are separated by Equal chunks).
    // Also record the (old_pos, new_pos) at the start of every chunk.
    let mut chunk_positions: Vec<(usize, usize)> = Vec::with_capacity(chunks.len());
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    for &c in chunks {
        chunk_positions.push((old_pos, new_pos));
        match c {
            EditChunk::Equal { len, .. } => {
                old_pos += len;
                new_pos += len;
            }
            EditChunk::Delete { len, .. } => {
                old_pos += len;
            }
            EditChunk::Insert { len, .. } => {
                new_pos += len;
            }
        }
    }

    // Collect contiguous ranges [start..=end] of change chunks (excluding Equal chunks).
    let mut change_groups: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0;
    while idx < chunks.len() {
        if matches!(chunks[idx], EditChunk::Equal { .. }) {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx + 1 < chunks.len() && !matches!(chunks[idx + 1], EditChunk::Equal { .. }) {
            idx += 1;
        }
        change_groups.push((start, idx));
        idx += 1;
    }

    if change_groups.is_empty() {
        return UnifiedDiffOutput::default();
    }

    let merge_threshold = context_lines.saturating_mul(2);
    let mut lines: Vec<String> = Vec::new();
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;

    let mut g = 0;
    while g < change_groups.len() {
        let first_change_idx = change_groups[g].0;
        let mut last_change_idx = change_groups[g].1;

        // Merge subsequent change groups whose separating Equal chunk has len <= 2 * context_lines.
        while g + 1 < change_groups.len() {
            // Between last_change_idx and change_groups[g + 1].0 there is exactly one Equal chunk.
            debug_assert_eq!(last_change_idx + 2, change_groups[g + 1].0);
            let eq_len = match chunks[last_change_idx + 1] {
                EditChunk::Equal { len, .. } => len,
                _ => 0,
            };
            if eq_len <= merge_threshold {
                g += 1;
                last_change_idx = change_groups[g].1;
            } else {
                break;
            }
        }

        // Determine leading context from the Equal chunk immediately before first_change_idx.
        let lead_ctx: Option<(usize, usize, usize)> = if first_change_idx > 0 && context_lines > 0 {
            if let EditChunk::Equal {
                old_start,
                new_start,
                len,
            } = chunks[first_change_idx - 1]
            {
                let take = len.min(context_lines);
                Some((old_start + len - take, new_start + len - take, take))
            } else {
                None
            }
        } else {
            None
        };

        // Determine trailing context from the Equal chunk immediately after last_change_idx.
        let trail_ctx: Option<(usize, usize, usize)> =
            if last_change_idx + 1 < chunks.len() && context_lines > 0 {
                if let EditChunk::Equal {
                    old_start,
                    new_start,
                    len,
                } = chunks[last_change_idx + 1]
                {
                    let take = len.min(context_lines);
                    Some((old_start, new_start, take))
                } else {
                    None
                }
            } else {
                None
            };

        let (hunk_old_pos, hunk_new_pos) = match lead_ctx {
            Some((o, n, _)) => (o, n),
            None => chunk_positions[first_change_idx],
        };

        // Tally old_count and new_count for the hunk header.
        let mut old_count = 0usize;
        let mut new_count = 0usize;

        if let Some((_, _, len)) = lead_ctx {
            old_count += len;
            new_count += len;
        }
        for &c in &chunks[first_change_idx..=last_change_idx] {
            match c {
                EditChunk::Equal { len, .. } => {
                    old_count += len;
                    new_count += len;
                }
                EditChunk::Delete { len, .. } => {
                    old_count += len;
                    total_deleted += len;
                }
                EditChunk::Insert { len, .. } => {
                    new_count += len;
                    total_added += len;
                }
            }
        }
        if let Some((_, _, len)) = trail_ctx {
            old_count += len;
            new_count += len;
        }

        let old_hdr_start = if old_count == 0 {
            hunk_old_pos
        } else {
            hunk_old_pos + 1
        };
        let new_hdr_start = if new_count == 0 {
            hunk_new_pos
        } else {
            hunk_new_pos + 1
        };

        lines.push(format!(
            "@@ -{old_hdr_start},{old_count} +{new_hdr_start},{new_count} @@"
        ));

        if let Some((o, _, len)) = lead_ctx {
            for line in &old_lines[o..o + len] {
                lines.push(format!(" {line}"));
            }
        }
        for &c in &chunks[first_change_idx..=last_change_idx] {
            match c {
                EditChunk::Equal { old_start, len, .. } => {
                    for line in &old_lines[old_start..old_start + len] {
                        lines.push(format!(" {line}"));
                    }
                }
                EditChunk::Delete { old_start, len } => {
                    for line in &old_lines[old_start..old_start + len] {
                        lines.push(format!("-{line}"));
                    }
                }
                EditChunk::Insert { new_start, len } => {
                    for line in &new_lines[new_start..new_start + len] {
                        lines.push(format!("+{line}"));
                    }
                }
            }
        }
        if let Some((o, _, len)) = trail_ctx {
            for line in &old_lines[o..o + len] {
                lines.push(format!(" {line}"));
            }
        }

        g += 1;
    }

    UnifiedDiffOutput {
        lines,
        added: total_added,
        deleted: total_deleted,
        fallback_whole_file,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a unified diff hunk header `@@ -a,b +c,d @@` strictly.
    fn parse_hunk_header(line: &str) -> (usize, usize, usize, usize) {
        let rest = line
            .strip_prefix("@@ -")
            .and_then(|s| s.strip_suffix(" @@"))
            .unwrap_or_else(|| panic!("invalid hunk header: {line}"));
        let (old_part, new_part) = rest
            .split_once(" +")
            .unwrap_or_else(|| panic!("invalid hunk header parts: {line}"));
        let (old_s, old_c) = old_part
            .split_once(',')
            .unwrap_or_else(|| panic!("missing old count in header: {line}"));
        let (new_s, new_c) = new_part
            .split_once(',')
            .unwrap_or_else(|| panic!("missing new count in header: {line}"));
        (
            old_s.parse().expect("old_start"),
            old_c.parse().expect("old_count"),
            new_s.parse().expect("new_start"),
            new_c.parse().expect("new_count"),
        )
    }

    /// Apply unified diff output to normalized `old_text` lines and assert exact header counts,
    /// line numbering, added/deleted tallies, and verbatim reconstruction of `new_text` lines.
    fn assert_round_trip(old_text: &str, new_text: &str, context_lines: usize) -> UnifiedDiffOutput {
        let diff = compute_unified_diff(old_text, new_text, context_lines);
        let old_lines = split_text_lines(old_text);
        let new_lines = split_text_lines(new_text);

        let mut reconstructed: Vec<String> = Vec::new();
        let mut cur_old = 0usize;
        let mut counted_added = 0usize;
        let mut counted_deleted = 0usize;

        let mut i = 0;
        while i < diff.lines.len() {
            let (old_start, old_count, new_start, new_count) = parse_hunk_header(&diff.lines[i]);
            i += 1;

            let target_old = if old_count == 0 {
                old_start
            } else {
                old_start - 1
            };
            assert!(
                target_old >= cur_old && target_old <= old_lines.len(),
                "hunk old_start out of order: target_old={target_old}, cur_old={cur_old}"
            );
            for &l in &old_lines[cur_old..target_old] {
                reconstructed.push(l.to_string());
            }
            cur_old = target_old;

            let expected_new_idx = if new_count == 0 {
                new_start
            } else {
                new_start - 1
            };
            assert_eq!(
                reconstructed.len(),
                expected_new_idx,
                "hunk new_start mismatch: reconstructed={}, expected={expected_new_idx}",
                reconstructed.len()
            );

            let mut hunk_old_seen = 0usize;
            let mut hunk_new_seen = 0usize;
            while i < diff.lines.len() && !diff.lines[i].starts_with("@@") {
                let line = &diff.lines[i];
                let (prefix, body) = line.split_at(1);
                match prefix {
                    " " => {
                        assert_eq!(old_lines[cur_old], body, "context line mismatch");
                        reconstructed.push(body.to_string());
                        cur_old += 1;
                        hunk_old_seen += 1;
                        hunk_new_seen += 1;
                    }
                    "-" => {
                        assert_eq!(old_lines[cur_old], body, "deleted line mismatch");
                        cur_old += 1;
                        hunk_old_seen += 1;
                        counted_deleted += 1;
                    }
                    "+" => {
                        reconstructed.push(body.to_string());
                        hunk_new_seen += 1;
                        counted_added += 1;
                    }
                    other => panic!("unexpected diff prefix {other:?} in line {line:?}"),
                }
                i += 1;
            }

            assert_eq!(hunk_old_seen, old_count, "hunk old_count mismatch");
            assert_eq!(hunk_new_seen, new_count, "hunk new_count mismatch");
        }

        for &l in &old_lines[cur_old..] {
            reconstructed.push(l.to_string());
        }

        let expected: Vec<String> = new_lines.into_iter().map(String::from).collect();
        assert_eq!(reconstructed, expected, "round-trip reconstruction failed");
        assert_eq!(diff.added, counted_added, "added count mismatch");
        assert_eq!(diff.deleted, counted_deleted, "deleted count mismatch");
        diff
    }

    #[test]
    fn test_identical_text_including_crlf_and_bom() {
        let lf = "alpha\nbeta\ngamma\n";
        let crlf_bom = "\u{FEFF}alpha\r\nbeta\r\ngamma\r\n";

        let out1 = assert_round_trip(lf, lf, 3);
        assert!(out1.lines.is_empty());
        assert_eq!(out1.added, 0);
        assert_eq!(out1.deleted, 0);
        assert!(!out1.fallback_whole_file);

        let out2 = assert_round_trip(lf, crlf_bom, 3);
        assert!(out2.lines.is_empty());
        assert_eq!(out2.added, 0);
        assert_eq!(out2.deleted, 0);
        assert!(!out2.fallback_whole_file);

        // Both empty (including BOM-only and newline-only empty representations)
        assert_eq!(compute_unified_diff("", "", 3), UnifiedDiffOutput::default());
        assert_eq!(
            compute_unified_diff("\u{FEFF}\r\n", "\n", 3),
            UnifiedDiffOutput::default()
        );
    }

    #[test]
    fn test_pure_add_new_file() {
        let out = assert_round_trip("", "line1\nline2\nline3\n", 3);
        assert_eq!(out.added, 3);
        assert_eq!(out.deleted, 0);
        assert!(!out.fallback_whole_file);
        assert_eq!(
            out.lines,
            vec!["@@ -0,0 +1,3 @@", "+line1", "+line2", "+line3"]
        );
    }

    #[test]
    fn test_pure_delete_removed_file() {
        let out = assert_round_trip("line1\r\nline2\r\n", "", 3);
        assert_eq!(out.added, 0);
        assert_eq!(out.deleted, 2);
        assert!(!out.fallback_whole_file);
        assert_eq!(out.lines, vec!["@@ -1,2 +0,0 @@", "-line1", "-line2"]);
    }

    #[test]
    fn test_single_line_edit_with_three_line_context() {
        let old = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (1..=10)
            .map(|i| {
                if i == 5 {
                    "line 5 EDITED".to_string()
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let out = assert_round_trip(&old, &new, 3);
        assert_eq!(out.added, 1);
        assert_eq!(out.deleted, 1);
        assert!(!out.fallback_whole_file);
        assert_eq!(
            out.lines,
            vec![
                "@@ -2,7 +2,7 @@",
                " line 2",
                " line 3",
                " line 4",
                "-line 5",
                "+line 5 EDITED",
                " line 6",
                " line 7",
                " line 8",
            ]
        );
    }

    #[test]
    fn test_multi_hunk_separated_edits() {
        // 20 lines; edit line 2 and line 19 (16 unchanged lines between them > 2*3 = 6)
        let old_vec: Vec<String> = (1..=20).map(|i| format!("L{i}")).collect();
        let mut new_vec = old_vec.clone();
        new_vec[1] = "L2_mod".to_string();
        new_vec[18] = "L19_mod".to_string();

        let out = assert_round_trip(&old_vec.join("\n"), &new_vec.join("\n"), 3);
        assert_eq!(out.added, 2);
        assert_eq!(out.deleted, 2);
        assert!(!out.fallback_whole_file);

        let hunk_headers: Vec<&String> = out
            .lines
            .iter()
            .filter(|l| l.starts_with("@@"))
            .collect();
        assert_eq!(hunk_headers, vec!["@@ -1,5 +1,5 @@", "@@ -16,5 +16,5 @@"]);
    }

    #[test]
    fn test_adjacent_hunk_merging_boundary() {
        // With context_lines = 3:
        // Gap of 6 unchanged lines (indices 2..8 -> lines 3..=8) touches (3 + 3 == 6) -> MERGED.
        let old_vec: Vec<String> = (1..=15).map(|i| format!("L{i}")).collect();
        let mut new_touch = old_vec.clone();
        new_touch[1] = "L2_a".to_string(); // index 1
        new_touch[8] = "L9_b".to_string(); // index 8 -> 6 unchanged lines (indices 2..8)

        let merged = assert_round_trip(&old_vec.join("\n"), &new_touch.join("\n"), 3);
        let merged_headers: Vec<&String> = merged
            .lines
            .iter()
            .filter(|l| l.starts_with("@@"))
            .collect();
        assert_eq!(merged_headers.len(), 1);
        assert_eq!(merged_headers[0], "@@ -1,12 +1,12 @@");

        // Gap of 7 unchanged lines (indices 2..9 -> lines 3..=9) has 1-line gap -> SEPARATE.
        let mut new_sep = old_vec.clone();
        new_sep[1] = "L2_a".to_string(); // index 1
        new_sep[9] = "L10_b".to_string(); // index 9 -> 7 unchanged lines (indices 2..9)

        let separate = assert_round_trip(&old_vec.join("\n"), &new_sep.join("\n"), 3);
        let sep_headers: Vec<&String> = separate
            .lines
            .iter()
            .filter(|l| l.starts_with("@@"))
            .collect();
        assert_eq!(sep_headers.len(), 2);
        assert_eq!(sep_headers, vec!["@@ -1,5 +1,5 @@", "@@ -7,7 +7,7 @@"]);
    }

    #[test]
    fn test_huge_diff_fallback_exceeds_max_d() {
        // 800 completely distinct old lines vs 800 completely distinct new lines -> D = 1600 > MAX_D (1500)
        let old = (0..800)
            .map(|i| format!("old_line_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (0..800)
            .map(|i| format!("new_line_{i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let out = assert_round_trip(&old, &new, 3);
        assert!(out.fallback_whole_file);
        assert_eq!(out.added, 800);
        assert_eq!(out.deleted, 800);
        assert_eq!(out.lines[0], "@@ -1,800 +1,800 @@");
        assert_eq!(out.lines.len(), 1 + 800 + 800);
        assert!(out.lines[1..=800].iter().all(|l| l.starts_with('-')));
        assert!(out.lines[801..].iter().all(|l| l.starts_with('+')));
    }

    #[test]
    fn test_huge_diff_fallback_exceeds_max_total_lines() {
        // 10_005 lines each, differing at first and last lines so prefix=0, suffix=0
        // and old_mid + new_mid = 20_010 > MAX_TOTAL_LINES (20_000).
        let n = 10_005;
        let mut old_vec: Vec<String> = (0..n).map(|i| format!("shared_{i}")).collect();
        let mut new_vec = old_vec.clone();
        old_vec[0] = "old_first".to_string();
        new_vec[0] = "new_first".to_string();
        old_vec[n - 1] = "old_last".to_string();
        new_vec[n - 1] = "new_last".to_string();

        let out = assert_round_trip(&old_vec.join("\n"), &new_vec.join("\n"), 3);
        assert!(out.fallback_whole_file);
        assert_eq!(out.added, n);
        assert_eq!(out.deleted, n);
        assert_eq!(out.lines[0], format!("@@ -1,{n} +1,{n} @@"));
    }

    #[test]
    fn test_large_file_small_middle_edit_trims_prefix_suffix_without_fallback() {
        // 15_000 lines each (total 30_000 > MAX_TOTAL_LINES), but only 1 line edited in the middle.
        // Prefix/suffix trimming shrinks Myers input to 1 vs 1, so no fallback is triggered.
        let n = 15_000;
        let old_vec: Vec<String> = (0..n).map(|i| format!("row_{i}")).collect();
        let mut new_vec = old_vec.clone();
        new_vec[7_500] = "row_7500_changed".to_string();

        let out = assert_round_trip(&old_vec.join("\n"), &new_vec.join("\n"), 3);
        assert!(!out.fallback_whole_file);
        assert_eq!(out.added, 1);
        assert_eq!(out.deleted, 1);
        assert_eq!(out.lines[0], "@@ -7498,7 +7498,7 @@");
    }

    #[test]
    fn test_round_trip_complex_edits_and_zero_context() {
        let cases: &[(&str, &str)] = &[
            // Insertions at start, middle, end
            ("a\nb\nc", "0\na\nb\nx\ny\nc\nz"),
            // Deletions at start, middle, end
            ("0\na\nb\nx\ny\nc\nz", "a\nb\nc"),
            // Reordering / block move
            ("fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}", "fn c() {}\nfn a() {}\nfn d() {}\nfn b() {}"),
            // Repeated identical lines (tricky for Myers snake/backtracking)
            ("x\nx\na\nx\nx\nb\nx\nx", "x\na\nx\nx\nx\nc\nx"),
            // Empty lines and lines beginning with diff sigils
            ("@@ -1,1 +1,1 @@\n+plus\n-minus\n space\n\nend", "+plus\n@@ -1,1 +1,1 @@\n\n-minus\nnew\nend"),
            // CRLF vs LF mixed with real edits and BOM
            ("\u{FEFF}int a = 1;\r\nint b = 2;\r\nint c = 3;\r\n", "int a = 1;\nint b = 42;\nint c = 3;\nint d = 4;\n"),
        ];

        for &(old, new) in cases {
            for &ctx in &[0usize, 1, 3, 100] {
                assert_round_trip(old, new, ctx);
            }
        }
    }

    #[test]
    fn test_max_d_exact_boundary_and_fallback_with_shared_prefix_suffix() {
        // Exact boundary: 750 distinct old lines vs 750 distinct new lines => D = 1500 == MAX_D.
        let old_750 = (0..750)
            .map(|i| format!("old_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new_750 = (0..750)
            .map(|i| format!("new_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let at_limit = assert_round_trip(&old_750, &new_750, 3);
        assert!(!at_limit.fallback_whole_file);
        assert_eq!(at_limit.added, 750);
        assert_eq!(at_limit.deleted, 750);

        // One over boundary with shared prefix & suffix: D = 1501 > MAX_D => fallback hunk with context.
        let mut old_lines: Vec<String> = (0..5).map(|i| format!("pre_{i}")).collect();
        old_lines.extend((0..751).map(|i| format!("mid_old_{i}")));
        old_lines.extend((0..5).map(|i| format!("suf_{i}")));

        let mut new_lines: Vec<String> = (0..5).map(|i| format!("pre_{i}")).collect();
        new_lines.extend((0..750).map(|i| format!("mid_new_{i}")));
        new_lines.extend((0..5).map(|i| format!("suf_{i}")));

        let over = assert_round_trip(&old_lines.join("\n"), &new_lines.join("\n"), 3);
        assert!(over.fallback_whole_file);
        assert_eq!(over.deleted, 751);
        assert_eq!(over.added, 750);
        assert_eq!(over.lines[0], "@@ -3,757 +3,756 @@");
    }

    #[test]
    fn test_deterministic_pseudo_random_round_trip_property() {
        // Simple deterministic xorshift64 generator — zero external dependencies.
        let mut seed: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let vocab = ["alpha", "beta", "gamma", "delta", "eps", "", "  indent", "+sig"];
        for _case in 0..80 {
            let old_len = (next_u64() % 40) as usize;
            let new_len = (next_u64() % 40) as usize;
            let old_text = (0..old_len)
                .map(|_| vocab[(next_u64() as usize) % vocab.len()])
                .collect::<Vec<_>>()
                .join("\n");
            let new_text = (0..new_len)
                .map(|_| vocab[(next_u64() as usize) % vocab.len()])
                .collect::<Vec<_>>()
                .join("\n");
            for &ctx in &[0usize, 1, 3] {
                let out = assert_round_trip(&old_text, &new_text, ctx);
                assert!(!out.fallback_whole_file);
                assert_eq!(compute_diff_stats(&old_text, &new_text), (out.added, out.deleted));
            }
        }
    }

    #[test]
    fn test_compute_diff_stats_matches_unified_diff_across_all_boundaries() {
        let cases: &[(&str, &str)] = &[
            ("", ""),
            ("", "a\nb\nc\n"),
            ("a\nb\nc\n", ""),
            ("same\nlines\n", "same\r\nlines\r\n"),
            ("\u{FEFF}a\nb\n", "a\nb\n"),
            ("a\nb\nc", "0\na\nb\nx\ny\nc\nz"),
            ("x\nx\na\nx\nx\nb\nx\nx", "x\na\nx\nx\nx\nc\nx"),
        ];
        for &(a, b) in cases {
            let u = compute_unified_diff(a, b, 3);
            assert_eq!(compute_diff_stats(a, b), (u.added, u.deleted));
        }

        // > MAX_D fallback matches compute_unified_diff
        let old_over: String = (0..800).map(|i| format!("old_{i}\n")).collect();
        let new_over: String = (0..800).map(|i| format!("new_{i}\n")).collect();
        let u_over = compute_unified_diff(&old_over, &new_over, 3);
        assert!(u_over.fallback_whole_file);
        assert_eq!(compute_diff_stats(&old_over, &new_over), (u_over.added, u_over.deleted));
    }
}
