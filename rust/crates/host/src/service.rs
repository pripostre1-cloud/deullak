//! Windows 서비스 DeullakHost (Deullak.exe --service) — host/system.py(시스템 모드 감시) 이식.
//!
//! 부팅 때 SYSTEM 권한으로 '세션 0'에서 시작된다. 세션 0에서는 화면을 캡처하거나 조작할 수 없으므로,
//! 지금 화면에 연결된 세션(콘솔 세션 — 로그인 전이면 로그인 화면)에 호스트(--agent)를 SYSTEM 권한으로 띄운다.
//! SYSTEM 권한 호스트는 잠금 화면과 UAC 확인 창(Winlogon 데스크톱)까지 캡처하고 조작할 수 있다.
//!
//! - 호스트가 죽으면 다시 띄운다 (연속으로 죽으면 간격을 늘려 가며, 1분 넘게 잘 돌면 초기화)
//! - 화면 세션이 바뀌면(사용자 전환) 그 세션으로 옮겨 띄운다
//! - 서비스가 끝나면 작업 개체(Job) 덕분에 호스트와 그 자식들도 같이 끝난다
//! - 메인 창과는 제어 파이프로 이야기한다 (pipe.rs)
//!
//! 임시 서비스 (Deullak.exe --service --temporary): 설치 없이 '잠금 화면·UAC 포함'으로 호스팅할 때.
//! 메인 창이 시작 인자로 자기 pid(--owner)를 넘기고, 그 창이 끝나거나 '호스팅 끝내기'를 누르면
//! 호스트를 끝낸 뒤 방화벽 규칙과 서비스 등록, 복사해 둔 exe를 지우고 끝난다 (install::remove_temporary).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::*;
use windows::core::{PCWSTR, PWSTR};
use windows_service::service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};

use crate::user::Token;

pub const NAME: &str = "DeullakHost";
const NO_SESSION: u32 = 0xFFFF_FFFF;

/// 감시 루프에 보내는 것
pub enum Ev {
    Stop,
    Restart,
    Enabled(bool),
}

/// 메인 창에 보여 줄 감시 상태
#[derive(Default, Clone)]
pub struct State {
    pub enabled: bool,
    pub running: bool,
    pub pid: u32,
    pub session: u32,
    /// 지금 호스트가 시작한 시각 (유닉스 초)
    pub since: u64,
    pub last_exit: Option<u32>,
    /// 호스트가 안 도는 이유 (비밀번호 없음 등)
    pub note: String,
}

pub struct Service {
    pub dir: PathBuf,
    pub tx: Sender<Ev>,
    pub state: Mutex<State>,
    /// 임시 서비스인지 (메인 창이 끝나면 스스로 지운다)
    pub temporary: bool,
    /// 임시 서비스를 시작한 메인 창의 pid (그 창은 관리자가 아니어도 제어 파이프로 조작할 수 있다)
    pub owner: Option<u32>,
    /// "이 PC를 중계 서버로" (설치된 호스팅에서만)
    pub relay: Option<crate::relaysrv::Handle>,
    /// 공용 네트워크를 개인으로 바꾸는 길
    pub nets: std::sync::Arc<dyn crate::nets::Nets>,
}

windows_service::define_windows_service!(ffi_service_main, service_main);

