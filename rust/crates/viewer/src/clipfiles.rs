//! 클립보드로 파일 주고받기 (탐색기에서 복사 → 다른 PC 탐색기에서 붙여넣기).
//!
//! 이 기기 → 원격: 이 기기 클립보드에 파일이 있으면 원격 PC의 사용자 임시 폴더로 올린 뒤
//!   호스트가 그 파일들을 원격 클립보드에 '복사'로 넣는다 (clipup_begin → ul × N → clipup_done).
//! 원격 → 이 기기: 호스트가 파일 목록(clipfiles)을 보내면 하나씩 받아(dl) 설정 폴더(%LOCALAPPDATA%\Deullak)의 clip에
//!   두고, 창(UI 스레드)이 그 파일들을 이 기기 클립보드에 넣는다.
//! 전송은 파일 창과 같은 일회용 HTTP 주소(/ul, /dl)를 쓰고, 인증서는 WebSocket과 같은 방식으로 확인한다.
//! 새로 복사하면 하던 전송은 그만둔다. 합계 2GB·5000개까지.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::lang::{ko, t as tr};
use crate::log;
use crate::net::{Net, Tls};
use crate::render::Msg;

pub const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_FILES: usize = 5000;
/// 받은 파일을 클립보드에 넣으라고 창에 알리는 메시지
pub const WM_APP_CLIPFILES: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;

pub enum Job {
    Up(Vec<PathBuf>),
    Down(Value),
}

#[derive(Clone)]
pub struct ClipFiles {
    tx: Sender<(u64, Job)>,
    epoch: Arc<AtomicU64>,
    busy: Arc<AtomicBool>,
    /// 보내는 중에 원격에서 붙여넣기를 눌렀음 → 진행 알림에 크게 안내, 끝나면 '붙여넣기 준비됨'을 오래
    paste_waiting: Arc<AtomicBool>,
    /// 다 받은 파일 (창이 클립보드에 넣는다)
    pub done: Arc<Mutex<Option<Vec<PathBuf>>>>,
}

struct Worker {
    http: Http,
    net: Net,
    render: Sender<Msg>,
    replies: Receiver<Value>,
    epoch: Arc<AtomicU64>,
    done: Arc<Mutex<Option<Vec<PathBuf>>>>,
    hwnd: isize,
    my_gen: u64,
    last_toast: std::cell::Cell<Instant>,
    paste_waiting: Arc<AtomicBool>,
}

impl ClipFiles {
    /// replies: 호스트의 ul/dl/clipup_* 답 (네트워크 스레드가 넣어 준다)
    pub fn start(url: &str, tls: Tls, net: Net, render: Sender<Msg>, replies: Receiver<Value>, hwnd: isize) -> ClipFiles {
        let (tx, rx) = std::sync::mpsc::channel::<(u64, Job)>();
        let epoch = Arc::new(AtomicU64::new(0));
        let busy = Arc::new(AtomicBool::new(false));
        let paste_waiting = Arc::new(AtomicBool::new(false));
        let done = Arc::new(Mutex::new(None));
        let mut w = Worker {
            http: Http::new(url, tls),
            net,
            render,
            replies,
            epoch: epoch.clone(),
            done: done.clone(),
            hwnd,
            my_gen: 0,
            last_toast: std::cell::Cell::new(Instant::now()),
            paste_waiting: paste_waiting.clone(),
        };
        let b = busy.clone();
        std::thread::Builder::new()
            .name("clipfiles".into())
            .spawn(move || {
                while let Ok((g, job)) = rx.recv() {
                    if g == w.epoch.load(Ordering::SeqCst) {
                        w.my_gen = g;
                        let (what, en, r) = match job {
                            Job::Up(p) => ("보내기", "sending", w.upload(p)),
                            Job::Down(m) => ("받기", "receiving", w.download(m)),
                        };
                        if let Err(e) = r {
                            if e != "취소" {
                                log!("클립보드 파일 {what} 실패: {e}");
                                let msg = if ko() {
                                    format!("클립보드 파일 {what} 실패: {e} — 파일을 다시 복사하면 처음부터 다시 보냅니다")
                                } else {
                                    format!("Clipboard files: {en} failed: {e} — copy the files again to start over")
                                };
                                let _ = w.render.send(Msg::ToastFor(msg, 6000));
                            } else {
                                log!("클립보드 파일 {what}: 새로 복사해서 그만둠");
                            }
                        }
                    }
                    if g == w.epoch.load(Ordering::SeqCst) {
                        b.store(false, Ordering::SeqCst);
                    }
                }
            })
            .expect("clipfiles thread");
        ClipFiles { tx, epoch, busy, paste_waiting, done }
    }

