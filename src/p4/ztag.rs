use crate::p4::models::{
    is_exclusive_type, OpenedFile, OtherOpen, P4Info, PendingChangelist, ReconcileItem,
    ShelvedFile, ZTagRecord,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Parse either `p4 -Mj -ztag` (JSON lines) or classic `p4 -ztag` (`... key value` stanzas).
pub fn parse_ztag_auto(output: &str) -> Vec<ZTagRecord> {
    let first_non_empty = output.lines().find(|l| !l.trim().is_empty());
    match first_non_empty {
        Some(line) if line.trim_start().starts_with('{') => parse_mj_ztag(output),
        _ => parse_plain_ztag(output),
    }
}

/// Parse `p4 -Mj -ztag` JSON-lines output, filtering out info/warning envelopes (`severity`).
pub fn parse_mj_ztag(output: &str) -> Vec<ZTagRecord> {
    let mut records = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            // Skip diagnostic message envelopes (generic/severity/data with code="error"|"info")
            if map.contains_key("severity") && !map.contains_key("depotFile") && !map.contains_key("change") {
                continue;
            }
            let mut rec = BTreeMap::new();
            for (k, v) in map {
                let s = match v {
                    Value::String(st) => st,
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                rec.insert(k, s);
            }
            if !rec.is_empty() {
                records.push(rec);
            }
        }
    }
    records
}

/// Parse classic `p4 -ztag` output:
/// ```text
/// ... depotFile //Game/main/Foo.cpp
/// ... action edit
/// ... desc Multi-line
/// continuation line
///
/// ... depotFile //Game/main/Bar.cpp
/// ```
pub fn parse_plain_ztag(output: &str) -> Vec<ZTagRecord> {
    let mut records = Vec::new();
    let mut current: ZTagRecord = BTreeMap::new();
    let mut last_key: Option<String> = None;

    let lines: Vec<&str> = output.lines().map(|l| l.trim_end_matches('\r')).collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            // Perforce `describe -ztag` emits a trailing blank line inside `... desc` before
            // `... status` / `... depotFile0`. Peek ahead: only split if next non-empty line
            // starts a new stanza (or end of output).
            let next_non_empty = lines[idx + 1..].iter().find(|l| !l.trim().is_empty()).copied();
            let is_describe_continuation = last_key.as_deref() == Some("desc")
                && next_non_empty.is_some_and(|n| {
                    n.starts_with("... status")
                        || n.starts_with("... changeType")
                        || n.starts_with("... shelved")
                        || n.starts_with("... depotFile0")
                });
            if is_describe_continuation {
                last_key = None;
                continue;
            }
            if !current.is_empty() {
                records.push(std::mem::take(&mut current));
            }
            last_key = None;
            continue;
        }

        if let Some(rest) = line.strip_prefix("... ") {
            let (key, val) = match rest.find(' ') {
                Some(i) => (&rest[..i], rest[i + 1..].to_string()),
                None => (rest, String::new()),
            };
            // If a repeated top-level key appears without a blank line separator, start a new record.
            if (key == "depotFile" || key == "change" || key == "userName")
                && current.contains_key(key)
            {
                records.push(std::mem::take(&mut current));
            }
            current.insert(key.to_string(), val);
            last_key = Some(key.to_string());
        } else if let Some(ref k) = last_key {
            // Multiline field continuation (common for `desc` in `p4 -ztag changes -l` or `describe`)
            if let Some(existing) = current.get_mut(k) {
                if !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(line);
            }
        }
    }

    if !current.is_empty() {
        records.push(current);
    }
    records
}

/// Extract diagnostic errors from `-Mj -ztag` or stderr.
pub fn extract_mj_errors(output: &str) -> Vec<String> {
    let mut errs = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let sev = map
                .get("severity")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if sev >= 3 {
                if let Some(data) = map.get("data").and_then(|v| v.as_str()) {
                    errs.push(data.trim().to_string());
                }
            }
        }
    }
    errs
}

pub fn records_to_info(records: &[ZTagRecord]) -> Option<P4Info> {
    let r = records.first()?;
    Some(P4Info {
        user_name: r.get("userName").cloned().unwrap_or_default(),
        client_name: r.get("clientName").cloned().unwrap_or_default(),
        client_root: r.get("clientRoot").cloned().unwrap_or_default(),
        server_address: r
            .get("serverAddress")
            .or_else(|| r.get("P4PORT"))
            .cloned()
            .unwrap_or_default(),
        client_stream: r.get("clientStream").cloned().filter(|s| !s.is_empty()),
        server_version: r.get("serverVersion").cloned().filter(|s| !s.is_empty()),
    })
}

