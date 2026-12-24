//! 하드웨어 인코더: Media Foundation 인코더 MFT (NVIDIA·AMD·인텔이 각자 넣어 둔 것, 모두 같은 방식).
//!
//! - 캡처한 그래픽카드와 같은 카드의 인코더를 고른다 (텍스처를 CPU로 꺼내지 않으려고).
//! - 하드웨어 인코더는 비동기 MFT라서 "입력 달라"/"출력 있음" 이벤트를 받는 전용 스레드가 돌린다.
//! - 지연 최소: 지연 최소 모드, B 프레임 없음, CBR, 키 프레임은 요청할 때만.
//! - 출력은 Annex-B (H.264/H.265) 또는 OBU (AV1) — 지금 호스트·뷰어가 쓰는 것과 같다.
//! - 인텔 H.264 인코더는 첫 출력 때 '출력 형식을 다시 정하라'고 한다. 답하지 않으면 그 뒤로 이벤트를 하나도 보내지 않는다.
//! - 드라이버가 멈춰도 이 개체를 버리는 쪽(영상 스레드)은 정해진 시간 넘게 기다리지 않는다.
//! - 인코더는 어떻게 끝나든 정확히 한 번 닫고(IMFShutdown), 닫는 동안이나 닫은 뒤에는 부르지 않는다(Gate).

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::*;

pub const MF_VERSION: u32 = 0x0002_0070;

/// 첫 장을 기다리는 시간 (드라이버가 준비하는 동안 — 인텔 내장 그래픽에서 50ms쯤)과 그다음부터
const FIRST_WAIT: Duration = Duration::from_millis(1000);
const NEXT_WAIT: Duration = Duration::from_millis(500);
/// 버릴 때 인코더 스레드가 스스로 끝나기를 기다리는 시간, 그래도 안 끝나서 인코더를 강제로 닫은 뒤 기다리는 시간
const END_WAIT: Duration = Duration::from_millis(300);
const SHUT_WAIT: Duration = Duration::from_millis(1000);
/// 출력 없이 이만큼 잇달아 형식을 바꾸라고 하면 고장으로 본다
const MAX_CHANGES: u32 = 16;
/// 인코더가 내놓는 출력 형식을 이만큼까지만 훑는다 (끝을 알리지 않는 드라이버 대비)
const MAX_TYPES: u32 = 64;
/// 인코더가 요청한 fps를 받지 않으면 차례로 해 볼 값 (인텔 H.264는 크기와 상관없이 172fps쯤부터 거절)
const LOWER_FPS: [u32; 2] = [120, 60];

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
    /// 인코더가 받아 준 fps (요청보다 낮을 수 있음)
    pub fps: u32,
    /// 인코더 스레드의 끝, 인코더를 부르거나 닫을 때 지나는 문
    tail: Tail,
    gate: Arc<Gate>,
    /// 인코더 스레드가 오류로 끝난 이유
    fail: Arc<Mutex<Option<String>>>,
    /// 한 장이라도 나왔는지
    made: bool,
    /// 다음 입력과 같이 넘길 새 비트레이트 (0 = 그대로)
    next_rate: std::cell::Cell<u32>,
}

/// 드라이버 안에서 돌아오지 않아 두고 간 인코더 스레드 수 (이 프로그램 전체 — 다시 접속해도 이어서 센다)
static LEFT: AtomicUsize = AtomicUsize::new(0);

/// 두고 간 스레드의 임자 (모니터 여러 대를 따로 보낼 때만): 그래픽카드(LUID)와 모니터
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Owner {
    pub card: u64,
    pub mon: u32,
}

