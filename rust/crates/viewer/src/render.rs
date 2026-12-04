//! 그리기 스레드: Direct3D 11 스왑체인 + Media Foundation 디코더 + Direct2D 글자(통계·알림).
//!
//! 디코더가 GPU 텍스처(NV12)로 내놓은 프레임을 CPU로 꺼내지 않고 셰이더로 RGB로 바꿔 바로 그린다.
//! 받은 패킷을 모두 디코딩한 뒤 가장 새 프레임만 그려서, 밀렸을 때도 지연이 쌓이지 않게 한다.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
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
use crate::lang::{ko, t as tr};
use crate::log;
use crate::net::Net;

/// 디코더를 만들지 못했을 때 그리기 스레드가 창에 보내는 메시지 (wparam = 패킷 종류)
pub const WM_APP_DECFAIL: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;

pub enum Msg {
    Packet { kind: u8, key: bool, data: Vec<u8>, cap: f64 },
    /// 호스트가 알려 준 화면 크기 (패킷보다 먼저 온다)
    VideoSize(u32, u32),
    Resize(u32, u32),
    VSync(bool),
    Stats(bool),
    Toast(String),
    /// 오래 보여야 하는 알림 (ms)
    ToastFor(String, u64),
    Center(String),
    Streaming(bool),
    /// 위쪽 설정 막대 (None이면 숨김)
    Toolbar(Option<Bar>),
    Quit,
}

