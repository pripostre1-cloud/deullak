//! 접속한 기기가 넘겨준 중계 서버 설정을 받는다 (보기에서 두 번 눌러 확인한 것, viewer/src/noticeui.rs).
//! 저장하고 나서 호스트를 다시 시작하지 않고 바로 등록하므로 보고 있던 화면이 끊기지 않는다.
//!
//! 연결 문자열에는 중계 서버의 열쇠가 들어 있다 → 로그, 오류 글, 보기에 보내는 답 어디에도 넣지 않는다.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use viewer::lang::Lang;

use crate::pipe::PipeErrorKind;
use crate::server::App;

/// 저장한 뒤 중계 서버의 답을 이만큼 기다려 준다 (연결하는 데 10초까지 걸린다)
const JOIN_WAIT: Duration = Duration::from_secs(15);

/// 받지 않은 까닭
#[derive(Clone, Debug, PartialEq)]
pub enum Refuse {
    /// 지금 조작하는 접속이 아님
    Denied,
    /// 이미 중계 서버가 정해져 있음 (덮어쓰지 않는다)
    HasRelay,
    /// 연결 문자열이 틀림
    Bad,
    /// 저장하지 못함 (보일 글)
    NotSaved(String),
}

impl Refuse {
    pub fn code(&self) -> &'static str {
        match self {
            Refuse::Denied => "denied",
            Refuse::HasRelay => "has_relay",
            Refuse::Bad => "bad",
            Refuse::NotSaved(_) => "not_saved",
        }
    }

    pub fn text(&self, lang: Lang) -> String {
        match self {
            Refuse::Denied => lang.pick("조작 권한이 없는 접속입니다.", "This connection does not have control permission.").into(),
            Refuse::HasRelay => lang
                .pick(
                    "원격 PC에 이미 중계 서버가 정해져 있어서 그대로 두었습니다. 바꾸려면 원격 PC의 들락 → 설정에서 바꾸세요.",
                    "The remote PC already has a relay server, so nothing was changed. To change it, use Settings in Deullak on the remote PC.",
                )
                .into(),
            Refuse::Bad => relay::RelayError::BadString.text(lang == Lang::Ko),
            Refuse::NotSaved(why) => why.clone(),
        }
    }
}

/// 이 폴더의 설정에 중계 서버가 없을 때만 넣는다 (보는 것과 넣는 것을 한 번에 해서 그사이 정해진 것을 덮어쓰지 않는다)
pub fn put(dir: &Path, s: &str, lang: Lang) -> Result<(), Refuse> {
    let cfg = relay::RelayCfg::parse(s).map_err(|_| Refuse::Bad)?;
    // 깨진 설정 파일은 고칠 때 새로 시작되어 접속 비밀번호까지 잃는다. 멀리서는 되돌릴 수 없으므로 하지 않는다
    if let Some(e) = crate::config::problem(dir) {
        return Err(Refuse::NotSaved(e.text(lang)));
    }
    let mut had = false;
    crate::config::update(dir, |v| {
        had = v.get("relay").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        if !had {
            v.insert("relay".into(), cfg.string().into());
        }
    })
    .map_err(|e| Refuse::NotSaved(e.text(lang)))?;
    if had { Err(Refuse::HasRelay) } else { Ok(()) }
}

/// 제어 파이프 `give_relay`의 답. 화면 에이전트가 이어서 등록하므로 호스트를 다시 시작하지 않는다
pub fn put_reply(dir: &Path, s: &str, lang: Lang) -> Value {
    match put(dir, s, lang) {
        Ok(()) => {
            info!("접속한 기기가 넘겨준 중계 서버 설정을 저장함 (제어 파이프)");
            json!({"ok": true})
        }
        Err(e) => json!({"ok": false, "code": e.code(), "error": e.text(lang)}),
    }
}

/// 호스팅 탭에서 바꿀 때와 같은 자리에 저장한다: 서비스가 띄운 호스트면 서비스에 부탁하고, 아니면 이 호스트의 폴더에 (막히는 함수)
fn save(dir: &Path, s: &str, lang: Lang) -> Result<(), Refuse> {
    if !crate::user::is_system() {
        put(dir, s, lang)?;
        // 설치 없이 호스팅: 들락 창이 시작할 때마다 이 기기의 설정으로 덮으므로 거기에도 넣는다
        if dir == crate::config::user_host_dir() {
            viewer::store::update(|st| {
                if st.viewer.relay.trim().is_empty() {
                    st.viewer.relay = s.trim().to_string();
                }
            });
        }
        return Ok(());
    }
    let r = crate::pipe::request_timeout(&json!({"cmd": "give_relay", "relay": s, "lang": lang.code()}), crate::pipe::DEFAULT_TIMEOUT);
    match r {
        Ok(v) if v["ok"] == true => Ok(()),
        Ok(v) => Err(match v["code"].as_str() {
            Some("has_relay") => Refuse::HasRelay,
            Some("bad") => Refuse::Bad,
            _ => Refuse::NotSaved(v["error"].as_str().unwrap_or("?").to_string()),
        }),
        // 답을 받지 못했으면 저장됐을 수도 있다. 다시 하면 이미 있다고 나오므로 덮어쓸 일은 없다
        Err(e) if e.kind == PipeErrorKind::NoReply => Err(Refuse::NotSaved(
            lang.pick("저장했는지 원격 PC의 서비스에서 답을 받지 못했습니다. 원격 PC의 들락 → 설정에서 확인하세요.", "The remote PC's service didn't say whether it was saved. Check Settings in Deullak on the remote PC.").into(),
        )),
        Err(e) => Err(Refuse::NotSaved(e.msg)),
    }
}

