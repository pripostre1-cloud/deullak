; 들락 (Deullak) 설치 프로그램 (Inno Setup 6) — build-installer.bat이 dist\Deullak.exe로 만든다.
;
; - Program Files\Deullak에 Deullak.exe (메인 창·원격 화면·호스팅 엔진 전부)
; - 시작 메뉴 "들락", 선택하면 바탕 화면 바로 가기
; - 선택: "이 PC 호스팅" → Deullak.exe --install-service (서비스·방화벽). 이미 호스팅 중이면 업데이트하면서 그대로 유지
;   (설치 없이 잠시 쓰는 임시 서비스는 설치된 호스팅으로 치지 않는다)
; - 0.4까지 따로 있던 DeullakHost.exe는 지운다
; - 이름을 바꾸기 전의 "Remote" 설치가 있으면 먼저 조용히 제거한다 (설정은 남겨서 들락이 가져감)
; - 제거: 서비스·방화벽 규칙 지우기, 설정·로그(호스트 비밀번호·인증서, 저장된 호스트 목록)는 물어보고 지움
; - 언어: Windows 표시 언어가 한국어면 한국어, 아니면 영어 (문구는 [CustomMessages])

#define AppVer GetVersionNumbersString(AddBackslash(SourcePath) + "..\dist\Deullak.exe")
#define LegacyKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\{8E4B6F2A-3C1D-4E7B-9A55-2F0C6D1B7E43}_is1"

