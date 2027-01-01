# Claude Code recent-change tracking hook (Windows PowerShell, fail-open)
# Records pre/post edit snapshots via `px record-edit` and stop checkpoints via `px checkpoint`.
# Always exits 0 so it can never block or break a coding agent.
param(
    [string]$Phase = "post"
)

$phaseLower = if ($null -ne $Phase) { $Phase.Trim().ToLowerInvariant() } else { "post" }
if ($phaseLower -notin @("pre", "post", "stop")) {
    exit 0
}

$disableRaw = if ($null -ne $env:PX_DISABLE_RECENT) { $env:PX_DISABLE_RECENT.Trim().ToLowerInvariant() } else { "" }
if ($disableRaw -in @("1", "true", "yes")) {
    exit 0
}

if (-not (Get-Command px -ErrorAction SilentlyContinue)) {
    exit 0
}

if ($phaseLower -eq "stop") {
    try {
        & px checkpoint --event end --state done --agent claude --json 2>$null | Out-Null
    } catch {}
    exit 0
}

try {
    $raw = [Console]::In.ReadToEnd()
    if (-not $raw) { exit 0 }

    $payload = $raw | ConvertFrom-Json
    if ($null -eq $payload) { exit 0 }

    $toolInput = $payload.tool_input
    $filePath = ""
    if ($null -ne $toolInput) {
        if ($toolInput.PSObject.Properties["file_path"] -and $toolInput.file_path) {
            $filePath = [string]$toolInput.file_path
        } elseif ($toolInput.PSObject.Properties["path"] -and $toolInput.path) {
            $filePath = [string]$toolInput.path
        }
    }

    if (-not $filePath) { exit 0 }

    $toolName = if ($payload.PSObject.Properties["tool_name"] -and $payload.tool_name) {
        [string]$payload.tool_name
    } else {
        "unknown"
    }

    & px record-edit --phase $phaseLower --path $filePath --tool $toolName --agent claude --json 2>$null | Out-Null
} catch {}

exit 0
