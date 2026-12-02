//! 들락 중계 서버만 따로 실행 (리눅스 서버, 또는 개발 중 시험).
//!
//! 사용: deullak-relay [--port 8444] [--bind 0.0.0.0] [--key-file relay.key] [--public 내서버주소]
//!   - 키 파일이 없으면 새 키를 만들어 저장한다 (그 파일은 비밀번호처럼 지킬 것)
//!   - 시작하면 각 기기의 들락 설정에 넣을 연결 문자열 "주소:포트#키"를 보여 준다

use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let get = |k: &str| a.iter().position(|x| x == k).and_then(|i| a.get(i + 1)).cloned();
    if a.iter().any(|x| x == "--help" || x == "-h") {
        println!("deullak-relay [--port 8444] [--bind 0.0.0.0] [--key-file relay.key] [--public <address>]");
        return;
    }
    let port: u16 = get("--port").and_then(|p| p.parse().ok()).unwrap_or(relay::proto::DEFAULT_PORT);
    let bind = get("--bind").unwrap_or_else(|| "0.0.0.0".into());
    let key_file = PathBuf::from(get("--key-file").unwrap_or_else(|| "relay.key".into()));
    let key_text = match std::fs::read_to_string(&key_file) {
        Ok(s) => s.trim().to_string(),
        Err(_) => {
            let k = relay::proto::new_key();
            if let Err(e) = std::fs::write(&key_file, &k) {
                eprintln!("키 파일을 쓸 수 없습니다 ({}): {e}", key_file.display());
                std::process::exit(1);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600));
            }
            eprintln!("새 중계 키를 만들었습니다: {}", key_file.display());
            k
        }
    };
    let Some(key) = relay::proto::decode_key(&key_text) else {
        eprintln!("키 파일 내용이 올바르지 않습니다: {}", key_file.display());
        std::process::exit(1);
    };
    let public = get("--public").unwrap_or_else(|| "<이 서버 주소>".into());
    let cfg = relay::RelayCfg { addr: format!("{public}:{port}"), key: key.clone() };
    eprintln!("연결 문자열 (각 기기의 들락 설정 → 인터넷 너머 연결에 붙여 넣기):\n  {}", cfg.string());

    let log: relay::server::Log = Arc::new(|s: &str| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        eprintln!("[{t}] {s}");
    });
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio");
    if let Err(e) = rt.block_on(relay::server::run(relay::server::ServerCfg { bind, port, key }, log)) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
