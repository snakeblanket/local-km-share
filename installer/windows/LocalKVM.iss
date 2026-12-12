; Inno Setup script for the Windows installer: a per-user install (no administrator rights)
; into %LOCALAPPDATA%\Programs\Local KVM with a Start menu shortcut and an uninstaller.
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
DefaultDirName={localappdata}\Programs\Local KVM
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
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
; The app and its engine process run from the same exe: close them before files are replaced.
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

[Registry]
; "Open at login" (set by the app) is removed on uninstall; nothing is written on install.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "LocalKVM"; ValueType: none; Flags: uninsdeletevalue dontcreatekey

[Run]
Filename: "{app}\local-kvm.exe"; Description: "{cm:LaunchProgram,Local KVM}"; Flags: nowait postinstall skipifsilent
; The app updating itself runs this installer silently with /RELAUNCH=1 and wants to be back afterwards.
Filename: "{app}\local-kvm.exe"; Flags: nowait runasoriginaluser; Check: RelaunchRequested

[UninstallRun]
; Stop the app and its engine so their files can be removed.
Filename: "{sys}\taskkill.exe"; Parameters: "/F /T /IM local-kvm.exe"; Flags: runhidden; RunOnceId: "StopLocalKVM"

[Code]
function RelaunchRequested: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;
