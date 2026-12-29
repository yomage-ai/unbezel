; Unbezel Per-Machine Windows Installer (Inno Setup)
; Installs to C:\Program Files\Unbezel (Admin-protected) with a single UAC prompt,
; registers the LocalSystem `UnbezelInputService` for out-of-the-box Administrator /
; UAC Secure Desktop remote control while launching the GUI non-elevated (`runasoriginaluser`),
; migrates cleanly from legacy per-user %LOCALAPPDATA%\Programs\Unbezel installs, and
; supports silent in-app self-updates via /VERYSILENT /SUPPRESSMSGBOXES /NORESTART.

#ifndef AppVersion
  #define AppVersion "0.2.4"
#endif

#ifndef StageDir
  #define StageDir "..\..\dist\win-stage"
#endif

#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#define AppName "Unbezel"
#define AppPublisher "Shanghai Yomage Intelligent Technology Co., Ltd."
#define AppURL "https://github.com/yomage-ai/unbezel"
#define AppExeName "unbezel-app.exe"

[Setup]
AppId={{8D3E6B42-4F55-4B89-9A6A-1F7E3D219C04}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
UsePreviousAppDir=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
OutputDir={#OutputDir}
OutputBaseFilename=Unbezel-{#AppVersion}-windows-x86_64-setup
SetupIconFile=..\..\assets\brand\desktop\unbezel.ico
UninstallDisplayIcon={app}\{#AppExeName}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
CloseApplicationsFilter=unbezel-app.exe,unbezel-cli.exe,unbezel-helper.exe
RestartApplications=no
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional options:"
Name: "addtopath"; Description: "Add Unbezel CLI (unbezel-cli) to system PATH"; GroupDescription: "Additional options:"

[Files]
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\NOTICE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\BRAND-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\unbezel-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\unbezel-cli.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
; Install/update and start the LocalSystem `UnbezelInputService` (Admin-protected Program Files binary).
Filename: "{app}\{#AppExeName}"; Parameters: "--ensure-windows-service"; StatusMsg: "Configuring {#AppName} system input service..."; Flags: runhidden waituntilterminated
; Interactive install: optional launch checkbox on finish page (non-elevated Medium IL preserves Explorer DnD).
Filename: "{app}\{#AppExeName}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; Silent in-app self-update: automatically relaunch non-elevated and clean up cached installer.
Filename: "{app}\{#AppExeName}"; Parameters: "--cleanup-old"; Flags: nowait skipifnotsilent runasoriginaluser

[UninstallRun]
; Stop and delete `UnbezelInputService` (and any legacy scheduled tasks) before files are removed.
Filename: "{app}\{#AppExeName}"; Parameters: "--remove-windows-service"; RunOnceId: "RemoveUnbezelInputService"; Flags: runhidden waituntilterminated

[Code]
const
  UserEnvRegKey = 'Environment';
  SystemEnvRegKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  LegacyUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{8D3E6B42-4F55-4B89-9A6A-1F7E3D219C04}_is1';
  ServiceName = 'UnbezelInputService';

function NormalizePathPart(const S: string): string;
begin
  Result := UpperCase(RemoveBackslashUnlessRoot(Trim(S)));
end;

function PathContainsDir(const PathValue, Dir: string): Boolean;
var
  Remaining, Entry, Target: string;
  P: Integer;
begin
  Result := False;
  Target := NormalizePathPart(Dir);
  Remaining := PathValue;
  while Remaining <> '' do
  begin
    P := Pos(';', Remaining);
    if P > 0 then
    begin
      Entry := Copy(Remaining, 1, P - 1);
      Delete(Remaining, 1, P);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;
    if (Entry <> '') and (NormalizePathPart(Entry) = Target) then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

procedure AddDirToPathHive(const RootKey: Integer; const SubKey, Dir: string);
var
  CurrentPath, NewPath: string;
begin
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    CurrentPath := '';
  if PathContainsDir(CurrentPath, Dir) then
    Exit;
  if (CurrentPath <> '') and (Copy(CurrentPath, Length(CurrentPath), 1) <> ';') then
    NewPath := CurrentPath + ';' + Dir
  else
    NewPath := CurrentPath + Dir;
  RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPath);
end;

procedure RemoveDirFromPathHive(const RootKey: Integer; const SubKey, Dir: string);
var
  CurrentPath, Remaining, Entry, NewPath, Target: string;
  P: Integer;
begin
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    Exit;
  Target := NormalizePathPart(Dir);
  Remaining := CurrentPath;
  NewPath := '';
  while Remaining <> '' do
  begin
    P := Pos(';', Remaining);
    if P > 0 then
    begin
      Entry := Copy(Remaining, 1, P - 1);
      Delete(Remaining, 1, P);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;
    if (Entry <> '') and (NormalizePathPart(Entry) <> Target) then
    begin
      if NewPath <> '' then
        NewPath := NewPath + ';';
      NewPath := NewPath + Entry;
    end;
  end;
  RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPath);
end;

procedure StopServiceAndProcessesBeforeUpgrade;
var
  ResultCode: Integer;
begin
  // Stop any running LocalSystem service and wait for SERVICE_STOPPED (`net.exe stop`
  // blocks until SCM reports stopped) so `C:\Program Files\Unbezel\unbezel-app.exe`
  // is unlocked before Inno Setup replaces files in place.
  if Exec(ExpandConstant('{sys}\net.exe'), 'stop ' + ServiceName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    if ResultCode = 0 then
      Sleep(300)
    else if Exec(ExpandConstant('{sys}\sc.exe'), 'stop ' + ServiceName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    begin
      if ResultCode = 0 then
        Sleep(1500);
    end;
  end;
  // Best-effort cleanup of any legacy per-SID helper process.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM unbezel-helper.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure CleanupLegacyPerUserInstall;
var
  LegacyDir, CurrentDir: string;
begin
  LegacyDir := ExpandConstant('{localappdata}\Programs\{#AppName}');
  CurrentDir := ExpandConstant('{app}');
  if NormalizePathPart(LegacyDir) = NormalizePathPart(CurrentDir) then
    Exit;

  // Remove legacy per-user PATH entry and HKCU uninstall record if migrating to Program Files.
  RemoveDirFromPathHive(HKEY_CURRENT_USER, UserEnvRegKey, LegacyDir);
  if RegKeyExists(HKEY_CURRENT_USER, LegacyUninstallKey) then
    RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, LegacyUninstallKey);

  // Remove legacy per-user shortcuts that would otherwise launch the stale AppData copy.
  if FileExists(ExpandConstant('{userprograms}\{#AppName}.lnk')) then
    DeleteFile(ExpandConstant('{userprograms}\{#AppName}.lnk'));
  if FileExists(ExpandConstant('{userdesktop}\{#AppName}.lnk')) then
    DeleteFile(ExpandConstant('{userdesktop}\{#AppName}.lnk'));

  if DirExists(LegacyDir) then
    DelTree(LegacyDir, True, True, True);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    StopServiceAndProcessesBeforeUpgrade;
  if CurStep = ssPostInstall then
  begin
    CleanupLegacyPerUserInstall;
    if WizardIsTaskSelected('addtopath') then
      AddDirToPathHive(HKEY_LOCAL_MACHINE, SystemEnvRegKey, ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    RemoveDirFromPathHive(HKEY_LOCAL_MACHINE, SystemEnvRegKey, ExpandConstant('{app}'));
    RemoveDirFromPathHive(HKEY_CURRENT_USER, UserEnvRegKey, ExpandConstant('{app}'));
  end;
end;
