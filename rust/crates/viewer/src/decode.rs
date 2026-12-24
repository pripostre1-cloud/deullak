//! Media Foundation GPU 디코더 (H.264 / H.265 / AV1).
//!
//! Windows에 들어 있는 디코더(MFT)에 Direct3D 11 장치를 넘겨서 GPU(DXVA)로 디코딩한다.
//! 결과는 GPU 텍스처(NV12)로 나오고, 렌더러가 그것을 CPU로 꺼내지 않고 바로 그린다.
//! 지연 최소 모드(MF_LOW_LATENCY)라서 프레임을 모았다가 내보내지 않는다.

use std::mem::ManuallyDrop;
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::*;

pub const MF_VERSION: u32 = 0x0002_0070;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub fn from_kind(kind: u8) -> Option<Codec> {
        match kind {
            1 => Some(Codec::H264),
            5 => Some(Codec::Hevc),
            6 => Some(Codec::Av1),
            _ => None,
        }
    }
    /// from_kind의 반대 (패킷 머리의 종류 번호)
    pub fn kind(self) -> u8 {
        match self {
            Codec::H264 => 1,
            Codec::Hevc => 5,
            Codec::Av1 => 6,
        }
    }
    fn subtype(self) -> GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::Av1 => MFVideoFormat_AV1,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "H.265",
            Codec::Av1 => "AV1",
        }
    }
}

/// 이 PC에 이 코덱의 디코더가 설치돼 있는지 (H.265·AV1은 Microsoft Store 확장)
pub fn installed(codec: Codec) -> bool {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut acts,
            &mut n,
        )
        .is_err()
        {
            return false;
        }
        for i in 0..n as usize {
            drop((*acts.add(i)).take());
        }
        CoTaskMemFree(Some(acts as *const _));
        n > 0
    }
}

pub struct Decoder {
    mft: IMFTransform,
    pub codec: Codec,
    /// 입력에 알려 준 화면 크기 (0이면 모름)
    pub size: (u32, u32),
    pub gpu: bool,
    ts: i64,
    /// YUV → RGB 변환 행렬: true면 BT.709, 아니면 BT.601
    pub bt709: bool,
}

/// 디코딩된 한 프레임: GPU 텍스처(배열일 수 있음)와 그 안의 위치
pub struct Frame {
    pub tex: ID3D11Texture2D,
    pub index: u32,
    _sample: IMFSample, // 그릴 때까지 디코더가 이 표면을 다시 쓰지 않게 붙잡아 둔다
}

// 여러 대 보기에서는 디코딩 스레드가 만든 프레임을 그리기 스레드가 그린다. 텍스처는 여러 스레드 보호를 켠
// 장치의 것이고, Media Foundation의 샘플은 어느 스레드에서 놓아도 된다 (두 스레드 모두 MTA)
unsafe impl Send for Frame {}

impl Decoder {
    /// size: 화면 크기. H.265·AV1 디코더(Store 확장)는 이것이 없으면 출력 형식을 정하지 못한다.
    pub fn new(manager: Option<&IMFDXGIDeviceManager>, codec: Codec, size: (u32, u32)) -> Result<Decoder> {
        unsafe {
            // 시험용: 이 코덱의 디코더를 못 만든 것처럼 (H.264로 바꾸는 처리를 확인)
            if std::env::var("RD_TEST_FAIL_DEC").map(|v| v.split(',').any(|c| c == codec.name())).unwrap_or(false) {
                return Err(Error::new(E_NOTIMPL, "시험: 디코더 실패"));
            }
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                None,
                &mut acts,
                &mut n,
            )?;
            let list: Vec<IMFActivate> =
                (0..n as usize).filter_map(|i| (*acts.add(i)).take()).collect();
            CoTaskMemFree(Some(acts as *const _));
            if list.is_empty() {
                return Err(Error::new(E_NOTIMPL, format!("{} 디코더가 이 PC에 없음", codec.name())));
            }
            let mut last_err = Error::empty();
            for act in list {
                let mft: IMFTransform = match act.ActivateObject() {
                    Ok(m) => m,
                    Err(e) => {
                        last_err = e;
                        continue;
                    }
                };
                match Self::setup(mft, manager, codec, size) {
                    Ok(d) => return Ok(d),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }
    }

    unsafe fn setup(mft: IMFTransform, manager: Option<&IMFDXGIDeviceManager>, codec: Codec, size: (u32, u32))
                    -> Result<Decoder> {
        unsafe {
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let mut gpu = false;
            if let Some(m) = manager {
                let aware = mft.GetAttributes().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE)).unwrap_or(0) != 0;
                if aware && mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize).is_ok() {
                    gpu = true;
                }
            }
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
            if size.0 > 0 && size.1 > 0 {
                mt.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0 as u64) << 32) | size.1 as u64)?;
            }
            mft.SetInputType(0, &mt, 0)?;
            if gpu {
                if let Ok(a) = mft.GetOutputStreamAttributes(0) {
                    // 디코더 표면을 셰이더에서 바로 읽을 수 있게 (안 되면 렌더러가 GPU 안에서 복사)
                    let _ = a.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_DECODER.0) as u32);
                }
            }
            let mut d = Decoder { mft, codec, size, gpu, ts: 0, bt709: false };
            d.set_output()?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            crate::log!("디코더: {} ({}) {}×{}", codec.name(), if gpu { "GPU" } else { "CPU" }, size.0, size.1);
            Ok(d)
        }
    }

    fn set_output(&mut self) -> Result<()> {
        unsafe {
            let mut i = 0;
            loop {
                let t = self.mft.GetOutputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &t, 0)?;
                    self.bt709 = t.GetUINT32(&MF_MT_YUV_MATRIX).map(|m| m == MFVideoTransferMatrix_BT709.0 as u32).unwrap_or(false);
                    return Ok(());
                }
                i += 1;
            }
        }
    }

    /// 패킷 하나를 넣고 나온 프레임들을 돌려준다 (지연 최소 모드라 보통 하나).
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<Frame>> {
        let mut out = Vec::new();
        unsafe {
            let buf = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut p: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(self.ts)?;
            s.SetSampleDuration(166_667)?;
            self.ts += 166_667;
            loop {
                match self.mft.ProcessInput(0, &s, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => self.drain(&mut out)?,
                    Err(e) => return Err(e),
                }
            }
            self.drain(&mut out)?;
        }
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<Frame>) -> Result<()> {
        unsafe {
            loop {
                let mut db = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(None),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut db, &mut status);
                let sample = ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pSample, ManuallyDrop::new(None)));
                drop(ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pEvents, ManuallyDrop::new(None))));
                match r {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            if let Some(f) = self.frame_of(sample)? {
                                out.push(f);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.set_output()?,
                    Err(e) => return Err(e),
                }
            }
        }
    }

    fn frame_of(&self, sample: IMFSample) -> Result<Option<Frame>> {
        unsafe {
            let buf = sample.GetBufferByIndex(0)?;
            let Ok(dx) = buf.cast::<IMFDXGIBuffer>() else {
                return Ok(None); // CPU 디코딩 결과 (지원 안 함)
            };
            let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
            dx.GetResource(&ID3D11Texture2D::IID, &mut p)?;
            let tex = ID3D11Texture2D::from_raw(p);
            let index = dx.GetSubresourceIndex()?;
            Ok(Some(Frame { tex, index, _sample: sample }))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
