//! 메인 창 · 설정 탭: 언어, 원격 화면 기본값, 인터넷 너머 연결(중계 서버), 이 PC를 중계 서버로, 정보

use super::*;
use style::{
    I_INFO, copy_button, dot, group, ico, page_title, pal, row, row_sep, row_with, section_title,
    toggle,
};

/// 묶음(`group`) 안의 펼쳐진 영역·자유 배치 칸 (여백과 줄 간격 복원)
fn group_body<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            add(ui)
        })
        .inner
}

/// 같은 `group` 안의 `style::row`들이 `ui.id()`를 공유하지 않도록 고유 ID로 감싼다
fn srow<R>(ui: &mut egui::Ui, id: impl std::hash::Hash, title: &str, desc: Option<&str>, control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.push_id(id, |ui| row(ui, title, desc, control)).inner
}

/// 같은 `group` 안의 `style::row_with`들이 `ui.id()`를 공유하지 않도록 고유 ID로 감싼다
fn srow_with<R>(ui: &mut egui::Ui, id: impl std::hash::Hash, left: impl FnOnce(&mut egui::Ui), control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.push_id(id, |ui| row_with(ui, left, control)).inner
}

impl Main {
    pub(super) fn ui_settings(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let p_col = pal(ui.visuals());
        page_title(
            ui,
            tr("설정", "Settings"),
            Some(tr(
                "원격 화면 기본값과 인터넷 너머 연결을 정합니다",
                "Configure remote screen defaults and internet connections",
            )),
        );

        let mut p = self.store.viewer.clone();

        // ① 일반 (언어)
        section_title(ui, tr("일반", "General"));
        group(ui, |ui| {
            srow(ui, "set_lang", "언어 / Language", None, |ui| {
                let name = |c: &str| match c {
                    "ko" => "한국어".to_string(),
                    "en" => "English".to_string(),
                    _ => tr("자동 (Windows 언어)", "Auto (Windows language)").to_string(),
                };
                egui::ComboBox::from_id_salt("lang").selected_text(name(&p.lang)).show_ui(ui, |ui| {
                    for c in ["auto", "ko", "en"] {
                        ui.selectable_value(&mut p.lang, c.to_string(), name(c));
                    }
                });
            });
        });

        // ② 원격 화면 기본값
        section_title(ui, tr("원격 화면 기본값", "Remote screen defaults"));
        ui.add(
            egui::Label::new(hint(tr(
                "연결하는 모든 컴퓨터에 적용됩니다. 원격 화면 창의 설정 막대에서 바꿔도 여기에 저장됩니다.",
                "Applies to every computer you connect to. Changes made in the remote screen window's settings bar are saved here too.",
            )))
            .wrap(),
        );
        ui.add_space(4.0);
        group(ui, |ui| {
            srow(ui, "set_fps", "FPS", None, |ui| {
                egui::ComboBox::from_id_salt("fps")
                    .selected_text(if p.fps == 0 {
                        tr("자동 (이 기기 화면 주사율)", "Auto (this display's refresh rate)").to_string()
                    } else {
                        format!("{} fps", p.fps)
                    })
                    .show_ui(ui, |ui| {
                        for f in FPS {
                            let t = if f == 0 {
                                tr("자동 (이 기기 화면 주사율)", "Auto (this display's refresh rate)").to_string()
                            } else {
                                format!("{f} fps")
                            };
                            ui.selectable_value(&mut p.fps, f, t);
                        }
                    });
            });
            row_sep(ui);
            srow(ui, "set_bitrate", tr("화질", "Quality"), None, |ui| {
                egui::ComboBox::from_id_salt("bitrate").selected_text(format!("{} Mbps", p.bitrate)).show_ui(ui, |ui| {
                    for b in BITRATES {
                        ui.selectable_value(&mut p.bitrate, b, format!("{b} Mbps"));
                    }
                });
            });
            row_sep(ui);
            srow(ui, "set_codec", tr("코덱", "Codec"), None, |ui| {
                let cur = CODECS.iter().find(|c| c.0 == p.codec).map(|c| c.1).unwrap_or("H.264");
                egui::ComboBox::from_id_salt("codec").selected_text(cur).show_ui(ui, |ui| {
                    for (k, name) in CODECS {
                        ui.selectable_value(&mut p.codec, k.to_string(), name);
                    }
                });
            });
            row_sep(ui);
            srow(ui, "set_audio", tr("소리 듣기", "Play sound"), None, |ui| {
                ui.add(toggle(&mut p.audio));
            });
            row_sep(ui);
            srow(
                ui,
                "set_syskeys",
                tr("시스템 키 보내기", "Send system keys"),
                Some(tr("Alt+Tab, Windows 키 등", "Alt+Tab, Windows key, …")),
                |ui| {
                    ui.add(toggle(&mut p.syskeys));
                },
            );
            row_sep(ui);
            srow(
                ui,
                "set_vsync",
                tr("수직 동기", "Vsync"),
                Some(tr("화면 찢김이 없어지는 대신 지연이 조금 늘어납니다", "Eliminates tearing, adds a little latency")),
                |ui| {
                    ui.add(toggle(&mut p.vsync));
                },
            );
            row_sep(ui);
            srow(
                ui,
                "set_stats",
                tr("통계 표시", "Show statistics"),
                Some(tr("지연·fps를 화면 위에", "Overlay latency and fps on screen")),
                |ui| {
                    ui.add(toggle(&mut p.stats));
                },
            );
        });
        if p != self.store.viewer {
            if p.lang != self.store.viewer.lang {
                lang::set(lang::Lang::resolve(&p.lang)); // 메인 창은 바로, 원격 화면 창은 다음에 열 때부터
            }
            // (중계 서버는 여기서 바꾸지 않는다. 이 창이 아직 읽지 못한 것을 지우지 않게 파일의 것을 둔다)
            let q = p.clone();
            self.store = store::update(|s| s.viewer = store::Prefs { relay: std::mem::take(&mut s.viewer.relay), ..q });
        }

        // ③ 인터넷 너머 연결 (중계 서버)
        self.ui_relay(ui, &ctx);

        // ④ 이 PC를 중계 서버로 (설치된 호스팅에서만)
        match self.status.clone() {
            Some(Ok(v)) => self.ui_relay_server(ui, &ctx, &v),
            _ => {
                section_title(ui, tr("이 PC를 중계 서버로", "Use this PC as the relay server"));
                group(ui, |ui| {
                    group_body(ui, |ui| {
                        ui.add(
                            egui::Label::new(hint(tr(
                                "이 PC에 호스팅을 설치하면 쓸 수 있습니다 (‘이 PC 호스팅’ 탭).",
                                "Available once hosting is installed on this PC (see the ‘Host this PC’ tab).",
                            )))
                            .wrap(),
                        );
                    });
                });
            }
        }

        // ⑤ 정보
        section_title(ui, tr("정보", "About"));
        group(ui, |ui| {
            srow(ui, "about_ver", tr("들락 버전", "Deullak version"), None, |ui| {
                ui.label(RichText::new(env!("CARGO_PKG_VERSION")).monospace().color(p_col.weak));
            });
            row_sep(ui);
            srow(ui, "about_logs", tr("원격 화면 로그", "Remote screen logs"), None, |ui| {
                if ui.button(tr("폴더 열기", "Open folder")).clicked() {
                    let d = store::dir().join("logs");
                    let _ = std::fs::create_dir_all(&d);
                    let _ = std::process::Command::new("explorer").arg(d).spawn();
                }
            });
            row_sep(ui);
            srow(ui, "about_dir", tr("설정 폴더", "Settings folder"), None, |ui| {
                if ui.button(tr("폴더 열기", "Open folder")).clicked() {
                    let _ = std::process::Command::new("explorer").arg(store::dir()).spawn();
                }
            });
        });
    }

