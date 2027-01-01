use serde::{Deserialize, Serialize};
use std::process::Command;

/// Optional bridge/probe for Perforce's official P4 MCP Server (Helix Core 2026.1+).
/// Allows `px doctor` and `px env` to report whether `p4-mcp-server` is available alongside `p4`,
/// and lets teams route read-only agent queries through Perforce Agentic Gateway while `px`
/// enforces multi-workspace CL scoping and overlap guardrails.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P4McpProbe {
    pub enabled_in_config: bool,
    pub binary: String,
    pub binary_found: bool,
    pub server_supports_2026_plus: bool,
    pub recommended_mode: String,
}

pub fn probe_p4_mcp(enabled: bool, binary: &str, server_version: Option<&str>) -> P4McpProbe {
    let binary_found = Command::new(binary)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let server_supports_2026_plus = server_version
        .map(is_helix_2026_or_newer)
        .unwrap_or(false);

    let recommended_mode = if enabled && binary_found && server_supports_2026_plus {
        "hybrid-mcp-and-px".to_string()
    } else if server_supports_2026_plus {
        "direct-p4-ztag (Helix 2026.1+ detected; P4 MCP Server compatible)".to_string()
    } else {
        "direct-p4-ztag".to_string()
    };

    P4McpProbe {
        enabled_in_config: enabled,
        binary: binary.to_string(),
        binary_found,
        server_supports_2026_plus,
        recommended_mode,
    }
}

/// Parses server version strings like `P4D/MACOSX12ARM64/2026.2/3151160 (2026/11/18)`.
pub fn is_helix_2026_or_newer(version_str: &str) -> bool {
    for part in version_str.split('/') {
        if let Some((year_s, minor_s)) = part.split_once('.') {
            if let (Ok(year), Ok(minor)) = (year_s.parse::<u32>(), minor_s.parse::<u32>()) {
                if year > 2026 || (year == 2026 && minor >= 1) {
                    return true;
                }
            }
        }
    }
    false
}
