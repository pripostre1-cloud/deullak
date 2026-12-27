//! 그리기 스레드: Direct3D 11 스왑체인 + Media Foundation 디코더 + Direct2D 글자(통계·알림).
//!
//! 디코더가 GPU 텍스처(NV12)로 내놓은 프레임을 CPU로 꺼내지 않고 셰이더로 RGB로 바꿔 바로 그린다.
//! 받은 패킷을 모두 디코딩한 뒤 가장 새 프레임만 그려서, 밀렸을 때도 지연이 쌓이지 않게 한다.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::*;

use crate::decode::{Codec, Decoder, Frame, MF_VERSION};
use crate::decwork::{Dec, Fail, Packet, Pic, Worker};
use crate::lang::{ko, t as tr};
use crate::layout::{self, MonitorInfo};
use crate::log;
use crate::net::Net;
use crate::noticeui::NoticeView;
use crate::wakeui::WakeView;

/// 디코더를 만들지 못했을 때 그리기 스레드가 창에 보내는 메시지 (wparam = 패킷 종류)
pub const WM_APP_DECFAIL: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;

/// 다중 모니터에서 이 시간 동안 한 장도 오지 않으면 검은 칸에 안내 문구를 띄운다
const MISSING_AFTER: Duration = Duration::from_millis(2500);

/// 새 그림이 나왔는데 이미 받은 다른 장이 아직 디코딩 중이면 이만큼까지 기다렸다가 같이 그린다. 모니터마다 창 전체를
/// 다시 그리는 일을 줄이고, 수직 동기를 켰을 때 바로 뒤의 더 새 장이 한 주사 늦게 나가지 않게 한다.
/// 느린 디코더(평균 HOLD_FAST ms 넘음)는 기다리지 않는다
const HOLD: Duration = Duration::from_millis(2);
const HOLD_FAST: f64 = 3.0;

/// 보기를 바꾼 뒤 이만큼 기다려도 호스트가 새로 시작하지 않으면 키 프레임을 달라고 한다.
/// (빠르게 바꿨다가 되돌리면 호스트는 마지막 요청만 보고, 보내던 것과 같으면 그대로 이어서 보낸다)
const NUDGE_AFTER: Duration = Duration::from_secs(1);

/// 모니터가 돌아왔다는데 이만큼 지나도 영상이 안 오면 '켜진 모니터가 없음' 안내를 내린다
const BACK_WAIT: Duration = Duration::from_secs(2);

/// 어느 모니터에서도 디코더가 되지 않은 지 이만큼 지나면 창에 알린다 (H.264로 바꿔서 다시 시작)
const ALL_FAILED: Duration = Duration::from_secs(1);

pub enum Msg {
    Packet {
        kind: u8,
        key: bool,
        monitor: Option<usize>,
        mon_seq_lo: Option<u8>,
        data: Vec<u8>,
        cap: f64,
    },
    /// 호스트가 알려 준 화면 크기 (패킷보다 먼저 온다). id: 어느 장치인지 (여러 대일 때, 예전 호스트는 알려 주지 않음)
    VideoSize { monitor: Option<usize>, w: u32, h: u32, id: Option<String> },
    /// 여러 대 보기: 이 모니터의 화면이 멈춤 (까닭) — 다시 나오면 VideoSize가 온다
    MonOff { monitor: usize, why: String },
    /// 원격 PC에 켜진 모니터가 하나도 없음 — 다시 나오면 VideoSize가 온다
    NoDisplay,
    /// 원격 PC의 모니터 목록이 옴 (비어 있지 않음)
    Monitors,
    /// 디코딩 스레드가 새 그림이나 실패를 남겨 둠 (여러 대 보기)
    Decoded,
    /// 다중/단일 모니터 배치 명세 (UI가 auth_ok / monitors / 선택 변경 때 보낸다)
    LayoutSpec { monitors: Vec<MonitorInfo>, selected: Vec<usize> },
    Resize(u32, u32),
    VSync(bool),
    Stats(bool),
    Toast(String),
    /// 오래 보여야 하는 알림 (ms)
    ToastFor(String, u64),
    /// 떠 있는 알림을 지운다
    NoToast,
    Center(String),
    Streaming(bool),
    /// 위쪽 설정 막대 (None이면 숨김)
    Toolbar(Option<Bar>),
    /// 가운데 글 아래의 ‘PC 깨우기’ (None이면 숨김)
    Wake(Option<WakeView>),
    /// 설정 단추 아래의 안내 (None이면 숨김)
    Notice(Option<NoticeView>),
    Quit,
}

/// 모니터별 순번(아래 8비트) 연속성과 키 프레임 요청 간격을 추적한다
#[derive(Clone, Debug)]
pub(crate) struct SeqTracker {
    pub wait_key: bool,
    pub last_seq_lo: Option<u8>,
    last_kf: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PacketDecision {
    Decode,
    Drop,
    DropAndKf,
}

impl SeqTracker {
    pub(crate) fn new() -> Self {
        Self { wait_key: true, last_seq_lo: None, last_kf: None }
    }

    pub(crate) fn reset(&mut self) {
        self.wait_key = true;
        self.last_seq_lo = None;
    }

    fn can_kf(&self, now: Instant) -> bool {
        self.last_kf.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_millis(500))
    }

    pub(crate) fn on_packet(&mut self, key: bool, mon_seq_lo: Option<u8>, now: Instant) -> PacketDecision {
        if key {
            self.wait_key = false;
            self.last_seq_lo = mon_seq_lo;
            return PacketDecision::Decode;
        }
        if self.wait_key {
            if mon_seq_lo.is_some() && self.can_kf(now) {
                self.last_kf = Some(now);
                return PacketDecision::DropAndKf;
            }
            return PacketDecision::Drop;
        }
        if let (Some(prev), Some(cur)) = (self.last_seq_lo, mon_seq_lo) {
            if prev.wrapping_add(1) != cur {
                self.wait_key = true;
                return if self.can_kf(now) {
                    self.last_kf = Some(now);
                    PacketDecision::DropAndKf
                } else {
                    PacketDecision::Drop
                };
            }
        }
        self.last_seq_lo = mon_seq_lo;
        PacketDecision::Decode
    }

    pub(crate) fn on_decode_error(&mut self, now: Instant) -> bool {
        self.wait_key = true;
        if self.can_kf(now) {
            self.last_kf = Some(now);
            true
        } else {
            false
        }
    }
}

/// 키 프레임 요청 JSON (`m`이 없으면 단일 모니터 옛 호스트용)
pub(crate) fn kf_message(monitor: Option<usize>) -> serde_json::Value {
    match monitor {
        Some(m) => serde_json::json!({"t": "kf", "m": m}),
        None => serde_json::json!({"t": "kf"}),
    }
}

/// 창 안의 모니터 배치 계산 (그리기와 마우스 히트 테스트가 같은 결과를 쓰도록 공용)
pub(crate) fn compute_view_layout(
    monitors: &[MonitorInfo],
    selected: &[usize],
    video_sizes: &[(usize, u32, u32)],
    win_w: u32,
    win_h: u32,
) -> layout::Layout {
    layout::layout_monitors(monitors, selected, win_w, win_h).snap_to_video(video_sizes)
}

#[derive(Clone, Default)]
pub struct BarItem {
    /// 무엇인지 (그린 자리와 함께 BarLayout에 그대로 돌려준다)
    pub id: usize,
    pub label: String,
    pub on: bool,
    pub hover: bool,
    pub danger: bool,
}

/// 설정 막대와 그것을 여닫는 위쪽 가운데의 단추
#[derive(Clone, Default)]
pub struct Bar {
    pub host: String,
    pub items: Vec<BarItem>,
    /// 막대가 열려 있는지 (닫혀 있으면 단추만 그린다)
    pub open: bool,
    pub handle_hover: bool,
}

/// 그리기 스레드가 실제로 그린 막대·단추 위치 (UI 스레드가 클릭 위치를 판단할 때 쓴다). [왼, 위, 오른, 아래]
#[derive(Clone, Default)]
pub struct BarLayout {
    pub bar: [f32; 4],
    /// 막대의 항목들: (BarItem::id, 자리)
    pub items: Vec<(usize, [f32; 4])>,
    pub handle: [f32; 4],
    /// ‘PC 깨우기’나 ‘취소’ 단추
    pub wake: [f32; 4],
    /// 안내와 그 안의 단추들
    pub notice: [f32; 4],
    pub notice_buttons: Vec<[f32; 4]>,
    /// 그린 안내의 NoticeView::serial
    pub notice_serial: u32,
}

/// UI/네트워크 쪽이 채워 두는 상태 (통계 글자에 쓴다)
#[derive(Default)]
pub struct Status {
    pub video: String,
    pub host: String,
    pub audio: String,
    /// 소리가 캡처된 뒤 스피커에서 나오기까지 (ms, 지난 1초 평균) — 영상 지연과의 차이를 보여 준다
    pub audio_delay: Option<f64>,
    pub mode: String,
}

/// 원격 PC에 켜진 모니터가 하나도 없을 때 가운데에 띄우는 안내
fn no_display_text() -> &'static str {
    tr(
        "원격 PC에 켜진 모니터가 없습니다.\n원격 PC의 모니터를 켜거나 케이블을 확인하세요. 켜지면 화면이 저절로 나옵니다.",
        "The remote PC has no monitor turned on.\nTurn on its monitor or check the cable. The screen will appear by itself.",
    )
}

pub fn help() -> &'static str {
    tr(
        "창 위쪽 가운데의 '▾ 설정' 단추를 누르면 설정 막대가 열리고 닫힙니다.\nCtrl+Alt+Shift +  K 시스템 키 · S 통계 · F 전체화면 · M 게임 마우스 · V 수직동기 · C 코덱 · ↑↓ 화질 · 0 전체·하나 · 1~9 모니터 · L 화면 잠금 · Q 종료",
        "The '▾ Settings' button at the top center of the window opens and closes the settings bar.\nCtrl+Alt+Shift +  K system keys · S stats · F full screen · M game mouse · V vsync · C codec · ↑↓ quality · 0 all/one · 1~9 monitor · L lock · Q quit",
    )
}

const SHADER: &str = r#"
Texture2D<float> texY : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState smp : register(s0);
cbuffer C : register(b0) { float4 m0; float4 m1; float4 m2; float4 uvscale; };
struct VO { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VO vs(uint id : SV_VertexID) {
    VO o;
    float2 t = float2((id << 1) & 2, id & 2);
    o.pos = float4(t * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = t;
    return o;
}
float4 ps(VO i) : SV_Target {
    float2 uv = i.uv * uvscale.xy;
    float4 yuv = float4(texY.Sample(smp, uv), texUV.Sample(smp, uv), 1);
    return float4(dot(m0, yuv), dot(m1, yuv), dot(m2, yuv), 1);
}
"#;

// 제한 범위(16~235) YUV → RGB, (Y, U, V, 1)에 곱하는 행
const BT601: [[f32; 4]; 3] = [
    [1.164383, 0.0, 1.596027, -0.874202],
    [1.164383, -0.391762, -0.812968, 0.531668],
    [1.164383, 2.017232, 0.0, -1.085631],
];
const BT709: [[f32; 4]; 3] = [
    [1.164383, 0.0, 1.792741, -0.972945],
    [1.164383, -0.213249, -0.532909, 0.301484],
    [1.164383, 2.112402, 0.0, -1.133402],
];

#[derive(Default)]
struct GpuSlot {
    /// 셰이더에서 바로 못 읽는 디코더 표면이면 여기에 GPU 안에서 복사해서 그린다
    copy: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView, u32, u32)>,
    srv_cache: Option<(usize, u32, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
}

struct TileDraw<'a> {
    monitor: usize,
    rect: layout::Rect,
    frame: Option<&'a Frame>,
    vw: u32,
    vh: u32,
    bt709: bool,
    /// 그림이 없을 때 칸에 쓸 안내
    note: Option<String>,
}

struct TileNote<'a> {
    rect: layout::Rect,
    text: &'a str,
}

/// 여러 대를 그릴 때 D3D11 그리기 호출을 한 구역으로 묶는다 (`draw_overlays`·`Present` 전에 놓는다)
struct MtGuard(ID3D11Multithread);

impl MtGuard {
    fn lock(mt: Option<&ID3D11Multithread>) -> Option<Self> {
        let m = mt?.clone();
        unsafe { m.Enter() };
        Some(MtGuard(m))
    }
}

impl Drop for MtGuard {
    fn drop(&mut self) {
        unsafe { self.0.Leave() };
    }
}

struct Gfx {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mt: Option<ID3D11Multithread>,
    swap: IDXGISwapChain1,
    tearing: bool,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    manager: IMFDXGIDeviceManager,
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    fmt: IDWriteTextFormat,
    rt: Option<ID2D1RenderTarget>,
    size: (u32, u32),
    /// 단일 모니터 전용 슬롯 (조회 비용 0)
    single_slot: GpuSlot,
    /// 다중 모니터 타일별 슬롯
    multi_slots: Vec<(usize, GpuSlot)>,
    dpi: f32,
    /// 가운데 글 아래에 그릴 ‘PC 깨우기’
    wake: Option<WakeView>,
    notice: Option<NoticeView>,
    #[cfg(test)]
    capture_next: bool,
    #[cfg(test)]
    captured: Option<(u32, u32, Vec<u8>)>,
}

fn compile(src: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code = None;
        let mut err = None;
        let r = D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            s!("yuv"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        );
        if let Err(e) = r {
            if let Some(err) = err {
                let msg = std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize());
                log!("셰이더 컴파일 오류: {}", String::from_utf8_lossy(msg));
            }
            return Err(e);
        }
        Ok(code.unwrap())
    }
}

fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

impl Gfx {
    fn new(hwnd: HWND, dpi: f32) -> Result<Gfx> {
        unsafe {
            let mut device = None;
            let mut ctx = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
            let device: ID3D11Device = device.unwrap();
            let ctx: ID3D11DeviceContext = ctx.unwrap();
            // Media Foundation 디코더도 같은 장치를 쓰므로 여러 스레드 보호를 켠다
            let mt = device.cast::<ID3D11Multithread>().ok();
            if let Some(mt) = &mt {
                let _ = mt.SetMultithreadProtected(true);
            }
            let dxgi_dev: IDXGIDevice1 = device.cast()?;
            let _ = dxgi_dev.SetMaximumFrameLatency(1);
            let adapter = dxgi_dev.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let mut tearing = BOOL(0);
            if let Ok(f5) = factory.cast::<IDXGIFactory5>() {
                let _ = f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    &mut tearing as *mut _ as *mut _,
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
            let tearing = tearing.as_bool();
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 0,
                Height: 0,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 } else { 0 },
            };
            let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            let vsb = compile(SHADER, s!("vs"), s!("vs_4_0"))?;
            let psb = compile(SHADER, s!("ps"), s!("ps_4_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob_bytes(&vsb), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(blob_bytes(&psb), None, Some(&mut ps))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sd, Some(&mut sampler))?;
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: 64,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cbuf = None;
            device.CreateBuffer(&bd, None, Some(&mut cbuf))?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&device, token)?;

            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fmt = dw.CreateTextFormat(
                w!("Malgun Gothic"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                14.0 * dpi,
                w!("ko-kr"),
            )?;
            let mut g = Gfx {
                device,
                ctx,
                mt,
                swap,
                tearing,
                rtv: None,
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                sampler: sampler.unwrap(),
                cbuf: cbuf.unwrap(),
                manager,
                d2d,
                dw,
                fmt,
                rt: None,
                size: (0, 0),
                single_slot: GpuSlot::default(),
                multi_slots: Vec::new(),
                dpi,
                wake: None,
                notice: None,
                #[cfg(test)]
                capture_next: false,
                #[cfg(test)]
                captured: None,
            };
            g.targets()?;
            log!("그리기: Direct3D 11, 찢김 허용 {}", tearing);
            Ok(g)
        }
    }

    fn targets(&mut self) -> Result<()> {
        unsafe {
            let bb: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut d = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut d);
            self.size = (d.Width, d.Height);
            let mut rtv = None;
            self.device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
            self.rtv = rtv;
            let surf: IDXGISurface = self.swap.GetBuffer(0)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            self.rt = self.d2d.CreateDxgiSurfaceRenderTarget(&surf, &props).ok();
            Ok(())
        }
    }

