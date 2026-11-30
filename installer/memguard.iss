; MemGuard installer (Inno Setup 6.3+). Build after `cargo build --release`:
;   iscc /DVersion=0.9.0 installer\memguard.iss
#ifndef Version
  #define Version "0.0.0"
#endif

[Setup]
AppId={{6F3B2A71-0C4E-4C8B-9E0A-2B7D5E1C9A43}
AppName=MemGuard
AppVersion={#Version}
AppPublisher=Diellon
AppPublisherURL=https://github.com/Diellon/memguard
DefaultDirName={autopf}\MemGuard
DisableProgramGroupPage=yes
; Program Files: only administrators can replace the exe that the elevated
; "Start with Windows" task runs.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\dist
OutputBaseFilename=memguard-{#Version}-setup
SetupIconFile=..\assets\memguard.ico
UninstallDisplayIcon={app}\memguard.exe
UninstallDisplayName=MemGuard
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; Closes a running MemGuard so an update can replace the exe.
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "autostart"; Description: "Start with Windows (with administrator rights, no UAC prompt)"

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\memguard.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\MemGuard"; Filename: "{app}\memguard.exe"

[Run]
Filename: "{app}\memguard.exe"; Parameters: "--autostart on"; Tasks: autostart; Flags: runhidden waituntilterminated; StatusMsg: "Setting up Start with Windows..."
Filename: "{app}\memguard.exe"; Description: "Start MemGuard now"; Flags: nowait postinstall skipifsilent runascurrentuser

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im memguard.exe"; Flags: runhidden; RunOnceId: "StopMemGuard"
Filename: "{app}\memguard.exe"; Parameters: "--autostart off"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveTask"
