use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            workspaces: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub db_path: Option<String>,
    #[serde(default = "default_diff_tool")]
    pub diff_tool: String,
    #[serde(default)]
    pub review_command: Option<String>,
    #[serde(default)]
    pub review_url_template: Option<String>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl_secs: u64,
    #[serde(default)]
    pub p4_mcp_enabled: bool,
    #[serde(default = "default_p4_mcp_cmd")]
    pub p4_mcp_server_cmd: String,
    #[serde(default = "default_ignore_patterns")]
    pub ignore_patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub recent_tracking_enabled: bool,
    #[serde(default = "default_recent_retention_hours")]
    pub recent_retention_hours: u64,
    #[serde(default = "default_recent_max_storage_mb")]
    pub recent_max_storage_mb: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            db_path: None,
            diff_tool: default_diff_tool(),
            review_command: None,
            review_url_template: None,
            poll_interval_secs: default_poll_interval(),
            cache_ttl_secs: default_cache_ttl(),
            p4_mcp_enabled: false,
            p4_mcp_server_cmd: default_p4_mcp_cmd(),
            ignore_patterns: default_ignore_patterns(),
            recent_tracking_enabled: true,
            recent_retention_hours: default_recent_retention_hours(),
            recent_max_storage_mb: default_recent_max_storage_mb(),
        }
    }
}

impl Settings {
    /// Resolve external review command template (`PX_REVIEW_CMD` env var overrides `workspaces.toml`).
    pub fn effective_review_command(&self) -> Option<String> {
        env::var("PX_REVIEW_CMD")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.review_command
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            })
    }

    /// Resolve external review URL template (`PX_REVIEW_URL` env var overrides `workspaces.toml`).
    pub fn effective_review_url_template(&self) -> Option<String> {
        env::var("PX_REVIEW_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.review_url_template
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            })
    }

    /// Resolve whether recent-activity tracking is enabled (`PX_DISABLE_RECENT` env var escape hatch).
    pub fn effective_recent_tracking_enabled(&self) -> bool {
        if let Ok(val) = env::var("PX_DISABLE_RECENT") {
            let trimmed = val.trim();
            if trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
            {
                return false;
            }
        }
        self.recent_tracking_enabled
    }
}

fn default_diff_tool() -> String {
    "auto".to_string()
}

fn default_poll_interval() -> u64 {
    15
}

fn default_cache_ttl() -> u64 {
    10
}

fn default_p4_mcp_cmd() -> String {
    "p4-mcp-server".to_string()
}

fn default_recent_retention_hours() -> u64 {
    168
}

fn default_recent_max_storage_mb() -> u64 {
    32
}

