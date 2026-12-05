@echo off
setlocal
rem Strip the trailing separator: a quoted path ending in a backslash would
rem escape the closing quote when the Windows command line is parsed.
for %%I in ("%~dp0.") do set "HERE=%%~fI"
if not defined VSCODE_RUNTIME set "VSCODE_RUNTIME=%HERE%"
if not defined VSCODE_DATA set "VSCODE_DATA=%HERE%\.srv-data"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%HERE%\scripts\prepare-runtime.ps1" -RuntimeRoot "%VSCODE_RUNTIME%" -DataRoot "%VSCODE_DATA%"
if errorlevel 1 exit /b %ERRORLEVEL%
"%HERE%\native-vscode.exe" %*
