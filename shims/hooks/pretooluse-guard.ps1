# Claude Code / Codex PreToolUse hook (Windows PowerShell)
# Reads tool input JSON from stdin; if the shell command invokes `p4 ...`, checks `px guard`.
$raw = [Console]::In.ReadToEnd()
if (-not $raw) { exit 0 }

try {
    $payload = $raw | ConvertFrom-Json
    $cmd = $payload.tool_input.command
} catch {
    exit 0
}

if (-not $cmd) { exit 0 }

# Check if command starts with or pipes into `p4 `
if ($cmd -match '(?m)(?:^|[;&|]\s*)p4(?:\.exe)?\s+(.+)$') {
    $p4ArgString = $Matches[1].Trim()
    $p4Args = $p4ArgString -split '\s+'
    & px guard --json -- @p4Args | Out-Null
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        Write-Error "Blocked by px Perforce policy guard (exit $code). Run `px approvals` to review/approve or use `px` safe subcommands."
        exit 2
    }
}
exit 0
