//! 파일 보내기/받기와 클립보드 파일 (host/files.py 이식).
//!
//! 실제 전송은 일반 HTTP(/dl/<티켓>, /ul/<티켓>)로 한다. 티켓은 로그인한 세션만 받는 1분짜리 일회용.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 2000;
pub const CLIP_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const CLIP_MAX_FILES: usize = 5000;

use crate::user::{is_system, known_folder, public_dir};

/// 받은 파일을 둘 기본 폴더: 화면 앞 사용자의 다운로드 (시스템 모드에서 로그인 전이면 공용 다운로드)
pub fn default_dir() -> PathBuf {
    if let Some(p) = known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads).filter(|p| p.is_dir()) {
        return p;
    }
    if !is_system() {
        if let Some(d) = std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Downloads")).filter(|d| d.is_dir()) {
            return d;
        }
    }
    let d = public_dir().join("Downloads");
    if d.is_dir() { d } else { public_dir() }
}

/// 클립보드로 받은 파일을 둘 곳: 화면 앞 사용자의 %LOCALAPPDATA%\Temp\DeullakClip
/// (시스템 모드에서도 사용자 폴더라서 사용자가 탐색기에서 붙여넣을 수 있다)
pub fn clip_files_dir() -> PathBuf {
    match known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData) {
        Some(b) => b.join("Temp").join("DeullakClip"),
        None if is_system() => public_dir().join("DeullakClip"),
        None => std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Temp")
            .join("DeullakClip"),
    }
}

fn drives() -> Vec<String> {
    (b'A'..=b'Z').map(|c| format!("{}:\\", c as char)).filter(|d| Path::new(d).exists()).collect()
}

fn mtime(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

/// 폴더 내용 → {path, parent, entries:[{n, d, s, m}]}. path가 ""이면 드라이브 목록('내 PC'), 없으면 다운로드 폴더.
pub fn list_dir(path: Option<&str>, lang: viewer::lang::Lang) -> Result<Value, String> {
    if path == Some("") {
        let e: Vec<Value> = drives().into_iter().map(|d| json!({"n": d, "d": true, "s": 0, "m": 0})).collect();
        return Ok(json!({"path": "", "parent": null, "entries": e}));
    }
    let p = match path {
        Some(p) => PathBuf::from(p),
        None => default_dir(),
    };
    let p = std::fs::canonicalize(&p).map(|c| strip_verbatim(&c)).unwrap_or(p);
    if !p.is_dir() {
        return Err(format!("{}: {}", lang.pick("폴더가 없습니다", "No such folder"), p.display()));
    }
    let mut entries: Vec<(bool, String, u64, u64)> = Vec::new();
    for e in std::fs::read_dir(&p).map_err(|e| e.to_string())?.flatten() {
        if entries.len() >= MAX_ENTRIES {
            break;
        }
        let Ok(m) = e.metadata() else { continue }; // 접근할 수 없는 항목은 건너뜀
        let d = m.is_dir();
        entries.push((d, e.file_name().to_string_lossy().to_string(), if d { 0 } else { m.len() }, mtime(&m)));
    }
    entries.sort_by(|a, b| (!a.0, a.1.to_lowercase()).cmp(&(!b.0, b.1.to_lowercase())));
    let parent = p.parent().map(|x| x.display().to_string()).unwrap_or_default(); // 드라이브 맨 위면 '내 PC'로
    Ok(json!({
        "path": p.display().to_string(), "parent": parent,
        "entries": entries.into_iter().map(|(d, n, s, m)| json!({"n": n, "d": d, "s": s, "m": m})).collect::<Vec<_>>(),
    }))
}

/// canonicalize가 붙이는 \\?\ 떼기
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.display().to_string();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

/// 뷰어가 보낸 파일 이름을 Windows에서 안전한 이름으로 (경로 부분 제거, 금지 문자 치환, 예약어 피하기)
pub fn safe_name(name: &str) -> String {
    let name = name.replace('\\', "/");
    let name = name.rsplit('/').next().unwrap_or("");
    let mut s: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
    s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() {
        s = "파일".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit() && stem.as_bytes()[3] != b'0');
    if reserved {
        s = format!("_{s}");
    }
    s.chars().take(200).collect()
}

/// 상대 경로를 안전하게 ('..' 등은 버리고 각 부분을 안전한 이름으로)
pub fn safe_rel(rel: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for part in rel.split(['/', '\\']) {
        if !part.is_empty() && part != "." && part != ".." {
            p.push(safe_name(part));
        }
    }
    p
}

/// 같은 이름이 있으면 '이름 (1).확장자'처럼 겹치지 않게
pub fn unique_path(folder: &Path, name: &str) -> PathBuf {
    let t = folder.join(name);
    if !t.exists() {
        return t;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 1..10000 {
        let c = folder.join(format!("{stem} ({i}){ext}"));
        if !c.exists() {
            return c;
        }
    }
    folder.join(format!("{stem} ({}){ext}", std::process::id()))
}

/// 클립보드의 파일·폴더 목록 → 보낼 파일 목록 (폴더는 안의 파일까지, 상대 경로는 '/')
pub fn expand_clip(paths: &[String]) -> Value {
    let mut items: Vec<Value> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut top: Vec<String> = Vec::new();
    let mut total = 0u64;
    let mut too_big = false;
    'outer: for s in paths {
        let p = PathBuf::from(s);
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        top.push(name.clone());
        if p.is_dir() {
            dirs.push(name.clone());
            let mut stack = vec![(p.clone(), name)];
            while let Some((d, rel)) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&d) else { continue };
                for e in rd.flatten() {
                    let er = format!("{rel}/{}", e.file_name().to_string_lossy());
                    let Ok(m) = e.metadata() else { continue };
                    if m.is_dir() {
                        dirs.push(er.clone());
                        stack.push((e.path(), er));
                    } else {
                        total += m.len();
                        items.push(json!({"path": e.path().display().to_string(), "rel": er, "size": m.len()}));
                        if total > CLIP_MAX_BYTES || items.len() > CLIP_MAX_FILES {
                            too_big = true;
                            break 'outer;
                        }
                    }
                }
            }
        } else if let Ok(m) = std::fs::metadata(&p) {
            total += m.len();
            items.push(json!({"path": s, "rel": name, "size": m.len()}));
            if total > CLIP_MAX_BYTES || items.len() > CLIP_MAX_FILES {
                too_big = true;
                break;
            }
        }
    }
    let count = items.len();
    json!({"items": items, "dirs": dirs, "top": top, "total": total, "count": count, "too_big": too_big})
}

