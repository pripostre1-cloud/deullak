//! 화면 캡처: DXGI Desktop Duplication.
//!
//! 모니터(출력)가 붙어 있는 그래픽카드에 Direct3D 11 장치를 만들고, 바뀐 화면이 오면 우리 텍스처로 복사한다
//! (복사는 GPU 안에서, 원본은 바로 돌려줘야 다음 화면이 온다).
//!
//! 돌려 놓은 모니터(세로 등): 캡처는 늘 **돌리기 전** 방향으로 준다 — 768×1024로 세워 쓰면 1024×768 텍스처 안에 누운 화면이 온다
//! (Microsoft "Desktop Duplication API" 문서의 "Rotating the desktop image"). 받을 때 바로 세워 두므로(Upright)
//! 뒤쪽(변환·인코더·코덱 비교)은 돌린 모니터인지 몰라도 된다.

use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;
use windows::core::*;

/// 모니터 하나
#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub adapter: u32,
    pub output: u32,
    pub adapter_name: String,
    pub name: String,
    pub rect: RECT,
    pub primary: bool,
    pub luid: LUID,
    /// 모니터마다 늘 같은 값 (장치 경로의 짧은 해시 — 번호와 이름은 다시 켜거나 꽂으면 바뀐다). 알 수 없으면 None
    pub id: Option<String>,
}

/// 모니터 장치 경로 → 뷰어에 알려 줄 짧은 값 (경로에는 모델·연결 자리가 들어 있어 그대로 보내지 않는다)
fn short_id(path: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let path = path.trim().to_lowercase();
    if path.is_empty() {
        return None;
    }
    let h = Sha256::digest(format!("deullak-monitor|{path}").as_bytes());
    Some(h[..8].iter().map(|b| format!("{b:02x}")).collect())
}

/// 이 출력(\\.\DISPLAY1)에 붙은 모니터의 id
fn monitor_id(name: &str) -> Option<String> {
    let mut d = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    let ok = unsafe { EnumDisplayDevicesW(&HSTRING::from(name), 0, &mut d, EDD_GET_DEVICE_INTERFACE_NAME) }.as_bool();
    if ok { short_id(&wstr(&d.DeviceID)) } else { None }
}

fn wstr(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// 바탕 화면에 붙은 모니터 목록
pub fn outputs() -> Result<Vec<OutputInfo>> {
    let mut out = Vec::new();
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(ad) = f.EnumAdapters1(a) {
            let ad_desc = ad.GetDesc1()?;
            let mut o = 0;
            while let Ok(op) = ad.EnumOutputs(o) {
                let d = op.GetDesc()?;
                if d.AttachedToDesktop.as_bool() {
                    let r = d.DesktopCoordinates;
                    let name = wstr(&d.DeviceName);
                    out.push(OutputInfo {
                        id: monitor_id(&name),
                        adapter: a,
                        output: o,
                        adapter_name: wstr(&ad_desc.Description),
                        name,
                        rect: r,
                        primary: r.left == 0 && r.top == 0,
                        luid: ad_desc.AdapterLuid,
                    });
                }
                o += 1;
            }
            a += 1;
        }
    }
    Ok(out)
}

/// 이 모니터가 붙은 그래픽카드의 Direct3D 11 장치 (화면 캡처·NV12 변환·인코더가 같이 쓴다)
pub fn device_of(info: &OutputInfo) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        let ad = f.EnumAdapters1(info.adapter)?;
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(
            &ad,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        let device: ID3D11Device = device.unwrap();
        // 인코더(Media Foundation)도 같은 장치를 다른 스레드에서 쓴다
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        Ok((device, ctx.unwrap()))
    }
}

/// 화면을 담을 텍스처 (BGRA)
pub fn frame_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut frame = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut frame))? };
    Ok(frame.unwrap())
}

/// 화면 캡처 권한. 한 프로그램은 같은 모니터를 한 번만 캡처할 수 있어서(또 하면 0x80070057), 캡처하던 스레드가
/// 드라이버 안에서 멈춰 버리면 밖에서 놓아 줘야(None으로) 다음 캡처가 된다
pub type DupSlot = Mutex<Option<IDXGIOutputDuplication>>;

