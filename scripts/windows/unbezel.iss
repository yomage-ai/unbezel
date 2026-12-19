; Unbezel Per-User Windows Installer (Inno Setup)
; Installs to %LOCALAPPDATA%\Programs\Unbezel without requiring UAC elevation,
; bundles unbezel-app.exe + unbezel-cli.exe, adds user PATH entry, and supports
; silent in-app self-updates via /VERYSILENT /SUPPRESSMSGBOXES /NORESTART.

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
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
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
CloseApplicationsFilter=unbezel-app.exe,unbezel-cli.exe
RestartApplications=no
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional options:"
Name: "addtopath"; Description: "Add Unbezel CLI (unbezel-cli) to user PATH"; GroupDescription: "Additional options:"

[Files]
Source: "{#StageDir}\unbezel-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\unbezel-cli.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
; Interactive install: optional launch checkbox on finish page.
Filename: "{app}\{#AppExeName}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent
; Silent in-app self-update: automatically relaunch the new version and clean up cached installer.
Filename: "{app}\{#AppExeName}"; Parameters: "--cleanup-old"; Flags: nowait skipifnotsilent

[Code]
const
  EnvRegKey = 'Environment';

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

procedure AddDirToUserPath(const Dir: string);
var
  CurrentPath, NewPath: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvRegKey, 'Path', CurrentPath) then
    CurrentPath := '';
  if PathContainsDir(CurrentPath, Dir) then
    Exit;
  if (CurrentPath <> '') and (Copy(CurrentPath, Length(CurrentPath), 1) <> ';') then
    NewPath := CurrentPath + ';' + Dir
  else
    NewPath := CurrentPath + Dir;
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvRegKey, 'Path', NewPath);
end;

procedure RemoveDirFromUserPath(const Dir: string);
var
  CurrentPath, Remaining, Entry, NewPath, Target: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvRegKey, 'Path', CurrentPath) then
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
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvRegKey, 'Path', NewPath);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddDirToUserPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveDirFromUserPath(ExpandConstant('{app}'));
end;
