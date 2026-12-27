//! 뷰어 접속 하나 (WebSocket). 프로토콜은 파이썬 호스트(host/server.py Session)와 같다.
//!
//! 1. 첫 메시지 {"t":"auth","pw"|"token", "ach"?} → auth_ok {token, host, codecs, encoders, audio, wt, ach} 또는 auth_fail
//!    ("ach": 접속 기기가 소리 전용 연결을 열 수 있다고 하면 그 열쇠 — audio_channel 참고)
//! 2. 한 번에 뷰어 하나: 새로 접속하면 먼저 있던 뷰어에게 {"t":"kicked"}를 보내고 끊는다
//! 3. start(설정) → 영상 스레드 시작/설정 변경, ack → 받은 순번, ping → pong(호스트 시각), kf → 키 프레임
//! 4. 웹 뷰어가 UDP(WebTransport)로 붙으면 영상·소리는 그리로 (wt.rs), wt_off → 다시 이 연결로

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::audio::Route;
use crate::awake::Awake;
use crate::input::Cmd;
use crate::nets::Told;
use crate::pipe::{PipeError, PipeErrorKind};
use crate::server::WATCH_WAIT;
use crate::server::App;
use crate::stream::{self, Out, Settings, Shared};
use crate::sas::{CadCode, CadState};
use crate::util::now_ms;
use viewer::lang::Lang;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// 에이전트에서 제어 파이프로 상태를 묻거나 send_sas를 요청할 때의 제한 시간
const CAD_PIPE_TIMEOUT: Duration = Duration::from_secs(2);
/// Ctrl+Alt+Del을 보내기 전에 눌린 키를 다 뗄 때까지 기다리는 시간 (이 안에 못 떼면 보내지 않는다)
const KEY_RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
/// 로그인 응답 `auth_ok`에 실어 줄 깨우기 카드 최대 수 (유선 먼저)
const MAX_WOL_ENTRIES: usize = 4;
/// 깨우기 카드 목록 캐시 유효 시간 (만료되면 로그인 응답은 바로 보내고 뒤에서 갱신)
const WOL_CACHE_TTL: Duration = Duration::from_secs(60);
/// 접속해 있는 동안 이 PC의 주소가 바뀌었는지 보는 간격
const ROUTES_POLL: Duration = Duration::from_millis(if cfg!(any(test, feature = "test-gpu")) { 200 } else { 5000 });
/// 마지막으로 확인한 원격 Ctrl+Alt+Del 상태 (로그인 응답 auth_ok가 파이프 때문에 늦어지지 않게 캐시)
static CAD_CACHE: OnceLock<Mutex<Option<CadState>>> = OnceLock::new();
/// 마지막으로 확인한 이 PC의 깨우기(WoL)용 네트워크 카드 목록 (로그인 응답 auth_ok 지연 방지)
type WolCache = Arc<Mutex<Option<(std::time::Instant, Vec<crate::addrs::WolAdapter>)>>>;
static WOL_CACHE: OnceLock<WolCache> = OnceLock::new();

fn cad_cache() -> &'static Mutex<Option<CadState>> {
    CAD_CACHE.get_or_init(|| Mutex::new(None))
}

fn wol_cache() -> &'static WolCache {
    WOL_CACHE.get_or_init(|| Arc::new(Mutex::new(None)))
}

fn refresh_wol_cache_with<F>(cache: &WolCache, fetch: F) -> Vec<crate::addrs::WolAdapter>
where
    F: FnOnce() -> Vec<crate::addrs::WolAdapter>,
{
    let list = fetch();
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), list.clone()));
    list
}

fn refresh_wol_cache() -> Vec<crate::addrs::WolAdapter> {
    refresh_wol_cache_with(wol_cache(), crate::addrs::wol_adapters_to_tell)
}

/// 사설 LAN 깨우기용 목록을 JSON으로 만든다: 유선 먼저, 중복 제거, 최대 4개, 어댑터 이름은 제외
fn wol_json_from(adapters: &[crate::addrs::WolAdapter]) -> Vec<Value> {
    let mut list: Vec<crate::addrs::WolAdapter> = adapters
        .iter()
        .filter(|a| crate::wol::lan_broadcast(a.ip, a.prefix).is_some())
        .cloned()
        .collect();
    crate::addrs::sort_wol_adapters(&mut list);
    list.into_iter()
        .take(MAX_WOL_ENTRIES)
        .map(|a| {
            json!({
                "mac": a.mac.to_string(),
                "ip": a.ip.to_string(),
                "prefix": a.prefix,
                "kind": a.kind.as_str(),
            })
        })
        .collect()
}

/// 비어 있으면 `auth_ok`에서 `wol` 칸 자체를 뺀다
fn attach_wol(auth_ok: &mut Value, wol: Vec<Value>) {
    if !wol.is_empty() {
        auth_ok["wol"] = Value::Array(wol);
    }
}

/// 로그인 실패 응답 (민감 정보·`wol`은 절대 넣지 않는다)
fn auth_fail_json(reason: &str) -> Value {
    json!({"t": "auth_fail", "reason": reason})
}

/// 로그인 응답에 실을 깨우기 목록: 캐시가 있으면 즉시 돌려주고, 오래됐으면 뒤에서 새로 읽는다.
/// 캐시가 비어 있으면 최대 100ms만 기다려 로그인 응답이 늦어지지 않게 한다.
async fn wol_for_auth_ok_with<F>(cache: &WolCache, ttl: Duration, fetch: F) -> Vec<Value>
where
    F: FnOnce() -> Vec<crate::addrs::WolAdapter> + Send + 'static,
{
    let cached = cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some((at, list)) = cached {
        if at.elapsed() >= ttl {
            let bg_cache = Arc::clone(cache);
            let _ = tokio::task::spawn_blocking(move || refresh_wol_cache_with(&bg_cache, fetch));
        }
        return wol_json_from(&list);
    }
    let cold_cache = Arc::clone(cache);
    match tokio::time::timeout(
        Duration::from_millis(100),
        tokio::task::spawn_blocking(move || refresh_wol_cache_with(&cold_cache, fetch)),
    )
    .await
    {
        Ok(Ok(list)) => wol_json_from(&list),
        _ => Vec::new(),
    }
}

async fn wol_for_auth_ok() -> Vec<Value> {
    wol_for_auth_ok_with(wol_cache(), WOL_CACHE_TTL, crate::addrs::wol_adapters_to_tell).await
}

fn get_cached_cad() -> Option<CadState> {
    *cad_cache().lock().unwrap_or_else(|e| e.into_inner())
}

/// 확인한 상태를 기억한다. 이번에 확인하지 못했다고(`Unknown`) 전에 확인한 것을 지우지는 않는다
fn remember_cad(cache: &mut Option<CadState>, st: CadState) {
    if st.code != CadCode::Unknown || cache.is_none() {
        *cache = Some(st);
    }
}

fn set_cached_cad(st: CadState) {
    remember_cad(&mut cad_cache().lock().unwrap_or_else(|e| e.into_inner()), st);
}

/// 서비스에 상태를 물은 결과 → 원격 Ctrl+Alt+Del 상태. 서비스가 없는 것과 제때 답하지 않은 것을 구분한다
fn cad_state_from_reply(r: &Result<Value, PipeError>, local_home: bool) -> CadState {
    match r {
        Ok(v) => crate::sas::cad_state_from_status(true, Some(v), local_home),
        Err(e) if e.kind == PipeErrorKind::NoService => CadState { code: CadCode::NoService, home: local_home },
        Err(_) => CadState { code: CadCode::Unknown, home: local_home },
    }
}

/// 에이전트 시작 직후 한 번, 별도 스레드에서 서비스 상태와 깨우기 카드 목록을 미리 읽어 `auth_ok`가 늦어지지 않게 한다.
pub fn warm_cad_cache() {
    let _ = std::thread::Builder::new().name("wol-warm".into()).spawn(|| {
        let _ = refresh_wol_cache();
    });
    let local_home = crate::sas::is_windows_home();
    if !crate::user::is_system() {
        set_cached_cad(CadState { code: CadCode::NoService, home: local_home });
        return;
    }
    let _ = std::thread::Builder::new().name("cad-warm".into()).spawn(move || {
        let resp = crate::pipe::request_timeout(&json!({"cmd": "status", "lang": "ko"}), Duration::from_secs(1));
        set_cached_cad(cad_state_from_reply(&resp, local_home));
    });
}

/// 로그인 응답(`auth_ok`)에 바로 실어 줄 상태 — 파이프를 부르지 않아 지연이 0이다.
/// 아직 확인한 적이 없으면 짐작하지 않고 `unknown`을 보내고, 확인되는 대로 `cad_status`로 알린다.
fn initial_cad_state() -> CadState {
    let local_home = crate::sas::is_windows_home();
    if !crate::user::is_system() {
        return CadState { code: CadCode::NoService, home: local_home };
    }
    if let Some(st) = get_cached_cad() {
        return st;
    }
    let code = if crate::sas::sas_dll_available() { CadCode::Unknown } else { CadCode::NoDll };
    CadState { code, home: local_home }
}

/// 로그인 전에는 `auth` 외의 어떤 메시지(`cad` 포함)도 받지 않는다
fn first_is_auth(v: &Value) -> bool {
    v["t"].as_str() == Some("auth")
}

/// 지금 이 세션이 조작 권한을 가진 활성 접속인지 (입력 권한 규칙과 동일)
fn is_active_controller(app: &App, session_id: u64, shared: &Shared) -> bool {
    !shared.closed.load(Ordering::Relaxed) && app.active.lock().unwrap().as_ref().map(|h| h.id) == Some(session_id)
}

