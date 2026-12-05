//! 뷰어 접속 하나 (WebSocket). 프로토콜은 파이썬 호스트(host/server.py Session)와 같다.
//!
//! 1. 첫 메시지 {"t":"auth","pw"|"token", "ach"?} → auth_ok {token, host, codecs, encoders, audio, wt, ach} 또는 auth_fail
//!    ("ach": 접속 기기가 소리 전용 연결을 열 수 있다고 하면 그 열쇠 — audio_channel 참고)
//! 2. 한 번에 뷰어 하나: 새로 접속하면 먼저 있던 뷰어에게 {"t":"kicked"}를 보내고 끊는다
//! 3. start(설정) → 영상 스레드 시작/설정 변경, ack → 받은 순번, ping → pong(호스트 시각), kf → 키 프레임
//! 4. 웹 뷰어가 UDP(WebTransport)로 붙으면 영상·소리는 그리로 (wt.rs), wt_off → 다시 이 연결로

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::audio::Route;
use crate::input::Cmd;
use crate::server::App;
use crate::stream::{self, Out, Settings, Shared};
use crate::util::now_ms;
use viewer::lang::Lang;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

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
}

impl Handle {
    pub fn send_json(&self, v: Value) {
        let _ = self.out.send(Out::Json(v.to_string()));
    }

    pub fn kick(&self) {
        let _ = self.out.send(Out::Json(json!({"t": "kicked"}).to_string()));
        let _ = self.out.send(Out::Close);
        self.shared.closed.store(true, Ordering::Relaxed);
    }
}

/// 거절 메시지가 뷰어에 확실히 닿게 닫는다: 닫기 프레임을 보내고, 뷰어가 이미 보낸 것(ping 등)을 읽어 버린다.
/// 안 읽은 데이터가 남은 채 소켓을 닫으면 Windows가 연결을 리셋해서, 뷰어가 auth_fail을 못 받고
/// '연결 끊김'으로 여겨 자동으로 다시 붙는다.
async fn close_gracefully(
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
    if first["t"].as_str() != Some("auth") {
        return;
    }
    // 뷰어의 화면 언어 (오류 문장을 그 언어로 보낸다, 예전 뷰어는 보내지 않음 → 한국어)
    let lang = Lang::from_code(first["lang"].as_str().unwrap_or("")).unwrap_or(Lang::Ko);
    let ip_s = ip.to_string();
    let fail = |reason: &str| Message::Text(json!({"t": "auth_fail", "reason": reason}).to_string().into());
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
    };
    *app.live.lock().unwrap() = Value::Null;
    if let Some(old) = app.active.lock().unwrap().replace(me.clone()) {
        info!("새 접속({ip}) — 기존 접속({}) 종료", old.ip);
        old.kick();
    }
    info!("접속: {ip}");
    let c = &app.codecs;
    let codec = |names: &Vec<String>| json!({"encoders": names, "hw": names.iter().any(|n| n != crate::swenc::NAME)});
    // 웹 뷰어의 UDP 길 (같은 네트워크·Tailscale로 바로 들어온 접속에만)
    let wt = match &app.wt {
        Some(w) if direct => json!({"port": w.port, "hash": w.hash(), "ticket": wt_slot.ticket()}),
        _ => Value::Null,
    };
    let _ = out_tx.send(Out::Json(
        json!({
            "t": "auth_ok", "token": token, "host": app.hostname, "routes": crate::server::routes(&app),
            "codecs": {"h264": codec(&c.h264), "hevc": codec(&c.hevc), "av1": codec(&c.av1)},
            "encoders": c.h264, "audio": app.audio, "wt": wt,
            "ach": if route.expect { json!(route.key) } else { Value::Null },
        })
        .to_string(),
    ));

    // 보내기: 영상·제어 메시지를 하나씩 (WebSocket 쓰기는 한 곳에서만)
    let app_w = app.clone();
    let my_id = me.id;
    let wt_w = wt_slot.clone();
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
    let input = crate::input::InputThread::start();
    // 이 접속에서 해상도를 바꾼 모니터 (끊을 때 되돌린다)
    let mut changed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stream_thread: Option<std::thread::JoinHandle<()>> = None;
    let mut audio: Option<crate::audio::AudioStreamer> = None;
    // 뷰어 클립보드의 파일을 받은 폴더 (clipup_begin → clipup_done)
    let mut clip_root: Option<std::path::PathBuf> = None;
    let mut settings: Option<Settings> = None;
    while let Some(Ok(msg)) = rx.next().await {
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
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
            "kf" => shared.want_key.store(true, Ordering::Relaxed),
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
                let rect = *shared.rect.lock().unwrap();
                if rect.2 > 0 {
                    input.send(Cmd::MoveAbs(rect, m["x"].as_f64().unwrap_or(0.0), m["y"].as_f64().unwrap_or(0.0)));
                }
            }
            "mr" => input.send(Cmd::MoveRel(m["dx"].as_i64().unwrap_or(0) as i32, m["dy"].as_i64().unwrap_or(0) as i32)),
            "md" | "mu" => input.send(Cmd::Button(m["b"].as_i64().unwrap_or(-1) as i32, m["t"] == "md")),
            "wh" => input.send(Cmd::Wheel(m["dx"].as_i64().unwrap_or(0) as i32, m["dy"].as_i64().unwrap_or(0) as i32)),
            "kd" | "ku" => {
                if let Some(c) = m["c"].as_str() {
                    input.send(Cmd::Key(c.to_string(), m["t"] == "kd"));
                }
            }
            "combo" => {
                let keys: Vec<String> =
                    m["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(String::from)).take(6).collect();
                input.send(Cmd::Combo(keys));
            }
            "type" => input.send(Cmd::Type(m["text"].as_str().unwrap_or("").chars().take(10000).collect())),
            "rel" => input.send(Cmd::ReleaseAll),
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
                let (idx, dev) = shared.monitor.lock().unwrap().clone();
                if dev.is_empty() {
                    continue;
                }
                let (tx_r, rx_r) = tokio::sync::oneshot::channel();
                let (set, reset) = (m["t"] == "set_mode", m["reset"].as_bool() == Some(true));
                let (w, h) = (m["w"].as_u64().unwrap_or(0) as u32, m["h"].as_u64().unwrap_or(0) as u32);
                let was_changed = changed.contains(&dev);
                let d = dev.clone();
                input.send(Cmd::Run(Box::new(move || {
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
                            shared.want_key.store(true, Ordering::Relaxed);
                        }
                        v["t"] = json!("modes");
                        v["monitor"] = json!(idx);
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
                    stream_thread = Some(stream::spawn(s, shared.clone(), out_tx.clone(), app.codecs.clone()));
                } else {
                    *shared.pending.lock().unwrap() = Some(s);
                }
            }
            other => {
                if !other.is_empty() {
                    warn!("아직 처리하지 않는 메시지: {other}");
                }
            }
        }
    }

    // --- 끝: 바꾼 해상도 되돌리기, 눌린 키·버튼은 입력 스레드가 모두 뗀다 ---
    for dev in changed.drain() {
        input.send(Cmd::Run(Box::new(move || crate::display::restore(&dev))));
    }
    drop(input);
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