pub fn records_to_pending_cls(records: &[ZTagRecord]) -> Vec<PendingChangelist> {
    records
        .iter()
        .filter_map(|r| {
            let change = r.get("change")?.parse::<i64>().ok()?;
            Some(PendingChangelist {
                change,
                client: r.get("client").cloned().unwrap_or_default(),
                user: r.get("user").cloned().unwrap_or_default(),
                status: r
                    .get("status")
                    .cloned()
                    .unwrap_or_else(|| "pending".to_string()),
                description: r
                    .get("desc")
                    .cloned()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                time: r.get("time").and_then(|t| t.parse::<i64>().ok()),
            })
        })
        .collect()
}

pub fn records_to_opened_files(records: &[ZTagRecord]) -> Vec<OpenedFile> {
    records
        .iter()
        .filter_map(|r| {
            let depot_file = r.get("depotFile")?.clone();
            let action = r
                .get("action")
                .cloned()
                .unwrap_or_else(|| "edit".to_string());
            let file_type = r
                .get("type")
                .or_else(|| r.get("headType"))
                .cloned()
                .unwrap_or_default();
            let change = r
                .get("change")
                .cloned()
                .unwrap_or_else(|| "default".to_string());

            let mut other_opens = Vec::new();
            let mut idx = 0usize;
            while let Some(who) = r.get(&format!("otherOpen{idx}")) {
                other_opens.push(OtherOpen {
                    user_at_client: who.clone(),
                    action: r
                        .get(&format!("otherAction{idx}"))
                        .cloned()
                        .unwrap_or_else(|| "edit".to_string()),
                    change: r.get(&format!("otherChange{idx}")).cloned(),
                });
                idx += 1;
            }

            let our_lock = r.contains_key("ourLock");
            let other_lock = r.contains_key("otherLock")
                || r.keys().any(|k| k.starts_with("otherLock"));
            let exclusive = is_exclusive_type(&file_type);

            Some(OpenedFile {
                depot_file,
                client_file: r.get("clientFile").cloned(),
                local_path: r.get("path").cloned(),
                rev: r.get("rev").and_then(|s| s.parse::<i64>().ok()),
                have_rev: r
                    .get("haveRev")
                    .or_else(|| r.get("rev"))
                    .and_then(|s| s.parse::<i64>().ok()),
                head_rev: r.get("headRev").and_then(|s| s.parse::<i64>().ok()),
                action,
                change,
                file_type,
                user: r.get("user").cloned().unwrap_or_default(),
                client: r.get("client").cloned().unwrap_or_default(),
                our_lock,
                other_lock,
                exclusive,
                unresolved: r.contains_key("unresolved"),
                other_opens,
            })
        })
        .collect()
}

pub fn records_to_reconcile_items(records: &[ZTagRecord]) -> Vec<ReconcileItem> {
    records
        .iter()
        .filter_map(|r| {
            let depot_file = r.get("depotFile")?.clone();
            let client_file = r
                .get("clientFile")
                .cloned()
                .unwrap_or_else(|| depot_file.clone());
            let action = r.get("action")?.clone();
            let local_path = r.get("workRev").and_then(|_| r.get("clientFile").cloned()).or_else(|| r.get("path").cloned());
            Some(ReconcileItem {
                depot_file,
                client_file,
                local_path,
                action,
                file_type: r.get("type").cloned(),
                ignored: false,
                matched_pattern: None,
            })
        })
        .collect()
}

pub fn records_to_shelved_files(records: &[ZTagRecord]) -> Vec<ShelvedFile> {
    let mut out = Vec::new();
    for r in records {
        let Some(cl_number) = r.get("change").and_then(|c| c.parse::<i64>().ok()) else {
            continue;
        };
        let client = r.get("client").cloned().unwrap_or_default();
        let user = r.get("user").cloned().unwrap_or_default();
        let mut idx = 0usize;
        while let Some(depot_file) = r.get(&format!("depotFile{idx}")) {
            let action = r
                .get(&format!("action{idx}"))
                .cloned()
                .unwrap_or_else(|| "edit".to_string());
            let rev = r
                .get(&format!("rev{idx}"))
                .and_then(|v| v.parse::<i64>().ok());
            let file_type = r
                .get(&format!("type{idx}"))
                .cloned()
                .unwrap_or_default();
            out.push(ShelvedFile {
                depot_file: depot_file.clone(),
                action,
                rev,
                file_type,
                cl_number,
                client: client.clone(),
                user: user.clone(),
            });
            idx += 1;
        }
    }
    out
}

/// Extract numeric CL from `Change 12345 created.` stdout.
pub fn parse_created_cl_number(stdout: &str) -> Option<i64> {
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 && parts[0].eq_ignore_ascii_case("Change") {
            if let Ok(num) = parts[1].parse::<i64>() {
                return Some(num);
            }
        }
    }
    None
}
