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
use std::sync::Arc;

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

/// 파이프 상대(클라이언트)가 관리자 계정인지
unsafe fn client_is_admin(h: HANDLE) -> bool {
    unsafe {
        if ImpersonateNamedPipeClient(h).is_err() {
            return false;
        }
        let mut t = HANDLE::default();
        let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut t).is_ok();
        let _ = RevertToSelf();
        ok && crate::user::token_is_admin(Token(t).0)
    }
}

fn client(h: HANDLE, svc: &Service) {
    use std::os::windows::io::FromRawHandle;
    let f = unsafe { std::fs::File::from_raw_handle(h.0) };
    let mut r = BufReader::new(&f);
    let mut w = &f;
    let mut admin: Option<bool> = None;
    // 상대 프로세스가 임시 서비스를 시작한 메인 창인지
    let owner = svc.owner.is_some() && {
        let mut pid = 0u32;
        unsafe { GetNamedPipeClientProcessId(h, &mut pid) }.is_ok() && Some(pid) == svc.owner
    };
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
        let is_admin = *admin.get_or_insert_with(|| unsafe { client_is_admin(h) });
        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
        let resp = handle(svc, &req, is_admin, owner);
        if writeln!(w, "{resp}").is_err() {
            break;
        }
        let _ = w.flush();
    }
}

fn err(msg: &str) -> Value {
    json!({"ok": false, "error": msg})
}

fn handle(svc: &Service, req: &Value, admin: bool, owner: bool) -> Value {
    // 요청한 메인 창의 화면 언어 (오류 문장을 그 언어로)
    let lang = Lang::from_code(req["lang"].as_str().unwrap_or("")).unwrap_or(Lang::Ko);
    let cmd = req["cmd"].as_str().unwrap_or("");
    if cmd != "status" && !admin && !owner {
        return err(lang.pick("관리자 계정에서만 할 수 있습니다", "Only an administrator account can do this"));
    }
    if svc.temporary && matches!(cmd, "set_enabled" | "set_autostart") {
        return err(lang.pick("임시 호스팅에서는 할 수 없습니다", "Not available while hosting temporarily"));
    }
    let dir = &svc.dir;
    match cmd {
        "status" => status(svc, admin || owner, lang),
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
            if let Err(e) = crate::config::update(dir, |v| {
                v.insert("enabled".into(), on.into());
            }) {
                return err(&e);
            }
            let _ = svc.tx.send(Ev::Enabled(on));
            json!({"ok": true})
        }
        "set_password" => {
            let pw = req["pw"].as_str().unwrap_or("");
            if pw.chars().count() < 8 {
                return err(lang.pick("비밀번호는 8자 이상이어야 합니다", "The password must be 8 or more characters"));
            }
            let hash = crate::config::hash_password(pw);
            if let Err(e) = crate::config::update(dir, |v| {
                v.insert("password_hash".into(), hash.into());
            }) {
                return err(&e);
            }
            // 호스트를 다시 시작: 새 비밀번호가 적용되고, 예전 비밀번호로 받은 로그인(토큰)도 모두 끝난다
            info!("접속 비밀번호를 바꿈 (제어 파이프)");
            let _ = svc.tx.send(Ev::Restart);
            json!({"ok": true})
        }
        "set_port" => {
            let Some(port) = req["port"].as_u64().filter(|p| (1024..=65535).contains(p)) else {
                return err(lang.pick("포트는 1024~65535 사이여야 합니다", "The port must be between 1024 and 65535"));
            };
            if let Err(e) = crate::config::update(dir, |v| {
                v.insert("port".into(), port.into());
            }) {
                return err(&e);
            }
            info!("포트를 {port}(으)로 바꿈 (제어 파이프)");
            let fw = std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| crate::install::firewall_set(port as u16, &exe));
            let _ = svc.tx.send(Ev::Restart);
            match fw {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": true, "warning": format!("{}: {e}", lang.pick("방화벽 규칙을 바꾸지 못함", "Couldn't update the firewall rule"))}),
            }
        }
        "restart" => {
            let _ = svc.tx.send(Ev::Restart);
            json!({"ok": true})
        }
        // 이 PC 호스트가 쓸 중계 서버 (연결 문자열, 빈 문자열이면 안 씀) → 호스트 다시 시작
        "set_relay" => {
            let s = req["relay"].as_str().unwrap_or("").trim().to_string();
            if !s.is_empty() {
                if let Err(e) = relay::RelayCfg::parse(&s) {
                    return err(&e.text(lang == Lang::Ko));
                }
            }
            if let Err(e) = crate::config::update(dir, |v| {
                if s.is_empty() {
                    v.remove("relay");
                } else {
                    v.insert("relay".into(), s.clone().into());
                }
            }) {
                return err(&e);
            }
            info!("중계 서버 설정을 바꿈 (제어 파이프): {}", if s.is_empty() { "안 씀".to_string() } else { relay::RelayCfg::parse(&s).map(|c| c.addr).unwrap_or_default() });
            let _ = svc.tx.send(Ev::Restart);
            json!({"ok": true})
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
            if let Err(e) = crate::config::update(dir, |v| {
                v.insert("relay_web".into(), on.into());
                if domain.is_empty() {
                    v.remove("relay_web_domain");
                } else {
                    v.insert("relay_web_domain".into(), domain.clone().into());
                }
            }) {
                return err(&e);
            }
            info!("휴대폰 브라우저 중계 접속: {} (제어 파이프){}", if on { "허용" } else { "안 받음" }, if domain.is_empty() { String::new() } else { format!(", 도메인 {domain}") });
            let _ = svc.tx.send(Ev::Restart);
            json!({"ok": true})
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
            if let Err(e) = r {
                return err(&e);
            }
            if server_changed {
                h.apply(if rs.enabled { relay::proto::decode_key(&rs.key).map(|k| (rs.port, k)) } else { None });
            }
            info!("중계 서버 {} (포트 {}, 외부 주소 {}, 제어 파이프)", if rs.enabled { "켬" } else { "끔" }, rs.port, rs.public);
            if relay_changed {
                let _ = svc.tx.send(Ev::Restart);
            }
            match fw {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": true, "warning": format!("{}: {e}", lang.pick("방화벽 규칙을 바꾸지 못함", "Couldn't update the firewall rule"))}),
            }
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

fn status(svc: &Service, admin: bool, lang: Lang) -> Value {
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

/// 메인 창에서: 서비스에 요청 하나 보내고 답을 받는다
pub fn request(req: &Value) -> Result<Value, String> {
    use std::os::windows::io::AsRawHandle;
    let f = std::fs::OpenOptions::new().read(true).write(true).open(PIPE).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            viewer::lang::t("호스트 서비스가 실행 중이 아닙니다", "The host service isn't running").to_string()
        } else {
            e.to_string()
        }
    })?;
    // 서비스(세션 0)가 만든 파이프인지 확인 — 일반 프로그램은 세션 0에서 돌 수 없다
    let mut sid = u32::MAX;
    unsafe { GetNamedPipeServerSessionId(HANDLE(f.as_raw_handle()), &mut sid) }.map_err(|e| e.to_string())?;
    if sid != 0 {
        return Err(viewer::lang::t("제어 파이프의 주인이 호스트 서비스가 아닙니다", "The control pipe isn't owned by the host service").into());
    }
    let mut w = &f;
    writeln!(w, "{req}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&f).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(line.trim()).map_err(|e| e.to_string())
}