    fn resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 || (w, h) == self.size {
            return;
        }
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
            self.rtv = None;
            self.rt = None;
            self.ctx.Flush();
            let flags = if self.tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) };
            if let Err(e) = self.swap.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, flags) {
                log!("ResizeBuffers 실패: {e}");
            }
        }
        if let Err(e) = self.targets() {
            log!("그리기 대상 만들기 실패: {e}");
        }
    }

    fn clear_single_slot(&mut self) {
        self.single_slot = GpuSlot::default();
    }

    fn clear_multi_slots(&mut self) {
        self.multi_slots.clear();
    }

    fn drop_multi_slot(&mut self, monitor: usize) {
        self.multi_slots.retain(|(m, _)| *m != monitor);
    }

    fn retain_multi_slots(&mut self, keep: &[usize]) {
        self.multi_slots.retain(|(m, _)| keep.contains(m));
    }

    fn srvs_in(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        slot: &mut GpuSlot,
        f: &Frame,
        vw: u32,
        vh: u32,
    ) -> Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView, [f32; 2])> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            f.tex.GetDesc(&mut d);
            let vw = if vw == 0 { d.Width } else { vw.min(d.Width) };
            let vh = if vh == 0 { d.Height } else { vh.min(d.Height) };
            let key = f.tex.as_raw() as usize;
            if d.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
                // 디코더 표면을 그대로 읽는다 (복사 없음)
                if let Some((k, i, y, uv)) = &slot.srv_cache {
                    if *k == key && *i == f.index {
                        return Some((y.clone(), uv.clone(), [vw as f32 / d.Width as f32, vh as f32 / d.Height as f32]));
                    }
                }
                let mk = |fmt: DXGI_FORMAT| -> Option<ID3D11ShaderResourceView> {
                    let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                                FirstArraySlice: f.index,
                                ArraySize: 1,
                            },
                        },
                    };
                    let mut v = None;
                    device.CreateShaderResourceView(&f.tex, Some(&sd), Some(&mut v)).ok()?;
                    v
                };
                if let (Some(y), Some(uv)) = (mk(DXGI_FORMAT_R8_UNORM), mk(DXGI_FORMAT_R8G8_UNORM)) {
                    slot.srv_cache = Some((key, f.index, y.clone(), uv.clone()));
                    return Some((y, uv, [vw as f32 / d.Width as f32, vh as f32 / d.Height as f32]));
                }
            }
            // 셰이더에서 못 읽는 표면 → 같은 크기의 내 텍스처로 GPU 안에서 복사
            let cw = vw & !1;
            let ch = vh & !1;
            if cw == 0 || ch == 0 {
                return None;
            }
            if slot.copy.as_ref().map(|c| (c.3, c.4)) != Some((cw, ch)) {
                let td = D3D11_TEXTURE2D_DESC {
                    Width: cw,
                    Height: ch,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let mut t = None;
                device.CreateTexture2D(&td, None, Some(&mut t)).ok()?;
                let t: ID3D11Texture2D = t?;
                let mk = |fmt: DXGI_FORMAT| -> Option<ID3D11ShaderResourceView> {
                    let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                        },
                    };
                    let mut v = None;
                    device.CreateShaderResourceView(&t, Some(&sd), Some(&mut v)).ok()?;
                    v
                };
                let (y, uv) = (mk(DXGI_FORMAT_R8_UNORM)?, mk(DXGI_FORMAT_R8G8_UNORM)?);
                log!("디코더 표면을 셰이더에서 못 읽어서 GPU 복사로 그림 ({cw}x{ch})");
                slot.copy = Some((t, y, uv, cw, ch));
            }
            let c = slot.copy.as_ref()?;
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: cw, bottom: ch, back: 1 };
            ctx.CopySubresourceRegion(&c.0, 0, 0, 0, 0, &f.tex, f.index, Some(&bx));
            Some((c.1.clone(), c.2.clone(), [1.0, 1.0]))
        }
    }

    fn srvs_multi(&mut self, monitor: usize, f: &Frame, vw: u32, vh: u32) -> Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView, [f32; 2])> {
        let pos = match self.multi_slots.iter().position(|(m, _)| *m == monitor) {
            Some(i) => i,
            None => {
                self.multi_slots.push((monitor, GpuSlot::default()));
                self.multi_slots.len() - 1
            }
        };
        let slot = &mut self.multi_slots[pos].1;
        Self::srvs_in(&self.device, &self.ctx, slot, f, vw, vh)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, frame: Option<&Frame>, vw: u32, vh: u32, bt709: bool, texts: &[(TextKind, &str)],
            bar: Option<&Bar>, layout: &Mutex<BarLayout>, vsync: bool) {
        unsafe {
            let Some(rtv) = self.rtv.clone() else { return };
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            if let Some(f) = frame {
                if let Some((y, uv, scale)) = Self::srvs_in(&self.device, &self.ctx, &mut self.single_slot, f, vw, vh) {
                    let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
                    let (fw, fh) = (vw.max(1) as f32, vh.max(1) as f32);
                    let s = (ow / fw).min(oh / fh);
                    let (dw, dh) = ((fw * s).round(), (fh * s).round());
                    let vp = D3D11_VIEWPORT {
                        TopLeftX: ((ow - dw) / 2.0).floor(),
                        TopLeftY: ((oh - dh) / 2.0).floor(),
                        Width: dw,
                        Height: dh,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    };
                    let m = if bt709 { BT709 } else { BT601 };
                    let cb: [f32; 16] = [
                        m[0][0], m[0][1], m[0][2], m[0][3], m[1][0], m[1][1], m[1][2], m[1][3], m[2][0], m[2][1],
                        m[2][2], m[2][3], scale[0], scale[1], 0.0, 0.0,
                    ];
                    self.ctx.UpdateSubresource(&self.cbuf, 0, None, cb.as_ptr() as *const _, 0, 0);
                    self.ctx.RSSetViewports(Some(&[vp]));
                    self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    self.ctx.IASetInputLayout(None);
                    self.ctx.VSSetShader(&self.vs, None);
                    self.ctx.PSSetShader(&self.ps, None);
                    self.ctx.PSSetShaderResources(0, Some(&[Some(y), Some(uv)]));
                    self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                    self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
                    self.ctx.Draw(3, 0);
                    self.ctx.PSSetShaderResources(0, Some(&[None, None]));
                }
            }
            if !texts.is_empty() || bar.is_some() {
                self.draw_overlays(texts, bar, layout, &[]);
            } else {
                *layout.lock().unwrap() = BarLayout::default();
            }
            if frame.is_some() {
                self.dump_if_asked();
            }
            let (sync, flags) = if vsync {
                (1, DXGI_PRESENT(0))
            } else if self.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            };
            let _ = self.swap.Present(sync, flags);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_multi(&mut self, tiles: &[TileDraw<'_>], texts: &[(TextKind, &str)],
                  bar: Option<&Bar>, layout: &Mutex<BarLayout>, vsync: bool) {
        unsafe {
            let Some(rtv) = self.rtv.clone() else { return };
            let _mt = MtGuard::lock(self.mt.as_ref());
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            let mut bound = false;
            let mut any_frame = false;
            let mut notes: Vec<TileNote<'_>> = Vec::new();
            for t in tiles {
                if t.rect.is_empty() {
                    continue;
                }
                if let Some(f) = t.frame {
                    if let Some((y, uv, scale)) = self.srvs_multi(t.monitor, f, t.vw, t.vh) {
                        if !bound {
                            self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                            self.ctx.IASetInputLayout(None);
                            self.ctx.VSSetShader(&self.vs, None);
                            self.ctx.PSSetShader(&self.ps, None);
                            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
                            bound = true;
                        }
                        let vp = D3D11_VIEWPORT {
                            TopLeftX: t.rect.left,
                            TopLeftY: t.rect.top,
                            Width: t.rect.width(),
                            Height: t.rect.height(),
                            MinDepth: 0.0,
                            MaxDepth: 1.0,
                        };
                        let m = if t.bt709 { BT709 } else { BT601 };
                        let cb: [f32; 16] = [
                            m[0][0], m[0][1], m[0][2], m[0][3], m[1][0], m[1][1], m[1][2], m[1][3], m[2][0], m[2][1],
                            m[2][2], m[2][3], scale[0], scale[1], 0.0, 0.0,
                        ];
                        self.ctx.UpdateSubresource(&self.cbuf, 0, None, cb.as_ptr() as *const _, 0, 0);
                        self.ctx.RSSetViewports(Some(&[vp]));
                        self.ctx.PSSetShaderResources(0, Some(&[Some(y), Some(uv)]));
                        self.ctx.Draw(3, 0);
                        any_frame = true;
                    }
                } else if let Some(text) = &t.note {
                    notes.push(TileNote { rect: t.rect, text });
                }
            }
            if bound {
                self.ctx.PSSetShaderResources(0, Some(&[None, None]));
            }
            // 글자 그리기(EndDraw)는 수직 동기를 기다릴 수 있어 묶으면 디코딩이 막히므로(2×170fps 0.25→10 ms, 지연 10→270 ms) 여기서 놓는다
            drop(_mt);
            if !texts.is_empty() || bar.is_some() || !notes.is_empty() {
                self.draw_overlays(texts, bar, layout, &notes);
            } else {
                *layout.lock().unwrap() = BarLayout::default();
            }
            if any_frame {
                self.dump_if_asked();
            }
            #[cfg(test)]
            if self.capture_next {
                self.capture_next = false;
                self.captured = self.readback_bgra();
            }
            let (sync, flags) = if vsync {
                (1, DXGI_PRESENT(0))
            } else if self.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            };
            let _ = self.swap.Present(sync, flags);
        }
    }

    fn readback_bgra(&self) -> Option<(u32, u32, Vec<u8>)> {
        unsafe {
            let Ok(bb) = self.swap.GetBuffer::<ID3D11Texture2D>(0) else { return None };
            let mut d = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut d);
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            d.MiscFlags = 0;
            let mut st = None;
            if self.device.CreateTexture2D(&d, None, Some(&mut st)).is_err() {
                return None;
            }
            let st: ID3D11Texture2D = st.unwrap();
            self.ctx.CopyResource(&st, &bb);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_err() {
                return None;
            }
            let mut out = Vec::with_capacity((d.Width * d.Height * 4) as usize);
            for y in 0..d.Height as usize {
                let row = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), d.Width as usize * 4);
                out.extend_from_slice(row);
            }
            self.ctx.Unmap(&st, 0);
            Some((d.Width, d.Height, out))
        }
    }

    /// 시험용 (RD_TEST_DUMP=파일): 그린 화면을 한 번 파일로 저장 (가로·세로 u32 + BGRA)
    fn dump_if_asked(&self) {
        static DONE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let Some(path) = std::env::var_os("RD_TEST_DUMP") else { return };
        // 처음 몇 프레임은 건너뛴다 (화질이 자리 잡은 뒤)
        let at: u32 = std::env::var("RD_TEST_DUMP_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
        if DONE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != at {
            return;
        }
        if let Some((w, h, bgra)) = self.readback_bgra() {
            let mut out = Vec::with_capacity(8 + bgra.len());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.extend_from_slice(&bgra);
            let _ = std::fs::write(path, out);
            log!("시험: 화면 저장 {w}x{h}");
        }
    }

    /// 설정 막대: 항목을 왼쪽부터 놓고 넘치면 다음 줄로, 막대는 가운데 정렬. 그린 위치를 layout에 알려 준다.
    fn draw_bar(&self, rt: &ID2D1RenderTarget, bar: &Bar, out: &mut BarLayout) -> f32 {
        unsafe {
            let s = self.dpi;
            let (ow, _) = (self.size.0 as f32, self.size.1 as f32);
            let (padx, h, gap, margin, inner) = (11.0 * s, 32.0 * s, 5.0 * s, 8.0 * s, 8.0 * s);
            let mut labels: Vec<(Option<IDWriteTextLayout>, f32, f32)> = Vec::new(); // (글자, 너비, 글자 높이)
            let mut measure = |t: &str| {
                let w = wide(t);
                match self.dw.CreateTextLayout(&w, &self.fmt, 2000.0, h) {
                    Ok(l) => {
                        let mut m = DWRITE_TEXT_METRICS::default();
                        let _ = l.GetMetrics(&mut m);
                        labels.push((Some(l), m.width + padx * 2.0, m.height));
                    }
                    Err(_) => labels.push((None, 0.0, 0.0)),
                }
            };
            measure(&bar.host);
            for it in &bar.items {
                measure(&it.label);
            }
            // 줄 나누기
            let maxw = (ow - margin * 2.0 - inner * 2.0).max(200.0);
            let mut rows: Vec<Vec<usize>> = vec![Vec::new()];
            let mut roww = 0.0;
            for (i, (_, w, _)) in labels.iter().enumerate() {
                if roww > 0.0 && roww + gap + w > maxw {
                    rows.push(Vec::new());
                    roww = 0.0;
                }
                roww += if roww > 0.0 { gap + w } else { *w };
                rows.last_mut().unwrap().push(i);
            }
            let row_w = |r: &Vec<usize>| r.iter().map(|&i| labels[i].1).sum::<f32>() + gap * (r.len().saturating_sub(1)) as f32;
            let barw = rows.iter().map(row_w).fold(0.0, f32::max) + inner * 2.0;
            let barh = rows.len() as f32 * h + (rows.len() - 1) as f32 * gap + inner * 2.0;
            let bx = ((ow - barw) / 2.0).max(margin);
            let by = margin;
            let col = |r: f32, g: f32, b: f32, a: f32| rt.CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a }, None).ok();
            let (Some(bg), Some(text), Some(dim), Some(on), Some(hov), Some(red)) = (
                col(0.07, 0.08, 0.11, 0.94),
                col(0.93, 0.94, 0.96, 1.0),
                col(0.62, 0.66, 0.72, 1.0),
                col(0.16, 0.42, 0.88, 0.95),
                col(1.0, 1.0, 1.0, 0.12),
                col(1.0, 0.45, 0.45, 1.0),
            ) else {
                return 0.0;
            };
            let rr = |l: f32, t: f32, r: f32, b: f32, rad: f32| D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: l, top: t, right: r, bottom: b },
                radiusX: rad,
                radiusY: rad,
            };
            rt.FillRoundedRectangle(&rr(bx, by, bx + barw, by + barh, 10.0 * s), &bg);
            out.bar = [bx, by, bx + barw, by + barh];
            out.items = bar.items.iter().map(|it| (it.id, [0.0; 4])).collect();
            let mut y = by + inner;
            for r in &rows {
                let mut x = bx + inner + (barw - inner * 2.0 - row_w(r)) / 2.0;
                for &i in r {
                    let (l, w, th) = &labels[i];
                    let rect = [x, y, x + w, y + h];
                    let brush = if i == 0 {
                        &dim
                    } else {
                        let it = &bar.items[i - 1];
                        out.items[i - 1].1 = rect;
                        if it.on {
                            rt.FillRoundedRectangle(&rr(rect[0], rect[1], rect[2], rect[3], 6.0 * s), &on);
                        }
                        if it.hover {
                            rt.FillRoundedRectangle(&rr(rect[0], rect[1], rect[2], rect[3], 6.0 * s), &hov);
                        }
                        if it.danger { &red } else { &text }
                    };
                    if let Some(l) = l {
                        rt.DrawTextLayout(windows_numerics::Vector2 { X: x + padx, Y: y + (h - th) / 2.0 }, l, brush,
                                          D2D1_DRAW_TEXT_OPTIONS_NONE);
                    }
                    x += w + gap;
                }
                y += h + gap;
            }
            by + barh
        }
    }

    /// 막대를 여닫는 단추: 닫혀 있으면 창 맨 위 가운데에 붙어 있고, 열려 있으면 막대 바로 아래. 단추 아래쪽 y를 돌려준다.
    fn draw_handle(&self, rt: &ID2D1RenderTarget, bar: &Bar, top: f32, out: &mut BarLayout) -> f32 {
        unsafe {
            let s = self.dpi;
            let ow = self.size.0 as f32;
            let label = if bar.open { tr("▴ 접기", "▴ Hide") } else { tr("▾ 설정", "▾ Settings") };
            let (padx, h) = (10.0 * s, 22.0 * s);
            let w = wide(label);
            let Ok(l) = self.dw.CreateTextLayout(&w, &self.fmt, 400.0 * s, h) else { return top };
            let mut m = DWRITE_TEXT_METRICS::default();
            let _ = l.GetMetrics(&mut m);
            let hw = m.width + padx * 2.0;
            let x = ((ow - hw) / 2.0).floor();
            let alpha = if bar.handle_hover { 0.94 } else if bar.open { 0.85 } else { 0.55 };
            let bg = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.07, g: 0.08, b: 0.11, a: alpha }, None);
            let fa = if bar.handle_hover { 1.0 } else { 0.85 };
            let fg = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.93, g: 0.94, b: 0.96, a: fa }, None);
            let (Ok(bg), Ok(fg)) = (bg, fg) else { return top };
            // 위쪽 모서리는 창(또는 막대) 쪽으로 빼서 아래쪽만 둥글게 보이게
            let r = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: x, top: top - 8.0 * s, right: x + hw, bottom: top + h },
                radiusX: 7.0 * s,
                radiusY: 7.0 * s,
            };
            rt.FillRoundedRectangle(&r, &bg);
            rt.DrawTextLayout(windows_numerics::Vector2 { X: x + padx, Y: top + (h - m.height) / 2.0 }, &l, &fg,
                              D2D1_DRAW_TEXT_OPTIONS_NONE);
            out.handle = [x, top, x + hw, top + h];
            top + h
        }
    }

    /// 화면이 없을 때 가운데에 쓰는 글 (‘PC 깨우기’가 있으면 도움말은 draw_wake가 그 아래에 쓴다)
    fn center_text(&self, center: &str) -> String {
        if self.wake.is_some() { center.to_string() } else { format!("{center}\n\n{}", help()) }
    }

    /// 다시 연결하는 동안: 가운데 글, 단추, 그 설명, 도움말을 위에서부터. 창이 낮으면 도움말은 뺀다
    fn draw_wake(&self, rt: &ID2D1RenderTarget, text: &str, wake: &WakeView, top: f32, out: &mut BarLayout) {
        unsafe {
            let s = self.dpi;
            let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
            let (gap, pad, bh) = (16.0 * s, 24.0 * s, 38.0 * s);
            let maxw = (ow - pad * 2.0).min(ow * 0.8).max(80.0);
            let measure = |t: &str, middle: bool| {
                let l = self.dw.CreateTextLayout(&wide(t), &self.fmt, maxw, 4000.0).ok()?;
                if middle {
                    let _ = l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                }
                let mut m = DWRITE_TEXT_METRICS::default();
                l.GetMetrics(&mut m).ok()?;
                Some((l, m.width, m.height))
            };
            let col = |r: f32, g: f32, b: f32, a: f32| rt.CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a }, None).ok();
            let (Some(white), Some(dim), Some(blue), Some(grey), Some(hov)) =
                (col(0.93, 0.94, 0.96, 1.0), col(0.72, 0.75, 0.80, 1.0), col(0.16, 0.42, 0.88, 1.0), col(1.0, 1.0, 1.0, 0.14), col(1.0, 1.0, 1.0, 0.12))
            else {
                return;
            };
            let (Some(head), Some(note), Some(foot)) = (measure(text, true), measure(&wake.note, true), measure(help(), false)) else { return };
            let button = wake.button.and_then(|b| measure(b, false));
            let mut h = head.2 + gap + note.2 + button.as_ref().map_or(0.0, |_| bh + gap * 0.6);
            let with_help = h + gap * 1.5 + foot.2 <= oh - top - pad * 2.0;
            if with_help {
                h += gap * 1.5 + foot.2;
            }
            let mut y = ((oh - h) / 2.0).max(top + pad * 0.5);
            let put = |l: &IDWriteTextLayout, x: f32, y: f32, c: &ID2D1SolidColorBrush| {
                rt.DrawTextLayout(windows_numerics::Vector2 { X: x, Y: y }, l, c, D2D1_DRAW_TEXT_OPTIONS_NONE);
            };
            put(&head.0, (ow - maxw) / 2.0, y, &white);
            y += head.2 + gap;
            if let Some((l, lw, lh)) = button {
                let w = lw + 28.0 * s * 2.0;
                let r = [(ow - w) / 2.0, y, (ow + w) / 2.0, y + bh];
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: r[0], top: r[1], right: r[2], bottom: r[3] },
                    radiusX: 8.0 * s,
                    radiusY: 8.0 * s,
                };
                rt.FillRoundedRectangle(&rr, if wake.main { &blue } else { &grey });
                if wake.hover {
                    rt.FillRoundedRectangle(&rr, &hov);
                }
                put(&l, (ow - lw) / 2.0, y + (bh - lh) / 2.0, &white);
                out.wake = r;
                y += bh + gap * 0.6;
            }
            put(&note.0, (ow - maxw) / 2.0, y, &dim);
            if with_help {
                put(&foot.0, (ow - foot.1) / 2.0, y + note.2 + gap * 1.5, &dim);
            }
        }
    }

    /// 안내: 설정 단추 바로 아래 가운데에 제목, 글, 단추들. 창이 아주 낮으면 글을 자르고 단추는 남긴다
    fn draw_notice(&self, rt: &ID2D1RenderTarget, n: &NoticeView, top: f32, out: &mut BarLayout) {
        unsafe {
            let s = self.dpi;
            let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
            let (margin, pad, gap, bh) = (10.0 * s, 16.0 * s, 8.0 * s, 32.0 * s);
            let w = (460.0 * s).min(ow - margin * 2.0).max(120.0);
            let measure = |t: &str, bold: bool| {
                let t16 = wide(t);
                let l = self.dw.CreateTextLayout(&t16, &self.fmt, (w - pad * 2.0).max(40.0), 4000.0).ok()?;
                if bold {
                    let _ = l.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_RANGE { startPosition: 0, length: t16.len() as u32 });
                }
                let mut m = DWRITE_TEXT_METRICS::default();
                l.GetMetrics(&mut m).ok()?;
                Some((l, m.width, m.height))
            };
            let col = |r: f32, g: f32, b: f32, a: f32| rt.CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a }, None).ok();
            let (Some(bg), Some(line), Some(white), Some(text)) =
                (col(0.09, 0.10, 0.14, 0.97), col(1.0, 1.0, 1.0, 0.16), col(0.95, 0.96, 0.98, 1.0), col(0.80, 0.83, 0.88, 1.0))
            else {
                return;
            };
            let (Some(blue), Some(grey), Some(hov)) = (col(0.16, 0.42, 0.88, 1.0), col(1.0, 1.0, 1.0, 0.14), col(1.0, 1.0, 1.0, 0.12)) else { return };
            let Some(title) = measure(&n.title, true) else { return };
            let body = if n.text.is_empty() { None } else { measure(&n.text, false) };
            let foot = if n.buttons.is_empty() { 0.0 } else { bh + gap * 1.5 };
            let want = pad * 2.0 + title.2 + body.as_ref().map_or(0.0, |b| gap + b.2) + foot;
            let y0 = top + margin;
            let h = want.min((oh - margin - y0).max(foot + pad));
            let x0 = ((ow - w) / 2.0).floor();
            let rr = |r: [f32; 4], rad: f32| D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: r[0], top: r[1], right: r[2], bottom: r[3] },
                radiusX: rad * s,
                radiusY: rad * s,
            };
            let card = [x0, y0, x0 + w, y0 + h];
            rt.FillRoundedRectangle(&rr(card, 10.0), &bg);
            rt.DrawRoundedRectangle(&rr(card, 10.0), &line, s, None);
            let put = |l: &IDWriteTextLayout, x: f32, y: f32, c: &ID2D1SolidColorBrush| {
                rt.DrawTextLayout(windows_numerics::Vector2 { X: x, Y: y }, l, c, D2D1_DRAW_TEXT_OPTIONS_NONE);
            };
            let clip = D2D_RECT_F { left: x0, top: y0, right: x0 + w, bottom: y0 + h - foot - pad * 0.5 };
            rt.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
            put(&title.0, x0 + pad, y0 + pad, &white);
            if let Some(b) = &body {
                put(&b.0, x0 + pad, y0 + pad + title.2 + gap, &text);
            }
            rt.PopAxisAlignedClip();
            // 단추는 오른쪽 아래에, 준 순서대로
            let labels: Vec<_> = n.buttons.iter().map(|(t, main)| (measure(t, false), *main)).collect();
            let wide_of = |l: &Option<(IDWriteTextLayout, f32, f32)>| l.as_ref().map_or(0.0, |l| l.1) + 18.0 * s * 2.0;
            let mut x = x0 + w - pad - labels.iter().map(|l| wide_of(&l.0)).sum::<f32>() - gap * labels.len().saturating_sub(1) as f32;
            let y = y0 + h - pad - bh;
            for (i, (l, main)) in labels.iter().enumerate() {
                let r = [x, y, x + wide_of(l), y + bh];
                rt.FillRoundedRectangle(&rr(r, 7.0), if *main { &blue } else { &grey });
                if n.hover == Some(i) {
                    rt.FillRoundedRectangle(&rr(r, 7.0), &hov);
                }
                if let Some((l, _, lh)) = l {
                    put(l, r[0] + 18.0 * s, y + (bh - lh) / 2.0, &white);
                }
                out.notice_buttons.push(r);
                x = r[2] + gap;
            }
            (out.notice, out.notice_serial) = (card, n.serial);
        }
    }

    fn draw_overlays(&self, texts: &[(TextKind, &str)], bar: Option<&Bar>, layout: &Mutex<BarLayout>, notes: &[TileNote<'_>]) {
        let Some(rt) = &self.rt else { return };
        unsafe {
            rt.BeginDraw();
            // 영상이 없는 모니터 칸은 검은 바탕 위에 얇은 테두리와 안내 문구를 그린다
            if !notes.is_empty() {
                let border = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.25, g: 0.28, b: 0.34, a: 1.0 }, None);
                let dim = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.78, g: 0.81, b: 0.86, a: 1.0 }, None);
                if let (Ok(border), Ok(dim)) = (border, dim) {
                    for mt in notes {
                        let r = D2D_RECT_F {
                            left: mt.rect.left,
                            top: mt.rect.top,
                            right: mt.rect.right,
                            bottom: mt.rect.bottom,
                        };
                        let inset = D2D_RECT_F {
                            left: r.left + 0.5,
                            top: r.top + 0.5,
                            right: (r.right - 0.5).max(r.left + 0.5),
                            bottom: (r.bottom - 0.5).max(r.top + 0.5),
                        };
                        rt.DrawRectangle(&inset, &border, 1.0, None);
                        let w = wide(mt.text);
                        let pad = 16.0 * self.dpi;
                        let maxw = (mt.rect.width() - pad * 2.0).max(40.0);
                        let maxh = (mt.rect.height() - pad * 2.0).max(20.0);
                        if let Ok(tl) = self.dw.CreateTextLayout(&w, &self.fmt, maxw, maxh) {
                            let _ = tl.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                            let mut m = DWRITE_TEXT_METRICS::default();
                            let _ = tl.GetMetrics(&mut m);
                            let x = mt.rect.left + (mt.rect.width() - maxw) / 2.0;
                            let y = mt.rect.top + (mt.rect.height() - m.height) / 2.0;
                            rt.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED);
                            rt.DrawTextLayout(windows_numerics::Vector2 { X: x, Y: y }, &tl, &dim, D2D1_DRAW_TEXT_OPTIONS_NONE);
                            rt.PopAxisAlignedClip();
                        }
                    }
                }
            }
            let mut lay = BarLayout::default();
            let bar_bottom = match bar {
                Some(b) => {
                    let bottom = if b.open { self.draw_bar(rt, b, &mut lay) } else { 0.0 };
                    self.draw_handle(rt, b, bottom, &mut lay)
                }
                None => 0.0,
            };
            if let (Some(w), Some((_, text))) = (&self.wake, texts.iter().find(|t| matches!(t.0, TextKind::Center))) {
                self.draw_wake(rt, text, w, bar_bottom, &mut lay);
            }
            let notice = self.notice.as_ref().filter(|_| self.wake.is_none());
            let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
            let white = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.93, g: 0.93, b: 0.93, a: 1.0 }, None);
            let dark = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.7 }, None);
            if let (Ok(white), Ok(dark)) = (white, dark) {
                let pad = 10.0 * self.dpi;
                for (kind, text) in texts {
                    if matches!(kind, TextKind::Center) && self.wake.is_some() {
                        continue;
                    }
                    let w = wide(text);
                    let maxw = match kind {
                        TextKind::Stats => ow * 0.9,
                        _ => ow * 0.8,
                    };
                    let Ok(layout) = self.dw.CreateTextLayout(&w, &self.fmt, maxw, oh) else { continue };
                    let mut m = DWRITE_TEXT_METRICS::default();
                    let _ = layout.GetMetrics(&mut m);
                    let (x, y) = match kind {
                        TextKind::Stats => (pad * 2.0, pad * 2.0 + bar_bottom),
                        TextKind::Center => ((ow - m.width) / 2.0, (oh - m.height) / 2.0),
                        TextKind::Toast => ((ow - m.width) / 2.0, oh - m.height - 60.0 * self.dpi),
                    };
                    let bg = D2D_RECT_F { left: x - pad, top: y - pad, right: x + m.width + pad, bottom: y + m.height + pad };
                    if !matches!(kind, TextKind::Center) {
                        rt.FillRectangle(&bg, &dark);
                    }
                    rt.DrawTextLayout(windows_numerics::Vector2 { X: x, Y: y }, &layout, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
            }
            // 눌러야 하는 것이므로 통계 글자나 알림보다 위에
            if let Some(n) = notice {
                self.draw_notice(rt, n, bar_bottom, &mut lay);
            }
            *layout.lock().unwrap() = lay;
            let _ = rt.EndDraw(None, None);
        }
    }
}

