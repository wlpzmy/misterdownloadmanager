; Mister Download Manager's Windows installer (Inno Setup 6). Built by tools/installer/build.ps1,
; which passes /DAppVersion=..., /DFileVersion=..., /DArch=... and /DBin=... and, when a
; certificate is set up, /DSign with /Smdmsign=...; /DWin7 for Windows 7's build (build.ps1
; -Windows7, docs/windows-7.md); or, for programs signed elsewhere (SignPath, release.yml),
; /DUninstallerDir=<the folder of the signed uninstaller>, /DBin then naming the signed programs'.
;
; Install for the current user (no administrator rights, %LOCALAPPDATA%\Programs) or for
; everyone (Program Files); the wizard asks. Tasks: browser integration (native messaging host
; for Chrome, Edge, Brave and Firefox), .torrent files and magnet links, start with Windows, a
; desktop shortcut. A running MDM is asked to save and quit first (/exit). Uninstalling asks
; whether to keep the download list and settings; removing them also removes MDM's sign-ins from
; Windows Credential Manager (misterdownloadmanager --forget-sign-ins).

; The version, from tools/release/version.py (build.ps1): AppVersion its display form (0.6.0, or
; 0.6.0-pre.1 between releases), FileVersion Windows' four numbers (win4: 0.6.0.0, 0.5.65535.1,
; ordered as the versions are). Never written here: Cargo.toml is the one source.
#ifndef AppVersion
  #error AppVersion is not set: build with tools/installer/build.ps1 (tools/release/version.py)
#endif
#ifndef FileVersion
  #error FileVersion is not set: build with tools/installer/build.ps1 (tools/release/version.py)
