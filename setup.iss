; Script Inno Setup 6 per Monitor Manager
; Compilabile con: ISCC.exe setup.iss

#define MyAppName "Monitor Manager"
#ifndef MyAppVersion
  #define MyAppVersion "2.1.0"
#endif
#define MyAppVersionQuad MyAppVersion + ".0"
#define MyAppPublisher "Riccardo Bettini"
#define MyAppURL "https://github.com/riccardo-bettini/Monitor-Manager"
#define MyAppExeName "monitor-manager.exe"

[Setup]
AppId={{B7E4E8E2-6C4A-4B5A-9D3E-1F2A8B9C2000}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} v{#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
WizardStyle=modern
SetupIconFile=target\MonitorManager.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
OutputDir=target\release
OutputBaseFilename=Monitor-Manager-Setup-v{#MyAppVersion}
Compression=lzma2/ultra64
SolidCompression=yes
ShowLanguageDialog=no
LanguageDetectionMethod=uilanguage
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
VersionInfoVersion={#MyAppVersionQuad}
VersionInfoCompany={#MyAppPublisher}
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppVersion}
VersionInfoDescription={#MyAppName} Setup
VersionInfoCopyright=Copyright (C) 2026 {#MyAppPublisher}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "italian"; MessagesFile: "compiler:Languages\Italian.isl"

[CustomMessages]
english.DeleteAppDataPrompt=Do you also want to delete saved settings, profiles, and cache in %APPDATA%\MonitorManager?
italian.DeleteAppDataPrompt=Vuoi eliminare anche le impostazioni salvate, i profili e la cache in %APPDATA%\MonitorManager?

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "Monitor Manager - Universal DDC/CI Display Controller"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon; Comment: "Monitor Manager - Universal DDC/CI Display Controller"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
procedure StopRunningMonitorManager();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM monitor-manager.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(250);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  AppDir: String;
  OldWebViewLoader: String;
  OldWebViewData: String;
  OldIco: String;
begin
  Result := '';
  StopRunningMonitorManager();

  // Rimuovi eventuale voce Uninstall del vecchio installer custom Slint per evitare duplicati in Windows
  RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\MonitorManager');

  // Pulizia eventuali residui WebView2 v1.x o vecchia icona esterna
  AppDir := ExpandConstant('{app}');
  OldWebViewLoader := AddBackslash(AppDir) + 'WebView2Loader.dll';
  if FileExists(OldWebViewLoader) then
    DeleteFile(OldWebViewLoader);

  OldWebViewData := AddBackslash(AppDir) + 'monitor-manager.exe.WebView2';
  if DirExists(OldWebViewData) then
    DelTree(OldWebViewData, True, True, True);

  OldIco := AddBackslash(AppDir) + 'MonitorManager.ico';
  if FileExists(OldIco) then
    DeleteFile(OldIco);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  AppDataDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    StopRunningMonitorManager();
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'MonitorManager');
    RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\MonitorManager');

    AppDataDir := ExpandConstant('{userappdata}\MonitorManager');
    if DirExists(AppDataDir) and (not UninstallSilent) then
    begin
      if MsgBox(CustomMessage('DeleteAppDataPrompt'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(AppDataDir, True, True, True);
      end;
    end;
  end;
end;
