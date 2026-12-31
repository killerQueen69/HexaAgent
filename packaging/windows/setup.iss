#ifndef AppVersion
  #error AppVersion is required
#endif
#ifndef StageDir
  #error StageDir is required
#endif
#ifndef OutputDir
  #error OutputDir is required
#endif
#ifndef OutputBase
  #error OutputBase is required
#endif

[Setup]
AppId={{6D667E5B-F2B0-4A67-9A47-0DBD1B7531E8}
AppName=HexaAgent
AppVersion={#AppVersion}
AppPublisher=Hexa Tech
DefaultDirName={localappdata}\HexaAgent
UsePreviousAppDir=yes
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBase}
SetupIconFile={#StageDir}\hexa-agent.ico
UninstallDisplayIcon={app}\hexa-agent.ico
LicenseFile={#StageDir}\LICENSE.txt
WizardStyle=modern
CloseApplications=no
RestartApplications=no
RestartIfNeededByRun=no
AlwaysRestart=no
UsePreviousTasks=yes
#ifdef SignFiles
SignTool=HexaAgent
SignedUninstaller=yes
#endif

[Tasks]
Name: "startwithwindows"; Description: "Start HexaAgent when I sign in"; Flags: unchecked
#ifdef PawnIoSetup
Name: "sensors"; Description: "Install CPU temperature sensor driver and service (PawnIO, requires administrator)"; Flags: unchecked
#endif
#ifdef WidgetMsix
Name: "widgets"; Description: "Register Windows 11 Widgets Board integration (requires signed package or Developer Mode)"; Flags: unchecked
#endif

[Files]
Source: "{#StageDir}\hexa-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\hexa-agent.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\PAWNIO-COPYING.txt"; DestDir: "{app}"; Flags: ignoreversion
#ifdef WidgetMsix
Source: "{#StageDir}\HexaAgentWidgets.msix"; DestDir: "{app}"; Flags: ignoreversion
#endif
#ifdef PawnIoSetup
Source: "{#StageDir}\PawnIO_setup.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall; Tasks: sensors
#endif

[InstallDelete]
Type: files; Name: "{userstartup}\HexaAgent.lnk"; Tasks: not startwithwindows; Check: ShouldRemoveStartupShortcut

[UninstallDelete]
Type: files; Name: "{userstartup}\HexaAgent.lnk"
Type: files; Name: "{userappdata}\Microsoft\Windows\SendTo\Hexa LocalSend.lnk"

[Icons]
Name: "{autoprograms}\HexaAgent"; Filename: "{app}\hexa-agent.exe"; Parameters: """{app}\config.toml"""; WorkingDir: "{app}"; IconFilename: "{app}\hexa-agent.ico"
Name: "{userstartup}\HexaAgent"; Filename: "{app}\hexa-agent.exe"; Parameters: """{app}\config.toml"" --background"; WorkingDir: "{app}"; IconFilename: "{app}\hexa-agent.ico"; Tasks: startwithwindows

[Run]
#ifdef PawnIoSetup
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""$ErrorActionPreference = 'Stop'; $p = Start-Process -FilePath '{code:GetPsTmp}\PawnIO_setup.exe' -ArgumentList '-install','-silent' -Wait -PassThru; if ($p.ExitCode -notin 0,183,3010) {{ exit $p.ExitCode }; $svcDir = '{code:GetPsServiceDir}'; New-Item -ItemType Directory -Force -Path $svcDir | Out-Null; $svcExe = Join-Path $svcDir 'hexa-agent.exe'; Copy-Item -LiteralPath (Join-Path '{code:GetPsApp}' 'hexa-agent.exe') -Destination $svcExe -Force; if (Get-Service HexaAgentSensors -ErrorAction SilentlyContinue) {{ Stop-Service HexaAgentSensors -Force -ErrorAction SilentlyContinue; sc.exe delete HexaAgentSensors | Out-Null; for ($i = 0; $i -lt 40 -and (Get-Service HexaAgentSensors -ErrorAction SilentlyContinue); $i++) {{ Start-Sleep -Milliseconds 250 } }; New-Service -Name HexaAgentSensors -BinaryPathName ([char]34 + $svcExe + [char]34 + ' --sensor-service') -DisplayName 'HexaAgent Hardware Sensors' -StartupType Automatic | Out-Null; Start-Service HexaAgentSensors"""; Verb: "runas"; Flags: shellexec runhidden waituntilterminated skipifsilent; Tasks: sensors
#endif
#ifdef WidgetMsix
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""try {{ Add-AppxPackage -Path (Join-Path '{code:GetPsApp}' 'HexaAgentWidgets.msix') -ExternalLocation '{code:GetPsApp}' -ErrorAction Stop } catch {{ }"""; Flags: runhidden waituntilterminated; Tasks: widgets
#endif
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""$ErrorActionPreference = 'Stop'; $svcDir = '{code:GetPsServiceDir}'; New-Item -ItemType Directory -Force -Path $svcDir | Out-Null; $svcExe = Join-Path $svcDir 'hexa-agent.exe'; Copy-Item -LiteralPath (Join-Path '{code:GetPsApp}' 'hexa-agent.exe') -Destination $svcExe -Force; Invoke-CimMethod -Query 'SELECT * FROM Win32_Service WHERE Name=''HexaAgentSensors''' -MethodName Change -Arguments @{{ PathName = ([char]34 + $svcExe + [char]34 + ' --sensor-service') } | Out-Null; if ('{code:GetPsRestartSensorService}' -eq '1') {{ Start-Service HexaAgentSensors }"""; Verb: "runas"; Flags: shellexec runhidden waituntilterminated; Check: ShouldUpgradeSensorService
Filename: "{app}\hexa-agent.exe"; Parameters: """{app}\config.toml"" --background"; WorkingDir: "{app}"; Flags: nowait; Check: WasAgentRunningBeforeInstall
Filename: "{app}\hexa-agent.exe"; Parameters: """{app}\config.toml"""; WorkingDir: "{app}"; Description: "Launch HexaAgent"; Flags: postinstall nowait skipifsilent; Check: not WasAgentRunningBeforeInstall

[UninstallRun]
Filename: "{app}\hexa-agent.exe"; Parameters: "--uninstall-cleanup ""{app}\config.toml"""; WorkingDir: "{app}"; Flags: runhidden waituntilterminated skipifdoesntexist; RunOnceId: "CleanupHomeAssistant"
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""Get-AppxPackage -Name 'HexaTech.HexaAgent' -ErrorAction SilentlyContinue | Remove-AppxPackage -ErrorAction SilentlyContinue"""; Flags: runhidden waituntilterminated; RunOnceId: "RemoveWidgetPackage"
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""$svcDir = '{code:GetPsServiceDir}'; if ((Get-Service HexaAgentSensors -ErrorAction SilentlyContinue) -or (Test-Path -LiteralPath $svcDir)) {{ $q = [string][char]39; $escaped = $svcDir.Replace($q, $q + $q); $cmd = 'if (Get-Service HexaAgentSensors -ErrorAction SilentlyContinue) {{ Stop-Service HexaAgentSensors -Force -ErrorAction SilentlyContinue; sc.exe delete HexaAgentSensors | Out-Null }; Remove-Item -LiteralPath ' + $q + $escaped + $q + ' -Recurse -Force -ErrorAction SilentlyContinue'; $enc = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($cmd)); Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-EncodedCommand',$enc -Verb RunAs -Wait -WindowStyle Hidden }"""; Flags: runhidden waituntilterminated skipifdoesntexist; RunOnceId: "RemoveSensorService"

[Code]
const
  AGENT_GENERIC_WRITE = $40000000;
  AGENT_OPEN_EXISTING = 3;
  AGENT_FILE_ATTRIBUTE_NORMAL = $80;
  AGENT_SC_MANAGER_CONNECT = $0001;
  AGENT_SERVICE_QUERY_STATUS = $0004;
  AGENT_SERVICE_START_PENDING = 2;
  AGENT_SERVICE_STOP_PENDING = 3;
  AGENT_SERVICE_RUNNING = 4;

type
  TServiceStatus = record
    dwServiceType: Cardinal;
    dwCurrentState: Cardinal;
    dwControlsAccepted: Cardinal;
    dwWin32ExitCode: Cardinal;
    dwServiceSpecificExitCode: Cardinal;
    dwCheckPoint: Cardinal;
    dwWaitHint: Cardinal;
  end;

var
  AgentWasRunning: Boolean;
  SensorServiceExisted: Boolean;
  SensorServiceWasRunning: Boolean;
  StartupTaskSynced: Boolean;

function PsEscape(Value: String): String;
begin
  Result := Value;
  StringChangeEx(Result, '''', '''''', True);
end;

function GetPsApp(Param: String): String;
begin
  Result := PsEscape(ExpandConstant('{app}'));
end;

function GetPsTmp(Param: String): String;
begin
  Result := PsEscape(ExpandConstant('{tmp}'));
end;

function GetPsServiceDir(Param: String): String;
begin
  Result := PsEscape(ExpandConstant('{commonpf}\HexaAgent'));
end;

function GetPsRestartSensorService(Param: String): String;
begin
  if SensorServiceWasRunning then
    Result := '1'
  else
    Result := '0';
end;

procedure InitializeWizard();
begin
  WizardForm.Position := poScreenCenter;
end;

function HasTaskCliOverride(): Boolean;
var
  I: Integer;
  Param: String;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    Param := Uppercase(ParamStr(I));
    if (Pos('/TASKS=', Param) = 1) or (Pos('/MERGETASKS=', Param) = 1) then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpSelectTasks) and (not StartupTaskSynced) then
  begin
    StartupTaskSynced := True;
    if (not HasTaskCliOverride()) and FileExists(ExpandConstant('{userstartup}\HexaAgent.lnk')) then
      WizardSelectTasks('startwithwindows');
  end;
end;

function CreateFileW(FileName: String; DesiredAccess, ShareMode: Cardinal;
  SecurityAttributes: LongInt; CreationDisposition, FlagsAndAttributes: Cardinal;
  TemplateFile: LongInt): LongInt;
  external 'CreateFileW@kernel32.dll stdcall';

function CloseHandle(Handle: LongInt): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';

function OpenSCManagerW(MachineName, DatabaseName: LongInt; DesiredAccess: Cardinal): LongInt;
  external 'OpenSCManagerW@advapi32.dll stdcall';

function OpenServiceW(SCManager: LongInt; ServiceName: String; DesiredAccess: Cardinal): LongInt;
  external 'OpenServiceW@advapi32.dll stdcall';

function QueryServiceStatus(Service: LongInt; var ServiceStatus: TServiceStatus): Boolean;
  external 'QueryServiceStatus@advapi32.dll stdcall';

function CloseServiceHandle(SCObject: LongInt): Boolean;
  external 'CloseServiceHandle@advapi32.dll stdcall';

function SensorServiceInstalled(): Boolean;
var
  Scm, Svc: LongInt;
begin
  Result := False;
  Scm := OpenSCManagerW(0, 0, AGENT_SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenServiceW(Scm, 'HexaAgentSensors', AGENT_SERVICE_QUERY_STATUS);
    if Svc <> 0 then
    begin
      Result := True;
      CloseServiceHandle(Svc);
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

function SensorServiceActive(): Boolean;
var
  Scm, Svc: LongInt;
  Status: TServiceStatus;
begin
  Result := False;
  Scm := OpenSCManagerW(0, 0, AGENT_SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenServiceW(Scm, 'HexaAgentSensors', AGENT_SERVICE_QUERY_STATUS);
    if Svc <> 0 then
    begin
      try
        if QueryServiceStatus(Svc, Status) then
          Result := (Status.dwCurrentState = AGENT_SERVICE_RUNNING) or
            (Status.dwCurrentState = AGENT_SERVICE_START_PENDING) or
            (Status.dwCurrentState = AGENT_SERVICE_STOP_PENDING);
      finally
        CloseServiceHandle(Svc);
      end;
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

function WasAgentRunningBeforeInstall(): Boolean;
begin
  Result := AgentWasRunning;
end;

function ShouldUpgradeSensorService(): Boolean;
begin
#ifdef PawnIoSetup
  Result := SensorServiceExisted and (not WizardIsTaskSelected('sensors')) and ((not WizardSilent) or IsAdmin);
#else
  Result := SensorServiceExisted and ((not WizardSilent) or IsAdmin);
#endif
end;

function ShouldRemoveStartupShortcut(): Boolean;
begin
  Result := (not WizardSilent) or HasTaskCliOverride();
end;

function ExecutableInUse(ExePath: String): Boolean;
var
  Handle: LongInt;
begin
  Result := False;
  if not FileExists(ExePath) then
    Exit;

  { Require write access; a running executable normally denies it to new opens. }
  Handle := CreateFileW(ExePath, AGENT_GENERIC_WRITE, 0, 0, AGENT_OPEN_EXISTING, AGENT_FILE_ATTRIBUTE_NORMAL, 0);
  Result := Handle = -1;
  if not Result then
    CloseHandle(Handle);
end;

function AgentInUse(): Boolean;
begin
  Result := ExecutableInUse(ExpandConstant('{app}\hexa-agent.exe'));
end;

function AgentInUseMessage(): String;
begin
  Result := 'HexaAgent is running or its executable is in use.' + #13#10#13#10 +
    'Confirm the microphone has restored, choose Quit HexaAgent from the app menu, then try again.';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExePath, Params: String;
  ResultCode, Attempt: Integer;
begin
  Result := '';
  AgentWasRunning := False;
  SensorServiceExisted := SensorServiceInstalled();
  SensorServiceWasRunning := False;
  ExePath := ExpandConstant('{app}\hexa-agent.exe');

  if FileExists(ExePath) and AgentInUse() then
  begin
    Params := '--upgrade-stop "' + ExpandConstant('{app}\config.toml') + '"';
    if Exec(ExePath, Params, ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    begin
      if ResultCode = 0 then
        AgentWasRunning := True;
    end;
  end;

  if SensorServiceActive() and ((not WizardSilent) or IsAdmin) then
  begin
    SensorServiceWasRunning := True;
    ShellExec('runas', 'sc.exe', 'stop HexaAgentSensors', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    for Attempt := 1 to 20 do
    begin
      if not SensorServiceActive() then
        Break;
      Sleep(250);
    end;
  end;

  for Attempt := 1 to 15 do
  begin
    if not AgentInUse() then
      Exit;
    Sleep(200);
  end;

  if SensorServiceWasRunning then
    ShellExec('runas', 'sc.exe', 'start HexaAgentSensors', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  Result := AgentInUseMessage();
end;

function InitializeUninstall(): Boolean;
var
  ExePath, Params: String;
  ResultCode, Attempt: Integer;
begin
  ExePath := ExpandConstant('{app}\hexa-agent.exe');
  if FileExists(ExePath) and AgentInUse() then
  begin
    Params := '--upgrade-stop "' + ExpandConstant('{app}\config.toml') + '"';
    Exec(ExePath, Params, ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode);
    for Attempt := 1 to 15 do
    begin
      if not AgentInUse() then
        Break;
      Sleep(200);
    end;
  end;

  Result := not AgentInUse();
  if not Result then
    SuppressibleMsgBox(AgentInUseMessage(), mbError, MB_OK, IDOK);
end;