/// 접속해 있는 동안 이 PC에 닿는 길이 바뀌면(와이파이 변경, Tailscale 켜짐, 중계에 등록됨) 목록을 다시 보낸다.
/// 바뀌는 도중의 목록은 보내지 않게 두 번 잇달아 같을 때만 보내고, 빈 목록은 보내지 않는다. 예전 보기는 이 메시지를 무시한다
async fn watch_routes(app: Arc<App>, out: UnboundedSender<Out>, first: Told, public: Arc<Mutex<HashSet<String>>>) {
    let (mut sent, mut last) = (first.clone(), first);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(ROUTES_POLL) => {}
            _ = app.routes_changed.notified() => {
                last = crate::server::told(&app, WATCH_WAIT).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        let now = crate::server::told(&app, WATCH_WAIT).await;
        if now == last && now != sent && !now.routes.is_empty() {
            info!("이 PC에 닿는 길이 바뀜: {}개를 다시 알림", now.routes.len());
            public.lock().unwrap().extend(now.public.iter().cloned());
            let mut v = json!({"t": "routes"});
            now.put(&mut v);
            if out.send(Out::Json(v.to_string())).is_err() {
                return;
            }
            sent = now.clone();
        }
        last = now;
    }
}

/// 진행 중인 `cad` 요청 표시를 작업이 끝날 때 반드시 내린다
struct FlagGuard(Arc<AtomicBool>);
impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 원격 Ctrl+Alt+Del 요청 몸통 (시험에서 가짜 파이프·가짜 키 해제 훅으로 검증 가능)
/// - `can_control`: 지금 조작 권한이 있는지. 상태 확인과 키 떼기에 시간이 걸리므로 보내기 바로 앞에서 다시 묻는다
/// - `release_keys`: 눌린 키를 모두 떼고, 뗀 것을 확인했으면 true
fn execute_cad<C, F, R>(
    is_system: bool,
    can_control: C,
    lang: Lang,
    local_home: bool,
    mut release_keys: R,
    mut pipe_call: F,
) -> (Value, Option<CadState>)
where
    C: Fn() -> bool,
    F: FnMut(Value) -> Result<Value, PipeError>,
    R: FnMut() -> bool,
{
    let refuse = |st: CadState, reason: &str, msg: String| {
        json!({"t": "cad_result", "ok": false, "cad": st.code.as_str(), "reason": reason, "home": st.home, "msg": msg})
    };
    let denied = || {
        lang.pick(
            "조작 권한이 없는 접속이라 Ctrl+Alt+Del을 보낼 수 없습니다.",
            "This connection does not have control permission to send Ctrl+Alt+Del.",
        )
        .to_string()
    };
    if !can_control() {
        return (refuse(CadState { code: CadCode::NoService, home: local_home }, "denied", denied()), None);
    }
    if !is_system {
        let st = CadState { code: CadCode::NoService, home: local_home };
        return (refuse(st, st.code.as_str(), st.deny_message(lang)), Some(st));
    }
    let st_resp = pipe_call(json!({"cmd": "status", "lang": lang.code()}));
    let live = cad_state_from_reply(&st_resp, local_home);
    if live.code != CadCode::Ok {
        let (reason, msg) = match st_resp {
            Err(e) if live.code == CadCode::NoService => ("error", e.msg),
            Err(e) => {
                warn!("원격 Ctrl+Alt+Del: 서비스 상태를 확인하지 못함 ({e})");
                ("error", live.deny_message(lang))
            }
            Ok(_) => (live.code.as_str(), live.deny_message(lang)),
        };
        return (refuse(live, reason, msg), Some(live));
    }
    // 보안 화면 전환 후 키가 눌린 채 남지 않도록 반드시 SendSAS 요청 전에 모두 뗀다.
    // 뗀 것을 확인하지 못했으면 보내지 않는다: Ctrl·Alt가 눌린 채 보안 화면으로 넘어가면 원격 PC에서 풀 방법이 없다
    if !release_keys() {
        let msg = lang.pick(
            "원격 PC가 바빠 눌린 키를 떼지 못해서 Ctrl+Alt+Del을 보내지 않았습니다. 잠시 뒤 다시 눌러 주세요.",
            "The remote PC was busy and couldn't release the held keys, so Ctrl+Alt+Del was not sent. Try again in a moment.",
        );
        return (refuse(live, "keys_held", msg.to_string()), Some(live));
    }
    // 여기까지 오는 동안 접속이 끝났거나 다른 접속이 조작을 넘겨받았으면 보내지 않는다
    if !can_control() {
        return (refuse(live, "denied", denied()), Some(live));
    }
    match pipe_call(json!({"cmd": "send_sas", "lang": lang.code()})) {
        Ok(v) if v["ok"].as_bool() == Some(true) => (
            json!({
                "t": "cad_result",
                "ok": true,
                "cad": "ok",
                "home": live.home,
                "msg": live.requested_message(lang),
            }),
            Some(live),
        ),
        Ok(v) => {
            let reason = v["code"].as_str().unwrap_or("error");
            let cad = CadCode::from_error_code(reason).unwrap_or(live.code);
            let updated = CadState { code: cad, home: live.home };
            let msg = v["error"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| updated.deny_message(lang));
            (refuse(updated, reason, msg), Some(updated))
        }
        // 요청은 전달됐는데 답이 없음 → 이미 보냈을 수도 있다. 되는지 여부(cad)는 바로 앞에서 확인한 그대로 둔다
        Err(e) if e.kind == PipeErrorKind::NoReply => {
            warn!("원격 Ctrl+Alt+Del: 보내기 요청의 답을 받지 못함 ({e})");
            let msg = lang.pick(
                "Ctrl+Alt+Del을 요청했지만 원격 PC가 제때 답하지 않았습니다. 이미 보냈을 수도 있으니 화면을 확인하고, 그대로면 다시 눌러 주세요.",
                "Ctrl+Alt+Del was requested, but the remote PC didn't answer in time. It may already have been sent, so check the screen and try again if nothing changed.",
            );
            (refuse(live, "maybe_sent", msg.to_string()), Some(live))
        }
        Err(e) => {
            let updated = cad_state_from_reply(&Err(e.clone()), live.home);
            (refuse(updated, "error", e.msg), Some(updated))
        }
    }
}

/// 눌린 키를 모두 떼고, 입력 스레드가 실제로 다 뗐는지 기다려 확인한다. 접속이 끝나 입력 스레드가 없으면 false
fn release_all_keys(input: &Mutex<Option<crate::input::InputThread>>, timeout: Duration) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    {
        // (기다리는 동안 다른 입력이 막히지 않게 잠금은 보낼 때만 잡는다)
        let g = input.lock().unwrap();
        let Some(inp) = g.as_ref() else { return false };
        inp.send(Cmd::ReleaseAll);
        inp.send(Cmd::Run(Box::new(move || {
            let _ = tx.send(());
        })));
    }
    rx.recv_timeout(timeout).is_ok()
}

/// 다른 접속이 이 세션을 내보낼 때 쓰는 손잡이
#[derive(Clone)]
pub struct Handle {
    pub id: u64,
    pub ip: IpAddr,
    /// 접속 시각 (유닉스 초)
    pub since: u64,
    out: UnboundedSender<Out>,
    shared: Arc<Shared>,
    /// 소리를 보낼 길 (소리 전용 연결이 여기에 붙는다)
    pub audio: Arc<Route>,
    /// 웹 뷰어의 UDP 길 (WebTransport 연결이 티켓으로 여기에 붙는다)
    pub wt: Arc<crate::wt::Slot>,
    /// 보는 동안 이 PC의 화면을 켜 둔다
    awake: Arc<Awake>,
}

impl Handle {
    pub fn send_json(&self, v: Value) {
        let _ = self.out.send(Out::Json(v.to_string()));
    }

    pub fn kick(&self) {
        let _ = self.out.send(Out::Json(json!({"t": "kicked"}).to_string()));
        let _ = self.out.send(Out::Close);
        self.shared.closed.store(true, Ordering::Relaxed);
        self.awake.release();
    }
}

/// 상태 표시용 영상 정보: 여러 모니터를 따로 보내면(m이 있음) 모니터마다 기억해 두고 번호가 가장 작은 것을 돌려준다.
/// 한 대만 보내면 온 그대로 (그때까지 기억한 것은 지운다)
fn first_video(videos: &mut std::collections::BTreeMap<u64, String>, s: &str) -> String {
    let m = serde_json::from_str::<Value>(s).ok().and_then(|v| v["m"].as_u64());
    match m {
        None => {
            videos.clear();
            s.to_string()
        }
        Some(m) => {
            videos.insert(m, s.to_string());
            videos.values().next().unwrap().clone()
        }
    }
}

/// 여러 대 보기에서 모르거나 아직 준비되지 않은 모니터로 간 `mm`을 버린 뒤,
/// 다른 모니터의 옛 자리에 클릭·휠이 들어가지 않게 막는다.
#[derive(Default)]
struct MouseGate {
    /// `m`이 붙은 `mm`이 버려져 지금 포인터 자리를 모르는 상태
    lost: bool,
    /// 실제로 입력 스레드에 내려보내 현재 눌려 있는 단추 (놓을 때 반드시 통과)
    down: std::collections::HashSet<i32>,
    /// `lost` 때문에 버린 `md` (짝이 되는 `mu`도 보내지 않는다)
    dropped: std::collections::HashSet<i32>,
}

impl MouseGate {
    fn on_mm(&mut self, has_m: bool, ok: bool) -> bool {
        if ok {
            self.lost = false;
            true
        } else {
            if has_m {
                self.lost = true;
            }
            false
        }
    }

    fn on_mr(&mut self) {
        self.lost = false;
    }

