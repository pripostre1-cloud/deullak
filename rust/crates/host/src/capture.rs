//! 화면 캡처: DXGI Desktop Duplication.
//!
//! 모니터(출력)가 붙어 있는 그래픽카드에 Direct3D 11 장치를 만들고, 바뀐 화면이 오면 우리 텍스처로 복사한다
//! (복사는 GPU 안에서, 원본은 바로 돌려줘야 다음 화면이 온다).

use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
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
                    out.push(OutputInfo {
                        adapter: a,
                        output: o,
                        adapter_name: wstr(&ad_desc.Description),
                        name: wstr(&d.DeviceName),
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

pub struct Capture {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub dup: Arc<DupSlot>,
    pub width: u32,
    pub height: u32,
    /// 마지막으로 받은 화면 (우리 것, BGRA)
    pub frame: ID3D11Texture2D,
    pub info: OutputInfo,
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
            let (w, h) = (dd.ModeDesc.Width, dd.ModeDesc.Height);
            let frame = frame_texture(&device, w, h)?;
            Ok(Capture { device, ctx, dup: Arc::new(Mutex::new(Some(dup))), width: w, height: h, frame, info: info.clone() })
        }
    }

    /// 시험용: 마지막 화면을 CPU로 읽어 온다 (BGRA, 줄 간격 = 가로×4)
    pub fn read_frame(&self) -> Result<Vec<u8>> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            self.frame.GetDesc(&mut d);
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut st = None;
            self.device.CreateTexture2D(&d, None, Some(&mut st))?;
            let st: ID3D11Texture2D = st.unwrap();
            self.ctx.CopyResource(&st, &self.frame);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut out = Vec::with_capacity((self.width * self.height * 4) as usize);
            for y in 0..self.height as usize {
                let row = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), self.width as usize * 4);
                out.extend_from_slice(row);
            }
            self.ctx.Unmap(&st, 0);
            Ok(out)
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
                    self.ctx.CopyResource(&self.frame, &tex);
                }
                Ok(())
            })();
            let _ = dup.ReleaseFrame();
            r.map(|_| updated)
        }
    }
}
