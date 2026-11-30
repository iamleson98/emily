; Emily for Windows: per-user installer (no administrator rights).
;
; Build (Inno Setup 6.3 or newer; the release workflow does this):
;   iscc /DAppVersion=0.1.0 /DSourceDir=C:\path\to\stage installer\windows\emily.iss
;
; SourceDir is a folder holding emily.exe, the speech DLLs (sherpa-onnx, ONNX Runtime) and the
; Visual C++ runtime DLLs (vcruntime140.dll, vcruntime140_1.dll, msvcp140*.dll), all copied
; to the install folder. The runtime DLLs sit next to emily.exe ("app-local" deployment, which
; Microsoft allows for these files), so there is no separate redistributable to install and the
; install works without administrator rights.
;
; Same places `emily install` uses, so the app and the installer agree:
;   folder      %LOCALAPPDATA%\Programs\Emily
;   login item  HKCU\Software\Microsoft\Windows\CurrentVersion\Run, value "Emily",
;               data:  "<folder>\emily.exe" run     (see app/src/cli/login_item/windows.rs)
;   user data   %APPDATA%\emily  (kept on uninstall unless the user says otherwise)

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\target\release"
#endif
#define AppName "Emily"
#define AppExe "emily.exe"

[Setup]
; Never change this id: it is how upgrades find the earlier install.
AppId={{6F0B5E0A-3C0D-4F0B-9B7B-4E6D7A1C2E51}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Emily
AppPublisherURL=https://github.com/iamleson98/emily
AppSupportURL=https://github.com/iamleson98/emily/issues
VersionInfoVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\Emily
DefaultGroupName=Emily
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\..\assets\emily.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
OutputDir=..\..\dist
OutputBaseFilename=Emily-{#AppVersion}-windows-x64-setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
; Tell Explorer and new terminals about the PATH change.
ChangesEnvironment=yes
; We stop Emily ourselves (she is a tray app with no window, which the built-in closer cannot see).
CloseApplications=no
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startup"; Description: "Start Emily when I sign in"; GroupDescription: "Options:"
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Options:"; Flags: unchecked
Name: "addtopath"; Description: "Add Emily to my PATH, so the `emily` command works in a terminal"; GroupDescription: "Options:"; Flags: unchecked

[Files]
Source: "{#SourceDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Emily"; Filename: "{app}\{#AppExe}"; Parameters: "run"; WorkingDir: "{app}"
Name: "{autodesktop}\Emily"; Filename: "{app}\{#AppExe}"; Parameters: "run"; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
; Exactly what the app's own "Start at Login" switch writes. Removed on uninstall.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Emily"; ValueData: """{app}\{#AppExe}"" run"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "run"; WorkingDir: "{app}"; Description: "Start Emily now"; Flags: nowait postinstall skipifsilent

[Code]
const
  EnvKey = 'Environment';
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';

procedure StopEmily;
var
  code: Integer;
begin
  // A polite close request first (a tray app has no window, so it usually does nothing),
  // then end the process; Emily keeps her memories in files, so this is safe.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM {#AppExe}', '', SW_HIDE, ewWaitUntilTerminated, code);
  Sleep(500);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#AppExe}', '', SW_HIDE, ewWaitUntilTerminated, code);
  Sleep(500);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopEmily;
  Result := '';
end;

// ---- PATH -------------------------------------------------------------------------------

function PathHas(const path, dir: String): Boolean;
begin
  Result := Pos(';' + Lowercase(dir) + ';', ';' + Lowercase(path) + ';') > 0;
end;

procedure AddToPath;
var
  path, dir: String;
begin
  dir := ExpandConstant('{app}');
  if not RegQueryStringValue(HKCU, EnvKey, 'Path', path) then
    path := '';
  if PathHas(path, dir) then
    Exit;
  if (path <> '') and (path[Length(path)] <> ';') then
    path := path + ';';
  RegWriteExpandStringValue(HKCU, EnvKey, 'Path', path + dir);
end;

procedure RemoveFromPath;
var
  path, dir, wrapped: String;
  p: Integer;
begin
  dir := ExpandConstant('{app}');
  if not RegQueryStringValue(HKCU, EnvKey, 'Path', path) then
    Exit;
  wrapped := ';' + path + ';';
  p := Pos(';' + Lowercase(dir) + ';', Lowercase(wrapped));
  if p = 0 then
    Exit;
  Delete(wrapped, p, Length(dir) + 1);
  // wrapped now has the entry removed and still starts and ends with ';'
  path := Copy(wrapped, 2, Length(wrapped) - 2);
  RegWriteExpandStringValue(HKCU, EnvKey, 'Path', path);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('addtopath') then
      AddToPath;
  end;
end;

// ---- Uninstall ---------------------------------------------------------------------------

function InitializeUninstall(): Boolean;
begin
  StopEmily;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  data: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    RemoveFromPath;
    // In case the app's own switch wrote the value after install.
    RegDeleteValue(HKCU, RunKey, 'Emily');
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    data := ExpandConstant('{userappdata}\emily');
    if DirExists(data) and (not UninstallSilent) then
    begin
      // Default is No: keep the user's settings, memories and downloaded models.
      if MsgBox('Also delete your Emily data (settings, memories and downloaded speech models)?' + #13#10 + #13#10 + data,
                mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
        DelTree(data, True, True, True);
    end;
  end;
end;