    /// 보내는 중에 원격에서 붙여넣기를 누름
    pub fn paste_too_early(&self) {
        self.paste_waiting.store(true, Ordering::SeqCst);
    }

    /// 새 작업 (하던 것은 그만둔다)
    pub fn submit(&self, job: Job) {
        self.paste_waiting.store(false, Ordering::SeqCst);
        let g = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.busy.store(true, Ordering::SeqCst);
        let _ = self.tx.send((g, job));
    }

    pub fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

fn mb(b: u64) -> String {
    if b >= 1_000_000_000 { format!("{:.1} GB", b as f64 / 1e9) } else { format!("{:.1} MB", b as f64 / 1e6) }
}

/// 받은 상대 경로를 안전하게 ('..' 등은 버리고 Windows에서 못 쓰는 글자는 '_')
pub fn safe_rel(rel: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        let s: String = part.chars().map(|c| if "<>:\"|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
        let s = s.trim().trim_end_matches('.').to_string();
        p.push(if s.is_empty() { "_".to_string() } else { s });
    }
    p
}

impl Worker {
    fn cancelled(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) != self.my_gen
    }

    fn toast(&self, s: String) {
        let _ = self.render.send(Msg::Toast(s));
    }

    fn progress(&self, what: &str, i: usize, n: usize, done: u64, total: u64) {
        if self.last_toast.get().elapsed() > Duration::from_millis(400) {
            self.last_toast.set(Instant::now());
            // 보내는 동안에는 붙여넣기가 안 되므로 진행 알림에 같이 적는다 (따로 띄우면 다음 진행 알림이 바로 덮음)
            let tail = if self.paste_waiting.load(Ordering::SeqCst) {
                tr(" — 아직 붙여넣을 수 없습니다. 다 보내면 알려 드립니다", " — you can't paste yet; you'll be told when it's done")
            } else {
                tr(" — 다 보낸 뒤에 붙여넣기", " — paste when it's done")
            };
            self.toast(format!("{what} {}/{n} · {} / {}{tail}", i + 1, mb(done), mb(total)));
        }
    }

