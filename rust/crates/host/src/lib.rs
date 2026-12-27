//! 호스트 엔진 (Rust로 새로 작성 중). 지금은 화면 캡처 → NV12 변환 → 하드웨어 인코딩까지.
//!
//! 화면은 GPU 안에서만 움직인다: DXGI Desktop Duplication으로 받은 BGRA 텍스처를
//! Direct3D 11 비디오 프로세서로 NV12로 바꾸고, 그 텍스처를 그대로 Media Foundation 하드웨어 인코더에 넣는다.

#[macro_use]
pub mod util;
pub mod addrs;
pub mod agent;
pub mod audio;
pub mod auth;
pub mod awake;
pub mod bench;
pub mod capture;
pub mod clipboard;
pub mod config;
pub mod convert;
pub mod cursor;
pub mod desktop;
pub mod display;
pub mod encode;
pub mod files;
pub mod input;
pub mod install;
pub mod give;
pub mod nets;
pub mod nvenc;
pub mod pipe;
pub mod ratectl;
pub mod relaysrv;
pub mod sas;
pub mod server;
pub mod service;
pub mod session;
pub mod stream;
pub mod swenc;
#[cfg(feature = "test-gpu")]
pub mod testgpu;
pub mod user;
pub mod wake;
pub mod wol;
pub mod wt;
