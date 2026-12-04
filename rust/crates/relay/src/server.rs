//! 중계 서버: 호스트 등록표, 접속 요청 → 호스트에 알림 → 호스트의 데이터 연결과 이어 붙이기.
//!
//! - 손잡기는 10초 안에 끝나야 하고, 키가 틀리면 그 IP는 실패가 쌓여 잠깐 막힌다
//! - 같은 ID로 호스트가 다시 등록하면 예전 등록을 대신한다 (다시 연결된 호스트)
//! - 제어 연결은 25초마다 ping, 70초 동안 아무것도 안 오면 끊는다
//! - 이어 붙인 뒤에는 바이트만 옮긴다 (안쪽은 호스트와 접속 기기 사이의 TLS)
//! - 직접 연결 돕기: 같은 포트의 UDP로 바깥 주소를 알려 주고(reflect), role "punch"로 양쪽의 후보 주소를 바꿔 준다.
//!   그 뒤의 구멍 뚫기와 QUIC은 기기끼리 (p2p.rs) — 중계 서버는 영상이 지나가지 않는다
//! - 브라우저: 같은 TCP 포트로 TLS 첫 인사(0x16)가 오면 주소 이름의 "<ID>-<꼬리표>"로 호스트를 고르고, 브라우저를 허용한
//!   호스트에게만 이어 준다. TLS는 풀지 않는다 (proto.rs 브라우저 부분)

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};

use crate::proto::{self, MAGIC, MAX_LINE};

const HANDSHAKE: Duration = Duration::from_secs(10);
const ACCEPT_WAIT: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(25);
const SILENT: Duration = Duration::from_secs(70);
/// IP별 인증 실패: 10분 안에 이만큼이면 그 10분이 끝날 때까지 막음
const MAX_FAILS: u32 = 20;
const FAIL_WINDOW: Duration = Duration::from_secs(600);
/// 호스트 하나에 동시에 기다리는 접속
const MAX_PENDING: usize = 8;

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ServerCfg {
    pub bind: String,
    pub port: u16,
    pub key: Vec<u8>,
}

struct HostReg {
    epoch: u64,
    tx: mpsc::UnboundedSender<Value>,
    /// 브라우저 접속도 받는 호스트 (호스트 설정, 기본 꺼짐)
    web: bool,
}

struct Pending {
    host: String,
    tx: oneshot::Sender<TcpStream>,
}

/// 직접 연결 요청: 호스트의 후보 주소를 기다리는 접속 기기
struct PunchWait {
    host: String,
    tx: oneshot::Sender<Value>,
}

pub struct Server {
    key: Vec<u8>,
    log: Log,
    hosts: Mutex<HashMap<String, HostReg>>,
    pending: Mutex<HashMap<String, Pending>>,
    punches: Mutex<HashMap<String, PunchWait>>,
    fails: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    epoch: AtomicU64,
    sessions: AtomicUsize,
}

/// 메인 창에 보여 줄 것
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub hosts: usize,
    pub sessions: usize,
}

impl Server {
    pub fn new(key: Vec<u8>, log: Log) -> Arc<Server> {
        Arc::new(Server {
            key,
            log,
            hosts: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            punches: Mutex::new(HashMap::new()),
            fails: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
            sessions: AtomicUsize::new(0),
        })
    }

    pub fn stats(&self) -> Stats {
        Stats { hosts: self.hosts.lock().unwrap().len(), sessions: self.sessions.load(Ordering::Relaxed) }
    }

    /// 포트를 열고 끝없이 받는다 (포트를 못 열면 오류)
    pub async fn serve(self: Arc<Self>, bind: &str, port: u16) -> Result<(), String> {
        let addr: SocketAddr = format!("{bind}:{port}").parse().map_err(|e| format!("주소: {e}"))?;
        let listener = TcpListener::bind(addr).await.map_err(|e| format!("포트 {port}을 열 수 없음: {e}"))?;
        (self.log)(&format!("중계 서버 시작: {addr}"));
        // 같은 포트의 UDP: 바깥 주소 알려 주기 (직접 연결용 — 못 열면 직접 연결만 안 되고 중계는 그대로)
        match UdpSocket::bind(addr).await {
            Ok(u) => {
                tokio::spawn(reflect(u));
            }
            Err(e) => (self.log)(&format!("UDP {port}을 열 수 없음 (직접 연결 안 됨): {e}")),
        }
        loop {
            let (s, peer) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let _ = s.set_nodelay(true);
            let me = self.clone();
            tokio::spawn(async move { me.conn(s, peer.ip().to_canonical()).await });
        }
    }