/// 클립보드 파일용 새 폴더. 오래된 것은 최근 3개만 남기고 지운다.
/// 경로의 모든 단계에 링크(심볼릭 링크·정션 등 재분석 지점)가 없는지.
/// 시스템 모드에서 사용자 폴더 안의 것을 SYSTEM으로 만들거나 지울 때 확인한다 — 사용자가 그 폴더를 정션으로 바꿔
/// SYSTEM이 다른 곳(예: C:\Program Files)을 지우거나 쓰게 만들지 못하게.
pub fn no_links(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let mut cur = PathBuf::new();
    for c in p.components() {
        cur.push(c);
        if matches!(c, std::path::Component::Prefix(_) | std::path::Component::RootDir) {
            continue;
        }
        if let Ok(m) = std::fs::symlink_metadata(&cur) {
            if m.file_type().is_symlink() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return false;
            }
        }
    }
    true
}

/// 우리가 만든 클립보드 폴더 이름인지 (20261201-193937 또는 20261201-193937-2)
fn is_stamp(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() >= 15
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && (b.len() == 15 || (b[15] == b'-' && b.len() > 16 && b[16..].iter().all(u8::is_ascii_digit)))
}

pub fn new_clip_root(base: &Path) -> std::io::Result<PathBuf> {
    let link_err = || std::io::Error::other(format!("클립보드 폴더 경로에 링크가 있어서 쓰지 않습니다: {}", base.display()));
    if is_system() && !no_links(base) {
        return Err(link_err());
    }
    std::fs::create_dir_all(base)?;
    if is_system() && !no_links(base) {
        return Err(link_err());
    }
    // 오래된 것은 지운다 (최근 3개만) — 우리가 만든 이름이고 링크가 아닌 폴더만
    let mut old: Vec<PathBuf> = std::fs::read_dir(base)?
        .flatten()
        .filter(|e| is_stamp(&e.file_name().to_string_lossy()))
        .filter(|e| e.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    old.sort();
    if old.len() > 3 {
        for d in &old[..old.len() - 3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    let mut root = base.join(&stamp);
    let mut i = 1;
    while root.exists() {
        root = base.join(format!("{stamp}-{i}"));
        i += 1;
    }
    std::fs::create_dir_all(&root)?;
    if is_system() && !no_links(&root) {
        return Err(link_err());
    }
    Ok(root)
}

/// Content-Disposition용 퍼센트 인코딩 (RFC 5987)
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(safe_name("..\\a/b:c?.txt"), "b_c_.txt");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com3"), "_com3");
        assert_eq!(safe_name("  . "), "파일");
        assert_eq!(safe_rel("../a/./b:c/d."), PathBuf::from("a").join("b_c").join("d"));
    }

    #[test]
    fn stamps() {
        assert!(is_stamp("20261201-193937"));
        assert!(is_stamp("20261201-193937-12"));
        assert!(!is_stamp("Program Files"));
        assert!(!is_stamp("20261201-193937-"));
        assert!(!is_stamp("2026120-1193937"));
    }

    #[test]
    fn links() {
        // 정션을 만들어 링크가 있는 경로를 알아보는지 (mklink /J는 관리자 권한 없이 된다)
        let base = std::env::temp_dir().join(format!("deullak_links_{}", std::process::id()));
        let real = base.join("real");
        let junc = base.join("junc");
        std::fs::create_dir_all(&real).unwrap();
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junc)
            .arg(&real)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(no_links(&real));
        if ok {
            assert!(!no_links(&junc));
            assert!(!no_links(&junc.join("child")));
        }
        let _ = std::fs::remove_dir(&junc);
        let _ = std::fs::remove_dir_all(&base);
    }
}
