//! 시험 전용 (기능 `test-gpu`): 화면을 캡처하지 않고 만든 그림을 내는 그래픽카드와, 받은 영상이 몇 번 모니터의 것인지 알아보는 눈.
//!
//! NV12 변환과 인코더, 디코더는 진짜를 쓴다. 보통 빌드에는 이 파일이 들어가지 않는다 (app/tests/multi_view.rs가 쓴다).

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use viewer::decode::Decoder;
use viewer::lang::Lang;
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{Error, Interface, Result};

use crate::capture::{OutputInfo, device_of, frame_texture};
use crate::convert::Converter;
use crate::desktop::DesktopFollower;
use crate::encode::{Codec, device_luid};
use crate::stream::{Codecs, Gpu, Hold, NotOpened, Opened, Path, Probed, Real, Use, VideoEncoder, probe, probe_on};

/// 만든 모니터 하나. 화면은 번호(1~4)마다 다른 밝기에 흰 막대가 움직인다
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub num: u32,
    pub rect: (i32, i32, i32, i32),
    pub primary: bool,
    /// false면 캡처가 안 되는 상태 (잠금 화면, 드라이버 문제)
    pub on: bool,
}

impl Monitor {
    /// 뷰어에 가는 id. 순서가 바뀌어도 같다
    pub fn id(&self) -> String {
        format!("{:016x}", self.num)
    }
}

static LIST: Mutex<Option<Vec<Monitor>>> = Mutex::new(None);

/// 모니터 목록을 이것으로 한다. 진짜처럼, 달라지거나 자리가 바뀐 모니터는 캡처를 잃는다
pub fn set(list: &[Monitor]) {
    *LIST.lock().unwrap() = Some(list.to_vec());
}

/// 시험이 목록을 정했는지 (안 정했으면 진짜 화면을 쓴다)
pub(crate) fn on() -> bool {
    LIST.lock().unwrap().is_some()
}

/// 이 PC에서 시험할 수 있는지: 그래픽카드의 영상 변환, H.264 인코더와 디코더
pub fn ready() -> bool {
    !probe().h264.is_empty() && Eye::new(640, 360).is_ok()
}

/// 이 모니터의 지금 자리와 상태
fn now(id: &str) -> Option<(usize, Monitor)> {
    LIST.lock().unwrap().iter().flatten().cloned().enumerate().find(|(_, m)| m.id() == id)
}

fn grey(num: u32) -> f32 {
    num as f32 * 0.2
}

/// 만든 모니터가 붙은 그래픽카드: 진짜 주 모니터의 것 (호스트가 시작할 때 인코더를 확인하는 카드와 같게)
fn card() -> Result<OutputInfo> {
    let list = crate::capture::outputs()?;
    list.iter().find(|o| o.primary).or(list.first()).cloned().ok_or_else(|| Error::new(E_FAIL, "모니터가 없음"))
}

pub(crate) struct Fake;

pub(crate) struct Cap {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    frame: ID3D11Texture2D,
    draw: ID3D11DeviceContext1,
    view: ID3D11View,
    info: OutputInfo,
    was: (usize, Monitor),
    next: Instant,
    n: i32,
    hold: Arc<NoHold>,
}

struct NoHold;

impl Hold for NoHold {
    fn release(&self) {}
}

impl Gpu for Fake {
    type Cap = Cap;
    type Conv = Converter;
    type Tex = ID3D11Texture2D;
    type Enc = VideoEncoder;