    /// 설정 탭: 인터넷 너머 연결 묶음 (접속할 때와 이 PC를 호스팅할 때 둘 다)
    fn ui_relay(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = pal(ui.visuals());
        section_title(ui, tr("인터넷 너머 연결", "Connect over the internet"));
        let mut save = false;
        let mut test = false;
        let mut forget = false;
        let edit = group(ui, |ui| {
            group_body(ui, |ui| {
                ui.label(RichText::new(tr("중계 서버", "Relay server")).size(14.5));
                ui.add(
                    egui::Label::new(
                        RichText::new(tr(
                            "다른 네트워크의 PC와 공유기·방화벽 설정 없이 연결합니다. 내가 운영하는 중계 서버의 연결 문자열(주소:포트#키)을 넣으세요. 이 PC에서 접속할 때와 이 PC를 호스팅할 때 둘 다 씁니다.",
                            "Connect with PCs on other networks without router or firewall setup. Enter your own relay server's connection string (address:port#key). It's used both for connecting from this PC and for hosting this PC.",
                        ))
                        .size(12.5)
                        .color(p.weak),
                    )
                    .wrap(),
                );
                // 처음이거나 밖에서 바뀌었으면(설치 없이 호스팅하다가 넘겨받음) 칸도 바꾼다. 넣는 중인 글은 그대로 둔다
                if self.relay_saved != self.store.viewer.relay {
                    let old = std::mem::replace(&mut self.relay_saved, self.store.viewer.relay.clone());
                    if self.relay_edit == old {
                        self.relay_edit = self.relay_saved.clone();
                    }
                }
                ui.add_space(2.0);
                let mut edit = String::new();
                let mut parsed = None;
                ui.horizontal(|ui| {
                    let reserve = if self.relay_testing { 280.0 } else { 255.0 };
                    let edit_w = (ui.available_width() - reserve).max(180.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_edit)
                            .password(!self.relay_show)
                            .hint_text("myhome.iptime.org:8444#…")
                            .desired_width(edit_w),
                    );
                    ui.checkbox(&mut self.relay_show, tr("보기", "Show"));
                    edit = self.relay_edit.trim().to_string();
                    parsed = (!edit.is_empty()).then(|| relay::RelayCfg::parse(&edit));
                    let valid = !matches!(parsed, Some(Err(_)));
                    let changed = edit != self.store.viewer.relay.trim();
                    if ui.add_enabled(changed && valid && self.busy.is_none(), primary(ui, tr("저장", "Save"))).clicked() {
                        save = true;
                    }
                    if ui
                        .add_enabled(!edit.is_empty() && valid && !self.relay_testing, egui::Button::new(tr("연결 시험", "Test")))
                        .clicked()
                    {
                        test = true;
                    }
                    if self.relay_testing {
                        ui.spinner();
                    }
                });
                match &parsed {
                    Some(Err(e)) => ui.add(egui::Label::new(RichText::new(e.text(ko())).color(ORANGE).size(13.0)).wrap()),
                    Some(Ok(c)) => ui.label(hint(format!("{}: {}", tr("주소", "Address"), c.addr))),
                    None => ui.label(hint(tr(
                        "설정 안 함 — 직접 연결(같은 네트워크·VPN)만 씁니다.",
                        "Not set — direct connections only (same network, VPN).",
                    ))),
                };
                if let Some((ok, text)) = &self.relay_test {
                    ui.add(egui::Label::new(RichText::new(text).color(if *ok { GREEN } else { RED }).size(13.0)).wrap());
                }
                if let Some((addr, admin)) = self.host_only_relay() {
                    ui.add_space(4.0);
                    let text = if ko() {
                        format!("이 PC의 호스트에는 중계 서버({addr})가 따로 들어 있습니다. 다른 기기에서 넘겨받았거나 이 PC의 다른 사용자가 넣은 것이고, 이 PC를 호스팅할 때만 씁니다.")
                    } else {
                        format!("This PC's host has its own relay server ({addr}), handed over from another device or set by another user of this PC. It's used only for hosting this PC.")
                    };
                    ui.add(egui::Label::new(RichText::new(text).size(13.0).color(p.weak)).wrap());
                    let b = ui.add_enabled(admin && self.busy.is_none(), egui::Button::new(tr("호스트에서 지우기", "Remove from the host")));
                    let b = if admin { b } else { b.on_disabled_hover_text(tr("이 PC의 관리자 계정으로 로그인해야 지울 수 있습니다.", "Removing it requires an administrator account on this PC.")) };
                    if b.clicked() {
                        forget = true;
                    }
                }
                ui.add(
                    egui::Label::new(hint(tr(
                        "연결 방식은 연결 탭에서 연결할 때 컴퓨터마다 고릅니다.",
                        "You choose how to connect for each computer in the Connect tab.",
                    )))
                    .wrap(),
                );
                edit
            })
        });
        if save {
            self.save_relay(ctx, edit.clone());
        }
        if test {
            self.test_relay(ctx, edit);
        }
        if forget {
            self.action(ctx, tr("중계 서버 설정", "Relay server"), json!({"cmd": "set_relay", "relay": ""}));
        }
    }

    /// 이 기기의 설정에는 없고 이 PC의 호스트에만 있는 중계 서버(원격 화면 창에서 넘겨받았거나 다른 사용자가 넣은 것) → 주소, 지울 권한이 있는지
    fn host_only_relay(&self) -> Option<(String, bool)> {
        let Some(Ok(v)) = &self.status else { return None };
        // (이 PC가 중계 서버면 이 PC의 호스트는 늘 자기 중계 서버에 붙어 있다)
        let theirs = self.store.viewer.relay.trim().is_empty() && v["relay"]["set"] == true && v["relay_server"]["enabled"] != true;
        theirs.then(|| (v["relay"]["addr"].as_str().unwrap_or("?").to_string(), v["admin"] == true))
    }

    /// 중계 서버 저장: 이 기기(접속)와 이 PC의 호스트(설치형·임시·일반 권한) 모두
    fn save_relay(&mut self, ctx: &egui::Context, s: String) {
        let s2 = s.clone();
        self.store = store::update(|st| st.viewer.relay = s2);
        self.relay_test = None;
        // 설치 없이(일반 권한) 호스팅 중이면 새 설정으로 다시 띄운다 (비밀번호는 그대로)
        if let Some(p) = self.portable.as_ref().filter(|p| p.mode == Mode::User && !p.starting) {
            let pw = p.pw.clone();
            self.change_portable_pw(ctx, pw);
        }
        match &self.status {
            // 이 PC가 중계 서버면 이 PC의 호스트는 그 중계 서버에 127.0.0.1로 붙어 있으므로 건드리지 않는다
            Some(Ok(v)) if v["relay_server"]["enabled"].as_bool() == Some(true) => {
                self.note(tr("저장했습니다", "Saved"), false);
            }
            Some(Ok(v)) if v["admin"].as_bool() == Some(true) => {
                self.action(ctx, tr("중계 서버 설정", "Relay server"), json!({"cmd": "set_relay", "relay": s}));
            }
            _ => self.note(tr("저장했습니다", "Saved"), false),
        }
    }

    /// 연결 시험: 아무도 쓰지 않는 ID로 접속해 본다 → "그런 호스트 없음"이면 서버에 닿았고 키도 맞은 것
    fn test_relay(&mut self, ctx: &egui::Context, s: String) {
        self.relay_testing = true;
        self.relay_test = None;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match relay::RelayCfg::parse(&s) {
                Err(e) => Err(e.text(ko())),
                Ok(cfg) => match relay::client::dial_blocking(&cfg, "000000000") {
                    Err(relay::RelayError::Offline) | Ok(_) => {
                        Ok(tr("중계 서버에 연결됐고 키도 맞습니다", "Reached the relay server and the key matches").to_string())
                    }
                    Err(e) => Err(e.text(ko())),
                },
            };
            let _ = tx.send(Msg::RelayTest(r));
            ctx.request_repaint();
        });
    }

    /// 설정 탭: 이 PC를 중계 서버로 묶음 (설치된 호스팅에서만)
    fn ui_relay_server(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, v: &Value) {
        let rs = &v["relay_server"];
        if !rs.is_object() {
            return;
        }
        self.refresh_addrs(ctx);
        let admin = v["admin"].as_bool() == Some(true);
        let can = admin && self.busy.is_none();
        let p = pal(ui.visuals());

        if !self.rs_init {
            self.rs_port = rs["port"].as_u64().unwrap_or(relay::proto::DEFAULT_PORT as u64).to_string();
            self.rs_public = rs["public"].as_str().unwrap_or("").to_string();
            self.rs_init = true;
        }
        let enabled = rs["enabled"].as_bool() == Some(true);
        let port: Option<u16> = self.rs_port.trim().parse().ok().filter(|p| *p >= 1024);
        let dirty = port.is_some_and(|p| Some(p as u64) != rs["port"].as_u64()) || self.rs_public.trim() != rs["public"].as_str().unwrap_or("");
        let lan = self
            .addrs
            .iter()
            .find(|a| !a.tailscale)
            .map(|a| a.ip.to_string())
            .unwrap_or_else(|| tr("이 PC의 IP", "this PC's IP").into());

        section_title(ui, tr("이 PC를 중계 서버로", "Use this PC as the relay server"));
        let mut act: Option<(&'static str, Value)> = None;
        let mut copied = false;
        let mut use_here: Option<String> = None;

        group(ui, |ui| {
            srow(
                ui,
                "rs_enable",
                tr("중계 서버 켜기", "Turn on the relay server"),
                Some(tr(
                    "이 PC가 늘 켜져 있으면 중계 서버를 겸할 수 있습니다. 다른 네트워크의 기기가 들어오려면 공유기에서 이 포트를 이 PC로 넘겨 줘야 합니다(포트포워딩).",
                    "If this PC is always on, it can also be the relay server. For devices on other networks to reach it, forward this port to this PC on your router.",
                )),
                |ui| {
                    let mut on = enabled;
                    if ui.add_enabled(can && port.is_some(), toggle(&mut on)).changed() {
                        act = Some((
                            tr("중계 서버", "Relay server"),
                            json!({"cmd": "set_relay_server", "enabled": on, "port": port.unwrap_or(relay::proto::DEFAULT_PORT), "public": self.rs_public.trim()}),
                        ));
                    }
                },
            );
            row_sep(ui);
            srow(
                ui,
                "rs_port",
                tr("포트", "Port"),
                Some(tr("1024 이상의 포트 번호 (기본 8444)", "Port number 1024 or higher (default 8444)")),
                |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.rs_port).desired_width(90.0));
                },
            );
            row_sep(ui);
            srow(
                ui,
                "rs_public",
                tr("외부 주소", "Public address"),
                Some(tr(
                    "공유기의 DDNS 이름(ipTIME이면 ○○○.iptime.org)이나 공인 IP. 연결 문자열에 들어갑니다.",
                    "Your router's dynamic DNS name or your public IP. It goes into the connection string.",
                )),
                |ui| {
                    // 오른쪽에서 왼쪽 배치: 적용 단추 먼저, 입력 칸 나중
                    if ui.add_enabled(can && dirty && port.is_some(), egui::Button::new(tr("적용", "Apply"))).clicked() {
                        act = Some((
                            tr("중계 서버", "Relay server"),
                            json!({"cmd": "set_relay_server", "port": port.unwrap_or(relay::proto::DEFAULT_PORT), "public": self.rs_public.trim()}),
                        ));
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.rs_public)
                            .hint_text(tr("예: myhome.iptime.org", "e.g. myhome.example.net"))
                            .desired_width(180.0),
                    );
                },
            );

            if !enabled {
                return;
            }

            // 실행 상태 + 키 새로 만들기
            row_sep(ui);
            let rport = rs["port"].as_u64().unwrap_or(0);
            srow_with(
                ui,
                "rs_status",
                |ui| {
                    if rs["running"].as_bool() == Some(true) {
                        let m = if ko() {
                            format!("실행 중 · 포트 {rport} · 등록된 호스트 {} · 중계 중인 연결 {}", rs["hosts"], rs["sessions"])
                        } else {
                            format!("Running · port {rport} · {} hosts registered · {} relayed connections", rs["hosts"], rs["sessions"])
                        };
                        ui.horizontal_wrapped(|ui| {
                            dot(ui, GREEN);
                            ui.label(RichText::new(m).size(13.5));
                        });
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "{}: {}",
                                    tr("중계 서버가 돌지 않습니다", "The relay server isn't running"),
                                    rs["error"].as_str().unwrap_or(""),
                                ))
                                .color(RED)
                                .size(13.5),
                            )
                            .wrap(),
                        );
                    }
                },
                |ui| {
                    if admin
                        && ui
                            .add_enabled(can, egui::Button::new(tr("키 새로 만들기", "New key")))
                            .on_hover_text(tr(
                                "키를 새로 만들면 다른 기기에 넣어 둔 연결 문자열을 모두 새것으로 바꿔야 합니다.",
                                "After a new key, every device needs the new connection string.",
                            ))
                            .clicked()
                    {
                        act = Some((tr("중계 서버 키 새로 만들기", "New relay key"), json!({"cmd": "set_relay_server", "new_key": true})));
                    }
                },
            );

            // 연결 문자열
            match rs["string"].as_str() {
                Some(s) => {
                    row_sep(ui);
                    let shown = match s.rsplit_once('#') {
                        Some((a, _)) => format!("{a}#••••••••"),
                        None => s.to_string(),
                    };
                    srow_with(
                        ui,
                        "rs_string",
                        |ui| {
                            ui.label(RichText::new(tr("연결 문자열", "Connection string")).size(14.5));
                            ui.label(RichText::new(shown).monospace().size(13.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "다른 기기의 설정 → 인터넷 너머 연결에 넣으세요",
                                        "Enter it under Settings → Connect over the internet on your other devices",
                                    ))
                                    .size(12.5)
                                    .color(p.weak),
                                )
                                .wrap(),
                            );
                        },
                        |ui| {
                            if ui.button(tr("이 기기에도 쓰기", "Use on this device too")).clicked() {
                                use_here = Some(s.to_string());
                            }
                            if copy_button(ui) {
                                ui.ctx().copy_text(s.to_string());
                                copied = true;
                            }
                        },
                    );
                }
                None if admin => {
                    row_sep(ui);
                    group_body(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "외부 주소를 넣으면 연결 문자열이 만들어집니다.",
                                    "Enter the public address to get the connection string.",
                                ))
                                .color(ORANGE)
                                .size(13.0),
                            )
                            .wrap(),
                        );
                    });
                }
                None => {}
            }

            // 공유기 포트포워딩 안내
            row_sep(ui);
            group_body(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.label(ico(I_INFO).size(14.0).color(p.weak));
                    ui.add(
                        egui::Label::new(hint(if ko() {
                            format!("공유기 관리 화면 → 포트포워드(포트 포워딩) → 외부 포트 {rport} (TCP·UDP) → 내부 IP {lan}, 포트 {rport}")
                        } else {
                            format!("Router admin page → port forwarding → external port {rport} (TCP and UDP) → internal IP {lan}, port {rport}")
                        }))
                        .wrap(),
                    );
                });
            });
        });

        if let Some((label, req)) = act {
            self.action(ctx, label, req);
        }
        if copied {
            self.note(
                tr(
                    "연결 문자열을 복사했습니다 — 키가 들어 있으니 내 기기에만 넣으세요",
                    "Connection string copied — it contains the key, so only put it on your own devices",
                ),
                false,
            );
        }
        if let Some(s) = use_here {
            self.relay_edit = s.clone();
            self.save_relay(ctx, s);
        }
    }
}
