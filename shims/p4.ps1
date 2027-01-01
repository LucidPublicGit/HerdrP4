#!/usr/bin/env pwsh
# Windows PowerShell PATH shim for `p4` (place ahead of real p4.exe in agent pane PATH)
# Routes every `p4` command through `px guard --exec` so autonomous `p4 submit`,
# unguarded `p4 sync`, bulk `p4 reconcile`, and destructive admin ops are gated.
#
# Set PX_P4_BIN to the real p4.exe path (e.g. C:\Program Files\Perforce\p4.exe)
# to avoid recursive shim invocation.

if (-not $env:PX_P4_BIN) {
    $realP4 = (Get-Command p4.exe -All -ErrorAction SilentlyContinue |
        Where-Object { $_.Source -notlike "*shims*" } |
        Select-Object -First 1 -ExpandProperty Source)
    if ($realP4) {
        $env:PX_P4_BIN = $realP4
    }
}

& px guard --exec -- @args
exit $LASTEXITCODE
