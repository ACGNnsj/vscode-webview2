; Optional per-user installer around the portable tree.
; Build from the repository root after build-native.cjs:
;   iscc /DAppVersion=0.3.29 /DSourceDir=<abs path to native-vscode\dist> native-vscode\installer\native-vscode.iss
; The release workflow does this automatically and attaches the setup exe.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist"
#endif

[Setup]
AppId={{7B0E4A52-6C9D-4E1B-9A3F-2D8C5F1E0B64}
AppName=native-vscode
AppVersion={#AppVersion}
AppPublisher=native-vscode
DefaultDirName={autopf}\native-vscode
DefaultGroupName=native-vscode
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
OutputDir=..\release
OutputBaseFilename=native-vscode-{#AppVersion}-win32-x64-setup
UninstallDisplayName=native-vscode
UninstallDisplayIcon={app}\native-vscode.exe
CloseApplications=yes
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked
Name: "shellcontext"; Description: "Add Explorer context menu entries (current user)"; Flags: unchecked
Name: "addtopath"; Description: "Add native-vscode to PATH (current user)"; Flags: unchecked
Name: "prettier"; Description: "Install the pinned Prettier extension now (needs network)"; Flags: unchecked

[Files]
; The portable tree itself; per-machine state a dev run left behind stays out.
; The prebuild exclusions mirror package-release.cjs: this installer is
; win32-x64 only, and Inno's "*" also matches path separators.
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs; Excludes: ".srv-data,.srv-data\*,native-vscode.exe.WebView2,native-vscode.exe.WebView2\*,*.pdb,*.map,*win32-arm64*,*darwin-*,*linux-x64*,*linux-arm64*,*android-*,*ios-*"

[Icons]
; The AppUserModelID matches jump_list::APP_USER_MODEL_ID, so a pinned
; shortcut and the running process share one taskbar identity.
Name: "{group}\native-vscode"; Filename: "{app}\native-vscode.exe"; AppUserModelID: "NativeVSCode.Desktop"
Name: "{autodesktop}\native-vscode"; Filename: "{app}\native-vscode.exe"; Tasks: desktopicon; AppUserModelID: "NativeVSCode.Desktop"

[Run]
Filename: "{app}\native-vscode.exe"; Parameters: "--register-shell"; Flags: runhidden waituntilterminated; Tasks: shellcontext
; Marks the registration as owned by this installation, so its uninstall
; only removes what it added.
Filename: "{cmd}"; Parameters: "/c type nul > ""{app}\.shell-registered"""; Flags: runhidden; Tasks: shellcontext
Filename: "{app}\native-vscode.exe"; Parameters: "--register-path"; Flags: runhidden waituntilterminated; Tasks: addtopath
; The PATH entry is a separate opt-in with its own marker, so uninstall
; removes exactly what it added.
Filename: "{cmd}"; Parameters: "/c type nul > ""{app}\.path-registered"""; Flags: runhidden; Tasks: addtopath
Filename: "{app}\native-vscode.exe"; Description: "Launch native-vscode"; Flags: nowait postinstall skipifsilent

[Code]
const
  WebView2Key = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2KeyUser = 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2Url = 'https://developer.microsoft.com/microsoft-edge/webview2/';

function HasWebView2Version(RootKey: Integer; SubKey: String): Boolean;
var
  Version: String;
begin
  // Each branch validates its own value: a placeholder under one key must
  // not hide a real runtime under the other.
  Result := RegQueryStringValue(RootKey, SubKey, 'pv', Version) and
    (Version <> '') and (Version <> '0.0.0.0');
end;

function WebView2RuntimeInstalled: Boolean;
begin
  Result := HasWebView2Version(HKLM, WebView2Key) or HasWebView2Version(HKCU, WebView2KeyUser);
end;

function GetDataRoot(Param: String): String;
begin
  Result := GetEnv('VSCODE_DATA');
  if Result = '' then
    Result := ExpandConstant('{app}\.srv-data');
end;

procedure InitializeWizard;
var
  ErrorCode: Integer;
begin
  if WebView2RuntimeInstalled then
    exit;
  // SuppressibleMsgBox keeps silent installs non-interactive.
  if SuppressibleMsgBox('native-vscode needs the Microsoft Edge WebView2 Runtime, which is not installed.' + #13#10 +
      'Open the Microsoft download page now?', mbConfirmation, MB_YESNO, IDNO) = IDYES then
    ShellExec('open', WebView2Url, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  Parameters: String;
begin
  if CurStep <> ssPostInstall then
    exit;
  if not WizardIsTaskSelected('prettier') then
    exit;
  // Mirrors launch.cmd's first-run preparation; without network the editor
  // still runs, just without the pinned Prettier extension.
  Parameters := '-NoProfile -ExecutionPolicy Bypass -File "' + ExpandConstant('{app}\scripts\prepare-runtime.ps1') +
    '" -RuntimeRoot "' + ExpandConstant('{app}') + '" -DataRoot "' + GetDataRoot('') + '"';
  if (not Exec('powershell.exe', Parameters, '', SW_HIDE, ewWaitUntilTerminated, ResultCode)) or (ResultCode <> 0) then
    SuppressibleMsgBox('The pinned Prettier extension could not be prepared. native-vscode still runs without it.', mbInformation, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ResultCode: Integer;
begin
  if CurUninstallStep <> usUninstall then
    exit;
  // Only remove the Explorer registration this installation added, and keep
  // the marker when that fails so a later uninstall retries it.
  if FileExists(ExpandConstant('{app}\.shell-registered')) then
    if Exec(ExpandConstant('{app}\native-vscode.exe'), '--unregister-shell', '',
        SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0) then
      DeleteFile(ExpandConstant('{app}\.shell-registered'));
  // Same contract for the PATH entry: keep the marker when removal fails.
  if FileExists(ExpandConstant('{app}\.path-registered')) then
    if Exec(ExpandConstant('{app}\native-vscode.exe'), '--unregister-path', '',
        SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0) then
      DeleteFile(ExpandConstant('{app}\.path-registered'));
end;