/// 모니터를 시계 방향으로 90도씩 몇 번 돌려 놓았는지
fn turns(r: DXGI_MODE_ROTATION) -> u8 {
    match r {
        DXGI_MODE_ROTATION_ROTATE90 => 1,
        DXGI_MODE_ROTATION_ROTATE180 => 2,
        DXGI_MODE_ROTATION_ROTATE270 => 3,
        _ => 0,
    }
}

/// 90도·270도면 가로와 세로를 바꾼다 (돌리기 전 크기 ↔ 바로 선 크기)
fn turned(w: u32, h: u32, turns: u8) -> (u32, u32) {
    if turns % 2 == 1 { (h, w) } else { (w, h) }
}

/// 돌린 모니터의 바로 선 크기. 캡처가 알려 주는 모드의 가로·세로가 어느 쪽인지 문서에 분명하지 않아서 바탕 화면의 방향에 맞춘다
fn upright_size(mode: (u32, u32), desk: &RECT, turns: u8) -> (u32, u32) {
    let tall = desk.bottom - desk.top > desk.right - desk.left;
    if turns % 2 == 1 && (mode.1 > mode.0) != tall { (mode.1, mode.0) } else { mode }
}

/// 돌리기 전 화면(w×h)의 화소 (x, y)가 바로 선 화면에서 가는 자리
fn upright_at(x: usize, y: usize, w: usize, h: usize, turns: u8) -> (usize, usize) {
    match turns {
        1 => (h - 1 - y, x),
        2 => (w - 1 - x, h - 1 - y),
        3 => (y, w - 1 - x),
        _ => (x, y),
    }
}

/// 돌리기 전 화면(BGRA w×h, 줄 간격 pitch바이트)을 바로 세운다 (빈틈없는 BGRA)
fn upright_pixels(src: &[u8], pitch: usize, w: usize, h: usize, turns: u8) -> Vec<u8> {
    let ow = turned(w as u32, h as u32, turns).0 as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for (x, px) in src[y * pitch..][..w * 4].chunks_exact(4).enumerate() {
            let (ox, oy) = upright_at(x, y, w, h, turns);
            out[(oy * ow + ox) * 4..][..4].copy_from_slice(px);
        }
    }
    out
}

/// 돌린 모니터의 화면을 바로 세운다: 그래픽카드의 비디오 프로세서로, 회전을 못 하는 카드면 CPU로 (느림)
struct Upright {
    turns: u8,
    /// 받은 화면을 담아 두는 곳 (돌리기 전 크기)과 그 크기
    raw: ID3D11Texture2D,
    size: (u32, u32),
    gpu: Option<(ID3D11VideoContext, ID3D11VideoProcessor, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView)>,
}

