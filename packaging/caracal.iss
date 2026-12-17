; Inno Setup. Built by scripts/package.sh, which gives Version.
[Setup]
AppId={{6B1F6E7C-2E0B-4B53-9A55-7D1B0C3C8E21}
AppName=Caracal
AppVersion={#Version}
AppPublisher=equake
AppPublisherURL=https://github.com/equake/caracal
DefaultDirName={autopf}\Caracal
DefaultGroupName=Caracal
DisableProgramGroupPage=yes
; For this user only, without asking for an administrator.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\caracal.exe
OutputDir=..\target\packages
OutputBaseFilename=caracal-{#Version}-windows-x86_64-setup
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "pt"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "..\target\release\caracal.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\packages\LICENCES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Caracal"; Filename: "{app}\caracal.exe"
Name: "{autodesktop}\Caracal"; Filename: "{app}\caracal.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\caracal.exe"; Description: "{cm:LaunchProgram,Caracal}"; Flags: nowait postinstall skipifsilent