pub fn default_ignore_patterns() -> Vec<String> {
    vec![
        "**/Intermediate/**".into(),
        "**/Binaries/**".into(),
        "**/Saved/**".into(),
        "**/DerivedDataCache/**".into(),
        "**/target/**".into(),
        "**/node_modules/**".into(),
        "**/.vs/**".into(),
        "**/*.obj".into(),
        "**/*.pdb".into(),
        "**/*.pch".into(),
        "**/*.tmp".into(),
        "**/*.log".into(),
        "**/.DS_Store".into(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub p4client: String,
    pub p4port: String,
    pub p4user: String,
    #[serde(default)]
    pub stream_or_depot: String,
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "worker".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_true")]
    pub block_submit: bool,
    #[serde(default = "default_true")]
    pub gate_sync: bool,
    #[serde(default = "default_true")]
    pub gate_bulk_reconcile: bool,
    #[serde(default = "default_hard_blocks")]
    pub hard_block_subcommands: Vec<String>,
    #[serde(default = "default_true")]
    pub require_client_pinning: bool,
    #[serde(default = "default_true")]
    pub warn_default_cl: bool,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            block_submit: true,
            gate_sync: true,
            gate_bulk_reconcile: true,
            hard_block_subcommands: default_hard_blocks(),
            require_client_pinning: true,
            warn_default_cl: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_hard_blocks() -> Vec<String> {
    vec![
        "obliterate".into(),
        "admin".into(),
        "protect".into(),
        "triggers".into(),
        "typemap".into(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PolicyFile {
    #[serde(default)]
    pub policy: PolicyConfig,
}

pub fn default_state_dir() -> PathBuf {
    if let Ok(dir) = env::var("PX_HOME") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        if let Ok(appdata) = env::var("LOCALAPPDATA") {
            return PathBuf::from(appdata).join("p4-herdr");
        }
    }
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("p4-herdr");
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home).join(".config").join("p4-herdr");
    }
    PathBuf::from(".p4-herdr")
}

pub fn resolve_db_path(cli_db: Option<&Path>, cfg: &AppConfig) -> PathBuf {
    if let Some(p) = cli_db {
        return p.to_path_buf();
    }
    if let Ok(env_db) = env::var("PX_DB") {
        if !env_db.trim().is_empty() {
            return PathBuf::from(env_db);
        }
    }
    if let Some(ref db) = cfg.settings.db_path {
        if !db.trim().is_empty() {
            return PathBuf::from(db);
        }
    }
    default_state_dir().join("state.db")
}

pub fn load_config(cli_config: Option<&Path>) -> Result<AppConfig> {
    let path = if let Some(p) = cli_config {
        Some(p.to_path_buf())
    } else if let Ok(env_cfg) = env::var("PX_CONFIG") {
        if !env_cfg.trim().is_empty() {
            Some(PathBuf::from(env_cfg))
        } else {
            None
        }
    } else {
        let candidate = default_state_dir().join("workspaces.toml");
        if candidate.exists() {
            Some(candidate)
        } else {
            None
        }
    };

    if let Some(p) = path {
        if p.exists() {
            let text = fs::read_to_string(&p)
                .with_context(|| format!("failed reading config file {}", p.display()))?;
            let cfg: AppConfig = toml::from_str(&text)
                .with_context(|| format!("failed parsing TOML config {}", p.display()))?;
            return Ok(cfg);
        }
    }

    Ok(AppConfig::default())
}

pub fn load_policy(cli_policy: Option<&Path>) -> Result<PolicyConfig> {
    let path = if let Some(p) = cli_policy {
        Some(p.to_path_buf())
    } else if let Ok(env_pol) = env::var("PX_POLICY") {
        if !env_pol.trim().is_empty() {
            Some(PathBuf::from(env_pol))
        } else {
            None
        }
    } else {
        let candidate = default_state_dir().join("policy.toml");
        if candidate.exists() {
            Some(candidate)
        } else {
            None
        }
    };

    if let Some(p) = path {
        if p.exists() {
            let text = fs::read_to_string(&p)
                .with_context(|| format!("failed reading policy file {}", p.display()))?;
            let pf: PolicyFile = toml::from_str(&text)
                .with_context(|| format!("failed parsing TOML policy {}", p.display()))?;
            return Ok(pf.policy);
        }
    }

    Ok(PolicyConfig::default())
}

pub fn build_ignore_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let trimmed = pat.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        builder.add(Glob::new(trimmed).with_context(|| format!("invalid ignore glob '{trimmed}'"))?);
    }
    Ok(builder.build()?)
}

/// Normalize path for cross-platform prefix comparison (Windows case-insensitive backslash/slash, POSIX exact).
pub fn is_windows_path(p: &str) -> bool {
    let bytes = p.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || p.starts_with("\\\\")
        || p.starts_with("//")
}

pub fn normalize_path_for_compare(p: &str) -> String {
    if is_windows_path(p) {
        p.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    } else {
        let trimmed = p.trim_end_matches('/');
        if trimmed.is_empty() && p.starts_with('/') {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

pub fn path_is_under(path: &str, root: &str) -> bool {
    if path.is_empty() || root.is_empty() {
        return false;
    }
    // Canonicalize when both exist on local filesystem so macOS /var -> /private/var symlinks match.
    let (p_str, r_str) = match (fs::canonicalize(path), fs::canonicalize(root)) {
        (Ok(cp), Ok(cr)) => (
            cp.to_string_lossy().to_string(),
            cr.to_string_lossy().to_string(),
        ),
        _ => (path.to_string(), root.to_string()),
    };

    if is_windows_path(&r_str) {
        let a = normalize_path_for_compare(&p_str);
        let b = normalize_path_for_compare(&r_str);
        a == b || a.starts_with(&(b + "\\"))
    } else {
        let a = normalize_path_for_compare(&p_str);
        let b = normalize_path_for_compare(&r_str);
        if b == "/" {
            a.starts_with('/')
        } else {
            a == b || a.starts_with(&(b + "/"))
        }
    }
}

/// Walk up from `start` looking for a `.p4config` (or custom `P4CONFIG` filename) and parse key=value pairs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P4ConfigDiscovery {
    pub file_path: String,
    pub values: BTreeMap<String, String>,
}

pub fn discover_p4config(start: &Path) -> Option<P4ConfigDiscovery> {
    let filename = env::var("P4CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ".p4config".to_string());

    let mut cur = Some(start);
    while let Some(dir) = cur {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            if let Ok(content) = fs::read_to_string(&candidate) {
                let mut values = BTreeMap::new();
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if let Some((k, v)) = trimmed.split_once('=') {
                        values.insert(k.trim().to_string(), v.trim().to_string());
                    }
                }
                return Some(P4ConfigDiscovery {
                    file_path: candidate.to_string_lossy().to_string(),
                    values,
                });
            }
        }
        cur = dir.parent();
    }
    None
}

/// Inspect Herdr runtime environment variables (`HC_TERMINAL_ID`, `HC_TERMINAL_SOCKET`, `HC_SESSION`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HerdrContext {
    pub terminal_id: Option<String>,
    pub terminal_socket: Option<String>,
    pub session_name: Option<String>,
    pub agent_name: Option<String>,
}

impl HerdrContext {
    pub fn from_env() -> Self {
        let terminal_id = env::var("HC_TERMINAL_ID").ok().filter(|s| !s.is_empty());
        let terminal_socket = env::var("HC_TERMINAL_SOCKET").ok().filter(|s| !s.is_empty());
        let session_name = env::var("HC_SESSION").ok().filter(|s| !s.is_empty());
        let agent_name = env::var("PX_AGENT_NAME")
            .ok()
            .or_else(|| env::var("CLAUDE_AGENT_NAME").ok())
            .or_else(|| env::var("CODEX_AGENT_NAME").ok())
            .filter(|s| !s.is_empty());
        Self {
            terminal_id,
            terminal_socket,
            session_name,
            agent_name,
        }
    }

    pub fn effective_herdr_ref(&self) -> Option<String> {
        match (&self.session_name, &self.terminal_id) {
            (Some(s), Some(t)) => Some(format!("{s}:{t}")),
            (None, Some(t)) => Some(t.clone()),
            (Some(s), None) => Some(s.clone()),
            (None, None) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn new(key: &'static str) -> Self {
            let prev = env::var(key).ok();
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var(self.key, v),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn test_settings_recent_defaults_and_toml_parse() {
        let def = Settings::default();
        assert!(def.recent_tracking_enabled);
        assert_eq!(def.recent_retention_hours, 168);
        assert_eq!(def.recent_max_storage_mb, 32);

        let empty_cfg: AppConfig = toml::from_str("").unwrap();
        assert!(empty_cfg.settings.recent_tracking_enabled);
        assert_eq!(empty_cfg.settings.recent_retention_hours, 168);
        assert_eq!(empty_cfg.settings.recent_max_storage_mb, 32);

        let custom_cfg: AppConfig = toml::from_str(
            r#"
            [settings]
            recent_tracking_enabled = false
            recent_retention_hours = 72
            recent_max_storage_mb = 64
            "#,
        )
        .unwrap();
        assert!(!custom_cfg.settings.recent_tracking_enabled);
        assert_eq!(custom_cfg.settings.recent_retention_hours, 72);
        assert_eq!(custom_cfg.settings.recent_max_storage_mb, 64);
    }

    #[test]
    fn test_effective_recent_tracking_enabled_env_escape_hatch() {
        let _guard = EnvGuard::new("PX_DISABLE_RECENT");
        let enabled = Settings::default();
        let disabled = Settings {
            recent_tracking_enabled: false,
            ..Settings::default()
        };

        unsafe { env::remove_var("PX_DISABLE_RECENT") };
        assert!(enabled.effective_recent_tracking_enabled());
        assert!(!disabled.effective_recent_tracking_enabled());

        for truthy in ["1", " 1 ", "true", "TRUE", " True ", "yes", "YES", " yEs "] {
            unsafe { env::set_var("PX_DISABLE_RECENT", truthy) };
            assert!(
                !enabled.effective_recent_tracking_enabled(),
                "expected PX_DISABLE_RECENT={truthy:?} to disable recent tracking"
            );
            assert!(!disabled.effective_recent_tracking_enabled());
        }

        for non_truthy in ["", "0", "false", "no", "off"] {
            unsafe { env::set_var("PX_DISABLE_RECENT", non_truthy) };
            assert!(
                enabled.effective_recent_tracking_enabled(),
                "expected PX_DISABLE_RECENT={non_truthy:?} not to disable recent tracking"
            );
            assert!(!disabled.effective_recent_tracking_enabled());
        }
    }
}
