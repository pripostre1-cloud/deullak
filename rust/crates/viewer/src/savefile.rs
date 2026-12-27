//! 여러 프로세스가 같이 고치는 설정 파일을 잃지 않게 읽고 저장하기.
//! (이 기기의 config.json은 들락 창과 원격 화면 창들이, 호스트의 config.json은 서비스·호스트·들락 창이 고친다)
//!
//! - 고치는 동안 `<파일>.lock`을 잠가 한 번에 하나만 한다. Windows가 쥐고 있는 잠금이라 그 프로세스가 죽으면 저절로 풀리고,
//!   멈춰 버린 프로세스가 쥐고 있어도 정한 시간까지만 기다린다
//! - 새 내용은 이름이 겹치지 않는 임시 파일에 써서 디스크에 내린 뒤 바꿔치기한다 (반쯤 쓴 파일이 보이지 않게)
//! - 깨진 파일은 이름을 하나 더 붙여 남긴다

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result, Write};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::System::Threading::CreateEventW;

/// 잠글 파일을 열어 보는 시간 (열리기만 하면 그다음은 lock의 wait까지)
const OPEN_PATIENCE: Duration = Duration::from_millis(200);
/// 바꿔치기를 다시 해 보는 시간 (백신이나 색인 프로그램이 잠깐 열어 두면 거절된다)
const COMMIT_PATIENCE: Duration = Duration::from_millis(500);
/// 남겨 두는 깨진 파일 수 (오래된 것부터 지운다)
const BROKEN_KEEP: usize = 3;
/// 끝나지 못한 프로세스가 남긴 임시 파일은 이만큼 지나면 지운다 (로그인과 열쇠가 들어 있다)
const STALE_TMP: Duration = Duration::from_secs(3600);

/// 같은 폴더의 `<파일 이름><뒤>`
fn beside(p: &Path, tail: &str) -> PathBuf {
    let mut name = p.file_name().unwrap_or_default().to_os_string();
    name.push(tail);
    p.with_file_name(name)
}

/// 될 때까지 잠깐씩 다시 해 본다
fn patiently<T>(patience: Duration, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let end = Instant::now() + patience;
    loop {
        match f() {
            Err(e) if e.kind() != ErrorKind::NotFound && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            r => return r,
        }
    }
}

/// 내용. 파일이 없으면 None, 다른 프로그램이 잡고 있으면 `patience`까지 다시 해 본 뒤 오류
pub fn read(p: &Path, patience: Duration) -> Result<Option<Vec<u8>>> {
    match patiently(patience, || std::fs::read(p)) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 쥐고 있는 동안 다른 프로세스와 스레드는 이 파일을 고치지 않는다. 버리거나 프로세스가 끝나면 풀린다
pub struct Lock {
    _file: File,
}

/// 먼저 온 차례대로 잠근다. `wait`까지 기다려도 안 되면 `ErrorKind::TimedOut`
pub fn lock(p: &Path, wait: Duration) -> Result<Lock> {
    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
    let mut open = OpenOptions::new();
    open.read(true).write(true).create(true).truncate(false).custom_flags(FILE_FLAG_OVERLAPPED.0);
    let file = patiently(wait.min(OPEN_PATIENCE), || open.open(beside(p, ".lock")))?;
    let h = HANDLE(file.as_raw_handle());
    unsafe {
        let done = Event(CreateEventW(None, true, false, None)?);
        let mut ov = OVERLAPPED { hEvent: done.0, ..Default::default() };
        let mut n = 0;
        if let Err(e) = LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK, None, 1, 0, &mut ov) {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(e.into());
            }
            if GetOverlappedResultEx(h, &ov, &mut n, wait.as_millis() as u32, false).is_err() {
                // 그만 기다린다. 물리는 사이에 잠겼으면 그대로 쓴다 (끝난 것을 확인해야 ov를 버릴 수 있다)
                let _ = CancelIoEx(h, Some(&ov));
                if GetOverlappedResult(h, &ov, &mut n, true).is_err() {
                    return Err(Error::new(ErrorKind::TimedOut, "another program is changing this file"));
                }
            }
        }
    }
    Ok(Lock { _file: file })
}

/// 디스크에 다 내려 둔 새 내용. `commit`해야 파일이 바뀌고, 그냥 버리면 임시 파일만 지워진다
pub struct Staged {
    tmp: PathBuf,
    to: PathBuf,
}