    fn outputs(&self) -> Result<Vec<OutputInfo>> {
        let card = card()?;
        let list = LIST.lock().unwrap().clone().unwrap_or_default();
        Ok(list.iter().enumerate().map(|(i, m)| {
            let (x, y, w, h) = m.rect;
            OutputInfo {
                output: i as u32, name: format!(r"\\.\DISPLAY{}", i + 1), primary: m.primary, id: Some(m.id()),
                rect: RECT { left: x, top: y, right: x + w, bottom: y + h }, ..card.clone()
            }
        }).collect())
    }
    fn probe(&self) -> Probed {
        probe_on(&self.outputs().unwrap_or_default())
    }
    fn capture(&self, o: &OutputInfo) -> Result<Cap> {
        let was = now(o.id.as_deref().unwrap_or("")).filter(|x| x.1.on).ok_or_else(|| Error::new(E_ACCESSDENIED, "시험: 캡처 안 됨"))?;
        let (device, ctx) = device_of(o)?;
        let frame = frame_texture(&device, was.1.rect.2 as u32, was.1.rect.3 as u32)?;
        let mut view = None;
        unsafe { device.CreateRenderTargetView(&frame, None, Some(&mut view))? };
        Ok(Cap {
            draw: ctx.cast()?, view: view.unwrap().cast()?, device, ctx, frame, info: o.clone(), was, next: Instant::now(), n: 0,
            hold: Arc::new(NoHold),
        })
    }
    fn size(cap: &Cap) -> (u32, u32) {
        (cap.was.1.rect.2 as u32, cap.was.1.rect.3 as u32)
    }
    fn info(cap: &Cap) -> &OutputInfo {
        &cap.info
    }
    fn card(cap: &Cap) -> u64 {
        device_luid(&cap.device)
    }
    fn dup(cap: &Cap) -> Weak<dyn Hold> {
        let w: Weak<NoHold> = Arc::downgrade(&cap.hold);
        w
    }
    /// 1초에 60장
    fn acquire(cap: &mut Cap, timeout_ms: u32) -> Result<bool> {
        if now(&cap.was.1.id()).as_ref() != Some(&cap.was) {
            return Err(DXGI_ERROR_ACCESS_LOST.into());
        }
        let (wait, most) = (cap.next.saturating_duration_since(Instant::now()), Duration::from_millis(timeout_ms as u64));
        std::thread::sleep(wait.min(most));
        if wait > most {
            return Ok(false);
        }
        cap.next = cap.next.max(Instant::now() - Duration::from_millis(50)) + Duration::from_micros(16_667);
        let (_, _, w, h) = cap.was.1.rect;
        let x = cap.n * 16 % (w - 64);
        let bar = RECT { left: x, top: h * 3 / 4, right: x + 64, bottom: h };
        let g = grey(cap.was.1.num);
        unsafe {
            cap.draw.ClearView(&cap.view, &[g, g, g, 1.0], None);
            cap.draw.ClearView(&cap.view, &[1.0; 4], Some(&[bar]));
        }
        cap.n += 1;
        Ok(true)
    }
    fn converter(cap: &Cap, ow: u32, oh: u32) -> Result<Converter> {
        let (w, h) = Self::size(cap);
        Converter::new(&cap.device, &cap.ctx, &cap.frame, w, h, ow, oh, 4)
    }
    fn convert(cap: &Cap, conv: &mut Converter) -> Result<ID3D11Texture2D> {
        let tex = conv.convert()?;
        unsafe { cap.ctx.Flush() };
        Ok(tex)
    }
    fn open(&self, cap: &Cap, conv: &Converter, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32,
            which: Use) -> std::result::Result<Opened, NotOpened> {
        VideoEncoder::open_on(&cap.device, &conv.textures(), codec, w, h, fps, bitrate, which)
    }
    fn path(enc: &VideoEncoder) -> Path {
        Real::path(enc)
    }
    fn set_bitrate(enc: &mut VideoEncoder, bps: u32) -> std::result::Result<(), String> {
        Real::set_bitrate(enc, bps)
    }
    fn encode(enc: &mut VideoEncoder, tex: &ID3D11Texture2D, key: bool) -> std::result::Result<(Vec<u8>, bool), String> {
        Real::encode(enc, tex, key)
    }
    fn bench(_: &Cap, _: u32, _: u32, _: u32, _: u32, _: &Codecs, _: Lang) -> (serde_json::Value, Vec<crate::bench::Sample>) {
        (serde_json::json!({}), Vec::new())
    }
    fn cursor(&self) -> (i32, i32, bool, isize) {
        (100, 100, true, 0)
    }
    fn follow(&self, _: &mut DesktopFollower) -> bool {
        false
    }
}

/// 받은 H.264를 진짜 디코더로 풀어 몇 번 모니터의 그림인지 본다
pub struct Eye {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dec: Decoder,
}

impl Eye {
    pub fn new(w: u32, h: u32) -> Result<Eye> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(crate::encode::MF_VERSION, MFSTARTUP_NOSOCKET)?;
            let (device, ctx) = device_of(&card()?)?;
            let (mut token, mut mgr) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&device, token)?;
            Ok(Eye { dec: Decoder::new(Some(&mgr), viewer::decode::Codec::H264, (w, h))?, device, ctx })
        }
    }

    /// 이 조각에서 나온 마지막 그림의 모니터 번호 (아직 안 나왔으면 None)
    pub fn see(&mut self, data: &[u8]) -> Result<Option<u32>> {
        let Some(f) = self.dec.decode(data)?.pop() else { return Ok(None) };
        let y = unsafe { self.luma(&f.tex, f.index)? };
        // 제한 범위(16~235)의 밝기 → 번호
        Ok(Some((((y as f32 - 16.0) / 219.0) / grey(1)).round() as u32))
    }

    /// NV12 그림의 왼쪽 위 (32, 32)의 밝기
    unsafe fn luma(&self, tex: &ID3D11Texture2D, index: u32) -> Result<u8> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            let d = D3D11_TEXTURE2D_DESC {
                MipLevels: 1, ArraySize: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_STAGING,
                BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..d
            };
            let mut st = None;
            self.device.CreateTexture2D(&d, None, Some(&mut st))?;
            let st = st.unwrap();
            self.ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, tex, index, None);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let y = *(m.pData as *const u8).add(32 * m.RowPitch as usize + 32);
            self.ctx.Unmap(&st, 0);
            Ok(y)
        }
    }
}
