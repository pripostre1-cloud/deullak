//! 하드웨어 인코더: Media Foundation 인코더 MFT (NVIDIA·AMD·인텔이 각자 넣어 둔 것, 모두 같은 방식).
//!
//! - 캡처한 그래픽카드와 같은 카드의 인코더를 고른다 (텍스처를 CPU로 꺼내지 않으려고).
//! - 하드웨어 인코더는 비동기 MFT라서 "입력 달라"/"출력 있음" 이벤트를 받는 전용 스레드가 돌린다.
//! - 지연 최소: 지연 최소 모드, B 프레임 없음, CBR, 키 프레임은 요청할 때만.
//! - 출력은 Annex-B (H.264/H.265) 또는 OBU (AV1) — 지금 호스트·뷰어가 쓰는 것과 같다.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::*;

pub const MF_VERSION: u32 = 0x0002_0070;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    fn subtype(self) -> GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::Av1 => MFVideoFormat_AV1,
        }
    }
}

pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
    /// 인코더에 넣은 때와 나온 때 (지연 재기)
    pub submitted: Instant,
    pub done: Instant,
    /// 넣을 때 같이 준 값 (캡처 시각 등)
    pub tag: u64,
}

struct Input {
    tex: ID3D11Texture2D,
    key: bool,
    submitted: Instant,
    tag: u64,
    /// 0이 아니면 이 프레임부터 이 비트레이트
    rate: u32,
}

pub struct Encoder {
    tx: Option<SyncSender<Input>>,
    pub rx: Receiver<Packet>,
    pub name: String,
    thread: Option<std::thread::JoinHandle<()>>,
    /// 다음 입력과 같이 넘길 새 비트레이트 (0 = 그대로)
    next_rate: std::cell::Cell<u32>,
}

fn luid_of(device: &ID3D11Device) -> Result<u64> {
    unsafe {
        let a = device.cast::<IDXGIDevice>()?.GetAdapter()?;
        let l = a.GetDesc()?.AdapterLuid;
        Ok(((l.HighPart as u32 as u64) << 32) | l.LowPart as u64)
    }
}

/// 그래픽카드 제조사 (MFT의 MFT_ENUM_HARDWARE_VENDOR_ID_Attribute 형식: "VEN_10DE")
fn vendor_of(device: &ID3D11Device) -> Result<String> {
    unsafe {
        let a = device.cast::<IDXGIDevice>()?.GetAdapter()?;
        Ok(format!("VEN_{:04X}", a.GetDesc()?.VendorId))
    }
}

fn get_string(a: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn set_u32(api: &ICodecAPI, key: &GUID, v: u32) {
    unsafe {
        let _ = api.SetValue(key, &VARIANT::from(v));
    }
}

/// 하드웨어 인코더 후보: (활성화 개체, 이름, 제조사 "VEN_xxxx"). luid는 그 그래픽카드 것을 앞에 두라는 힌트.
fn candidates(codec: Codec, luid: Option<u64>) -> Result<Vec<(IMFActivate, String, String)>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
        let inp = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let outp = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        // 그래픽카드를 고르려면 MFTEnum2에 LUID를 준다 (MFTEnumEx 결과에는 LUID가 없다)
        let mut filter: Option<IMFAttributes> = None;
        if let Some(l) = luid {
            MFCreateAttributes(&mut filter, 1)?;
            filter.as_ref().unwrap().SetUINT64(&MFT_ENUM_ADAPTER_LUID, l)?;
        }
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&inp),
            Some(&outp),
            filter.as_ref(),
            &mut acts,
            &mut n,
        )?;
        let list: Vec<IMFActivate> = (0..n as usize).filter_map(|i| (*acts.add(i)).take()).collect();
        CoTaskMemFree(Some(acts as *const _));
        Ok(list
            .into_iter()
            .map(|a| {
                let name = get_string(&a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "?".into());
                let ven = get_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default();
                (a, name, ven)
            })
            .collect())
    }
}

/// 진단용: 이 PC의 하드웨어 인코더 (이름, 제조사)
pub fn list(codec: Codec, luid: Option<u64>) -> Vec<(String, String)> {
    candidates(codec, luid).map(|v| v.into_iter().map(|(_, n, l)| (n, l)).collect()).unwrap_or_default()
}

/// 장치의 그래픽카드 LUID
pub fn device_luid(device: &ID3D11Device) -> u64 {
    luid_of(device).unwrap_or(0)
}

