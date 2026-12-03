//! 그래픽카드 인코더가 없을 때의 마지막 대안: Windows에 들어 있는 Microsoft H.264 소프트웨어 인코더 (CPU, 동기 MFT).
//!
//! 가상 머신이나 오래된 PC처럼 하드웨어 인코더가 없으면 화면이 아예 안 나오는 대신, 느리더라도 보이게 한다.
//! 화면(NV12 텍스처)을 CPU로 읽어서 넣으므로 해상도가 크면 느리다 — 뷰어의 '전송 배율'을 낮추면 빨라진다.

use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::*;

pub const NAME: &str = "Microsoft H.264 (CPU)";

pub struct SwEncoder {
    mft: IMFTransform,
    api: ICodecAPI,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    staging: Option<ID3D11Texture2D>,
    w: u32,
    h: u32,
    ts: i64,
    dur: i64,
    out_size: u32,
}

unsafe impl Send for SwEncoder {}

fn set_u32(api: &ICodecAPI, key: &GUID, v: u32) {
    unsafe {
        let _ = api.SetValue(key, &VARIANT::from(v));
    }
}

impl SwEncoder {
    pub fn new(device: &ID3D11Device, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<SwEncoder> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(crate::encode::MF_VERSION, MFSTARTUP_NOSOCKET)?;
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let api: ICodecAPI = mft.cast()?;
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            set_u32(&api, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
            set_u32(&api, &CODECAPI_AVEncCommonMeanBitRate, bitrate);
            set_u32(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set_u32(&api, &CODECAPI_AVEncMPVGOPSize, fps.max(1) * 600);
            set_u32(&api, &CODECAPI_AVEncCommonQualityVsSpeed, 0); // 가장 빠르게

            let ot = MFCreateMediaType()?;
            ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ot.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            ot.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            ot.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
            ot.SetUINT64(&MF_MT_FRAME_RATE, ((fps.max(1) as u64) << 32) | 1)?;
            ot.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            ot.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            ot.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetOutputType(0, &ot, 0)?;

            let it = MFCreateMediaType()?;
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            it.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
            it.SetUINT64(&MF_MT_FRAME_RATE, ((fps.max(1) as u64) << 32) | 1)?;
            it.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &it, 0)?;

            let out_size = mft.GetOutputStreamInfo(0)?.cbSize.max(w * h * 3 / 2);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let ctx = device.GetImmediateContext()?;
            Ok(SwEncoder {
                mft,
                api,
                device: device.clone(),
                ctx,
                staging: None,
                w,
                h,
                ts: 0,
                dur: 10_000_000 / fps.max(1) as i64,
                out_size,
            })
        }
    }

    /// 비트레이트 바꾸기 (다음 프레임부터)
    pub fn set_bitrate(&mut self, bitrate: u32) {
        set_u32(&self.api, &CODECAPI_AVEncCommonMeanBitRate, bitrate);
    }

    /// NV12 텍스처를 CPU로 읽어 한 장 인코딩 → (Annex-B H.264, 키 프레임)
    pub fn encode(&mut self, tex: &ID3D11Texture2D, key: bool) -> Result<(Vec<u8>, bool)> {
        unsafe {
            if self.staging.is_none() {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                d.Usage = D3D11_USAGE_STAGING;
                d.BindFlags = 0;
                d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                d.MiscFlags = 0;
                let mut st = None;
                self.device.CreateTexture2D(&d, None, Some(&mut st))?;
                self.staging = st;
            }
            let st = self.staging.as_ref().unwrap();
            self.ctx.CopyResource(st, tex);
            let mut d = D3D11_TEXTURE2D_DESC::default();
            st.GetDesc(&mut d);
            let (w, h) = (self.w as usize, self.h as usize);
            let len = w * h * 3 / 2;
            let buf = MFCreateMemoryBuffer(len as u32)?;
            let mut p: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m)) {
                let _ = buf.Unlock();
                return Err(e);
            }
            let pitch = m.RowPitch as usize;
            let src = m.pData as *const u8;
            // 밝기(Y) h줄, 그 아래 색(UV) h/2줄 — 텍스처 안에서 UV는 텍스처 높이만큼 아래에서 시작
            for y in 0..h {
                std::ptr::copy_nonoverlapping(src.add(y * pitch), p.add(y * w), w);
            }
            let uv = src.add(pitch * d.Height as usize);
            for y in 0..h / 2 {
                std::ptr::copy_nonoverlapping(uv.add(y * pitch), p.add(w * h + y * w), w);
            }
            self.ctx.Unmap(st, 0);
            buf.Unlock()?;
            buf.SetCurrentLength(len as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(self.ts)?;
            s.SetSampleDuration(self.dur)?;
            self.ts += self.dur;
            if key {
                set_u32(&self.api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.mft.ProcessInput(0, &s, 0)?;
            let mut data = Vec::new();
            let mut is_key = false;
            loop {
                let os = MFCreateSample()?;
                os.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                let mut db = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(os)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut db, &mut status);
                let sample = ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pSample, ManuallyDrop::new(None)));
                drop(ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pEvents, ManuallyDrop::new(None))));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => continue,
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else { break };
                let ob = sample.ConvertToContiguousBuffer()?;
                let mut q: *mut u8 = std::ptr::null_mut();
                let mut n = 0u32;
                ob.Lock(&mut q, None, Some(&mut n))?;
                data.extend_from_slice(std::slice::from_raw_parts(q, n as usize));
                ob.Unlock()?;
                is_key |= sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            }
            Ok((data, is_key))
        }
    }
}

impl Drop for SwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
