//! 제어 파이프 \\.\pipe\DeullakControl — 메인 창(사용자 권한)이 서비스(SYSTEM)에게 상태를 묻고 설정을 바꾼다.
//!
//! 한 줄에 JSON 하나 (요청 {"cmd": ...} → 답 {"ok": ...}).
//! - 보기(status)는 이 PC에 로그인한 사용자 누구나
//! - 바꾸기(비밀번호·포트·켜기/끄기·다시 시작)와 로그 보기는 관리자 계정만. UAC로 걸러진 관리자 토큰도 인정해서
//!   메인 창에서 UAC 확인 없이 된다 (표준 사용자가 SYSTEM 호스트의 비밀번호를 바꿔 권한을 얻지 못하게).
//! - 임시 서비스는 그것을 시작한 메인 창(관리자 확인을 받은 그 창, --owner pid)도 조작할 수 있다 — 표준 사용자 계정에서
//!   관리자 비밀번호로 확인받은 경우에도 그 창에서 비밀번호를 정하고 끝낼 수 있게.
//! - 다른 프로그램이 같은 이름의 파이프를 먼저 만들어 가로채지 못하게: 서버는 첫 인스턴스만 만들 수 있게 하고
//!   (FILE_FLAG_FIRST_PIPE_INSTANCE), 클라이언트는 상대가 세션 0(서비스)인지 확인한다.

use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::core::{HSTRING, w};

use crate::service::{Ev, Service};
use crate::user::Token;
use viewer::lang::Lang;

pub const PIPE: &str = r"\\.\pipe\DeullakControl";

/// 서비스 안에서: 파이프 서버 스레드를 띄운다
pub fn serve(svc: Arc<Service>) {
    let _ = std::thread::Builder::new().name("pipe".into()).spawn(move || unsafe {
        if !svc.temporary {
            match crate::sas::reconcile_on_startup(&svc.dir) {
                Ok(crate::sas::ReconcileOutcome::Clean) => {}
                Ok(crate::sas::ReconcileOutcome::ClearedStaleBackup { expected, actual }) => {
                    warn!("원격 Ctrl+Alt+Del 옛 기록을 정리함 (예상 {expected}, 현재 {actual:?})");
                }
                Ok(crate::sas::ReconcileOutcome::RolledBackIncompleteEnable(reason)) => {
                    warn!("중단된 원격 Ctrl+Alt+Del 켜기를 되돌림 ({reason:?})");
                }
                Err(e) => warn!("시작 시 원격 Ctrl+Alt+Del 기록 점검 실패: {e}"),
            }
        }
        // SYSTEM·관리자: 모두, 대화형 사용자(이 PC에 로그인한 사람): 읽기·쓰기
        let mut sd = PSECURITY_DESCRIPTOR::default();
        if let Err(e) = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)"),
            SDDL_REVISION_1,
            &mut sd,
            None,
        ) {
            warn!("제어 파이프 권한: {e}");
            return;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let name = HSTRING::from(PIPE);
        let mut first = true;
        loop {
            let open = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { FILE_FLAGS_AND_ATTRIBUTES(0) };
            let h = CreateNamedPipeW(
                &name,
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                Some(&sa),
            );
            if h.is_invalid() {
                warn!("제어 파이프를 만들지 못함: {}", windows::core::Error::from_thread());
                std::thread::sleep(std::time::Duration::from_secs(5));
                continue;
            }
            first = false;
            let connected = match ConnectNamedPipe(h, None) {
                Ok(()) => true,
                Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
            };
            if !connected {
                let _ = CloseHandle(h);
                continue;
            }
            let svc = svc.clone();
            let raw = h.0 as isize;
            std::thread::spawn(move || client(HANDLE(raw as *mut _), &svc));
        }
    });
}

/// 파이프 상대(클라이언트) 신원: (관리자 계정 여부, SYSTEM 여부)
unsafe fn client_identity(h: HANDLE) -> (bool, bool) {
    unsafe {
        if ImpersonateNamedPipeClient(h).is_err() {
            return (false, false);
        }
        let mut t = HANDLE::default();
        let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut t).is_ok();
        let _ = RevertToSelf();
        if !ok {
            return (false, false);
        }
        let tok = Token(t);
        let is_system = crate::user::token_user_sid(&tok).as_deref() == Some("S-1-5-18");
        let is_admin = is_system || crate::user::token_is_admin(tok.0);
        (is_admin, is_system)
    }
}

/// 파이프를 호출한 상대의 권한과 PID
#[derive(Clone, Copy, Debug)]
pub(crate) struct Caller {
    pub(crate) admin: bool,
    pub(crate) system: bool,
    pub(crate) owner: bool,
    pub(crate) pid: Option<u32>,
}

fn sas_limiter() -> &'static Mutex<crate::sas::RateLimiter> {
    static L: OnceLock<Mutex<crate::sas::RateLimiter>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(crate::sas::RateLimiter::default_sas()))
}

fn client(h: HANDLE, svc: &Service) {
    use std::os::windows::io::FromRawHandle;
    let f = unsafe { std::fs::File::from_raw_handle(h.0) };
    let mut r = BufReader::new(&f);
    let mut w = &f;
    let mut identity: Option<(bool, bool)> = None;
    let mut raw_pid = 0u32;
    let pid = unsafe { GetNamedPipeClientProcessId(h, &mut raw_pid) }.ok().map(|_| raw_pid);
    // 상대 프로세스가 임시 서비스를 시작한 메인 창인지
    let owner = svc.owner.is_some() && pid == svc.owner;
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.len() > 64 * 1024 {
            break;
        }
        // (흉내 내기는 파이프에서 무언가를 읽은 뒤에만 된다)
        let (admin, system) = *identity.get_or_insert_with(|| unsafe { client_identity(h) });
        let caller = Caller { admin, system, owner, pid };
        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
        let resp = handle(svc, &req, caller);
        if writeln!(w, "{resp}").is_err() {
            break;
        }
        let _ = w.flush();
    }
}

fn err(msg: &str) -> Value {
    json!({"ok": false, "error": msg})
}

fn err_code(code: &str, msg: &str) -> Value {
    json!({"ok": false, "code": code, "error": msg})
}

/// 설정을 바꾼 뒤의 답. 깨진 설정 파일을 새로 시작했거나 방화벽을 못 바꿨으면 `warning`으로 알린다.
/// 새로 시작하면 보안 정책의 원래 값 기록도 잃으므로, 정책이 켜진 채면 그것도 알린다 (`policy`: 정책 저장소, 임시 호스팅은 None)
fn changed(recovered: Option<crate::config::Recovered>, policy: Option<&dyn crate::sas::PolicyStore>, fw: Result<(), String>, lang: Lang) -> Value {
    let mut w: Vec<String> = Vec::new();
    if let Some(r) = recovered {
        w.push(r.text(lang));
        w.extend(policy.and_then(|p| p.read().ok()).and_then(|v| crate::sas::record_lost_note(v, lang)));
    }
    if let Err(e) = fw {
        w.push(format!("{}: {e}", lang.pick("방화벽 규칙을 바꾸지 못함", "Couldn't update the firewall rule")));
    }
    let mut v = json!({"ok": true});
    if !w.is_empty() {
        v["warning"] = w.join(" ").into();
    }
    v
}