#endif
#define AppName "Mister Download Manager"
#define AppExe "misterdownloadmanager.exe"
#define HostExe "misterdownloadmanager-nmhost.exe"
#define Root "..\.."
; The processor (build.ps1 -Arch): x64, arm64 or x86, an installer each; and the folder its
; programs were built in (target\<Rust's target>\release).
#ifndef Arch
  #define Arch "x64"
#endif
#ifndef Bin
  #define Bin Root + "\target\x86_64-pc-windows-msvc\release"
#endif
; MDM's own ffmpeg for the processor (#2350): the zip tools/release/ffmpeg-builds.txt names, as
; build.ps1 downloaded and checked it (/DFfmpeg=...). MDM places it as its own copy at its first
; start (crates/tools/src/ffmpeg.rs BUNDLED); the uninstaller removes it with the programs.
#ifndef Ffmpeg
  #error Ffmpeg is not set: build with tools/installer/build.ps1 (it downloads the build)
#endif

[Setup]
; Never change AppId: upgrades and the uninstaller find the installation by it.
AppId={{667DB4D8-32C2-4487-A0E5-5825BF29778C}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Ahmed Nefzaoui
AppPublisherURL=https://github.com/anefzaoui/misterdownloadmanager
AppSupportURL=https://github.com/anefzaoui/misterdownloadmanager/issues
AppUpdatesURL=https://github.com/anefzaoui/misterdownloadmanager/releases
AppCopyright=Copyright (C) 2026 Ahmed Nefzaoui
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
; The Run entry is the installing user's, also when installing for everyone.
UsedUserAreasWarning=no
; One installer per processor, all with the same AppId: the ARM64 one run on a Windows on ARM PC
; that has the x64 one replaces it in place. x64 runs on x64 Windows and, emulated, on Windows 11
; on ARM; ARM64 on Windows on ARM only; the 32-bit one on 32-bit Windows only (x86os): on a 64-bit
; one it would replace a per-user x64 copy (which would then update to the 32-bit files for good)
; or add a second copy in Program Files (x86). There Setup refuses with its own message, which
; names the processors it is for.
#if Arch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#elif Arch == "x86"
ArchitecturesAllowed=x86os
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif
; Windows 10 and later; Windows 7 SP1 for Windows 7's build (its programs are built for Windows 7,
; tools/win7). Inno Setup 6.3 and later run on Windows 7 SP1 with its updates.
#ifdef Win7
MinVersion=6.1sp1
#else
MinVersion=10.0
#endif
WizardStyle=modern
SetupIconFile={#Root}\crates\app\assets\icons\app\mdm.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
OutputDir={#Root}\target\dist
; x64's keeps the name it had before there were others: MDM's Update now looks for it by name.
; Windows 7's names "win7" and its processor (crates/tools/src/update.rs Install::assets_of).
#ifdef Win7
OutputBaseFilename=MisterDownloadManager-{#AppVersion}-setup-win7-{#Arch}
#elif Arch == "x64"
OutputBaseFilename=MisterDownloadManager-{#AppVersion}-setup
#else
OutputBaseFilename=MisterDownloadManager-{#AppVersion}-setup-{#Arch}
#endif
; A 64 MB dictionary (#25): an 8 MB one (lzma2/max) only finds what repeats close by in the
; solid archive. A few MB smaller; building needs about 750 MB of memory, installing 64 MB.
Compression=lzma2/ultra64
SolidCompression=yes
ChangesAssociations=yes
; A running MDM is asked to quit by [Code] (it holds the mutex MisterDownloadManager.Running);
; AppMutex isn't used because it would refuse to start before that. Restart Manager is the
; fallback for anything else holding the files (a browser running the host).
CloseApplications=yes
VersionInfoVersion={#FileVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoProductVersion={#FileVersion}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoCompany=Ahmed Nefzaoui
VersionInfoDescription={#AppName} setup
VersionInfoProductName={#AppName}
#ifdef Sign
SignTool=mdmsign
SignedUninstaller=yes
  #define SignFlag "signonce"
#else
  #define SignFlag ""
#endif
#ifdef UninstallerDir
; Signed outside Inno Setup: a first compile only writes the uninstaller (uninst-*.e32) to this
; folder and stops; once it is signed there, the next compile puts its signature in the setup.
SignedUninstaller=yes
SignedUninstallerDir={#UninstallerDir}
#endif

; Every interface language (i18n/languages.tsv): tools/installer/languages.py writes the list and
; the translations of the messages below. The wizard starts in Windows' display language.
#include "languages.iss"

[CustomMessages]
lang_en.TaskBrowser=Set up &browser integration (Chrome, Edge, Brave, Firefox)
lang_en.TaskTorrents=Open .&torrent files and magnet links with {#AppName}
lang_en.TaskStartup=Start {#AppName} when &Windows starts
lang_en.TaskGroupOther=Other:
lang_en.Launch=Start {#AppName}
lang_en.KeepData=Also delete your download list and settings?%n%nYour downloaded files are not touched either way.
; Setup's last step, the check that MDM can run here (#2544, [Code] CheckMdmCanRun).
lang_en.NeedRuntimeTitle=A Microsoft component is missing
lang_en.NeedRuntime={#AppName} needs Microsoft's Visual C++ Redistributable, a free part of Windows that this PC doesn't have, or has damaged.%n%nSetup can download it from Microsoft and install it now. Windows asks for your permission first.
lang_en.NeedStillMissing=It is still missing.
lang_en.NeedDownload=&Download and install
lang_en.NeedContinue=&Continue anyway
lang_en.NeedDownloadingTitle=Downloading a Microsoft component
lang_en.NeedDownloadingDesc=Setup downloads it from Microsoft, then installs it.
lang_en.NeedDownloadFailed=The download didn't work:%n%n%1
lang_en.NeedNotFromMicrosoft=Setup couldn't confirm that the downloaded file comes from Microsoft, so it didn't run it.
lang_en.NeedInstallFailed=The installer of the Microsoft component didn't finish (code %1).
lang_en.NeedRendererTitle=Your graphics driver may be missing or too old
lang_en.NeedRenderer={#AppName} couldn't find a way to draw its windows with Direct3D 12 on this PC. It tries OpenGL when it starts, but its window may not open.%n%nUpdate your graphics driver, through Windows Update or from the maker of your PC or graphics card (Intel, AMD or NVIDIA). There is nothing to download for {#AppName} itself.
lang_en.NeedHelp=Open &help

; 32-bit Windows' setup run on 64-bit Windows (x86os above): which setup to take instead. Other
; languages show Setup's own message, that this Windows isn't supported.
#if Arch == "x86"
[Messages]
  #ifdef Win7
lang_en.WindowsVersionNotSupported=This is the setup for 32-bit Windows 7, and this computer runs 64-bit Windows. Download MisterDownloadManager-{#AppVersion}-setup-win7-x64.exe instead (or MisterDownloadManager-{#AppVersion}-setup.exe on Windows 10 or 11).
  #else
lang_en.WindowsVersionNotSupported=This is the setup for 32-bit Windows, and this computer runs 64-bit Windows. Download MisterDownloadManager-{#AppVersion}-setup.exe instead (or MisterDownloadManager-{#AppVersion}-setup-arm64.exe on a Windows on ARM PC).
  #endif
#endif

[Tasks]
Name: "browser"; Description: "{cm:TaskBrowser}"
Name: "torrents"; Description: "{cm:TaskTorrents}"
Name: "startup"; Description: "{cm:TaskStartup}"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:TaskGroupOther}"; Flags: unchecked

[Files]
Source: "{#Bin}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion {#SignFlag}
Source: "{#Bin}\{#HostExe}"; DestDir: "{app}"; Flags: ignoreversion {#SignFlag}
Source: "{#Bin}\misterdownloadmanager-cli.exe"; DestDir: "{app}"; Flags: ignoreversion {#SignFlag}
Source: "{#Bin}\misterdownloadmanager-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion {#SignFlag}
; The extension, for "Load unpacked" (Chromium) and about:debugging (Firefox) until it is in
; the stores.
Source: "{#Root}\target\extension\chromium\*"; DestDir: "{app}\extension\chromium"; Flags: ignoreversion recursesubdirs
Source: "{#Root}\target\extension\mdm-firefox.xpi"; DestDir: "{app}\extension"; Flags: ignoreversion
Source: "{#Root}\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "{#Root}\ATTRIBUTION.md"; DestDir: "{app}"; DestName: "ATTRIBUTION.txt"; Flags: ignoreversion
; Not signed here: mdm-ffmpeg's file, byte for byte the one the signed list names.
Source: "{#Ffmpeg}"; DestDir: "{app}\ffmpeg"; DestName: "ffmpeg.zip"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; The language chosen in the wizard ({language}: "lang_" + a languages.tsv code with "_" for "-",
; see languages.py inno_name). The app
; takes it on its first start, when it has no language setting yet (settings.rs), then deletes it.
Root: HKCU; Subkey: "Software\MisterDownloadManager"; ValueType: string; ValueName: "InstallLanguage"; ValueData: "{language}"; Flags: uninsdeletevalue uninsdeletekeyifempty
; Start with Windows: the same value Options -> "Launch on startup" writes and reads, with the
; argument that starts MDM in the notification area (#226; win32.rs startup_command).
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "MisterDownloadManager"; ValueData: """{app}\{#AppExe}"" /startup"; Flags: uninsdeletevalue; Tasks: startup
; The "torrents" task, ticked or not: Torrent settings' switch on the app's first start that hasn't
; decided it (#1058: it then also decides whether the browser hands .torrent downloads over;
; settings.rs settle_torrent_handler). Only read, once.
Root: HKCU; Subkey: "Software\MisterDownloadManager"; ValueType: string; ValueName: "InstallTorrents"; ValueData: "1"; Flags: uninsdeletevalue uninsdeletekeyifempty; Tasks: torrents
Root: HKCU; Subkey: "Software\MisterDownloadManager"; ValueType: string; ValueName: "InstallTorrents"; ValueData: "0"; Flags: uninsdeletevalue uninsdeletekeyifempty; Tasks: not torrents
; .torrent files and magnet links (HKA: the user's or everyone's classes, as installed).
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.torrent"; ValueType: string; ValueName: ""; ValueData: "Torrent file"; Flags: uninsdeletekey; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.torrent\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.torrent\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\.torrent"; ValueType: string; ValueName: ""; ValueData: "MisterDownloadManager.torrent"; Flags: uninsdeletekeyifempty; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\.torrent\OpenWithProgids"; ValueType: string; ValueName: "MisterDownloadManager.torrent"; ValueData: ""; Flags: uninsdeletevalue uninsdeletekeyifempty; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\magnet"; ValueType: string; ValueName: ""; ValueData: "URL:Magnet link"; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\magnet"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\magnet\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\magnet\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""; Tasks: torrents
; Windows' Default apps (#1091): MDM listed for MAGNET and .torrent, where the user picks it (a
; choice recorded there for another program stays first, and no program may change it). The
; same keys and names as win32.rs set_torrent_handlers; ApplicationName matches the
; RegisteredApplications value's name, and each association has an MDM-only ProgID. The app
; writes its description in the interface language for the user's own registration.
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.Magnet"; ValueType: string; ValueName: ""; ValueData: "URL:Magnet link"; Flags: uninsdeletekey; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.Magnet"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.Magnet\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"",0"; Tasks: torrents
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.Magnet\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""; Tasks: torrents
Root: HKA; Subkey: "Software\MisterDownloadManager\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#AppName}"; Flags: uninsdeletekey; Tasks: torrents
Root: HKA; Subkey: "Software\MisterDownloadManager\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Downloads files, videos and torrents"; Tasks: torrents
Root: HKA; Subkey: "Software\MisterDownloadManager\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: """{app}\{#AppExe}"",0"; Tasks: torrents
Root: HKA; Subkey: "Software\MisterDownloadManager\Capabilities\FileAssociations"; ValueType: string; ValueName: ".torrent"; ValueData: "MisterDownloadManager.Torrent"; Tasks: torrents
Root: HKA; Subkey: "Software\MisterDownloadManager\Capabilities\UrlAssociations"; ValueType: string; ValueName: "magnet"; ValueData: "MisterDownloadManager.Magnet"; Tasks: torrents
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "{#AppName}"; ValueData: "Software\MisterDownloadManager\Capabilities"; Flags: uninsdeletevalue; Tasks: torrents

; Telegram download manifests: MDM's own ProgID and the literal .tgmanifest.json class. The
; .json class is deliberately not touched. win32.rs register_telegram_manifest writes the same
; keys for the current user (and updates the path after a portable move).
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.TelegramManifest"; ValueType: string; ValueName: ""; ValueData: "Telegram download manifest"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.TelegramManifest\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"
Root: HKA; Subkey: "Software\Classes\MisterDownloadManager.TelegramManifest\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""
Root: HKA; Subkey: "Software\Classes\.tgmanifest.json"; ValueType: string; ValueName: ""; ValueData: "MisterDownloadManager.TelegramManifest"; Flags: uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.tgmanifest.json\OpenWithProgids"; ValueType: string; ValueName: "MisterDownloadManager.TelegramManifest"; ValueData: ""; Flags: uninsdeletevalue uninsdeletekeyifempty

[Run]
Filename: "{app}\{#HostExe}"; Parameters: "--register"; Flags: runhidden; Tasks: browser; Check: not IsAdminInstallMode
Filename: "{app}\{#HostExe}"; Parameters: "--register --all-users"; Flags: runhidden; Tasks: browser; Check: IsAdminInstallMode
Filename: "{app}\{#AppExe}"; Description: "{cm:Launch}"; Flags: nowait postinstall skipifsilent
; Update now in MDM runs this setup silently with /relaunch=1: MDM starts again once installed,
; as the user (not as the administrator an all-users update asked for).
Filename: "{app}\{#AppExe}"; Parameters: "/updated"; Flags: nowait runasoriginaluser; Check: Relaunch

[UninstallRun]
; Torrents and Windows Firewall (#1663): this program's inbound rules, if Allow added them. Asks
; for elevation only when a rule is there and the uninstaller isn't elevated already.
Filename: "{app}\{#AppExe}"; Parameters: "--firewall-remove"; Flags: runhidden waituntilterminated; RunOnceId: "FirewallRule"
Filename: "{app}\{#HostExe}"; Parameters: "--unregister"; Flags: runhidden; RunOnceId: "UnregisterUser"; Check: not IsAdminInstallMode
Filename: "{app}\{#HostExe}"; Parameters: "--unregister --all-users"; Flags: runhidden; RunOnceId: "UnregisterAll"; Check: IsAdminInstallMode

[UninstallDelete]
Type: files; Name: "{app}\com.misterdownloadmanager.host*.json"

[Code]
const
  RunningMutex = 'MisterDownloadManager.Running';

{ /relaunch=1 on the command line (MDM's Update now): start MDM again after installing. }
function Relaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;

{ Whether a process runs Exe. MDM's crash monitor is a second process from the same exe
  (crash.rs) and holds no mutex, so the main app can be gone while it still runs the file. }
function ExeRunning(Exe: String): Boolean;
var
  Locator, Services, Processes: Variant;
  Path: String;
begin
  Result := False;
  Path := Exe;
  { WQL takes a backslash and a quote doubled. }
  StringChangeEx(Path, '\', '\\', True);
  StringChangeEx(Path, '''', '''''', True);
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Services := Locator.ConnectServer('.', 'root\cimv2');
    Processes := Services.ExecQuery(
      'SELECT ExecutablePath FROM Win32_Process WHERE ExecutablePath = ''' + Path + '''');
    Result := Processes.Count > 0;
  except
    Log(Format('ExeRunning: %s: %s', [Exe, GetExceptionMessage]));
  end;
end;

{ Ask a running MDM to save and quit and wait up to 15 s for it (by its mutex); then up to 15 s
  more for any process still running the exe, its crash monitor included. }
procedure ExitRunningApp(Exe: String);
var
  Code, Waited: Integer;
begin
  if CheckForMutexes(RunningMutex) and FileExists(Exe) then
  begin
    Exec(Exe, '/exit', '', SW_HIDE, ewWaitUntilTerminated, Code);
    Waited := 0;
    while CheckForMutexes(RunningMutex) and (Waited < 15000) do
    begin
      Sleep(250);
      Waited := Waited + 250;
    end;
  end;
  { The crash monitor leaves up to about 10 s after the app (crashui.rs): its own 15 s. }
  Waited := 0;
  while FileExists(Exe) and (Waited < 15000) and ExeRunning(Exe) do
  begin
    Sleep(250);
    Waited := Waited + 250;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  ExitRunningApp(ExpandConstant('{app}\{#AppExe}'));
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  ExitRunningApp(ExpandConstant('{app}\{#AppExe}'));
  Result := True;
end;

{ Remove a class key only while it still points at us (another program may have taken over
  magnet links or .torrent files since). }
procedure ForgetIfOurs(Key, Ours: String);
var
  Value: String;
begin
  if RegQueryStringValue(HKA, Key + '\shell\open\command', '', Value) and (Pos(Lowercase(Ours), Lowercase(Value)) > 0) then
    RegDeleteKeyIncludingSubkeys(HKA, Key);
end;

{ Asked before the files go (the sign-ins are removed by MDM itself), the list and settings
  removed after. A silent uninstall keeps both. }
var
  RemoveData: Boolean;

{ ---- Setup's last step: can MDM run here? (#2544) ----

  The installed program is started with --self-check (crates/app/src/selfcheck.rs): no window, no
  data folder. Its exit code names what is missing; its output goes to setup's log. What can be
  installed is offered (Microsoft's own installer, downloaded, its signature checked, run, waited
  for, and the check run again), the rest is explained; the user can always go on. Silent installs
  and updates only log it. }
const
  { Windows' loader's codes for a program that can't start: a library not found (0xC0000135),
    the wrong one, such as a 32-bit copy for a 64-bit program (0xC000007B, #785), one that failed
    to start (0xC0000142), or lacks a function (0xC0000139, 0xC0000138). }
  StatusDllNotFound = -1073741515;
  StatusInvalidImageFormat = -1073741701;
  StatusDllInitFailed = -1073741502;
  StatusEntryPointNotFound = -1073741511;
  StatusOrdinalNotFound = -1073741512;
  { An installer's "done, Windows should restart": Microsoft's runtime says so when it couldn't
    replace a file in use. MDM carries its runtime inside and doesn't need that restart, so setup
    never offers one (a restart chosen by default on the last page would take one stray Enter). }
  ErrorSuccessRebootRequired = 3010;

type
  { One thing MDM needs: a row of selfcheck.rs NEEDS (same Id and Code) that setup can act on. }
  TNeed = record
    Id: String;
    { --self-check's exit code when it is missing. }
    Code: Integer;
    { What a program that can't start at all most likely lacks (Windows' loader's codes above). }
    OnStartFailure: Boolean;
    { Custom messages' names: what is missing, and what to do. }
    Title, Text: String;
    { Something to download and run: Microsoft's installer for this setup's processor, the name it
      is saved as and its arguments. '' when nothing downloads: the text is explained. }
    Url, FileName, Params: String;
    { An explanation's optional button (a custom message's name) and the page it opens. }
    Button, ButtonUrl: String;
  end;

var
  Needs: array of TNeed;
  DownloadPage: TDownloadWizardPage;

procedure AddNeed(Id: String; Code: Integer; OnStartFailure: Boolean; Title, Text, Url, FileName, Params, Button, ButtonUrl: String);
var
  N: Integer;
begin
  N := GetArrayLength(Needs);
  SetArrayLength(Needs, N + 1);
  Needs[N].Id := Id;
  Needs[N].Code := Code;
  Needs[N].OnStartFailure := OnStartFailure;
  Needs[N].Title := Title;
  Needs[N].Text := Text;
  Needs[N].Url := Url;
  Needs[N].FileName := FileName;
  Needs[N].Params := Params;
  Needs[N].Button := Button;
  Needs[N].ButtonUrl := ButtonUrl;
end;

{ The table. A new check (#1380's Windows 7 updates, #2545's network) is one row here, with the
  code its selfcheck.rs row has. selfcheck.rs `libraries` (11) is Linux's: no row. }
procedure InitNeeds;
begin
  { Microsoft's Visual C++ runtime, its latest supported version for this processor (Microsoft's
    own link, aka.ms/vc14). MDM's programs carry it inside since 0.6.0: a safety net. }
  AddNeed('runtime', 10, True, 'NeedRuntimeTitle', 'NeedRuntime',
    'https://aka.ms/vc14/vc_redist.{#Arch}.exe', 'vc_redist.{#Arch}.exe', '/install /passive /norestart', '', '');
  AddNeed('renderer', 12, False, 'NeedRendererTitle', 'NeedRenderer', '', '', '',
    'NeedHelp', 'https://misterdownloadmanager.com/help/troubleshooting.html#the-window-freezes-or-draws-wrongly');
end;

procedure InitializeWizard;
begin
  InitNeeds;
  DownloadPage := CreateDownloadPage(CustomMessage('NeedDownloadingTitle'), CustomMessage('NeedDownloadingDesc'), nil);
end;

{ Runs the installed MDM's --self-check; its output goes to the log. False: it couldn't be run at
  all (Code is then Windows' error). }
function RunSelfCheck(var Code: Integer): Boolean;
var
  Output: TExecOutput;
  I: Integer;
begin
  Result := ExecAndCaptureOutput(ExpandConstant('{app}\{#AppExe}'), '--self-check', ExpandConstant('{app}'),
    SW_HIDE, ewWaitUntilTerminated, Code, Output);
  if not Result then
  begin
    Log(Format('Self-check: MDM could not be run: %s', [SysErrorMessage(Code)]));
    Exit;
  end;
  for I := 0 to GetArrayLength(Output.StdOut) - 1 do
    Log('Self-check: ' + Output.StdOut[I]);
  for I := 0 to GetArrayLength(Output.StdErr) - 1 do
    Log('Self-check: ' + Output.StdErr[I]);
  Log(Format('Self-check: exit code %d (0x%.8x)', [Code, Code]));
end;

{ The row a check's result names: -1 for none (all there, or nothing setup knows). }
function NeedFor(Started: Boolean; Code: Integer): Integer;
var
  I: Integer;
  StartFailed: Boolean;
begin
  Result := -1;
  if not Started or (Code = 0) then
    Exit;
  StartFailed := (Code = StatusDllNotFound) or (Code = StatusInvalidImageFormat) or (Code = StatusDllInitFailed)
    or (Code = StatusEntryPointNotFound) or (Code = StatusOrdinalNotFound);
  if StartFailed then
    Log('Self-check: MDM could not start (Windows'' loader)');
  for I := 0 to GetArrayLength(Needs) - 1 do
    if (StartFailed and Needs[I].OnStartFailure) or (not StartFailed and (Needs[I].Code = Code)) then
    begin
      Result := I;
      Exit;
    end;
  Log('Self-check: no check of setup''s has this result: nothing asked');
end;

{ Nothing to download: what is wrong and what to do; the button, if any, opens its page. }
procedure Explain(N: Integer);
var
  ErrorCode: Integer;
begin
  if Needs[N].Button = '' then
    TaskDialogMsgBox(CustomMessage(Needs[N].Title), CustomMessage(Needs[N].Text), mbInformation, MB_OK, [], 0)
  else if TaskDialogMsgBox(CustomMessage(Needs[N].Title), CustomMessage(Needs[N].Text), mbInformation,
    MB_OKCANCEL, [CustomMessage(Needs[N].Button), CustomMessage('NeedContinue')], 0) = IDOK then
    ShellExecAsOriginalUser('open', Needs[N].ButtonUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
end;

{ Download it now? Again: it was installed once and is still missing. }
function Offer(N: Integer; Again: Boolean): Boolean;
var
  Text: String;
begin
  Text := CustomMessage(Needs[N].Text);
  if Again then
    Text := CustomMessage('NeedStillMissing') + #13#10#13#10 + Text;
  { (A line of [Code] can't start with "[": Inno would take it for a section.) }
  Result := TaskDialogMsgBox(CustomMessage(Needs[N].Title), Text, mbConfirmation,
    MB_OKCANCEL, [CustomMessage('NeedDownload'), CustomMessage('NeedContinue')], IDOK) = IDOK;
end;

{ Downloads row N's installer into setup's temporary folder; False if it failed or was stopped. }
function DownloadNeed(N: Integer; var Path: String): Boolean;
begin
  Result := False;
  Path := ExpandConstant('{tmp}\' + Needs[N].FileName);
  DownloadPage.Clear;
  DownloadPage.Add(Needs[N].Url, Needs[N].FileName, '');
  DownloadPage.Show;
  try
    try
      DownloadPage.Download;
      Result := True;
    except
      if DownloadPage.AbortedByUser then
        Log('Self-check: download stopped by the user')
      else
      begin
        Log('Self-check: download failed: ' + GetExceptionMessage);
        MsgBox(FmtMessage(CustomMessage('NeedDownloadFailed'), [GetExceptionMessage]), mbError, MB_OK);
      end;
    end;
  finally
    DownloadPage.Hide;
  end;
end;

{ Is the file signed, validly, by Microsoft (its Authenticode signature, checked by Windows'
  PowerShell: the signer and its issuer Microsoft's, the chain trusted)? Anything else, or a
  check that can't run, is a no. }
function SignedByMicrosoft(Path: String): Boolean;
var
  Code: Integer;
begin
  StringChangeEx(Path, '''', '''''', True);
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "$s = Get-AuthenticodeSignature -LiteralPath ''' + Path + '''; ' +
    'if ($s.Status -eq ''Valid'' -and $s.SignerCertificate.Subject -like ''CN=Microsoft Corporation, O=Microsoft Corporation,*'' ' +
    '-and $s.SignerCertificate.Issuer -like ''*, O=Microsoft Corporation,*'') { exit 0 } else { exit 1 }"',
    '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  Log(Format('Self-check: signed by Microsoft: %d', [Ord(Result)]));
end;

{ Runs the downloaded installer and waits for it (it asks Windows for administrator rights
  itself). False only when it couldn't be started. }
function RunInstaller(N: Integer; Path: String): Boolean;
var
  Code: Integer;
begin
  Result := ShellExec('', Path, Needs[N].Params, '', SW_SHOWNORMAL, ewWaitUntilTerminated, Code);
  if not Result then
  begin
    Log(Format('Self-check: %s could not be run: %s', [Needs[N].FileName, SysErrorMessage(Code)]));
    Exit;
  end;
  Log(Format('Self-check: %s ended with %d', [Needs[N].FileName, Code]));
  if Code = ErrorSuccessRebootRequired then
    Log('Self-check: Microsoft''s runtime asks for a restart to finish cleaning up; MDM doesn''t need it')
  { 0: installed; 1638: a newer one was there; 1602: the user stopped it. }
  else if (Code <> 0) and (Code <> 1638) and (Code <> 1602) then
    MsgBox(FmtMessage(CustomMessage('NeedInstallFailed'), [IntToStr(Code)]), mbError, MB_OK);
end;

procedure CheckMdmCanRun;
var
  Code, N, Round: Integer;
  Started, Again: Boolean;
  Path: String;
begin
  Round := 0;
  repeat
    Round := Round + 1;
    Again := False;
    Started := RunSelfCheck(Code);
    N := NeedFor(Started, Code);
    if N < 0 then
      Exit;
    Log('Self-check: missing: ' + Needs[N].Id);
    if WizardSilent then
    begin
      Log('Self-check: a silent install: nothing asked');
      Exit;
    end;
    if Needs[N].Url = '' then
      Explain(N)
    else if Offer(N, Round > 1) then
    begin
      { Every way on comes back to the check: the user leaves with "Continue anyway". }
      Again := True;
      if DownloadNeed(N, Path) then
      begin
        if SignedByMicrosoft(Path) then
          RunInstaller(N, Path)
        else
          MsgBox(CustomMessage('NeedNotFromMicrosoft'), mbError, MB_OK);
        DeleteFile(Path);
      end;
    end
    else
      Log('Self-check: the user went on without it');
  until not Again;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    CheckMdmCanRun;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Value, Data: String;
  Code: Integer;
begin
  Data := ExpandConstant('{userappdata}\misterdownloadmanager');
  if CurUninstallStep = usUninstall then
  begin
    ForgetIfOurs('Software\Classes\magnet', ExpandConstant('{app}\{#AppExe}'));
    if RegQueryStringValue(HKA, 'Software\Classes\.torrent', '', Value) and (Value = 'MisterDownloadManager.torrent') then
      RegDeleteValue(HKA, 'Software\Classes\.torrent', '');
    { Default apps (#1091): what the app registered for this user (Torrent settings' switch),
      also when this install was everyone's. }
    if RegQueryStringValue(HKCU, 'Software\RegisteredApplications', '{#AppName}', Value) and (CompareText(Value, 'Software\MisterDownloadManager\Capabilities') = 0) then
      RegDeleteValue(HKCU, 'Software\RegisteredApplications', '{#AppName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\MisterDownloadManager\Capabilities');
    if RegQueryStringValue(HKCU, 'Software\Classes\MisterDownloadManager.Magnet\shell\open\command', '', Value) and (Pos(Lowercase(ExpandConstant('{app}\{#AppExe}')), Lowercase(Value)) > 0) then
      RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\MisterDownloadManager.Magnet');
    RemoveData := False;
    if DirExists(Data) and not UninstallSilent() then
      RemoveData := MsgBox(CustomMessage('KeepData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
    { The sign-ins MDM keeps in Windows Credential Manager (only MDM's own entries). }
    if RemoveData then
      Exec(ExpandConstant('{app}\{#AppExe}'), '--forget-sign-ins', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
  if (CurUninstallStep = usPostUninstall) and RemoveData then
    DelTree(Data, True, True, True);
end;
