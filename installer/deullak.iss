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

[UninstallRun]
Filename: "{app}\Deullak.exe"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveHosting"

[UninstallDelete]
; 설치 없이 호스팅할 때 임시 서비스가 쓰고 남긴 것
Type: filesandordirs; Name: "{app}\temp"

[Code]
var
  WasHosting: Boolean;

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
begin
  if CurUninstallStep = usPostUninstall then
  begin
    if MsgBox(CustomMessage('UninstDeleteData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
    begin
      DelTree(ExpandConstant('{commonappdata}\Deullak'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\Deullak'), True, True, True);
      { 이름을 바꾸기 전에 남은 것 }
      DelTree(ExpandConstant('{commonappdata}\Remote'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\Remote'), True, True, True);
    end;
  end;
end;
