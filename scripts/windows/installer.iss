; Per-user, ordinary Win32 layout: the clients find the adjacent isocastd.exe.
; No service, PATH change, elevation, forced process exit or user-data cleanup.
#ifndef AppVersion
  #error AppVersion is required
#endif
#ifndef PayloadDir
  #error PayloadDir is required
#endif
#ifndef OutputDir
  #error OutputDir is required
#endif

[Setup]
AppId=Isocast
AppName=Isocast
AppVersion={#AppVersion}
AppPublisher=Isocast
AppPublisherURL=https://github.com/anomalyco/isocast
DefaultDirName={localappdata}\Programs\Isocast
DefaultGroupName=Isocast
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19045
DisableProgramGroupPage=yes
DisableDirPage=yes
UsePreviousAppDir=yes
UninstallDisplayIcon={app}\isocast-ui.exe
#ifdef IconFile
; The installer's own icon: the app's (crates/isocast-rune/windows/isocast.ico).
SetupIconFile={#IconFile}
#endif
OutputDir={#OutputDir}
OutputBaseFilename=Isocast-{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=no
RestartApplications=no
RestartIfNeededByRun=no
SetupLogging=yes
TimeStampsInUTC=yes
#ifdef SignArtifacts
SignTool=Isocast
SignedUninstaller=yes
#endif

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion notimestamp
#ifdef BundledFonts
Source: "{#PayloadDir}\fonts\*"; DestDir: "{app}\fonts"; Flags: ignoreversion notimestamp
#endif

[Icons]
Name: "{userprograms}\Isocast"; Filename: "{app}\isocast-ui.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\isocast-ui.exe"; Description: "Open Isocast"; Flags: nowait postinstall skipifsilent

[Code]
#if !FileExists(PayloadDir + "\isocast-capture.exe")
{ Capture moved into the engine. Only retire the old helper in a registered
  upgrade, and only after success: a failed upgrade still needs the old EXE. }
var
  RemoveCaptureHelper: Boolean;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Previous, Helper: String;
begin
  if CurStep = ssInstall then
    RemoveCaptureHelper :=
      RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Isocast_is1',
                          'InstallLocation', Previous) and
      (CompareText(AddBackslash(Previous), AddBackslash(ExpandConstant('{app}'))) = 0)
  else if (CurStep = ssDone) and RemoveCaptureHelper then begin
    Helper := ExpandConstant('{app}\isocast-capture.exe');
    if FileExists(Helper) and not DeleteFile(Helper) then
      Log('Could not remove obsolete capture helper: ' + Helper);
  end;
end;
#endif

function CreateFile(FileName: String; DesiredAccess, ShareMode: LongWord;
  SecurityAttributes: NativeUInt; CreationDisposition, FlagsAndAttributes: LongWord;
  TemplateFile: THandle): THandle;
  external 'CreateFileW@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): LongBool;
  external 'CloseHandle@kernel32.dll stdcall';

function FileInUse(const Path: String): Boolean;
var
  Handle: THandle;
begin
  Result := False;
  if not FileExists(Path) then Exit;
  { An exclusive write handle is refused for a running executable image.
    Close it immediately: no content is changed. }
  Handle := CreateFile(Path, $C0000000, 0, 0, 3, $80, 0);
  Result := Handle = THandle(-1);
  if Result then
    Log(Format('Cannot open %s exclusively (Win32 error %d)', [Path, DLLGetLastError]))
  else
    CloseHandle(Handle);
end;

function FilesInUse(): Boolean;
var
  Found: TFindRec;
  Ext: String;
begin
  Result := False;
  if FindFirst(ExpandConstant('{app}\*'), Found) then begin
    try
      repeat
        if (Found.Attributes and FILE_ATTRIBUTE_DIRECTORY) = 0 then begin
          Ext := ExtractFileExt(Found.Name);
          { Check every packaged executable (including capture, browser and
            updater helpers) except Inno's own unins*.exe, plus every DLL. }
          if ((CompareText(Ext, '.exe') = 0) and
              (CompareText(Copy(Found.Name, 1, 5), 'unins') <> 0)) or
             (CompareText(Ext, '.dll') = 0) then begin
            if FileInUse(ExpandConstant('{app}\') + Found.Name) then begin
              Result := True;
              Exit;
            end;
          end;
        end;
      until not FindNext(Found);
    finally
      FindClose(Found);
    end;
  end;
end;

function StopIdleDaemon(const Client: String): Boolean;
var
  Code: Integer;
begin
  { The CLI uses the same atomic shutdown_if_idle API as the Mac updater.
    It refuses busy work, never starts a daemon, and bounds its IPC waits. }
  Result := Exec(Client, 'engine shutdown --json', ExtractFileDir(Client),
    SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  Log(Format('Idle shutdown: %s, code %d', [Client, Code]));
end;

function WaitForClientsToClose(): Boolean;
var
  Attempt: Integer;
begin
  { A just-finished CLI can still fail the exclusive-open probe with
    ERROR_SHARING_VIOLATION. Give clients time to release their images;
    a client that stays open must still block install or uninstall. }
  Result := False;
  for Attempt := 0 to 20 do begin
    if Attempt > 0 then Sleep(100);
    Result := not FileInUse(ExpandConstant('{app}\isocast-ui.exe')) and
              not FileInUse(ExpandConstant('{app}\isocast.exe')) and
              not FileInUse(ExpandConstant('{app}\isocast-mcp.exe')) and
              not FileInUse(ExpandConstant('{app}\isocast-run.exe')) and
              not FileInUse(ExpandConstant('{app}\isocast-projector.exe'));
    if Result then Exit;
  end;
end;

function WaitForFilesToClose(): Boolean;
var
  Attempt: Integer;
begin
  { The CLI waits for the IPC endpoint, not for Windows to unmap the
    process image and its DLLs. Never retry a refused shutdown. }
  Result := False;
  for Attempt := 0 to 50 do begin
    if Attempt > 0 then Sleep(100);
    Result := not FilesInUse();
    if Result then Exit;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  { Fresh installs and folders with no mapped image skip unpacking the solid
    archive to run an idle shutdown. }
  if not FilesInUse() then Exit;
  if not WaitForClientsToClose() then begin
    Result := 'Close Isocast and any running Isocast CLI commands before installing. Setup never closes them for you.';
    Exit;
  end;
  if not FilesInUse() then Exit;
  { Use the incoming CLI: older installations may not have this command.
    Extract its app-local runtime too, without changing installed files. }
  ExtractTemporaryFiles('{app}\isocast.exe');
  ExtractTemporaryFiles('{app}\*.dll');
  if not StopIdleDaemon(ExpandConstant('{tmp}\') + '{app}\isocast.exe') then begin
    Result := 'The recording engine is busy or could not be reached. Stop all Isocast work, then retry. No application files have been changed.';
    Exit;
  end;
  if not WaitForFilesToClose() then
    Result := 'An Isocast executable or DLL is still in use. Close its clients, then retry. Setup never terminates a process.';
end;

function InitializeUninstall(): Boolean;
begin
  { Removing an unused/broken installation must not depend on its CLI still
    being runnable. If no packaged image is in use, no process is affected. }
  Result := not FilesInUse();
  if Result then Exit;
  if WaitForClientsToClose() then
    if StopIdleDaemon(ExpandConstant('{app}\isocast.exe')) then
      Result := WaitForFilesToClose();
  if not Result then
    SuppressibleMsgBox('Close Isocast and stop all recording, streaming, replay, camera and export work before uninstalling. The engine must accept an idle shutdown. Recordings and settings are kept.', mbError, MB_OK, IDOK);
end;

{ Registration is opt-in in Isocast. On confirmed uninstall, remove only
  this copy's per-user DirectShow class and category entry in each view.
  Never execute an installed DLL or recurse into the device category. }
procedure RemoveCamera(View: Integer; const DllName: String);
var
  Id, ClassKey, InstanceKey, Server, Owner, Target, DllPath: String;
begin
  Id := '{56E72DF7-95EF-42FD-95B6-4491B625826B}';
  ClassKey := 'Software\Classes\CLSID\' + Id;
  InstanceKey := 'Software\Classes\CLSID\{860BB310-5D01-11D0-BD3B-00A0C911CE86}\Instance\' + Id;
  DllPath := ExpandConstant('{app}\') + DllName;
  if RegValueExists(View, InstanceKey, 'IsocastServer') and
     (not RegQueryStringValue(View, InstanceKey, 'IsocastServer', Owner) or
      (CompareText(Owner, DllPath) <> 0)) then Exit;
  if RegValueExists(View, ClassKey + '\InprocServer32', '') and
     (not RegQueryStringValue(View, ClassKey + '\InprocServer32', '', Server) or
      (CompareText(Server, DllPath) <> 0)) then Exit;
  if (Owner = '') and (Server = '') then Exit;
  if RegValueExists(View, InstanceKey, 'CLSID') and
     (not RegQueryStringValue(View, InstanceKey, 'CLSID', Target) or
      (CompareText(Target, Id) <> 0)) then Exit;
  RegDeleteValue(View, InstanceKey, 'CLSID');
  RegDeleteValue(View, InstanceKey, 'FriendlyName');
  RegDeleteValue(View, InstanceKey, 'IsocastServer');
  RegDeleteKeyIfEmpty(View, InstanceKey);
  RegDeleteValue(View, ClassKey + '\InprocServer32', '');
  RegDeleteValue(View, ClassKey + '\InprocServer32', 'ThreadingModel');
  RegDeleteKeyIfEmpty(View, ClassKey + '\InprocServer32');
  RegDeleteValue(View, ClassKey, '');
  RegDeleteKeyIfEmpty(View, ClassKey);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then begin
    RemoveCamera(HKCU64, 'isocast-camera-x64.dll');
    RemoveCamera(HKCU32, 'isocast-camera-x86.dll');
  end;
end;

function InitializeSetup(): Boolean;
var
  Previous: String;
  OldVersion, NewVersion: Int64;
  Index: Integer;
begin
  Result := True;
  { Do not let command-line overrides enable Restart Manager termination. }
  for Index := 1 to ParamCount do begin
    if (CompareText(ParamStr(Index), '/CLOSEAPPLICATIONS') = 0) or
       (CompareText(ParamStr(Index), '/FORCECLOSEAPPLICATIONS') = 0) then begin
      SuppressibleMsgBox('Isocast Setup does not close applications. Stop your work and close Isocast yourself before installing.', mbError, MB_OK, IDOK);
      Result := False;
      Exit;
    end;
  end;
  if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Isocast_is1', 'DisplayVersion', Previous) and
     StrToVersion(Previous, OldVersion) and StrToVersion('{#AppVersion}', NewVersion) and
     (OldVersion > NewVersion) then begin
    Result := ExpandConstant('{param:ALLOWDOWNGRADE|0}') = '1';
    if not Result then
      SuppressibleMsgBox('A newer Isocast is installed. To roll back deliberately, close Isocast and run the previous trusted installer with /ALLOWDOWNGRADE=1. Your recordings and settings are kept.', mbError, MB_OK, IDOK);
  end;
end;