impl Encoder {
    /// 이 장치(그래픽카드)의 하드웨어 인코더를 연다. fps·bitrate(bps)는 처음 값.
    /// 같은 제조사 인코더를 먼저 해 보고, 안 열리면 다음 것.
    pub fn new(device: &ID3D11Device, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Encoder> {
        let want = vendor_of(device)?;
        let mut list = candidates(codec, luid_of(device).ok())?;
        list.sort_by_key(|(_, _, v)| *v != want);
        let mut last = Error::new(E_NOTIMPL, "이 그래픽카드에 하드웨어 인코더가 없음");
        for (act, name, ven) in list {
            if ven != want {
                continue; // 다른 그래픽카드의 인코더는 이 장치의 텍스처를 못 읽는다
            }
            match unsafe { Self::open(act, name.clone(), device, codec, w, h, fps, bitrate) } {
                Ok(e) => return Ok(e),
                Err(e) => last = Error::new(e.code(), format!("{name}: {}", e.message())),
            }
        }
        Err(last)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn open(act: IMFActivate, name: String, device: &ID3D11Device, codec: Codec, w: u32, h: u32, fps: u32,
                   bitrate: u32) -> Result<Encoder> {
        unsafe {
            let mft: IMFTransform = act.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr: IMFDXGIDeviceManager = mgr.unwrap();
            mgr.ResetDevice(device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)?;

            let api: ICodecAPI = mft.cast()?;
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            set_u32(&api, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
            set_u32(&api, &CODECAPI_AVEncCommonMeanBitRate, bitrate);
            set_u32(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set_u32(&api, &CODECAPI_AVEncMPVGOPSize, fps.max(1) * 600); // 키 프레임은 요청할 때만 (10분)
            // 속도 우선: 0 = 가장 빠름(화질 낮음), 100 = 가장 느림(화질 높음). 예전에 100으로 거꾸로 넣어서
            // AMD 인코더가 프레임을 3~4장씩 잡고 있었다 (64ms)
            set_u32(&api, &CODECAPI_AVEncCommonQualityVsSpeed, 0);
            // 약 125ms 분량의 버퍼 (지금 호스트와 같음): 키 프레임 폭주 완화
            set_u32(&api, &CODECAPI_AVEncCommonBufferSize, bitrate / 8);

            let ot = MFCreateMediaType()?;
            ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ot.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
            ot.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            ot.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
            ot.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
            ot.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            if codec == Codec::H264 {
                ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            ot.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            ot.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            ot.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            ot.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mft.SetOutputType(0, &ot, 0)?;

            let mut i = 0;
            loop {
                let t = mft.GetInputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                    t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
                    mft.SetInputType(0, &t, 0)?;
                    break;
                }
                i += 1;
            }
            let provides = mft.GetOutputStreamInfo(0)?.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let (tx, in_rx) = sync_channel::<Input>(2);
            let (out_tx, rx) = sync_channel::<Packet>(64);
            let events: IMFMediaEventGenerator = mft.cast()?;
            // COM 개체를 스레드로 넘기기 (MTA, 하드웨어 MFT는 아무 스레드에서나 불러도 됨)
            let raw = (mft.into_raw() as usize, events.into_raw() as usize, api.into_raw() as usize, mgr.into_raw() as usize);
            let fps_ = fps.max(1);
            let thread = std::thread::Builder::new()
                .name("encoder".into())
                .spawn(move || {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let mft = IMFTransform::from_raw(raw.0 as *mut _);
                    let events = IMFMediaEventGenerator::from_raw(raw.1 as *mut _);
                    let api = ICodecAPI::from_raw(raw.2 as *mut _);
                    let _mgr = IMFDXGIDeviceManager::from_raw(raw.3 as *mut _);
                    if let Err(e) = run(&mft, &events, &api, provides, in_rx, out_tx, fps_) {
                        eprintln!("인코더 스레드 끝: {e}");
                    }
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                })
                .expect("encoder thread");
            Ok(Encoder { tx: Some(tx), rx, name, thread: Some(thread), next_rate: std::cell::Cell::new(0) })
        }
    }

    /// 비트레이트 바꾸기 (다음 프레임부터)
    pub fn set_bitrate(&self, bitrate: u32) {
        self.next_rate.set(bitrate);
    }

    /// NV12 텍스처 하나를 넣는다 (인코더가 받을 자리가 없으면 기다림)
    pub fn submit(&self, tex: ID3D11Texture2D, key: bool, tag: u64) -> bool {
        match &self.tx {
            Some(tx) => tx.send(Input { tex, key, submitted: Instant::now(), tag, rate: self.next_rate.take() }).is_ok(),
            None => false,
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.tx = None; // 입력 통로를 닫으면 스레드가 다음 입력 요청에서 끝난다
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(mft: &IMFTransform, events: &IMFMediaEventGenerator, api: &ICodecAPI, provides: bool, in_rx: Receiver<Input>,
       out_tx: SyncSender<Packet>, fps: u32) -> Result<()> {
    let mut pending: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut ts: i64 = 0;
    let dur = 10_000_000 / fps as i64;
    loop {
        let ev = unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        let kind = unsafe { ev.GetType()? };
        if kind == METransformNeedInput.0 as u32 {
            let Ok(inp) = in_rx.recv() else { return Ok(()) };
            unsafe {
                if inp.rate > 0 {
                    set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, inp.rate);
                    set_u32(api, &CODECAPI_AVEncCommonBufferSize, inp.rate / 8);
                }
                if inp.key {
                    set_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                }
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &inp.tex, 0, false)?;
                if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                    buf.SetCurrentLength(b2.GetContiguousLength()?)?;
                }
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                s.SetSampleTime(ts)?;
                s.SetSampleDuration(dur)?;
                ts += dur;
                mft.ProcessInput(0, &s, 0)?;
            }
            pending.push_back((inp.submitted, inp.tag));
        } else if kind == METransformHaveOutput.0 as u32 {
            unsafe {
                let mut own: Option<IMFSample> = None;
                if !provides {
                    let info = mft.GetOutputStreamInfo(0)?;
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
                    own = Some(s);
                }
                let mut db = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(own),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = mft.ProcessOutput(0, &mut db, &mut status);
                let sample = ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pSample, ManuallyDrop::new(None)));
                drop(ManuallyDrop::into_inner(std::mem::replace(&mut db[0].pEvents, ManuallyDrop::new(None))));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => continue,
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else { continue };
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut p: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p, len as usize).to_vec();
                buf.Unlock()?;
                let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let (submitted, tag) = pending.pop_front().unwrap_or((Instant::now(), 0));
                if out_tx.send(Packet { data, key, submitted, done: Instant::now(), tag }).is_err() {
                    return Ok(());
                }
            }
        }
    }
}
