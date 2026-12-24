; Inno Setup script for the Windows installer: a machine-wide install (administrator rights)
; into Program Files\Local KVM with the LocalKVM service, a firewall rule, the policy that lets
; the service send Ctrl+Alt+Del, a Start menu shortcut and an uninstaller. It removes the per-user install of 0.7.0 and older.
; Build (from the repo root, after the exe is in dist\windows):
;   iscc /DAppVersion=0.2.0 installer\windows\LocalKVM.iss
; Output: dist\LocalKVM-<version>-windows-x64-setup.exe

#ifndef AppVersion
  #error Pass the version: iscc /DAppVersion=x.y.z
#endif

[Setup]
; Never change AppId: it identifies the installed app for upgrades and uninstall.
AppId={{0C3F2396-5F37-4925-9989-D94855F13026}
AppName=Local KVM
AppVersion={#AppVersion}
AppVerName=Local KVM {#AppVersion}
AppPublisher=JiHwan Eom
AppPublisherURL=https://github.com/snakeblanket/local-km-share
AppSupportURL=https://github.com/snakeblanket/local-km-share/issues
AppUpdatesURL=https://github.com/snakeblanket/local-km-share/releases
; The service runs as SYSTEM, so its exe must be where only administrators can write: the
; folder cannot be chosen, and the per-user install's folder is not taken over.
DefaultDirName={autopf}\Local KVM
UsePreviousAppDir=no
DisableProgramGroupPage=yes
DisableDirPage=yes
PrivilegesRequired=admin
; The per-user areas used below are those of the administrator who installs, who is taken to be
; the app's user.
UsedUserAreasWarning=no
; A silent update shows nothing: what failed is in %TEMP%\Setup Log*.txt.
SetupLogging=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=LocalKVM-{#AppVersion}-windows-x64-setup
SetupIconFile=..\..\assets\icons\app.ico
UninstallDisplayIcon={app}\local-kvm.exe
UninstallDisplayName=Local KVM
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
; Everything runs from the same exe. [Code] ends it all first; this is for what is left.
CloseApplications=force
RestartApplications=no
LicenseFile=..\..\LICENSE

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
#if FileExists(AddBackslash(CompilerPath) + "Languages\Korean.isl")
Name: "ko"; MessagesFile: "compiler:Languages\Korean.isl"
#endif

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\dist\windows\local-kvm.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Local KVM"; Filename: "{app}\local-kvm.exe"
Name: "{autodesktop}\Local KVM"; Filename: "{app}\local-kvm.exe"; Tasks: desktopicon
; In place of the per-user install's desktop shortcut, which goes away with it.
Name: "{autodesktop}\Local KVM"; Filename: "{app}\local-kvm.exe"; Check: HadOldDesktopIcon

[Registry]
; "Open at login" (set by the app) is removed on uninstall; nothing is written on install.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "LocalKVM"; ValueType: none; Flags: uninsdeletevalue dontcreatekey

[Run]
; As the user, not as the administrator setup runs as.
Filename: "{app}\local-kvm.exe"; Description: "{cm:LaunchProgram,Local KVM}"; Flags: nowait postinstall skipifsilent runasoriginaluser; Check: NotRelaunched

[UninstallDelete]
; The logs of the service and its engine.
Type: files; Name: "{app}\local-kvm-*.log*"
Type: dirifempty; Name: "{app}"

[Code]
const
  ServiceName = 'LocalKVM';
  // The uninstall key of the per-user install (the AppId above).
  OldUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{0C3F2396-5F37-4925-9989-D94855F13026}_is1';
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  // Bit 1 of this value lets services raise the Ctrl+Alt+Del screen (SendSAS).
  PolicyKey = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System';
  SasValue = 'SoftwareSASGeneration';
  // Where setup notes that it set that bit, so that uninstalling clears only its own.
  OwnKey = 'SOFTWARE\Local KVM';
  AddedSasValue = 'AddedSoftwareSas';

var
  // The service was running when setup stopped it; the install got to where it starts it again.
  StoppedService, ReachedPostInstall: Boolean;
  // The app ran when setup ended it; setup has started it again.
  AppWasRunning, Relaunched: Boolean;

// The app updating itself runs this installer silently with /RELAUNCH=1 and wants to be back
// afterwards.
function RelaunchRequested: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;

function HadOldDesktopIcon: Boolean;
begin
  Result := FileExists(ExpandConstant('{userdesktop}\Local KVM.lnk'));
end;

// The check of the "Launch" box on the last page: not when setup has started the app itself.
function NotRelaunched: Boolean;
begin
  Result := not Relaunched;
end;

// Runs a program of System32 hidden and waits; its exit code, or -1 when it did not start.
function RunHidden(const FileName, Params: String): Integer;
var
  Code: Integer;
begin
  if Exec(FileName, Params, ExpandConstant('{sys}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    Result := Code
  else
    Result := -1;
  Log(Format('%s %s -> %d', [FileName, Params, Result]));
end;

function Sc(const Params: String): Integer;
begin
  Result := RunHidden(ExpandConstant('{sys}\sc.exe'), Params);
end;

// Whether the output of Command has Text in it.
function OutputHas(const Command, Text: String): Boolean;
begin
  Result := RunHidden(ExpandConstant('{cmd}'), '/C ' + Command + ' | find /I "' + Text + '"') = 0;
end;

function AppRunning: Boolean;
begin
  Result := OutputHas('tasklist /NH /FI "IMAGENAME eq local-kvm.exe"', 'local-kvm.exe');
end;

// Stops the service, then ends the app, its engine and its helper. False when one of them is
// still there after 15 seconds.
function StopEverything: Boolean;
var
  Tries: Integer;
begin
  // Returns only once the service has stopped; it fails when there is none or it is not running.
  RunHidden(ExpandConstant('{sys}\net.exe'), 'stop ' + ServiceName);
  // What is left now is the app and its own children, not the service or its engine.
  if AppRunning then
    AppWasRunning := True;
  // No /T: when the app updates itself, this setup is its child.
  RunHidden(ExpandConstant('{sys}\taskkill.exe'), '/F /IM local-kvm.exe');
  Tries := 0;
  while AppRunning and (Tries < 30) do
  begin
    Sleep(500);
    Tries := Tries + 1;
  end;
  Result := not AppRunning;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if OutputHas('sc query ' + ServiceName, 'RUNNING') then
    StoppedService := True;
  if not StopEverything then
  begin
    Result := 'Local KVM is still running. Restart the computer and run this setup again.';
    Log(Result);
  end;
end;

// Setup ended early, cancelled or failed: do not leave the service stopped.
procedure DeinitializeSetup;
begin
  if StoppedService and not ReachedPostInstall then
    Sc('start ' + ServiceName);
end;

procedure Report(const Failed: String);
begin
  Log('FAILED: ' + Failed);
  SuppressibleMsgBox('Local KVM was installed, but this did not work: ' + Failed + '.' + #13#10 + #13#10 +
    'Run this setup again. Until it works, administrator windows and the lock screen may not be controllable.',
    mbError, MB_OK, IDOK);
end;

procedure RegisterService;
var
  Settings: String;
  Code: Integer;
begin
  // The quotes around the exe are part of the service's command line.
  Settings := ServiceName + ' binPath= "\"' + ExpandConstant('{app}\local-kvm.exe') + '\" --service" start= auto';
  // 1060: there is no such service yet.
  if Sc('query ' + ServiceName) = 1060 then
    Code := Sc('create ' + Settings + ' DisplayName= "Local KVM"')
  else
    Code := Sc('config ' + Settings);
  if Code <> 0 then
    Report(Format('registering the service (sc error %d)', [Code]));
  // Start it again when it dies (a failure here is only logged).
  Sc('failure ' + ServiceName + ' reset= 86400 actions= restart/5000/restart/5000/restart/30000');
end;

procedure StartService;
var
  Code, Tries: Integer;
begin
  Code := Sc('start ' + ServiceName);
  // 1056: it is running already.
  if (Code <> 0) and (Code <> 1056) then
  begin
    Report(Format('starting the service (sc error %d)', [Code]));
    exit;
  end;
  // "sc start" does not wait for the service to come up.
  for Tries := 1 to 20 do
  begin
    if OutputHas('sc query ' + ServiceName, 'RUNNING') then
      exit;
    Sleep(500);
  end;
  Report('the service did not start');
end;

// The same command as the app's "Set up firewall" (firewall_cmdline in src/gui/sys.rs).
procedure AddFirewallRule;
var
  Code: Integer;
begin
  Code := RunHidden(ExpandConstant('{cmd}'),
    '/c netsh advfirewall firewall delete rule name="Local KVM" & netsh advfirewall firewall add rule name="Local KVM" dir=in action=allow program="' +
    ExpandConstant('{app}\local-kvm.exe') + '" enable=yes profile=private');
  if Code <> 0 then
    Report(Format('adding the firewall rule (netsh error %d)', [Code]));
end;

procedure AllowServiceSas;
var
  Value: Cardinal;
begin
  if not RegQueryDWordValue(HKEY_LOCAL_MACHINE, PolicyKey, SasValue, Value) then
    Value := 0;
  if (Value and 1) <> 0 then
    exit;
  if not RegWriteDWordValue(HKEY_LOCAL_MACHINE, OwnKey, AddedSasValue, 1)
    or not RegWriteDWordValue(HKEY_LOCAL_MACHINE, PolicyKey, SasValue, Value or 1) then
    Report('allowing the service to send Ctrl+Alt+Del');
end;

procedure RemoveServiceSas;
var
  Added, Value: Cardinal;
begin
  if RegQueryDWordValue(HKEY_LOCAL_MACHINE, OwnKey, AddedSasValue, Added) and (Added = 1)
    and RegQueryDWordValue(HKEY_LOCAL_MACHINE, PolicyKey, SasValue, Value) and ((Value and 1) <> 0) then
  begin
    if Value = 1 then
      RegDeleteValue(HKEY_LOCAL_MACHINE, PolicyKey, SasValue)
    else
      RegWriteDWordValue(HKEY_LOCAL_MACHINE, PolicyKey, SasValue, Value - 1);
  end;
  RegDeleteKeyIncludingSubkeys(HKEY_LOCAL_MACHINE, OwnKey);
end;

procedure DeleteOld(const FileName: String);
begin
  if FileExists(FileName) and not DeleteFile(FileName) then
    Log('cannot delete ' + FileName);
end;

// Whether Dir is Folder or lies inside it.
function IsUnder(const Dir, Folder: String): Boolean;
begin
  Result := Pos(Lowercase(AddBackslash(Folder)), Lowercase(AddBackslash(Dir))) = 1;
end;

// Where the per-user install is: what its uninstall key says, when that is a full path to a
// folder with the app in it, else its default folder. The user can write the key, and setup
// deletes there as administrator: no folder of the system or of all users' programs, and no
// short name (~) that could stand for one.
function OldInstallDir: String;
var
  Value: String;
begin
  Result := ExpandConstant('{localappdata}\Programs\Local KVM');
  if not RegQueryStringValue(HKEY_CURRENT_USER, OldUninstallKey, 'InstallLocation', Value) then
    exit;
  Value := RemoveBackslashUnlessRoot(Value);
  if (Length(Value) > 3) and (Copy(Value, 2, 2) = ':\') then
    if FileExists(Value + '\local-kvm.exe') then
    begin
      // Without "..", so that the text says where it is.
      Value := ExpandFileName(Value);
      if (Pos('~', Value) = 0) and not IsUnder(Value, ExpandConstant('{autopf}'))
        and not IsUnder(Value, ExpandConstant('{commonpf32}')) and not IsUnder(Value, ExpandConstant('{win}')) then
        Result := Value;
    end;
end;

// Removes the per-user install by hand: its uninstaller ends the process tree of local-kvm.exe,
// which this setup is in when the app updates itself. Only these files; %APPDATA%\local-kvm
// (settings and pairing) stays.
procedure RemoveOldInstall;
var
  Dir: String;
begin
  Dir := OldInstallDir;
  // Not when this install is in that folder.
  if CompareText(Dir, ExpandConstant('{app}')) = 0 then
    exit;
  DeleteOld(Dir + '\local-kvm.exe');
  DeleteOld(Dir + '\unins000.exe');
  DeleteOld(Dir + '\unins000.dat');
  DeleteOld(Dir + '\unins000.msg');
  // Only when empty.
  RemoveDir(Dir);
  DeleteOld(ExpandConstant('{userprograms}\Local KVM.lnk'));
  // [Icons] has put one for all users in its place.
  DeleteOld(ExpandConstant('{userdesktop}\Local KVM.lnk'));
  if RegKeyExists(HKEY_CURRENT_USER, OldUninstallKey) then
    RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, OldUninstallKey);
  // "Open at login" keeps working, from the new place.
  if RegValueExists(HKEY_CURRENT_USER, RunKey, 'LocalKVM') then
    if not RegWriteStringValue(HKEY_CURRENT_USER, RunKey, 'LocalKVM', '"' + ExpandConstant('{app}\local-kvm.exe') + '"') then
      Log('cannot update the "Open at login" entry');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    ReachedPostInstall := True;
    RemoveOldInstall;
    RegisterService;
    AddFirewallRule;
    AllowServiceSas;
    StartService;
    // Here and not in [Run], which comes before the service is there: the app would do without
    // it. As the user, not as the administrator setup runs as. Also after a setup run by hand
    // that ended the app.
    if RelaunchRequested or (AppWasRunning and not WizardSilent) then
    begin
      Relaunched := ExecAsOriginalUser(ExpandConstant('{app}\local-kvm.exe'), '', '', SW_SHOWNORMAL, ewNoWait, Code);
      if not Relaunched then
        Log(Format('cannot start the app again (error %d)', [Code]));
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  // Before the files are removed.
  if CurUninstallStep = usUninstall then
  begin
    if not StopEverything then
      Log('local-kvm.exe is still running');
    Sc('delete ' + ServiceName);
    RemoveServiceSas;
    RunHidden(ExpandConstant('{sys}\netsh.exe'), 'advfirewall firewall delete rule name="Local KVM"');
  end;
end;