impl Upright {
    /// size: 돌리기 전 크기, frame: 바로 세운 화면을 담을 곳
    fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D, size: (u32, u32), turns: u8) -> Result<Upright> {
        let raw = frame_texture(device, size.0, size.1)?;
        let gpu = match Self::gpu(device, ctx, &raw, frame, size, turns) {
            Ok(g) => Some(g),
            Err(e) => {
                warn!("그래픽카드로 화면을 돌릴 수 없어 CPU로 돌림 (느릴 수 있음): {e}");
                None
            }
        };
        Ok(Upright { turns, raw, size, gpu })
    }

    fn gpu(device: &ID3D11Device, ctx: &ID3D11DeviceContext, raw: &ID3D11Texture2D, frame: &ID3D11Texture2D, (w, h): (u32, u32),
           turns: u8) -> Result<(ID3D11VideoContext, ID3D11VideoProcessor, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView)> {
        unsafe {
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let v1: ID3D11VideoContext1 = ctx.cast()?;
            let (ow, oh) = turned(w, h, turns);
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let en = vdev.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: rate,
                OutputWidth: ow,
                OutputHeight: oh,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            })?;
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            en.GetVideoProcessorCaps(&mut caps)?;
            let both = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
            if caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 == 0
                || en.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)? & both != both
            {
                return Err(Error::new(E_NOTIMPL, "비디오 프로세서가 회전을 지원하지 않음"));
            }
            let vp = vdev.CreateVideoProcessor(&en, 0)?;
            let (mut input, mut output) = (None, None);
            vdev.CreateVideoProcessorInputView(raw, &en, &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            }, Some(&mut input))?;
            vdev.CreateVideoProcessorOutputView(frame, &en, &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            }, Some(&mut output))?;
            // 색은 그대로 (sRGB 전체 범위 → 같은 것)
            v1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            // 원본 사각형은 돌리기 전, 놓을 사각형은 돌린 뒤의 좌표로 준다 (문서)
            let (from, to) = (RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }, RECT { left: 0, top: 0, right: ow as i32, bottom: oh as i32 });
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&to));
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&from));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&to));
            vctx.VideoProcessorSetStreamRotation(&vp, 0, true, D3D11_VIDEO_PROCESSOR_ROTATION(turns as i32)); // 시계 방향
            Ok((vctx, vp, input.unwrap(), output.unwrap()))
        }
    }

    /// raw → frame
    fn turn(&self, device: &ID3D11Device, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            if let Some((vctx, vp, input, output)) = &self.gpu {
                let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: TRUE,
                    pInputSurface: std::mem::ManuallyDrop::new(Some(input.clone())),
                    ..Default::default()
                }];
                let r = vctx.VideoProcessorBlt(vp, output, 0, &streams);
                let [mut s] = streams;
                std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
                return r;
            }
            let (px, pitch) = read_texture(device, ctx, &self.raw)?;
            let (w, h) = (self.size.0 as usize, self.size.1 as usize);
            let out = upright_pixels(&px, pitch, w, h, self.turns);
            ctx.UpdateSubresource(frame, 0, None, out.as_ptr().cast(), turned(self.size.0, self.size.1, self.turns).0 * 4, 0);
            Ok(())
        }
    }
}

/// 텍스처(BGRA)를 CPU로 읽는다 → (화소, 줄 간격)
fn read_texture(device: &ID3D11Device, ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D) -> Result<(Vec<u8>, usize)> {
    unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let h = d.Height as usize;
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut st = None;
        device.CreateTexture2D(&d, None, Some(&mut st))?;
        let st: ID3D11Texture2D = st.unwrap();
        ctx.CopyResource(&st, tex);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let pitch = m.RowPitch as usize;
        let out = std::slice::from_raw_parts(m.pData as *const u8, pitch * (h - 1) + d.Width as usize * 4).to_vec();
        ctx.Unmap(&st, 0);
        Ok((out, pitch))
    }
}

pub struct Capture {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub dup: Arc<DupSlot>,
    pub width: u32,
    pub height: u32,
    /// 마지막으로 받은 화면 (우리 것, BGRA)
    pub frame: ID3D11Texture2D,
    pub info: OutputInfo,
    /// 돌려 놓은 모니터면 시계 방향으로 90도씩 몇 번인지와 바로 세우는 것 (첫 화면이 올 때 만든다)
    turns: u8,
    upright: Option<Upright>,
}

impl Capture {
    pub fn new(info: &OutputInfo) -> Result<Capture> {
        unsafe {
            let f: IDXGIFactory1 = CreateDXGIFactory1()?;
            let ad = f.EnumAdapters1(info.adapter)?;
            let op: IDXGIOutput1 = ad.EnumOutputs(info.output)?.cast()?;
            let (device, ctx) = device_of(info)?;
            let dup = op.DuplicateOutput(&device)?;
            let dd = dup.GetDesc();
            let turns = turns(dd.Rotation);
            let (w, h) = upright_size((dd.ModeDesc.Width, dd.ModeDesc.Height), &info.rect, turns);
            if turns != 0 {
                info!("돌려 놓은 모니터: {}도, 바로 선 크기 {w}x{h}", turns as u32 * 90);
            }
            let frame = frame_texture(&device, w, h)?;
            let dup = Arc::new(Mutex::new(Some(dup)));
            Ok(Capture { device, ctx, dup, width: w, height: h, frame, info: info.clone(), turns, upright: None })
        }
    }

    /// 시험용: 마지막 화면을 CPU로 읽어 온다 (BGRA, 줄 간격 = 가로×4)
    pub fn read_frame(&self) -> Result<Vec<u8>> {
        let (px, pitch) = read_texture(&self.device, &self.ctx, &self.frame)?;
        Ok(px.chunks(pitch).flat_map(|row| &row[..self.width as usize * 4]).copied().collect())
    }