    /// 호스트 답 기다리기 (t와 id가 맞는 것만, 오래된 답은 버린다)
    fn wait(&self, t: &str, id: &str) -> Result<Value, String> {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if self.cancelled() {
                return Err("취소".into());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("{} ({t})", tr("호스트 응답 없음", "no response from the host")));
            }
            match self.replies.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(m) => {
                    if m["t"].as_str() == Some(t) && m["id"].as_str() == Some(id) {
                        if let Some(e) = m["error"].as_str() {
                            return Err(e.to_string());
                        }
                        return Ok(m);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(tr("끊김", "disconnected").into()),
            }
        }
    }

    // ---------- 이 기기 → 원격 ----------
    fn upload(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        // 폴더는 안의 파일까지 (상대 경로는 '/')
        let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        let mut top: Vec<String> = Vec::new();
        let mut total = 0u64;
        for p in &paths {
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            top.push(name.clone());
            if p.is_dir() {
                dirs.push(name.clone());
                let mut stack = vec![(p.clone(), name)];
                while let Some((d, rel)) = stack.pop() {
                    let rd = std::fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))?;
                    for e in rd.flatten() {
                        let ep = e.path();
                        let er = format!("{rel}/{}", e.file_name().to_string_lossy());
                        if ep.is_dir() {
                            dirs.push(er.clone());
                            stack.push((ep, er));
                        } else if let Ok(md) = e.metadata() {
                            total += md.len();
                            files.push((ep, er, md.len()));
                        }
                    }
                    if total > MAX_BYTES || files.len() > MAX_FILES {
                        break;
                    }
                }
            } else if let Ok(md) = std::fs::metadata(p) {
                total += md.len();
                files.push((p.clone(), name, md.len()));
            }
        }
        if total > MAX_BYTES || files.len() > MAX_FILES {
            self.toast(if ko() {
                format!("복사한 파일이 너무 많거나 큽니다 ({}개, {}) — 클립보드로는 2GB·5000개까지", files.len(), mb(total))
            } else {
                format!("Too many or too large files copied ({}, {}) — the clipboard takes up to 2 GB and 5000 files", files.len(), mb(total))
            });
            log!("클립보드: 이 기기 파일이 너무 큼 ({}개, {}) — 보내지 않음", files.len(), mb(total));
            return Ok(());
        }
        let jid = format!("u{}", self.my_gen);
        self.net.send(json!({"t": "clipup_begin", "id": jid, "dirs": dirs}));
        let r = self.wait("clipup_begin", &jid)?;
        let root = r["root"].as_str().ok_or(tr("호스트 폴더 없음", "no folder on the host"))?.to_string();
        let made: Vec<String> = r["dirs"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        let dir_of: HashMap<&str, &str> = dirs.iter().map(|s| s.as_str()).zip(made.iter().map(|s| s.as_str())).collect();
        let t0 = Instant::now();
        let mut sent = 0u64;
        let n = files.len();
        for (i, (path, rel, size)) in files.iter().enumerate() {
            let (parent, name) = rel.rsplit_once('/').map(|(a, b)| (Some(a), b)).unwrap_or((None, rel.as_str()));
            let dir = match parent {
                Some(pr) => dir_of.get(pr).copied().ok_or_else(|| format!("{}: {pr}", tr("호스트 폴더 없음", "no folder on the host")))?,
                None => root.as_str(),
            };
            let id = format!("{jid}-{i}");
            self.net.send(json!({"t": "ul", "id": id, "dir": dir, "name": name}));
            let r = self.wait("ul", &id)?;
            let url = r["url"].as_str().ok_or(tr("업로드 주소 없음", "no upload address"))?.to_string();
            let base = sent;
            let mut cb = |k: u64| -> bool {
                self.progress(tr("원격으로 파일 보내는 중", "Sending files to the remote PC"), i, n, base + k, total);
                !self.cancelled()
            };
            self.http.upload(&url, path, *size, &mut cb)?;
            sent += size;
        }
        self.net.send(json!({"t": "clipup_done", "id": jid, "top": top, "count": n}));
        let r = self.wait("clipup_done", &jid)?;
        if r["ok"].as_bool() != Some(true) {
            return Err(tr("원격 클립보드에 넣지 못함", "couldn't put them on the remote clipboard").into());
        }
        log!("클립보드: 이 기기 → 원격 파일 {n}개 {} 보냄 ({:.1}초)", mb(total), t0.elapsed().as_secs_f64());
        let _ = self.render.send(Msg::ToastFor(
            if ko() {
                format!("붙여넣기 준비됨: 원격 PC 클립보드에 파일 {}개 — 원격 PC에서 붙여넣으세요 (Ctrl+V)", top.len())
            } else {
                format!("Ready to paste: {} item(s) on the remote PC's clipboard — paste on the remote PC (Ctrl+V)", top.len())
            },
            if self.paste_waiting.swap(false, Ordering::SeqCst) { 6000 } else { 3500 },
        ));
        Ok(())
    }

    // ---------- 원격 → 이 기기 ----------
    fn download(&self, m: Value) -> Result<(), String> {
        let total = m["total"].as_u64().unwrap_or(0);
        let count = m["count"].as_u64().unwrap_or(0);
        if m["too_big"].as_bool() == Some(true) {
            self.toast(if ko() {
                format!("원격에서 복사한 파일이 너무 많거나 큽니다 ({count}개 이상, {} 이상) — 클립보드로는 2GB·5000개까지", mb(total))
            } else {
                format!("Too many or too large files copied on the remote PC ({count}+, {}+) — the clipboard takes up to 2 GB and 5000 files", mb(total))
            });
            log!("클립보드: 원격 파일이 너무 큼 — 받지 않음");
            return Ok(());
        }
        let base = crate::config::dir().join("clip");
        let root = new_root(&base).map_err(|e| format!("{}: {e}", tr("임시 폴더를 만들지 못함", "couldn't create a temporary folder")))?;
        for d in m["dirs"].as_array().into_iter().flatten() {
            if let Some(d) = d.as_str() {
                std::fs::create_dir_all(root.join(safe_rel(d))).map_err(|e| e.to_string())?;
            }
        }
        let items: Vec<&Value> = m["items"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        let n = items.len();
        let t0 = Instant::now();
        let mut got = 0u64;
        for (i, it) in items.iter().enumerate() {
            let (Some(path), Some(rel)) = (it["path"].as_str(), it["rel"].as_str()) else { continue };
            let dest = root.join(safe_rel(rel));
            if let Some(p) = dest.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            let id = format!("d{}-{i}", self.my_gen);
            self.net.send(json!({"t": "dl", "id": id, "path": path}));
            let r = self.wait("dl", &id)?;
            let url = r["url"].as_str().ok_or(tr("다운로드 주소 없음", "no download address"))?.to_string();
            let base = got;
            let mut cb = |k: u64| -> bool {
                self.progress(tr("원격에서 파일 받는 중", "Receiving files from the remote PC"), i, n, base + k, total);
                !self.cancelled()
            };
            got += self.http.download(&url, &dest, &mut cb)?;
        }
        let top: Vec<PathBuf> = m["top"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .map(|s| root.join(safe_rel(s)))
            .filter(|p| p.exists())
            .collect();
        if top.is_empty() {
            return Err(tr("받은 파일이 없음", "no files received").into());
        }
        if self.cancelled() {
            return Err("취소".into());
        }
        log!("클립보드: 원격 → 이 기기 파일 {n}개 {} 받음 ({:.1}초)", mb(got), t0.elapsed().as_secs_f64());
        *self.done.lock().unwrap() = Some(top);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(windows::Win32::Foundation::HWND(self.hwnd as *mut _)),
                WM_APP_CLIPFILES,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
        Ok(())
    }
}

/// 새 임시 폴더 (오래된 것은 최근 3개만 남기고 지운다)
fn new_root(base: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(base)?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(base)?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    old.sort();
    if old.len() > 3 {
        for d in &old[..old.len() - 3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let root = base.join(format!("{secs}"));
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

// ---------- 아주 작은 HTTP 클라이언트 (호스트의 /ul, /dl 전용) ----------
trait Conn: Read + Write + Send {}
impl<T: Read + Write + Send> Conn for T {}

struct Http {
    hostport: String,
    host: String,
    addr: String,
    tls: Tls,
}

impl Http {
    fn new(url: &str, tls: Tls) -> Http {
        let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
        let hostport = rest.split('/').next().unwrap_or(rest).to_string();
        let host = hostport.rsplit_once(':').map(|(h, _)| h).unwrap_or(&hostport).trim_matches(['[', ']']).to_string();
        let port = if scheme == "https" { 443 } else { 80 };
        let addr = if hostport.contains(':') && !hostport.ends_with(']') { hostport.clone() } else { format!("{hostport}:{port}") };
        Http { hostport, host, addr, tls }
    }

    fn connect(&self) -> Result<Box<dyn Conn>, String> {
        use std::net::ToSocketAddrs;
        let sa = self.addr.to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or(tr("주소를 찾지 못함", "address not found"))?;
        let tcp = std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(8)).map_err(|e| e.to_string())?;
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
        let _ = tcp.set_nodelay(true);
        match &self.tls {
            Tls::Plain => Ok(Box::new(tcp)),
            Tls::Verify => {
                let c = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
                Ok(Box::new(c.connect(&self.host, tcp).map_err(|e| e.to_string())?))
            }
            Tls::Pin(fp) => {
                let c = native_tls::TlsConnector::builder()
                    .danger_accept_invalid_certs(true)
                    .danger_accept_invalid_hostnames(true)
                    .build()
                    .map_err(|e| e.to_string())?;
                let s = c.connect(&self.host, tcp).map_err(|e| e.to_string())?;
                let ok = s
                    .peer_certificate()
                    .ok()
                    .flatten()
                    .and_then(|c| c.to_der().ok())
                    .map(|der| Sha256::digest(&der).as_slice() == fp.as_slice())
                    .unwrap_or(false);
                if !ok {
                    return Err(tr("호스트 인증서가 저장된 것과 다릅니다", "the host certificate differs from the saved one").into());
                }
                Ok(Box::new(s))
            }
        }
    }

    /// 응답 머리 읽기 → (상태 코드, Content-Length, 머리 뒤에 이미 읽은 본문)
    fn read_head(c: &mut dyn Conn) -> Result<(u32, Option<u64>, bool, Vec<u8>), String> {
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        loop {
            let n = c.read(&mut tmp).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(tr("응답이 중간에 끊김", "the response was cut off").into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                let rest = buf[i + 4..].to_vec();
                let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                let mut len = None;
                let mut chunked = false;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
                        if k == "content-length" {
                            len = v.parse().ok();
                        } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                            chunked = true;
                        }
                    }
                }
                return Ok((status, len, chunked, rest));
            }
            if buf.len() > 64 * 1024 {
                return Err(tr("응답 머리가 너무 김", "response header too long").into());
            }
        }
    }

    fn upload(&self, path_url: &str, file: &Path, size: u64, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), String> {
        let mut f = std::fs::File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut c = self.connect()?;
        let head = format!(
            "POST {path_url} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n",
            self.hostport
        );
        c.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut done = 0u64;
        while done < size {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(tr("파일이 보내는 중에 짧아짐", "the file got shorter while sending").into());
            }
            let n = n.min((size - done) as usize);
            c.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            done += n as u64;
            if !progress(done) {
                return Err("취소".into());
            }
        }
        c.flush().map_err(|e| e.to_string())?;
        let (status, _, _, mut body) = Self::read_head(&mut *c)?;
        let _ = c.read_to_end(&mut body);
        if status != 200 {
            let msg = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["error"].as_str().map(String::from));
            return Err(msg.unwrap_or_else(|| format!("HTTP {status}")));
        }
        Ok(())
    }

    fn download(&self, path_url: &str, dest: &Path, progress: &mut dyn FnMut(u64) -> bool) -> Result<u64, String> {
        let mut c = self.connect()?;
        let head = format!("GET {path_url} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", self.hostport);
        c.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
        let (status, len, chunked, first) = Self::read_head(&mut *c)?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        if chunked {
            return Err(tr("chunked 응답은 지원하지 않음", "chunked responses aren't supported").into());
        }
        let part = dest.with_extension(format!(
            "{}part",
            dest.extension().map(|e| format!("{}.", e.to_string_lossy())).unwrap_or_default()
        ));
        let mut f = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
        let mut got = 0u64;
        let r: Result<(), String> = (|| {
            if !first.is_empty() {
                f.write_all(&first).map_err(|e| e.to_string())?;
                got += first.len() as u64;
            }
            let mut buf = vec![0u8; 256 * 1024];
            while len.is_none_or(|l| got < l) {
                let n = c.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                got += n as u64;
                if !progress(got) {
                    return Err("취소".into());
                }
            }
            if let Some(l) = len {
                if got < l {
                    return Err(tr("받는 중에 끊김", "cut off while receiving").into());
                }
            }
            Ok(())
        })();
        drop(f);
        if let Err(e) = r {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        let _ = std::fs::remove_file(dest);
        std::fs::rename(&part, dest).map_err(|e| e.to_string())?;
        Ok(got)
    }
}