pub fn stage(p: &Path, bytes: &[u8]) -> Result<Staged> {
    static N: AtomicU32 = AtomicU32::new(0);
    sweep(p);
    let tmp = beside(p, &format!(".{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
    let staged = Staged { tmp, to: p.to_path_buf() };
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(staged)
}

impl Staged {
    pub fn commit(self) -> Result<()> {
        patiently(COMMIT_PATIENCE, || std::fs::rename(&self.tmp, &self.to))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// 이 파일의 오래된 임시 파일을 지운다 (프로세스마다 한 번)
fn sweep(p: &Path) {
    static SWEPT: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    if !SWEPT.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(p.to_path_buf()) {
        return;
    }
    let old = |f: &std::fs::DirEntry| f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d > STALE_TMP));
    for f in siblings(p, ".") {
        // 들락이 붙인 이름만: 숫자와 '-' (host 폴더의 예전 이름 config.json.tmp도)
        let mine = f.0 == "tmp" || f.0.strip_suffix(".tmp").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
        if mine && old(&f.1) {
            let _ = std::fs::remove_file(f.1.path());
        }
    }
}

/// 같은 폴더에서 `<파일 이름><mark>`로 시작하는 것들: (그 뒤의 이름, 파일)
fn siblings(p: &Path, mark: &str) -> Vec<(String, std::fs::DirEntry)> {
    let head = format!("{}{mark}", p.file_name().unwrap_or_default().to_string_lossy());
    let Some(Ok(dir)) = p.parent().map(std::fs::read_dir) else { return Vec::new() };
    dir.flatten().filter_map(|f| Some((f.file_name().to_str()?.strip_prefix(&head)?.to_string(), f))).collect()
}

/// 깨진 파일에 이름을 하나 더 붙여 남긴다: `<파일>.broken-<연월일-시분초-밀리초>` (이름 순서 = 시간 순서).
/// 복사가 아니라 같은 파일(하드 링크)이라서 접근 권한이 원본 그대로이고, 새 파일로 바꿔치기한 뒤에는 이 이름에만 남는다
pub fn keep_broken(p: &Path) -> Result<PathBuf> {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let mut n = 1;
    loop {
        let kept = beside(p, &if n == 1 { format!(".broken-{stamp}") } else { format!(".broken-{stamp}-{n}") });
        match std::fs::hard_link(p, &kept) {
            Ok(()) => return Ok(kept),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && n < 9 => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// 남겨 둔 깨진 파일은 최근 것만 둔다 (비밀번호 해시와 중계 키가 들어 있을 수 있어 쌓아 두지 않는다)
pub fn prune_broken(p: &Path, just_kept: &Path) {
    // 들락이 붙인 이름(숫자와 '-')만. 사용자가 따로 이름 붙인 것은 건드리지 않는다
    let mut old: Vec<PathBuf> = siblings(p, ".broken-")
        .into_iter()
        .filter(|(s, f)| f.path() != just_kept && s.len() >= 15 && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
        .map(|(_, f)| f.path())
        .collect();
    old.sort();
    let extra = (old.len() + 1).saturating_sub(BROKEN_KEEP);
    for p in &old[..extra] {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_files_never_share_a_name_and_old_ones_are_swept() {
        let d = std::env::temp_dir().join(format!("deullak-savefile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("config.json");
        let old = std::time::SystemTime::now() - STALE_TMP * 2;
        let put = |n: &str, t| std::fs::File::create(d.join(n)).unwrap().set_modified(t).unwrap();
        put("config.json.12-3.tmp", old); // 죽은 창이 남긴 것
        put("config.json.12-4.tmp", std::time::SystemTime::now()); // 아직 쓰는 중일 수 있다
        put("config.json.mine.tmp", old); // 사용자가 만든 것
        let (a, b) = (stage(&p, b"a").unwrap(), stage(&p, b"b").unwrap());
        assert_ne!(a.tmp, b.tmp);
        a.commit().unwrap();
        assert_eq!(read(&p, Duration::ZERO).unwrap().unwrap(), b"a");
        drop(b); // 그만두면 임시 파일만 지운다
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|f| f.file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["config.json", "config.json.12-4.tmp", "config.json.mine.tmp"]);
        assert_eq!(read(&d.join("none.json"), Duration::ZERO).unwrap(), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
