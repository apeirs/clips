; Clips installer for Windows (Inno Setup 6.3+). Per-user, no admin rights.
;   ISCC /DAppVersion=0.2.0 /DArch=arm64 /DDist=<bundle dir> windows\clips.iss     (Arch: x64 or arm64)
; AppVersion is the version in Cargo.toml (the workflow passes it).

#define AppName "Clips"
#ifndef AppVersion
  #error Pass /DAppVersion=<the version in Cargo.toml>
#endif
#ifndef Arch
  #define Arch "x64"
#endif
#ifndef Dist
  #define Dist "..\dist\Clips-" + Arch
#endif

[Setup]
AppId={{8F3C2A51-6C7B-4B1E-9C61-3E0F2A7D9B11}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Clips
AppPublisherURL=https://github.com/apeirs/clips
AppSupportURL=https://github.com/apeirs/clips/issues
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=Clips-{#AppVersion}-windows-{#Arch}-setup
SetupIconFile=clips.ico
UninstallDisplayIcon={app}\bin\clips.exe
UninstallDisplayName={#AppName}
Compression=lzma2/ultra64
SolidCompression=yes
LZMANumBlockThreads=4
WizardStyle=modern
; Close a running Clips (and its recorder) to update it; it comes back below.
CloseApplications=yes
RestartApplications=no
MinVersion=10.0.19041
#if Arch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif

[Tasks]
Name: desktopicon; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[InstallDelete]
; Files from an older version that this one no longer has.
Type: filesandordirs; Name: "{app}\bin"
Type: filesandordirs; Name: "{app}\lib"
Type: filesandordirs; Name: "{app}\share"
Type: filesandordirs; Name: "{app}\libexec"

[Files]
Source: "{#Dist}\*"; DestDir: "{app}"; Flags: recursesubdirs createallsubdirs ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\bin\clips.exe"; Comment: "Your game clips: watch, cut and share"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\bin\clips.exe"; Tasks: desktopicon

[Registry]
; Instant Replay's start-at-sign-in entry (written by the app while it's on) goes with the app.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "Clips Instant Replay"; ValueType: none; Flags: uninsdeletevalue dontcreatekey

[Run]
; Instant Replay picks up where it was (it exits right away when it's off).
Filename: "{app}\bin\clips.exe"; Parameters: "--recorder"; Flags: nowait runasoriginaluser
Filename: "{app}\bin\clips.exe"; Description: "Open Clips"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -WindowStyle Hidden -Command ""Get-Process clips,gdbus -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like '{app}\*' } | Stop-Process -Force"""; Flags: runhidden waituntilterminated; RunOnceId: "StopClips"
