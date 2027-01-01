use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single parsed record from `p4 -ztag` or `p4 -Mj -ztag`.
pub type ZTagRecord = BTreeMap<String, String>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct P4Info {
    pub user_name: String,
    pub client_name: String,
    pub client_root: String,
    pub server_address: String,
    pub client_stream: Option<String>,
    pub server_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingChangelist {
    pub change: i64,
    pub client: String,
    pub user: String,
    pub status: String,
    pub description: String,
    pub time: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenedFile {
    pub depot_file: String,
    pub client_file: Option<String>,
    pub local_path: Option<String>,
    pub rev: Option<i64>,
    pub have_rev: Option<i64>,
    pub head_rev: Option<i64>,
    pub action: String,
    pub change: String, // "default" or numeric string
    pub file_type: String,
    pub user: String,
    pub client: String,
    pub our_lock: bool,
    pub other_lock: bool,
    pub exclusive: bool,
    pub unresolved: bool,
    pub other_opens: Vec<OtherOpen>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OtherOpen {
    pub user_at_client: String,
    pub action: String,
    pub change: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconcileItem {
    pub depot_file: String,
    pub client_file: String,
    pub local_path: Option<String>,
    pub action: String, // edit | add | delete | move/add | move/delete
    pub file_type: Option<String>,
    pub ignored: bool,
    pub matched_pattern: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShelvedFile {
    pub depot_file: String,
    pub action: String,
    pub rev: Option<i64>,
    pub file_type: String,
    pub cl_number: i64,
    pub client: String,
    pub user: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandTier {
    Read,
    DryRun,
    Write,
    HumanGated,
}

impl CommandTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            CommandTier::Read => "read",
            CommandTier::DryRun => "dry_run",
            CommandTier::Write => "write",
            CommandTier::HumanGated => "human_gated",
        }
    }
}

pub fn is_exclusive_type(file_type: &str) -> bool {
    if let Some((_, mods)) = file_type.split_once('+') {
        mods.contains('l')
    } else {
        false
    }
}
