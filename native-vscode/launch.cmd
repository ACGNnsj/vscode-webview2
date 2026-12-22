@echo off
setlocal
rem Strip the trailing separator: a quoted path ending in a backslash would
rem escape the closing quote when the Windows command line is parsed.
for %%I in ("%~dp0.") do set "HERE=%%~fI"
if not defined VSCODE_RUNTIME set "VSCODE_RUNTIME=%HERE%"
if not defined VSCODE_DATA set "VSCODE_DATA=%HERE%\.srv-data"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%HERE%\scripts\prepare-runtime.ps1" -RuntimeRoot "%VSCODE_RUNTIME%" -DataRoot "%VSCODE_DATA%"
if errorlevel 1 (
  rem A double-clicked launcher closes its console at once; keep the reason visible.
  echo.
  echo The runtime could not be prepared - see the message above.
  echo On the first run the pinned Prettier extension is downloaded, so a network connection is required.
  pause
  exit /b 1
)
"%HERE%\native-vscode.exe" %*