#[derive(Clone, Copy)]
enum TextKind {
    Stats,
    Center,
    Toast,
}

struct Counters {
    shown: u32,
    recv: u32,
    bytes: usize,
    lat: Vec<f64>,
    dec: Vec<f64>,
    draw: Vec<f64>,
    /// 디코딩은 됐지만 그리기 전에 다음 프레임이 덮어써 화면에 못 나간 프레임 수
    overwritten: u32,
    /// 그리기 스레드 루프 한 바퀴 사이 간격의 1초 최댓값 (ms)
    max_gap: f64,
    /// g.draw() 한 번에 걸린 시간의 1초 최댓값 (ms)
    max_draw: f64,
}

impl Counters {
    fn new() -> Self {
        Counters {
            shown: 0,
            recv: 0,
            bytes: 0,
            lat: Vec::new(),
            dec: Vec::new(),
            draw: Vec::new(),
            overwritten: 0,
            max_gap: 0.0,
            max_draw: 0.0,
        }
    }
}

/// DWM 합성 타이밍에서 정해진 주사율(rateRefresh, Hz)을 읽는다.
fn dwm_nominal() -> Option<f64> {
    unsafe {
        let mut info = DWM_TIMING_INFO {
            cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        DwmGetCompositionTimingInfo(HWND::default(), &mut info).ok()?;
        (info.rateRefresh.uiDenominator > 0)
            .then(|| info.rateRefresh.uiNumerator as f64 / info.rateRefresh.uiDenominator as f64)
    }
}

/// 창이 있는 화면의 IDXGIOutput과 모니터 핸들을 찾는다.
/// 스왑체인의 GetContainingOutput()을 먼저 쓰고, 실패하면(숨긴 창·하이브리드 GPU 등)
/// 창이 있는 모니터에 해당하는 출력을 DXGI 어댑터에서 찾아 돌려준다.
fn find_output(hwnd: HWND, swap: &IDXGISwapChain1) -> Option<(IDXGIOutput, HMONITOR)> {
    unsafe {
        if let Ok(out) = swap.GetContainingOutput() {
            let mon = out.GetDesc().map(|d| d.Monitor).unwrap_or_default();
            return Some((out, mon));
        }
        let target = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut first = None;
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters(ai) {
            ai += 1;
            let mut oi = 0u32;
            while let Ok(out) = adapter.EnumOutputs(oi) {
                oi += 1;
                if let Ok(desc) = out.GetDesc() {
                    if desc.Monitor == target {
                        return Some((out, desc.Monitor));
                    }
                    if first.is_none() {
                        first = Some((out, desc.Monitor));
                    }
                }
            }
        }
        first
    }
}

/// IDXGIOutput을 VBlank 측정 스레드로 넘기기 위한 래퍼 (MTA에서 WaitForVBlank만 호출)
struct SendOutput(IDXGIOutput);
// SAFETY: COM MTA에서 얻은 DXGI 출력은 별도 MTA 스레드에서 WaitForVBlank() 호출용으로 전달 가능
unsafe impl Send for SendOutput {}

/// 화면(출력)의 수직 동기 신호(VBlank)를 별도 스레드에서 직접 세어 실제 주사율을 잰다.
struct VBlankMonitor {
    count: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    /// WaitForVBlank 실패 등으로 새 출력이 필요할 때 켠다
    need_output: Arc<AtomicBool>,
    /// 그리기 스레드가 새 출력을 slot에 넣어 두었을 때 켠다
    has_new: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<SendOutput>>>,
    /// 현재 측정 중인 모니터 핸들 (창이 다른 모니터로 옮겨졌는지 비교용)
    mon: HMONITOR,
    last_check: Instant,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VBlankMonitor {
    fn start(hwnd: HWND, swap: &IDXGISwapChain1) -> Self {
        let count = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let need_output = Arc::new(AtomicBool::new(false));
        let has_new = Arc::new(AtomicBool::new(false));
        let (init_out, mon) = match find_output(hwnd, swap) {
            Some((o, m)) => {
                has_new.store(true, Ordering::Release);
                (Some(SendOutput(o)), m)
            }
            None => {
                need_output.store(true, Ordering::Relaxed);
                (None, HMONITOR::default())
            }
        };
        let slot = Arc::new(Mutex::new(init_out));
        let (c, st, need, hn, sl) = (count.clone(), stop.clone(), need_output.clone(), has_new.clone(), slot.clone());
        let thread = std::thread::Builder::new()
            .name("vblank".into())
            .spawn(move || {
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_MULTITHREADED,
                    );
                }
                let mut out: Option<SendOutput> = None;
                let mut fast_streak = 0u32;
                while !st.load(Ordering::Relaxed) {
                    if hn.swap(false, Ordering::AcqRel) {
                        out = sl.lock().unwrap().take();
                        fast_streak = 0;
                    }
                    let t0 = Instant::now();
                    let ok = match &out {
                        Some(o) => unsafe { o.0.WaitForVBlank().is_ok() },
                        None => false,
                    };
                    if ok {
                        // 가상 디스플레이 등에서 기다리지 않고 바로 돌아오는 경우(바쁜 반복 방지)
                        if t0.elapsed() < Duration::from_millis(1) {
                            fast_streak += 1;
                            if fast_streak >= 5 {
                                out = None;
                                need.store(true, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        } else {
                            fast_streak = 0;
                        }
                        c.fetch_add(1, Ordering::Relaxed);
                    } else {
                        out = None;
                        need.store(true, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                drop(out);
            })
            .ok();
        VBlankMonitor {
            count,
            stop,
            need_output,
            has_new,
            slot,
            mon,
            last_check: Instant::now(),
            thread,
        }
    }

    fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// 몇 초마다 또는 실패 시 창이 있는 출력을 다시 확인해 갱신한다.
    fn poll_refresh(&mut self, hwnd: HWND, swap: &IDXGISwapChain1) {
        let failed = self.need_output.swap(false, Ordering::Relaxed);
        if !failed && self.last_check.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.last_check = Instant::now();
        let Some((out, mon)) = find_output(hwnd, swap) else {
            self.need_output.store(true, Ordering::Relaxed);
            return;
        };
        if failed || mon != self.mon || self.mon == HMONITOR::default() {
            self.mon = mon;
            *self.slot.lock().unwrap() = Some(SendOutput(out));
            self.has_new.store(true, Ordering::Release);
        }
    }
}

impl Drop for VBlankMonitor {
    fn drop(&mut self) {
        // 기다리지(join) 않는다: 화면이 꺼진 동안 WaitForVBlank가 오래 멈춰 있으면 창 닫기까지 멈추므로.
        // 스레드는 다음 수직 동기 신호 뒤 stop을 보고 스스로 끝난다.
        self.stop.store(true, Ordering::Relaxed);
        drop(self.thread.take());
    }
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

impl Dec for Decoder {
    type Pic = Frame;
    fn decode(&mut self, data: &[u8]) -> std::result::Result<Vec<Frame>, String> {
        Decoder::decode(self, data).map_err(|e| e.to_string())
    }
    fn bt709(&self) -> bool {
        self.bt709
    }
}

/// 디코딩 스레드로 넘기는 장치 관리자 (여러 스레드에서 쓰라고 만든 것이다)
struct SendManager(IMFDXGIDeviceManager);
unsafe impl Send for SendManager {}

/// 모니터 하나의 디코딩 스레드를 시작한다
fn start_worker(monitor: usize, manager: &IMFDXGIDeviceManager, net: &Net, tx: &Sender<Msg>) -> Worker<Frame> {
    let (manager, net, tx) = (SendManager(manager.clone()), net.clone(), tx.clone());
    Worker::start(
        monitor + 1,
        move |codec, size| {
            let manager = &manager;
            let d = Decoder::new(Some(&manager.0), codec, size).map_err(|e| e.to_string())?;
            // CPU 디코더의 결과는 그리지 못한다 (까만 화면으로 두지 않고 안내가 나오게)
            if d.gpu { Ok(d) } else { Err("GPU 디코더가 아님".into()) }
        },
        move || net.send(kf_message(Some(monitor))),
        move || {
            let _ = tx.send(Msg::Decoded);
        },
    )
}

/// 그림이 없는 칸에 보여 줄 안내의 종류
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    None,
    /// 호스트가 멈췄다고 알림
    Off,
    /// 이 PC의 디코더가 안 됨
    Fail,
    /// 까닭을 모른 채 오지 않음
    Missing,
}

/// 여러 대 보기의 모니터 한 칸
struct MonSlot<P> {
    monitor: usize,
    /// 어느 장치인지 (MonitorInfo::stream_key) — 번호가 같아도 이것이 다르면 다른 모니터다
    key: String,
    work: Worker<P>,
    /// 호스트가 알려 준 화면 크기 (0이면 아직 모름)
    size: (u32, u32),
    /// 이 번호로 오는 패킷이 이 모니터의 것임을 앎 (번호가 바뀐 직후에는 앞 모니터의 패킷이 아직 올 수 있다)
    open: bool,
    /// 이때까지 호스트가 새로 시작하지 않으면 키 프레임을 달라고 한다
    nudge: Option<Instant>,
    /// 멈출 때마다 하나씩 (멈추기 전에 디코딩하던 그림을 버리려고)
    turn: u32,
    last: Option<Pic<P>>,
    undrawn: bool,
    /// 호스트가 알려 준 멈춘 까닭
    off: Option<String>,
    fail: Option<Fail>,
    dec: Option<Codec>,
    /// 디코딩 한 장에 걸리는 시간 (ms, 최근 쪽에 무게를 둔 평균)
    dec_ms: f64,
    shown: u32,
    last_fps: f64,
    /// 화면을 기다리기 시작한 때
    since: Instant,
    /// 지금 화면에 나가 있는 안내
    note: Note,
}

impl<P: Send + 'static> MonSlot<P> {
    /// known: 이 모니터를 이 번호로 받던 적이 있으면 그 크기
    fn new(monitor: usize, key: String, known: Option<(u32, u32)>, work: Worker<P>, now: Instant) -> Self {
        Self {
            monitor,
            key,
            work,
            size: known.unwrap_or((0, 0)),
            open: false,
            nudge: known.map(|_| now + NUDGE_AFTER),
            turn: 0,
            last: None,
            undrawn: false,
            off: None,
            fail: None,
            dec: None,
            dec_ms: 0.0,
            shown: 0,
            last_fps: 0.0,
            since: now,
            note: Note::None,
        }
    }

    /// 호스트가 이 모니터의 인코더를 (다시) 열었다: 바로 뒤에 키 프레임이 온다
    fn video(&mut self, size: (u32, u32), now: Instant) {
        self.size = size;
        self.open = true;
        self.nudge = None;
        if self.off.take().is_some() || self.last.is_none() {
            self.since = now;
        }
    }

    /// 호스트가 이 번호로 아직 다른 모니터를 보내고 있다: 이 모니터를 열었다는 알림(video)이 올 때까지 받지 않는다
    fn other(&mut self) {
        self.size = (0, 0);
        self.open = false;
        self.nudge = None;
    }

    /// 호스트가 이 모니터를 멈췄다: 마지막 장면을 지우고 까닭을 보여 준다
    fn stop(&mut self, why: String) {
        self.off = Some(why);
        self.turn = self.work.off();
        self.last = None;
        self.undrawn = false;
        self.nudge = None;
        self.dec = None;
        self.fail = None;
    }

    fn packet(&mut self, codec: Codec, key: bool, lo: Option<u8>, data: Vec<u8>, cap: f64, now: Instant) {
        if self.off.is_some() {
            return;
        }
        if !self.open {
            if !key || self.size == (0, 0) {
                return;
            }
            self.open = true;
            self.nudge = None;
        }
        self.work.send(Packet { codec, key, lo, size: self.size, data, cap, at: now, turn: self.turn });
    }

    /// 디코딩 스레드가 남겨 둔 것을 가져온다
    fn take(&mut self, c: &mut Counters) {
        let mut o = self.work.out();
        let (pic, ms) = (o.pic.take(), std::mem::take(&mut o.dec_ms));
        c.overwritten += std::mem::take(&mut o.overwritten);
        (self.dec, self.fail) = (o.dec, o.fail);
        drop(o);
        for v in ms {
            self.dec_ms = if self.dec_ms == 0.0 { v } else { self.dec_ms * 0.9 + v * 0.1 };
            c.dec.push(v);
        }
        if self.off.is_some() {
            self.fail = None;
        }
        if self.fail.is_some() {
            self.last = None;
            self.undrawn = false;
        }
        if let Some(p) = pic.filter(|p| p.turn == self.turn && self.off.is_none()) {
            c.overwritten += u32::from(self.undrawn);
            self.last = Some(p);
            self.undrawn = true;
        }
    }

    /// 지금 보여 줄 안내. 화면이 안 바뀌어 새 프레임이 없는 것은 안내가 아니다 (마지막 장면이 그대로 있다)
    fn note_at(&self, now: Instant) -> Note {
        if self.off.is_some() {
            Note::Off
        } else if self.fail.is_some() {
            Note::Fail
        } else if self.last.is_none() && now.saturating_duration_since(self.since) >= MISSING_AFTER {
            Note::Missing
        } else {
            Note::None
        }
    }

    fn note_text(&self) -> Option<String> {
        let why = match self.note {
            Note::None => return None,
            Note::Off => match self.off.as_deref().map(str::trim) {
                Some(w) if !w.is_empty() => w.to_string(),
                _ => tr("원격 PC가 이 모니터의 화면을 보내지 못하고 있습니다", "The remote PC can't send this monitor's screen").into(),
            },
            Note::Fail => {
                let codec = self.fail.map(|f| f.codec).unwrap_or(Codec::H264);
                let head = if ko() {
                    format!("이 PC에서 이 모니터의 영상({})을 풀지 못하고 있습니다", codec.name())
                } else {
                    format!("This PC can't decode this monitor's video ({})", codec.name())
                };
                let tail = if codec == Codec::H264 {
                    tr("그래픽 드라이버를 확인하거나 보는 모니터 수를 줄여 보세요", "Check the graphics driver, or view fewer monitors")
                } else {
                    tr("설정 막대에서 코덱을 H.264로 바꿔 보세요", "Try switching the codec to H.264 in the settings bar")
                };
                format!("{head}\n{tail}")
            }
            Note::Missing => tr("이 모니터의 화면을 받지 못하고 있습니다", "Not receiving video for this monitor").into(),
        };
        Some(format!("{} {}\n{why}", tr("모니터", "Monitor"), self.monitor + 1))
    }
}

/// 곧 끝날 디코딩이 있는지 (있으면 조금 기다렸다가 같이 그린다)
fn more_soon<P: Send + 'static>(slots: &[MonSlot<P>]) -> bool {
    slots.iter().any(|s| s.last.is_some() && s.dec_ms < HOLD_FAST && s.work.busy())
}

/// 어느 모니터에서도 디코더가 되지 않는 코덱 (H.264 말고 — 바꿀 코덱이 더 없다).
/// 하나라도 되면 바꾸지 않는다: 안 되는 칸에만 안내를 띄우고 나머지는 그대로 본다
fn dead_codec<P: Send + 'static>(slots: &[MonSlot<P>], now: Instant) -> Option<Codec> {
    if slots.iter().any(|s| s.dec.is_some() || (s.fail.is_none() && s.work.busy())) {
        return None;
    }
    slots
        .iter()
        .filter_map(|s| s.fail)
        .find(|f| f.codec != Codec::H264 && now.saturating_duration_since(f.since) >= ALL_FAILED)
        .map(|f| f.codec)
}

fn format_multi_stats<P: Send + 'static>(slots: &[MonSlot<P>]) -> String {
    let prefix = tr("모니터", "Monitors");
    let parts: Vec<String> = slots
        .iter()
        .map(|s| {
            let n = s.monitor + 1;
            let none = match s.note {
                Note::Off => tr("멈춤", "stopped"),
                Note::Fail => tr("디코더 안 됨", "decoder failed"),
                _ => tr("화면 없음", "no video"),
            };
            match &s.last {
                Some(p) => format!("[{n}] {}×{} {:.0} fps", p.size.0, p.size.1, s.last_fps),
                None => format!("[{n}] {none}"),
            }
        })
        .collect();
    format!("{prefix}  {}", parts.join(" · "))
}

fn recompute_multi_layout<P>(monitors: &[MonitorInfo], selected: &[usize], slots: &[MonSlot<P>], size: (u32, u32)) -> layout::Layout {
    let vids: Vec<(usize, u32, u32)> =
        slots.iter().filter(|s| s.size.0 > 0 && s.size.1 > 0).map(|s| (s.monitor, s.size.0, s.size.1)).collect();
    compute_view_layout(monitors, selected, &vids, size.0, size.1)
}

/// 영상 정보(video)가 어느 장치의 것인지: 호스트가 알려 준 id, 없으면(예전 호스트) 지금 목록에서 그 번호의 장치
pub(crate) fn video_key(id: Option<String>, monitors: &[MonitorInfo], index: usize) -> String {
    id.filter(|id| !id.trim().is_empty())
        .or_else(|| monitors.iter().find(|m| m.index == index).map(|m| m.stream_key().to_string()))
        .unwrap_or_default()
}

/// 그리기 스레드를 시작한다. hwnd는 isize로 넘긴다 (스레드 사이로 HWND를 보내기 위해).
/// tx는 rx의 짝 (디코딩 스레드가 이것으로 그리기 스레드를 깨운다). 끝낼 때는 Msg::Quit을 보낸다.
#[allow(clippy::too_many_arguments)]
pub fn spawn(hwnd: isize, dpi: f32, tx: Sender<Msg>, rx: Receiver<Msg>, net: Net, status: Arc<Mutex<Status>>, mut vsync: bool,
             mut stats_on: bool, layout: Arc<Mutex<BarLayout>>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("render".into())
        .spawn(move || unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
            let hwnd = HWND(hwnd as *mut _);
            let mut g = match Gfx::new(hwnd, dpi) {
                Ok(g) => g,
                Err(e) => {
                    log!("Direct3D 초기화 실패: {e}");
                    return;
                }
            };
            // 한 대만 볼 때의 상태 (이 스레드가 바로 디코딩한다)
            let mut dec: Option<Decoder> = None;
            let mut dec_failed: Option<Codec> = None;
            let mut stream_size = (0u32, 0u32);
            let mut single_seq = SeqTracker::new();
            let mut last: Option<Frame> = None;
            // last에 들어 있는 프레임이 아직 화면에 그려지지 않았는지 (다음 프레임이 덮어쓰면 계수)
            let mut undrawn = false;
            let mut vsize = (0u32, 0u32);
            // 여러 대에서 한 대로 돌아왔는데 호스트가 새로 시작하지 않으면 이때 키 프레임을 달라고 한다
            let mut single_nudge: Option<Instant> = None;
            // 여러 대 보기의 상태 (고른 모니터가 두 대 이상일 때만)
            let mut monitors_info: Vec<MonitorInfo> = Vec::new();
            let mut selected_monitors: Vec<usize> = Vec::new();
            let mut is_multi = false;
            let mut mon_slots: Vec<MonSlot<Frame>> = Vec::new();
            // 번호마다 호스트가 마지막으로 알려 준 화면 크기와 그때 그 번호의 모니터
            let mut sizes: HashMap<usize, (String, (u32, u32))> = HashMap::new();
            let mut cur_layout = layout::Layout { win_w: 0, win_h: 0, tiles: Vec::new() };
            // 다른 모니터의 그림을 기다렸다가 같이 그리는 중 (언제까지)
            let mut hold: Option<Instant> = None;

            let mut streaming = false;
            let mut center = String::from(tr("호스트에 연결 중…", "Connecting to the host…"));
            let mut toast: Option<(String, Instant)> = None;
            // 원격 PC에 켜진 모니터가 없음 (모니터가 돌아왔으면 안내를 내릴 때)
            let mut no_display: Option<Option<Instant>> = None;
            let mut stats_text = String::new();
            let mut bar: Option<Bar> = None;
            let mut stats_log_n = 0u32;
            let mut c = Counters::new();
            let mut last_stats = Instant::now();
            let mut last_tick = Instant::now();
            let mut vblank = VBlankMonitor::start(hwnd, &g.swap);
            let mut last_vblank = vblank.count();
            loop {
                let tick_now = Instant::now();
                c.max_gap = c.max_gap.max(tick_now.duration_since(last_tick).as_secs_f64() * 1000.0);
                last_tick = tick_now;
                let mut msgs = Vec::new();
                let wait = hold.map_or(Duration::from_millis(50), |t| t.saturating_duration_since(tick_now));
                match rx.recv_timeout(wait) {
                    Ok(m) => msgs.push(m),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Ok(m) = rx.try_recv() {
                    msgs.push(m);
                }
                let mut dirty = false;
                let mut new_cap: Option<f64> = None;
                let mut quit = false;
                for m in msgs {
                    match m {
                        Msg::LayoutSpec { monitors, selected } => {
                            let next_multi = selected.len() >= 2;
                            monitors_info = monitors;
                            selected_monitors = selected;
                            // 한 대만 보는 동안에는 여기서 아무것도 하지 않는다: 모니터를 바꿔도 새 화면이 올 때까지
                            // 앞 화면이 그대로 있고, 첫 키 프레임이 이 알림보다 먼저 와도 잃지 않는다
                            if next_multi {
                                let now = Instant::now();
                                if !is_multi {
                                    dec = None;
                                    last = None;
                                    undrawn = false;
                                    single_nudge = None;
                                    single_seq.reset();
                                    g.clear_single_slot();
                                }
                                // 번호와 장치가 모두 그대로인 칸은 이어서 쓰고, 나머지는 디코더까지 새로
                                let mut old = std::mem::take(&mut mon_slots);
                                let mut kept = Vec::new();
                                for &mi in &selected_monitors {
                                    let key = monitors_info.iter().find(|m| m.index == mi).map(|m| m.stream_key().to_string()).unwrap_or_default();
                                    if let Some(i) = old.iter().position(|s| s.monitor == mi && s.key == key) {
                                        mon_slots.push(old.swap_remove(i));
                                        kept.push(mi);
                                        continue;
                                    }
                                    let known = sizes.get(&mi).filter(|(k, _)| *k == key).map(|(_, sz)| *sz);
                                    let work = start_worker(mi, &g.manager, &net, &tx);
                                    mon_slots.push(MonSlot::new(mi, key, known, work, now));
                                }
                                g.retain_multi_slots(&kept);
                                cur_layout = recompute_multi_layout(&monitors_info, &selected_monitors, &mon_slots, g.size);
                                dirty = true;
                            } else if is_multi {
                                mon_slots.clear();
                                g.clear_multi_slots();
                                single_seq.reset();
                                vsize = stream_size;
                                single_nudge = Some(Instant::now() + NUDGE_AFTER);
                                dirty = true;
                            }
                            is_multi = next_multi;
                        }
                        Msg::Packet { kind, key, monitor, mon_seq_lo, data, cap } => {
                            // 보기를 바꾼 뒤 늦게 온 것은 버린다 (한 대만 볼 때의 머리에는 모니터 번호가 없다)
                            if is_multi != monitor.is_some() {
                                continue;
                            }
                            if let Some(mon) = monitor {
                                c.recv += 1;
                                c.bytes += data.len();
                                let Some(slot) = mon_slots.iter_mut().find(|s| s.monitor == mon) else { continue };
                                let Some(codec) = Codec::from_kind(kind) else { continue };
                                slot.packet(codec, key, mon_seq_lo, data, cap, Instant::now());
                            } else {
                                c.recv += 1;
                                c.bytes += data.len();
                                let Some(codec) = Codec::from_kind(kind) else { continue };
                                // 코덱이나 화면 크기가 바뀌면 디코더를 새로 만든다 (호스트도 키 프레임부터 다시 보냄)
                                if dec.as_ref().map(|d| (d.codec, d.size)) != Some((codec, stream_size)) {
                                    dec = None;
                                    if dec_failed != Some(codec) {
                                        match Decoder::new(Some(&g.manager), codec, stream_size) {
                                            Ok(d) => dec = Some(d),
                                            Err(e) => {
                                                log!("디코더를 만들지 못함 ({}): {e}", codec.name());
                                                dec_failed = Some(codec);
                                                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                                                    Some(hwnd), WM_APP_DECFAIL, WPARAM(kind as usize), LPARAM(0));
                                            }
                                        }
                                    }
                                    single_seq.reset();
                                    last = None;
                                    undrawn = false;
                                }
                                let Some(d) = dec.as_mut() else { continue };
                                let now = Instant::now();
                                if single_seq.on_packet(key, None, now) != PacketDecision::Decode {
                                    continue;
                                }
                                let t0 = Instant::now();
                                match d.decode(&data) {
                                    Ok(frames) => {
                                        c.dec.push(t0.elapsed().as_secs_f64() * 1000.0);
                                        let n = frames.len() as u32;
                                        if let Some(f) = frames.into_iter().last() {
                                            if undrawn {
                                                c.overwritten += 1;
                                            }
                                            c.overwritten += n - 1;
                                            last = Some(f);
                                            new_cap = Some(cap);
                                            undrawn = true;
                                        }
                                    }
                                    Err(e) => {
                                        log!("디코딩 오류: {e}");
                                        if single_seq.on_decode_error(now) {
                                            net.send(kf_message(None));
                                        }
                                    }
                                }
                            }
                        }
                        Msg::VideoSize { monitor: Some(mon), w, h, id } => {
                            no_display = None;
                            let key = video_key(id, &monitors_info, mon);
                            sizes.insert(mon, (key.clone(), (w, h)));
                            if let Some(slot) = mon_slots.iter_mut().find(|s| s.monitor == mon) {
                                // 목록의 순서가 바뀐 직후: 이 번호로 아직 앞 모니터가 온다
                                if slot.key == key { slot.video((w, h), Instant::now()) } else { slot.other() }
                                cur_layout = recompute_multi_layout(&monitors_info, &selected_monitors, &mon_slots, g.size);
                                dirty = true;
                            }
                        }
                        Msg::VideoSize { monitor: None, w, h, .. } => {
                            dirty |= no_display.take().is_some();
                            stream_size = (w, h);
                            single_nudge = None;
                            if !is_multi {
                                vsize = (w, h);
                            }
                        }
                        Msg::MonOff { monitor, why } => {
                            if let Some(slot) = mon_slots.iter_mut().find(|s| s.monitor == monitor) {
                                slot.stop(why);
                                g.drop_multi_slot(monitor);
                                dirty = true;
                            }
                        }
                        // 마지막 장면을 지우고 가운데에 안내를 띄운다 (여러 대면 칸 대신). 알림은 창이 지운다 (NoToast)
                        Msg::NoDisplay => {
                            no_display = Some(None);
                            last = None;
                            undrawn = false;
                            new_cap = None;
                            dirty = true;
                        }
                        Msg::Monitors => {
                            if let Some(until) = &mut no_display {
                                until.get_or_insert(Instant::now() + BACK_WAIT);
                            }
                        }
                        Msg::Decoded => {} // 아래에서 가져간다
                        Msg::Resize(w, h) => {
                            g.resize(w, h);
                            if is_multi {
                                cur_layout = recompute_multi_layout(&monitors_info, &selected_monitors, &mon_slots, g.size);
                            }
                            dirty = true;
                        }
                        Msg::VSync(v) => {
                            vsync = v;
                        }
                        Msg::Stats(s) => {
                            stats_on = s;
                            dirty = true;
                        }
                        Msg::Toast(t) => {
                            toast = Some((t, Instant::now() + Duration::from_millis(2500)));
                            dirty = true;
                        }
                        Msg::ToastFor(t, ms) => {
                            toast = Some((t, Instant::now() + Duration::from_millis(ms)));
                            dirty = true;
                        }
                        Msg::NoToast => {
                            toast = None;
                            dirty = true;
                        }
                        Msg::Center(t) => {
                            center = t;
                            dirty = true;
                        }
                        Msg::Streaming(s) => {
                            streaming = s;
                            no_display = None;
                            if !s {
                                last = None;
                                undrawn = false;
                                dec = None;
                                dec_failed = None;
                                single_seq.reset();
                                single_nudge = None;
                                mon_slots.clear();
                                sizes.clear();
                                g.clear_single_slot();
                                g.clear_multi_slots();
                            }
                            dirty = true;
                        }
                        Msg::Toolbar(b) => {
                            bar = b;
                            dirty = true;
                        }
                        Msg::Wake(w) => {
                            g.wake = w;
                            dirty = true;
                        }
                        Msg::Notice(n) => {
                            g.notice = n;
                            dirty = true;
                        }
                        Msg::Quit => quit = true,
                    }
                }
                if quit {
                    break;
                }
                if let Some((_, until)) = &toast {
                    if Instant::now() >= *until {
                        toast = None;
                        dirty = true;
                    }
                }
                if no_display.flatten().is_some_and(|t| Instant::now() >= t) {
                    no_display = None;
                    dirty = true;
                }
                if single_nudge.is_some_and(|t| Instant::now() >= t) {
                    single_nudge = None;
                    if last.is_none() {
                        net.send(kf_message(None));
                    }
                }
                if is_multi {
                    let now = Instant::now();
                    for s in &mut mon_slots {
                        s.take(&mut c);
                        if s.nudge.is_some_and(|t| now >= t) {
                            s.nudge = None;
                            net.send(kf_message(Some(s.monitor)));
                        }
                        let note = s.note_at(now);
                        if note != s.note {
                            if note == Note::Fail {
                                g.drop_multi_slot(s.monitor);
                            }
                            s.note = note;
                            dirty = true;
                        }
                    }
                    if let Some(codec) = dead_codec(&mon_slots, now).filter(|c| dec_failed != Some(*c)) {
                        dec_failed = Some(codec);
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            Some(hwnd), WM_APP_DECFAIL, WPARAM(codec.kind() as usize), LPARAM(0));
                    }
                }
                if last_stats.elapsed() >= Duration::from_secs(1) {
                    let span = last_stats.elapsed().as_secs_f64();
                    last_stats = Instant::now();
                    // 실제 화면 주사율: 별도 스레드가 출력의 WaitForVBlank()로 센 누적 횟수 증가량 / 경과 시간
                    let cur_vblank = vblank.count();
                    let dv = cur_vblank.wrapping_sub(last_vblank);
                    last_vblank = cur_vblank;
                    let actual_hz = (dv > 0).then(|| dv as f64 / span);
                    let nominal_hz = dwm_nominal();
                    vblank.poll_refresh(hwnd, &g.swap);
                    let display_hz = match actual_hz {
                        Some(hz) => format!("{} {:.0} Hz", tr("화면", "display"), hz),
                        None => format!("{} -", tr("화면", "display")),
                    };
                    let multi_line = if is_multi {
                        for s in &mut mon_slots {
                            s.last_fps = s.shown as f64 / span;
                            s.shown = 0;
                        }
                        format!("{}\n", format_multi_stats(&mon_slots))
                    } else {
                        String::new()
                    };
                    let dec_label = if is_multi {
                        mon_slots
                            .iter()
                            .find_map(|s| s.dec)
                            .map(|c| format!("{} GPU", c.name()))
                            .unwrap_or_else(|| "-".into())
                    } else {
                        dec.as_ref()
                            .map(|d| format!("{} {}", d.codec.name(), if d.gpu { "GPU" } else { "CPU" }))
                            .unwrap_or_else(|| "-".into())
                    };
                    let st = status.lock().unwrap();
                    let lat = if c.lat.is_empty() {
                        "-".to_string()
                    } else {
                        format!("{:.0} ms ({} {:.0})", avg(&c.lat), tr("최대", "max"), c.lat.iter().cloned().fold(0.0, f64::max))
                    };
                    // 소리가 들리기까지 걸린 시간과 영상 지연의 차이 (입 모양이 맞는지). 영상 지연은 그리기를 마친 때까지라
                    // 모니터에 실제로 나오기까지의 몇 ms는 빠져 있다 (그만큼 소리가 늦은 쪽으로 보임)
                    let audio_line = match st.audio_delay {
                        Some(ad) if !c.lat.is_empty() => {
                            let gap = ad - avg(&c.lat);
                            let rel = match (ko(), gap >= 0.0) {
                                (true, true) => format!("영상보다 {:.0} ms 늦음", gap),
                                (true, false) => format!("영상보다 {:.0} ms 빠름", -gap),
                                (false, true) => format!("{:.0} ms behind video", gap),
                                (false, false) => format!("{:.0} ms ahead of video", -gap),
                            };
                            format!("{}  {} {ad:.0} ms ({rel})", st.audio, tr("소리 지연", "sound delay"))
                        }
                        _ => st.audio.clone(),
                    };
                    let fmt = if ko() {
                        ["디코더", "수직동기", "표시", "수신", "지연", "디코딩", "그리기"]
                    } else {
                        ["decoder", "vsync", "shown", "received", "latency", "decode", "draw"]
                    };
                    stats_text = format!(
                        "{}  {} {}  {} {}  {}  {}\n{multi_line}{} {:.0} fps  {} {:.0} fps  {:.1} Mbps\n{} {}  RTT {:.1} ms  {} {:.1} ms  {} {:.1} ms\n{}\n{}\n{}\n{}",
                        st.video,
                        fmt[0],
                        dec_label,
                        fmt[1],
                        if vsync { tr("켬", "on") } else { tr("끔", "off") },
                        display_hz,
                        crate::net::path_label(),
                        fmt[2],
                        c.shown as f64 / span,
                        fmt[3],
                        c.recv as f64 / span,
                        c.bytes as f64 * 8.0 / span / 1e6,
                        fmt[4],
                        lat,
                        net.shared.rtt(),
                        fmt[5],
                        avg(&c.dec),
                        fmt[6],
                        avg(&c.draw),
                        st.host,
                        audio_line,
                        st.mode,
                        help()
                    );
                    drop(st);
                    // 통계를 로그에도 남긴다 (5초마다, 시험 모드는 매초) — 문제를 찾거나 원격으로 확인할 때 쓴다
                    stats_log_n += 1;
                    if streaming && (std::env::var_os("RD_TEST").is_some() || stats_log_n % 5 == 0) {
                        let act_s = actual_hz.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into());
                        let nom_s = nominal_hz.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into());
                        log!(
                            "통계: {} | 화면 실제 {act_s} Hz(정해진 {nom_s}) 덮어씀 {} 공백 최대 {:.0} ms 그리기 최대 {:.0} ms",
                            stats_text.lines().take(if is_multi { 7 } else { 6 }).collect::<Vec<_>>().join(" | "),
                            c.overwritten,
                            c.max_gap,
                            c.max_draw
                        );
                        if let Some(d) = crate::net::p2p_debug() {
                            log!("직접 연결: {d}");
                        }
                    }
                    c = Counters::new();
                    if stats_on {
                        dirty = true;
                    }
                }
                // 여러 대: 이번에 모인 새 그림들을 한 번에 그린다
                let fresh = is_multi && streaming && mon_slots.iter().any(|s| s.undrawn);
                if fresh && !dirty && more_soon(&mon_slots) {
                    let now = Instant::now();
                    if now < *hold.get_or_insert(now + HOLD) {
                        continue;
                    }
                }
                hold = None;
                if new_cap.is_some() || dirty || fresh {
                    let t0 = Instant::now();
                    let mut texts: Vec<(TextKind, &str)> = Vec::new();
                    let blank = streaming && no_display.is_some();
                    let center = if blank { no_display_text() } else { center.as_str() };
                    let center_text;
                    let t_draw;
                    if is_multi {
                        let any_frame = streaming && mon_slots.iter().any(|s| s.last.is_some());
                        let any_note = streaming && mon_slots.iter().any(|s| s.note != Note::None);
                        if blank || (!any_frame && !any_note) {
                            center_text = g.center_text(center);
                            texts.push((TextKind::Center, center_text.as_str()));
                        }
                        if stats_on && !stats_text.is_empty() {
                            texts.push((TextKind::Stats, stats_text.as_str()));
                        }
                        if let Some((t, _)) = &toast {
                            texts.push((TextKind::Toast, t.as_str()));
                        }
                        let tiles: Vec<TileDraw<'_>> = cur_layout
                            .tiles
                            .iter()
                            .filter(|_| !blank)
                            .filter_map(|tile| {
                                let slot = mon_slots.iter().find(|s| s.monitor == tile.monitor)?;
                                let pic = slot.last.as_ref().filter(|_| streaming);
                                Some(TileDraw {
                                    monitor: tile.monitor,
                                    rect: tile.rect,
                                    frame: pic.map(|p| &p.frame),
                                    vw: pic.map_or(0, |p| p.size.0),
                                    vh: pic.map_or(0, |p| p.size.1),
                                    bt709: pic.is_some_and(|p| p.bt709),
                                    note: slot.note_text().filter(|_| streaming && pic.is_none()),
                                })
                            })
                            .collect();
                        t_draw = Instant::now();
                        g.draw_multi(&tiles, &texts, bar.as_ref(), &layout, vsync);
                        c.max_draw = c.max_draw.max(t_draw.elapsed().as_secs_f64() * 1000.0);
                    } else {
                        let show_video = streaming && last.is_some() && !blank;
                        if !show_video {
                            center_text = g.center_text(center);
                            texts.push((TextKind::Center, center_text.as_str()));
                        }
                        if stats_on && !stats_text.is_empty() {
                            texts.push((TextKind::Stats, stats_text.as_str()));
                        }
                        if let Some((t, _)) = &toast {
                            texts.push((TextKind::Toast, t.as_str()));
                        }
                        let bt709 = dec.as_ref().map(|d| d.bt709).unwrap_or(false);
                        let frame = if show_video { last.as_ref() } else { None };
                        if let Some(f) = frame {
                            let mut d = D3D11_TEXTURE2D_DESC::default();
                            f.tex.GetDesc(&mut d);
                            if vsize == (0, 0) {
                                vsize = (d.Width, d.Height);
                            }
                        }
                        t_draw = Instant::now();
                        g.draw(frame, vsize.0, vsize.1, bt709, &texts, bar.as_ref(), &layout, vsync);
                        c.max_draw = c.max_draw.max(t_draw.elapsed().as_secs_f64() * 1000.0);
                        if frame.is_some() {
                            undrawn = false;
                        }
                    }
                    let late = |cap: f64, c: &mut Counters| {
                        if let Some(off) = net.shared.offset() {
                            let l = crate::now_ms() + off - cap;
                            if l > -50.0 && l < 10000.0 {
                                c.lat.push(l.max(0.0));
                            }
                        }
                    };
                    if new_cap.is_some() || fresh {
                        c.shown += 1;
                        c.draw.push(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    if let Some(cap) = new_cap {
                        late(cap, &mut c);
                    }
                    if fresh {
                        for s in &mut mon_slots {
                            if let Some(p) = s.last.as_ref().filter(|_| s.undrawn) {
                                late(p.cap, &mut c);
                                s.undrawn = false;
                                s.shown += 1;
                            }
                        }
                    }
                }
                // 단일 모니터: 영상 크기는 UI가 'video' 메시지로 알려 준다
                if !is_multi {
                    if let Ok(st) = status.try_lock() {
                        if let Some((w, h)) = parse_size(&st.video) {
                            vsize = (w, h);
                        }
                    }
                }
            }
            drop(vblank);
            // 디코딩 스레드가 디코더를 놓을 때까지 잠깐 기다린다 (멈춰 버린 디코더 때문에 창이 안 닫히지는 않게)
            let ends: Vec<_> = mon_slots.into_iter().filter_map(|s| s.work.close()).collect();
            let until = Instant::now() + Duration::from_secs(1);
            while ends.iter().any(|h| !h.is_finished()) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(last);
            drop(dec);
            let _ = MFShutdown();
        })
        .expect("render thread")
}