// ---------- 클립보드 파일 목록 형식 (CF_HDROP = DROPFILES + 이름들, 끝에 빈 이름) ----------

/// 파일 목록 → CF_HDROP 메모리 (SetClipboardData에 넘기면 클립보드 것이 된다)
pub fn make_hdrop(paths: &[PathBuf]) -> windows::core::Result<windows::Win32::Foundation::HGLOBAL> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{FALSE, GlobalFree, POINT, TRUE};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::DROPFILES;
    let mut names: Vec<u16> = Vec::new();
    for p in paths {
        names.extend(p.as_os_str().encode_wide());
        names.push(0);
    }
    names.push(0);
    let hdr = std::mem::size_of::<DROPFILES>();
    unsafe {
        let hg = GlobalAlloc(GMEM_MOVEABLE, hdr + names.len() * 2)?;
        let p = GlobalLock(hg) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(hg));
            return Err(windows::core::Error::from_thread());
        }
        let df = DROPFILES { pFiles: hdr as u32, pt: POINT::default(), fNC: FALSE, fWide: TRUE };
        std::ptr::write_unaligned(p as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(names.as_ptr() as *const u8, p.add(hdr), names.len() * 2);
        let _ = GlobalUnlock(hg);
        Ok(hg)
    }
}

/// CF_HDROP → 파일 목록
pub fn read_hdrop(hd: windows::Win32::UI::Shell::HDROP) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::UI::Shell::DragQueryFileW;
    let mut out = Vec::new();
    unsafe {
        let n = DragQueryFileW(hd, 0xFFFF_FFFF, None);
        for i in 0..n {
            let len = DragQueryFileW(hd, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
            out.push(PathBuf::from(std::ffi::OsString::from_wide(&buf[..got.min(len)])));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_round_trip() {
        let paths: Vec<PathBuf> = vec![
            r"C:\Users\사용자\Downloads\폴더 A".into(),
            r"C:\임시\문서 (1).txt".into(),
            r"\server\share\a.bin".into(),
        ];
        let hg = make_hdrop(&paths).unwrap();
        let got = read_hdrop(windows::Win32::UI::Shell::HDROP(hg.0));
        unsafe {
            let _ = windows::Win32::Foundation::GlobalFree(Some(hg));
        }
        assert_eq!(got, paths);
    }

    #[test]
    fn safe_rel_strips_escapes() {
        assert_eq!(safe_rel("../a/./b:c/d."), PathBuf::from("a").join("b_c").join("d"));
        assert_eq!(safe_rel("폴더 A/하위/작은.txt"), PathBuf::from("폴더 A").join("하위").join("작은.txt"));
    }
}