/// 서비스 관리자가 띄웠을 때 (--service). 직접 실행하면 바로 끝난다.
pub fn run() -> i32 {
    match windows_service::service_dispatcher::start(NAME, ffi_service_main) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

fn service_main(args: Vec<OsString>) {
    let temporary = std::env::args().any(|a| a == "--temporary");
    let dir = if temporary { crate::config::portable_data_dir() } else { crate::config::service_data_dir() };
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join("service.log");
    crate::util::rotate_log(&log, 1_000_000);
    crate::util::init_log(Some(log), false);
    // 임시 서비스: 시작 인자 --owner <메인 창 pid>
    let owner = args
        .iter()
        .position(|a| a == "--owner")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.to_str()?.parse::<u32>().ok());

    let (tx, rx) = channel::<Ev>();
    let stop_tx = tx.clone();
    let handler = move |c| match c {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(Ev::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = match service_control_handler::register(NAME, handler) {
        Ok(s) => s,
        Err(e) => {
            crate::util::log_line("ERROR", &format!("서비스 등록 실패: {e}"));
            return;
        }
    };
    let set = |state: ServiceState, accept: ServiceControlAccept| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        });
    };
    set(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN);
    info!(
        "서비스 시작 (버전 {}, 데이터 {}{})",
        env!("CARGO_PKG_VERSION"),
        dir.display(),
        if temporary { format!(", 임시 — 메인 창 pid {owner:?}") } else { String::new() }
    );

    // 임시 서비스는 메인 창이 살아 있는 동안만
    let owner_handle = if temporary { owner.and_then(open_owner) } else { None };
    if temporary && owner_handle.is_none() {
        warn!("임시 서비스인데 메인 창이 없습니다 → 정리하고 끝냅니다");
    } else {
        // 이 PC를 중계 서버로 (설치된 호스팅만 — 임시 호스팅은 창이 닫히면 끝나므로 중계 서버로 맞지 않음)
        let relay = (!temporary).then(|| {
            let h = crate::relaysrv::start();
            let rs = crate::config::relay_server(&dir);
            if rs.enabled {
                h.apply(relay::proto::decode_key(&rs.key).map(|k| (rs.port, k)));
            }
            h
        });
        let svc = std::sync::Arc::new(Service { dir: dir.clone(), tx, state: Mutex::new(State::default()), temporary, owner, relay, nets: crate::nets::nets(0) });
        crate::pipe::serve(svc.clone());
        supervise(&svc, rx, owner_handle);
    }
    if let Some(h) = owner_handle {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
    if temporary {
        set(ServiceState::StopPending, ServiceControlAccept::empty());
        crate::install::remove_temporary(&dir);
    }
    info!("서비스 끝");
    set(ServiceState::Stopped, ServiceControlAccept::empty());
}

/// 메인 창 프로세스 (끝나기를 기다릴 수 있게)
fn open_owner(pid: u32) -> Option<HANDLE> {
    unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok() }
}

/// 개발용 (Deullak.exe --service-console --data-dir <폴더>): 서비스 없이 지금 세션에서 감시 + 제어 파이프를 돌린다.
/// 호스트는 일반 권한으로 뜬다 (잠금 화면·UAC는 안 됨). 끝내려면 프로세스를 끝낸다.
pub fn console(args: &[String]) -> i32 {
    let get = |k: &str| args.iter().position(|x| x == k).and_then(|i| args.get(i + 1)).cloned();
    let dir = get("--data-dir").map(PathBuf::from).unwrap_or_else(crate::config::service_data_dir);
    let _ = std::fs::create_dir_all(&dir);
    crate::util::init_log(Some(dir.join("service.log")), true);
    info!("서비스(콘솔 시험) 시작 (데이터 {})", dir.display());
    let (tx, rx) = channel::<Ev>();
    let svc = std::sync::Arc::new(Service { dir, tx, state: Mutex::new(State::default()), temporary: false, owner: None, relay: None, nets: crate::nets::nets(0) });
    crate::pipe::serve(svc.clone());
    supervise(&svc, rx, None);
    0
}

