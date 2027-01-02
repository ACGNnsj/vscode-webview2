; Optional per-user installer around the portable tree.
; Build from the repository root after build-native.cjs:
;   iscc /DAppVersion=0.12.0 /DAppArch=x64 /DSourceDir=<abs path to native-vscode\dist> native-vscode\installer\native-vscode.iss
; The release workflow does this automatically and attaches the setup exe.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist"
#endif
#ifndef AppArch
  #define AppArch "x64"
#endif
#if AppArch == "arm64"
  #define InnoArch "arm64"
  #define ExcludedWinArch "*win32-x64*"
#else
  #define InnoArch "x64compatible"
  #define ExcludedWinArch "*win32-arm64*"
#endif

[Setup]
AppId={{7B0E4A52-6C9D-4E1B-9A3F-2D8C5F1E0B64}
AppName=native-vscode
AppVersion={#AppVersion}
AppPublisher=ACGNnsj
AppPublisherURL=https://github.com/ACGNnsj/vscode-webview2
AppSupportURL=https://github.com/ACGNnsj/vscode-webview2/issues
AppUpdatesURL=https://github.com/ACGNnsj/vscode-webview2/releases
SetupIconFile=..\assets\native-vscode.ico
VersionInfoVersion={#AppVersion}
VersionInfoProductName=Native VS Code
DefaultDirName={autopf}\native-vscode
DefaultGroupName=native-vscode
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed={#InnoArch}
ArchitecturesInstallIn64BitMode={#InnoArch}
WizardStyle=modern
ShowLanguageDialog=auto
Compression=lzma2
SolidCompression=yes
OutputDir=..\release
OutputBaseFilename=native-vscode-{#AppVersion}-win32-{#AppArch}-setup
UninstallDisplayName=native-vscode
UninstallDisplayIcon={app}\native-vscode.exe
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[CustomMessages]
TaskShellContext=Add Explorer context menu entries (current user)
TaskAddToPath=Add native-vscode to PATH (current user)
TaskProtocol=Register native-vscode:// URL protocol handler (current user)
TaskPrettier=Install the pinned Prettier extension now (needs network)
DescriptionShellContext=Explorer context menu entries
DescriptionPath=PATH entry
DescriptionProtocol=native-vscode:// protocol handler
WebView2Prompt=native-vscode needs the Microsoft Edge WebView2 Runtime, which is not installed. Open the Microsoft download page now?
PathError=native-vscode could not be added to PATH.
ProtocolError=native-vscode:// protocol handler could not be registered.
PrettierError=The pinned Prettier extension could not be prepared. native-vscode still runs without it.
UnregisterError=The [description] added by this installation could not be removed. Remove it manually if it is still present.
UninstallDataPrompt=Remove native-vscode user data (.srv-data)? Choosing No keeps your settings and cached data.
UninstallDataError=Some native-vscode user data (.srv-data) could not be deleted, for example because a file is in use. Remove it manually if you still want it gone.

chinesesimplified.TaskShellContext=添加资源管理器右键菜单项（仅当前用户）
chinesesimplified.TaskAddToPath=将 native-vscode 添加到 PATH（仅当前用户）
chinesesimplified.TaskProtocol=注册 native-vscode:// 协议处理器（仅当前用户）
chinesesimplified.TaskPrettier=立即安装固定版本的 Prettier 扩展（需要联网）
chinesesimplified.DescriptionShellContext=资源管理器右键菜单项
chinesesimplified.DescriptionPath=PATH 环境变量
chinesesimplified.DescriptionProtocol=native-vscode:// 协议处理器
chinesesimplified.WebView2Prompt=native-vscode 需要 Microsoft Edge WebView2 运行时，但当前未安装。是否立即打开 Microsoft 下载页面？
chinesesimplified.PathError=无法将 native-vscode 添加到 PATH。
chinesesimplified.ProtocolError=无法注册 native-vscode:// 协议处理器。
chinesesimplified.PrettierError=无法准备固定版本的 Prettier 扩展。native-vscode 仍可在没有该扩展的情况下运行。
chinesesimplified.UnregisterError=本安装添加的[description]无法移除。如仍然存在，请手动删除。
chinesesimplified.UninstallDataPrompt=是否删除 native-vscode 的用户数据（.srv-data）？选择“否”可保留设置和缓存数据。
chinesesimplified.UninstallDataError=部分 native-vscode 用户数据（.srv-data）无法删除，例如文件正被占用。如需彻底清理，请手动删除。

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked
Name: "shellcontext"; Description: "{cm:TaskShellContext}"
Name: "addtopath"; Description: "{cm:TaskAddToPath}"
Name: "protocol"; Description: "{cm:TaskProtocol}"
Name: "prettier"; Description: "{cm:TaskPrettier}"; Flags: unchecked

[Files]
; The portable tree itself; per-machine state a dev run left behind stays out.
; The prebuild exclusions mirror package-release.cjs: this installer targets
; a single Windows architecture, and Inno's "*" also matches path separators.
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs; Excludes: ".srv-data,.srv-data\*,native-vscode.exe.WebView2,native-vscode.exe.WebView2\*,*.pdb,*.map,*.tsbuildinfo,*.lib,*.exp,*.obj,*.ilk,{#ExcludedWinArch},*win32-ia32*,*darwin-*,*linux-x64*,*linux-arm*,*android-*,*ios-*,*alpine*,*musl*,*freebsd*,*sunos*,*openbsd*"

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

function HasCommandLineSwitch(const SwitchName: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do begin
    if CompareText(ParamStr(I), SwitchName) = 0 then begin
      Result := True;
      exit;
    end;
  end;
end;

procedure InitializeWizard;
var
  ErrorCode: Integer;
begin
  // Never prompt or open a browser during /SILENT or /VERYSILENT installs
  // (e.g. WinGet's SilentWithProgress runs /SILENT without /SUPPRESSMSGBOXES).
  if WizardSilent then begin
    Log('InitializeWizard: silent mode; skipping WebView2 prompt');
    exit;
  end;
  if WebView2RuntimeInstalled then begin
    Log('InitializeWizard: WebView2 Runtime detected');
    exit;
  end;
  Log('InitializeWizard: WebView2 Runtime not detected; prompting user');
  if SuppressibleMsgBox(CustomMessage('WebView2Prompt'), mbConfirmation, MB_YESNO, IDNO) = IDYES then
    ShellExec('open', WebView2Url, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  Parameters: String;
begin
  if CurStep <> ssPostInstall then
    exit;
  Log('CurStepChanged(ssPostInstall): starting post-install hooks');
  if HasCommandLineSwitch('/WINGET') then begin
    Log('CurStepChanged(ssPostInstall): writing .winget channel marker');
    SaveStringToFile(ExpandConstant('{app}\.winget'), 'winget' + #13#10, False);
  end;
  if WizardIsTaskSelected('addtopath') then begin
    // The marker records ownership, so it is written only when this run
    // actually added the entry: exit code 0 means added, 3 means it was
    // already on PATH (not ours to remove on uninstall).
    Log('CurStepChanged(ssPostInstall): running --register-path');
    if Exec(ExpandConstant('{app}\native-vscode.exe'), '--register-path', '',
        SW_HIDE, ewWaitUntilTerminated, ResultCode) then begin
      Log(Format('CurStepChanged(ssPostInstall): --register-path exited with %d', [ResultCode]));
      if ResultCode = 0 then
        SaveStringToFile(ExpandConstant('{app}\.path-registered'), '', False)
      else if (ResultCode <> 3) and (not WizardSilent) then
        SuppressibleMsgBox(CustomMessage('PathError'), mbError, MB_OK, IDOK);
    end else begin
      Log(Format('CurStepChanged(ssPostInstall): failed to launch --register-path (%d)', [ResultCode]));
      if not WizardSilent then
        SuppressibleMsgBox(CustomMessage('PathError'), mbError, MB_OK, IDOK);
    end;
  end;
  if WizardIsTaskSelected('protocol') then begin
    Log('CurStepChanged(ssPostInstall): running --register-protocol');
    if Exec(ExpandConstant('{app}\native-vscode.exe'), '--register-protocol', '',
        SW_HIDE, ewWaitUntilTerminated, ResultCode) then begin
      Log(Format('CurStepChanged(ssPostInstall): --register-protocol exited with %d', [ResultCode]));
      if ResultCode = 0 then
        SaveStringToFile(ExpandConstant('{app}\.protocol-registered'), '', False)
      else if not WizardSilent then
        SuppressibleMsgBox(CustomMessage('ProtocolError'), mbError, MB_OK, IDOK);
    end else begin
      Log(Format('CurStepChanged(ssPostInstall): failed to launch --register-protocol (%d)', [ResultCode]));
      if not WizardSilent then
        SuppressibleMsgBox(CustomMessage('ProtocolError'), mbError, MB_OK, IDOK);
    end;
  end;
  if WizardSilent or (not WizardIsTaskSelected('prettier')) then begin
    Log('CurStepChanged(ssPostInstall): skipping prettier task');
    exit;
  end;
  // Mirrors launch.cmd's first-run preparation; without network the editor
  // still runs, just without the pinned Prettier extension.
  Log('CurStepChanged(ssPostInstall): running prepare-runtime.ps1');
  Parameters := '-NoProfile -ExecutionPolicy Bypass -File "' + ExpandConstant('{app}\scripts\prepare-runtime.ps1') +
    '" -RuntimeRoot "' + ExpandConstant('{app}') + '" -DataRoot "' + GetDataRoot('') + '"';
  if (not Exec('powershell.exe', Parameters, '', SW_HIDE, ewWaitUntilTerminated, ResultCode)) or (ResultCode <> 0) then
    SuppressibleMsgBox(CustomMessage('PrettierError'), mbInformation, MB_OK, IDOK);
end;

// Removes one registration this installation owns, identified by its marker.
// A marker cannot make a later retry possible (the uninstaller deletes the
// executable afterwards), so a failure is reported to the user instead.
procedure UnregisterOwned(Flag, Marker, DescriptionKey: String);
var
  Attempt, ResultCode: Integer;
  Removed: Boolean;
  ErrorText: String;
begin
  if not FileExists(ExpandConstant('{app}\' + Marker)) then
    exit;
  Removed := False;
  for Attempt := 1 to 3 do begin
    if Exec(ExpandConstant('{app}\native-vscode.exe'), Flag, '', SW_HIDE,
        ewWaitUntilTerminated, ResultCode) and (ResultCode = 0) then begin
      Removed := True;
      break;
    end;
    Sleep(500);
  end;
  if Removed then
    DeleteFile(ExpandConstant('{app}\' + Marker))
  else if not UninstallSilent then begin
    ErrorText := CustomMessage('UnregisterError');
    StringChange(ErrorText, '[description]', CustomMessage(DescriptionKey));
    SuppressibleMsgBox(ErrorText, mbError, MB_OK, IDOK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then begin
    // Only remove what this installation added: the markers are written only
    // when the install actually created the registration.
    UnregisterOwned('--unregister-shell', '.shell-registered', 'DescriptionShellContext');
    UnregisterOwned('--unregister-path', '.path-registered', 'DescriptionPath');
    UnregisterOwned('--unregister-protocol', '.protocol-registered', 'DescriptionProtocol');
    DeleteFile(ExpandConstant('{app}\.winget'));
  end else if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then begin
    if DirExists(ExpandConstant('{app}\.srv-data')) and
       (MsgBox(CustomMessage('UninstallDataPrompt'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES) then begin
      if not DelTree(ExpandConstant('{app}\.srv-data'), True, True, True) then
        SuppressibleMsgBox(CustomMessage('UninstallDataError'), mbError, MB_OK, IDOK);
      RemoveDir(ExpandConstant('{app}'));
    end;
  end;
end;
