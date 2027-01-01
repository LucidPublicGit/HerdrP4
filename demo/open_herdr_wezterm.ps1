# Opens WezTerm with the live 2x2 Herdr P4 workspace grid + px watch tab
$ErrorActionPreference = "Stop"
$weztermGui = "C:\Program Files\WezTerm\wezterm-gui.exe"
if (-not (Test-Path $weztermGui)) {
    throw "WezTerm not found at $weztermGui"
}
$env:HERDR_DEMO = "1"
Start-Process -FilePath $weztermGui
Remove-Item Env:HERDR_DEMO -ErrorAction SilentlyContinue