#[derive(Clone, Default)]
pub struct BarItem {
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
    pub items: Vec<[f32; 4]>,
    pub handle: [f32; 4],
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

pub fn help() -> &'static str {
    tr(
        "창 위쪽 가운데의 '▾ 설정' 단추를 누르면 설정 막대가 열리고 닫힙니다.\nCtrl+Alt+Shift +  K 시스템 키 · S 통계 · F 전체화면 · M 게임 마우스 · V 수직동기 · C 코덱 · ↑↓ 화질 · 1~9 모니터 · L 화면 잠금 · Q 종료",
        "The '▾ Settings' button at the top center of the window opens and closes the settings bar.\nCtrl+Alt+Shift +  K system keys · S stats · F full screen · M game mouse · V vsync · C codec · ↑↓ quality · 1~9 monitor · L lock · Q quit",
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

struct Gfx {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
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
    /// 셰이더에서 바로 못 읽는 디코더 표면이면 여기에 GPU 안에서 복사해서 그린다
    copy: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView, u32, u32)>,
    srv_cache: Option<(usize, u32, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    dpi: f32,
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
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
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
                copy: None,
                srv_cache: None,
                dpi,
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

    fn srvs(&mut self, f: &Frame, vw: u32, vh: u32) -> Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView, [f32; 2])> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            f.tex.GetDesc(&mut d);
            let vw = if vw == 0 { d.Width } else { vw.min(d.Width) };
            let vh = if vh == 0 { d.Height } else { vh.min(d.Height) };
            let key = f.tex.as_raw() as usize;
            if d.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
                // 디코더 표면을 그대로 읽는다 (복사 없음)
                if let Some((k, i, y, uv)) = &self.srv_cache {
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
                    self.device.CreateShaderResourceView(&f.tex, Some(&sd), Some(&mut v)).ok()?;
                    v
                };
                if let (Some(y), Some(uv)) = (mk(DXGI_FORMAT_R8_UNORM), mk(DXGI_FORMAT_R8G8_UNORM)) {
                    self.srv_cache = Some((key, f.index, y.clone(), uv.clone()));
                    return Some((y, uv, [vw as f32 / d.Width as f32, vh as f32 / d.Height as f32]));
                }
            }
            // 셰이더에서 못 읽는 표면 → 같은 크기의 내 텍스처로 GPU 안에서 복사
            let cw = vw & !1;
            let ch = vh & !1;
            if self.copy.as_ref().map(|c| (c.3, c.4)) != Some((cw, ch)) {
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
                self.device.CreateTexture2D(&td, None, Some(&mut t)).ok()?;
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
                    self.device.CreateShaderResourceView(&t, Some(&sd), Some(&mut v)).ok()?;
                    v
                };
                let (y, uv) = (mk(DXGI_FORMAT_R8_UNORM)?, mk(DXGI_FORMAT_R8G8_UNORM)?);
                log!("디코더 표면을 셰이더에서 못 읽어서 GPU 복사로 그림 ({cw}x{ch})");
                self.copy = Some((t, y, uv, cw, ch));
            }
            let c = self.copy.as_ref()?;
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: cw, bottom: ch, back: 1 };
            self.ctx.CopySubresourceRegion(&c.0, 0, 0, 0, 0, &f.tex, f.index, Some(&bx));
            Some((c.1.clone(), c.2.clone(), [1.0, 1.0]))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, frame: Option<&Frame>, vw: u32, vh: u32, bt709: bool, texts: &[(TextKind, &str)],
            bar: Option<&Bar>, layout: &Mutex<BarLayout>, vsync: bool) {
        unsafe {
            let Some(rtv) = self.rtv.clone() else { return };
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            if let Some(f) = frame {
                if let Some((y, uv, scale)) = self.srvs(f, vw, vh) {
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
                self.draw_overlays(texts, bar, layout);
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

    /// 시험용 (RD_TEST_DUMP=파일): 그린 화면을 한 번 파일로 저장 (가로·세로 u32 + BGRA)
    fn dump_if_asked(&self) {
        static DONE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let Some(path) = std::env::var_os("RD_TEST_DUMP") else { return };
        // 처음 몇 프레임은 건너뛴다 (화질이 자리 잡은 뒤)
        let at: u32 = std::env::var("RD_TEST_DUMP_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
        if DONE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != at {
            return;
        }
        unsafe {
            let Ok(bb) = self.swap.GetBuffer::<ID3D11Texture2D>(0) else { return };
            let mut d = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut d);
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            d.MiscFlags = 0;
            let mut st = None;
            if self.device.CreateTexture2D(&d, None, Some(&mut st)).is_err() {
                return;
            }
            let st: ID3D11Texture2D = st.unwrap();
            self.ctx.CopyResource(&st, &bb);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_ok() {
                let mut out = Vec::with_capacity(8 + (d.Width * d.Height * 4) as usize);
                out.extend_from_slice(&d.Width.to_le_bytes());
                out.extend_from_slice(&d.Height.to_le_bytes());
                for y in 0..d.Height as usize {
                    let row = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), d.Width as usize * 4);
                    out.extend_from_slice(row);
                }
                self.ctx.Unmap(&st, 0);
                let _ = std::fs::write(path, out);
                log!("시험: 화면 저장 {}x{}", d.Width, d.Height);
            }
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
            out.items = vec![[0.0; 4]; bar.items.len()];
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
                        out.items[i - 1] = rect;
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

    fn draw_overlays(&self, texts: &[(TextKind, &str)], bar: Option<&Bar>, layout: &Mutex<BarLayout>) {
        let Some(rt) = &self.rt else { return };
        unsafe {
            rt.BeginDraw();
            let mut lay = BarLayout::default();
            let bar_bottom = match bar {
                Some(b) => {
                    let bottom = if b.open { self.draw_bar(rt, b, &mut lay) } else { 0.0 };
                    self.draw_handle(rt, b, bottom, &mut lay)
                }
                None => 0.0,
            };
            *layout.lock().unwrap() = lay;
            let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
            let white = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.93, g: 0.93, b: 0.93, a: 1.0 }, None);
            let dark = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.7 }, None);
            if let (Ok(white), Ok(dark)) = (white, dark) {
                let pad = 10.0 * self.dpi;
                for (kind, text) in texts {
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

/// 그리기 스레드를 시작한다. hwnd는 isize로 넘긴다 (스레드 사이로 HWND를 보내기 위해).
#[allow(clippy::too_many_arguments)]
pub fn spawn(hwnd: isize, dpi: f32, rx: Receiver<Msg>, net: Net, status: Arc<Mutex<Status>>, mut vsync: bool,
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
            let mut dec: Option<Decoder> = None;
            let mut dec_failed: Option<Codec> = None;
            let mut stream_size = (0u32, 0u32);
            let mut wait_key = true;
            let mut last: Option<Frame> = None;
            // last에 들어 있는 프레임이 아직 화면에 그려지지 않았는지 (다음 프레임이 덮어쓰면 계수)
            let mut undrawn = false;
            let mut vsize = (0u32, 0u32);
            let mut streaming = false;
            let mut center = String::from(tr("호스트에 연결 중…", "Connecting to the host…"));
            let mut toast: Option<(String, Instant)> = None;
            let mut stats_text = String::new();
            let mut bar: Option<Bar> = None;
            let mut stats_log_n = 0u32;
            let mut c = Counters::new();
            let mut last_stats = Instant::now();
            let mut last_tick = Instant::now();
            let mut vblank = VBlankMonitor::start(hwnd, &g.swap);
            let mut last_vblank = vblank.count();
            let mut last_kf = Instant::now() - Duration::from_secs(5);
            let mut request_key = |net: &Net| {
                if last_kf.elapsed() > Duration::from_millis(500) {
                    last_kf = Instant::now();
                    net.send(serde_json::json!({"t": "kf"}));
                }
            };
            loop {
                let tick_now = Instant::now();
                c.max_gap = c.max_gap.max(tick_now.duration_since(last_tick).as_secs_f64() * 1000.0);
                last_tick = tick_now;
                let mut msgs = Vec::new();
                match rx.recv_timeout(Duration::from_millis(50)) {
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
                        Msg::Packet { kind, key, data, cap } => {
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
                                            // 창(UI 스레드)이 H.264로 바꿔서 다시 시작한다
                                            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                                                Some(hwnd), WM_APP_DECFAIL, WPARAM(kind as usize), LPARAM(0));
                                        }
                                    }
                                }
                                wait_key = true;
                                last = None;
                                undrawn = false;
                            }
                            let Some(d) = dec.as_mut() else { continue };
                            if wait_key {
                                if !key {
                                    continue;
                                }
                                wait_key = false;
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
                                    wait_key = true;
                                    request_key(&net);
                                }
                            }
                        }
                        Msg::VideoSize(w, h) => {
                            stream_size = (w, h);
                        }
                        Msg::Resize(w, h) => {
                            g.resize(w, h);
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
                        Msg::Center(t) => {
                            center = t;
                            dirty = true;
                        }
                        Msg::Streaming(s) => {
                            streaming = s;
                            if !s {
                                last = None;
                                undrawn = false;
                                dec = None;
                                dec_failed = None;
                            }
                            dirty = true;
                        }
                        Msg::Toolbar(b) => {
                            bar = b;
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
                        "{}  {} {}  {} {}  {}  {}\n{} {:.0} fps  {} {:.0} fps  {:.1} Mbps\n{} {}  RTT {:.1} ms  {} {:.1} ms  {} {:.1} ms\n{}\n{}\n{}\n{}",
                        st.video,
                        fmt[0],
                        dec.as_ref().map(|d| format!("{} {}", d.codec.name(), if d.gpu { "GPU" } else { "CPU" })).unwrap_or("-".into()),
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
                            stats_text.lines().take(6).collect::<Vec<_>>().join(" | "),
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
                if new_cap.is_some() || dirty {
                    let t0 = Instant::now();
                    let mut texts: Vec<(TextKind, &str)> = Vec::new();
                    let show_video = streaming && last.is_some();
                    let center_text;
                    if !show_video {
                        center_text = format!("{center}\n\n{}", help());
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
                    let t_draw = Instant::now();
                    g.draw(frame, vsize.0, vsize.1, bt709, &texts, bar.as_ref(), &layout, vsync);
                    c.max_draw = c.max_draw.max(t_draw.elapsed().as_secs_f64() * 1000.0);
                    if frame.is_some() {
                        undrawn = false;
                    }
                    if let Some(cap) = new_cap {
                        c.shown += 1;
                        c.draw.push(t0.elapsed().as_secs_f64() * 1000.0);
                        if let Some(off) = net.shared.offset() {
                            let l = crate::now_ms() + off - cap;
                            if l > -50.0 && l < 10000.0 {
                                c.lat.push(l.max(0.0));
                            }
                        }
                    }
                }
                // 영상 크기는 UI가 'video' 메시지로 알려 준다
                if let Ok(st) = status.try_lock() {
                    if let Some((w, h)) = parse_size(&st.video) {
                        vsize = (w, h);
                    }
                }
            }
            drop(vblank);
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