/// `give_relay`를 받음: 저장한 뒤 등록한다. 보기에는 저장한 것과 등록된 것을 따로 알린다 (`give_relay_result`)
pub async fn receive(app: Arc<App>, s: String, can_control: bool, lang: Lang, send: impl Fn(Value)) {
    let refuse = |e: Refuse| {
        warn!("중계 서버 설정을 넘겨받지 않음: {}", e.code());
        send(json!({"t": "give_relay_result", "saved": false, "reason": e.code(), "msg": e.text(lang)}));
    };
    if !can_control {
        return refuse(Refuse::Denied);
    }
    let Ok(rc) = relay::RelayCfg::parse(&s) else { return refuse(Refuse::Bad) };
    // 먼저 자리를 잡는다 → 거의 같이 온 두 번째 것은 이미 있는 것으로 본다
    if app.relay_set.swap(true, Ordering::AcqRel) {
        return refuse(Refuse::HasRelay);
    }
    let dir = app.data_dir.clone();
    match tokio::task::spawn_blocking(move || save(&dir, &s, lang)).await.unwrap_or_else(|_| Err(Refuse::NotSaved(String::new()))) {
        Ok(()) => {}
        Err(e) => {
            app.relay_set.store(e == Refuse::HasRelay, Ordering::Release);
            return refuse(e);
        }
    }
    info!("접속한 기기에서 중계 서버 설정을 넘겨받음 → 등록 시작");
    send(json!({"t": "give_relay_result", "saved": true, "state": "connecting"}));
    app.join_relay(rc);
    let end = Instant::now() + JOIN_WAIT;
    let (state, id, why) = loop {
        let r = app.relay.lock().unwrap().clone();
        let state = r["state"].as_str().unwrap_or("off").to_string();
        let text = |k: &str| r[k].as_str().unwrap_or("").to_string();
        if state == "connected" || state == "error" {
            break (state, text("id"), text(lang.pick("error", "en")));
        }
        if Instant::now() > end {
            break ("error".into(), text("id"), lang.pick("중계 서버의 답이 늦어지고 있습니다", "The relay server is taking long to answer").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    send(json!({"t": "give_relay_result", "saved": true, "state": state, "id": id, "msg": why}));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("deullak-give-{}", crate::config::token(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 비어 있을 때만 넣고, 다른 설정과 접속 비밀번호는 그대로 둔다
    #[test]
    fn a_relay_is_saved_only_where_there_is_none() {
        let d = dir();
        crate::config::update(&d, |v| {
            v.insert("password_hash".into(), "scrypt$a$b".into());
            v.insert("port".into(), 9443.into());
            v.insert("custom".into(), json!({"keep": [1, 2]}));
            v.insert("relay".into(), " ".into());
        })
        .unwrap();
        let read = || serde_json::from_str::<Value>(&std::fs::read_to_string(d.join("config.json")).unwrap()).unwrap();
        let (first, second) = (format!("relay.example.com#{}", relay::proto::new_key()), format!("other.example.com#{}", relay::proto::new_key()));
        // 잘못된 문자열은 저장하지 않고, 오류 글에 받은 글이 들어가지 않는다
        for bad in ["", "relay.example.com", "relay.example.com#short", "#AAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
            let e = put(&d, bad, Lang::Ko).unwrap_err();
            assert_eq!(e, Refuse::Bad);
            assert!(bad.is_empty() || !put_reply(&d, bad, Lang::En).to_string().contains(bad));
        }
        assert_eq!(read()["relay"], " ");
        assert_eq!(put_reply(&d, &first, Lang::Ko), json!({"ok": true}));
        let saved = read();
        assert_eq!((&saved["port"], &saved["custom"], &saved["password_hash"]), (&json!(9443), &json!({"keep": [1, 2]}), &json!("scrypt$a$b")));
        let want = relay::RelayCfg::parse(&first).unwrap();
        assert!(relay::RelayCfg::parse(crate::config::load(&d).relay.as_deref().unwrap()).unwrap() == want);
        // 이미 있으면 덮어쓰지 않는다. 같은 내용으로 다시 쓰지도 않는다
        let p = d.join("config.json");
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
        let r = put_reply(&d, &second, Lang::Ko);
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("has_relay")));
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), old);
        assert!(!r.to_string().contains(&second) && read() == saved);
        // 깨진 설정 파일은 새로 시작하지 않는다 (접속 비밀번호를 잃으면 다시 들어올 수 없다)
        std::fs::write(d.join("config.json"), "{broken").unwrap();
        assert!(matches!(put(&d, &first, Lang::Ko), Err(Refuse::NotSaved(e)) if !e.is_empty()));
        assert_eq!(std::fs::read_to_string(d.join("config.json")).unwrap(), "{broken");
        let _ = std::fs::remove_dir_all(d);
    }
}