    fn locked(&self, ip: IpAddr) -> bool {
        let mut f = self.fails.lock().unwrap();
        f.retain(|_, (_, t)| t.elapsed() < FAIL_WINDOW);
        f.get(&ip).is_some_and(|(n, _)| *n >= MAX_FAILS)
    }

    fn failed(&self, ip: IpAddr) {
        let mut f = self.fails.lock().unwrap();
        let e = f.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        if e.0 == MAX_FAILS {
            (self.log)(&format!("키가 계속 틀려서 잠시 막음: {ip}"));
        }
    }

    async fn conn(self: Arc<Self>, mut s: TcpStream, ip: IpAddr) {
        if self.locked(ip) {
            return;
        }
        // 첫 바이트로 가른다: 브라우저의 TLS 첫 인사 / 들락 손잡기
        let mut b = [0u8; 1];
        match tokio::time::timeout(HANDSHAKE, s.peek(&mut b)).await {
            Ok(Ok(1)) if b[0] == proto::TLS_HANDSHAKE => return self.web(s, ip).await,
            Ok(Ok(1)) => {}
            _ => return,
        }
        // 손잡기
        let req = match tokio::time::timeout(HANDSHAKE, self.handshake(&mut s)).await {
            Ok(Ok(v)) => v,
            Ok(Err(HsErr::Denied)) => {
                self.failed(ip);
                let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "denied"})).await;
                return;
            }
            _ => return, // 들락이 아닌 연결(포트 스캔 등)이나 시간 초과는 조용히 끊는다
        };
        let id = req["id"].as_str().unwrap_or("").to_string();
        match req["role"].as_str().unwrap_or("") {
            "host" => self.host(s, id, ip, req["web"].as_bool() == Some(true)).await,
            "connect" => self.join(s, id, ip, None).await,
            "accept" => self.accept(s, id, req["session"].as_str().unwrap_or("").to_string()).await,
            "punch" => self.punch(s, id, ip, req["cands"].clone()).await,
            _ => {}
        }
    }

    async fn handshake(&self, s: &mut TcpStream) -> Result<Value, HsErr> {
        let magic = proto::read_line(s, 64).await.map_err(|_| HsErr::Other)?;
        if magic.trim_end_matches('\r') != MAGIC {
            return Err(HsErr::Other);
        }
        let nonce = proto::token();
        proto::write_line(s, &json!({"nonce": nonce})).await.map_err(|_| HsErr::Other)?;
        let line = proto::read_line(s, MAX_LINE).await.map_err(|_| HsErr::Other)?;
        let req: Value = serde_json::from_str(&line).map_err(|_| HsErr::Other)?;
        let (role, id, session) = (
            req["role"].as_str().unwrap_or(""),
            req["id"].as_str().unwrap_or(""),
            req["session"].as_str().unwrap_or(""),
        );
        let want = proto::mac_hex(&self.key, &nonce, role, id, session);
        if !proto::same(req["mac"].as_str().unwrap_or(""), &want) {
            return Err(HsErr::Denied);
        }
        if proto::normalize_id(id).as_deref() != Some(id) {
            return Err(HsErr::Other);
        }
        Ok(req)
    }

    /// 호스트의 제어 연결: 등록해 두고 접속 요청을 알려 준다
    async fn host(self: Arc<Self>, mut s: TcpStream, id: String, ip: IpAddr, web: bool) {
        let epoch = self.epoch.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let replaced = self.hosts.lock().unwrap().insert(id.clone(), HostReg { epoch, tx, web }).is_some();
        // "web": 이 중계 서버는 브라우저 접속을 이어 줄 수 있음 (예전 중계 서버는 이 값이 없다 → 호스트가 알림)
        if proto::write_line(&mut s, &json!({"ok": true, "web": true})).await.is_err() {
            self.unregister(&id, epoch);
            return;
        }
        (self.log)(&format!(
            "호스트 등록: {id} ({ip}){}{}",
            if web { " — 브라우저도 받음" } else { "" },
            if replaced { " — 예전 연결을 대신함" } else { "" }
        ));
        let (rd, mut wr) = s.into_split();
        let mut lines = tokio::io::BufReader::new(rd).lines();
        let mut ping = tokio::time::interval(PING);
        let mut last = Instant::now();
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(v) => if proto::write_line(&mut wr, &v).await.is_err() { break },
                    None => break, // 같은 ID의 새 등록이 대신함
                },
                _ = ping.tick() => {
                    if last.elapsed() > SILENT || proto::write_line(&mut wr, &json!({"t": "ping"})).await.is_err() {
                        break;
                    }
                }
                l = lines.next_line() => match l {
                    Ok(Some(line)) => {
                        last = Instant::now();
                        // 직접 연결: 호스트가 자기 후보 주소로 답함 → 기다리는 접속 기기에게
                        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                        if v["t"] == "punch_reply" {
                            let session = v["session"].as_str().unwrap_or("");
                            let w = self.punches.lock().unwrap().remove(session);
                            if let Some(w) = w.filter(|w| w.host == id) {
                                let _ = w.tx.send(v);
                            }
                        }
                    }
                    _ => break,
                },
            }
        }
        if self.unregister(&id, epoch) {
            (self.log)(&format!("호스트 연결 끊김: {id}"));
        }
    }

    /// 등록을 지운다 (그사이 새로 등록한 것이면 그대로) — 지웠으면 true
    fn unregister(&self, id: &str, epoch: u64) -> bool {
        let mut h = self.hosts.lock().unwrap();
        if h.get(id).is_some_and(|r| r.epoch == epoch) {
            h.remove(id);
            true
        } else {
            false
        }
    }

    /// 브라우저: TLS 첫 인사(ClientHello)를 다 모아서 주소 이름으로 호스트를 고른다. 모은 바이트는 호스트에 그대로 넘긴다
    async fn web(self: Arc<Self>, mut s: TcpStream, ip: IpAddr) {
        let hello = tokio::time::timeout(HANDSHAKE, async {
            let mut buf = Vec::with_capacity(2048);
            let mut tmp = [0u8; 4096];
            loop {
                let n = s.read(&mut tmp).await.ok()?;
                if n == 0 {
                    return None;
                }
                buf.extend_from_slice(&tmp[..n]);
                match proto::sni(&buf) {
                    proto::Sni::Incomplete => continue,
                    proto::Sni::Name(name) => return Some((buf, Some(name))),
                    proto::Sni::NoName => return Some((buf, None)),
                }
            }
        })
        .await;
        let Ok(Some((hello, name))) = hello else { return };
        // 이름이 없거나(IP 주소로 엶·포트 스캔) 꼬리표가 틀리면 실패로 센다 — 계속되면 그 IP를 잠시 막음
        let Some((id, tag)) = name.as_deref().and_then(proto::web_label) else {
            self.failed(ip);
            return;
        };
        if !proto::same(&tag, &proto::web_tag(&self.key, &id)) {
            self.failed(ip);
            return;
        }
        self.join(s, id, ip, Some(hello)).await;
    }

    /// 접속 기기(창 앱) / 브라우저(hello = 이미 받은 TLS 첫 인사): 호스트에게 알리고, 호스트가 데이터 연결로 붙으면
    /// 둘을 이어 붙인다. 브라우저에게는 손잡기 줄을 쓰지 않는다 (바로 TLS가 오가야 하므로 실패하면 그냥 끊음)
    async fn join(self: Arc<Self>, mut s: TcpStream, id: String, ip: IpAddr, hello: Option<Vec<u8>>) {
        let web = hello.is_some();
        let host_tx = self.hosts.lock().unwrap().get(&id).filter(|r| !web || r.web).map(|r| r.tx.clone());
        let Some(host_tx) = host_tx else {
            if !web {
                let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "offline"})).await;
            }
            return;
        };
        let session = proto::token();
        let (tx, rx) = oneshot::channel();
        let busy = {
            let mut p = self.pending.lock().unwrap();
            let busy = p.values().filter(|x| x.host == id).count() >= MAX_PENDING;
            if !busy {
                p.insert(session.clone(), Pending { host: id.clone(), tx });
            }
            busy
        };
        if busy {
            if !web {
                let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "busy"})).await;
            }
            return;
        }
        let _ = host_tx.send(json!({"t": "incoming", "session": session, "ip": ip.to_string(), "web": web}));
        let mut hs = match tokio::time::timeout(ACCEPT_WAIT, rx).await {
            Ok(Ok(hs)) => hs,
            _ => {
                self.pending.lock().unwrap().remove(&session);
                if !web {
                    let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "timeout"})).await;
                }
                return;
            }
        };
        let started = match &hello {
            None => proto::write_line(&mut s, &json!({"ok": true})).await.is_ok(),
            // 브라우저가 보낸 TLS 첫 인사를 호스트에게 먼저 (호스트 쪽에서 보면 브라우저가 바로 붙은 것과 같다)
            Some(h) => hs.write_all(h).await.is_ok(),
        };
        if !started {
            return;
        }
        let what = if web { "연결(브라우저)" } else { "연결" };
        self.sessions.fetch_add(1, Ordering::Relaxed);
        (self.log)(&format!("{what}: {ip} → {id}"));
        let t0 = Instant::now();
        let r = tokio::io::copy_bidirectional(&mut s, &mut hs).await;
        self.sessions.fetch_sub(1, Ordering::Relaxed);
        let (up, down) = r.unwrap_or((0, 0));
        (self.log)(&format!(
            "{what} 끝: {ip} → {id} ({:.0}초, 보냄 {:.1} MB, 받음 {:.1} MB)",
            t0.elapsed().as_secs_f64(),
            up as f64 / 1e6,
            down as f64 / 1e6
        ));
    }

    /// 직접 연결 요청 (접속 기기): 호스트에게 후보 주소를 넘기고, 호스트의 후보 주소를 받아서 돌려준다.
    /// 그다음 구멍 뚫기는 기기끼리 한다
    async fn punch(self: Arc<Self>, mut s: TcpStream, id: String, ip: IpAddr, cands: Value) {
        let host_tx = self.hosts.lock().unwrap().get(&id).map(|r| r.tx.clone());
        let Some(host_tx) = host_tx else {
            let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "offline"})).await;
            return;
        };
        let session = proto::token();
        let (tx, rx) = oneshot::channel();
        let busy = {
            let mut p = self.punches.lock().unwrap();
            let busy = p.values().filter(|x| x.host == id).count() >= MAX_PENDING;
            if !busy {
                p.insert(session.clone(), PunchWait { host: id.clone(), tx });
            }
            busy
        };
        if busy {
            let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "busy"})).await;
            return;
        }
        let cands = proto::cands_json(&proto::parse_cands(&cands));
        let _ = host_tx.send(json!({"t": "punch", "session": session, "ip": ip.to_string(), "cands": cands}));
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(v)) => {
                let hc = proto::cands_json(&proto::parse_cands(&v["cands"]));
                let _ = proto::write_line(&mut s, &json!({"ok": true, "session": session, "cands": hc})).await;
            }
            _ => {
                self.punches.lock().unwrap().remove(&session);
                let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "timeout"})).await;
            }
        }
    }

    /// 호스트의 데이터 연결: 기다리는 접속에 넘긴다
    async fn accept(self: Arc<Self>, mut s: TcpStream, id: String, session: String) {
        let p = self.pending.lock().unwrap().remove(&session);
        let Some(p) = p.filter(|p| p.host == id) else {
            let _ = proto::write_line(&mut s, &json!({"ok": false, "error": "session"})).await;
            return;
        };
        if proto::write_line(&mut s, &json!({"ok": true})).await.is_ok() {
            let _ = p.tx.send(s);
        }
    }
}

/// UDP: 보낸 쪽의 바깥 주소를 알려 준다 (요청이 응답보다 커야 답함 — 증폭 공격에 못 쓰게)
async fn reflect(u: UdpSocket) {
    let mut buf = [0u8; 512];
    loop {
        let Ok((n, from)) = u.recv_from(&mut buf).await else {
            // (Windows는 ICMP 오류가 recv 오류로 올라온다 — 무시)
            tokio::time::sleep(Duration::from_millis(1)).await;
            continue;
        };
        if n >= proto::REFLECT_MIN && buf.starts_with(proto::REFLECT_Q) {
            let a = format!("{}{}", proto::REFLECT_A, from);
            let _ = u.send_to(a.as_bytes(), from).await;
        }
    }
}

enum HsErr {
    Denied,
    Other,
}

/// 중계 서버를 돌린다 (포트를 못 열면 오류로 끝남)
pub async fn run(cfg: ServerCfg, log: Log) -> Result<(), String> {
    Server::new(cfg.key, log).serve(&cfg.bind, cfg.port).await
}
