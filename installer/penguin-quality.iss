; Inno Setup 6 installer for Penguin Quality (per-user install — no admin required).
; Built automatically in GitHub Actions Release workflow:
;   ISCC.exe /DMyAppVersion=0.2.0 installer\penguin-quality.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif

[Setup]
AppId={{7B6E8C31-2F4A-4D88-9F1C-6238A1B2C3D4}
AppName=Penguin Quality
AppVersion={#MyAppVersion}
AppPublisher=Popcorn Penguins (FRC 6238)
AppPublisherURL=https://github.com/6238/PenguinQuality
AppSupportURL=https://github.com/6238/PenguinQuality/issues
DefaultDirName={localappdata}\PenguinQuality\bin
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=PenguinQuality-Setup-{#MyAppVersion}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
RestartApplications=no
UninstallDisplayIcon={app}\penguin-quality.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &Desktop shortcut"; GroupDescription: "Shortcuts:"
Name: "startsync"; Description: "Start background log &Sync at Windows login (recommended)"; GroupDescription: "Background Sync:"
Name: "installsim"; Description: "Also install PQ Match &Simulator (developer tool)"; GroupDescription: "Optional:"; Flags: unchecked

[Files]
Source: "..\dist\penguin-quality.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\pq-matchsim.exe"; DestDir: "{app}"; Tasks: installsim; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Penguin Quality"; Filename: "{app}\penguin-quality.exe"; WorkingDir: "{app}"; Comment: "Red/Green Prematch and Postmatch checker"
Name: "{userdesktop}\Penguin Quality"; Filename: "{app}\penguin-quality.exe"; WorkingDir: "{app}"; Comment: "Red/Green Prematch and Postmatch checker"; Tasks: desktopicon
Name: "{userprograms}\PQ Match Simulator"; Filename: "{app}\pq-matchsim.exe"; WorkingDir: "{app}"; Comment: "Fake SystemCore that plays past Matches into Penguin Quality"; Tasks: installsim
Name: "{userdesktop}\PQ Match Simulator"; Filename: "{app}\pq-matchsim.exe"; WorkingDir: "{app}"; Comment: "Fake SystemCore that plays past Matches into Penguin Quality"; Tasks: desktopicon installsim

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "PenguinQualitySync"; ValueData: "conhost.exe --headless ""{app}\penguin-quality.exe"" sync --background"; Flags: uninsdeletevalue; Tasks: startsync

[Run]
Filename: "{app}\penguin-quality.exe"; Parameters: "sync --background"; WorkingDir: "{app}"; Flags: nowait runhidden skipifdoesntexist; Tasks: startsync
Filename: "{app}\penguin-quality.exe"; WorkingDir: "{app}"; Description: "Launch Penguin Quality"; Flags: nowait postinstall skipifsilent

[Code]
procedure StopRunningPenguinQuality();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM penguin-quality.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM pq-matchsim.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningPenguinQuality();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    StopRunningPenguinQuality();
  end;
end;
