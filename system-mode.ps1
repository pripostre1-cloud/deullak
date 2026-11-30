# 시스템 모드(부팅 시 자동 시작 + 잠금 화면/UAC 창 조작) 설치·제거·상태 확인
#   설치:  system-mode-install.bat 더블클릭 (관리자 권한 확인 창이 뜹니다)
#   제거:  system-mode-uninstall.bat 더블클릭
#   재시작: system-mode-restart.bat 더블클릭 (코드를 바꾼 뒤 적용할 때)
#   상태:  powershell -ExecutionPolicy Bypass -File system-mode.ps1 status
param([ValidateSet('install', 'uninstall', 'restart', 'status')][string]$Action = 'status')

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$TaskName = 'RemoteDesktopHost'
$RulePrefix = 'Remote Desktop Host'

function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    return (New-Object Security.Principal.WindowsPrincipal $id).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Finish([int]$code = 0) {
    Write-Host ''
    Read-Host '엔터를 누르면 창이 닫힙니다'
    exit $code
}

if ($Action -ne 'status' -and -not (Test-Admin)) {
    # 관리자 권한으로 다시 실행
    Start-Process powershell -Verb RunAs -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"", $Action)
    exit
}

# 실행 파일: exe로 묶인 버전이 있으면 그것, 아니면 가상환경의 창 없는 파이썬
$Exe = Join-Path $Root 'RemoteHost.exe'
if (Test-Path $Exe) {
    $Arguments = '--supervisor'
} else {
    $Exe = Join-Path $Root '.venv\Scripts\pythonw.exe'
    $Arguments = '-m host --supervisor'
}
$ConfigPath = Join-Path $Root 'data\config.json'
$Port = 8443
if (Test-Path $ConfigPath) {
    $cfg = Get-Content $ConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($cfg.port) { $Port = [int]$cfg.port }
}

function Stop-HostProcesses {
    Get-CimInstance Win32_Process | Where-Object {
        $_.CommandLine -and ($_.CommandLine -match '--supervisor|--agent') -and ($_.CommandLine -match 'host|RemoteHost')
    } | ForEach-Object {
        try { Stop-Process -Id $_.ProcessId -Force -ErrorAction Stop } catch { }
    }
}

switch ($Action) {
    'install' {
        Write-Host '== 시스템 모드 설치 ==' -ForegroundColor Cyan
        if (-not (Test-Path $Exe)) {
            Write-Host "실행 파일이 없습니다: $Exe  (먼저 start.bat을 한 번 실행해 설치하세요)" -ForegroundColor Red
            Finish 1
        }
        if (-not (Test-Path $ConfigPath) -or -not $cfg.password_hash) {
            Write-Host '접속 비밀번호가 아직 없습니다. start.bat을 한 번 실행하거나 set-password.bat으로 먼저 정하세요.' -ForegroundColor Red
            Finish 1
        }
        $busy = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
        if ($busy) {
            Write-Host "포트 $Port 를 이미 쓰는 프로그램이 있습니다. start.bat으로 띄운 호스트 창이 있으면 Ctrl+C로 끄고 다시 실행하세요." -ForegroundColor Red
            Finish 1
        }

        $act = New-ScheduledTaskAction -Execute $Exe -Argument $Arguments -WorkingDirectory $Root
        $trigger = New-ScheduledTaskTrigger -AtStartup
        $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
        $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 `
            -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
            -MultipleInstances IgnoreNew
        Register-ScheduledTask -TaskName $TaskName -Action $act -Trigger $trigger -Principal $principal `
            -Settings $settings -Description '개인용 원격 데스크톱 호스트 (시스템 모드)' -Force | Out-Null
        Write-Host "작업 스케줄러에 등록: $TaskName (부팅할 때 SYSTEM 권한으로 실행)"

        # 창 없이 SYSTEM으로 돌면 방화벽 허용 창이 뜨지 않으므로 포트 규칙을 직접 만든다 (개인 네트워크만)
        Get-NetFirewallRule -DisplayName "$RulePrefix*" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
        New-NetFirewallRule -DisplayName "$RulePrefix (TCP $Port)" -Direction Inbound -Protocol TCP -LocalPort $Port `
            -Action Allow -Profile Private | Out-Null
        New-NetFirewallRule -DisplayName "$RulePrefix (UDP $Port)" -Direction Inbound -Protocol UDP -LocalPort $Port `
            -Action Allow -Profile Private | Out-Null
        Write-Host "방화벽 허용: TCP/UDP $Port (개인 네트워크)"

        Start-ScheduledTask -TaskName $TaskName
        Start-Sleep -Seconds 8
        $listen = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
        if ($listen) {
            Write-Host "완료: 호스트가 포트 $Port 에서 실행 중입니다. 이제 PC를 켜기만 하면 자동으로 시작됩니다." -ForegroundColor Green
        } else {
            Write-Host '작업은 등록했지만 아직 호스트가 뜨지 않았습니다. 잠시 뒤 status로 확인하거나 data\system.log, data\agent.log를 보세요.' -ForegroundColor Yellow
        }
        Finish 0
    }
    'uninstall' {
        Write-Host '== 시스템 모드 제거 ==' -ForegroundColor Cyan
        if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
            Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
            Write-Host "작업 스케줄러에서 제거: $TaskName"
        } else {
            Write-Host '등록된 작업이 없습니다.'
        }
        Stop-HostProcesses
        Get-NetFirewallRule -DisplayName "$RulePrefix*" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
        Write-Host '방화벽 규칙 제거. 이제 start.bat으로 평소처럼 쓸 수 있습니다.' -ForegroundColor Green
        Finish 0
    }
    'restart' {
        Write-Host '== 시스템 모드 재시작 ==' -ForegroundColor Cyan
        if (-not (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue)) {
            Write-Host '시스템 모드가 설치돼 있지 않습니다. system-mode-install.bat으로 먼저 설치하세요.' -ForegroundColor Red
            Finish 1
        }
        Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        Stop-HostProcesses
        Start-Sleep -Seconds 2
        Start-ScheduledTask -TaskName $TaskName
        Start-Sleep -Seconds 8
        $listen = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
        if ($listen) {
            Write-Host "완료: 호스트가 포트 $Port 에서 다시 실행 중입니다." -ForegroundColor Green
        } else {
            Write-Host '아직 호스트가 뜨지 않았습니다. 잠시 뒤 data\agent.log를 확인하세요.' -ForegroundColor Yellow
        }
        Finish 0
    }
    'status' {
        $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        if ($task) { Write-Host "작업: $($task.State)" } else { Write-Host '작업: 등록 안 됨' }
        $listen = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
        Write-Host "포트 $Port 리슨: $([bool]$listen)"
        foreach ($log in 'system.log', 'agent.log') {
            $p = Join-Path $Root "data\$log"
            if (Test-Path $p) {
                Write-Host "--- $log (마지막 5줄)"
                Get-Content $p -Tail 5 -Encoding UTF8
            }
        }
    }
}