/// 기본 제어 파이프 요청 제한 시간
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
/// 방화벽 규칙을 바꾸는 요청(netsh를 네 번 실행)의 제한 시간 — 느린 PC에서도 끝날 때까지 기다린다
const FIREWALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 받아들이는 답의 최대 크기 (로그 보기는 줄이 길면 수백 KB가 될 수 있다)
const MAX_REPLY: usize = 1024 * 1024;

fn timeout_for(req: &Value) -> Duration {
    match req["cmd"].as_str() {
        Some("set_port" | "set_relay_server") => FIREWALL_TIMEOUT,
        // (방화벽이 새 네트워크 종류를 적용할 때까지 기다릴 수 있다)
        Some("allow_net") => Duration::from_secs(10),
        _ => DEFAULT_TIMEOUT,
    }
}

fn handle(svc: &Service, req: &Value, caller: Caller) -> Value {
    let mut store = crate::sas::HklmStore;
    handle_with(
        svc,
        req,
        caller,
        &mut store,
        sas_limiter(),
        Instant::now(),
        crate::sas::sas_dll_available(),
        crate::sas::is_windows_home(),
        crate::sas::send_sas_service,
    )
}

/// 지금 이 서비스가 띄워 둔 화면 에이전트(SYSTEM이고 PID가 같음)의 부탁이 아니면 그 답
fn not_our_agent(svc: &Service, caller: Caller, lang: Lang) -> Option<Value> {
    if !caller.system {
        return Some(err_code(
            "denied",
            lang.pick(
                "호스트 서비스의 화면 에이전트(SYSTEM)만 호출할 수 있습니다",
                "Only the host service's screen agent (SYSTEM) can do this",
            ),
        ));
    }
    let st = svc.state.lock().unwrap();
    (!st.running || st.pid == 0 || caller.pid != Some(st.pid)).then(|| {
        err_code(
            "denied",
            lang.pick("현재 실행 중인 호스트 에이전트가 아닙니다", "Caller is not the currently running host agent"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_with(
    svc: &Service,
    req: &Value,
    caller: Caller,
    store: &mut dyn crate::sas::PolicyStore,
    limiter: &Mutex<crate::sas::RateLimiter>,
    now: Instant,
    sas_supported: bool,
    sas_home: bool,
    do_send_sas: impl FnOnce(Lang) -> Result<(), String>,
) -> Value {
    // 요청한 메인 창의 화면 언어 (오류 문장을 그 언어로)
    let lang = Lang::from_code(req["lang"].as_str().unwrap_or("")).unwrap_or(Lang::Ko);
    let cmd = req["cmd"].as_str().unwrap_or("");
    let admin = caller.admin;
    let owner = caller.owner;
    let dir = &svc.dir;

    // 원격 Ctrl+Alt+Del 전송: 현재 도는 SYSTEM 화면 에이전트만
    if cmd == "send_sas" {
        if svc.temporary {
            return err_code(
                "no_service",
                lang.pick(
                    "임시 호스팅에서는 원격 Ctrl+Alt+Del을 보낼 수 없습니다",
                    "Remote Ctrl+Alt+Del is not available while hosting temporarily",
                ),
            );
        }
        if let Some(no) = not_our_agent(svc, caller, lang) {
            return no;
        }
        let sas_cfg = match crate::config::try_sas(dir) {
            Ok(c) => c,
            Err(e) => return err_code("error", &e.text(lang)),
        };
        if !sas_cfg.enabled {
            return err_code(
                "off",
                lang.pick(
                    "원격 Ctrl+Alt+Del 허용이 꺼져 있습니다",
                    "Remote Ctrl+Alt+Del is turned off",
                ),
            );
        }
        if !sas_supported {
            return err_code(
                "no_dll",
                lang.pick(
                    "이 PC에서 Windows sas.dll(SendSAS)을 찾을 수 없습니다",
                    "Windows sas.dll (SendSAS) was not found on this PC",
                ),
            );
        }
        let policy = match store.read() {
            Ok(v) => v,
            Err(e) => return err_code("error", &e),
        };
        if !crate::sas::policy_allows_service(policy) {
            return err_code(
                "no_policy",
                lang.pick(
                    "Windows 보안 정책(SoftwareSASGeneration)이 서비스의 Ctrl+Alt+Del 전송을 허용하지 않습니다",
                    "Windows policy (SoftwareSASGeneration) does not allow services to send Ctrl+Alt+Del",
                ),
            );
        }
        if let Err(wait) = limiter.lock().unwrap().check_at(now) {
            let secs = (wait.as_secs_f64().ceil() as u64).max(1);
            return err_code(
                "rate_limit",
                &if lang == Lang::Ko {
                    format!("너무 자주 요청했습니다. {secs}초 뒤에 다시 시도하세요")
                } else {
                    format!("Too many requests. Try again in {secs} seconds")
                },
            );
        }
        return match do_send_sas(lang) {
            Ok(()) => {
                info!("원격 Ctrl+Alt+Del(SAS) 요청함 (제어 파이프)");
                json!({"ok": true})
            }
            Err(e) => err_code("error", &e),
        };
    }

    // 원격 Ctrl+Alt+Del 허용 켜기/끄기: 관리자 계정만 (비관리자 owner도 불가)
    if cmd == "set_sas" {
        if svc.temporary {
            return err(lang.pick(
                "임시 호스팅에서는 할 수 없습니다",
                "Not available while hosting temporarily",
            ));
        }
        if !admin {
            return err(lang.pick(
                "관리자 계정에서만 바꿀 수 있습니다",
                "Only an administrator account can change this setting",
            ));
        }
        let Some(on) = req["on"].as_bool() else {
            return err(lang.pick("on이 없습니다", "Missing \"on\""));
        };
        return match crate::sas::set_enabled_with(dir, store, on, sas_supported, sas_home, lang) {
            Ok(outcome) => {
                info!("원격 Ctrl+Alt+Del 허용 {} (제어 파이프)", if on { "켬" } else { "끔" });
                let mut resp = json!({"ok": true, "sas": outcome.status.to_json()});
                if let Some(w) = outcome.warning {
                    resp["warning"] = w.into();
                }
                resp
            }
            Err(e) => err(&e),
        };
    }

    if cmd != "status" && !admin && !owner {
        return err(lang.pick("관리자 계정에서만 할 수 있습니다", "Only an administrator account can do this"));
    }
    if svc.temporary && matches!(cmd, "set_enabled" | "set_autostart") {
        return err(lang.pick("임시 호스팅에서는 할 수 없습니다", "Not available while hosting temporarily"));
    }
    let policy: Option<&dyn crate::sas::PolicyStore> = if svc.temporary { None } else { Some(&*store) };
    match cmd {
        "status" => status_with(svc, admin || owner, lang, store, !svc.temporary && sas_supported, sas_home),
        // 임시 서비스 끝내기 (끝나면서 스스로 지운다)
        "stop" if svc.temporary => {
            info!("호스팅 끝내기 (제어 파이프)");
            let _ = svc.tx.send(Ev::Stop);
            json!({"ok": true})
        }
        "log" => {
            let n = req["lines"].as_u64().unwrap_or(100).min(2000) as usize;
            json!({"ok": true, "service": crate::util::tail(&dir.join("service.log"), n),
                   "agent": crate::util::tail(&dir.join("agent.log"), n)})
        }
        "set_enabled" => {
            let Some(on) = req["on"].as_bool() else { return err(lang.pick("on이 없습니다", "Missing \"on\"")) };
            let rec = match crate::config::update(dir, |v| {
                v.insert("enabled".into(), on.into());
            }) {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            let _ = svc.tx.send(Ev::Enabled(on));
            changed(rec, policy, Ok(()), lang)
        }
        "set_password" => {
            let pw = req["pw"].as_str().unwrap_or("");
            if pw.chars().count() < 8 {
                return err(lang.pick("비밀번호는 8자 이상이어야 합니다", "The password must be 8 or more characters"));
            }
            let hash = crate::config::hash_password(pw);
            let rec = match crate::config::update(dir, |v| {
                v.insert("password_hash".into(), hash.into());
            }) {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            // 호스트를 다시 시작: 새 비밀번호가 적용되고, 예전 비밀번호로 받은 로그인(토큰)도 모두 끝난다
            info!("접속 비밀번호를 바꿈 (제어 파이프)");
            let _ = svc.tx.send(Ev::Restart);
            changed(rec, policy, Ok(()), lang)
        }
        "set_port" => {
            let Some(port) = req["port"].as_u64().filter(|p| (1024..=65535).contains(p)) else {
                return err(lang.pick("포트는 1024~65535 사이여야 합니다", "The port must be between 1024 and 65535"));
            };
            let rec = match crate::config::update(dir, |v| {
                v.insert("port".into(), port.into());
            }) {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            info!("포트를 {port}(으)로 바꿈 (제어 파이프)");
            let fw = std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| crate::install::firewall_set(port as u16, &exe));
            let _ = svc.tx.send(Ev::Restart);
            changed(rec, policy, fw, lang)
        }
        "restart" => {
            let _ = svc.tx.send(Ev::Restart);
            json!({"ok": true})
        }
        // 사용자가 허용한 공용 네트워크 하나를 개인으로 (호스팅 탭, 또는 보기에서 누른 것을 화면 에이전트가)
        "allow_net" => crate::nets::allow_reply(&*svc.nets, &crate::config::load(dir), req["net"].as_str().unwrap_or(""), lang),
        // 접속한 기기가 넘겨준 중계 서버: 없을 때만 저장하고, 등록은 부탁한 화면 에이전트가 이어서 한다 (다른 프로그램은 set_relay를 쓴다)
        "give_relay" => not_our_agent(svc, caller, lang)
            .unwrap_or_else(|| crate::give::put_reply(dir, req["relay"].as_str().unwrap_or(""), lang)),
        // 이 PC 호스트가 쓸 중계 서버 (연결 문자열, 빈 문자열이면 안 씀) → 호스트 다시 시작
        "set_relay" => {
            let s = req["relay"].as_str().unwrap_or("").trim().to_string();
            if !s.is_empty() {
                if let Err(e) = relay::RelayCfg::parse(&s) {
                    return err(&e.text(lang == Lang::Ko));
                }
            }
            let rec = match crate::config::update(dir, |v| {
                if s.is_empty() {
                    v.remove("relay");
                } else {
                    v.insert("relay".into(), s.clone().into());
                }
            }) {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            info!("중계 서버 설정을 바꿈 (제어 파이프): {}", if s.is_empty() { "안 씀".to_string() } else { relay::RelayCfg::parse(&s).map(|c| c.addr).unwrap_or_default() });
            let _ = svc.tx.send(Ev::Restart);
            changed(rec, policy, Ok(()), lang)
        }
        // 휴대폰 브라우저도 중계 서버를 거쳐 받기: {"on", "domain"(비면 sslip.io 자동 주소)} → 호스트 다시 시작
        "set_relay_web" => {
            let Some(on) = req["on"].as_bool() else { return err(lang.pick("on이 없습니다", "Missing \"on\"")) };
            let domain = match relay::proto::clean_domain(req["domain"].as_str().unwrap_or("")) {
                Some(d) => d,
                None => {
                    return err(lang.pick(
                        "도메인이 올바르지 않습니다 (예: myname.duckdns.org)",
                        "The domain is not valid (e.g. myname.duckdns.org)",
                    ));
                }
            };
            let rec = match crate::config::update(dir, |v| {
                v.insert("relay_web".into(), on.into());
                if domain.is_empty() {
                    v.remove("relay_web_domain");
                } else {
                    v.insert("relay_web_domain".into(), domain.clone().into());
                }
            }) {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            info!("휴대폰 브라우저 중계 접속: {} (제어 파이프){}", if on { "허용" } else { "안 받음" }, if domain.is_empty() { String::new() } else { format!(", 도메인 {domain}") });
            let _ = svc.tx.send(Ev::Restart);
            changed(rec, policy, Ok(()), lang)
        }
        // 이 PC를 중계 서버로: {"enabled", "port", "public", "new_key"}
        "set_relay_server" => {
            let Some(h) = &svc.relay else {
                return err(lang.pick("설치된 호스팅에서만 중계 서버를 켤 수 있습니다", "The relay server needs installed hosting"));
            };
            let mut rs = crate::config::relay_server(dir);
            let before = rs.clone();
            let old_local = rs.local_string();
            if let Some(on) = req["enabled"].as_bool() {
                rs.enabled = on;
            }
            if let Some(p) = req["port"].as_u64() {
                if !(1024..=65535).contains(&p) {
                    return err(lang.pick("포트는 1024~65535 사이여야 합니다", "The port must be between 1024 and 65535"));
                }
                rs.port = p as u16;
            }
            if let Some(p) = req["public"].as_str() {
                rs.public = p.trim().to_string();
            }
            if req["new_key"].as_bool() == Some(true) || relay::proto::decode_key(&rs.key).is_none() {
                rs.key = relay::proto::new_key();
            }
            let exe = std::env::current_exe().unwrap_or_default();
            let fw = if rs.enabled { crate::install::firewall_relay_set(rs.port, &exe) } else {
                crate::install::firewall_relay_remove();
                Ok(())
            };
            // 이 PC의 호스트는 자기 중계 서버에 127.0.0.1로 붙는다 (중계 설정이 없거나 예전에 자동으로 넣은 것일 때만 바꿈)
            let new_local = rs.local_string();
            let cur = crate::config::load(dir).relay;
            let mine = cur.is_none() || cur == old_local;
            let new_relay = if rs.enabled { new_local.clone() } else { None };
            // 외부 주소만 바꿨으면 서버·호스트를 다시 띄우지 않는다 (등록된 호스트가 끊기지 않게)
            let relay_changed = mine && cur != new_relay;
            let server_changed = rs.enabled != before.enabled || rs.port != before.port || rs.key != before.key;
            let r = crate::config::update(dir, |v| {
                v.insert("relay_server".into(), json!({"enabled": rs.enabled, "port": rs.port, "key": rs.key, "public": rs.public}));
                if mine {
                    match (&new_local, rs.enabled) {
                        (Some(l), true) => {
                            v.insert("relay".into(), l.clone().into());
                        }
                        _ => {
                            v.remove("relay");
                        }
                    }
                }
            });
            let rec = match r {
                Ok(r) => r,
                Err(e) => return err(&e.text(lang)),
            };
            if server_changed {
                h.apply(if rs.enabled { relay::proto::decode_key(&rs.key).map(|k| (rs.port, k)) } else { None });
            }
            info!("중계 서버 {} (포트 {}, 외부 주소 {}, 제어 파이프)", if rs.enabled { "켬" } else { "끔" }, rs.port, rs.public);
            if relay_changed {
                let _ = svc.tx.send(Ev::Restart);
            }
            changed(rec, policy, fw, lang)
        }
        "set_autostart" => {
            let Some(on) = req["on"].as_bool() else { return err(lang.pick("on이 없습니다", "Missing \"on\"")) };
            match crate::install::set_autostart(on) {
                Ok(()) => {
                    info!("부팅 때 자동 시작 {} (제어 파이프)", if on { "켬" } else { "끔" });
                    json!({"ok": true})
                }
                Err(e) => err(&e),
            }
        }
        _ => err(lang.pick("모르는 명령입니다", "Unknown command")),
    }
}

fn status_with(
    svc: &Service,
    admin: bool,
    lang: Lang,
    store: &dyn crate::sas::PolicyStore,
    sas_supported: bool,
    sas_home: bool,
) -> Value {
    let st = svc.state.lock().unwrap().clone();
    let cfg = crate::config::load(&svc.dir);
    // 호스트가 쓴 상태 (지금 도는 그 호스트의 것일 때만)
    let agent = std::fs::read_to_string(svc.dir.join("status.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| st.running && v["pid"].as_u64() == Some(st.pid as u64));
    json!({
        "ok": true, "version": env!("CARGO_PKG_VERSION"), "admin": admin,
        "enabled": st.enabled, "running": st.running, "pid": st.pid, "session": st.session, "since": st.since,
        "last_exit": st.last_exit, "note": note_in(&st.note, lang),
        "port": cfg.port, "bind": cfg.bind, "tls": cfg.tls, "has_password": cfg.password_hash.is_some(),
        "autostart": crate::install::autostart(), "agent": agent,
        "temporary": svc.temporary, "owner": svc.owner,
        "relay": relay_info(&cfg), "relay_server": relay_server_info(svc, admin),
        "sas": crate::sas::status_with(&svc.dir, store, sas_supported, sas_home).to_json(),
        // 설정 파일이 깨졌거나 읽을 수 없음 (위의 값들은 기본값) — 정상이면 null
        "config_error": crate::config::problem(&svc.dir).map(|e| e.text(lang)),
    })
}

/// 이 PC 호스트의 중계 설정 (키는 빼고)
fn relay_info(cfg: &crate::config::HostConfig) -> Value {
    let addr = cfg.relay.as_deref().and_then(|s| relay::RelayCfg::parse(s).ok()).map(|c| c.addr);
    // web·web_domain: 휴대폰 브라우저도 중계로 받기 (호스트가 아직 중계에 안 붙었을 때도 메인 창이 체크 상태를 보이게)
    json!({"set": cfg.relay.is_some(), "addr": addr, "id": cfg.relay_id, "web": cfg.relay_web, "web_domain": cfg.relay_web_domain})
}

/// 이 PC의 중계 서버 상태. 연결 문자열(키 포함)은 관리자·주인 창에게만
fn relay_server_info(svc: &Service, admin: bool) -> Value {
    let Some(h) = &svc.relay else { return Value::Null };
    let rs = crate::config::relay_server(&svc.dir);
    let st = h.status.lock().unwrap().clone();
    let stats = st.stats();
    json!({
        "enabled": rs.enabled, "port": rs.port, "public": rs.public,
        "running": st.running, "error": st.error, "hosts": stats.hosts, "sessions": stats.sessions,
        "string": if admin { rs.string() } else { None },
        "has_key": relay::proto::decode_key(&rs.key).is_some(),
    })
}

/// 서비스 상태 문장 (서비스는 한국어로 기억한다) → 요청한 언어로
fn note_in(note: &str, lang: Lang) -> String {
    if lang == Lang::Ko {
        return note.to_string();
    }
    match note {
        "호스팅이 꺼져 있습니다" => "Hosting is off",
        "화면 세션이 없습니다" => "No one is signed in to the screen",
        "호스트를 다시 시작하려고 기다리는 중" => "Waiting to restart the host",
        "접속 비밀번호가 없습니다" => "No connection password yet",
        other => other,
    }
    .to_string()
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn remaining_ms(deadline: Instant) -> u32 {
    let rem = deadline.saturating_duration_since(Instant::now());
    rem.as_millis().min(u32::MAX as u128) as u32
}

/// 제어 파이프 요청이 어디서 실패했는지
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeErrorKind {
    /// 호스트 서비스가 없음 (파이프가 없거나 서비스가 만든 것이 아님)
    NoService,
    /// 요청을 다 보내지 못함 → 서비스는 아무것도 하지 않았다
    NotSent,
    /// 요청은 보냈는데 온전한 답을 받지 못함 → 서비스가 이미 처리했을 수 있다
    NoReply,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeError {
    pub kind: PipeErrorKind,
    /// 창에 보일 문장 (요청한 언어)
    pub msg: String,
}

impl PipeError {
    fn new(kind: PipeErrorKind, msg: impl ToString) -> Self {
        Self { kind, msg: msg.to_string() }
    }
}

impl std::fmt::Display for PipeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

fn overlapped_wait(h: HANDLE, ov: &mut windows::Win32::System::IO::OVERLAPPED, deadline: Instant, lang: Lang) -> Result<u32, String> {
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
    use windows::Win32::System::Threading::WaitForSingleObject;
    let rem = remaining_ms(deadline);
    let w = unsafe { WaitForSingleObject(ov.hEvent, rem) };
    let mut n = 0u32;
    if w == WAIT_OBJECT_0 {
        unsafe { GetOverlappedResult(h, ov, &mut n, false) }.map_err(|e| e.to_string())?;
        return Ok(n);
    }
    // 대기 취소 후 커널이 OVERLAPPED 사용을 완전히 끝낼 때까지 기다려 스택 메모리를 안전하게 지킨다
    let done = unsafe {
        let _ = CancelIoEx(h, Some(ov));
        GetOverlappedResult(h, ov, &mut n, true)
    };
    if done.is_ok() {
        // 취소하기 직전에 끝난 것: 보냈거나 받은 것을 버리지 않는다
        return Ok(n);
    }
    if w == WAIT_TIMEOUT {
        Err(lang.pick("호스트 서비스 응답 시간이 초과되었습니다", "Timed out waiting for the host service").to_string())
    } else {
        Err(lang.pick("제어 파이프 대기 실패", "Failed waiting on the control pipe").to_string())
    }
}

/// 지정한 파이프에 제한 시간·바쁨 재시도(ERROR_PIPE_BUSY)로 요청 하나를 보내고 답을 받는다.
pub(crate) fn request_pipe_timeout(pipe_name: &str, req: &Value, timeout: Duration, check_session0: bool) -> Result<Value, PipeError> {
    use PipeErrorKind::*;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
    };
    use windows::Win32::System::IO::OVERLAPPED;
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent};

    let lang = Lang::from_code(req["lang"].as_str().unwrap_or("")).unwrap_or_else(viewer::lang::current);
    let not_sent = |e: windows::core::Error| PipeError::new(NotSent, e);
    let deadline = Instant::now() + timeout;
    let name = HSTRING::from(pipe_name);
    let h = loop {
        match unsafe {
            CreateFileW(
                &name,
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        } {
            Ok(h) => break HandleGuard(h),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                return Err(PipeError::new(NoService, lang.pick("호스트 서비스가 실행 중이 아닙니다", "The host service isn't running")));
            }
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                let rem = remaining_ms(deadline);
                if rem == 0 {
                    return Err(PipeError::new(
                        NotSent,
                        lang.pick("호스트 서비스가 바빠 응답하지 않습니다", "The host service is busy and didn't respond"),
                    ));
                }
                let ok = unsafe { WaitNamedPipeW(&name, rem.min(200)) }.as_bool();
                if !ok {
                    std::thread::sleep(Duration::from_millis(20.min(rem as u64)));
                }
            }
            Err(e) => return Err(not_sent(e)),
        }
    };
    if check_session0 {
        // 서비스(세션 0)가 만든 파이프인지 확인 — 일반 프로그램은 세션 0에서 돌 수 없다
        let mut sid = u32::MAX;
        unsafe { GetNamedPipeServerSessionId(h.0, &mut sid) }.map_err(not_sent)?;
        if sid != 0 {
            return Err(PipeError::new(
                NoService,
                lang.pick("제어 파이프의 주인이 호스트 서비스가 아닙니다", "The control pipe isn't owned by the host service"),
            ));
        }
    }
    let ev = HandleGuard(unsafe { CreateEventW(None, true, false, None) }.map_err(not_sent)?);
    let payload = format!("{req}\n");
    let bytes = payload.as_bytes();
    let mut off = 0usize;
    // (줄 끝까지 다 보내야 서비스가 요청으로 받아들인다 — 그 전에 실패하면 아무 일도 하지 않은 것)
    while off < bytes.len() {
        unsafe {
            let _ = ResetEvent(ev.0);
        }
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let mut wrote = 0u32;
        let r = unsafe { WriteFile(h.0, Some(&bytes[off..]), Some(&mut wrote), Some(&mut ov)) };
        let n = match r {
            Ok(()) => wrote as usize,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                overlapped_wait(h.0, &mut ov, deadline, lang).map_err(|m| PipeError::new(NotSent, m))? as usize
            }
            Err(e) => return Err(not_sent(e)),
        };
        if n == 0 {
            return Err(PipeError::new(NotSent, lang.pick("제어 파이프 쓰기가 중단되었습니다", "Control pipe write stopped")));
        }
        off += n;
    }
    let mut resp = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if resp.len() > MAX_REPLY {
            return Err(PipeError::new(NoReply, lang.pick("제어 파이프 응답이 너무 큽니다", "Control pipe response is too large")));
        }
        unsafe {
            let _ = ResetEvent(ev.0);
        }
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let mut read = 0u32;
        let r = unsafe { ReadFile(h.0, Some(&mut buf), Some(&mut read), Some(&mut ov)) };
        let n = match r {
            Ok(()) => read as usize,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => match overlapped_wait(h.0, &mut ov, deadline, lang) {
                Ok(n) => n as usize,
                // 상대가 닫음 → 받은 데까지로 판단. 시간이 다 됐으면 그대로 알린다
                Err(_) if unsafe { PeekNamedPipe(h.0, None, 0, None, None, None) }.is_err() => break,
                Err(m) => return Err(PipeError::new(NoReply, m)),
            },
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() || e.code() == ERROR_HANDLE_EOF.to_hresult() => break,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => read as usize,
            Err(e) => return Err(PipeError::new(NoReply, e)),
        };
        if n == 0 {
            break;
        }
        if let Some(pos) = buf[..n].iter().position(|&b| b == b'\n') {
            resp.extend_from_slice(&buf[..pos]);
            break;
        }
        resp.extend_from_slice(&buf[..n]);
    }
    let s = String::from_utf8_lossy(&resp);
    serde_json::from_str(s.trim()).map_err(|_| {
        PipeError::new(
            NoReply,
            lang.pick(
                "호스트 서비스의 답이 중간에 끊겨 결과를 알 수 없습니다. 잠시 뒤 상태를 확인하세요",
                "The host service's reply was cut off, so the result is unknown. Check the status in a moment",
            ),
        )
    })
}

/// 에이전트에서: 제한 시간을 두고 서비스에 요청 하나를 보내고 답을 받는다 (실패하면 요청이 전달됐는지도 알려 준다)
pub fn request_timeout(req: &Value, timeout: Duration) -> Result<Value, PipeError> {
    request_pipe_timeout(PIPE, req, timeout, true)
}

/// 메인 창에서: 서비스에 요청 하나 보내고 답을 받는다 (제한 시간은 하는 일에 맞춘다)
pub fn request(req: &Value) -> Result<Value, String> {
    request_timeout(req, timeout_for(req)).map_err(|e| e.msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sas::{MemStore, RateLimiter};
    use crate::service::State;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn fake_service(temporary: bool, running: bool, agent_pid: u32) -> (Service, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("deullak-pipe-{}", crate::config::token(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = channel();
        let svc = Service {
            dir: dir.clone(),
            tx,
            state: Mutex::new(State {
                enabled: true,
                running,
                pid: agent_pid,
                ..State::default()
            }),
            temporary,
            owner: temporary.then_some(4242),
            relay: None,
            nets: crate::nets::nets(0),
        };
        (svc, dir)
    }

    /// 공용 네트워크 허용: 관리자(화면 에이전트는 SYSTEM이라 여기에 든다)와 임시 서비스를 시작한 창만
    #[test]
    fn only_admin_or_owner_can_allow_a_network() {
        use crate::nets::{Kind, Nets, fake};
        let (mut svc, dir) = fake_service(false, true, 777);
        let pc = std::sync::Arc::new(fake::Fake::default());
        svc.nets = pc.clone();
        let (addr, net) = fake::card(1, "192.0.2.5", "home", Kind::Public);
        pc.change(|s| (s.addrs, s.nets) = (vec![addr], vec![net]));
        let ask = |admin, owner| {
            let caller = Caller { admin, system: false, owner, pid: Some(1) };
            let mut store = MemStore::new(None);
            let rl = Mutex::new(RateLimiter::default_sas());
            handle_with(&svc, &json!({"cmd": "allow_net", "net": "home"}), caller, &mut store, &rl, Instant::now(), true, false, |_| unreachable!())
        };
        assert_eq!((ask(false, false)["ok"].as_bool(), pc.seen().set.len()), (Some(false), 0));
        // 이 호스트가 받지 않는 네트워크는 관리자도 이 길로 바꿀 수 없다
        std::fs::write(dir.join("config.json"), r#"{"bind": "127.0.0.1"}"#).unwrap();
        assert_eq!((ask(true, false)["code"].as_str(), pc.seen().set.len()), (Some("not_ours"), 0));
        std::fs::remove_file(dir.join("config.json")).unwrap();
        assert_eq!((ask(false, true)["ok"].as_bool(), pc.seen().set.len()), (Some(true), 1));
        assert_eq!((ask(true, false)["ok"].as_bool(), pc.nets()[0].1.kind), (Some(true), Kind::Private));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 넘겨받은 중계 서버: 지금의 화면 에이전트만, 없을 때만 저장하고, 보고 있는 화면이 끊기지 않게 호스트를 다시 시작하지 않는다
    #[test]
    fn a_handed_over_relay_is_saved_without_a_restart() {
        let (mut svc, dir) = fake_service(false, true, 777);
        let (tx, rx) = channel();
        svc.tx = tx;
        let ask_as = |caller, host: &str| {
            let mut store = MemStore::new(None);
            let rl = Mutex::new(RateLimiter::default_sas());
            let req = json!({"cmd": "give_relay", "relay": format!("{host}#{}", relay::proto::new_key())});
            handle_with(&svc, &req, caller, &mut store, &rl, Instant::now(), true, false, |_| unreachable!())
        };
        // 다른 사용자, 관리자 창, 임시 호스팅을 시작한 창, 예전 에이전트나 다른 SYSTEM 프로그램
        let agent = Caller { admin: true, system: true, owner: false, pid: Some(777) };
        let user = Caller { admin: false, system: false, ..agent };
        for other in [user, Caller { system: false, ..agent }, Caller { owner: true, ..user }, Caller { pid: Some(778), ..agent }, Caller { pid: None, ..agent }] {
            assert_eq!(ask_as(other, "relay.example.com")["ok"], false, "{other:?}");
        }
        assert!(crate::config::load(&dir).relay.is_none());
        let ask = |host| ask_as(agent, host);
        assert_eq!(ask("relay.example.com")["ok"], true);
        let saved = crate::config::load(&dir).relay.unwrap();
        assert!(saved.starts_with("relay.example.com:8444#"));
        assert_eq!(ask("other.example.com")["code"], "has_relay");
        assert!(crate::config::load(&dir).relay.unwrap() == saved);
        assert!(rx.try_recv().is_err(), "호스트를 다시 시작하지 않는다");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pipe_send_sas_auth_and_bilingual_errors() {
        let (svc, dir) = fake_service(false, true, 777);
        let mut store = MemStore::new(Some(1));
        let rl = Mutex::new(RateLimiter::default_sas());
        let calls = AtomicUsize::new(0);
        let now = Instant::now();

        // 비-SYSTEM 호출(일반 사용자, 관리자) 거절 — 한국어/영어 확인
        let user = Caller { admin: false, system: false, owner: false, pid: Some(777) };
        let r_ko = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "ko"}), user, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_ko["ok"], false);
        assert!(r_ko["error"].as_str().unwrap().contains("SYSTEM"));

        let admin = Caller { admin: true, system: false, owner: false, pid: Some(777) };
        let r_en = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "en"}), admin, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_en["ok"], false);
        assert!(r_en["error"].as_str().unwrap().contains("Only the host service"));

        // SYSTEM이지만 PID 불일치
        let wrong_pid = Caller { admin: true, system: true, owner: false, pid: Some(999) };
        let r_pid = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "en"}), wrong_pid, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_pid["ok"], false);
        assert!(r_pid["error"].as_str().unwrap().contains("running host agent"));

        // 허용 꺼짐 상태에서 거절
        let agent = Caller { admin: true, system: true, owner: false, pid: Some(777) };
        let r_off = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "ko"}), agent, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_off["ok"], false);
        assert_eq!(r_off["code"], "off");
        assert!(r_off["error"].as_str().unwrap().contains("꺼져"));

        // sas.dll 없음 상태에서 거절
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: true, backup: None }).unwrap();
        let r_nodll = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "en"}), agent, &mut store, &rl, now, false, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_nodll["ok"], false);
        assert_eq!(r_nodll["code"], "no_dll");

        // config.json이 깨져 있으면 거절
        std::fs::write(dir.join("config.json"), "{broken").unwrap();
        let r_bad = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "ko"}), agent, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_bad["ok"], false);
        assert_eq!(r_bad["code"], "error");
        assert!(r_bad["error"].as_str().unwrap().contains("설정 파일이 깨져"));

        // 임시 서비스 거절
        let (tsvc, tdir) = fake_service(true, true, 777);
        let r_tmp = handle_with(&tsvc, &json!({"cmd": "send_sas", "lang": "en"}), agent, &mut store, &rl, now, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_tmp["ok"], false);
        assert_eq!(r_tmp["code"], "no_service");
        assert!(r_tmp["error"].as_str().unwrap().contains("temporarily"));

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tdir);
    }

    #[test]
    fn pipe_send_sas_succeeds_and_rate_limits() {
        let (svc, dir) = fake_service(false, true, 777);
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: true, backup: None }).unwrap();
        let mut store = MemStore::new(Some(0));
        let rl = Mutex::new(RateLimiter::default_sas());
        let calls = AtomicUsize::new(0);
        let agent = Caller { admin: true, system: true, owner: false, pid: Some(777) };
        let t0 = Instant::now();

        // 정책 꺼짐이면 거절
        let r_pol = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "en"}), agent, &mut store, &rl, t0, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_pol["ok"], false);
        assert_eq!(r_pol["code"], "no_policy");
        assert!(r_pol["error"].as_str().unwrap().contains("SoftwareSASGeneration"));

        // 정책 허용 후 성공 + 즉시 재호출 시 속도 제한
        store.val = Some(1);
        let r_ok = handle_with(&svc, &json!({"cmd": "send_sas", "lang": "ko"}), agent, &mut store, &rl, t0, true, false, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(r_ok["ok"], true);
        let r_fast = handle_with(
            &svc,
            &json!({"cmd": "send_sas", "lang": "ko"}),
            agent,
            &mut store,
            &rl,
            t0 + Duration::from_secs(1),
            true,
            false,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        assert_eq!(r_fast["ok"], false);
        assert_eq!(r_fast["code"], "rate_limit");
        assert!(r_fast["error"].as_str().unwrap().contains("초 뒤에"));

        let r_en_fast = handle_with(
            &svc,
            &json!({"cmd": "send_sas", "lang": "en"}),
            agent,
            &mut store,
            &rl,
            t0 + Duration::from_secs(2),
            true,
            false,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        assert_eq!(r_en_fast["ok"], false);
        assert!(r_en_fast["error"].as_str().unwrap().contains("Too many requests"));

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipe_set_sas_auth_and_toggle_restore() {
        let (svc, dir) = fake_service(false, true, 777);
        let mut store = MemStore::new(None);
        let rl = Mutex::new(RateLimiter::default_sas());
        let now = Instant::now();

        // 비관리자(owner 포함)는 set_sas 불가
        let owner_non_admin = Caller { admin: false, system: false, owner: true, pid: Some(4242) };
        let r_deny = handle_with(&svc, &json!({"cmd": "set_sas", "on": true, "lang": "en"}), owner_non_admin, &mut store, &rl, now, true, false, |_| Ok(()));
        assert_eq!(r_deny["ok"], false);
        assert!(r_deny["error"].as_str().unwrap().contains("administrator"));
        assert_eq!(store.val, None);

        // 관리자 켜기(None -> 1) → 끄기(삭제)
        let admin = Caller { admin: true, system: false, owner: false, pid: Some(123) };
        let r_on = handle_with(&svc, &json!({"cmd": "set_sas", "on": true, "lang": "ko"}), admin, &mut store, &rl, now, true, true, |_| Ok(()));
        assert_eq!(r_on["ok"], true);
        assert_eq!(store.val, Some(1));
        assert_eq!(r_on["sas"]["enabled"], true);
        assert_eq!(r_on["sas"]["policy_ok"], true);
        assert_eq!(r_on["sas"]["managed"], true);
        assert_eq!(r_on["sas"]["home"], true);

        let r_off = handle_with(&svc, &json!({"cmd": "set_sas", "on": false, "lang": "ko"}), admin, &mut store, &rl, now, true, true, |_| Ok(()));
        assert_eq!(r_off["ok"], true);
        assert_eq!(store.val, None);
        assert_eq!(r_off["sas"]["enabled"], false);
        assert_eq!(r_off["sas"]["managed"], false);

        // 임시 서비스에서는 set_sas 거절
        let (tsvc, tdir) = fake_service(true, true, 777);
        let r_tmp = handle_with(&tsvc, &json!({"cmd": "set_sas", "on": true, "lang": "ko"}), admin, &mut store, &rl, now, true, false, |_| Ok(()));
        assert_eq!(r_tmp["ok"], false);
        assert!(r_tmp["error"].as_str().unwrap().contains("임시 호스팅"));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tdir);
    }

    #[test]
    fn pipe_status_includes_sas_info() {
        let (svc, dir) = fake_service(false, false, 0);
        let mut store = MemStore::new(Some(2));
        let rl = Mutex::new(RateLimiter::default_sas());
        let user = Caller { admin: false, system: false, owner: false, pid: Some(100) };

        let r = handle_with(&svc, &json!({"cmd": "status", "lang": "ko"}), user, &mut store, &rl, Instant::now(), true, true, |_| Ok(()));
        assert_eq!(r["ok"], true);
        assert_eq!(r["sas"]["enabled"], false);
        assert_eq!(r["sas"]["policy"], 2);
        assert_eq!(r["sas"]["policy_ok"], false);
        assert_eq!(r["sas"]["managed"], false);
        assert_eq!(r["sas"]["supported"], true);
        assert_eq!(r["sas"]["home"], true);

        // sas.dll이 없는 환경에서도 status가 supported=false로 안전하게 내려감
        let r_nosas = handle_with(&svc, &json!({"cmd": "status", "lang": "ko"}), user, &mut store, &rl, Instant::now(), false, false, |_| Ok(()));
        assert_eq!(r_nosas["sas"]["supported"], false);
        assert_eq!(r_nosas["sas"]["home"], false);

        // 임시 서비스는 sas_supported=true여도 supported=false
        let (tsvc, tdir) = fake_service(true, false, 0);
        let r_tmp = handle_with(&tsvc, &json!({"cmd": "status", "lang": "ko"}), user, &mut store, &rl, Instant::now(), true, false, |_| Ok(()));
        assert_eq!(r_tmp["sas"]["supported"], false);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tdir);
    }

    fn create_test_pipe(name: &str, max_instances: u32) -> HANDLE {
        let h = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                max_instances,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(!h.is_invalid(), "test pipe creation failed");
        h
    }

    #[test]
    fn pipe_request_fast_fails_when_missing() {
        let name = format!(r"\\.\pipe\DeullakTestMissing-{}", crate::config::token(6));
        let t0 = Instant::now();
        let e = request_pipe_timeout(&name, &json!({"cmd": "status", "lang": "en"}), Duration::from_secs(1), false).unwrap_err();
        assert_eq!(e.kind, PipeErrorKind::NoService);
        assert!(e.msg.contains("isn't running"), "{e}");
        assert!(t0.elapsed() < Duration::from_millis(300));
    }

    #[test]
    fn pipe_request_rejects_non_session0_pipe() {
        let name = format!(r"\\.\pipe\DeullakTestSid-{}", crate::config::token(6));
        let h = create_test_pipe(&name, 1);
        let raw = h.0 as isize;
        let srv = std::thread::spawn(move || unsafe {
            let h = HANDLE(raw as *mut _);
            let _ = ConnectNamedPipe(h, None);
            std::thread::sleep(Duration::from_millis(100));
            let _ = CloseHandle(h);
        });
        std::thread::sleep(Duration::from_millis(30));
        let e = request_pipe_timeout(&name, &json!({"cmd": "status", "lang": "en"}), Duration::from_secs(1), true).unwrap_err();
        assert_eq!(e.kind, PipeErrorKind::NoService);
        assert!(e.msg.contains("isn't owned by the host service"), "{e}");
        srv.join().unwrap();
    }

    #[test]
    fn pipe_request_timeout_retries_when_busy() {
        use std::os::windows::io::FromRawHandle;
        let name = format!(r"\\.\pipe\DeullakTestBusy-{}", crate::config::token(6));
        let name_srv = name.clone();
        let ready = Arc::new(std::sync::Barrier::new(2));
        let ready_srv = ready.clone();
        let srv = std::thread::spawn(move || {
            let h = create_test_pipe(&name_srv, 1);
            ready_srv.wait();
            // 첫 연결이 약 80ms 동안 유일한 인스턴스를 점유
            let ok = unsafe { ConnectNamedPipe(h, None) };
            assert!(ok.is_ok() || ok.err().unwrap().code() == ERROR_PIPE_CONNECTED.to_hresult());
            std::thread::sleep(Duration::from_millis(80));
            unsafe {
                let _ = DisconnectNamedPipe(h);
            }
            // 두 번째 연결(재시도하는 실제 클라이언트)을 받아 응답
            let ok2 = unsafe { ConnectNamedPipe(h, None) };
            assert!(ok2.is_ok() || ok2.err().unwrap().code() == ERROR_PIPE_CONNECTED.to_hresult());
            let f = unsafe { std::fs::File::from_raw_handle(h.0) };
            let mut line = String::new();
            let _ = BufReader::new(&f).read_line(&mut line);
            let mut w = &f;
            let _ = writeln!(w, "{}", json!({"ok": true, "echo": true}));
            let _ = w.flush();
        });
        ready.wait();
        // 첫 번째 클라이언트가 잠깐 붙어 파이프를 바쁨(ERROR_PIPE_BUSY) 상태로 만든다
        let blocker = std::fs::OpenOptions::new().read(true).write(true).open(&name).unwrap();
        let name_cli = name.clone();
        let cli = std::thread::spawn(move || {
            request_pipe_timeout(&name_cli, &json!({"cmd": "status", "lang": "ko"}), Duration::from_secs(1), false)
        });
        std::thread::sleep(Duration::from_millis(40));
        drop(blocker);
        let r = cli.join().unwrap().unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["echo"], true);
        srv.join().unwrap();
    }

    #[test]
    fn pipe_request_timeout_expires_on_hung_server() {
        let name = format!(r"\\.\pipe\DeullakTestHang-{}", crate::config::token(6));
        let h = create_test_pipe(&name, 1);
        let raw = h.0 as isize;
        // 시험이 끝날 때까지 답하지도 닫지도 않는다 (제한 시간을 지키지 않아도 끝나게 10초까지만)
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || unsafe {
            let h = HANDLE(raw as *mut _);
            let _ = ConnectNamedPipe(h, None);
            let _ = wait.recv_timeout(Duration::from_secs(10));
            let _ = CloseHandle(h);
        });
        std::thread::sleep(Duration::from_millis(30));
        // 요청하는 스레드는 기다리기만 한다 → 바쁜 PC에서도 제때 깨어나게 해서 잰다 (늦게 깨어난 만큼은 제한 시간을 어긴 것이 아니다)
        let cli = std::thread::spawn(move || {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }.unwrap();
            let t0 = Instant::now();
            let r = request_pipe_timeout(&name, &json!({"cmd": "status", "lang": "en"}), Duration::from_millis(200), false);
            (r.unwrap_err(), t0.elapsed())
        });
        let (e, t) = cli.join().unwrap();
        // 요청은 전달됐으므로 "보내지 않았다"고 하면 안 된다
        assert_eq!(e.kind, PipeErrorKind::NoReply);
        assert!(e.msg.contains("Timed out"), "{e}");
        assert!(t < Duration::from_millis(550), "{t:?}");
        drop(done);
        srv.join().unwrap();
    }

    /// 요청 한 줄을 받고 `reply`를 그대로 보낸 뒤, `hold`만큼 열어 두었다가 닫는 서버
    fn reply_once(reply: Vec<u8>, hold: Duration) -> (String, std::thread::JoinHandle<()>) {
        use std::os::windows::io::FromRawHandle;
        let name = format!(r"\\.\pipe\DeullakTestReply-{}", crate::config::token(6));
        let raw = create_test_pipe(&name, 1).0 as isize;
        let srv = std::thread::spawn(move || {
            let h = HANDLE(raw as *mut _);
            let _ = unsafe { ConnectNamedPipe(h, None) };
            let f = unsafe { std::fs::File::from_raw_handle(h.0) };
            let mut line = String::new();
            let _ = BufReader::new(&f).read_line(&mut line);
            let _ = (&f).write_all(&reply);
            if !hold.is_zero() {
                std::thread::sleep(hold);
            } else {
                let _ = f.sync_all(); // 상대가 다 읽을 때까지
            }
        });
        (name, srv)
    }

    #[test]
    fn pipe_reply_size_and_cut_off_replies() {
        let ask = |reply: Vec<u8>, hold: u64| {
            let (name, srv) = reply_once(reply, Duration::from_millis(hold));
            let r = request_pipe_timeout(&name, &json!({"cmd": "log", "lang": "en"}), Duration::from_millis(if hold > 0 { 150 } else { 3000 }), false);
            srv.join().unwrap();
            r
        };
        let body = |kb: usize| format!("{}\n", json!({"ok": true, "agent": "x".repeat(kb * 1024)})).into_bytes();
        // 로그가 길어도 받는다. 끝없이 커지는 답은 막는다
        for kb in [30, 70, 200, 900] {
            assert_eq!(ask(body(kb), 0).unwrap()["ok"], true, "{kb}KB");
        }
        let e = ask(body(1100), 0).unwrap_err();
        assert!(e.msg.contains("too large"), "{e}");
        // 답하다가 닫힘: 해석기 오류 문장 대신 무슨 일인지
        let e = ask(b"{\"ok\":true,\"sas\":".to_vec(), 0).unwrap_err();
        assert_eq!(e.kind, PipeErrorKind::NoReply);
        assert!(e.msg.contains("cut off") && !e.msg.contains("EOF"), "{e}");
        // 답하다가 멈춤: 시간 초과
        let e = ask(b"{\"ok\":true,\"sas\":".to_vec(), 400).unwrap_err();
        assert_eq!(e.kind, PipeErrorKind::NoReply);
        assert!(e.msg.contains("Timed out"), "{e}");
    }

    #[test]
    fn only_firewall_changes_get_the_long_timeout() {
        for cmd in ["set_port", "set_relay_server"] {
            assert_eq!(timeout_for(&json!({"cmd": cmd})), FIREWALL_TIMEOUT);
        }
        for cmd in ["status", "log", "set_password", "set_relay", "set_sas", "stop", ""] {
            assert_eq!(timeout_for(&json!({"cmd": cmd})), DEFAULT_TIMEOUT, "{cmd}");
        }
    }

    #[test]
    fn broken_config_is_reported_and_recovered_from_the_window() {
        let admin = Caller { admin: true, system: false, owner: false, pid: Some(1) };
        for req in [
            json!({"cmd": "set_password", "pw": "12345678", "lang": "en"}),
            json!({"cmd": "set_relay", "relay": "", "lang": "en"}),
            json!({"cmd": "set_relay_web", "on": false, "domain": "", "lang": "en"}),
            json!({"cmd": "set_enabled", "on": true, "lang": "en"}),
            json!({"cmd": "set_sas", "on": false, "lang": "en"}),
        ] {
            let (svc, dir) = fake_service(false, false, 0);
            let mut store = MemStore::new(None);
            let rl = Mutex::new(RateLimiter::default_sas());
            let mut call = |r: &Value| handle_with(&svc, r, admin, &mut store, &rl, Instant::now(), true, false, |_| Ok(()));
            assert!(call(&json!({"cmd": "status"}))["config_error"].is_null());
            std::fs::write(dir.join("config.json"), "{broken").unwrap();
            let st = call(&json!({"cmd": "status", "lang": "en"}));
            assert!(st["config_error"].as_str().unwrap().contains("damaged"), "{st}");
            assert!(call(&json!({"cmd": "status", "lang": "ko"}))["config_error"].as_str().unwrap().contains("깨져"));

            let r = call(&req);
            assert_eq!(r["ok"], true, "{r}");
            assert!(r["warning"].as_str().unwrap().contains("config.json.broken-"), "{r}");
            assert!(call(&json!({"cmd": "status"}))["config_error"].is_null());
            // 한 번 새로 시작한 뒤에는 경고가 없다
            let r = call(&req);
            assert_eq!((r["ok"].as_bool(), r.get("warning")), (Some(true), None), "{r}");
            let _ = std::fs::remove_dir_all(&dir);
        }
        // 보안 정책이 켜진 채면 원래 값 기록을 잃었다는 것도 알린다 (정책은 그대로). 임시 호스팅은 정책과 무관
        for (temporary, val, noted) in [(false, Some(1), true), (false, Some(3), true), (false, Some(2), false), (false, None, false), (true, Some(1), false)] {
            let (svc, dir) = fake_service(temporary, false, 0);
            std::fs::write(dir.join("config.json"), "{broken").unwrap();
            let mut store = MemStore::new(val);
            let req = json!({"cmd": "set_password", "pw": "12345678", "lang": "en"});
            let r = handle_with(&svc, &req, admin, &mut store, &Mutex::new(RateLimiter::default_sas()), Instant::now(), true, false, |_| Ok(()));
            let w = r["warning"].as_str().unwrap();
            assert_eq!(w.contains("SoftwareSASGeneration"), noted, "{temporary} {val:?} {w}");
            assert!(w.is_ascii() && store.val == val);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
