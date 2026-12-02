//! "이 PC를 중계 서버로": 설치된 호스팅 서비스 프로세스 안에서 중계 서버를 돌린다 (agent가 다시 시작해도 안 끊김).
//!
//! 설정이 바뀔 때마다 그 설정으로 새 tokio 런타임을 띄우고 예전 것은 통째로 내린다
//! (듣던 포트, 등록된 호스트, 이어 붙인 연결이 모두 같이 끝남 → 호스트들은 새 서버에 다시 등록).

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};

/// 메인 창에 보여 줄 상태
#[derive(Clone, Default)]
pub struct Status {
    pub running: bool,
    pub port: u16,
    pub error: String,
    server: Option<Arc<relay::server::Server>>,
}

impl Status {
    pub fn stats(&self) -> relay::server::Stats {
        self.server.as_ref().map(|s| s.stats()).unwrap_or_default()
    }
}

pub struct Handle {
    tx: Sender<Option<(u16, Vec<u8>)>>,
    pub status: Arc<Mutex<Status>>,
}

impl Handle {
    /// 켜기(포트, 키) / 끄기(None)
    pub fn apply(&self, cfg: Option<(u16, Vec<u8>)>) {
        let _ = self.tx.send(cfg);
    }
}

pub fn start() -> Handle {
    let (tx, rx) = channel::<Option<(u16, Vec<u8>)>>();
    let status = Arc::new(Mutex::new(Status::default()));
    let st = status.clone();
    let _ = std::thread::Builder::new().name("relay-server".into()).spawn(move || {
        let mut current: Option<tokio::runtime::Runtime> = None;
        while let Ok(cfg) = rx.recv() {
            if let Some(rt) = current.take() {
                rt.shutdown_background();
                info!("중계 서버 멈춤");
            }
            *st.lock().unwrap() = Status::default();
            let Some((port, key)) = cfg else { continue };
            let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    st.lock().unwrap().error = e.to_string();
                    continue;
                }
            };
            let log: relay::server::Log = Arc::new(|s: &str| info!("중계: {s}"));
            let server = relay::server::Server::new(key, log);
            *st.lock().unwrap() = Status { running: true, port, error: String::new(), server: Some(server.clone()) };
            let st2 = st.clone();
            rt.spawn(async move {
                if let Err(e) = server.serve("0.0.0.0", port).await {
                    warn!("중계 서버: {e}");
                    let mut s = st2.lock().unwrap();
                    s.running = false;
                    s.error = e;
                }
            });
            current = Some(rt);
        }
    });
    Handle { tx, status }
}
