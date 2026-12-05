//! 중계 서버의 클라이언트 쪽: 접속 기기(블로킹 dial)와 호스트(등록 유지 루프).

use std::future::Future;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::proto::{self, MAGIC, MAX_LINE, RelayCfg, RelayError};

const CONNECT: Duration = Duration::from_secs(10);
/// 접속 기기가 손잡기를 기다리는 시간 (서버가 호스트를 최대 10초 기다림)
const DIAL_WAIT: Duration = Duration::from_secs(15);
/// 호스트 제어 연결: 서버가 25초마다 ping — 이만큼 조용하면 끊긴 것으로 보고 다시 연결
const SILENT: Duration = Duration::from_secs(70);

fn proto_err(e: impl std::fmt::Display) -> RelayError {
    RelayError::Protocol(e.to_string())
}

/// 서버의 답 → ok면 그 JSON
fn check(line: &str) -> Result<Value, RelayError> {
    let v: Value = serde_json::from_str(line).map_err(proto_err)?;
    if v["ok"].as_bool() == Some(true) {
        Ok(v)
    } else {
        Err(RelayError::from_code(v["error"].as_str().unwrap_or("?")))
    }
}

fn request(key: &[u8], nonce_line: &str, role: &str, id: &str, session: &str, extra: &Value) -> Result<Value, RelayError> {
    let hello: Value = serde_json::from_str(nonce_line).map_err(proto_err)?;
    let nonce = hello["nonce"].as_str().ok_or_else(|| proto_err("nonce 없음"))?;
    let mac = proto::mac_hex(key, nonce, role, id, session);
    let mut v = json!({"role": role, "id": id, "session": session, "mac": mac});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    Ok(v)
}

/// 손잡기 (비동기). ok면 서버의 답
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    key: &[u8],
    role: &str,
    id: &str,
    session: &str,
) -> Result<Value, RelayError> {
    handshake_with(s, key, role, id, session, &Value::Null).await
}

/// 손잡기 + 요청에 덧붙일 값 (직접 연결 요청의 후보 주소 등)
pub async fn handshake_with<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    key: &[u8],
    role: &str,
    id: &str,
    session: &str,
    extra: &Value,
) -> Result<Value, RelayError> {
    use tokio::io::AsyncWriteExt;
    s.write_all(format!("{MAGIC}\n").as_bytes()).await.map_err(proto_err)?;
    let hello = proto::read_line(s, MAX_LINE).await.map_err(proto_err)?;
    proto::write_line(s, &request(key, &hello, role, id, session, extra)?).await.map_err(proto_err)?;
    check(&proto::read_line(s, MAX_LINE).await.map_err(proto_err)?)
}

/// 손잡기 (블로킹)
pub fn handshake_blocking(s: &mut std::net::TcpStream, key: &[u8], role: &str, id: &str, session: &str) -> Result<Value, RelayError> {
    use std::io::Write;
    s.write_all(format!("{MAGIC}\n").as_bytes()).map_err(proto_err)?;
    let hello = proto::read_line_blocking(s, MAX_LINE).map_err(proto_err)?;
    proto::write_line_blocking(s, &request(key, &hello, role, id, session, &Value::Null)?).map_err(proto_err)?;
    check(&proto::read_line_blocking(s, MAX_LINE).map_err(proto_err)?)
}

fn resolve(addr: &str) -> Result<Vec<SocketAddr>, RelayError> {
    let v: Vec<SocketAddr> = addr.to_socket_addrs().map_err(|e| RelayError::Connect(e.to_string()))?.collect();
    if v.is_empty() {
        return Err(RelayError::Connect(format!("{addr}: 주소를 찾지 못함")));
    }
    Ok(v)
}

/// 접속 기기: 중계 서버를 거쳐 그 ID의 호스트로 가는 TCP 연결.
/// 돌려받은 소켓은 호스트와 바로 이어져 있다 (그 위에서 지금처럼 TLS + HTTP/WebSocket).
pub fn dial_blocking(cfg: &RelayCfg, id: &str) -> Result<std::net::TcpStream, RelayError> {
    dial_blocking_timeout(cfg, id, CONNECT, DIAL_WAIT)
}