fn supervise(svc: &Service, rx: Receiver<Ev>, owner: Option<HANDLE>) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("Deullak.exe"));
    let mut agent: Option<Agent> = None;
    let mut backoff = 1.0f64;
    let mut not_before = Instant::now();
    // 임시 서비스는 늘 켬 (끄는 것 = 끝내는 것)
    let mut enabled = svc.temporary || crate::config::enabled(&svc.dir);
    let mut last_note = String::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ev::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Ev::Restart) => {
                if agent.take().is_some() {
                    info!("호스트를 다시 시작");
                }
                backoff = 1.0;
                not_before = Instant::now();
            }
            Ok(Ev::Enabled(on)) => {
                if on != enabled {
                    info!("호스팅 {}", if on { "켬" } else { "끔" });
                }
                enabled = on;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(h) = owner {
            if unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0 {
                info!("메인 창이 끝났습니다 → 임시 호스팅을 끝냅니다");
                break;
            }
        }
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let mut note = String::new();
        if let Some(a) = &agent {
            if !a.alive() {
                let code = a.exit_code();
                warn!("호스트가 끝남 (코드 {code}) → {backoff:.0}초 뒤 다시 시작");
                svc.state.lock().unwrap().last_exit = Some(code);
                agent = None;
                not_before = Instant::now() + Duration::from_secs_f64(backoff);
                backoff = (backoff * 2.0).min(60.0);
            } else if !enabled {
                agent = None;
            } else if session != a.session {
                info!("화면 세션이 바뀜 ({} → {session}) → 호스트를 옮겨서 다시 시작", a.session);
                agent = None;
            } else if a.started.elapsed() > Duration::from_secs(60) {
                backoff = 1.0;
            }
        }
        if agent.is_none() {
            if !enabled {
                note = "호스팅이 꺼져 있습니다".into();
            } else if session == NO_SESSION {
                note = "화면 세션이 없습니다".into();
            } else if Instant::now() < not_before {
                note = "호스트를 다시 시작하려고 기다리는 중".into();
            } else if crate::config::load(&svc.dir).password_hash.is_none() {
                note = "접속 비밀번호가 없습니다".into();
            } else {
                match Agent::start(&exe, &svc.dir, session) {
                    Ok(a) => {
                        info!("호스트 시작: 세션 {session}, pid {}", a.pid);
                        agent = Some(a);
                    }
                    Err(e) => {
                        warn!("호스트를 시작하지 못함: {e}");
                        note = e;
                        not_before = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
        }
        if note != last_note && !note.is_empty() {
            info!("{note}");
        }
        last_note = note.clone();
        let mut st = svc.state.lock().unwrap();
        st.enabled = enabled;
        st.running = agent.is_some();
        st.pid = agent.as_ref().map(|a| a.pid).unwrap_or(0);
        st.session = agent.as_ref().map(|a| a.session).unwrap_or(session);
        st.since = agent.as_ref().map(|a| a.since).unwrap_or(0);
        st.note = note;
    }
    drop(agent);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// 세션 하나에 띄운 호스트 프로세스 (작업 개체로 묶어서, 손자 프로세스까지 한 번에 끝낼 수 있게). 버리면 끝난다.
struct Agent {
    job: HANDLE,
    process: HANDLE,
    pid: u32,
    session: u32,
    started: Instant,
    since: u64,
}

impl Agent {
    fn start(exe: &Path, dir: &Path, session: u32) -> Result<Agent, String> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).map_err(|e| format!("작업 개체: {e}"))?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Err(e) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) {
                let _ = CloseHandle(job);
                return Err(format!("작업 개체 설정: {e}"));
            }
            let mut cmd = wide(&format!("\"{}\" --agent --data-dir \"{}\"", exe.display(), dir.display()));
            let mut desk = wide("winsta0\\default");
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desk.as_mut_ptr()),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let flags = CREATE_SUSPENDED | CREATE_NO_WINDOW;
            let r = if crate::user::is_system() {
                // 내 SYSTEM 토큰을 복제해서 세션 번호만 바꾼 뒤, 그 세션에 프로세스를 만든다
                (|| -> windows::core::Result<()> {
                    let mut t = HANDLE::default();
                    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut t)?;
                    let t = Token(t);
                    let mut d = HANDLE::default();
                    DuplicateTokenEx(t.0, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut d)?;
                    let d = Token(d);
                    SetTokenInformation(d.0, TokenSessionId, &session as *const u32 as *const std::ffi::c_void, 4)?;
                    CreateProcessAsUserW(
                        Some(d.0),
                        PCWSTR::null(),
                        Some(PWSTR(cmd.as_mut_ptr())),
                        None,
                        None,
                        false,
                        flags,
                        None,
                        PCWSTR::null(),
                        &si,
                        &mut pi,
                    )
                })()
            } else {
                // 시험용: 지금 세션에 일반 권한으로
                CreateProcessW(PCWSTR::null(), Some(PWSTR(cmd.as_mut_ptr())), None, None, false, flags, None, PCWSTR::null(), &si, &mut pi)
            };
            if let Err(e) = r {
                let _ = CloseHandle(job);
                return Err(format!("호스트 실행: {e}"));
            }
            let _ = AssignProcessToJobObject(job, pi.hProcess); // 실패해도(이미 다른 작업에 속함) 계속
            ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
            Ok(Agent {
                job,
                process: pi.hProcess,
                pid: pi.dwProcessId,
                session,
                started: Instant::now(),
                since: crate::server::unix_now(),
            })
        }
    }

    fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
    }

    fn exit_code(&self) -> u32 {
        let mut c = 0u32;
        unsafe {
            let _ = GetExitCodeProcess(self.process, &mut c);
        }
        c
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateJobObject(self.job, 0);
            let _ = WaitForSingleObject(self.process, 5000);
            let _ = CloseHandle(self.process);
            let _ = CloseHandle(self.job);
        }
    }
}
