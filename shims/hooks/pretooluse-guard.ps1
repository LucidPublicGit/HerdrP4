# Claude Code / Codex PreToolUse hook (Windows PowerShell)
# Reads tool input JSON from stdin; inspects every `p4` / `p4.exe` invocation
# (including full-path or `& "C:\...\p4.exe"` calls) through `px guard`.
$raw = [Console]::In.ReadToEnd()
if (-not $raw) { exit 0 }

try {
    $payload = $raw | ConvertFrom-Json
    $cmd = [string]$payload.tool_input.command
} catch {
    exit 0
}

if (-not $cmd) { exit 0 }

function Split-ShellArgs {
    param([string]$Text)
    $tokens = New-Object System.Collections.Generic.List[string]
    $regex = [regex]'(?:"((?:[^"\\]|\\.)*)"|''([^'']*)''|(\S+))'
    foreach ($m in $regex.Matches($Text)) {
        if ($m.Groups[1].Success) { $tokens.Add($m.Groups[1].Value) }
        elseif ($m.Groups[2].Success) { $tokens.Add($m.Groups[2].Value) }
        elseif ($m.Groups[3].Success) { $tokens.Add($m.Groups[3].Value) }
    }
    return $tokens.ToArray()
}

# Match every segment invoking p4 / p4.exe (bare, call-operator `&`, or full path)
$pattern = [regex]'(?im)(?:^|[;&|]\s*)(?:&\s*)?(?:["'']?[^\s"''&|;]*[\\/])?p4(?:\.exe)?["'']?\s+([^\r\n;&|]+)'
foreach ($match in $pattern.Matches($cmd)) {
    $argStr = $match.Groups[1].Value.Trim()
    if (-not $argStr) { continue }
    $p4Args = Split-ShellArgs -Text $argStr
    if ($p4Args.Count -eq 0) { continue }
    & px guard --json -- @p4Args | Out-Null
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        Write-Error "Blocked by px Perforce policy guard (exit $code). Run `px approvals` to review/approve or use `px` safe subcommands."
        exit 2
    }
}
exit 0