/// 시간 제한을 지정해 중계 서버를 거쳐 호스트로 연결한다 (지연 측정 등)
pub fn dial_blocking_timeout(
    cfg: &RelayCfg,
    id: &str,
    connect_timeout: Duration,
    wait_timeout: Duration,
) -> Result<std::net::TcpStream, RelayError> {
    let mut last = RelayError::Connect(cfg.addr.clone());
    for a in resolve(&cfg.addr)? {
        match std::net::TcpStream::connect_timeout(&a, connect_timeout) {
            Ok(mut s) => {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(wait_timeout));
                let _ = s.set_write_timeout(Some(wait_timeout));
                handshake_blocking(&mut s, &cfg.key, "connect", id, "")?;
                let _ = s.set_read_timeout(None);
                let _ = s.set_write_timeout(None);
                return Ok(s);
            }
            Err(e) => last = RelayError::Connect(e.to_string()),
        }
    }
    Err(last)
}

pub(crate) async fn tcp(addr: &str) -> Result<TcpStream, RelayError> {
    tcp_timeout(addr, CONNECT).await
}

pub(crate) async fn tcp_timeout(addr: &str, connect_timeout: Duration) -> Result<TcpStream, RelayError> {
    let addrs = resolve(addr)?;
    let mut last = RelayError::Connect(addr.to_string());
    for a in addrs {
        match tokio::time::timeout(connect_timeout, TcpStream::connect(a)).await {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) => last = RelayError::Connect(e.to_string()),
            Err(_) => last = RelayError::Connect(format!("{addr}: 시간 초과")),
        }
    }
    Err(last)
}

/// 호스트 등록 상태 (메인 창에 보여 줌)
#[derive(Clone, Debug, PartialEq)]
pub enum LinkState {
    Connecting,
    Connected,
    /// 등록은 됐지만 중계 서버가 예전 버전이라 브라우저 접속을 이어 주지 못함 (브라우저를 허용했을 때만, Connected 다음에)
    WebOld,
    Failed(RelayError),
}

/// 들어온 접속을 받는 쪽: (이어진 소켓, 접속 기기의 실제 IP)
pub type OnConn = Arc<dyn Fn(TcpStream, IpAddr) + Send + Sync>;
pub type OnState = Arc<dyn Fn(LinkState) + Send + Sync>;

/// 접속 기기의 직접 연결 요청
pub struct PunchReq {
    pub session: String,
    /// 접속 기기의 바깥 IP (중계 서버가 본 것)
    pub ip: IpAddr,
    /// 접속 기기의 후보 주소
    pub cands: Vec<SocketAddr>,
}

/// 직접 연결 요청을 받는 쪽 (호스트): 자기 후보 주소를 돌려주고, 구멍 뚫기·QUIC은 뒤에서 이어서 한다.
/// 직접 연결을 하지 않으면 빈 목록
pub type OnPunch = Arc<dyn Fn(PunchReq) -> Pin<Box<dyn Future<Output = Vec<SocketAddr>> + Send>> + Send + Sync>;