thread_local! {
    /// 이 영상 스레드의 임자 — 이 스레드가 버리는 인코더 스레드도 그 모니터의 것으로 센다
    static OWNER: std::cell::Cell<Option<Owner>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn own(o: Option<Owner>) {
    OWNER.set(o);
}

/// 지금 두고 간 스레드들: (어느 스레드, 세는 곳, 임자, 두고 간 때)
type Gone = (usize, &'static AtomicUsize, Option<Owner>, Instant);
static GONE: Mutex<Vec<Gone>> = Mutex::new(Vec::new());
/// 이 안에 같은 카드에서 멈춘 것은 같은 일. 함께 멈춰도 모니터마다 따로 알아채므로, PC가 바쁘면 그 때가 1초 넘게 벌어지기도 한다
const SAME: Duration = Duration::from_secs(3);

/// 두고 간 스레드(인코더 스레드와 count로 센 것)를 일이 난 횟수로 센다: 같은 그래픽카드에서 3초 안에 서로 다른 모니터가 멈춘 것은
/// 한 번의 드라이버 문제로 본다. 한 모니터에서 여러 번 멈춘 것과 임자가 없는 것(한 대만 보낼 때)은 하나하나 센다
pub(crate) fn incidents(count: &AtomicUsize) -> usize {
    let g = lock(&GONE);
    group(g.iter().filter(|x| std::ptr::eq(x.1, count) || std::ptr::eq(x.1, &LEFT)).map(|x| (x.2, x.3)))
}

/// (두고 간 순서대로)
fn group(gone: impl Iterator<Item = (Option<Owner>, Instant)>) -> usize {
    let mut n = 0;
    let mut same: Vec<(u64, Instant, Vec<u32>)> = Vec::new();
    for (o, at) in gone {
        if let Some(o) = o {
            if let Some(g) = same.iter_mut().find(|g| g.0 == o.card && at - g.1 <= SAME && !g.2.contains(&o.mon)) {
                g.2.push(o.mon);
                continue;
            }
            same.push((o.card, at, vec![o.mon]));
        }
        n += 1;
    }
    n
}

/// 잠금 (잡고 있던 스레드가 패닉했어도 그대로 쓴다)
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 드라이버 안에서 멈출 수 있는 스레드의 끝을 밖에서 지켜보는 손잡이 (join은 드라이버가 멈추면 영원히 기다린다).
/// 두고 가면 count에 더하고, 그 스레드가 나중에라도 끝나면 도로 뺀다
pub(crate) struct Tail(Arc<TailState>);
/// 스레드 쪽이 갖는 것: 버려지면 '끝남'
pub(crate) struct TailEnd(Arc<TailState>);

struct TailState {
    count: &'static AtomicUsize,
    /// (끝났는지, 두고 갔는지)
    now: Mutex<(bool, bool)>,
    wake: Condvar,
}

impl Tail {
    pub(crate) fn new(count: &'static AtomicUsize) -> (Tail, TailEnd) {
        let t = Arc::new(TailState { count, now: Mutex::new((false, false)), wake: Condvar::new() });
        (Tail(t.clone()), TailEnd(t))
    }

    /// 끝났으면 true (최대 t만큼 기다림)
    pub(crate) fn wait(&self, t: Duration) -> bool {
        self.0.wake.wait_timeout_while(lock(&self.0.now), t, |n| !n.0).unwrap_or_else(|e| e.into_inner()).0.0
    }

    /// 더 기다리지 않는다. 그사이 끝났으면 false, 정말 두고 갔으면 true
    pub(crate) fn leave(&self) -> bool {
        self.leave_as(OWNER.get())
    }

    pub(crate) fn leave_as(&self, owner: Option<Owner>) -> bool {
        let mut n = lock(&self.0.now);
        if !n.0 && !n.1 {
            n.1 = true;
            self.0.count.fetch_add(1, Ordering::SeqCst);
            lock(&GONE).push((Arc::as_ptr(&self.0) as usize, self.0.count, owner, Instant::now()));
        }
        !n.0
    }
}

impl Drop for TailEnd {
    fn drop(&mut self) {
        let mut n = lock(&self.0.now);
        n.0 = true;
        if n.1 {
            self.0.count.fetch_sub(1, Ordering::SeqCst);
            lock(&GONE).retain(|g| g.0 != Arc::as_ptr(&self.0) as usize);
        }
        self.0.wake.notify_all();
    }
}

/// 버려질 때 인코더를 닫는다 → 여는 데 실패하든, 잘 쓰고 끝나든, 밖에서 강제로 닫든 정확히 한 번
struct Shut(IMFShutdown);
unsafe impl Send for Shut {} // 하드웨어 MFT는 아무 스레드에서나 불러도 된다 (MTA)

impl Drop for Shut {
    fn drop(&mut self) {
        if let Err(e) = unsafe { self.0.Shutdown() } {
            warn!("인코더 닫기 오류: {e}");
        }
    }
}

/// 인코더를 부르거나 닫을 때 지나는 문: 부르는 것과 닫는 것이 겹치지 않고, 닫은 뒤에는 부르지 않는다.
/// 이벤트를 기다리는 것(GetEvent)만 문밖에서 한다 — 닫으면 깨어나야 하므로
struct Gate {
    door: Mutex<Door>,
    /// 버리는 쪽이 닫으려는 중: 새로 들어가지 않는다
    leave: AtomicBool,
}

struct Door {
    open: bool,
    shut: Option<Shut>,
}

impl Gate {
    fn new(shut: Option<Shut>) -> Gate {
        Gate { door: Mutex::new(Door { open: true, shut }), leave: AtomicBool::new(false) }
    }

    /// 인코더를 부르기 직전에. None이면 부르면 안 된다 (돌려받은 것을 쥐고 있는 동안은 밖에서 닫지 못한다)
    fn enter(&self) -> Option<MutexGuard<'_, Door>> {
        if self.leaving() {
            return None;
        }
        let d = lock(&self.door);
        (d.open && !self.leaving()).then_some(d)
    }

    fn leaving(&self) -> bool {
        self.leave.load(Ordering::SeqCst)
    }

    /// 인코더 스레드가 끝날 때: 밖에서 닫지 않았으면 비우고 닫는다
    fn finish(&self, mft: &IMFTransform) {
        let mut d = lock(&self.door);
        if !std::mem::replace(&mut d.open, false) {
            return;
        }
        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        d.shut = None;
    }

    /// 버리는 쪽: 스레드가 인코더 밖에 있으면 문을 닫고 닫을 것을 받는다. end까지 드라이버 안에 있으면 None
    /// (그때 닫으면 드라이버가 하던 일과 겹친다 — 돌아오면 그 스레드가 finish에서 닫는다)
    fn close(&self, end: Instant) -> Option<Option<Shut>> {
        self.leave.store(true, Ordering::SeqCst);
        loop {
            let d = match self.door.try_lock() {
                Ok(d) => Some(d),
                Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(mut d) = d {
                d.open = false;
                return Some(d.shut.take());
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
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

/// 요청한 fps부터 차례로 해 볼 값
fn fps_tries(fps: u32) -> Vec<u32> {
    let fps = fps.max(1);
    std::iter::once(fps).chain(LOWER_FPS.into_iter().filter(|&f| f < fps)).collect()
}

/// 형식을 다시 정할 때 처음 정한 대로 지킬 값 (화면 크기와 레벨은 인코더가 내놓은 대로 둔다)
const KEEP: [(GUID, &str); 8] = [
    (MF_MT_AVG_BITRATE, "비트레이트"),
    (MF_MT_FRAME_RATE, "fps"),
    (MF_MT_MPEG2_PROFILE, "프로필"),
    (MF_MT_INTERLACE_MODE, "주사 방식"),
    (MF_MT_YUV_MATRIX, "색 행렬"),
    (MF_MT_VIDEO_NOMINAL_RANGE, "밝기 범위"),
    (MF_MT_VIDEO_PRIMARIES, "원색"),
    (MF_MT_TRANSFER_FUNCTION, "감마"),
];

/// 형식에 적힌 정수 값
fn value_of(t: &IMFMediaType, key: &GUID) -> Option<u64> {
    unsafe { t.GetUINT32(key).map(u64::from).or_else(|_| t.GetUINT64(key)).ok() }
}

/// 인코더가 내놓은 형식에서 우리가 정한 값(ours, 비트레이트는 지금 값 rate)과 다른 것을 되살린 사본과, 무엇이 달랐는지.
/// 다른 것이 없으면 None
fn restored(theirs: &IMFMediaType, ours: &IMFMediaType, rate: u32) -> Result<Option<(IMFMediaType, String)>> {
    let mut diff = Vec::new();
    unsafe {
        let new = MFCreateMediaType()?;
        theirs.CopyAllItems(&new)?;
        for (key, name) in KEEP {
            let Some(mut want) = value_of(ours, &key) else { continue }; // 우리가 정하지 않은 값
            if key == MF_MT_AVG_BITRATE {
                want = rate as u64;
            }
            let got = value_of(theirs, &key);
            if got == Some(want) {
                continue;
            }
            if key == MF_MT_FRAME_RATE {
                new.SetUINT64(&key, want)?;
                let f = |v: u64| format!("{}/{}", v >> 32, v as u32);
                diff.push(format!("{name} {} → {}", got.map_or("없음".into(), f), f(want)));
            } else {
                new.SetUINT32(&key, want as u32)?;
                diff.push(format!("{name} {} → {want}", got.map_or("없음".into(), |v| v.to_string())));
            }
        }
        Ok((!diff.is_empty()).then(|| (new, diff.join(", "))))
    }
}

/// 인코더가 출력 형식이 바뀌었다고 하면(MF_E_TRANSFORM_STREAM_CHANGE) 인코더가 내놓는 형식으로 다시 정한다.
/// 처음 정한 값(프로필·비트레이트·fps·색 정보)이 달라져 있으면 되살려서 넣고, 거절하면 인코더가 내놓은 그대로 넣는다
fn renegotiate(mft: &IMFTransform, ours: &IMFMediaType, rate: u32) -> Result<()> {
    unsafe {
        let subtype = ours.GetGUID(&MF_MT_SUBTYPE)?;
        let mut last = None;
        for i in 0..MAX_TYPES {
            let t = match mft.GetOutputAvailableType(0, i) {
                Ok(t) => t,
                Err(e) => return Err(last.unwrap_or(e)), // 맞는 것이 없으면 MF_E_NO_MORE_TYPES
            };
            if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(subtype) {
                continue; // 다른 코덱이거나 코덱이 안 적힌 후보
            }
            match restored(&t, ours, rate) {
                Ok(None) => {}
                Ok(Some((new, diff))) => match mft.SetOutputType(0, &new, 0) {
                    Ok(()) => {
                        info!("인코더가 바꾼 출력 형식을 되살림: {diff}");
                        return Ok(());
                    }
                    Err(e) => warn!("인코더가 처음 정한 값을 받지 않아 인코더가 준 형식을 씀 ({diff}): {e}"),
                },
                Err(e) => warn!("출력 형식을 비교하지 못해 인코더가 준 형식을 씀: {e}"),
            }
            match mft.SetOutputType(0, &t, 0) {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| MF_E_NO_MORE_TYPES.into()))
    }
}

/// 출력 샘플을 인코더가 만들어 주는지
fn provides_samples(mft: &IMFTransform) -> Result<bool> {
    Ok(unsafe { mft.GetOutputStreamInfo(0)? }.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0)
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
            let shut = mft.cast::<IMFShutdown>().ok().map(Shut); // 비동기 MFT는 모두 갖고 있다. 아래에서 실패해도 닫힌다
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
            ot.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            if codec == Codec::H264 {
                ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            ot.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            ot.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            ot.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            ot.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            // 요청한 fps를 받지 않으면 낮춰서 (인코더가 아예 없는 것으로 치고 CPU로 넘어가면 훨씬 느리다)
            let mut set = Err(Error::empty());
            let mut got = fps;
            for f in fps_tries(fps) {
                ot.SetUINT64(&MF_MT_FRAME_RATE, ((f as u64) << 32) | 1)?;
                set = mft.SetOutputType(0, &ot, 0);
                got = f;
                if set.is_ok() {
                    break;
                }
            }
            set?;
            if got != fps {
                info!("{name}: {fps}fps를 받지 않아 {got}fps로 엶");
            }
            let fps = got;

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
            Self::start(mft, api, mgr, name, ot, fps, shut, &LEFT)
        }
    }

    /// 형식(ours)을 정해 둔 인코더를 전용 스레드에서 돌리기 시작한다. left: 스레드를 두고 가면 여기에 센다
    #[allow(clippy::too_many_arguments)]
    fn start(mft: IMFTransform, api: ICodecAPI, mgr: IMFDXGIDeviceManager, name: String, ours: IMFMediaType, fps: u32,
             shut: Option<Shut>, left: &'static AtomicUsize) -> Result<Encoder> {
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let (tx, in_rx) = sync_channel::<Input>(2);
            let (out_tx, rx) = sync_channel::<Packet>(64);
            let events: IMFMediaEventGenerator = mft.cast()?;
            let gate = Arc::new(Gate::new(shut));
            let (tail, end) = Tail::new(left);
            let fail = Arc::new(Mutex::new(None));
            let (gate_t, fail_t, name_t) = (gate.clone(), fail.clone(), name.clone());
            // COM 개체를 스레드로 넘기기 (MTA, 하드웨어 MFT는 아무 스레드에서나 불러도 됨)
            let raw = (
                mft.into_raw() as usize,
                events.into_raw() as usize,
                api.into_raw() as usize,
                mgr.into_raw() as usize,
                ours.into_raw() as usize,
            );
            let thread = std::thread::Builder::new()
                .name("encoder".into())
                .spawn(move || {
                    let _end = end; // 맨 나중에 버려진다 = 인코더까지 다 놓은 뒤에 '끝남'
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let mft = IMFTransform::from_raw(raw.0 as *mut _);
                    let events = IMFMediaEventGenerator::from_raw(raw.1 as *mut _);
                    let api = ICodecAPI::from_raw(raw.2 as *mut _);
                    let _mgr = IMFDXGIDeviceManager::from_raw(raw.3 as *mut _);
                    let ours = IMFMediaType::from_raw(raw.4 as *mut _);
                    let out = out_tx.clone(); // 이유를 적은 뒤에 출력 통로가 닫히게
                    if let Err(e) = run(&mft, &events, &api, &ours, &gate_t, in_rx, out_tx, fps) {
                        if !gate_t.leaving() {
                            warn!("인코더 스레드 끝 ({name_t}): {e}");
                            *lock(&fail_t) = Some(e.to_string());
                        }
                    }
                    drop(out);
                    gate_t.finish(&mft);
                })
                .expect("encoder thread");
            drop(thread); // 끝나는 것은 tail로 안다
            Ok(Encoder { tx: Some(tx), rx, name, fps, tail, gate, fail, made: false, next_rate: std::cell::Cell::new(0) })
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

    /// 한 장 넣고 그 패킷을 기다린다 → (데이터, 키 프레임). 오류가 나면 이 인코더는 버려야 한다
    pub fn encode(&mut self, tex: &ID3D11Texture2D, key: bool) -> std::result::Result<(Vec<u8>, bool), String> {
        let wait = if self.made { NEXT_WAIT } else { FIRST_WAIT };
        let r = if self.submit(tex.clone(), key, 0) { self.rx.recv_timeout(wait) } else { Err(RecvTimeoutError::Disconnected) };
        match r {
            Ok(p) => {
                self.made = true;
                Ok((p.data, p.key))
            }
            Err(RecvTimeoutError::Timeout) => Err(format!("인코더 응답 없음 ({}ms)", wait.as_millis())),
            Err(_) => Err(lock(&self.fail).clone().unwrap_or_else(|| "인코더가 멈춤".into())),
        }
    }
}

impl Drop for Encoder {
    /// 정해진 시간 안에 반드시 돌아온다. 예전에는 스레드가 끝나기를 끝없이 기다려서, 인코더가 이벤트를 더 보내지 않으면
    /// 영상 스레드와 접속까지 영원히 묶였다
    fn drop(&mut self) {
        // 통로를 닫으면 스레드가 다음 입력 요청이나 출력에서 스스로 끝나고, 끝나면서 인코더를 닫는다
        self.tx = None;
        self.rx = sync_channel(1).1;
        if self.tail.wait(END_WAIT) {
            return;
        }
        // 오지 않을 이벤트를 기다리는 중 → 밖에서 닫으면 깨어난다. 닫는 것도 드라이버가 붙들 수 있어서 다른 스레드에서
        let end = Instant::now() + SHUT_WAIT;
        let rest = || end.saturating_duration_since(Instant::now());
        let closed = self.gate.close(end);
        let helper = closed.flatten().map(|shut| {
            let (t, e) = Tail::new(self.tail.0.count);
            let _ = std::thread::Builder::new().name("encoder-shut".into()).spawn(move || {
                let _e = e;
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                drop(shut);
            });
            t
        });
        let mut gone = self.tail.wait(rest()) || !self.tail.leave();
        if let Some(h) = helper {
            gone &= h.wait(rest()) || !h.leave();
        }
        if gone {
            info!("멈춘 인코더를 강제로 닫음 ({})", self.name);
        } else {
            let n = self.tail.0.count.load(Ordering::SeqCst);
            warn!("인코더가 드라이버 안에서 멈춰 그대로 두고 감 ({}) — 두고 간 인코더 스레드 {n}개", self.name);
        }
    }
}

/// 인코더를 돌린다. 인코더를 부르는 것은 모두 문(gate) 안에서, 기다리는 것(이벤트·입력·출력 통로)은 문밖에서
#[allow(clippy::too_many_arguments)]
fn run(mft: &IMFTransform, events: &IMFMediaEventGenerator, api: &ICodecAPI, ours: &IMFMediaType, gate: &Gate,
       in_rx: Receiver<Input>, out_tx: SyncSender<Packet>, fps: u32) -> Result<()> {
    let mut provides = {
        let Some(_in) = gate.enter() else { return Ok(()) };
        provides_samples(mft)?
    };
    let mut rate = unsafe { ours.GetUINT32(&MF_MT_AVG_BITRATE) }.unwrap_or(0);
    let mut changes = 0u32;
    let mut pending: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut ts: i64 = 0;
    let dur = 10_000_000 / fps as i64;
    loop {
        // 두고 간 뒤에 드라이버에서 돌아왔으면 닫아 줄 쪽이 없다 → 이벤트를 기다리지 않고 스스로 닫으러 간다
        if gate.leaving() {
            return Ok(());
        }
        let ev = unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        let kind = unsafe { ev.GetType()? };
        // 오류 알림이면 시간이 다 되기를 기다리지 않고 바로 끝낸다
        unsafe { ev.GetStatus()? }.ok()?;
        if kind == MEError.0 as u32 {
            return Err(Error::new(E_FAIL, "인코더가 오류를 알림"));
        }
        if kind == METransformNeedInput.0 as u32 {
            let Ok(inp) = in_rx.recv() else { return Ok(()) };
            let Some(_in) = gate.enter() else { return Ok(()) };
            unsafe {
                if inp.rate > 0 {
                    rate = inp.rate;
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
            let Some(_in) = gate.enter() else { return Ok(()) };
            let (data, key) = unsafe {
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
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // 다시 정해 줘야 '출력 있음'이 새로 온다 (인텔 H.264: 첫 출력 때 한 번)
                        changes += 1;
                        if changes > MAX_CHANGES {
                            return Err(e);
                        }
                        renegotiate(mft, ours, rate)?;
                        provides = provides_samples(mft)?;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                changes = 0;
                let Some(sample) = sample else { continue };
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut p: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p, len as usize).to_vec();
                buf.Unlock()?;
                (data, sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0)
            };
            drop(_in);
            let (submitted, tag) = pending.pop_front().unwrap_or((Instant::now(), 0));
            if out_tx.send(Packet { data, key, submitted, done: Instant::now(), tag }).is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetThreadTimes, SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
    };

    /// 두고 간 스레드를 일이 난 횟수로: 여러 모니터가 함께 멈춘 것만 한 번
    #[test]
    fn monitors_that_hang_together_count_once() {
        let (t, ms) = (Instant::now(), Duration::from_millis);
        let o = |card, mon| Some(Owner { card, mon });
        let n = |v: &[(Option<Owner>, u64)]| group(v.iter().map(|&(o, at)| (o, t + ms(at))));
        assert_eq!(n(&[]), 0);
        assert_eq!(n(&[(o(1, 1), 0), (o(1, 2), 300), (o(1, 3), 3000)]), 1);
        assert_eq!(n(&[(o(1, 1), 0), (o(1, 2), 3001)]), 2); // 3초가 지난 것은 다른 일
        assert_eq!(n(&[(o(1, 1), 0), (o(2, 2), 100)]), 2); // 다른 카드
        assert_eq!(n(&[(o(1, 1), 0), (o(1, 1), 100)]), 2); // 같은 모니터가 또 멈춘 것은 봐주지 않는다
        assert_eq!(n(&[(o(1, 1), 0), (o(1, 2), 100), (o(1, 1), 200), (o(1, 2), 300)]), 2);
        // 3초는 처음 것부터 잰다 (조금씩 이어져도 끝없이 한 번으로 세지 않게)
        assert_eq!(n(&[(o(1, 1), 0), (o(1, 2), 2700), (o(1, 3), 5400)]), 2);
        // 임자가 없으면 (한 대만 보낼 때, 캡처를 놓는 스레드) 예전처럼 하나하나
        assert_eq!(n(&[(None, 0), (None, 0), (o(1, 1), 0), (None, 1)]), 4);
    }

    #[test]
    fn left_threads_are_forgotten_when_they_end() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (a, a_end) = Tail::new(&LEFT);
        let (b, b_end) = Tail::new(&LEFT);
        let (c, c_end) = Tail::new(&LEFT);
        // 이 스레드의 임자로 센다 (인코더를 버리는 영상 스레드)
        own(Some(Owner { card: 77, mon: 1 }));
        assert!(a.leave() && a.leave()); // 두 번 불러도 한 번
        own(None);
        assert!(b.leave_as(Some(Owner { card: 77, mon: 2 })) && c.leave());
        let of = || {
            let g = lock(&GONE);
            group(g.iter().filter(|x| std::ptr::eq(x.1, &LEFT)).map(|x| (x.2, x.3)))
        };
        assert_eq!((LEFT.load(Ordering::SeqCst), of()), (3, 2));
        drop(a_end);
        assert_eq!((LEFT.load(Ordering::SeqCst), of()), (2, 2));
        drop((b_end, c_end));
        assert_eq!((LEFT.load(Ordering::SeqCst), of()), (0, 0));
        // 끝난 것은 두고 간 것이 아니다
        let (d, d_end) = Tail::new(&LEFT);
        drop(d_end);
        assert!(!d.leave() && of() == 0);
    }

    /// 가짜 비동기 인코더: 넣은 순서대로 1바이트짜리 패킷을 내놓는다
    #[implement(IMFTransform, IMFMediaEventGenerator, IMFShutdown)]
    struct Fake {
        q: IMFMediaEventQueue,
        how: How,
        seen: Arc<Seen>,
        changed: AtomicBool,
    }

    /// 가짜 인코더가 겪은 일
    #[derive(Default)]
    struct Seen {
        /// 넣은 수, 나온 수
        n: [AtomicU32; 2],
        /// 받은 출력 형식마다 (비트레이트, fps, 프로필, 밝기 범위, 원색)
        types: Mutex<Vec<[Option<u64>; 5]>>,
        /// 닫은 횟수, 지금 인코더 안에 있는 호출 수, 규칙을 어긴 횟수 (부르는 중에 닫음, 닫은 뒤에 부름)
        shut: AtomicU32,
        inside: AtomicU32,
        bad: AtomicU32,
        /// 인코더 스레드가 이벤트를 기다리기 시작함, Held를 풀어 줌
        ready: AtomicBool,
        free: AtomicBool,
        /// 밖에서 닫는 스레드가 만들어진 뒤 닫기를 부를 때까지 걸린 시간
        late: Mutex<Duration>,
    }

    /// 살아 있는 동안 이 스레드가 바쁜 PC에서도 제때 깨어나게 한다 (거의 기다리기만 하는 곳에만 쓴다)
    struct OnTime;

    fn on_time() -> OnTime {
        priority(THREAD_PRIORITY_TIME_CRITICAL);
        OnTime
    }

    impl Drop for OnTime {
        fn drop(&mut self) {
            priority(THREAD_PRIORITY_NORMAL);
        }
    }

    fn priority(p: THREAD_PRIORITY) {
        unsafe { SetThreadPriority(GetCurrentThread(), p) }.unwrap();
    }

    /// 인코더를 돌리거나 닫는 스레드면 끝까지 제때 깨어나게
    fn encoder_on_time() {
        if matches!(std::thread::current().name(), Some("encoder" | "encoder-shut")) {
            std::mem::forget(on_time());
        }
    }

    /// 이 스레드가 만들어진 지 얼마나 됐는지
    fn age() -> Duration {
        let mut t = [FILETIME::default(); 4];
        let [born, exit, kernel, user] = &mut t;
        unsafe { GetThreadTimes(GetCurrentThread(), born, exit, kernel, user) }.unwrap();
        let born = ((born.dwHighDateTime as u64) << 32 | born.dwLowDateTime as u64) - 116_444_736_000_000_000; // 1970년부터, 100ns
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        now.saturating_sub(Duration::from_nanos(born * 100))
    }

    /// 인코더를 부르는 동안 (GetEvent 말고)
    struct Call<'a>(&'a Seen);

    impl Seen {
        fn call(&self) -> Call<'_> {
            self.inside.fetch_add(1, Ordering::SeqCst);
            if self.shut.load(Ordering::SeqCst) > 0 {
                self.bad.fetch_add(1, Ordering::SeqCst);
            }
            Call(self)
        }

        /// (닫은 횟수, 규칙을 어긴 횟수)
        fn closing(&self) -> (u32, u32) {
            (self.shut.load(Ordering::SeqCst), self.bad.load(Ordering::SeqCst))
        }
    }

    impl Drop for Call<'_> {
        fn drop(&mut self) {
            self.0.inside.fetch_sub(1, Ordering::SeqCst);
        }
    }

    const OURS: [Option<u64>; 5] = [Some(5_000_000), Some((60 << 32) | 1), Some(100), Some(2), Some(2)];
    const THEIRS: [Option<u64>; 5] = [Some(1_000_000), Some((30 << 32) | 1), Some(77), Some(1), None];
    const KEYS: [GUID; 5] =
        [MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_MPEG2_PROFILE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES];

    fn type_of(sub: GUID, v: [Option<u64>; 5]) -> IMFMediaType {
        unsafe {
            let t = MFCreateMediaType().unwrap();
            t.SetGUID(&MF_MT_SUBTYPE, &sub).unwrap();
            for (k, v) in KEYS.iter().zip(v) {
                match v {
                    Some(v) if *k == MF_MT_FRAME_RATE => t.SetUINT64(k, v).unwrap(),
                    Some(v) => t.SetUINT32(k, v as u32).unwrap(),
                    None => {}
                }
            }
            t
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum How {
        /// 인텔 H.264처럼: 첫 출력 때 형식을 다시 정하라고 하고, 정할 때까지 이벤트를 보내지 않는다
        Change,
        /// 형식을 정해 줘도 계속 바뀌었다고만 한다
        ChangeForever,
        /// Change와 같지만 인코더가 내놓은 형식 그대로가 아니면 거절한다
        Picky,
        /// 입력을 받은 뒤 아무것도 보내지 않는다 (닫으면 깨어남)
        Silent,
        /// 입력을 받은 뒤 오류를 알린다
        Error,
        /// 시작하라고 하면 오류를 낸다
        NoStart,
        /// 입력을 받다가 드라이버 안에서 이만큼(ms) 멈춘다 (그동안은 닫아도 안 깨어남)
        Stuck(u64),
        /// Stuck과 같지만 풀어 줄 때까지 (Seen::free)
        Held,
    }

    impl Fake {
        fn event(&self, t: MF_EVENT_TYPE) {
            let st = if t == MEError { E_ABORT } else { S_OK };
            unsafe {
                let e = MFCreateMediaEvent(t.0 as u32, &GUID::zeroed(), st, None).unwrap();
                let _ = self.q.QueueEvent(&e);
            }
        }
    }

    fn no<T>() -> Result<T> {
        Err(E_NOTIMPL.into())
    }

    #[allow(non_snake_case)]
    impl IMFTransform_Impl for Fake_Impl {
        fn GetStreamLimits(&self, _: *mut u32, _: *mut u32, _: *mut u32, _: *mut u32) -> Result<()> { no() }
        fn GetStreamCount(&self, _: *mut u32, _: *mut u32) -> Result<()> { no() }
        fn GetStreamIDs(&self, _: u32, _: *mut u32, _: u32, _: *mut u32) -> Result<()> { no() }
        fn GetInputStreamInfo(&self, _: u32, _: *mut MFT_INPUT_STREAM_INFO) -> Result<()> { no() }
        fn GetOutputStreamInfo(&self, _: u32) -> Result<MFT_OUTPUT_STREAM_INFO> {
            encoder_on_time(); // 인코더 스레드가 가장 먼저 부르는 것
            Ok(MFT_OUTPUT_STREAM_INFO { dwFlags: MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32, cbSize: 0, cbAlignment: 0 })
        }
        fn GetAttributes(&self) -> Result<IMFAttributes> { no() }
        fn GetInputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> { no() }
        fn GetOutputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> { no() }
        fn DeleteInputStream(&self, _: u32) -> Result<()> { no() }
        fn AddInputStreams(&self, _: u32, _: *const u32) -> Result<()> { no() }
        fn GetInputAvailableType(&self, _: u32, _: u32) -> Result<IMFMediaType> { no() }
        fn GetOutputAvailableType(&self, _: u32, i: u32) -> Result<IMFMediaType> {
            let _c = self.seen.call();
            // 0번은 코덱이 안 적힌 것, 1번은 다른 코덱: 코덱이 맞는 것을 골라야 한다
            match i {
                0 => unsafe { MFCreateMediaType() },
                1 => Ok(type_of(MFVideoFormat_HEVC, OURS)),
                2 => Ok(type_of(MFVideoFormat_H264, THEIRS)),
                _ => Err(MF_E_NO_MORE_TYPES.into()),
            }
        }
        fn SetInputType(&self, _: u32, _: Ref<IMFMediaType>, _: u32) -> Result<()> { no() }
        fn SetOutputType(&self, _: u32, t: Ref<IMFMediaType>, _: u32) -> Result<()> {
            let _c = self.seen.call();
            let t = t.ok()?;
            assert_eq!(unsafe { t.GetGUID(&MF_MT_SUBTYPE)? }, MFVideoFormat_H264);
            let v = KEYS.map(|k| value_of(t, &k));
            if self.how == How::Picky && v != THEIRS {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            self.seen.types.lock().unwrap().push(v);
            self.changed.store(self.how != How::ChangeForever, Ordering::SeqCst);
            self.event(METransformHaveOutput);
            Ok(())
        }
        fn GetInputCurrentType(&self, _: u32) -> Result<IMFMediaType> { no() }
        fn GetOutputCurrentType(&self, _: u32) -> Result<IMFMediaType> { no() }
        fn GetInputStatus(&self, _: u32) -> Result<u32> { no() }
        fn GetOutputStatus(&self) -> Result<u32> { no() }
        fn SetOutputBounds(&self, _: i64, _: i64) -> Result<()> { no() }
        fn ProcessEvent(&self, _: u32, _: Ref<IMFMediaEvent>) -> Result<()> { no() }
        fn ProcessMessage(&self, m: MFT_MESSAGE_TYPE, _: usize) -> Result<()> {
            let _c = self.seen.call();
            if m == MFT_MESSAGE_NOTIFY_START_OF_STREAM {
                if self.how == How::NoStart {
                    return Err(E_FAIL.into());
                }
                self.event(METransformNeedInput);
            }
            Ok(())
        }
        fn ProcessInput(&self, _: u32, _: Ref<IMFSample>, _: u32) -> Result<()> {
            let _c = self.seen.call();
            self.seen.n[0].fetch_add(1, Ordering::SeqCst);
            match self.how {
                How::Change | How::ChangeForever | How::Picky => self.event(METransformHaveOutput),
                How::Silent | How::NoStart => {}
                How::Error => self.event(MEError),
                How::Stuck(ms) => std::thread::sleep(Duration::from_millis(ms)),
                How::Held => {
                    let t = Instant::now();
                    while !self.seen.free.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(30) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            Ok(())
        }
        fn ProcessOutput(&self, _: u32, _: u32, out: *mut MFT_OUTPUT_DATA_BUFFER, _: *mut u32) -> Result<()> {
            let _c = self.seen.call();
            if !self.changed.load(Ordering::SeqCst) {
                return Err(MF_E_TRANSFORM_STREAM_CHANGE.into()); // 이벤트는 SetOutputType 뒤에야 다시 온다
            }
            let i = self.seen.n[1].fetch_add(1, Ordering::SeqCst);
            unsafe {
                let b = MFCreateMemoryBuffer(1)?;
                let mut p = std::ptr::null_mut();
                b.Lock(&mut p, None, None)?;
                *p = i as u8;
                b.Unlock()?;
                b.SetCurrentLength(1)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&b)?;
                s.SetUINT32(&MFSampleExtension_CleanPoint, (i == 0) as u32)?;
                (*out).pSample = ManuallyDrop::new(Some(s));
            }
            self.event(METransformNeedInput);
            Ok(())
        }
    }

    #[allow(non_snake_case)]
    impl IMFMediaEventGenerator_Impl for Fake_Impl {
        fn GetEvent(&self, f: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
            self.seen.ready.store(true, Ordering::SeqCst);
            unsafe { self.q.GetEvent(f.0) }
        }
        fn BeginGetEvent(&self, _: Ref<IMFAsyncCallback>, _: Ref<IUnknown>) -> Result<()> { no() }
        fn EndGetEvent(&self, _: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> { no() }
        fn QueueEvent(&self, _: u32, _: *const GUID, _: HRESULT, _: *const StructuredStorage::PROPVARIANT) -> Result<()> { no() }
    }

    #[allow(non_snake_case)]
    impl IMFShutdown_Impl for Fake_Impl {
        fn Shutdown(&self) -> Result<()> {
            *self.seen.late.lock().unwrap() = age();
            encoder_on_time();
            if self.seen.inside.load(Ordering::SeqCst) > 0 {
                self.seen.bad.fetch_add(1, Ordering::SeqCst);
            }
            self.seen.shut.fetch_add(1, Ordering::SeqCst);
            unsafe { self.q.Shutdown() }
        }
        fn GetShutdownStatus(&self) -> Result<MFSHUTDOWN_STATUS> { no() }
    }

    /// 가짜 인코더와, 넣을 텍스처 (그래픽카드 없이 도는 WARP 장치). left: 두고 간 스레드를 셀 곳 (시험마다 따로)
    fn try_fake(how: How, left: &'static AtomicUsize) -> (Result<Encoder>, ID3D11Texture2D, Arc<Seen>) {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).unwrap();
            let mut dev = None;
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None,
                              D3D11_SDK_VERSION, Some(&mut dev), None, None).unwrap();
            let tex = crate::capture::frame_texture(&dev.unwrap(), 64, 64).unwrap();
            let seen: Arc<Seen> = Default::default();
            let mft: IMFTransform =
                Fake { q: MFCreateEventQueue().unwrap(), how, seen: seen.clone(), changed: AtomicBool::new(false) }.into();
            // 비트레이트 등을 받는 쪽은 Windows에 있는 인코더의 것을 빌린다
            let sw: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER).unwrap();
            let (mut token, mut mgr) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).unwrap();
            let shut = Some(Shut(mft.cast().unwrap()));
            let ours = type_of(MFVideoFormat_H264, OURS);
            (Encoder::start(mft, sw.cast().unwrap(), mgr.unwrap(), "가짜".into(), ours, 60, shut, left), tex, seen)
        }
    }

    fn fake(how: How, left: &'static AtomicUsize) -> (Encoder, ID3D11Texture2D, Arc<Seen>) {
        let (e, tex, seen) = try_fake(how, left);
        // 인코더 스레드가 돌기 시작한 다음부터 (바쁜 PC에서는 새 스레드가 처음 도는 데 1초 넘게 걸리기도 한다)
        let t = Instant::now();
        while !seen.ready.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(1));
        }
        (e.unwrap(), tex, seen)
    }

    #[test]
    fn answers_stream_change() {
        // 예전: 형식을 다시 정하지 않고 다음 이벤트를 기다려서, 인텔 H.264는 한 장도 나오지 않았다
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Change, &LEFT);
        for i in 0..5u8 {
            let (data, key) = e.encode(&tex, i == 0).unwrap();
            assert_eq!((data, key), (vec![i], i == 0));
        }
        // 형식은 한 번만 다시 정하고, 인코더가 바꿔 놓은 값은 처음 정한 대로
        assert_eq!(*seen.types.lock().unwrap(), [OURS]);
        assert_eq!(seen.closing(), (0, 0));
        let t = Instant::now();
        drop(e);
        assert!(t.elapsed() < Duration::from_millis(200), "멀쩡한 인코더는 바로 닫힌다: {:?}", t.elapsed());
        // 예전: 스스로 끝난 인코더는 닫지(Shutdown) 않고 놓기만 했다
        assert_eq!((seen.closing(), LEFT.load(Ordering::SeqCst)), ((1, 0), 0));
    }

    #[test]
    fn new_type_has_the_latest_bitrate() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Change, &LEFT);
        e.set_bitrate(3_000_000);
        e.encode(&tex, true).unwrap();
        assert_eq!(seen.types.lock().unwrap()[0][0], Some(3_000_000));
    }

    #[test]
    fn refused_values_fall_back_to_the_encoders_own_type() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Picky, &LEFT);
        assert_eq!(e.encode(&tex, true).unwrap().0, [0]);
        assert_eq!(*seen.types.lock().unwrap(), [THEIRS]);
    }

    #[test]
    fn endless_stream_change_is_an_error() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::ChangeForever, &LEFT);
        let t = Instant::now();
        let err = e.encode(&tex, true).unwrap_err();
        assert!(!err.contains("응답 없음"), "{err}"); // 시간이 다 되기 전에 이유와 함께 끝난다
        assert!(t.elapsed() < FIRST_WAIT);
        assert_eq!(seen.types.lock().unwrap().len(), MAX_CHANGES as usize);
        drop(e);
        assert_eq!(seen.closing(), (1, 0));
    }

    #[test]
    fn error_event_ends_at_once() {
        // 예전: 오류 알림을 못 본 척하고 시간이 다 될 때까지(1초) 기다렸다
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Error, &LEFT);
        let _on = on_time();
        let t = Instant::now();
        let err = e.encode(&tex, true).unwrap_err();
        assert!(!err.contains("응답 없음") && t.elapsed() < Duration::from_millis(500), "{err} {:?}", t.elapsed());
        drop(e);
        assert_eq!(seen.closing(), (1, 0));
    }

    #[test]
    fn encoder_that_does_not_start_is_closed_too() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (e, _, seen) = try_fake(How::NoStart, &LEFT);
        assert!(e.is_err());
        assert_eq!(seen.closing(), (1, 0));
    }

    #[test]
    fn silent_encoder_is_reported_and_dropped() {
        // 예전: 버릴 때 인코더 스레드를 끝없이 기다려서 영상 스레드와 접속이 같이 묶였다
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Silent, &LEFT);
        let _on = on_time();
        let t = Instant::now();
        assert!(e.encode(&tex, true).unwrap_err().contains("응답 없음"));
        assert!(t.elapsed() >= FIRST_WAIT);
        let t = Instant::now();
        drop(e);
        let t = t.elapsed();
        let now = || (seen.closing(), LEFT.load(Ordering::SeqCst));
        let back = now();
        // 닫는 스레드는 버릴 때 새로 만든다. 만들어진 뒤 처음 돌기까지는 PC가 바쁜 만큼 걸리므로 그 시간은 뺀다
        let from = Instant::now();
        while now() != ((1, 0), 0) && from.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let late = *seen.late.lock().unwrap();
        assert_eq!(now(), ((1, 0), 0));
        assert!(t.saturating_sub(late) < END_WAIT + Duration::from_millis(300), "닫으면 깨어난다: {t:?} (닫는 스레드가 늦게 돈 것 {late:?})");
        // 돌아왔을 때 이미 다 닫혀 있다. 닫는 스레드가 SHUT_WAIT 가까이 못 돌았을 때만 두고 간 것으로 세었다가 도로 뺀다
        assert!(back == now() || late > SHUT_WAIT - Duration::from_millis(100), "{back:?} {late:?}");
    }

    #[test]
    fn slow_driver_is_not_closed_while_it_works() {
        // 예전: 드라이버가 입력을 받는 중에도 밖에서 닫아서, 닫기와 ProcessInput이 겹칠 수 있었다
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Stuck(1700), &LEFT);
        let _on = on_time();
        assert!(e.encode(&tex, true).is_err()); // 1초
        let t = Instant::now();
        drop(e); // 0.7초 뒤 드라이버가 돌아오면 그 스레드가 스스로 닫는다
        assert!(t.elapsed() > Duration::from_millis(500) && t.elapsed() < END_WAIT + SHUT_WAIT, "{:?}", t.elapsed());
        assert_eq!((seen.closing(), LEFT.load(Ordering::SeqCst)), ((1, 0), 0));
    }

    #[test]
    fn stuck_driver_does_not_block_drop() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let (mut e, tex, seen) = fake(How::Held, &LEFT);
        let _on = on_time();
        assert!(e.encode(&tex, true).is_err());
        let t = Instant::now();
        drop(e);
        assert!(t.elapsed() < END_WAIT + SHUT_WAIT + Duration::from_millis(500), "{:?}", t.elapsed());
        // 드라이버 안에 있는 동안은 닫지 않고 두고 간 것으로 센다
        assert_eq!((seen.closing(), LEFT.load(Ordering::SeqCst)), ((0, 0), 1));
        // 나중에라도 돌아오면 그때 한 번 닫고, 센 것도 도로 뺀다
        seen.free.store(true, Ordering::SeqCst);
        let t = Instant::now();
        while LEFT.load(Ordering::SeqCst) > 0 && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!((seen.closing(), LEFT.load(Ordering::SeqCst)), ((1, 0), 0));
    }

    #[test]
    fn fps_goes_down_only() {
        assert_eq!(fps_tries(240), [240, 120, 60]);
        assert_eq!(fps_tries(120), [120, 60]);
        assert_eq!(fps_tries(60), [60]);
        assert_eq!(fps_tries(30), [30]);
        assert_eq!(fps_tries(0), [1]);
    }
}