    /// 받은 화면을 frame으로. 돌려 놓은 모니터면 바로 세워서
    fn keep(turns: u8, upright: &mut Option<Upright>, device: &ID3D11Device, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D,
            size: (u32, u32), tex: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            if turns == 0 {
                ctx.CopyResource(frame, tex);
                return Ok(());
            }
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            let got = (d.Width, d.Height);
            if turned(got.0, got.1, turns) != size {
                if got == size {
                    ctx.CopyResource(frame, tex); // 이미 바로 서 있음 (문서와 다른 드라이버)
                    return Ok(());
                }
                return Err(DXGI_ERROR_ACCESS_LOST.into()); // 해상도가 바뀌는 중 → 다시 만든다
            }
            if upright.is_none() {
                *upright = Some(Upright::new(device, ctx, frame, got, turns)?);
            }
            let u = upright.as_ref().unwrap();
            ctx.CopyResource(&u.raw, tex);
            u.turn(device, ctx, frame)
        }
    }

    /// 새 화면을 기다렸다가(최대 timeout_ms) 우리 텍스처로 복사. 화면이 바뀌었으면 true.
    /// DXGI_ERROR_ACCESS_LOST(잠금 화면·해상도 변경 등)는 그대로 돌려준다 → 호출한 쪽이 다시 만든다.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<bool> {
        unsafe {
            let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            let dup = self.dup.lock().unwrap();
            let Some(dup) = dup.as_ref() else { return Err(DXGI_ERROR_ACCESS_LOST.into()) }; // 밖에서 놓았음
            match dup.AcquireNextFrame(timeout_ms, &mut fi, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) => return Err(e),
            }
            let updated = fi.LastPresentTime != 0;
            let r = (|| -> Result<()> {
                if updated {
                    let tex: ID3D11Texture2D = res.as_ref().ok_or(Error::empty())?.cast()?;
                    let size = (self.width, self.height);
                    Self::keep(self.turns, &mut self.upright, &self.device, &self.ctx, &self.frame, size, &tex)?;
                }
                Ok(())
            })();
            let _ = dup.ReleaseFrame();
            r.map(|_| updated)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_id_is_a_short_hash() {
        let path = r"\\?\DISPLAY#GSM5B55#5&2C9F1D3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let id = short_id(path).unwrap();
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()) && !path.to_lowercase().contains(&id));
        assert_eq!(short_id(&path.to_lowercase()), Some(id.clone())); // 대소문자만 다른 것은 같은 모니터
        assert_ne!(short_id(&path.replace("UID4352", "UID4353")), Some(id));
        assert_eq!(short_id(" "), None);
    }

    #[test]
    fn rotated_sizes() {
        // Microsoft 문서의 예: 768×1024로 세운 화면(90도·270도)은 1024×768 텍스처로 온다
        for (t, up) in [(0, (1024, 768)), (1, (768, 1024)), (2, (1024, 768)), (3, (768, 1024))] {
            assert_eq!(turned(1024, 768, t), up);
            assert_eq!(turned(up.0, up.1, t), (1024, 768));
        }
        // 모드의 가로·세로가 어느 쪽으로 오든 바로 선 크기는 바탕 화면의 방향
        let desk = |w, h| RECT { left: 2560, top: -200, right: 2560 + w, bottom: -200 + h };
        for t in [1, 3] {
            assert_eq!(upright_size((1920, 1080), &desk(1080, 1920), t), (1080, 1920));
            assert_eq!(upright_size((1080, 1920), &desk(1080, 1920), t), (1080, 1920));
            assert_eq!(upright_size((1920, 1080), &desk(1920, 1080), t), (1920, 1080)); // 세로 패널을 눕힘
        }
        // 돌리지 않았으면 예전처럼 알려 준 그대로
        assert_eq!(upright_size((1920, 1080), &desk(1080, 1920), 0), (1920, 1080));
        assert_eq!([DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270].map(turns), [0, 0, 1, 2, 3]);
    }

    /// Microsoft 예제(DXGIDesktopDuplication, SetDirtyVert)의 식: 돌리기 전의 사각형이 바로 선 화면 어디로 가는지
    #[test]
    fn rotation_matches_the_microsoft_sample() {
        let (tw, th) = (40usize, 30usize); // 돌리기 전 크기
        let (l, t, r, b) = (3usize, 5usize, 11usize, 9usize);
        for turns in 1..=3u8 {
            let (w, h) = { let s = turned(tw as u32, th as u32, turns); (s.0 as usize, s.1 as usize) };
            let want = match turns {
                1 => (w - b, l, w - t, r),
                2 => (w - r, h - b, w - l, h - t),
                _ => (t, h - r, b, h - l),
            };
            let mut got = (usize::MAX, usize::MAX, 0, 0);
            for y in t..b {
                for x in l..r {
                    let (ox, oy) = upright_at(x, y, tw, th, turns);
                    got = (got.0.min(ox), got.1.min(oy), got.2.max(ox + 1), got.3.max(oy + 1));
                }
            }
            assert_eq!(got, want, "{turns}");
        }
    }

    /// 화소마다 다른 색 (빨강 = x, 초록 = y)
    fn pattern(w: usize, h: usize, pitch: usize) -> Vec<u8> {
        let mut v = vec![0u8; pitch * h];
        for y in 0..h {
            for x in 0..w {
                v[y * pitch + x * 4..][..4].copy_from_slice(&[40, (y * 8) as u8, (x * 4) as u8, 255]);
            }
        }
        v
    }

    #[test]
    fn pixels_stand_upright() {
        // 가 나 다      90도: 라 가   180도: 바 마 라   270도: 다 바
        // 라 마 바            마 나         다 나 가          나 마
        //                     바 다                           가 라
        let px = |s: &[u8]| s.iter().flat_map(|&c| [c; 4]).collect::<Vec<u8>>();
        let mut src = px(b"abc");
        src.extend([0; 8]); // 줄 끝의 빈틈
        src.extend(px(b"def"));
        for (t, want) in [(0, b"abcdef"), (1, b"daebfc"), (2, b"fedcba"), (3, b"cfbead")] {
            assert_eq!(upright_pixels(&src, 20, 3, 2, t), px(want), "{t}");
        }
    }

    /// 비디오 프로세서로 돌린 것도 같은지. 화면은 캡처하지 않고 작은 그림으로. 회전을 못 하는 카드나 카드가 없는 PC면 CPU 쪽만 본다
    #[test]
    fn graphics_card_turns_the_same_way() {
        for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let (mut dev, mut ctx) = (None, None);
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            if unsafe {
                D3D11CreateDevice(None, kind, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))
            }.is_err() {
                continue;
            }
            let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
            let (w, h) = (64u32, 32u32);
            let src = pattern(w as usize, h as usize, w as usize * 4);
            for turns in 1..=3u8 {
                let (ow, oh) = turned(w, h, turns);
                let (tex, frame) = (frame_texture(&dev, w, h).unwrap(), frame_texture(&dev, ow, oh).unwrap());
                unsafe { ctx.UpdateSubresource(&tex, 0, None, src.as_ptr().cast(), w * 4, 0) };
                let mut up = None;
                Capture::keep(turns, &mut up, &dev, &ctx, &frame, (ow, oh), &tex).unwrap();
                println!("{kind:?} {turns}: 비디오 프로세서 {}", up.as_ref().unwrap().gpu.is_some());
                let (px, pitch) = read_texture(&dev, &ctx, &frame).unwrap();
                let want = upright_pixels(&src, w as usize * 4, w as usize, h as usize, turns);
                for y in 0..oh as usize {
                    for x in 0..ow as usize {
                        let (a, b) = (&px[y * pitch + x * 4..][..3], &want[(y * ow as usize + x) * 4..][..3]);
                        assert!(a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 3), "{kind:?} {turns}: ({x}, {y}) {a:?} {b:?}");
                    }
                }
                // 돌리기 전 크기가 아니면 (해상도가 바뀌는 중) 다시 만들라고 한다
                let odd = frame_texture(&dev, 48, 32).unwrap();
                assert_eq!(Capture::keep(turns, &mut None, &dev, &ctx, &frame, (ow, oh), &odd).unwrap_err().code(), DXGI_ERROR_ACCESS_LOST);
            }
        }
    }
}