/// 호스트: 중계 서버에 등록해 두고, 접속이 오면 데이터 연결을 열어서 on_conn에 넘긴다. 끝나지 않음 (끊기면 다시 연결).
/// on_punch가 있으면 직접 연결 요청에도 답한다. web이면 브라우저 접속도 받겠다고 등록한다 (중계 서버가 꼬리표를 확인한 것만 옴)
pub async fn host_loop(cfg: RelayCfg, id: String, web: bool, on_state: OnState, on_conn: OnConn, on_punch: Option<OnPunch>) {
    let mut backoff = 1u64;
    loop {
        on_state(LinkState::Connecting);
        let t0 = Instant::now();
        let r = control(&cfg, &id, web, &on_state, &on_conn, &on_punch).await;
        if t0.elapsed() > Duration::from_secs(60) {
            backoff = 1; // 한동안 잘 붙어 있었으면 바로 다시
        }
        on_state(LinkState::Failed(r.err().unwrap_or(RelayError::Connect("끊김".into()))));
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn control(cfg: &RelayCfg, id: &str, web: bool, on_state: &OnState, on_conn: &OnConn, on_punch: &Option<OnPunch>) -> Result<(), RelayError> {
    let mut s = tcp(&cfg.addr).await?;
    let extra = if web { json!({"web": true}) } else { Value::Null };
    let ok = tokio::time::timeout(CONNECT, handshake_with(&mut s, &cfg.key, "host", id, "", &extra))
        .await
        .map_err(|_| RelayError::Connect("손잡기 시간 초과".into()))??;
    on_state(LinkState::Connected);
    if web && ok["web"] != true {
        on_state(LinkState::WebOld);
    }
    let (rd, mut wr) = s.into_split();
    let mut lines = tokio::io::BufReader::new(rd).lines();
    // 직접 연결 답(punch_reply)은 다른 작업에서 만들어지므로 통로로 받아서 쓴다
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    loop {
        let line = tokio::select! {
            l = tokio::time::timeout(SILENT, lines.next_line()) => match l {
                Ok(Ok(Some(l))) => l,
                Ok(Ok(None)) => return Err(RelayError::Connect("중계 서버가 연결을 끊음".into())),
                Ok(Err(e)) => return Err(RelayError::Connect(e.to_string())),
                Err(_) => return Err(RelayError::Connect("중계 서버 응답 없음".into())),
            },
            Some(v) = out_rx.recv() => {
                let _ = proto::write_line(&mut wr, &v).await;
                continue;
            }
        };
        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        match v["t"].as_str() {
            Some("ping") => {
                let _ = proto::write_line(&mut wr, &json!({"t": "pong"})).await;
            }
            Some("punch") => {
                let req = PunchReq {
                    session: v["session"].as_str().unwrap_or("").to_string(),
                    ip: v["ip"].as_str().and_then(|s| s.parse().ok()).unwrap_or(IpAddr::from([0, 0, 0, 0])),
                    cands: proto::parse_cands(&v["cands"]),
                };
                let session = req.session.clone();
                let (on_punch, out_tx) = (on_punch.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let cands = match on_punch {
                        Some(f) => f(req).await,
                        None => Vec::new(),
                    };
                    let _ = out_tx.send(json!({"t": "punch_reply", "session": session, "cands": proto::cands_json(&cands)}));
                });
            }
            Some("incoming") => {
                let session = v["session"].as_str().unwrap_or("").to_string();
                let ip: IpAddr = v["ip"].as_str().and_then(|s| s.parse().ok()).unwrap_or(IpAddr::from([0, 0, 0, 0]));
                let (cfg, id, on_conn) = (cfg.clone(), id.to_string(), on_conn.clone());
                tokio::spawn(async move {
                    if let Ok(mut s) = tcp(&cfg.addr).await {
                        if let Ok(Ok(_)) = tokio::time::timeout(CONNECT, handshake(&mut s, &cfg.key, "accept", &id, &session)).await {
                            on_conn(s, ip);
                        }
                    }
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn start_server(key: Vec<u8>) -> u16 {
        // 빈 포트를 하나 얻어서 그 포트로
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let srv = Server::new(key, Arc::new(|_: &str| {}));
        tokio::spawn(async move { srv.serve("127.0.0.1", port).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        port
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relay_end_to_end() {
        let key = proto::decode_key(&proto::new_key()).unwrap();
        let port = start_server(key.clone()).await;
        let cfg = RelayCfg { addr: format!("127.0.0.1:{port}"), key: key.clone() };

        // 호스트: 받은 연결에 "hello <ip>"를 쓰고, 받은 것을 그대로 돌려준다
        let states = Arc::new(Mutex::new(Vec::new()));
        let st = states.clone();
        let on_state: OnState = Arc::new(move |s| st.lock().unwrap().push(s));
        let on_conn: OnConn = Arc::new(|mut s, ip| {
            tokio::spawn(async move {
                s.write_all(format!("hello {ip}\n").as_bytes()).await.unwrap();
                let mut b = [0u8; 5];
                s.read_exact(&mut b).await.unwrap();
                s.write_all(&b).await.unwrap();
            });
        });
        tokio::spawn(host_loop(cfg.clone(), "123456789".into(), false, on_state, on_conn, None));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(states.lock().unwrap().contains(&LinkState::Connected));

        // 접속 기기 (블로킹)
        let c = cfg.clone();
        let got = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut s = dial_blocking(&c, "123456789").unwrap();
            let line = proto::read_line_blocking(&mut s, 100).unwrap();
            s.write_all(b"12345").unwrap();
            let mut b = [0u8; 5];
            s.read_exact(&mut b).unwrap();
            (line, b)
        })
        .await
        .unwrap();
        assert_eq!(got.0, "hello 127.0.0.1");
        assert_eq!(&got.1, b"12345");

        // 없는 ID, 틀린 키
        let c = cfg.clone();
        let r = tokio::task::spawn_blocking(move || dial_blocking(&c, "987654321").err()).await.unwrap();
        assert_eq!(r, Some(RelayError::Offline));
        let bad = RelayCfg { addr: cfg.addr.clone(), key: proto::decode_key(&proto::new_key()).unwrap() };
        let r = tokio::task::spawn_blocking(move || dial_blocking(&bad, "123456789").err()).await.unwrap();
        assert_eq!(r, Some(RelayError::Denied));
    }

    /// 브라우저: 중계 서버가 TLS 첫 인사의 주소 이름("<ID>-<꼬리표>.…")으로 호스트를 고르고,
    /// TLS 자체는 브라우저와 호스트 사이에서 그대로 된다 (호스트 인증서로 손잡기가 끝까지 됨)
    #[cfg(feature = "p2p")]
    #[tokio::test(flavor = "multi_thread")]
    async fn browser_through_relay() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        let key = proto::decode_key(&proto::new_key()).unwrap();
        let port = start_server(key.clone()).await;
        let cfg = RelayCfg { addr: format!("127.0.0.1:{port}"), key: key.clone() };
        let name = |id: &str| format!("{id}-{}.127-0-0-1.sslip.io", proto::web_tag(&key, id));

        // 호스트의 자체 서명 인증서
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["*.127-0-0-1.sslip.io".to_string()]).unwrap().self_signed(&kp).unwrap();
        let cert_der: CertificateDer<'static> = cert.der().clone();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert_der.clone()], PrivateKeyDer::Pkcs8(kp.serialize_der().into()))
                .unwrap(),
        );

        // 호스트 둘: 브라우저 허용(123456789) / 안 함(111222333). TLS로 받은 5바이트를 그대로 돌려준다
        let states = Arc::new(Mutex::new(Vec::new()));
        for (id, web) in [("123456789", true), ("111222333", false)] {
            let sc = server_cfg.clone();
            let on_conn: OnConn = Arc::new(move |s, _ip| {
                let sc = sc.clone();
                let s = s.into_std().unwrap();
                s.set_nonblocking(false).unwrap();
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut t = rustls::StreamOwned::new(rustls::ServerConnection::new(sc).unwrap(), s);
                    let mut b = [0u8; 5];
                    if t.read_exact(&mut b).is_ok() {
                        let _ = t.write_all(&b);
                        let _ = t.flush();
                    }
                });
            });
            let st = states.clone();
            let on_state: OnState = Arc::new(move |s| st.lock().unwrap().push(s));
            tokio::spawn(host_loop(cfg.clone(), id.into(), web, on_state, on_conn, None));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(states.lock().unwrap().contains(&LinkState::Connected));
        assert!(!states.lock().unwrap().contains(&LinkState::WebOld), "새 중계 서버는 브라우저를 이어 줌");

        // 브라우저 (블로킹): 그 이름으로 TLS → 5바이트 보내고 돌려받기
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let browse = move |sni: String| -> Option<[u8; 5]> {
            use std::io::{Read, Write};
            let s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
            s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
            let conn = rustls::ClientConnection::new(client_cfg.clone(), ServerName::try_from(sni).ok()?).ok()?;
            let mut t = rustls::StreamOwned::new(conn, s);
            t.write_all(b"12345").ok()?;
            let mut b = [0u8; 5];
            t.read_exact(&mut b).ok()?;
            Some(b)
        };
        let run = |n: String| {
            let b = browse.clone();
            tokio::task::spawn_blocking(move || b(n))
        };
        assert_eq!(run(name("123456789")).await.unwrap(), Some(*b"12345"), "올바른 주소 → 호스트와 TLS");
        let wrong = if proto::web_tag(&key, "123456789") == "aaaaaa" { "bbbbbb" } else { "aaaaaa" };
        assert_eq!(run(format!("123456789-{wrong}.127-0-0-1.sslip.io")).await.unwrap(), None, "꼬리표 틀림");
        assert_eq!(run(name("111222333")).await.unwrap(), None, "브라우저를 허용하지 않은 호스트");
        assert_eq!(run(name("987654321")).await.unwrap(), None, "없는 호스트");
        // 창 앱 접속은 그대로
        let c = cfg.clone();
        let r = tokio::task::spawn_blocking(move || dial_blocking(&c, "123456789").is_ok()).await.unwrap();
        assert!(r);
    }
}