    fn on_button(&mut self, b: i32, down: bool) -> bool {
        if down {
            if self.lost {
                if !self.down.contains(&b) {
                    self.dropped.insert(b);
                }
                false
            } else {
                self.dropped.remove(&b);
                self.down.insert(b);
                true
            }
        } else if self.down.remove(&b) {
            true
        } else if self.dropped.remove(&b) {
            false
        } else {
            !self.lost
        }
    }

    fn on_wheel(&self) -> bool {
        !self.lost
    }

    fn on_release_all(&mut self) {
        self.down.clear();
        self.dropped.clear();
    }
}

/// 거절 메시지가 뷰어에 확실히 닿게 닫는다: 닫기 프레임을 보내고, 뷰어가 이미 보낸 것(ping 등)을 읽어 버린다.
/// 안 읽은 데이터가 남은 채 소켓을 닫으면 Windows가 연결을 리셋해서, 뷰어가 auth_fail을 못 받고
/// '연결 끊김'으로 여겨 자동으로 다시 붙는다.
pub(crate) async fn close_gracefully(
    mut tx: futures_util::stream::SplitSink<WebSocket, Message>,
    mut rx: futures_util::stream::SplitStream<WebSocket>,
) {
    let _ = tx.send(Message::Close(None)).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(m)) = rx.next().await {
            if matches!(m, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// direct: 이 PC의 포트로 바로 들어온 연결 (UDP 길을 알려 줄 수 있음)
pub async fn run(sock: WebSocket, ip: IpAddr, app: Arc<App>, direct: bool) {
    let (mut tx, mut rx) = sock.split();
    // --- 로그인 ---
    let first = match tokio::time::timeout(Duration::from_secs(15), rx.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(t.as_str()).unwrap_or(Value::Null),
        _ => return,
    };
    if !first_is_auth(&first) {
        return;
    }
    // 뷰어의 화면 언어 (오류 문장을 그 언어로 보낸다, 예전 뷰어는 보내지 않음 → 한국어)
    let lang = Lang::from_code(first["lang"].as_str().unwrap_or("")).unwrap_or(Lang::Ko);
    let ip_s = ip.to_string();
    let fail = |reason: &str| Message::Text(auth_fail_json(reason).to_string().into());
    if app.auth.lock().unwrap().locked(&ip_s) {
        let _ = tx.send(fail("locked")).await;
        close_gracefully(tx, rx).await;
        return;
    }
    let token_in = first["token"].as_str().unwrap_or("").to_string();
    let token = if app.auth.lock().unwrap().token_ok(&token_in) {
        token_in
    } else {
        let pw = first["pw"].as_str().unwrap_or("").to_string();
        let tried_pw = !pw.is_empty();
        let hash = app.cfg.password_hash.clone();
        let ok = tried_pw
            && tokio::task::spawn_blocking(move || crate::config::verify_password(&pw, hash.as_deref()))
                .await
                .unwrap_or(false);
        if !ok {
            // 틀린 비밀번호만 센다. 저장해 둔 토큰이 만료된 것(7일 지남, 비밀번호 바뀜 등)은 '다시 로그인하세요'일 뿐
            // (파이썬 호스트와 같음 — 이것까지 세면 뷰어가 자동으로 다시 붙는 동안 잠겨 버린다)
            if tried_pw {
                app.auth.lock().unwrap().failed(&ip_s);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let _ = tx.send(fail("bad")).await;
            close_gracefully(tx, rx).await;
            return;
        }
        app.auth.lock().unwrap().issue(&ip_s)
    };

    // --- 세션 시작 (먼저 있던 뷰어는 내보냄) ---
    let (out_tx, mut out_rx) = unbounded_channel::<Out>();
    let shared = Arc::new(Shared::default());
    shared.en.store(lang == Lang::En, Ordering::Relaxed);
    // 소리 전용 연결: 접속 기기가 열 수 있다고 하면(들락 원격 화면 창) 열쇠를 준다. 웹 뷰어·예전 뷰어는 같은 연결로
    let wt_slot = Arc::new(crate::wt::Slot::new(shared.clone()));
    let route = Arc::new(Route::new(out_tx.clone(), app.audio && first["ach"].as_bool() == Some(true), wt_slot.clone()));
    let me = Handle {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        ip,
        since: crate::server::unix_now(),
        out: out_tx.clone(),
        shared: shared.clone(),
        audio: route.clone(),
        wt: wt_slot.clone(),
        awake: Awake::new(app.power.clone()),
    };
    let screen_on = crate::awake::Guard(me.awake.clone());
    *app.live.lock().unwrap() = Value::Null;
    if let Some(old) = app.active.lock().unwrap().replace(me.clone()) {
        info!("새 접속({ip}) — 기존 접속({}) 종료", old.ip);
        old.kick();
    }
    info!("접속: {ip}");
    // (목록이 이것과 달라지면 영상 스레드가 codecs로 알린다)
    let (c, codecs_no) = app.codecs.get();
    shared.codecs_no.store(codecs_no, Ordering::Relaxed);
    // 웹 뷰어의 UDP 길 (같은 네트워크·Tailscale로 바로 들어온 접속에만)
    let wt = match &app.wt {
        Some(w) if direct => json!({"port": w.port, "hash": w.hash(), "ticket": wt_slot.ticket()}),
        _ => Value::Null,
    };
    let initial_cad = initial_cad_state();
    let wol = wol_for_auth_ok().await;
    let mut auth_ok = json!({
        "t": "auth_ok", "token": token, "host": app.hostname,
        "codecs": c.to_json(),
        "encoders": c.h264, "audio": app.audio, "wt": wt,
        "ach": if route.expect { json!(route.key) } else { Value::Null },
        "cad": initial_cad.code.as_str(), "cad_home": initial_cad.home,
        // 모니터 여러 대를 따로 보낼 수 있음 (start의 streams)
        "multi": true,
        // 다른 PC를 대신 깨워 줄 수 있음 (/wake)
        "wake": true,
    });
    attach_wol(&mut auth_ok, wol);
    let told = crate::server::told(&app, crate::server::LOGIN_WAIT).await;
    told.put(&mut auth_ok);
    // 중계 서버가 정해져 있는지만 (주소나 연결 문자열은 알리지 않는다)
    auth_ok["relay_set"] = app.relay_set.load(Ordering::Acquire).into();
    let _ = out_tx.send(Out::Json(auth_ok.to_string()));
    // 이 접속에 공용이라고 알린 네트워크들 (이것만 허용할 수 있다)
    let public = Arc::new(Mutex::new(told.public.iter().cloned().collect::<HashSet<_>>()));
    let watch = tokio::spawn(watch_routes(app.clone(), out_tx.clone(), told, public.clone()));
    let mut allowing: Option<tokio::task::JoinHandle<()>> = None;
    let mut giving: Option<tokio::task::JoinHandle<()>> = None;
    // auth_ok는 즉시 보내고, 실제 서비스 상태는 별도 작업으로 다시 확인해 바뀌었으면 cad_status로 알린다
    if crate::user::is_system() {
        let app_c = app.clone();
        let sh_c = shared.clone();
        let out_c = out_tx.clone();
        let my_id_c = me.id;
        tokio::spawn(async move {
            let local_home = crate::sas::is_windows_home();
            let resp = tokio::task::spawn_blocking(move || {
                crate::pipe::request_timeout(&json!({"cmd": "status", "lang": lang.code()}), CAD_PIPE_TIMEOUT)
            })
            .await;
            let Ok(resp) = resp else { return };
            let live = cad_state_from_reply(&resp, local_home);
            set_cached_cad(live);
            // (이번에도 확인하지 못했으면 새로 알릴 것이 없다 — 누를 때 다시 확인한다)
            if live.code != CadCode::Unknown && live != initial_cad && is_active_controller(&app_c, my_id_c, &sh_c) {
                let _ = out_c.send(Out::Json(
                    json!({"t": "cad_status", "cad": live.code.as_str(), "home": live.home}).to_string(),
                ));
            }
        });
    }

    // 보내기: 영상·제어 메시지를 하나씩 (WebSocket 쓰기는 한 곳에서만)
    let app_w = app.clone();
    let my_id = me.id;
    let wt_w = wt_slot.clone();
    // 여러 모니터를 따로 보낼 때 모니터마다의 영상 정보 (상태 표시용). start를 다시 받으면 비운다 — 남은 모니터들이 다시 알린다
    let videos = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    let videos_w = videos.clone();
    let writer = tokio::spawn(async move {
        while let Some(o) = out_rx.recv().await {
            let r = match o {
                Out::Json(s) => {
                    // 영상 정보·통계는 상태 표시용으로 기억해 둔다 (이 접속이 지금 접속일 때만)
                    let kind = if s.contains(r#""t":"hstat""#) {
                        Some("hstat")
                    } else if s.contains(r#""t":"video""#) {
                        Some("video")
                    } else {
                        None
                    };
                    if let Some(k) = kind {
                        // 모니터를 여러 대 보내면 영상 정보는 번호가 가장 작은 모니터의 것을 보여 준다 (마지막에 온 것이 덮어쓰지 않게)
                        let s = if k == "video" { first_video(&mut videos_w.lock().unwrap(), &s) } else { s.clone() };
                        if app_w.active.lock().unwrap().as_ref().map(|h| h.id) == Some(my_id) {
                            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                                let mut live = app_w.live.lock().unwrap();
                                if !live.is_object() {
                                    *live = json!({});
                                }
                                live[k] = v;
                            }
                        }
                    }
                    tx.send(Message::Text(s.into())).await
                }
                // 영상 프레임은 UDP 길이 붙어 있으면 그리로
                Out::Bin(b) if crate::wt::is_video(&b) => match wt_w.send_frame(b) {
                    Ok(()) => Ok(()),
                    Err(b) => tx.send(Message::Binary(b.into())).await,
                },
                Out::Bin(b) => tx.send(Message::Binary(b.into())).await,
                Out::Close => {
                    let _ = tx.close().await;
                    break;
                }
            };
            if r.is_err() {
                break;
            }
        }
    });

    // 받기
    let input = Arc::new(Mutex::new(Some(crate::input::InputThread::start())));
    let send_input = |cmd: Cmd| {
        if let Some(inp) = input.lock().unwrap().as_ref() {
            inp.send(cmd);
        }
    };
    let cad_busy = Arc::new(AtomicBool::new(false));
    // 이 접속에서 해상도를 바꾼 모니터 (끊을 때 되돌린다)
    let mut changed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stream_thread: Option<std::thread::JoinHandle<()>> = None;
    let mut audio: Option<crate::audio::AudioStreamer> = None;
    // 뷰어 클립보드의 파일을 받은 폴더 (clipup_begin → clipup_done)
    let mut clip_root: Option<std::path::PathBuf> = None;
    let mut settings: Option<Settings> = None;
    let mut mouse = MouseGate::default();
    while let Some(Ok(msg)) = rx.next().await {
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
        me.awake.heard();
        let Message::Text(t) = msg else {
            if matches!(msg, Message::Close(_)) {
                break;
            }
            continue;
        };
        let Ok(m) = serde_json::from_str::<Value>(t.as_str()) else { continue };
        match m["t"].as_str().unwrap_or("") {
            "ack" => {
                let s = m["s"].as_u64().unwrap_or(0) as u32;
                // "r": 뷰어가 그 프레임을 받은 시각 (뷰어 쪽 ms) — 화질 조절이 한 방향 지연으로 쓴다 (예전 뷰어는 없음)
                if let Some(r) = m["r"].as_f64() {
                    shared.note_ack_time(s, r);
                }
                shared.acked.fetch_max(s, Ordering::Relaxed);
            }
            "ping" => {
                let _ = out_tx.send(Out::Json(json!({"t": "pong", "c": m["c"], "h": now_ms()}).to_string()));
            }
            // m: 여러 모니터를 따로 받을 때 어느 모니터인지 (없으면 모두)
            "kf" => shared.want_key(&m["m"]),
            // 웹 뷰어가 UDP를 그만 씀 (TCP로 바꿈·UDP가 멈춤) → 바로 이 연결로 보낸다
            "wt_off" => {
                if wt_slot.on() {
                    info!("웹 뷰어가 UDP를 그만 씀 → WebSocket으로");
                }
                wt_slot.close();
            }
            // 코덱 비교: 영상 스레드가 지금 화면으로 해 본다 (영상을 시작하기 전이면 바로 실패로 답함)
            "bench" => {
                if stream_thread.is_some() {
                    shared.bench.store(true, Ordering::Relaxed);
                } else {
                    let e = lang.pick("아직 화면을 받지 못했습니다", "No screen received yet");
                    let _ = out_tx.send(Out::Json(json!({"t": "bench_end", "error": e}).to_string()));
                }
            }
            // 입력 (입력 스레드가 입력 데스크톱을 따라가며 넣는다)
            "mm" => {
                // (여러 모니터를 따로 받으면 m의 모니터 안에서의 자리. 모르는 번호나 아직 준비되지 않은 모니터면 버린다)
                let rect = shared.mon(&m["m"]).map(|x| *x.rect.lock().unwrap()).unwrap_or_default();
                if mouse.on_mm(!m["m"].is_null(), rect.2 > 0) {
                    send_input(Cmd::MoveAbs(rect, m["x"].as_f64().unwrap_or(0.0), m["y"].as_f64().unwrap_or(0.0)));
                }
            }
            "mr" => {
                mouse.on_mr();
                send_input(Cmd::MoveRel(m["dx"].as_i64().unwrap_or(0) as i32, m["dy"].as_i64().unwrap_or(0) as i32));
            }
            "md" | "mu" => {
                let b = m["b"].as_i64().unwrap_or(-1) as i32;
                let down = m["t"] == "md";
                if mouse.on_button(b, down) {
                    send_input(Cmd::Button(b, down));
                }
            }
            "wh" => {
                if mouse.on_wheel() {
                    send_input(Cmd::Wheel(m["dx"].as_i64().unwrap_or(0) as i32, m["dy"].as_i64().unwrap_or(0) as i32));
                }
            }
            "kd" | "ku" => {
                if let Some(c) = m["c"].as_str() {
                    send_input(Cmd::Key(c.to_string(), m["t"] == "kd"));
                }
            }
            "combo" => {
                let keys: Vec<String> =
                    m["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(String::from)).take(6).collect();
                send_input(Cmd::Combo(keys));
            }
            "type" => send_input(Cmd::Type(m["text"].as_str().unwrap_or("").chars().take(10000).collect())),
            "rel" => {
                mouse.on_release_all();
                send_input(Cmd::ReleaseAll);
            }
            // 뷰어에서 복사한 글자 → 호스트 클립보드 (로그에는 글자 수만)
            "clip" => {
                let text = m["text"].as_str().unwrap_or("").to_string();
                let n = text.chars().count();
                app.echo_text.put(text.clone());
                if app.clipboard.set_text(text).await {
                    info!("클립보드: 뷰어 → 호스트 {n}자");
                } else {
                    warn!("클립보드: 뷰어에서 {n}자 받았지만 호스트 클립보드에 넣지 못함");
                }
            }
            // 파일 창·클립보드 파일
            t @ ("ls" | "dl" | "ul" | "clipup_begin" | "clipup_done") => {
                let t = t.to_string();
                let r = handle_files(&t, &m, &app, me.id, &mut clip_root, lang).await;
                let v = r.unwrap_or_else(|e| json!({"t": t, "id": m["id"], "path": m["path"], "error": e.chars().take(200).collect::<String>()}));
                let _ = out_tx.send(Out::Json(v.to_string()));
            }
            // 해상도 목록 / 바꾸기({w,h}) / 되돌리기({reset}) — 입력 스레드에서 실행하고 결과를 보낸다
            "modes" | "set_mode" => {
                let mon = shared.mon(&m["m"]);
                let (idx, dev) = mon.as_ref().map(|x| x.monitor.lock().unwrap().clone()).unwrap_or_default();
                if dev.is_empty() {
                    continue;
                }
                let (tx_r, rx_r) = tokio::sync::oneshot::channel();
                let (set, reset) = (m["t"] == "set_mode", m["reset"].as_bool() == Some(true));
                let (w, h) = (m["w"].as_u64().unwrap_or(0) as u32, m["h"].as_u64().unwrap_or(0) as u32);
                let was_changed = changed.contains(&dev);
                let d = dev.clone();
                send_input(Cmd::Run(Box::new(move || {
                    let r = (|| {
                        if set {
                            if reset {
                                if was_changed {
                                    crate::display::restore(&d);
                                }
                            } else {
                                crate::display::set_mode(&d, w, h, lang)?;
                            }
                        }
                        crate::display::modes(&d, lang)
                    })();
                    let _ = tx_r.send(r);
                })));
                match rx_r.await {
                    Ok(Ok(mut v)) => {
                        if set {
                            if reset {
                                changed.remove(&dev);
                            } else {
                                changed.insert(dev.clone());
                            }
                            shared.want_key(&m["m"]);
                        }
                        v["t"] = json!("modes");
                        v["monitor"] = json!(idx);
                        if let Some(n) = mon.and_then(|x| x.m()) {
                            v["m"] = json!(n);
                        }
                        v["changed"] = json!(changed.contains(&dev));
                        let _ = out_tx.send(Out::Json(v.to_string()));
                    }
                    Ok(Err(e)) => {
                        let _ = out_tx.send(Out::Json(json!({"t": "error", "msg": e}).to_string()));
                    }
                    Err(_) => {}
                }
            }
            "lock" => {
                // 화면 잠금 (Win+L은 뷰어 기기가 먼저 가져가므로 메뉴로 보낸다). 시스템 모드는 사용자 권한으로.
                if let Err(e) = crate::user::lock_screen() {
                    warn!("{e}");
                    let msg = lang.pick("화면을 잠그지 못했습니다", "Couldn't lock the screen");
                    let _ = out_tx.send(Out::Json(json!({"t": "error", "msg": msg}).to_string()));
                }
            }
            "cad" => {
                // 원격 Ctrl+Alt+Del: 화면·입력 처리를 막지 않도록 별도 작업으로 돌리고, 매번 서비스에 다시 확인한다.
                if !is_active_controller(&app, me.id, &shared) {
                    let cur = get_cached_cad().unwrap_or(initial_cad);
                    let (v, _) = execute_cad(crate::user::is_system(), || false, lang, cur.home, || false, |_| unreachable!());
                    let _ = out_tx.send(Out::Json(v.to_string()));
                    continue;
                }
                if cad_busy.swap(true, Ordering::AcqRel) {
                    let cur = get_cached_cad().unwrap_or(initial_cad);
                    let _ = out_tx.send(Out::Json(
                        json!({
                            "t": "cad_result",
                            "ok": false,
                            "cad": cur.code.as_str(),
                            "reason": "rate_limit",
                            "home": cur.home,
                            "msg": lang.pick("이전 Ctrl+Alt+Del 요청을 처리 중입니다.", "A previous Ctrl+Alt+Del request is still in progress."),
                        })
                        .to_string(),
                    ));
                    continue;
                }
                let app_c = app.clone();
                let sh_c = shared.clone();
                let out_c = out_tx.clone();
                let input_c = input.clone();
                let guard_flag = cad_busy.clone();
                let is_sys = crate::user::is_system();
                tokio::spawn(async move {
                    let _busy = FlagGuard(guard_flag);
                    let local_home = crate::sas::is_windows_home();
                    let (app_b, sh_b) = (app_c.clone(), sh_c.clone());
                    let (v, updated) = tokio::task::spawn_blocking(move || {
                        execute_cad(
                            is_sys,
                            || is_active_controller(&app_b, me.id, &sh_b),
                            lang,
                            local_home,
                            || release_all_keys(&input_c, KEY_RELEASE_TIMEOUT),
                            |req| crate::pipe::request_timeout(&req, CAD_PIPE_TIMEOUT),
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (
                            json!({
                                "t": "cad_result",
                                "ok": false,
                                "cad": "unknown",
                                "reason": "error",
                                "home": local_home,
                                "msg": e.to_string(),
                            }),
                            None,
                        )
                    });
                    if let Some(st) = updated {
                        set_cached_cad(st);
                    }
                    if is_active_controller(&app_c, me.id, &sh_c) {
                        let _ = out_c.send(Out::Json(v.to_string()));
                    }
                });
            }
            "allow_net" => {
                // 같은 네트워크 연결 허용 (사용자가 누른 것): 이 접속에 공용이라고 알린 네트워크 하나만 개인으로. 한 번에 하나씩
                if allowing.as_ref().is_some_and(|t| !t.is_finished()) {
                    continue;
                }
                let id = m["net"].as_str().unwrap_or("").to_string();
                let (app, shared, out, told) = (app.clone(), shared.clone(), out_tx.clone(), public.lock().unwrap().clone());
                allowing = Some(tokio::task::spawn_blocking(move || {
                    let control = is_active_controller(&app, my_id, &shared);
                    let v = crate::nets::allow_for_viewer(&*app.nets, &id, &told, control, lang);
                    let _ = out.send(Out::Json(v.to_string()));
                    app.routes_changed.notify_waiters();
                }));
            }
            "give_relay" => {
                // 중계 서버 설정을 넘겨받음 (사용자가 두 번 눌러 확인한 것). 글에 열쇠가 들어 있으므로 로그에 남기지 않는다
                if giving.as_ref().is_some_and(|t| !t.is_finished()) {
                    continue;
                }
                let s = m["relay"].as_str().unwrap_or("").to_string();
                let (control, out) = (is_active_controller(&app, my_id, &shared), out_tx.clone());
                giving = Some(tokio::spawn(crate::give::receive(app.clone(), s, control, lang, move |v| {
                    let _ = out.send(Out::Json(v.to_string()));
                })));
            }
            "start" => {
                // 소리: "opus"(웹 뷰어) / "pcm"(들락 원격 화면 창) / "off" — 바뀌었을 때만 다시 시작
                let want = if app.audio { m["audio"].as_str().and_then(crate::audio::Mode::parse) } else { None };
                if audio.as_ref().map(|a| a.mode) != want {
                    audio = None; // 이전 것은 멈춘다 (drop)
                    if let Some(mode) = want {
                        // 첫 영상을 뷰어가 받았다고 알려 오면(ack) 소리를 보내기 시작
                        let sh = shared.clone();
                        let ready = Box::new(move || sh.acked.load(Ordering::Relaxed) != 0);
                        audio = Some(crate::audio::AudioStreamer::start(mode, route.clone(), ready));
                    }
                }
                let s = Settings::from_json(&m, settings.as_ref());
                settings = Some(s.clone());
                // 시험용 (RH_TEST_CLIPFILES=경로;경로): 접속 3초 뒤 이 파일들을 원격에서 복사한 것처럼 보낸다
                if stream_thread.is_none() {
                    if let Ok(list) = std::env::var("RH_TEST_CLIPFILES") {
                        let out = out_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            let paths: Vec<String> = list.split(';').filter(|p| !p.is_empty()).map(String::from).collect();
                            let mut v = crate::files::expand_clip(&paths);
                            v["t"] = json!("clipfiles");
                            info!("시험: 클립보드 파일 {}개 보냄", v["count"]);
                            let _ = out.send(Out::Json(v.to_string()));
                        });
                    }
                }
                if stream_thread.is_none() {
                    // 화면을 보기 시작함: 이 PC의 화면을 켜고, 보는 동안 꺼지지 않게 (로그인만 했거나 소리·깨우기 접속이면 여기에 오지 않는다)
                    let input = input.clone();
                    me.awake.start(Box::new(move |job| {
                        if let Some(i) = input.lock().unwrap().as_ref() {
                            i.send(Cmd::Run(job));
                        }
                    }));
                    stream_thread = Some(stream::spawn(s, shared.clone(), out_tx.clone(), app.codecs.clone()));
                } else {
                    videos.lock().unwrap().clear();
                    shared.set(s);
                }
            }
            other => {
                if !other.is_empty() {
                    warn!("아직 처리하지 않는 메시지: {other}");
                }
            }
        }
    }

    watch.abort();
    // --- 끝: 화면을 켜 두던 것을 놓고, 바꾼 해상도 되돌리기, 눌린 키·버튼은 입력 스레드가 모두 뗀다 ---
    drop(screen_on);
    for dev in changed.drain() {
        send_input(Cmd::Run(Box::new(move || crate::display::restore(&dev))));
    }
    drop(input.lock().unwrap().take());
    if let Some(a) = audio.take() {
        let _ = tokio::task::spawn_blocking(move || drop(a)).await;
    }
    route.close();
    wt_slot.close();
    shared.closed.store(true, Ordering::Relaxed);
    let _ = out_tx.send(Out::Close);
    if let Some(t) = stream_thread {
        let _ = tokio::task::spawn_blocking(move || t.join()).await;
    }
    let _ = writer.await;
    {
        let mut a = app.active.lock().unwrap();
        if a.as_ref().map(|h| h.id) == Some(me.id) {
            *a = None;
        }
    }
    info!("접속 종료: {ip}");
}

/// 소리 전용 연결 (/ach): 첫 메시지 {"t":"ach","key"} → 지금 접속의 열쇠가 맞으면 {"t":"ach_ok"}, 그 뒤로는 소리 패킷만 보낸다.
/// 접속이 끝나거나 다른 소리 전용 연결이 붙으면 닫힌다.
pub async fn audio_channel(sock: WebSocket, ip: IpAddr, app: Arc<App>) {
    let (mut tx, mut rx) = sock.split();
    let first = match tokio::time::timeout(Duration::from_secs(10), rx.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(t.as_str()).unwrap_or(Value::Null),
        _ => return,
    };
    let key = first["key"].as_str().unwrap_or("");
    let route = app.active.lock().unwrap().as_ref().filter(|h| first["t"] == "ach" && h.audio.key_ok(key)).map(|h| h.audio.clone());
    let Some(route) = route else {
        warn!("소리 전용 연결 거절 ({ip}): 지금 접속의 열쇠가 아님");
        let _ = tx.send(Message::Text(json!({"t": "ach_fail"}).to_string().into())).await;
        close_gracefully(tx, rx).await;
        return;
    };
    if tx.send(Message::Text(json!({"t": "ach_ok"}).to_string().into())).await.is_err() {
        return;
    }
    let (ptx, mut prx) = unbounded_channel::<Vec<u8>>();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    route.attach(id, ptx);
    info!("소리 전용 연결 열림 ({ip})");
    loop {
        tokio::select! {
            p = prx.recv() => match p {
                Some(p) => {
                    if tx.send(Message::Binary(p.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    // 접속이 끝남 (또는 다른 소리 전용 연결이 붙음)
                    let _ = tx.close().await;
                    break;
                }
            },
            m = rx.next() => match m {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            },
        }
    }
    route.detach(id);
    info!("소리 전용 연결 닫힘 ({ip})");
}

/// 파일 메시지 처리 → 보낼 답
async fn handle_files(
    t: &str,
    m: &Value,
    app: &App,
    sid: u64,
    clip_root: &mut Option<std::path::PathBuf>,
    lang: Lang,
) -> Result<Value, String> {
    use crate::files;
    use std::path::PathBuf;
    match t {
        "ls" => {
            let p = m["path"].as_str().map(String::from);
            let mut v = tokio::task::spawn_blocking(move || files::list_dir(p.as_deref(), lang)).await.map_err(|e| e.to_string())??;
            v["t"] = json!("ls");
            Ok(v)
        }
        "dl" => {
            // 원격 PC → 뷰어: 일회용 다운로드 주소
            let p = PathBuf::from(m["path"].as_str().unwrap_or(""));
            let md = std::fs::metadata(&p).ok().filter(|x| x.is_file()).ok_or(format!("{}: {}", lang.pick("파일이 없습니다", "No such file"), p.display()))?;
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let url = format!("/dl/{}", app.ticket("dl", p, sid, String::new()));
            Ok(json!({"t": "dl", "id": m["id"], "url": url, "name": name, "size": md.len()}))
        }
        "ul" => {
            // 뷰어 → 원격 PC: 일회용 업로드 주소
            let folder = m["dir"].as_str().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(files::default_dir);
            if !folder.is_dir() {
                return Err(format!("{}: {}", lang.pick("폴더가 없습니다", "No such folder"), folder.display()));
            }
            // 클립보드 파일 폴더(사용자 폴더 안)에 SYSTEM으로 쓸 때는 중간에 링크가 없어야 한다
            if crate::user::is_system() && folder.starts_with(files::clip_files_dir()) && !files::no_links(&folder) {
                return Err(lang.pick(
                    "클립보드 파일 폴더 경로에 링크가 있어서 쓰지 않습니다",
                    "The clipboard file folder path contains a link, so it isn't used",
                )
                .into());
            }
            let url = format!("/ul/{}", app.ticket("ul", folder, sid, m["name"].as_str().unwrap_or("").to_string()));
            Ok(json!({"t": "ul", "id": m["id"], "url": url}))
        }
        "clipup_begin" => {
            // 뷰어 클립보드의 파일을 받을 새 폴더 (사용자 임시 폴더 안) + 하위 폴더들
            let dirs: Vec<String> = m["dirs"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(String::from)).collect();
            let (root, made) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<String>), String> {
                let root = files::new_clip_root(&files::clip_files_dir()).map_err(|e| e.to_string())?;
                let mut made = Vec::new();
                for rel in dirs {
                    let d = root.join(files::safe_rel(&rel));
                    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
                    made.push(d.display().to_string());
                }
                Ok((root, made))
            })
            .await
            .map_err(|e| e.to_string())??;
            let r = root.display().to_string();
            *clip_root = Some(root);
            Ok(json!({"t": "clipup_begin", "id": m["id"], "root": r, "dirs": made}))
        }
        "clipup_done" => {
            // 다 받았으면 호스트 클립보드에 '파일 복사'로 → 원격 PC 탐색기에서 붙여넣기
            let root = clip_root.as_ref().ok_or(lang.pick("받은 파일 폴더가 없습니다", "No folder for received files"))?;
            let paths: Vec<String> = m["top"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str())
                .map(|n| root.join(files::safe_rel(n)))
                .filter(|p| p.exists())
                .map(|p| p.display().to_string())
                .collect();
            // 넣는 동안·넣은 직후 감시가 되돌려 보내지 않게 (도우미가 몇 초 걸릴 수 있어서 끝난 뒤 한 번 더)
            app.echo_files.put(paths.clone());
            let ok = !paths.is_empty() && app.clipboard.set_files(paths.clone()).await;
            app.echo_files.put(paths);
            if ok {
                info!("클립보드: 뷰어 → 호스트 파일 {}개 ({})", m["count"], root.display());
            } else {
                warn!("클립보드: 뷰어에서 받은 파일을 호스트 클립보드에 넣지 못함");
            }
            Ok(json!({"t": "clipup_done", "id": m["id"], "ok": ok}))
        }
        _ => Err(lang.pick("모르는 요청", "Unknown request").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn status_shows_the_first_monitor() {
        let mut v = std::collections::BTreeMap::new();
        let msg = |m: Option<u8>, w: u32| match m {
            Some(m) => json!({"t": "video", "m": m, "w": w}).to_string(),
            None => json!({"t": "video", "w": w}).to_string(),
        };
        // 여러 대: 어느 것이 나중에 와도 번호가 가장 작은 모니터의 가장 새것
        assert_eq!(first_video(&mut v, &msg(Some(1), 10)), msg(Some(1), 10));
        assert_eq!(first_video(&mut v, &msg(Some(0), 20)), msg(Some(0), 20));
        assert_eq!(first_video(&mut v, &msg(Some(1), 30)), msg(Some(0), 20));
        assert_eq!(first_video(&mut v, &msg(Some(0), 40)), msg(Some(0), 40));
        // 한 대: 온 그대로 (예전처럼 마지막 것)
        assert_eq!(first_video(&mut v, &msg(None, 50)), msg(None, 50));
        assert_eq!(first_video(&mut v, &msg(Some(1), 60)), msg(Some(1), 60));
    }

    #[test]
    fn pre_auth_rejects_cad() {
        assert!(!first_is_auth(&json!({"t": "cad"})));
        assert!(!first_is_auth(&json!({"t": "start"})));
        assert!(first_is_auth(&json!({"t": "auth", "pw": "x"})));
    }

    #[test]
    fn cad_execution_releases_keys_before_send_sas() {
        let events = std::cell::RefCell::new(Vec::new());
        let (v, st) = execute_cad(
            true,
            || {
                events.borrow_mut().push("control?");
                true
            },
            Lang::Ko,
            false,
            || {
                events.borrow_mut().push("release");
                true
            },
            |req| {
                let cmd = req["cmd"].as_str().unwrap().to_string();
                events.borrow_mut().push(if cmd == "status" { "status" } else { "send_sas" });
                if cmd == "status" {
                    assert_eq!(req["lang"], "ko");
                    Ok(json!({
                        "ok": true, "temporary": false,
                        "sas": { "enabled": true, "policy_ok": true, "supported": true, "home": false }
                    }))
                } else {
                    assert_eq!(req["lang"], "ko");
                    Ok(json!({"ok": true}))
                }
            },
        );
        assert_eq!(*events.borrow(), vec!["control?", "status", "release", "control?", "send_sas"]);
        assert_eq!(v["t"], "cad_result");
        assert_eq!(v["ok"], true);
        assert_eq!(v["cad"], "ok");
        assert_eq!(v["home"], false);
        assert!(v["msg"].as_str().unwrap().contains("요청했습니다"));
        assert_eq!(st, Some(CadState { code: CadCode::Ok, home: false }));

        // Windows Home이면 요청 문구에 Home 안내가 붙는다
        let (vh, _) = execute_cad(
            true,
            || true,
            Lang::En,
            true,
            || true,
            |req| {
                if req["cmd"] == "status" {
                    Ok(json!({
                        "ok": true, "temporary": false,
                        "sas": { "enabled": true, "policy_ok": true, "supported": true, "home": true }
                    }))
                } else {
                    Ok(json!({"ok": true}))
                }
            },
        );
        assert_eq!(vh["ok"], true);
        assert_eq!(vh["home"], true);
        assert!(vh["msg"].as_str().unwrap().contains("Windows Home"));
    }

    #[test]
    fn cad_execution_rechecks_live_state_and_denies_changes() {
        // 조작 권한 없는 접속 거절
        let touched = AtomicBool::new(false);
        let (v, _) = execute_cad(
            true,
            || false,
            Lang::Ko,
            false,
            || {
                touched.store(true, Ordering::SeqCst);
                true
            },
            |_| {
                touched.store(true, Ordering::SeqCst);
                Ok(json!({"ok": true}))
            },
        );
        assert_eq!(v["ok"], false);
        assert_eq!(v["reason"], "denied");
        assert!(!touched.load(Ordering::SeqCst));

        // 일반 권한(non-SYSTEM) 호스트 거절
        let (v, st) = execute_cad(
            false,
            || true,
            Lang::En,
            false,
            || {
                touched.store(true, Ordering::SeqCst);
                true
            },
            |_| {
                touched.store(true, Ordering::SeqCst);
                Ok(json!({"ok": true}))
            },
        );
        assert_eq!(v["ok"], false);
        assert_eq!(v["cad"], "no_service");
        assert_eq!(v["reason"], "no_service");
        assert_eq!(st, Some(CadState { code: CadCode::NoService, home: false }));
        assert!(!touched.load(Ordering::SeqCst));

        // 접속 중 상태 변화: off / no_policy / no_dll / temporary
        for (status_json, want_code) in [
            (json!({"ok": true, "temporary": false, "sas": {"enabled": false, "policy_ok": true, "supported": true, "home": false}}), "off"),
            (json!({"ok": true, "temporary": false, "sas": {"enabled": true, "policy_ok": false, "supported": true, "home": false}}), "no_policy"),
            (json!({"ok": true, "temporary": false, "sas": {"enabled": true, "policy_ok": true, "supported": false, "home": false}}), "no_dll"),
            (json!({"ok": true, "temporary": true, "sas": {"enabled": true, "policy_ok": true, "supported": true, "home": false}}), "no_service"),
        ] {
            let mut released = false;
            let mut send_sas_called = false;
            let (v, st) = execute_cad(
                true,
                || true,
                Lang::Ko,
                false,
                || {
                    released = true;
                    true
                },
                |req| {
                    if req["cmd"] == "status" {
                        Ok(status_json.clone())
                    } else {
                        send_sas_called = true;
                        Ok(json!({"ok": true}))
                    }
                },
            );
            assert_eq!(v["ok"], false);
            assert_eq!(v["cad"], want_code);
            assert_eq!(v["reason"], want_code);
            assert_eq!(st.unwrap().code.as_str(), want_code);
            assert!(!released && !send_sas_called);
        }

        // 상태를 물을 때의 파이프 오류: 서비스가 없는 것과 제때 답하지 않은 것을 구분한다
        for (kind, cad, msg) in [
            (PipeErrorKind::NoService, "no_service", "no service"),
            (PipeErrorKind::NotSent, "unknown", "was not sent"),
            (PipeErrorKind::NoReply, "unknown", "was not sent"),
        ] {
            let (v, _) = execute_cad(true, || true, Lang::En, false, || panic!("키를 떼면 안 됨"), |r| {
                assert_eq!(r["cmd"], "status");
                Err(pipe_err(kind, "no service"))
            });
            assert_eq!((v["ok"].as_bool(), v["cad"].as_str(), v["reason"].as_str()), (Some(false), Some(cad), Some("error")));
            assert!(v["msg"].as_str().unwrap().contains(msg), "{v}");
        }
    }

    fn pipe_err(kind: PipeErrorKind, msg: &str) -> PipeError {
        PipeError { kind, msg: msg.into() }
    }

    fn status_ok() -> Value {
        json!({"ok": true, "temporary": false, "sas": {"enabled": true, "policy_ok": true, "supported": true, "home": false}})
    }

    #[test]
    fn cad_is_not_sent_when_control_is_lost_or_keys_stay_down() {
        // 상태를 확인하거나 키를 떼는 사이에 접속이 끝나거나 다른 접속으로 바뀜
        for lose_during in ["status", "release"] {
            let control = std::cell::Cell::new(true);
            let sent = std::cell::Cell::new(false);
            let (v, _) = execute_cad(
                true,
                || control.get(),
                Lang::Ko,
                false,
                || {
                    if lose_during == "release" {
                        control.set(false);
                    }
                    true
                },
                |r| {
                    if r["cmd"] == "status" {
                        if lose_during == "status" {
                            control.set(false);
                        }
                        return Ok(status_ok());
                    }
                    sent.set(true);
                    Ok(json!({"ok": true}))
                },
            );
            assert!(!sent.get(), "{lose_during}");
            assert_eq!((v["ok"].as_bool(), v["reason"].as_str()), (Some(false), Some("denied")));
        }

        // 키를 뗀 것을 확인하지 못함: 보내지 않고, 다시 누를 수 있게 상태는 ok로 둔다
        for (lang, want) in [(Lang::Ko, "다시 눌러"), (Lang::En, "Try again")] {
            let (v, st) = execute_cad(true, || true, lang, false, || false, |r| {
                assert_eq!(r["cmd"], "status", "보내면 안 됨");
                Ok(status_ok())
            });
            assert_eq!((v["ok"].as_bool(), v["cad"].as_str(), v["reason"].as_str()), (Some(false), Some("ok"), Some("keys_held")));
            assert!(v["msg"].as_str().unwrap().contains(want), "{v}");
            assert_eq!(st.unwrap().code, CadCode::Ok);
        }
    }

    #[test]
    fn cad_send_without_reply_says_it_may_have_been_sent() {
        let run = |kind, lang| {
            execute_cad(true, || true, lang, false, || true, |r| {
                if r["cmd"] == "status" { Ok(status_ok()) } else { Err(pipe_err(kind, "pipe error")) }
            })
            .0
        };
        for (lang, want) in [(Lang::Ko, "이미 보냈을 수도"), (Lang::En, "may already have been sent")] {
            let v = run(PipeErrorKind::NoReply, lang);
            assert_eq!((v["ok"].as_bool(), v["cad"].as_str(), v["reason"].as_str()), (Some(false), Some("ok"), Some("maybe_sent")));
            assert!(v["msg"].as_str().unwrap().contains(want), "{v}");
        }
        // 전달되지 않은 것은 보냈다고 하지 않는다
        let v = run(PipeErrorKind::NotSent, Lang::En);
        assert_eq!((v["cad"].as_str(), v["reason"].as_str(), v["msg"].as_str()), (Some("unknown"), Some("error"), Some("pipe error")));
        let v = run(PipeErrorKind::NoService, Lang::En);
        assert_eq!((v["cad"].as_str(), v["reason"].as_str()), (Some("no_service"), Some("error")));
    }

    #[test]
    fn release_all_keys_reports_whether_it_finished() {
        // 실제 입력은 넣지 않는다 (눌린 것이 없는 ReleaseAll과 빈 작업만)
        let input = Mutex::new(Some(crate::input::InputThread::start()));
        assert!(release_all_keys(&input, Duration::from_secs(5)));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        input.lock().unwrap().as_ref().unwrap().send(Cmd::Run(Box::new(move || {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        })));
        assert!(!release_all_keys(&input, Duration::from_millis(50)), "입력 스레드가 바쁘면 확인하지 못한 것");
        let _ = tx.send(());
        assert!(release_all_keys(&input, Duration::from_secs(5)));
        drop(input.lock().unwrap().take());
        assert!(!release_all_keys(&input, Duration::from_secs(5)), "접속이 끝났으면 바로 false");
    }

    #[test]
    fn unknown_does_not_erase_what_was_confirmed() {
        let st = |code| CadState { code, home: false };
        let mut c = None;
        remember_cad(&mut c, st(CadCode::Unknown));
        assert_eq!(c, Some(st(CadCode::Unknown)));
        remember_cad(&mut c, st(CadCode::Ok));
        remember_cad(&mut c, st(CadCode::Unknown));
        assert_eq!(c, Some(st(CadCode::Ok)));
        remember_cad(&mut c, st(CadCode::Off));
        assert_eq!(c, Some(st(CadCode::Off)));
        assert_eq!(CadCode::Unknown.as_str(), "unknown");
    }

    #[test]
    fn cad_execution_maps_send_sas_rate_limit_and_midflight_flip() {
        let (v_rl, _) = execute_cad(
            true,
            || true,
            Lang::En,
            false,
            || true,
            |req| {
                if req["cmd"] == "status" {
                    Ok(json!({"ok": true, "temporary": false, "sas": {"enabled": true, "policy_ok": true, "supported": true, "home": false}}))
                } else {
                    Ok(json!({"ok": false, "code": "rate_limit", "error": "Too many requests. Try again in 3 seconds"}))
                }
            },
        );
        assert_eq!(v_rl["ok"], false);
        assert_eq!(v_rl["cad"], "ok");
        assert_eq!(v_rl["reason"], "rate_limit");
        assert!(v_rl["msg"].as_str().unwrap().contains("Too many requests"));

        // status 통과 직후 스위치가 꺼진 경우
        let (v_flip, st) = execute_cad(
            true,
            || true,
            Lang::Ko,
            false,
            || true,
            |req| {
                if req["cmd"] == "status" {
                    Ok(json!({"ok": true, "temporary": false, "sas": {"enabled": true, "policy_ok": true, "supported": true, "home": false}}))
                } else {
                    Ok(json!({"ok": false, "code": "off", "error": "원격 Ctrl+Alt+Del 허용이 꺼져 있습니다"}))
                }
            },
        );
        assert_eq!(v_flip["ok"], false);
        assert_eq!(v_flip["cad"], "off");
        assert_eq!(v_flip["reason"], "off");
        assert_eq!(st.unwrap().code, CadCode::Off);
    }

    #[test]
    fn cad_over_real_test_pipe_with_handle_with() {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::*;
        use windows::core::HSTRING;

        let dir = std::env::temp_dir().join(format!("deullak-sesscad-{}", crate::config::token(6)));
        std::fs::create_dir_all(&dir).unwrap();
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: true, backup: None }).unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let svc = Arc::new(crate::service::Service {
            dir: dir.clone(),
            tx,
            state: Mutex::new(crate::service::State {
                enabled: true,
                running: true,
                pid: 777,
                ..Default::default()
            }),
            temporary: false,
            owner: None,
            relay: None,
            nets: crate::nets::nets(0),
        });
        let store = Arc::new(Mutex::new(crate::sas::MemStore::new(Some(1))));
        let rl = Arc::new(Mutex::new(crate::sas::RateLimiter::default_sas()));
        let sas_calls = Arc::new(AtomicUsize::new(0));
        let pipe_name = format!(r"\\.\pipe\DeullakTestCad-{}", crate::config::token(6));
        let pipe_srv = pipe_name.clone();
        let (srv_svc, srv_store, srv_rl, srv_calls) = (svc.clone(), store.clone(), rl.clone(), sas_calls.clone());

        let new_pipe = move || {
            let h = unsafe {
                CreateNamedPipeW(
                    &HSTRING::from(pipe_srv.as_str()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    4096,
                    4096,
                    0,
                    None,
                )
            };
            assert!(!h.is_invalid());
            unsafe { std::fs::File::from_raw_handle(h.0) }
        };
        // 파이프가 없는 틈에 온 요청은 "서비스 없음"이 된다 → 묻기 전에 만들어 두고, 하나를 닫기 전에 다음 것을 만든다
        let mut next = new_pipe();
        // 모든 요청이 같은 때에 온 것으로 한다 (3초 속도 제한이 PC의 빠르기에 따라 달라지지 않게)
        let now = std::time::Instant::now();

        let srv = std::thread::spawn(move || {
            let caller = crate::pipe::Caller { admin: true, system: true, owner: false, pid: Some(777) };
            // 1차(status, send_sas), 2차(status, send_sas -> 속도 제한), 3차(status -> no_policy) = 총 5회 요청
            for _ in 0..5 {
                let _ = unsafe { ConnectNamedPipe(HANDLE(next.as_raw_handle()), None) };
                let f = std::mem::replace(&mut next, new_pipe());
                let mut line = String::new();
                let _ = BufReader::new(&f).read_line(&mut line);
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let mut st = srv_store.lock().unwrap();
                let resp = crate::pipe::handle_with(
                    &srv_svc,
                    &req,
                    caller,
                    &mut *st,
                    &srv_rl,
                    now,
                    true,
                    false,
                    |_| {
                        srv_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                );
                let mut w = &f;
                let _ = writeln!(w, "{resp}");
                let _ = w.flush();
            }
        });

        let mut released = 0usize;
        let call_pipe = |req: Value| crate::pipe::request_pipe_timeout(&pipe_name, &req, Duration::from_secs(30), false);

        // 1차: 성공
        let (r1, _) = execute_cad(true, || true, Lang::Ko, false, || { released += 1; true }, call_pipe);
        assert_eq!(r1["ok"], true, "{r1}");
        assert_eq!(released, 1);

        // 2차: 즉시 재요청 → 3초 속도 제한
        let (r2, _) = execute_cad(true, || true, Lang::En, false, || { released += 1; true }, call_pipe);
        assert_eq!(r2["ok"], false, "{r2}");
        assert_eq!(r2["reason"], "rate_limit");

        // 3차: 정책이 0으로 바뀜 → status 재확인에서 차단 (send_sas 미호출, 키 해제 미호출)
        store.lock().unwrap().val = Some(0);
        let released_before = released;
        let (r3, _) = execute_cad(true, || true, Lang::Ko, false, || { released += 1; true }, call_pipe);
        assert_eq!(r3["ok"], false, "{r3}");
        assert_eq!(r3["cad"], "no_policy");
        assert_eq!(released, released_before);

        srv.join().unwrap();
        assert_eq!(sas_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mouse_gate_blocks_clicks_after_dropped_multi_mm_and_releases_held() {
        // 1. m이 없는 옛 방식·한 대 보기: mm을 버려도 md/mu/wh가 그대로 지나간다
        let mut g = MouseGate::default();
        assert!(!g.on_mm(false, false));
        assert!(g.on_wheel());
        assert!(g.on_button(0, true));
        assert!(g.on_button(0, false));
        assert!(g.on_button(1, false));

        // 2. 여러 대 보기: 버려진 mm(m 있음) 뒤에는 md/wh를 막고, 버린 md의 mu는 돌아온 뒤에도 막는다
        assert!(g.on_mm(true, true));
        assert!(!g.on_mm(true, false));
        assert!(!g.on_wheel());
        assert!(!g.on_button(0, true));
        assert!(g.on_mm(true, true));
        assert!(g.on_wheel());
        assert!(!g.on_button(0, false));
        assert!(g.on_button(0, true));
        assert!(g.on_button(0, false));

        // mr로 자리가 다시 정해져도 풀린다
        assert!(!g.on_mm(true, false));
        g.on_mr();
        assert!(g.on_wheel());
        assert!(g.on_button(0, true));
        assert!(g.on_button(0, false));

        // 3. 다른 모니터에서 끌기 시작해 준비 안 된 칸으로 간 경우: 이미 눌린 단추의 mu는 반드시 통과
        assert!(g.on_mm(true, true));
        assert!(g.on_button(0, true));
        assert!(!g.on_mm(true, false));
        assert!(!g.on_button(2, true));
        assert!(!g.on_wheel());
        assert!(g.on_button(0, false));
        assert!(!g.on_button(2, false));

        // 4. rel은 눌린·버린 단추 기록을 비운다
        assert!(g.on_mm(true, true));
        assert!(g.on_button(0, true));
        assert!(!g.on_mm(true, false));
        assert!(!g.on_button(2, true));
        g.on_release_all();
        assert!(!g.on_button(0, false));
        assert!(g.on_mm(true, true));
        assert!(g.on_button(2, false));
    }

    #[test]
    fn wol_list_filters_sorts_caps_and_omits_name() {
        use crate::addrs::{NicKind, WolAdapter};
        use crate::wol::Mac;
        use std::net::Ipv4Addr;

        let mk = |tail: u8, ip: Ipv4Addr, prefix: u8, kind: NicKind, name: &str| WolAdapter {
            mac: Mac::from_octets([0x02, 0xAA, 0xBB, 0xCC, 0xDD, tail]).unwrap(),
            ip,
            prefix,
            kind,
            name: name.into(),
        };
        let list = vec![
            mk(1, Ipv4Addr::new(192, 168, 50, 11), 24, NicKind::Wifi, "Secret-WiFi"),
            mk(2, Ipv4Addr::new(198, 51, 100, 10), 24, NicKind::Eth, "Public"),
            mk(3, Ipv4Addr::new(192, 168, 50, 12), 31, NicKind::Eth, "Slash31"),
            mk(4, Ipv4Addr::new(192, 168, 50, 13), 32, NicKind::Eth, "Slash32"),
            mk(5, Ipv4Addr::new(172, 16, 0, 10), 8, NicKind::Eth, "WideMask"),
            mk(6, Ipv4Addr::new(192, 168, 50, 14), 24, NicKind::Eth, "Eth-A"),
            mk(6, Ipv4Addr::new(192, 168, 50, 14), 24, NicKind::Eth, "Eth-A-Dup"),
            mk(7, Ipv4Addr::new(10, 0, 0, 20), 24, NicKind::Eth, "Eth-B"),
            mk(8, Ipv4Addr::new(172, 20, 1, 30), 24, NicKind::Eth, "Eth-C"),
            mk(9, Ipv4Addr::new(192, 168, 51, 40), 24, NicKind::Wifi, "WiFi-B"),
        ];
        let out = wol_json_from(&list);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], json!({"mac": "02:AA:BB:CC:DD:06", "ip": "192.168.50.14", "prefix": 24, "kind": "eth"}));
        assert_eq!(out[1], json!({"mac": "02:AA:BB:CC:DD:07", "ip": "10.0.0.20", "prefix": 24, "kind": "eth"}));
        assert_eq!(out[2], json!({"mac": "02:AA:BB:CC:DD:08", "ip": "172.20.1.30", "prefix": 24, "kind": "eth"}));
        assert_eq!(out[3], json!({"mac": "02:AA:BB:CC:DD:01", "ip": "192.168.50.11", "prefix": 24, "kind": "wifi"}));
        assert!(out.iter().all(|v| v.get("name").is_none()));
    }

    /// 최신 대기 모드 PC: 와이파이는 네트워크로만, 유선은 그대로 알린다. S3 PC(또는 알 수 없음)는 모두 그대로
    #[test]
    fn modern_standby_wifi_is_not_told_as_a_wake_address() {
        use crate::addrs::{NicKind, WolAdapter, for_standby};
        let card = |tail: u8, kind| WolAdapter {
            mac: crate::wol::Mac::from_octets([0x02, 0xAA, 0xBB, 0xCC, 0xDD, tail]).unwrap(),
            ip: [192, 168, 50, tail].into(),
            prefix: 24,
            kind,
            name: "Secret".into(),
        };
        let told = |list: &[WolAdapter], standby| -> Vec<(String, String)> {
            let text = |v: &Value| v.as_str().unwrap().to_string();
            wol_json_from(&for_standby(list.to_vec(), standby)).iter().map(|c| (text(&c["ip"]), text(&c["kind"]))).collect()
        };
        let want = |l: &[(&str, &str)]| l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let (wifi, eth) = (card(10, NicKind::Wifi), card(20, NicKind::Eth));
        assert_eq!(told(std::slice::from_ref(&wifi), true), want(&[("192.168.50.10", "net")]));
        assert_eq!(told(&[wifi.clone(), eth.clone()], true), want(&[("192.168.50.20", "eth"), ("192.168.50.10", "net")]));
        assert_eq!(told(&[wifi, eth], false), want(&[("192.168.50.20", "eth"), ("192.168.50.10", "wifi")]));
    }

    #[test]
    fn auth_ok_omits_empty_wol_and_auth_fail_never_has_wol() {
        let mut empty_ok = json!({"t": "auth_ok", "token": "t"});
        attach_wol(&mut empty_ok, Vec::new());
        assert!(empty_ok.get("wol").is_none());

        let mut filled_ok = json!({"t": "auth_ok", "token": "t"});
        attach_wol(&mut filled_ok, vec![json!({"mac": "02:AA:BB:CC:DD:01", "ip": "192.168.50.10", "prefix": 24, "kind": "eth"})]);
        assert_eq!(filled_ok["wol"].as_array().unwrap().len(), 1);

        for reason in ["bad", "locked"] {
            let f = auth_fail_json(reason);
            assert!(f.get("wol").is_none());
            assert_eq!(f["t"], "auth_fail");
        }
        assert!(!first_is_auth(&json!({"t": "wol"})));
        assert!(!first_is_auth(&json!({"t": "wake"})));
    }

    #[test]
    fn wol_cache_reuses_cached_without_refetching() {
        use crate::addrs::{NicKind, WolAdapter};
        use crate::wol::Mac;
        use std::net::Ipv4Addr;

        let mk = |tail: u8| {
            vec![WolAdapter {
                mac: Mac::from_octets([0x02, 0xAA, 0xBB, 0xCC, 0xDD, tail]).unwrap(),
                ip: Ipv4Addr::new(192, 168, 50, tail),
                prefix: 24,
                kind: NicKind::Eth,
                name: "Synth".into(),
            }]
        };
        let cache: WolCache = Arc::new(Mutex::new(None));
        let calls = Arc::new(AtomicU64::new(0));
        // 뒤에서 하는 일은 한 스레드가 맡긴 차례대로 한다 → 하나를 더 맡겨 그것까지 끝나면 앞에 맡긴 것은 모두 끝난 것
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
        let settle = || {
            let (tx, rx) = std::sync::mpsc::channel();
            tokio::task::spawn_blocking(move || tx.send(()));
            rx.recv_timeout(Duration::from_secs(30)).unwrap();
        };

        rt.block_on(async {
            // 1. 비어 있을 때 한 번만 새로 읽는다 (100ms까지만 기다리므로, 다 읽은 다음에 이어 간다)
            let c1 = Arc::clone(&calls);
            let mut cold = std::pin::pin!(wol_for_auth_ok_with(&cache, Duration::from_secs(60), move || {
                c1.fetch_add(1, Ordering::SeqCst);
                mk(1)
            }));
            let first = std::future::poll_fn(|cx| {
                let r = cold.as_mut().poll(cx);
                if r.is_pending() {
                    settle();
                }
                r
            })
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(first[0]["mac"], "02:AA:BB:CC:DD:01");

            // 2. 유효한 캐시가 있으면 새로 읽지 않고 저장된 목록을 그대로 돌려준다
            let c2 = Arc::clone(&calls);
            let second = wol_for_auth_ok_with(&cache, Duration::from_secs(60), move || {
                c2.fetch_add(1, Ordering::SeqCst);
                mk(99)
            })
            .await;
            settle();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(second[0]["mac"], "02:AA:BB:CC:DD:01");

            // 3. 유효 시간이 지나면 기존 목록을 바로 돌려주고 뒤에서 새 목록으로 바꾼다
            let c3 = Arc::clone(&calls);
            let stale = wol_for_auth_ok_with(&cache, Duration::ZERO, move || {
                c3.fetch_add(1, Ordering::SeqCst);
                mk(2)
            })
            .await;
            assert_eq!(stale[0]["mac"], "02:AA:BB:CC:DD:01");

            settle();
            assert_eq!(cache.lock().unwrap().as_ref().unwrap().1[0].mac.octets()[5], 2);
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            // 4. 갱신된 캐시도 유효 시간 안에서는 다시 읽지 않는다
            let c4 = Arc::clone(&calls);
            let refreshed = wol_for_auth_ok_with(&cache, Duration::from_secs(60), move || {
                c4.fetch_add(1, Ordering::SeqCst);
                mk(77)
            })
            .await;
            settle();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(refreshed[0]["mac"], "02:AA:BB:CC:DD:02");
        });
    }
}
