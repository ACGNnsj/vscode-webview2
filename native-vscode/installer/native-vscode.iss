; Optional per-user installer around the portable tree.
; Build from the repository root after build-native.cjs:
;   iscc /DAppVersion=0.3.28 /DSourceDir=<abs path to native-vscode\dist> native-vscode\installer\native-vscode.iss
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

[Files]
; The portable tree itself; per-machine state a dev run left behind stays out.
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs; Excludes: ".srv-data,.srv-data\*,native-vscode.exe.WebView2,native-vscode.exe.WebView2\*"

[Icons]
Name: "{group}\native-vscode"; Filename: "{app}\native-vscode.exe"
Name: "{autodesktop}\native-vscode"; Filename: "{app}\native-vscode.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\native-vscode.exe"; Parameters: "--register-shell"; Flags: runhidden waituntilterminated; Tasks: shellcontext
Filename: "{app}\native-vscode.exe"; Description: "Launch native-vscode"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; Removing the keys is a no-op when the user never registered them.
Filename: "{app}\native-vscode.exe"; Parameters: "--unregister-shell"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterShell"

[Code]
const
  WebView2Key = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2KeyUser = 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2Url = 'https://developer.microsoft.com/microsoft-edge/webview2/';

function WebView2RuntimeInstalled: Boolean;
var
  Version: String;
begin
  Result :=
    (RegQueryStringValue(HKLM, WebView2Key, 'pv', Version) or
     RegQueryStringValue(HKCU, WebView2KeyUser, 'pv', Version)) and
    (Version <> '') and (Version <> '0.0.0.0');
end;

procedure InitializeWizard;
var
  ErrorCode: Integer;
begin
  if WebView2RuntimeInstalled then
    exit;
  if MsgBox('native-vscode needs the Microsoft Edge WebView2 Runtime, which is not installed.' + #13#10 +
      'Open the Microsoft download page now?', mbConfirmation, MB_YESNO) = IDYES then
    ShellExec('open', WebView2Url, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
end;