fn parse_size(s: &str) -> Option<(u32, u32)> {
    let first = s.split_whitespace().next()?;
    let (w, h) = first.split_once('×')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    /// 가짜 디코더: 첫 바이트가 그림이 된다
    struct Fake;
    impl Dec for Fake {
        type Pic = u8;
        fn decode(&mut self, data: &[u8]) -> std::result::Result<Vec<u8>, String> {
            Ok(vec![data[0]])
        }
        fn bt709(&self) -> bool {
            false
        }
    }

    /// ok: H.265 디코더를 만들 수 있는지
    fn slot(m: usize, known: Option<(u32, u32)>, ok: bool) -> MonSlot<u8> {
        let open = move |c: Codec, _| if ok || c == Codec::H264 { Ok(Fake) } else { Err("시험".to_string()) };
        MonSlot::new(m, format!("id-{m}"), known, Worker::start(m + 1, open, || {}, || {}), Instant::now())
    }

    fn feed(s: &mut MonSlot<u8>, codec: Codec, key: bool, v: u8) {
        s.packet(codec, key, Some(v), vec![v], 0.0, Instant::now());
        while s.work.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        s.take(&mut Counters::new());
    }

    fn shown(s: &MonSlot<u8>) -> Option<u8> {
        s.last.as_ref().map(|p| p.frame)
    }

    #[test]
    fn stopped_monitor_loses_its_picture_until_video_comes_back() {
        let mut s = slot(1, None, true);
        s.video((640, 360), Instant::now());
        feed(&mut s, Codec::H264, true, 1);
        feed(&mut s, Codec::H264, false, 2);
        assert_eq!(shown(&s), Some(2));
        // 화면이 안 바뀌어 한참 새 프레임이 없는 것은 멈춘 것이 아니다
        let later = Instant::now() + Duration::from_secs(600);
        assert_eq!((s.note_at(later), shown(&s)), (Note::None, Some(2)));

        // 멈춤: 디코딩 스레드에 남아 있던 그림도 나오지 않고, 까닭이 바로 보인다
        s.packet(Codec::H264, false, Some(3), vec![3], 0.0, Instant::now());
        s.stop("잠금 화면\n자세한 까닭".into());
        while s.work.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        s.take(&mut Counters::new());
        s.note = s.note_at(Instant::now());
        assert_eq!((shown(&s), s.undrawn, s.note, s.dec), (None, false, Note::Off, None));
        assert!(s.note_text().unwrap().ends_with("2\n잠금 화면\n자세한 까닭"));
        // start를 다시 보내면 호스트가 까닭을 한 번 더 알려 준다
        s.stop("다른 까닭".into());
        assert!(s.note_text().unwrap().ends_with("다른 까닭"));

        // 다시 나옴: 안내가 사라지고, 기다리기 시작한 때도 새로 잡는다
        s.video((640, 360), later);
        assert_eq!(s.note_at(later), Note::None);
        assert_eq!(s.note_at(later + MISSING_AFTER), Note::Missing);
        feed(&mut s, Codec::H264, true, 9);
        assert_eq!((shown(&s), s.note_at(later + MISSING_AFTER)), (Some(9), Note::None));
    }

    /// 목록의 순서가 바뀐 직후 호스트가 앞 모니터를 그 번호로 다시 열면, 그 영상은 이 칸에 그리지 않는다
    #[test]
    fn video_of_another_monitor_is_not_shown_here() {
        let list = MonitorInfo::list_from_json(&serde_json::json!({"list": [
            {"index": 0, "id": "bb", "name": "D0", "left": 0, "top": 0, "width": 640, "height": 360},
            {"index": 1, "id": "aa", "name": "D1", "left": 640, "top": 0, "width": 640, "height": 360},
        ]}));
        assert_eq!(video_key(Some("aa".into()), &list, 0), "aa");
        // id를 알려 주지 않는 예전 호스트는 예전처럼 지금 목록의 그 번호로 본다
        assert_eq!((video_key(None, &list, 0), video_key(Some(" ".into()), &list, 1), video_key(None, &list, 7)), ("bb".into(), "aa".into(), "".into()));

        let mut s = slot(0, None, true);
        s.other();
        feed(&mut s, Codec::H264, true, 1);
        assert_eq!(shown(&s), None);
        s.video((640, 360), Instant::now());
        feed(&mut s, Codec::H264, true, 2);
        assert_eq!(shown(&s), Some(2));
        // 이미 보던 칸도: 마지막 장면은 그대로 두고 받지 않는다
        s.other();
        feed(&mut s, Codec::H264, true, 3);
        feed(&mut s, Codec::H264, false, 4);
        assert_eq!((shown(&s), s.note_at(Instant::now())), (Some(2), Note::None));
        s.video((640, 360), Instant::now());
        feed(&mut s, Codec::H264, true, 5);
        assert_eq!(shown(&s), Some(5));
    }

    #[test]
    fn packets_wait_until_the_number_is_known_to_be_this_monitor() {
        // 번호의 장치가 바뀜: 앞 모니터의 늦은 패킷은 키 프레임이라도 그리지 않는다
        let mut s = slot(0, None, true);
        feed(&mut s, Codec::H264, true, 1);
        assert_eq!((shown(&s), s.nudge), (None, None));
        s.video((640, 360), Instant::now());
        feed(&mut s, Codec::H264, true, 2);
        assert_eq!(shown(&s), Some(2));

        // 보기를 바꿨다가 바로 되돌림 (호스트는 새로 시작하지 않는다): 키 프레임부터 받고, 안 오면 달라고 한다
        let mut s = slot(0, Some((640, 360)), true);
        assert!(s.nudge.is_some());
        feed(&mut s, Codec::H264, false, 5);
        assert_eq!(shown(&s), None);
        feed(&mut s, Codec::H264, true, 6);
        assert_eq!((shown(&s), s.nudge), (Some(6), None));
    }

    #[test]
    fn codec_changes_only_when_no_monitor_can_decode_it() {
        let late = Instant::now() + ALL_FAILED + Duration::from_secs(1);
        let run = |oks: [bool; 2], codec| {
            let mut v: Vec<MonSlot<u8>> = oks.iter().enumerate().map(|(m, &ok)| slot(m, None, ok)).collect();
            for s in &mut v {
                s.video((640, 360), Instant::now());
                feed(s, codec, true, 1);
            }
            v
        };
        let v = run([true, false], Codec::Hevc);
        assert_eq!((shown(&v[0]), shown(&v[1]), v[1].note_at(late)), (Some(1), None, Note::Fail));
        assert_eq!(dead_codec(&v, late), None);
        let v = run([false, false], Codec::Hevc);
        assert_eq!(dead_codec(&v, Instant::now()), None); // 나머지 모니터의 결과를 잠깐 기다린다
        assert_eq!(dead_codec(&v, late), Some(Codec::Hevc));
        // 바꾼 뒤에는 H.264로 바로 나온다
        let mut v = v;
        for s in &mut v {
            feed(s, Codec::H264, true, 4);
        }
        assert_eq!((shown(&v[0]), shown(&v[1]), dead_codec(&v, late)), (Some(4), Some(4), None));
    }

    #[test]
    fn stop_and_resume_never_mixes_old_fail_or_dec_into_new_video() {
        let mut s = slot(0, None, false);
        s.video((640, 360), Instant::now());
        feed(&mut s, Codec::Hevc, true, 1);
        assert!(s.fail.is_some());
        s.stop("잠금".into());
        assert!(s.fail.is_none() && s.dec.is_none());
        // 멈춤 직후 곧바로 다시 나와도 옛 H.265 실패가 새 스트림에 섞이지 않는다
        s.video((640, 360), Instant::now());
        while s.work.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        s.take(&mut Counters::new());
        let late = Instant::now() + ALL_FAILED + Duration::from_secs(1);
        assert_eq!((s.fail, s.dec, dead_codec(&[s], late)), (None, None, None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_tracker_drop_requests_kf_only_for_missing_monitor() {
        let t0 = Instant::now();
        let mut m0 = SeqTracker::new();
        let mut m1 = SeqTracker::new();

        // 초기 키 프레임
        assert_eq!(m0.on_packet(true, Some(10), t0), PacketDecision::Decode);
        assert_eq!(m1.on_packet(true, Some(254), t0), PacketDecision::Decode);

        // 정상 연속(255 -> 0 감싸기 포함)
        assert_eq!(m0.on_packet(false, Some(11), t0), PacketDecision::Decode);
        assert_eq!(m1.on_packet(false, Some(255), t0), PacketDecision::Decode);
        assert_eq!(m1.on_packet(false, Some(0), t0), PacketDecision::Decode);

        // 모니터 0만 프레임 12 누락 → 13 도착 시 모니터 0만 kf 요청, 모니터 1은 계속 디코딩
        assert_eq!(m0.on_packet(false, Some(13), t0), PacketDecision::DropAndKf);
        assert_eq!(kf_message(Some(0)), serde_json::json!({"t": "kf", "m": 0}));
        assert_eq!(m1.on_packet(false, Some(1), t0), PacketDecision::Decode);

        // 500ms 안쪽 재요청은 묶음(스팸 방지)
        assert_eq!(m0.on_packet(false, Some(14), t0 + Duration::from_millis(100)), PacketDecision::Drop);
        // 500ms 초과 시 다시 요청 가능
        assert_eq!(m0.on_packet(false, Some(15), t0 + Duration::from_millis(600)), PacketDecision::DropAndKf);

        // 키 프레임 도착 시 즉시 복구
        assert_eq!(m0.on_packet(true, Some(16), t0 + Duration::from_millis(650)), PacketDecision::Decode);
        assert_eq!(m0.on_packet(false, Some(17), t0 + Duration::from_millis(660)), PacketDecision::Decode);

        // 디코딩 오류도 해당 모니터만 kf 요청
        let t_err = t0 + Duration::from_secs(2);
        assert!(m1.on_decode_error(t_err));
        assert!(!m1.on_decode_error(t_err + Duration::from_millis(100)));
        assert_eq!(m1.on_packet(false, Some(2), t_err + Duration::from_millis(200)), PacketDecision::Drop);
        assert_eq!(m0.on_packet(false, Some(18), t_err + Duration::from_millis(200)), PacketDecision::Decode);
        assert_eq!(m1.on_packet(true, Some(3), t_err + Duration::from_millis(250)), PacketDecision::Decode);

        // 옛 호스트 14바이트(monitor=None): kf에 "m" 없음
        assert_eq!(kf_message(None), serde_json::json!({"t": "kf"}));
        let mut legacy = SeqTracker::new();
        assert_eq!(legacy.on_packet(false, None, t0), PacketDecision::Drop);
        assert_eq!(legacy.on_packet(true, None, t0), PacketDecision::Decode);
        assert_eq!(legacy.on_packet(false, None, t0), PacketDecision::Decode);
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
        }
        !c
    }

    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &x in data {
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        let mut crc_buf = Vec::with_capacity(4 + data.len());
        crc_buf.extend_from_slice(tag);
        crc_buf.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
    }

    fn write_png(path: &std::path::Path, w: u32, h: u32, bgra: &[u8]) -> std::io::Result<()> {
        let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
        for y in 0..h as usize {
            raw.push(0);
            let row = &bgra[y * w as usize * 4..(y + 1) * w as usize * 4];
            for px in row.chunks_exact(4) {
                raw.push(px[2]);
                raw.push(px[1]);
                raw.push(px[0]);
            }
        }
        let mut z = Vec::with_capacity(raw.len() + 64);
        z.extend_from_slice(&[0x78, 0x01]);
        let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, ch) in chunks.iter().enumerate() {
            let bfinal = if i + 1 == chunks.len() { 1u8 } else { 0u8 };
            z.push(bfinal);
            let len = ch.len() as u16;
            z.extend_from_slice(&len.to_le_bytes());
            z.extend_from_slice(&(!len).to_le_bytes());
            z.extend_from_slice(ch);
        }
        z.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut png = Vec::with_capacity(z.len() + 128);
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        png_chunk(&mut png, b"IHDR", &ihdr);
        png_chunk(&mut png, b"IDAT", &z);
        png_chunk(&mut png, b"IEND", &[]);
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(path, png)
    }

    fn rgb_to_yuv_bt601(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let (r, g, b) = (r as f32, g as f32, b as f32);
        let y = (16.0 + 0.257 * r + 0.504 * g + 0.098 * b).round().clamp(16.0, 235.0) as u8;
        let u = (128.0 - 0.148 * r - 0.291 * g + 0.439 * b).round().clamp(16.0, 240.0) as u8;
        let v = (128.0 + 0.439 * r - 0.368 * g - 0.071 * b).round().clamp(16.0, 240.0) as u8;
        (y, u, v)
    }

    fn digit_glyph(num: u32) -> [&'static str; 7] {
        match num {
            1 => ["..#..", ".##..", "..#..", "..#..", "..#..", "..#..", ".###."],
            2 => [".###.", "#...#", "....#", "..##.", ".#...", "#....", "#####"],
            3 => [".###.", "#...#", "....#", "..##.", "....#", "#...#", ".###."],
            _ => ["#####", "#...#", "#...#", "#...#", "#...#", "#...#", "#####"],
        }
    }

    fn make_synthetic_nv12(w: u32, h: u32, num: u32, bg: [u8; 3], edge: [u8; 3], bar_x: Option<u32>) -> Vec<u8> {
        let (wu, hu) = (w as usize, h as usize);
        let mut rgb = vec![0u8; wu * hu * 3];
        let set_px = |buf: &mut [u8], x: usize, y: usize, c: [u8; 3]| {
            if x < wu && y < hu {
                let i = (y * wu + x) * 3;
                buf[i..i + 3].copy_from_slice(&c);
            }
        };
        let grid_c = [
            bg[0].saturating_add(24),
            bg[1].saturating_add(24),
            bg[2].saturating_add(24),
        ];
        for y in 0..hu {
            for x in 0..wu {
                let is_grid = (x % 80 == 0) || (y % 80 == 0);
                set_px(&mut rgb, x, y, if is_grid { grid_c } else { bg });
            }
        }
        // 선명도 확인용 2px 세로/가로 줄무늬 (4:2:0에서도 번짐 없이 선명하게)
        for y in 24..64.min(hu) {
            for x in 24..184.min(wu) {
                let v = if ((x - 24) / 2) % 2 == 0 { [245, 245, 245] } else { [20, 20, 20] };
                set_px(&mut rgb, x, y, v);
            }
        }
        for y in 72..132.min(hu) {
            for x in 24..104.min(wu) {
                let v = if ((y - 72) / 2) % 2 == 0 { [245, 245, 245] } else { [20, 20, 20] };
                set_px(&mut rgb, x, y, v);
            }
        }
        // 겹침·잘림 확인용 2px 고유 색 바깥 테두리 + 2px 흰색 안쪽 테두리
        for y in 0..hu {
            for x in 0..wu {
                let d = x.min(y).min(wu - 1 - x).min(hu - 1 - y);
                if d < 2 {
                    set_px(&mut rgb, x, y, edge);
                } else if d < 4 {
                    set_px(&mut rgb, x, y, [245, 245, 245]);
                }
            }
        }
        // 큰 모니터 번호
        let glyph = digit_glyph(num);
        let scale = (wu.min(hu) / 14).max(8);
        let gw = 5 * scale;
        let gh = 7 * scale;
        let gx0 = (wu.saturating_sub(gw)) / 2;
        let gy0 = (hu.saturating_sub(gh)) / 2;
        for (ry, row) in glyph.iter().enumerate() {
            for (rx, ch) in row.bytes().enumerate() {
                if ch == b'#' {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            set_px(&mut rgb, gx0 + rx * scale + dx + 4, gy0 + ry * scale + dy + 4, [12, 12, 16]);
                        }
                    }
                    for dy in 0..scale {
                        for dx in 0..scale {
                            set_px(&mut rgb, gx0 + rx * scale + dx, gy0 + ry * scale + dy, [252, 252, 252]);
                        }
                    }
                }
            }
        }
        if let Some(bx) = bar_x {
            let bx = (bx as usize) % wu.max(1);
            for y in 4..hu.saturating_sub(4) {
                for dx in 0..16 {
                    set_px(&mut rgb, (bx + dx).min(wu - 1), y, [250, 250, 250]);
                }
            }
        }

        let mut nv12 = vec![0u8; wu * hu * 3 / 2];
        let uv_off = wu * hu;
        for y in 0..hu {
            for x in 0..wu {
                let i = (y * wu + x) * 3;
                let (yy, _, _) = rgb_to_yuv_bt601(rgb[i], rgb[i + 1], rgb[i + 2]);
                nv12[y * wu + x] = yy;
            }
        }
        for y in (0..hu).step_by(2) {
            for x in (0..wu).step_by(2) {
                let (mut su, mut sv) = (0u32, 0u32);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let i = ((y + dy) * wu + (x + dx)) * 3;
                        let (_, u, v) = rgb_to_yuv_bt601(rgb[i], rgb[i + 1], rgb[i + 2]);
                        su += u as u32;
                        sv += v as u32;
                    }
                }
                let idx = uv_off + (y / 2) * wu + x;
                nv12[idx] = (su / 4) as u8;
                nv12[idx + 1] = (sv / 4) as u8;
            }
        }
        nv12
    }

    struct TestH264Enc {
        mft: IMFTransform,
        ts: i64,
        w: u32,
        h: u32,
    }

    impl TestH264Enc {
        unsafe fn new(w: u32, h: u32, bitrate: u32) -> Result<Self> {
            unsafe {
                let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
                let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut n = 0u32;
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                    None,
                    Some(&out_info),
                    &mut acts,
                    &mut n,
                )?;
                let list: Vec<IMFActivate> = (0..n as usize).filter_map(|i| (*acts.add(i)).take()).collect();
                windows::Win32::System::Com::CoTaskMemFree(Some(acts as *const _));
                let mut last_err = Error::new(E_FAIL, "no H.264 encoder MFT");
                for act in list {
                    let Ok(mft) = act.ActivateObject::<IMFTransform>() else { continue };
                    let setup = (|| -> Result<()> {
                        if let Ok(a) = mft.GetAttributes() {
                            let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
                        }
                        let ot = MFCreateMediaType()?;
                        ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                        ot.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                        ot.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                        ot.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
                        ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                        ot.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                        mft.SetOutputType(0, &ot, 0)?;

                        let it = MFCreateMediaType()?;
                        it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                        it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                        it.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
                        it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                        it.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                        mft.SetInputType(0, &it, 0)?;
                        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                        Ok(())
                    })();
                    match setup {
                        Ok(()) => return Ok(Self { mft, ts: 0, w, h }),
                        Err(e) => last_err = e,
                    }
                }
                Err(last_err)
            }
        }

        unsafe fn encode(&mut self, nv12: &[u8]) -> Result<Vec<Vec<u8>>> {
            unsafe {
                let mut out_pkts = Vec::new();
                let buf = MFCreateMemoryBuffer(nv12.len() as u32)?;
                let mut p: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), p, nv12.len());
                buf.Unlock()?;
                buf.SetCurrentLength(nv12.len() as u32)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                s.SetSampleTime(self.ts)?;
                s.SetSampleDuration(166_667)?;
                self.ts += 166_667;
                self.mft.ProcessInput(0, &s, 0)?;
                self.drain(&mut out_pkts)?;
                Ok(out_pkts)
            }
        }

        unsafe fn flush(&mut self) -> Result<Vec<Vec<u8>>> {
            unsafe {
                let mut out_pkts = Vec::new();
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                self.drain(&mut out_pkts)?;
                Ok(out_pkts)
            }
        }

        unsafe fn drain(&mut self, out_pkts: &mut Vec<Vec<u8>>) -> Result<()> {
            unsafe {
                let info = self.mft.GetOutputStreamInfo(0)?;
                let provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                loop {
                    let own_sample = if provides {
                        None
                    } else {
                        let b = MFCreateMemoryBuffer(info.cbSize.max(self.w * self.h))?;
                        let sm = MFCreateSample()?;
                        sm.AddBuffer(&b)?;
                        Some(sm)
                    };
                    let mut db = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: std::mem::ManuallyDrop::new(own_sample),
                        dwStatus: 0,
                        pEvents: std::mem::ManuallyDrop::new(None),
                    }];
                    let mut status = 0u32;
                    let r = self.mft.ProcessOutput(0, &mut db, &mut status);
                    let sample = std::mem::ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pSample, std::mem::ManuallyDrop::new(None)));
                    drop(std::mem::ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pEvents, std::mem::ManuallyDrop::new(None))));
                    match r {
                        Ok(()) => {
                            if let Some(sm) = sample {
                                let buf = sm.ConvertToContiguousBuffer()?;
                                let mut ptr: *mut u8 = std::ptr::null_mut();
                                let mut len = 0u32;
                                buf.Lock(&mut ptr, None, Some(&mut len))?;
                                let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                                buf.Unlock()?;
                                if !bytes.is_empty() {
                                    out_pkts.push(bytes);
                                }
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    unsafe fn encode_still_idr(w: u32, h: u32, num: u32, bg: [u8; 3], edge: [u8; 3]) -> Vec<u8> {
        unsafe {
            let mut enc = TestH264Enc::new(w, h, 40_000_000).expect("H.264 encoder MFT");
            let nv12 = make_synthetic_nv12(w, h, num, bg, edge, None);
            let mut pkts = enc.encode(&nv12).expect("encode frame");
            if pkts.is_empty() {
                pkts.extend(enc.flush().expect("flush encoder"));
            }
            pkts.into_iter().next().expect("encoded IDR packet")
        }
    }

    unsafe fn hidden_window() -> HWND {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe extern "system" fn wp(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        unsafe {
            let inst = GetModuleHandleW(None).unwrap();
            let class = w!("DeullakMultiTestHidden");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wp),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("hidden-test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                640,
                360,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .expect("hidden test window")
        }
    }

    fn avg_ms(v: &[f64]) -> f64 {
        if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
    }

    fn pct_ms(v: &mut [f64], p: f64) -> f64 {
        if v.is_empty() { return 0.0; }
        v.sort_by(f64::total_cmp);
        let idx = ((v.len() - 1) as f64 * p).round() as usize;
        v[idx]
    }

    fn mk_mon(index: usize, left: i32, top: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            index,
            id: format!("id-{index}"),
            name: format!(r"\\.\DISPLAY{}", index + 1),
            left,
            top,
            width,
            height,
            primary,
            scale: 1.0,
        }
    }

    fn render_scenario(
        g: &mut Gfx,
        out_dir: &std::path::Path,
        file_name: &str,
        mons: &[MonitorInfo],
        selected: &[usize],
        win_w: u32,
        win_h: u32,
        drop_mon: Option<usize>,
    ) -> layout::Layout {
        let palette: [([u8; 3], [u8; 3]); 3] = [
            ([28, 86, 196], [255, 32, 32]),
            ([26, 140, 68], [255, 220, 0]),
            ([210, 114, 24], [0, 235, 255]),
        ];
        g.resize(win_w, win_h);
        g.clear_multi_slots();
        let fits = layout::fit_sizes(mons, selected, win_w, win_h);
        let mut vids = Vec::new();
        let mut decoded: Vec<(usize, u32, u32, Decoder, Frame)> = Vec::new();
        for &(m, fw, fh) in &fits {
            let ew = (fw.max(16) & !1).max(16);
            let eh = (fh.max(16) & !1).max(16);
            vids.push((m, ew, eh));
            if drop_mon == Some(m) {
                continue;
            }
            let (bg, edge) = palette[m % palette.len()];
            let idr = unsafe { encode_still_idr(ew, eh, (m + 1) as u32, bg, edge) };
            let mut dec = Decoder::new(Some(&g.manager), Codec::H264, (ew, eh)).expect("MF H.264 decoder");
            let frames = dec.decode(&idr).expect("decode IDR");
            let frame = frames.into_iter().last().expect("decoded frame");
            decoded.push((m, ew, eh, dec, frame));
        }
        let lay = compute_view_layout(mons, selected, &vids, win_w, win_h);
        let bar_lay = Mutex::new(BarLayout::default());
        let tiles: Vec<TileDraw<'_>> = lay
            .tiles
            .iter()
            .map(|t| {
                let found = decoded.iter().find(|d| d.0 == t.monitor);
                TileDraw {
                    monitor: t.monitor,
                    rect: t.rect,
                    frame: found.map(|d| &d.4),
                    vw: found.map(|d| d.1).unwrap_or(0),
                    vh: found.map(|d| d.2).unwrap_or(0),
                    bt709: found.map(|d| d.3.bt709).unwrap_or(false),
                    note: (drop_mon == Some(t.monitor)).then(|| format!("모니터 {}\n이 모니터의 화면을 받지 못하고 있습니다", t.monitor + 1)),
                }
            })
            .collect();
        g.capture_next = true;
        g.captured = None;
        g.draw_multi(&tiles, &[], None, &bar_lay, false);
        let (rw, rh, bgra) = g.captured.take().expect("readback BGRA");
        assert_eq!((rw, rh), (win_w, win_h));
        let path = out_dir.join(file_name);
        write_png(&path, rw, rh, &bgra).expect("write PNG");
        eprintln!("saved {path:?} ({rw}x{rh}, {} tiles)", lay.tiles.len());
        for t in &lay.tiles {
            eprintln!("  tile m={} rect=({:.0},{:.0})-({:.0},{:.0}) size={:.0}x{:.0}", t.monitor, t.rect.left, t.rect.top, t.rect.right, t.rect.bottom, t.rect.width(), t.rect.height());
        }

        // 타일 사이 겹침 없음 + 각 타일 바깥 1px 테두리 색상 확인 + 바깥 여백 순검정 확인
        for (i, a) in lay.tiles.iter().enumerate() {
            assert!(!a.rect.is_empty() && a.rect.within(win_w, win_h));
            for b in lay.tiles.iter().skip(i + 1) {
                assert!(!a.rect.overlaps(&b.rect));
            }
            if drop_mon != Some(a.monitor) {
                let (_, edge) = palette[a.monitor % palette.len()];
                let sx = (a.rect.left + 0.0) as usize;
                let sy = ((a.rect.top + a.rect.bottom) * 0.5) as usize;
                let idx = (sy * rw as usize + sx) * 4;
                let (b, gr, r) = (bgra[idx], bgra[idx + 1], bgra[idx + 2]);
                let dist = (r as i32 - edge[0] as i32).abs()
                    + (gr as i32 - edge[1] as i32).abs()
                    + (b as i32 - edge[2] as i32).abs();
                assert!(dist < 140, "{file_name} tile {} left edge rgb=({r},{gr},{b}) want={edge:?}", a.monitor);
            }
        }
        // 첫 번째 타일 위쪽 여백이 있으면 순검정인지 확인
        if let Some(min_top) = lay.tiles.iter().map(|t| t.rect.top as usize).min() {
            if min_top > 2 {
                let idx = ((min_top / 2) * rw as usize + (rw as usize / 2)) * 4;
                assert!(bgra[idx] <= 2 && bgra[idx + 1] <= 2 && bgra[idx + 2] <= 2, "{file_name} top letterbox not black");
            }
        }
        lay
    }

    /// ‘PC 깨우기’가 나올 수 있는 모양마다 진짜로 그려 본다: 잘리지 않고, 누르는 자리와 그린 자리가 같다.
    /// 그림은 RD_TEST_OUT 폴더를 정했을 때만 남긴다 (언어는 DEULLAK_LANG)
    #[test]
    fn the_wake_button_fits_and_is_clicked_where_it_is_drawn() {
        let hwnd = unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
            hidden_window()
        };
        // (창 크기, 배율): 보통, 작은 창, 배율이 큰 화면
        for ((w, h), dpi) in [((1280u32, 720u32), 1.0f32), ((640, 400), 1.0), ((1280, 800), 1.5), ((2560, 1440), 2.0)] {
            let Ok(mut g) = Gfx::new(hwnd, dpi) else { return eprintln!("건너뜀: 이 PC에서는 Direct3D 11을 쓸 수 없음") };
            g.resize(w, h);
            let lay = Mutex::new(BarLayout::default());
            let bar = Bar::default();
            let mut draw = |wake: Option<WakeView>| {
                g.wake = wake;
                let text = g.center_text(&format!("{}\n{}", tr("호스트에 연결할 수 없습니다 — 다시 시도 중", "Can't reach the host — retrying"), tr("시간 초과", "timed out")));
                g.capture_next = true;
                g.draw_multi(&[], &[(TextKind::Center, &text)], Some(&bar), &lay, false);
                (g.captured.take().expect("그린 그림").2, lay.lock().unwrap().clone())
            };
            assert_eq!(draw(None).1.wake, [0.0; 4]);
            for (name, view) in crate::wakeui::samples() {
                let what = format!("{name} {w}x{h}@{dpi}");
                let (pic, lay) = draw(Some(view.clone()));
                if let Some(dir) = std::env::var_os("RD_TEST_OUT") {
                    let file = format!("wake-{name}-{}-{w}x{h}.png", crate::lang::current().code());
                    write_png(&std::path::Path::new(&dir).join(file), w, h, &pic).unwrap();
                }
                let at = |x: f32, y: f32| {
                    let i = (y as usize * w as usize + x as usize) * 4;
                    (pic[i + 2], pic[i + 1], pic[i])
                };
                // 가장자리에 닿은 글이 없다 (위쪽 가운데의 설정 단추는 빼고)
                let edge = 4.0 * dpi;
                let (fw, fh) = (w as f32, h as f32);
                for x in 0..w {
                    assert_eq!(at(x as f32, fh - edge), (0, 0, 0), "{what}: 아래가 잘림");
                }
                for y in 0..h {
                    assert_eq!((at(edge, y as f32), at(fw - edge, y as f32)), ((0, 0, 0), (0, 0, 0)), "{what}: 옆이 잘림");
                }
                let r = lay.wake;
                assert_eq!(r[3] > 0.0, view.button.is_some(), "{what}");
                if view.button.is_none() {
                    continue;
                }
                assert!(r[0] >= edge && r[2] <= fw - edge && r[3] <= fh - edge && r[1] > lay.handle[3], "{what}: {r:?} {:?}", lay.handle);
                // 단추 안쪽 왼쪽 끝은 단추 색, 바로 바깥은 바탕 (글은 그 사이에 있다)
                let mid = (r[1] + r[3]) / 2.0;
                let (inner, outer) = (at(r[0] + 6.0, mid), at(r[0] - 3.0, mid));
                assert!(inner.2 > 30 && (inner.2 > inner.0 + 50) == view.main, "{what}: {inner:?}");
                assert_eq!(outer, (0, 0, 0), "{what}");
                assert_eq!(at(r[2] - 6.0, mid), inner, "{what}: 단추 글이 넘침");
            }
        }
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
    }

    /// 안내가 나올 수 있는 모양마다 진짜로 그려 본다: 글이 단추에 겹치거나 잘리지 않고, 누르는 자리와 그린 자리가 같다
    #[test]
    fn notices_fit_and_are_clicked_where_they_are_drawn() {
        let hwnd = unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
            hidden_window()
        };
        for ((w, h), dpi) in [((1280u32, 720u32), 1.0f32), ((640, 400), 1.0), ((1280, 800), 1.5), ((2560, 1440), 2.0)] {
            let Ok(mut g) = Gfx::new(hwnd, dpi) else { return eprintln!("건너뜀: 이 PC에서는 Direct3D 11을 쓸 수 없음") };
            g.resize(w, h);
            let lay = Mutex::new(BarLayout::default());
            let item = |id| BarItem { id, label: format!("항목 {id}"), ..Default::default() };
            let bar = Bar { open: true, items: [3, 11, 12].map(item).into(), ..Default::default() };
            let mut draw = |notice: Option<NoticeView>| {
                g.notice = notice;
                g.capture_next = true;
                g.draw_multi(&[], &[(TextKind::Toast, "알림 toast")], Some(&bar), &lay, false);
                (g.captured.take().expect("그린 그림").2, lay.lock().unwrap().clone())
            };
            let none = draw(None).1;
            assert!(none.notice == [0.0; 4] && none.notice_buttons.is_empty());
            let ids: Vec<usize> = none.items.iter().map(|i| i.0).collect();
            assert!(ids == [3, 11, 12] && none.items.iter().all(|(_, r)| r[3] > r[1]), "막대의 항목은 그린 자리와 함께 무엇인지도 알려 준다");
            for (name, view) in crate::noticeui::samples() {
                let what = format!("{name} {w}x{h}@{dpi}");
                let (pic, lay) = draw(Some(view.clone()));
                if let Some(dir) = std::env::var_os("RD_TEST_OUT") {
                    let file = format!("notice-{name}-{}-{w}x{h}.png", crate::lang::current().code());
                    write_png(&std::path::Path::new(&dir).join(file), w, h, &pic).unwrap();
                }
                let at = |x: f32, y: f32| {
                    let i = (y as usize * w as usize + x as usize) * 4;
                    (pic[i + 2], pic[i + 1], pic[i])
                };
                let (fw, fh) = (w as f32, h as f32);
                let c = lay.notice;
                assert!(c[0] >= 4.0 && c[2] <= fw - 4.0 && c[1] > lay.handle[3] && c[3] <= fh - 4.0, "{what}: {c:?}");
                assert_eq!((lay.notice_buttons.len(), lay.notice_serial), (view.buttons.len(), view.serial), "{what}");
                // 글과 단추 사이의 줄, 바닥 줄은 비어 있다 (글이 넘치면 여기에 걸린다)
                let foot = lay.notice_buttons.first().map_or(c[3], |r| r[1]);
                let ground = at(c[0] + 12.0 * dpi, c[1] + 4.0 * dpi);
                for y in [foot - 3.0 * dpi, c[3] - 4.0 * dpi] {
                    for x in (c[0] + 12.0 * dpi) as u32..(c[2] - 12.0 * dpi) as u32 {
                        assert_eq!(at(x as f32, y), ground, "{what}: ({x}, {y}) 글이 넘침");
                    }
                }
                for (r, (_, main)) in lay.notice_buttons.iter().zip(&view.buttons) {
                    assert!(r[0] >= c[0] + 8.0 * dpi && r[2] <= c[2] - 8.0 * dpi && r[3] < c[3], "{what}: {r:?} {c:?}");
                    let mid = (r[1] + r[3]) / 2.0;
                    let inner = at(r[0] + 6.0 * dpi, mid);
                    assert_eq!(inner.2 > inner.0 + 50, *main, "{what}: {inner:?}");
                    assert_eq!((at(r[0] - 3.0, mid), at(r[2] - 6.0 * dpi, mid)), (ground, inner), "{what}: 단추 글이 넘침");
                }
            }
        }
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
    }

    #[test]
    #[ignore] // 수동 실행 (그림은 RD_TEST_OUT 폴더, 없으면 임시 폴더): cargo test --locked --manifest-path rust\Cargo.toml -p viewer render::tests::fake_host_multi_visual_and_bench -- --ignored --nocapture
    fn fake_host_multi_visual_and_bench() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        }
        let out_dir = std::env::var_os("RD_TEST_OUT").map_or_else(|| std::env::temp_dir().join("deullak-multi-view"), Into::into);
        let _ = std::fs::create_dir_all(&out_dir);

        // 1. 숨긴 창 + 실제 D3D11 + 실제 MF H.264 디코더로 4가지 배치 PNG 저장 및 픽셀 검증
        let hwnd = unsafe { hidden_window() };
        let mut g = Gfx::new(hwnd, 1.0).expect("Gfx::new");

        let m_2x2560 = vec![
            mk_mon(0, 0, 0, 2560, 1440, true),
            mk_mon(1, 2560, 0, 2560, 1440, false),
        ];
        render_scenario(&mut g, &out_dir, "layout_2x2560_horiz.png", &m_2x2560, &[0, 1], 1920, 1080, None);

        let m_land_port = vec![
            mk_mon(0, 0, 0, 2560, 1440, true),
            mk_mon(1, 2560, -240, 1080, 1920, false),
        ];
        render_scenario(&mut g, &out_dir, "layout_land_port.png", &m_land_port, &[0, 1], 1920, 1080, None);

        let m_3mon = vec![
            mk_mon(0, 0, 0, 1920, 1080, true),
            mk_mon(1, 1920, 0, 2560, 1440, false),
            mk_mon(2, 4480, -240, 1080, 1920, false),
        ];
        render_scenario(&mut g, &out_dir, "layout_3mon.png", &m_3mon, &[0, 1, 2], 1920, 1080, None);

        render_scenario(&mut g, &out_dir, "layout_missing_mon.png", &m_2x2560, &[0, 1], 1920, 1080, Some(1));

        // 2. 단일 모니터 디코딩·그리기 시간 측정 (1920x1080 120프레임) vs 2모니터 그리기 비교
        let (bw, bh) = (1920u32, 1080u32);
        let mut enc = unsafe { TestH264Enc::new(bw, bh, 20_000_000).expect("bench encoder") };
        let mut packets = Vec::with_capacity(120);
        for i in 0..120u32 {
            let nv12 = make_synthetic_nv12(bw, bh, 1, [30, 80, 160], [255, 32, 32], Some(i * 15));
            let pkts = unsafe { enc.encode(&nv12).expect("bench encode") };
            packets.extend(pkts);
        }
        packets.extend(unsafe { enc.flush().unwrap_or_default() });
        packets.truncate(120);
        assert!(packets.len() >= 100, "too few encoded bench packets: {}", packets.len());

        g.resize(1920, 1080);
        g.clear_single_slot();
        let bar_lay = Mutex::new(BarLayout::default());
        let mut dec = Decoder::new(Some(&g.manager), Codec::H264, (bw, bh)).expect("bench decoder");
        let mut dec_ms = Vec::with_capacity(packets.len());
        let mut draw_ms = Vec::with_capacity(packets.len());
        for (i, pkt) in packets.iter().enumerate() {
            let t0 = Instant::now();
            let frames = dec.decode(pkt).expect("bench decode");
            let dt_dec = t0.elapsed().as_secs_f64() * 1000.0;
            if let Some(f) = frames.into_iter().last() {
                let t1 = Instant::now();
                g.draw(Some(&f), bw, bh, dec.bt709, &[], None, &bar_lay, false);
                let dt_draw = t1.elapsed().as_secs_f64() * 1000.0;
                if i >= 10 {
                    dec_ms.push(dt_dec);
                    draw_ms.push(dt_draw);
                }
            }
        }
        eprintln!(
            "BENCH single 1920x1080 (n={}, gpu={}): decode avg={:.3}ms p50={:.3}ms p95={:.3}ms | draw avg={:.3}ms p50={:.3}ms p95={:.3}ms",
            dec_ms.len(),
            dec.gpu,
            avg_ms(&dec_ms),
            pct_ms(&mut dec_ms.clone(), 0.5),
            pct_ms(&mut dec_ms.clone(), 0.95),
            avg_ms(&draw_ms),
            pct_ms(&mut draw_ms.clone(), 0.5),
            pct_ms(&mut draw_ms.clone(), 0.95),
        );
        // 같은 GPU·창에서 1920x1080 단일 1타일을 draw_multi로 그린 경우와 비교
        let lay_single = compute_view_layout(&[mk_mon(0, 0, 0, 1920, 1080, true)], &[0], &[(0, bw, bh)], 1920, 1080);
        let mut draw_multi_1_ms = Vec::with_capacity(packets.len());
        g.clear_multi_slots();
        for (i, pkt) in packets.iter().enumerate() {
            let frames = dec.decode(pkt).expect("bench decode 2");
            if let Some(f) = frames.into_iter().last() {
                let t = lay_single.tiles[0];
                let td = [TileDraw { monitor: 0, rect: t.rect, frame: Some(&f), vw: bw, vh: bh, bt709: dec.bt709, note: None }];
                let t1 = Instant::now();
                g.draw_multi(&td, &[], None, &bar_lay, false);
                let dt = t1.elapsed().as_secs_f64() * 1000.0;
                if i >= 10 {
                    draw_multi_1_ms.push(dt);
                }
            }
        }
        eprintln!(
            "BENCH draw_multi 1-tile 1920x1080 (n={}): draw avg={:.3}ms p50={:.3}ms p95={:.3}ms",
            draw_multi_1_ms.len(),
            avg_ms(&draw_multi_1_ms),
            pct_ms(&mut draw_multi_1_ms.clone(), 0.5),
            pct_ms(&mut draw_multi_1_ms.clone(), 0.95),
        );
        drop(dec);
        drop(g);

        // 3. 실제 로컬 가짜 호스트(ws://127.0.0.1:0) → Net::start → render::spawn 끝단 검증 (16B 머리, ack, 모니터 1만 kf 요청)
        let idr0 = unsafe { encode_still_idr(960, 540, 1, [28, 86, 196], [255, 32, 32]) };
        let idr1 = unsafe { encode_still_idr(960, 540, 2, [26, 140, 68], [255, 220, 0]) };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (acks, kfs) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let ack_list = Arc::new(Mutex::new(Vec::<u32>::new()));
            let kf_list = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let (ack_s, kf_s) = (ack_list.clone(), kf_list.clone());
            let srv = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let _ = ws.next().await; // auth
                ws.send(Message::text(serde_json::json!({"t": "auth_ok", "multi": true, "host": "FAKE"}).to_string())).await.unwrap();
                let mons = serde_json::json!({"t": "monitors", "list": [
                    {"index": 0, "id": "id-0", "name": r"\\.\DISPLAY1", "left": 0, "top": 0, "width": 2560, "height": 1440, "primary": true, "scale": 1.0},
                    {"index": 1, "id": "id-1", "name": r"\\.\DISPLAY2", "left": 2560, "top": 0, "width": 2560, "height": 1440, "primary": false, "scale": 1.0}
                ]});
                ws.send(Message::text(mons.to_string())).await.unwrap();
                ws.send(Message::text(serde_json::json!({"t": "video", "m": 0, "w": 960, "h": 540, "codec": "h264", "encoder": "fake"}).to_string())).await.unwrap();
                ws.send(Message::text(serde_json::json!({"t": "video", "m": 1, "w": 960, "h": 540, "codec": "h264", "encoder": "fake"}).to_string())).await.unwrap();
                let mk16 = |flags: u8, seq: u32, mon: u8, lo: u8, payload: &[u8]| {
                    let mut b = Vec::with_capacity(16 + payload.len());
                    b.push(1);
                    b.push(flags);
                    b.extend_from_slice(&seq.to_le_bytes());
                    b.extend_from_slice(&100.0f64.to_le_bytes());
                    b.push(mon);
                    b.push(lo);
                    b.extend_from_slice(payload);
                    b
                };
                // 키 프레임(mon0 seq=0, mon1 seq=0), 정상 프레임(mon0 seq=1), 누락 프레임(mon1 seq=2 -> 1 빠짐!)
                ws.send(Message::binary(mk16(0x81, 10, 0, 0, &idr0))).await.unwrap();
                ws.send(Message::binary(mk16(0x81, 11, 1, 0, &idr1))).await.unwrap();
                ws.send(Message::binary(mk16(0x80, 12, 0, 1, &idr0))).await.unwrap();
                ws.send(Message::binary(mk16(0x80, 13, 1, 2, &idr1))).await.unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                while tokio::time::Instant::now() < deadline {
                    match tokio::time::timeout(Duration::from_millis(100), ws.next()).await {
                        Ok(Some(Ok(Message::Text(t)))) => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(t.as_str()) {
                                match v["t"].as_str() {
                                    Some("ack") => {
                                        if let Some(s) = v["s"].as_u64() {
                                            ack_s.lock().unwrap().push(s as u32);
                                        }
                                    }
                                    Some("kf") => kf_s.lock().unwrap().push(v),
                                    _ => {}
                                }
                            }
                        }
                        Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break,
                        _ => {}
                    }
                    if ack_s.lock().unwrap().len() >= 4 && !kf_s.lock().unwrap().is_empty() {
                        break;
                    }
                }
            });

            let (rtx, rrx) = std::sync::mpsc::channel::<Msg>();
            let rtx_ev = rtx.clone();
            let rtx_quit = rtx.clone();
            let cb = crate::net::Callbacks {
                on_event: Box::new(move |e| {
                    if let crate::net::Event::Json(m) = e {
                        if m["t"] == "monitors" {
                            let ms = MonitorInfo::list_from_json(&m);
                            let _ = rtx_ev.send(Msg::LayoutSpec { monitors: ms, selected: vec![0, 1] });
                            let _ = rtx_ev.send(Msg::Streaming(true));
                        } else if m["t"] == "video" {
                            let _ = rtx_ev.send(Msg::VideoSize {
                                monitor: m["m"].as_u64().map(|v| v as usize),
                                w: m["w"].as_u64().unwrap_or(0) as u32,
                                h: m["h"].as_u64().unwrap_or(0) as u32,
                                id: m["id"].as_str().map(String::from),
                            });
                        }
                    }
                }),
                on_video: Box::new(move |hdr, data| {
                    let _ = rtx.send(Msg::Packet {
                        kind: hdr.kind,
                        key: hdr.keyframe(),
                        monitor: hdr.monitor,
                        mon_seq_lo: hdr.mon_seq_lo,
                        data,
                        cap: hdr.cap,
                    });
                }),
                on_audio: Box::new(|_, _, _, _| {}),
            };
            let net = Net::start(&format!("http://{addr}"), crate::net::Tls::Plain, serde_json::json!({"pw": "x"}), cb);
            let status = Arc::new(Mutex::new(Status::default()));
            let bar_lay = Arc::new(Mutex::new(BarLayout::default()));
            let rthread = spawn(hwnd.0 as isize, 1.0, rtx_quit.clone(), rrx, net.clone(), status, false, false, bar_lay);
            srv.await.unwrap();
            net.stop();
            let _ = rtx_quit.send(Msg::Quit);
            let _ = rthread.join();
            (ack_list.lock().unwrap().clone(), kf_list.lock().unwrap().clone())
        });
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            let _ = MFShutdown();
        }
        eprintln!("FAKE HOST acks={acks:?} kfs={kfs:?}");
        assert_eq!(acks, vec![10, 11, 12, 13]);
        assert_eq!(kfs, vec![serde_json::json!({"t": "kf", "m": 1})]);
    }
}
