; Compiled on Windows by ISCC after the runtime has been staged and signed.
; AppVersion, PayloadDir, OutputDir and IconPath are supplied by the build.
[Setup]
AppId=SpencerMacroUtilities
AppName=Spencer Macro Utilities
AppVersion={#AppVersion}
AppPublisher=Spencer's Open Source Macro Industries
AppPublisherURL=https://github.com/Spencer0187/Spencer-Macro-Utilities
AppUpdatesURL=https://github.com/Spencer0187/Spencer-Macro-Utilities/releases/latest
DefaultDirName={localappdata}\Programs\Spencer Macro Utilities
DefaultGroupName=Spencer Macro Utilities
DisableProgramGroupPage=yes
DisableDirPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayIcon={app}\Spencer-Macro-Utilities.exe
SetupIconFile={#IconPath}
OutputDir={#OutputDir}
OutputBaseFilename=Spencer-Macro-Utilities-Setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
VersionInfoCompany=Spencer's Open Source Macro Industries
VersionInfoDescription=Spencer Macro Utilities Setup
VersionInfoVersion={#AppVersion}
VersionInfoProductName=Spencer Macro Utilities
VersionInfoProductTextVersion={#AppVersion}
VersionInfoOriginalFileName=Spencer-Macro-Utilities-Setup.exe
; Only the runtime is installed. Profiles stay in their existing LocalAppData path.
InfoBeforeFile={#PayloadDir}\PRIVACY.md

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Spencer Macro Utilities"; Filename: "{app}\Spencer-Macro-Utilities.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\Spencer-Macro-Utilities.exe"; Description: "Launch Spencer Macro Utilities"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent
