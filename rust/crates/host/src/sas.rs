//! 원격 Ctrl+Alt+Del(SAS) 지원 — Windows `sas.dll`의 `SendSAS(FALSE)` 동적 호출과
//! `SoftwareSASGeneration` 정책 읽기·켜기·원래 값 복원, 연속 호출 제한.
//!
//! - 레지스트리 변경 규칙은 저장소와 분리된 순수 함수(`plan_enable`, `plan_restore`)로 둔다.
//! - 켜기 순서는 기록 저장(sync_all) → 정책 쓰기 → enabled=true 저장이며, `SAS_LOCK`으로 직렬화한다.
//! - 시험에서는 가짜 저장소(`MemStore`)만 쓰고, 실제 HKLM 수정이나 `SendSAS` 호출은 하지 않는다.
//! - 정책 값 비트: bit 0(1)=서비스 허용, bit 1(2)=접근성 앱 허용, 3=둘 다.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use viewer::lang::Lang;

use crate::config::{ConfigError, Recovered, SasCfg};

pub const POLICY_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
pub const POLICY_VALUE: &str = "SoftwareSASGeneration";
/// 서비스(LocalSystem)에 의한 SendSAS(FALSE) 허용 비트
pub const SERVICE_BIT: u32 = 1;
/// 연속 전송 최소 간격
pub const MIN_GAP: Duration = Duration::from_secs(3);
/// 횟수 제한 시간 창
pub const WINDOW: Duration = Duration::from_secs(60);
/// 시간 창 안 최대 전송 횟수
pub const MAX_PER_WINDOW: usize = 5;
/// `LoadLibraryExW` 검색 범위를 System32로 제한 (실행 파일 옆 폴더 하이재킹 방지)
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

/// 정책 읽기·기록 저장·정책 쓰기·복원을 하나로 묶는 잠금 (`SAS_LOCK` → `CONFIG_LOCK` 순서 고정)
static SAS_LOCK: Mutex<()> = Mutex::new(());

fn sas_lock() -> std::sync::MutexGuard<'static, ()> {
    SAS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 일시적 파일 잠금을 고려해 `save_sas`를 최대 3회 시도한다
fn save_sas_retry(dir: &Path, cfg: &SasCfg) -> Result<Option<Recovered>, ConfigError> {
    let mut last = Ok(None);
    for delay_ms in [0u64, 20, 40] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match crate::config::save_sas(dir, cfg) {
            Ok(r) => return Ok(r),
            Err(e) => last = Err(e),
        }
    }
    last
}

/// 설정과, 되돌리기 기록을 알 수 없게 됐는지. 파일이나 기록이 깨졌으면 기록 없이 진행하되(설정을 못 바꾸는 채로
/// 갇히지 않게) 정책 값은 추측해서 바꾸지 않는다. 파일을 못 읽은 것은 다시 읽으면 될 수 있으므로 오류로 멈춘다.
fn read_cfg(dir: &Path) -> Result<(SasCfg, bool), ConfigError> {
    match crate::config::try_sas(dir) {
        Ok(c) => Ok((c, false)),
        Err(e) if e.sas_record_lost() => {
            warn!("{e}");
            Ok((SasCfg::default(), true))
        }
        Err(e) => Err(e),
    }
}

/// 들락이 정책 값을 바꿨을 때 되돌리기 위해 저장하는 기록
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SasBackup {
    /// 바꾸기 전 원래 값 (`None`이면 값이 없었음)
    pub prev: Option<u32>,
    /// 들락이 써 넣은 값 (그사이 외부나 그룹 정책이 바꿨는지 비교하는 기준)
    pub applied: u32,
}

impl SasBackup {
    pub fn to_json(&self) -> Value {
        json!({ "prev": self.prev, "applied": self.applied })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let applied = u32::try_from(v["applied"].as_u64()?).ok()?;
        let prev = match &v["prev"] {
            Value::Null => None,
            p => Some(u32::try_from(p.as_u64()?).ok()?),
        };
        Some(Self { prev, applied })
    }
}

/// 정책 저장소에 할 동작
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegOp {
    None,
    Set(u32),
    Delete,
}

/// 정책 켜기 계산 결과
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnablePlan {
    pub op: RegOp,
    pub backup: Option<SasBackup>,
    pub final_value: Option<u32>,
}

/// 복원 결과 이유
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreReason {
    /// 들락이 바꾼 기록이 없음
    NoBackup,
    /// 원래 숫자 값으로 되돌림
    Restored,
    /// 원래 값이 없었으므로 지움
    Deleted,
    /// 그사이 다른 프로그램이나 그룹 정책이 값을 바꿔서 건드리지 않음
    SkippedExternalChange { expected: u32, actual: Option<u32> },
    /// 설정 파일이 깨져 원래 값을 알 수 없고 지금 정책은 허용 상태라, 추측하지 않고 그대로 둠
    RecordLost { actual: Option<u32> },
}

/// 정책 되돌리기 계산 결과
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestorePlan {
    pub op: RegOp,
    pub clear_backup: bool,
    pub reason: RestoreReason,
}

/// 서비스 시작 시 기록 정리 결과
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Clean,
    /// 현재 정책 값이 기록된 `applied`와 달라 옛 기록을 지움
    ClearedStaleBackup { expected: u32, actual: Option<u32> },
    /// 켜기 도중(정책 쓰기 후 `enabled=true` 저장 전) 중단되어 원래 값으로 되돌림
    RolledBackIncompleteEnable(RestoreReason),
}

/// 보기 쪽에 알리는 원격 Ctrl+Alt+Del 사용 가능 상태 (`auth_ok.cad`, `cad_status.cad`, `cad_result.cad`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadCode {
    /// 지금 요청할 수 있음
    Ok,
    /// 호스팅 탭의 '원격 Ctrl+Alt+Del 허용' 스위치가 꺼져 있음
    Off,
    /// 스위치는 켜져 있으나 Windows 보안 정책(SoftwareSASGeneration)이 막고 있음
    NoPolicy,
    /// 설치된 서비스가 아님(일반 권한 호스팅, 임시 서비스, 서비스 미응답 등)
    NoService,
    /// 이 PC의 System32에 sas.dll 또는 SendSAS 심볼이 없음
    NoDll,
    /// 아직 확인하지 못함 (서비스의 답을 기다리는 중이거나 제때 답하지 않음). 요청해 볼 수 있고, 그때 다시 확인한다
    Unknown,
}

impl CadCode {
    pub fn as_str(self) -> &'static str {
        match self {
            CadCode::Ok => "ok",
            CadCode::Off => "off",
            CadCode::NoPolicy => "no_policy",
            CadCode::NoService => "no_service",
            CadCode::NoDll => "no_dll",
            CadCode::Unknown => "unknown",
        }
    }

    pub fn from_error_code(s: &str) -> Option<Self> {
        match s {
            "off" => Some(CadCode::Off),
            "no_policy" => Some(CadCode::NoPolicy),
            "no_service" => Some(CadCode::NoService),
            "no_dll" => Some(CadCode::NoDll),
            _ => None,
        }
    }
}

/// 원격 Ctrl+Alt+Del 상태 + Windows Home 여부
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CadState {
    pub code: CadCode,
    pub home: bool,
}

impl CadState {
    pub fn deny_message(self, lang: Lang) -> String {
        match self.code {
            CadCode::Ok => String::new(),
            CadCode::Off => lang
                .pick(
                    "원격 PC의 '원격 Ctrl+Alt+Del 허용' 설정이 꺼져 있습니다.",
                    "Remote Ctrl+Alt+Del is turned off on the remote PC.",
                )
                .to_string(),
            CadCode::NoPolicy => lang
                .pick(
                    "원격 PC의 Windows 보안 정책(SoftwareSASGeneration)이 서비스의 Ctrl+Alt+Del 요청을 막고 있습니다.",
                    "Windows policy (SoftwareSASGeneration) on the remote PC blocks service Ctrl+Alt+Del requests.",
                )
                .to_string(),
            CadCode::NoService => lang
                .pick(
                    "설치된 호스트 서비스가 실행 중이 아니거나 임시 호스팅이라 Ctrl+Alt+Del을 보낼 수 없습니다.",
                    "Ctrl+Alt+Del requires an installed host service (not portable or temporary hosting).",
                )
                .to_string(),
            CadCode::NoDll => lang
                .pick(
                    "원격 PC에서 Windows sas.dll(SendSAS)을 찾을 수 없습니다.",
                    "Windows sas.dll (SendSAS) was not found on the remote PC.",
                )
                .to_string(),
            CadCode::Unknown => lang
                .pick(
                    "원격 PC의 호스트 서비스가 제때 답하지 않아 Ctrl+Alt+Del을 보내지 않았습니다. 잠시 뒤 다시 시도하세요.",
                    "The host service on the remote PC didn't respond in time, so Ctrl+Alt+Del was not sent. Try again in a moment.",
                )
                .to_string(),
        }
    }

    pub fn requested_message(self, lang: Lang) -> String {
        if self.home {
            lang.pick(
                "원격 PC에 Ctrl+Alt+Del을 요청했습니다 (Windows Home에서는 동작하지 않을 수 있습니다).",
                "Requested Ctrl+Alt+Del on the remote PC (may not work on Windows Home).",
            )
            .to_string()
        } else {
            lang.pick(
                "원격 PC에 Ctrl+Alt+Del을 요청했습니다.",
                "Requested Ctrl+Alt+Del on the remote PC.",
            )
            .to_string()
        }
    }
}

/// 제어 파이프 `status` 응답과 에이전트 권한(`is_system`)을 바탕으로 `CadState`를 계산한다.
pub fn cad_state_from_status(is_system: bool, status: Option<&Value>, local_home: bool) -> CadState {
    if !is_system {
        return CadState { code: CadCode::NoService, home: local_home };
    }
    let Some(st) = status.filter(|v| v["ok"].as_bool() == Some(true)) else {
        return CadState { code: CadCode::NoService, home: local_home };
    };
    let sas = &st["sas"];
    let home = sas["home"].as_bool().unwrap_or(local_home);
    if st["temporary"].as_bool() == Some(true) || !sas.is_object() {
        return CadState { code: CadCode::NoService, home };
    }
    if sas["supported"].as_bool() == Some(false) {
        return CadState { code: CadCode::NoDll, home };
    }
    if sas["enabled"].as_bool() != Some(true) {
        return CadState { code: CadCode::Off, home };
    }
    if sas["policy_ok"].as_bool() != Some(true) {
        return CadState { code: CadCode::NoPolicy, home };
    }
    CadState { code: CadCode::Ok, home }
}

/// 제어 파이프 `status` / `set_sas`로 돌려주는 상태 정보
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusInfo {
    pub enabled: bool,
    pub policy: Option<u32>,
    pub policy_ok: bool,
    pub managed: bool,
    pub supported: bool,
    pub home: bool,
}

impl StatusInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "policy": self.policy,
            "policy_ok": self.policy_ok,
            "managed": self.managed,
            "supported": self.supported,
            "home": self.home,
        })
    }
}

/// `set_sas` 실행 결과
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetOutcome {
    pub status: StatusInfo,
    pub warning: Option<String>,
}

/// 정책 값이 서비스의 SAS 전송(bit 0)을 허용하는지
pub fn policy_allows_service(val: Option<u32>) -> bool {
    val.is_some_and(|v| (v & SERVICE_BIT) != 0)
}

/// Windows EditionID 문자열이 Home 계열인지 판정한다
pub fn is_windows_home_edition(edition_id: &str) -> bool {
    matches!(
        edition_id.trim().to_ascii_lowercase().as_str(),
        "core"
            | "coresinglelanguage"
            | "coren"
            | "corecountryspecific"
            | "coreconnected"
            | "coreconnectedsinglelanguage"
            | "coreconnectedn"
            | "coreconnectedcountryspecific"
    )
}

/// 이 PC가 Windows Home 에디션인지 (읽기 전용 레지스트리 조회, 프로세스당 한 번만 기억)
pub fn is_windows_home() -> bool {
    static HOME: OnceLock<bool> = OnceLock::new();
    *HOME.get_or_init(|| {
        use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
        use windows::core::w;
        let mut buf = [0u16; 128];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                w!("EditionID"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                Some(&mut len),
            )
        };
        if r.is_err() {
            return false;
        }
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        is_windows_home_edition(&String::from_utf16_lossy(&buf[..n]))
    })
}

/// 순수 함수: 현재 정책 값과 기존 기록으로 켜기 계획을 계산한다.
/// - 이미 bit 0이 켜져 있으면(`1`, `3` 등) 레지스트리를 건드리지 않는다.
///   기존 기록의 `applied`가 현재 값과 같으면(재적용) 기록을 유지하고, 아니면 다른 주체가 바꾼 값이므로 기록을 지운다.
/// - bit 0이 꺼져 있으면(없음, `0`, `2` 등) 기존 접근성 비트(`2`)를 보존한 채 `| 1`을 쓰고 원래 값을 기록한다.
pub fn plan_enable(current: Option<u32>, existing_backup: Option<SasBackup>) -> EnablePlan {
    if policy_allows_service(current) {
        let backup = existing_backup.filter(|b| Some(b.applied) == current);
        return EnablePlan {
            op: RegOp::None,
            backup,
            final_value: current,
        };
    }
    let target = current.unwrap_or(0) | SERVICE_BIT;
    EnablePlan {
        op: RegOp::Set(target),
        backup: Some(SasBackup {
            prev: current,
            applied: target,
        }),
        final_value: Some(target),
    }
}

/// 순수 함수: 현재 정책 값과 저장해 둔 기록으로 되돌리기 계획을 계산한다.
/// - 현재 값이 들락이 써 넣은 값(`backup.applied`)과 다르면 덮어쓰지 않고 기록만 정리한다.
pub fn plan_restore(current: Option<u32>, backup: Option<SasBackup>) -> RestorePlan {
    let Some(b) = backup else {
        return RestorePlan {
            op: RegOp::None,
            clear_backup: false,
            reason: RestoreReason::NoBackup,
        };
    };
    if current != Some(b.applied) {
        return RestorePlan {
            op: RegOp::None,
            clear_backup: true,
            reason: RestoreReason::SkippedExternalChange {
                expected: b.applied,
                actual: current,
            },
        };
    }
    match b.prev {
        None => RestorePlan {
            op: RegOp::Delete,
            clear_backup: true,
            reason: RestoreReason::Deleted,
        },
        Some(prev) => RestorePlan {
            op: RegOp::Set(prev),
            clear_backup: true,
            reason: RestoreReason::Restored,
        },
    }
}

/// 정책 저장소 추상화 (실제 HKLM / 시험용 메모리 저장소)
pub trait PolicyStore {
    fn read(&self) -> Result<Option<u32>, String>;
    fn write(&mut self, val: u32) -> Result<(), String>;
    fn delete(&mut self) -> Result<(), String>;
}

/// 실제 Windows HKLM `SoftwareSASGeneration` 저장소
pub struct HklmStore;

impl PolicyStore for HklmStore {
    fn read(&self) -> Result<Option<u32>, String> {
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
        use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
        use windows::core::HSTRING;

        let subkey = HSTRING::from(POLICY_SUBKEY);
        let value = HSTRING::from(POLICY_VALUE);
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &subkey,
                &value,
                RRF_RT_REG_DWORD,
                None,
                Some((&mut val as *mut u32).cast::<c_void>()),
                Some(&mut len),
            )
        };
        if r == ERROR_FILE_NOT_FOUND || r == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if r.is_err() {
            return Err(format!("SoftwareSASGeneration 읽기 실패: {}", windows::core::Error::from(r)));
        }
        Ok(Some(val))
    }

    fn write(&mut self, val: u32) -> Result<(), String> {
        use windows::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
            RegCloseKey, RegCreateKeyExW, RegSetValueExW,
        };
        use windows::core::HSTRING;

        let subkey = HSTRING::from(POLICY_SUBKEY);
        let value = HSTRING::from(POLICY_VALUE);
        let mut hkey = HKEY::default();
        let r = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                &subkey,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if r.is_err() {
            return Err(format!("정책 키 열기 실패: {}", windows::core::Error::from(r)));
        }
        let bytes = val.to_le_bytes();
        let sr = unsafe { RegSetValueExW(hkey, &value, Some(0), REG_DWORD, Some(&bytes)) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if sr.is_err() {
            return Err(format!("SoftwareSASGeneration 쓰기 실패: {}", windows::core::Error::from(sr)));
        }
        Ok(())
    }

    fn delete(&mut self) -> Result<(), String> {
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
        use windows::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        };
        use windows::core::HSTRING;

        let subkey = HSTRING::from(POLICY_SUBKEY);
        let value = HSTRING::from(POLICY_VALUE);
        let mut hkey = HKEY::default();
        let r = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey, Some(0), KEY_SET_VALUE, &mut hkey) };
        if r == ERROR_FILE_NOT_FOUND || r == ERROR_PATH_NOT_FOUND {
            return Ok(());
        }
        if r.is_err() {
            return Err(format!("정책 키 열기 실패: {}", windows::core::Error::from(r)));
        }
        let dr = unsafe { RegDeleteValueW(hkey, &value) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if dr == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if dr.is_err() {
            return Err(format!("SoftwareSASGeneration 삭제 실패: {}", windows::core::Error::from(dr)));
        }
        Ok(())
    }
}

pub fn apply_op(store: &mut dyn PolicyStore, op: RegOp) -> Result<(), String> {
    match op {
        RegOp::None => Ok(()),
        RegOp::Set(v) => store.write(v),
        RegOp::Delete => store.delete(),
    }
}

pub fn status_with(dir: &Path, store: &dyn PolicyStore, supported: bool, home: bool) -> StatusInfo {
    let cfg = crate::config::sas(dir);
    let policy = store.read().unwrap_or(None);
    StatusInfo {
        enabled: cfg.enabled,
        policy,
        policy_ok: policy_allows_service(policy),
        managed: cfg.backup.is_some(),
        supported,
        home,
    }
}

pub fn status(dir: &Path, installed: bool) -> StatusInfo {
    let supported = installed && sas_dll_available();
    status_with(dir, &HklmStore, supported, is_windows_home())
}

/// 원래 값 기록을 잃었을 때 알릴 문장. 정책이 지금 허용 상태일 때만 (들락이 켠 값인지 원래 값인지 알 수 없다)
pub(crate) fn record_lost_note(current: Option<u32>, lang: Lang) -> Option<String> {
    let v = current.filter(|_| policy_allows_service(current))?;
    Some(if lang == Lang::Ko {
        format!("보안 정책(SoftwareSASGeneration)의 원래 값 기록을 설정 파일에서 읽을 수 없어 지금 값 {v}을(를) 그대로 두었습니다. '원격 Ctrl+Alt+Del 허용'을 끄거나 들락을 제거해도 이 값은 남으니, 필요하면 직접 확인하세요.")
    } else {
        format!("The record of the original security policy value (SoftwareSASGeneration) can't be read from the settings file, so the current value {v} was left unchanged. It stays even after you turn off 'Allow remote Ctrl+Alt+Del' or uninstall Deullak, so check it yourself if needed.")
    })
}

/// 저장소와 config.json을 함께 갱신하며 원격 Ctrl+Alt+Del 허용을 켜거나 끈다.
/// 켜기 순서: 기록(prev, applied) 먼저 저장(sync_all) → 정책 쓰기 → enabled=true 저장.
/// 정책 쓰기가 실패하면 기록을 이전 상태로 되돌려 원래 값을 잃지 않게 한다.
/// 설정 파일이 깨져 원래 값을 알 수 없으면 정책은 그대로 두고 `warning`으로 알린다.
pub fn set_enabled_with(
    dir: &Path,
    store: &mut dyn PolicyStore,
    on: bool,
    supported: bool,
    home: bool,
    lang: Lang,
) -> Result<SetOutcome, String> {
    let _guard = sas_lock();
    let (cfg, record_lost) = read_cfg(dir).map_err(|e| e.text(lang))?;
    let current = store.read()?;
    let mut recovered: Option<Recovered> = None;
    let mut keep = |r: Result<Option<Recovered>, ConfigError>| -> Result<(), String> {
        if let Some(r) = r.map_err(|e| e.text(lang))? {
            recovered = Some(r);
        }
        Ok(())
    };
    let mut warnings: Vec<String> = Vec::new();
    let (policy, backup) = if on {
        let plan = plan_enable(current, cfg.backup);
        let done = SasCfg { enabled: true, backup: plan.backup };
        if plan.op != RegOp::None {
            // 1단계: 정책을 바꾸기 전에 원래 값과 쓸 값을 먼저 디스크에 확실히 저장
            keep(crate::config::save_sas(dir, &SasCfg { enabled: false, backup: plan.backup }))?;
            // 2단계: 정책 쓰기 (실패하면 방금 저장한 기록을 되돌림)
            if let Err(e) = apply_op(store, plan.op) {
                let _ = save_sas_retry(dir, &cfg);
                return Err(e);
            }
        }
        // 3단계: enabled=true 저장 (실패해도 디스크에는 {enabled: false, backup}이 남아 다음 시작/제거 시 복구 가능)
        keep(save_sas_retry(dir, &done))?;
        (plan.final_value, plan.backup)
    } else {
        let plan = plan_restore(current, cfg.backup);
        apply_op(store, plan.op)?;
        let backup = if plan.clear_backup { None } else { cfg.backup };
        keep(save_sas_retry(dir, &SasCfg { enabled: false, backup }))?;
        if let RestoreReason::SkippedExternalChange { expected, actual } = plan.reason {
            warnings.push(if lang == Lang::Ko {
                let act = actual.map(|v| v.to_string()).unwrap_or_else(|| "없음".into());
                format!("그사이 다른 프로그램이나 그룹 정책이 보안 정책을 바꿔(예상 {expected}, 현재 {act}) 원래 값으로 덮어쓰지 않았습니다.")
            } else {
                let act = actual.map(|v| v.to_string()).unwrap_or_else(|| "unset".into());
                format!("Another app or Group Policy changed the security policy (expected {expected}, found {act}), so it was left unchanged.")
            });
        }
        let policy = match plan.op {
            RegOp::None => current,
            RegOp::Set(v) => Some(v),
            RegOp::Delete => None,
        };
        (policy, backup)
    };
    if let Some(r) = recovered {
        warnings.push(r.text(lang));
    }
    if record_lost {
        warnings.extend(record_lost_note(current, lang));
    }
    Ok(SetOutcome {
        status: StatusInfo {
            enabled: on,
            policy,
            policy_ok: policy_allows_service(policy),
            managed: backup.is_some(),
            supported,
            home,
        },
        warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
    })
}

pub fn set_enabled(dir: &Path, on: bool, lang: Lang) -> Result<SetOutcome, String> {
    set_enabled_with(dir, &mut HklmStore, on, sas_dll_available(), is_windows_home(), lang)
}

/// 서비스 제거 시 저장해 둔 원래 값으로 정책을 되돌린다 (외부 변경은 덮어쓰지 않음).
/// - config.json을 읽지 못하면(잠김, 권한) `NoBackup`으로 넘기지 않고 오류를 돌려준다.
/// - 깨져서 기록을 알 수 없으면 정책도 파일도 건드리지 않는다. 지금 정책이 허용 상태일 때만 `RecordLost`로 알린다.
pub fn restore_on_uninstall_with(dir: &Path, store: &mut dyn PolicyStore) -> Result<RestoreReason, String> {
    let _guard = sas_lock();
    let (cfg, record_lost) = read_cfg(dir)?;
    if record_lost {
        let actual = store.read()?;
        return Ok(if policy_allows_service(actual) { RestoreReason::RecordLost { actual } } else { RestoreReason::NoBackup });
    }
    if !cfg.enabled && cfg.backup.is_none() {
        return Ok(RestoreReason::NoBackup);
    }
    let current = store.read()?;
    let plan = plan_restore(current, cfg.backup);
    apply_op(store, plan.op)?;
    let backup = if plan.clear_backup { None } else { cfg.backup };
    save_sas_retry(dir, &SasCfg { enabled: false, backup })?;
    Ok(plan.reason)
}

pub fn restore_on_uninstall(dir: &Path) -> Result<RestoreReason, String> {
    restore_on_uninstall_with(dir, &mut HklmStore)
}

/// 서비스 시작 시 옛 기록이나 중간에 끊긴 켜기 흔적을 정리한다.
/// - 현재 값이 `applied`와 다르면 옛 기록을 지운다(외부 변경/끄기 후 저장 실패/1단계 중단 복구).
/// - 현재 값이 `applied`와 같은데 `enabled=false`면 2단계(정책 쓰기) 후 3단계 전 중단이므로 원래 값으로 되돌린다.
/// - 설정 파일이 깨졌거나 읽을 수 없으면 정책도 파일도 건드리지 않고 오류를 돌려준다.
pub fn reconcile_on_startup_with(dir: &Path, store: &mut dyn PolicyStore) -> Result<ReconcileOutcome, String> {
    let _guard = sas_lock();
    let cfg = crate::config::try_sas(dir)?;
    let Some(b) = cfg.backup else {
        return Ok(ReconcileOutcome::Clean);
    };
    let current = store.read()?;
    if current != Some(b.applied) {
        save_sas_retry(
            dir,
            &crate::config::SasCfg {
                enabled: cfg.enabled,
                backup: None,
            },
        )?;
        return Ok(ReconcileOutcome::ClearedStaleBackup {
            expected: b.applied,
            actual: current,
        });
    }
    if !cfg.enabled {
        let plan = plan_restore(current, Some(b));
        apply_op(store, plan.op)?;
        save_sas_retry(
            dir,
            &crate::config::SasCfg {
                enabled: false,
                backup: None,
            },
        )?;
        return Ok(ReconcileOutcome::RolledBackIncompleteEnable(plan.reason));
    }
    Ok(ReconcileOutcome::Clean)
}

pub fn reconcile_on_startup(dir: &Path) -> Result<ReconcileOutcome, String> {
    reconcile_on_startup_with(dir, &mut HklmStore)
}

// ---------------------------------------------------------------- sas.dll 동적 로드 (System32 전용)

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(lp_lib_file_name: *const u16, h_file: *mut c_void, dw_flags: u32) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
}

struct Dll(*mut c_void);

impl Dll {
    fn load_system32(name: &str) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let h = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        (!h.is_null()).then_some(Self(h))
    }

    fn proc(&self, symbol: &[u8]) -> Option<*mut c_void> {
        debug_assert!(symbol.ends_with(&[0]));
        let p = unsafe { GetProcAddress(self.0, symbol.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
}

impl Drop for Dll {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

/// System32의 `sas.dll`에 `SendSAS` 심볼이 있는지 한 번만 확인해 기억한다 (호출하지 않음).
pub fn sas_dll_available() -> bool {
    static AVAIL: OnceLock<bool> = OnceLock::new();
    *AVAIL.get_or_init(|| Dll::load_system32("sas.dll").and_then(|d| d.proc(b"SendSAS\0")).is_some())
}

/// 서비스(SYSTEM)에서 System32의 `sas.dll` `SendSAS(FALSE)`를 동적으로 부른다.
pub fn send_sas_service(lang: Lang) -> Result<(), String> {
    let dll = Dll::load_system32("sas.dll").ok_or_else(|| {
        lang.pick("sas.dll을 불러올 수 없습니다", "Could not load sas.dll").to_string()
    })?;
    let proc = dll.proc(b"SendSAS\0").ok_or_else(|| {
        lang.pick("sas.dll에서 SendSAS 함수를 찾지 못했습니다", "SendSAS was not found in sas.dll").to_string()
    })?;
    let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(proc) };
    // FALSE(0): 서비스(LocalSystem) 호출용
    unsafe { send_sas(0) };
    Ok(())
}

// ---------------------------------------------------------------- 호출 빈도 제한

/// 연속 전송과 짧은 시간 반복 호출을 막는 제한기
pub struct RateLimiter {
    min_gap: Duration,
    window: Duration,
    max_in_window: usize,
    history: VecDeque<Instant>,
}

impl RateLimiter {
    pub fn new(min_gap: Duration, window: Duration, max_in_window: usize) -> Self {
        Self {
            min_gap,
            window,
            max_in_window,
            history: VecDeque::new(),
        }
    }

    pub fn default_sas() -> Self {
        Self::new(MIN_GAP, WINDOW, MAX_PER_WINDOW)
    }

    /// 허용되면 기록 후 `Ok(())`, 너무 빠르면 기다려야 할 시간 `Err(wait)`
    pub fn check_at(&mut self, now: Instant) -> Result<(), Duration> {
        while let Some(&oldest) = self.history.front() {
            if now.saturating_duration_since(oldest) >= self.window {
                self.history.pop_front();
            } else {
                break;
            }
        }
        if let Some(&last) = self.history.back() {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < self.min_gap {
                return Err(self.min_gap - elapsed);
            }
        }
        if self.history.len() >= self.max_in_window {
            if let Some(&oldest) = self.history.front() {
                let wait = self.window.saturating_sub(now.saturating_duration_since(oldest));
                return Err(wait.max(Duration::from_millis(1)));
            }
        }
        self.history.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct MemStore {
    pub val: Option<u32>,
    pub writes: usize,
    pub deletes: usize,
    pub fail_write: bool,
}

#[cfg(test)]
impl MemStore {
    pub(crate) fn new(val: Option<u32>) -> Self {
        Self { val, writes: 0, deletes: 0, fail_write: false }
    }
}

#[cfg(test)]
impl PolicyStore for MemStore {
    fn read(&self) -> Result<Option<u32>, String> {
        Ok(self.val)
    }

    fn write(&mut self, val: u32) -> Result<(), String> {
        if self.fail_write {
            return Err("가짜 정책 쓰기 실패".into());
        }
        self.val = Some(val);
        self.writes += 1;
        Ok(())
    }

    fn delete(&mut self) -> Result<(), String> {
        self.val = None;
        self.deletes += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("deullak-sas-{tag}-{}", crate::config::token(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fresh_dir_missing(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("deullak-sas-missing-{tag}-{}", crate::config::token(6)))
    }

    #[derive(Clone)]
    struct SharedStore(Arc<Mutex<Option<u32>>>);
    impl PolicyStore for SharedStore {
        fn read(&self) -> Result<Option<u32>, String> {
            Ok(*self.0.lock().unwrap())
        }
        fn write(&mut self, v: u32) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(v);
            Ok(())
        }
        fn delete(&mut self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    #[test]
    fn plan_enable_all_five_initial_values() {
        let p_none = plan_enable(None, None);
        assert_eq!(p_none.op, RegOp::Set(1));
        assert_eq!(p_none.backup, Some(SasBackup { prev: None, applied: 1 }));
        assert_eq!(p_none.final_value, Some(1));

        let p0 = plan_enable(Some(0), None);
        assert_eq!(p0.op, RegOp::Set(1));
        assert_eq!(p0.backup, Some(SasBackup { prev: Some(0), applied: 1 }));
        assert_eq!(p0.final_value, Some(1));

        let p1 = plan_enable(Some(1), None);
        assert_eq!(p1.op, RegOp::None);
        assert_eq!(p1.backup, None);
        assert_eq!(p1.final_value, Some(1));

        // 이미 들락이 1을 넣어 둔 상태에서 다시 켜기를 불러도 기록을 유지한다
        let kept = SasBackup { prev: Some(0), applied: 1 };
        let p1_keep = plan_enable(Some(1), Some(kept));
        assert_eq!(p1_keep.op, RegOp::None);
        assert_eq!(p1_keep.backup, Some(kept));

        let p2 = plan_enable(Some(2), None);
        assert_eq!(p2.op, RegOp::Set(3));
        assert_eq!(p2.backup, Some(SasBackup { prev: Some(2), applied: 3 }));
        assert_eq!(p2.final_value, Some(3));

        let p3 = plan_enable(Some(3), None);
        assert_eq!(p3.op, RegOp::None);
        assert_eq!(p3.backup, None);
        assert_eq!(p3.final_value, Some(3));

        // 기존 기록이 applied=3과 다르면 외부 변경으로 보고 기록을 버린다
        let stale = SasBackup { prev: None, applied: 1 };
        assert_eq!(plan_enable(Some(3), Some(stale)).backup, None);
    }

    #[test]
    fn plan_restore_all_five_initial_values() {
        // 없음 -> 1 -> 삭제
        let r_none = plan_restore(Some(1), Some(SasBackup { prev: None, applied: 1 }));
        assert_eq!(r_none.op, RegOp::Delete);
        assert!(r_none.clear_backup);
        assert_eq!(r_none.reason, RestoreReason::Deleted);

        // 0 -> 1 -> 0
        let r0 = plan_restore(Some(1), Some(SasBackup { prev: Some(0), applied: 1 }));
        assert_eq!(r0.op, RegOp::Set(0));
        assert!(r0.clear_backup);
        assert_eq!(r0.reason, RestoreReason::Restored);

        // 원래 1: 기록 없음 -> 건드리지 않음
        let r1 = plan_restore(Some(1), None);
        assert_eq!(r1.op, RegOp::None);
        assert!(!r1.clear_backup);
        assert_eq!(r1.reason, RestoreReason::NoBackup);

        // 2 -> 3 -> 2
        let r2 = plan_restore(Some(3), Some(SasBackup { prev: Some(2), applied: 3 }));
        assert_eq!(r2.op, RegOp::Set(2));
        assert!(r2.clear_backup);
        assert_eq!(r2.reason, RestoreReason::Restored);

        // 원래 3: 기록 없음 -> 건드리지 않음
        let r3 = plan_restore(Some(3), None);
        assert_eq!(r3.op, RegOp::None);
        assert!(!r3.clear_backup);
        assert_eq!(r3.reason, RestoreReason::NoBackup);
    }

    #[test]
    fn plan_restore_skips_external_or_gpo_changes() {
        let b = Some(SasBackup { prev: Some(0), applied: 1 });
        // 다른 프로그램이 3으로 바꿨으면 덮어쓰지 않음
        let r3 = plan_restore(Some(3), b);
        assert_eq!(r3.op, RegOp::None);
        assert!(r3.clear_backup);
        assert_eq!(r3.reason, RestoreReason::SkippedExternalChange { expected: 1, actual: Some(3) });

        // 그룹 정책이 값을 지웠으면 다시 쓰지 않음
        let rn = plan_restore(None, b);
        assert_eq!(rn.op, RegOp::None);
        assert!(rn.clear_backup);
        assert_eq!(rn.reason, RestoreReason::SkippedExternalChange { expected: 1, actual: None });
    }

    #[test]
    fn store_enable_disable_and_uninstall_round_trip() {
        let dir = temp_dir("roundtrip");

        // 없음 -> 켜기(1) -> 끄기(삭제)
        let mut s = MemStore::new(None);
        let on = set_enabled_with(&dir, &mut s, true, true, false, Lang::Ko).unwrap();
        assert_eq!(s.val, Some(1));
        assert!(on.status.enabled && on.status.policy_ok && on.status.managed && !on.status.home);
        assert!(on.warning.is_none());

        let off = set_enabled_with(&dir, &mut s, false, true, false, Lang::Ko).unwrap();
        assert_eq!(s.val, None);
        assert!(!off.status.enabled && !off.status.policy_ok && !off.status.managed);
        assert!(off.warning.is_none());

        // 2 -> 켜기(3) -> 제거(2 복원)
        let mut s2 = MemStore::new(Some(2));
        set_enabled_with(&dir, &mut s2, true, true, true, Lang::Ko).unwrap();
        assert_eq!(s2.val, Some(3));
        assert_eq!(restore_on_uninstall_with(&dir, &mut s2).unwrap(), RestoreReason::Restored);
        assert_eq!(s2.val, Some(2));
        assert!(!crate::config::try_sas(&dir).unwrap().enabled);
        assert!(crate::config::try_sas(&dir).unwrap().backup.is_none());

        // 0 -> 켜기(1) -> 외부에서 2로 변경 -> 끄기 시 덮어쓰지 않고 경고 반환
        let mut s3 = MemStore::new(Some(0));
        set_enabled_with(&dir, &mut s3, true, true, false, Lang::En).unwrap();
        s3.val = Some(2);
        let off3 = set_enabled_with(&dir, &mut s3, false, true, false, Lang::En).unwrap();
        assert_eq!(s3.val, Some(2));
        assert!(off3.warning.as_deref().is_some_and(|w| w.contains("Group Policy")));
        assert!(!off3.status.managed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_save_failure_never_touches_policy() {
        use std::os::windows::fs::OpenOptionsExt;

        // 1) 데이터 폴더가 없어 1단계 기록 저장이 실패하면 정책을 건드리지 않는다
        let missing = fresh_dir_missing("save");
        let mut s = MemStore::new(None);
        assert!(set_enabled_with(&missing, &mut s, true, true, false, Lang::Ko).is_err());
        assert_eq!(s.val, None);
        assert_eq!(s.writes, 0);

        // 이후 폴더가 생겨 다시 켜고 끄면 원래 값(없음)으로 깔끔히 되돌아간다
        std::fs::create_dir_all(&missing).unwrap();
        let on = set_enabled_with(&missing, &mut s, true, true, false, Lang::Ko).unwrap();
        assert!(on.status.managed);
        assert_eq!(s.val, Some(1));
        set_enabled_with(&missing, &mut s, false, true, false, Lang::Ko).unwrap();
        assert_eq!(s.val, None);

        // 2) 기존 config.json이 잠겨 있어도 정책을 건드리지 않는다
        let locked_dir = temp_dir("save-locked");
        std::fs::write(locked_dir.join("config.json"), r#"{"port":8450}"#).unwrap();
        let mut s2 = MemStore::new(Some(0));
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(locked_dir.join("config.json")).unwrap();
        assert!(set_enabled_with(&locked_dir, &mut s2, true, true, false, Lang::Ko).is_err());
        drop(lock);
        assert_eq!(s2.val, Some(0));
        assert_eq!(s2.writes, 0);

        let _ = std::fs::remove_dir_all(&missing);
        let _ = std::fs::remove_dir_all(&locked_dir);
    }

    #[test]
    fn enable_policy_write_failure_clears_backup() {
        let dir = temp_dir("write-fail");
        let mut s = MemStore::new(Some(2));
        s.fail_write = true;
        assert!(set_enabled_with(&dir, &mut s, true, true, false, Lang::Ko).is_err());
        assert_eq!(s.val, Some(2));
        let cfg = crate::config::try_sas(&dir).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.backup, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_interrupted_between_phases_recovers_cleanly() {
        let dir = temp_dir("phases");
        let backup = SasBackup { prev: None, applied: 1 };

        // 1단계 후(기록만 저장, 정책 미변경) 중단된 상태 → 시작 시 옛 기록 정리
        let mut s1 = MemStore::new(None);
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: false, backup: Some(backup) }).unwrap();
        assert_eq!(
            reconcile_on_startup_with(&dir, &mut s1).unwrap(),
            ReconcileOutcome::ClearedStaleBackup { expected: 1, actual: None }
        );
        assert_eq!(s1.val, None);
        assert_eq!(crate::config::try_sas(&dir).unwrap().backup, None);

        // 1단계 후 다시 켜기를 시도해도 정상 완료되고 끄기 때 원래 값(없음)으로 복원
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: false, backup: Some(backup) }).unwrap();
        let on = set_enabled_with(&dir, &mut s1, true, true, false, Lang::Ko).unwrap();
        assert!(on.status.enabled && on.status.managed);
        assert_eq!(s1.val, Some(1));
        set_enabled_with(&dir, &mut s1, false, true, false, Lang::Ko).unwrap();
        assert_eq!(s1.val, None);

        // 2단계 후(기록 저장 + 정책 변경 완료, enabled=true 저장 전) 중단 → 시작 시 원래 값으로 되돌림
        let mut s2 = MemStore::new(Some(1));
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: false, backup: Some(backup) }).unwrap();
        assert_eq!(
            reconcile_on_startup_with(&dir, &mut s2).unwrap(),
            ReconcileOutcome::RolledBackIncompleteEnable(RestoreReason::Deleted)
        );
        assert_eq!(s2.val, None);
        assert_eq!(crate::config::try_sas(&dir).unwrap(), crate::config::SasCfg::default());

        // 2단계 후 바로 제거를 실행해도 원래 값으로 복원됨
        let mut s3 = MemStore::new(Some(1));
        crate::config::save_sas(&dir, &crate::config::SasCfg { enabled: false, backup: Some(backup) }).unwrap();
        assert_eq!(restore_on_uninstall_with(&dir, &mut s3).unwrap(), RestoreReason::Deleted);
        assert_eq!(s3.val, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_enable_and_other_config_updates_keep_backup() {
        // 다른 설정(port) 저장과 동시에 set_enabled_with를 호출해도 둘 다 유지됨
        let dir = temp_dir("race-port");
        let mut s = MemStore::new(None);
        let b = Arc::new(Barrier::new(2));
        let (d1, b1) = (dir.clone(), b.clone());
        let h1 = std::thread::spawn(move || {
            b1.wait();
            for i in 0..50u64 {
                crate::config::update(&d1, |v| { v.insert("port".into(), (8500 + i).into()); }).unwrap();
            }
        });
        let (d2, b2) = (dir.clone(), b.clone());
        let h2 = std::thread::spawn(move || {
            b2.wait();
            set_enabled_with(&d2, &mut s, true, true, false, Lang::Ko).unwrap();
            s.val
        });
        h1.join().unwrap();
        let policy = h2.join().unwrap();
        assert_eq!(policy, Some(1));
        assert_eq!(crate::config::load(&dir).port, 8549);
        assert_eq!(crate::config::try_sas(&dir).unwrap().backup, Some(SasBackup { prev: None, applied: 1 }));
        let _ = std::fs::remove_dir_all(&dir);

        // 켜기 두 개가 동시에 200번 실행되어도 기록 유실 0건, 오류 0건
        let (mut lost, mut errs) = (0, 0);
        for _ in 0..200 {
            let d = temp_dir("dbl");
            let st = SharedStore(Arc::new(Mutex::new(None)));
            let bar = Arc::new(Barrier::new(2));
            let hs: Vec<_> = (0..2)
                .map(|_| {
                    let (d, mut st, bar) = (d.clone(), st.clone(), bar.clone());
                    std::thread::spawn(move || {
                        bar.wait();
                        set_enabled_with(&d, &mut st, true, true, false, Lang::Ko).is_ok()
                    })
                })
                .collect();
            for h in hs {
                if !h.join().unwrap() {
                    errs += 1;
                }
            }
            if st.0.lock().unwrap().is_some() && crate::config::try_sas(&d).unwrap().backup.is_none() {
                lost += 1;
            }
            let _ = std::fs::remove_dir_all(&d);
        }
        assert_eq!((lost, errs), (0, 0));
    }

    #[test]
    fn broken_config_never_traps_or_guesses_the_policy() {
        // (설정 파일, 기록만 깨진 것인지)
        for (body, whole) in [("{broken", true), ("", true), (r#"{"port":8450,"sas":true,"sas_backup":"bad"}"#, false)] {
            for cur in [None, Some(0), Some(1), Some(2), Some(3)] {
                let allowed = policy_allows_service(cur);
                let dir = temp_dir("broken");
                let write = || std::fs::write(dir.join("config.json"), body).unwrap();

                // 시작 점검: 정책도 파일도 그대로
                write();
                let mut s = MemStore::new(cur);
                assert!(reconcile_on_startup_with(&dir, &mut s).is_err());
                // 제거: 막히지 않고, 정책도 파일도 그대로. 허용 상태일 때만 알린다
                let want = if allowed { RestoreReason::RecordLost { actual: cur } } else { RestoreReason::NoBackup };
                assert_eq!(restore_on_uninstall_with(&dir, &mut s), Ok(want));
                assert_eq!(std::fs::read_to_string(dir.join("config.json")).unwrap(), body);
                // 끄기: 되고, 정책은 그대로
                let off = set_enabled_with(&dir, &mut s, false, true, false, Lang::En).unwrap();
                assert_eq!((s.val, s.writes, s.deletes), (cur, 0, 0), "{body} {cur:?}");
                assert!(!off.status.enabled && !off.status.managed);
                let w = off.warning.unwrap_or_default();
                assert_eq!(w.contains("was damaged"), whole, "{w}");
                assert_eq!(w.contains("left unchanged"), allowed, "{w}");
                assert_eq!(crate::config::try_sas(&dir).unwrap(), SasCfg::default());

                // 켜기: 이미 허용이면 정책은 그대로, 아니면 보통 때처럼 지금 값을 기록하고 켠다
                write();
                let on = set_enabled_with(&dir, &mut s, true, true, false, Lang::Ko).unwrap();
                assert!(on.status.enabled && on.status.policy_ok);
                assert_eq!(on.status.managed, !allowed);
                assert_eq!(on.warning.unwrap_or_default().contains("그대로 두었습니다"), allowed);
                // 다시 끄면 원래 값
                set_enabled_with(&dir, &mut s, false, true, false, Lang::Ko).unwrap();
                assert_eq!(s.val, cur, "{body}");
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    #[test]
    fn unreadable_config_fails_uninstall_restore() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir("lock-uninst");
        let mut s = MemStore::new(Some(0));
        set_enabled_with(&dir, &mut s, true, true, false, Lang::Ko).unwrap();
        assert_eq!(s.val, Some(1));
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("config.json")).unwrap();
        assert!(restore_on_uninstall_with(&dir, &mut s).is_err());
        drop(lock);
        assert_eq!(s.val, Some(1)); // config.json을 못 읽은 상태에서는 정책도 함부로 건드리지 않음
        assert_eq!(restore_on_uninstall_with(&dir, &mut s).unwrap(), RestoreReason::Restored);
        assert_eq!(s.val, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_save_failure_reconciled_on_startup() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir("off-fail");
        let mut s = MemStore::new(None);
        set_enabled_with(&dir, &mut s, true, true, false, Lang::Ko).unwrap();
        assert_eq!(s.val, Some(1));

        // 끄기 중 config.json 교체(rename)가 잠겨 저장이 실패함 → 정책은 되돌려졌지만 기록이 남음
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(dir.join("config.json")).unwrap();
        assert!(set_enabled_with(&dir, &mut s, false, true, false, Lang::Ko).is_err());
        assert_eq!(s.val, None);
        drop(lock);

        // 잠금이 풀리고 서비스가 다시 시작되면 현재 값(None) != applied(1)이므로 옛 기록을 정리한다
        assert_eq!(
            reconcile_on_startup_with(&dir, &mut s).unwrap(),
            ReconcileOutcome::ClearedStaleBackup { expected: 1, actual: None }
        );
        // 그 뒤 외부 프로그램이 1을 넣어도 제거할 때 덮어쓰지 않는다
        s.val = Some(1);
        assert_eq!(restore_on_uninstall_with(&dir, &mut s).unwrap(), RestoreReason::NoBackup);
        assert_eq!(s.val, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limiter_blocks_burst_and_window_spam() {
        let mut rl = RateLimiter::default_sas();
        let t0 = Instant::now();
        assert!(rl.check_at(t0).is_ok());
        // 최소 간격(3초) 안쪽 호출 거부
        assert!(rl.check_at(t0 + Duration::from_secs(1)).is_err());
        assert!(rl.check_at(t0 + Duration::from_secs(2)).is_err());
        // 3초 간격으로 4번 더 (창 60초 안 총 5회)
        for i in 1..5u64 {
            assert!(rl.check_at(t0 + Duration::from_secs(i * 3)).is_ok());
        }
        // 6번째는 3초가 지났어도 60초 창 초과로 거부
        assert!(rl.check_at(t0 + Duration::from_secs(15)).is_err());
        // 첫 호출로부터 60초가 지나면 다시 허용
        assert!(rl.check_at(t0 + Duration::from_secs(60)).is_ok());
    }

    #[test]
    fn sas_dll_symbol_check_without_calling() {
        // SendSAS를 호출하지 않고 System32의 sas.dll 유무와 결과가 일치하는지 확인 (CI에 없어도 통과)
        let windir = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let exists = windir.join("System32").join("sas.dll").is_file();
        let first = sas_dll_available();
        let second = sas_dll_available();
        assert_eq!(first, second);
        if exists {
            assert!(first, "System32\\sas.dll이 있는데 SendSAS 심볼을 찾지 못했습니다");
        } else {
            assert!(!first);
        }
        assert!(Dll::load_system32("deullak_nonexistent_test.dll").is_none());
    }

    #[test]
    fn windows_home_edition_detection() {
        for home in ["Core", "CoreSingleLanguage", "CoreN", "CoreCountrySpecific", "core"] {
            assert!(is_windows_home_edition(home), "{home} should be detected as Windows Home");
        }
        for pro in ["Professional", "Enterprise", "Education", "IoTEnterpriseS", ""] {
            assert!(!is_windows_home_edition(pro), "{pro} should not be detected as Windows Home");
        }
    }

    #[test]
    fn cad_state_distinguishes_all_reasons_and_home() {
        let base_ok = json!({
            "ok": true, "temporary": false,
            "sas": { "enabled": true, "policy_ok": true, "supported": true, "home": false }
        });
        assert_eq!(cad_state_from_status(false, Some(&base_ok), false), CadState { code: CadCode::NoService, home: false });
        assert_eq!(cad_state_from_status(true, None, true), CadState { code: CadCode::NoService, home: true });
        assert_eq!(cad_state_from_status(true, Some(&json!({"ok": false})), false), CadState { code: CadCode::NoService, home: false });

        let temp = json!({
            "ok": true, "temporary": true,
            "sas": { "enabled": true, "policy_ok": true, "supported": true, "home": false }
        });
        assert_eq!(cad_state_from_status(true, Some(&temp), false).code, CadCode::NoService);

        let no_dll = json!({
            "ok": true, "temporary": false,
            "sas": { "enabled": true, "policy_ok": true, "supported": false, "home": false }
        });
        assert_eq!(cad_state_from_status(true, Some(&no_dll), false).code, CadCode::NoDll);

        let off = json!({
            "ok": true, "temporary": false,
            "sas": { "enabled": false, "policy_ok": true, "supported": true, "home": false }
        });
        assert_eq!(cad_state_from_status(true, Some(&off), false).code, CadCode::Off);

        let no_pol = json!({
            "ok": true, "temporary": false,
            "sas": { "enabled": true, "policy_ok": false, "supported": true, "home": false }
        });
        assert_eq!(cad_state_from_status(true, Some(&no_pol), false).code, CadCode::NoPolicy);

        let ok_pro = cad_state_from_status(true, Some(&base_ok), false);
        assert_eq!(ok_pro, CadState { code: CadCode::Ok, home: false });
        assert!(!ok_pro.requested_message(Lang::Ko).contains("Windows Home"));

        let home_ok_json = json!({
            "ok": true, "temporary": false,
            "sas": { "enabled": true, "policy_ok": true, "supported": true, "home": true }
        });
        let ok_home = cad_state_from_status(true, Some(&home_ok_json), false);
        assert_eq!(ok_home, CadState { code: CadCode::Ok, home: true });
        assert!(ok_home.requested_message(Lang::Ko).contains("Windows Home"));
        assert!(ok_home.requested_message(Lang::En).contains("Windows Home"));
    }
}