[Setup]
AppId={{3B9C1E57-8A2D-4F60-B1C4-7E5D2A9F0C18}
AppName={cm:AppName}
AppVersion={#AppVer}
AppVerName={cm:AppName} {#AppVer}
AppPublisher=Deullak
AppPublisherURL=https://github.com/pripostre1-cloud/deullak
AppSupportURL=https://github.com/pripostre1-cloud/deullak/issues
DefaultDirName={autopf}\Deullak
; 서비스(SYSTEM) 파일은 관리자만 바꿀 수 있는 Program Files에만 둔다 → 설치 폴더는 고르지 않음
DisableDirPage=yes
DefaultGroupName={cm:AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\dist
OutputBaseFilename=Deullak-Setup-{#AppVer}
SetupIconFile=deullak.ico
UninstallDisplayIcon={app}\Deullak.exe
UninstallDisplayName={cm:AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
VersionInfoVersion={#AppVer}
VersionInfoProductName=Deullak
VersionInfoDescription=Deullak Setup
; 언어는 Windows 표시 언어로 고르고, 맞는 것이 없으면 첫 번째(영어)
ShowLanguageDialog=auto

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"

[CustomMessages]
english.AppName=Deullak
korean.AppName=들락
english.TaskHosting=Host this PC — let other devices connect to this PC (a Windows service that starts with the PC, works on the lock screen and UAC prompts, and allows the connection port on private networks in the firewall)
korean.TaskHosting=이 PC 호스팅 — 다른 기기에서 이 PC에 접속할 수 있게 (Windows 서비스로 PC를 켜면 자동 시작, 잠금 화면·UAC 포함, 방화벽에서 개인 네트워크의 접속 포트 허용)
english.StatusHosting=Setting up hosting for this PC…
korean.StatusHosting=이 PC 호스팅을 설정하는 중…
english.UninstDeleteData=Also delete the settings and logs?%n%nThis removes this PC's hosting password and certificate, and the saved host list (including sign-ins).%nIf you plan to reinstall, choose ‘No’.
korean.UninstDeleteData=설정과 로그도 지울까요?%n%n이 PC 호스팅의 비밀번호·인증서와, 저장된 호스트 목록(로그인 포함)이 지워집니다.%n다시 설치할 생각이면 ‘아니요’를 누르세요.
english.UninstSvcFailed=Could not finish removing the hosting service or restoring the remote Ctrl+Alt+Del security policy.%n%nThe settings folder (%ProgramData%\Deullak) was kept so the saved policy record is not lost.%n%nTo try again: restart the PC, install Deullak again, then uninstall it.%nDetails: %TEMP%\Deullak-install.log
korean.UninstSvcFailed=호스팅 서비스 제거 또는 원격 Ctrl+Alt+Del 보안 정책 복원을 끝내지 못했습니다.%n%n원래 정책 기록을 잃지 않도록 설정 폴더(%ProgramData%\Deullak)는 지우지 않았습니다.%n%n다시 시도하려면: PC를 다시 시작하고, 들락을 다시 설치한 뒤 한 번 더 제거하세요.%n자세한 내용: %TEMP%\Deullak-install.log
english.UninstPolicyUnknown=Deullak was removed, but its settings file was damaged, so the original value of a Windows security policy is unknown and it was left as it is.%n%nThis policy lets services send Ctrl+Alt+Del. If you turned on ‘Allow remote Ctrl+Alt+Del’ in Deullak and no other program needs it, an administrator can delete this value:%nHKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System%nSoftwareSASGeneration
korean.UninstPolicyUnknown=들락은 제거했지만, 설정 파일이 깨져 있어 Windows 보안 정책 하나의 원래 값을 알 수 없어 그대로 두었습니다.%n%n서비스가 Ctrl+Alt+Del을 보낼 수 있게 하는 정책입니다. 들락에서 ‘원격 Ctrl+Alt+Del 허용’을 켠 적이 있고 다른 프로그램이 쓰지 않는다면, 관리자가 아래 값을 지우면 됩니다.%nHKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System%nSoftwareSASGeneration

[Tasks]
Name: "hosting"; Description: "{cm:TaskHosting}"; Flags: unchecked; Check: not HostingInstalled
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[InstallDelete]
; 0.4까지의 호스팅 엔진 (이제 Deullak.exe 하나가 다 한다)
Type: files; Name: "{app}\DeullakHost.exe"

[Files]
Source: "..\dist\Deullak.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{cm:AppName}"; Filename: "{app}\Deullak.exe"
Name: "{autodesktop}\{cm:AppName}"; Filename: "{app}\Deullak.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Deullak.exe"; Parameters: "--install-service --no-copy"; StatusMsg: "{cm:StatusHosting}"; Flags: runhidden waituntilterminated; Check: WantHosting
Filename: "{app}\Deullak.exe"; Description: "{cm:LaunchProgram,{cm:AppName}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallDelete]
; 설치 없이 호스팅할 때 임시 서비스가 쓰고 남긴 것
Type: filesandordirs; Name: "{app}\temp"

[Code]
var
  WasHosting: Boolean;
  UninstSvcFailed: Boolean;
  UninstPolicyUnknown: Boolean;

{ 호스트 서비스가 설치되어 있는지 (이름을 바꾸기 전의 RemoteHost 포함, 설치 없이 쓰는 임시 서비스는 빼고) }
function HostingInstalled: Boolean;
var
  ImagePath: String;
begin
  Result := RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\RemoteHost');
  if RegQueryStringValue(HKLM, 'SYSTEM\CurrentControlSet\Services\DeullakHost', 'ImagePath', ImagePath) then
    Result := Result or (Pos('--temporary', ImagePath) = 0);
end;

function InitializeSetup(): Boolean;
begin
  WasHosting := HostingInstalled;
  Result := True;
end;

{ 이미 호스팅 중이었으면 새 파일로 다시 등록·시작, 아니면 선택했을 때만 }
function WantHosting: Boolean;
begin
  Result := WasHosting or WizardIsTaskSelected('hosting');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
  Uninst: String;
begin
  { 이름을 바꾸기 전의 "Remote" 설치: 조용히 제거 (설정·로그를 지울지 묻는 창은 기본값 '아니요'로 → 남김) }
  if RegQueryStringValue(HKLM, '{#LegacyKey}', 'UninstallString', Uninst) then
    Exec(RemoveQuotes(Uninst), '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART', '', SW_HIDE, ewWaitUntilTerminated, Code);
  { 파일을 바꿀 수 있게 도는 서비스를 먼저 멈춘다 (설치 끝에 다시 시작) }
  if RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\DeullakHost') then
    Exec(ExpandConstant('{sys}\net.exe'), 'stop DeullakHost', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    UninstSvcFailed := False;
    UninstPolicyUnknown := False;
    if not Exec(ExpandConstant('{app}\Deullak.exe'), '--uninstall-service', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      UninstSvcFailed := True
    { 2: 다 지웠지만 설정 파일이 깨져 보안 정책의 원래 값을 모름 (install.rs의 EXIT_POLICY_UNKNOWN) }
    else if Code = 2 then
      UninstPolicyUnknown := True
    else if Code <> 0 then
      UninstSvcFailed := True;
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    { 조용한 제거(/SILENT, /VERYSILENT)는 창을 띄우지 않는다: 대답할 사람이 없어 끝나지 않는다. 설정과 로그는 남긴다 }
    if UninstallSilent then
      Exit;
    if UninstPolicyUnknown then
      SuppressibleMsgBox(CustomMessage('UninstPolicyUnknown'), mbInformation, MB_OK, IDOK);
    if UninstSvcFailed then
      SuppressibleMsgBox(CustomMessage('UninstSvcFailed'), mbError, MB_OK, IDOK)
    else if SuppressibleMsgBox(CustomMessage('UninstDeleteData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
    begin
      DelTree(ExpandConstant('{commonappdata}\Deullak'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\Deullak'), True, True, True);
      { 이름을 바꾸기 전에 남은 것 }
      DelTree(ExpandConstant('{commonappdata}\Remote'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\Remote'), True, True, True);
    end;
  end;
end;
