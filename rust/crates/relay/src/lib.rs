//! 들락 중계 (공유기·방화벽 너머 연결).
//!
//! ```text
//! 접속 기기 ──TCP──▶ 중계 서버 ◀──TCP(바깥으로)── 호스트
//!      └──── 그 안에서 지금과 같은 TLS(호스트 인증서 지문 확인) + WebSocket ────┘
//! ```
//! - 호스트는 중계 서버에 바깥으로 연결해서 ID로 등록해 둔다 (role "host", 제어 연결)
//! - 접속 기기가 그 ID로 오면(role "connect") 중계 서버가 호스트에게 알리고, 호스트가 연결을 하나 더 열어 와서
//!   (role "accept") 둘을 이어 붙인다. 그 뒤로는 바이트만 전달 → 중계 서버는 내용을 볼 수 없다 (안쪽 TLS가 종단 간)
//! - 중계 키는 보내지 않고 HMAC 도전-응답으로 증명한다 (proto.rs)
//!
//! 플랫폼과 무관한 코드만 둔다 (리눅스 서버용 deullak-relay도 같이 쓴다).

pub mod client;
pub mod proto;
pub mod server;

#[cfg(feature = "p2p")]
pub mod p2p;

pub use proto::{RelayCfg, RelayError};
