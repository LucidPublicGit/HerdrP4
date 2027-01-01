@echo off
REM Windows CMD PATH shim for `p4` (place ahead of real p4.exe in agent pane PATH)
REM Set PX_P4_BIN=C:\Program Files\Perforce\p4.exe so px invokes the real binary.
px guard --exec -- %*
exit /b %ERRORLEVEL%
