//! 메인 창 · 이 PC 호스팅 탭: 설치한 호스팅, 설치 없이 호스팅, 접속 주소·ID·휴대폰 브라우저 접속, 인증서 지문

use super::*;
use style::{
    I_CHECK, I_GLOBE, I_MONITOR, I_PHONE, I_PLAY, I_QR, I_REFRESH, I_SHIELD, I_WARN, I_WIFI,
    badge, copy_button, danger_button, dot, group, ico, icon_button, inset_box, page_title,
    pal, primary_big, row, row_sep, row_with, section_title, toggle,
};

/// 묶음(`group`) 안의 펼쳐진 영역 (여백과 줄 간격 복원)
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

/// 주황 테두리 경고 카드 (서비스 멈춤 등)
fn warn_card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal(ui.visuals());
    let border = ORANGE.gamma_multiply(if ui.visuals().dark_mode { 0.65 } else { 0.55 });
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0_f32, border))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 호스트가 켜져 있는데 이 PC에 켜진 모니터가 없음. agent: 호스트가 쓴 상태 (monitors가 없는 예전 호스트면 모르는 것으로 둔다)
fn no_monitor(agent: &Value) -> bool {
    agent["monitors"].as_u64() == Some(0)
}

fn no_monitor_card(ui: &mut egui::Ui) {
    warn_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(ico(I_WARN).color(ORANGE).size(20.0));
            ui.label(RichText::new(tr("이 PC에 켜진 모니터가 없습니다", "This PC has no monitor turned on")).size(16.0).strong().color(ORANGE));
        });
        ui.add_space(4.0);
        let text = tr(
            "지금 접속하면 화면이 나오지 않습니다. 모니터를 켜거나 케이블을 확인하세요. 켜지면 호스트를 다시 시작하지 않아도 화면이 나옵니다.",
            "Devices that connect now won't see the screen. Turn on a monitor or check the cable. The screen will then appear without restarting the host.",
        );
        ui.add(egui::Label::new(RichText::new(text).size(13.0)).wrap());
    });
    ui.add_space(CARD_GAP);
}

impl Main {
    /// 이 PC의 로컬 IPv4 주소 목록과 공용 네트워크를 10초마다 뒤에서 새로 읽는다 (오래 걸려도 창이 멈추지 않게)
    pub(super) fn refresh_addrs(&mut self, ctx: &egui::Context) {
        #[cfg(debug_assertions)]
        if std::env::var_os("DEULLAK_FAKE_HOST").is_some() {
            return;
        }
        if self.addrs_at.elapsed() > Duration::from_secs(10) {
            self.addrs_at = Instant::now();
            let reads: [fn() -> Msg; 2] =
                [|| Msg::Addrs(host::addrs::local_ipv4s()), || Msg::PublicNets(host::nets::public_here(&*host::nets::nets(0)))];
            for (running, read) in self.reading.iter().zip(reads) {
                let (tx, ctx) = (self.tx.clone(), ctx.clone());
                helper::one_at_a_time(running, move || {
                    let _ = tx.send(read());
                    ctx.request_repaint();
                });
            }
        }
    }

    pub(super) fn ui_hosting(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        page_title(
            ui,
            tr("이 PC 호스팅", "Host this PC"),
            Some(tr("다른 기기에서 이 PC에 들어올 수 있게 합니다", "Let other devices connect to this PC")),
        );
        let busy = self.busy.is_some();

        // 이 창이 설치 없이 호스팅 중
        if let Some(mode) = self.portable.as_ref().map(|p| p.mode) {
            let v = match &self.status {
                Some(Ok(v)) if mode == Mode::System && v["temporary"].as_bool() == Some(true) => Some(v.clone()),
                _ => None,
            };
            self.ui_portable(ui, &ctx, v);
            return;
        }

        // ① 확인 중
        let Some(status) = self.status.clone() else {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("확인 중…", "Checking…"));
                });
            });
            return;
        };

        let v = match status {
            // 다른 들락 창이 시작한 임시 호스팅
            Ok(v) if v["temporary"].as_bool() == Some(true) => {
                self.ui_portable(ui, &ctx, Some(v));
                return;
            }
            Ok(v) => v,
            Err(e) => {
                let svc = self.svc.clone();
                match svc.as_deref() {
                    // ② 설치된 호스팅이 없음 (임시 서비스 등록만 남은 것도)
                    None => self.ui_start(ui, &ctx),
                    Some(_) if self.svc_temp => self.ui_start(ui, &ctx),
                    // ③ 서비스가 멈춤
                    Some(state) => {
                        warn_card(ui, |ui| {
                            let m = if ko() {
                                format!("호스트 서비스가 멈춰 있습니다 ({})", svc_state(state))
                            } else {
                                format!("The host service is not responding ({})", svc_state(state))
                            };
                            ui.horizontal(|ui| {
                                ui.label(ico(I_WARN).color(ORANGE).size(20.0));
                                ui.label(RichText::new(m).size(16.0).strong().color(ORANGE));
                            });
                            if !e.is_empty() {
                                ui.add_space(6.0);
                                inset_box(ui, |ui| {
                                    ui.add(egui::Label::new(RichText::new(&e).monospace().size(12.5).color(pal(ui.visuals()).weak)).wrap());
                                });
                            }
                            ui.add_space(12.0);
                            if ui
                                .add_enabled(
                                    !busy,
                                    primary(ui, tr("다시 설치해서 시작 (관리자 확인)", "Reinstall and start (administrator approval)")),
                                )
                                .clicked()
                            {
                                self.install(&ctx, false);
                            }
                            if let Some(b) = &self.busy {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(format!("{b}{}", tr(" 중…", "…")));
                                });
                            }
                        });
                        return;
                    }
                }
                if let Some(b) = &self.busy {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("{b}{}", tr(" 중…", "…")));
                    });
                }
                return;
            }
        };

        // ④ 설치됨
        self.refresh_addrs(&ctx);
        let admin = v["admin"].as_bool() == Some(true);
        let running = v["running"].as_bool() == Some(true);
        let enabled = v["enabled"].as_bool() == Some(true);
        let port = v["port"].as_u64().unwrap_or(0);
        let has_pw = v["has_password"].as_bool() == Some(true);
        let svc_ver = v["version"].as_str().filter(|s| !s.is_empty());
        let can = admin && !busy;
        let r = relay_state(&v["agent"], &v["relay"]);
        let r_state = r["state"].as_str().unwrap_or("off");
        let r_id = r["id"].as_str().unwrap_or("").to_string();
        let has_relay_id = r_state != "off" && !r_id.is_empty();
        let p = pal(ui.visuals());

        // 설정 파일이 깨졌거나 읽을 수 없음: 아래에 보이는 값은 기본값이다 (문장은 호스트 서비스가 이 창의 언어로 준다)
        if let Some(e) = v["config_error"].as_str().filter(|s| !s.is_empty()) {
            warn_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(ico(I_WARN).color(ORANGE).size(20.0));
                    ui.label(
                        RichText::new(tr("설정 파일에 문제가 있습니다", "There is a problem with the settings file")).size(16.0).strong().color(ORANGE),
                    );
                });
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(e).size(13.0)).wrap());
            });
            ui.add_space(CARD_GAP);
        }
        if running && no_monitor(&v["agent"]) {
            no_monitor_card(ui);
        }

        // 맨 위 큰 카드 (남이 들어올 때 필요한 것)
        let mut copied: Option<(String, String)> = None;
        let mut go_settings = false;
        let mut toggle_enabled: Option<bool> = None;
        let mut open_pw = false;
        card(ui, |ui| {
            ui.horizontal_top(|ui| {
                let w = ui.available_width();
                let rw = 165.0_f32.min(w * 0.36);
                let lw = (w - rw - 8.0).max(200.0);

                // 왼쪽: 들락 ID(또는 첫 접속 주소) + 상태 한 줄
                ui.allocate_ui_with_layout(egui::vec2(lw, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(lw);
                    if has_relay_id {
                        ui.label(hint(tr("이 PC의 들락 ID", "This PC's Deullak ID")));
                        ui.add_space(2.0);
                        let fmt_id = relay::proto::format_id(&r_id);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&fmt_id).monospace().size(28.0).strong());
                            if copy_button(ui) {
                                copied = Some((r_id.clone(), fmt_id));
                            }
                        });
                    } else {
                        ui.label(hint(tr("이 PC의 주소", "This PC's address")));
                        ui.add_space(2.0);
                        if let Some(first) = self.addrs.first().filter(|_| port > 0) {
                            let addr = format!("{}:{port}", first.ip);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&addr).monospace().size(25.0).strong());
                                if copy_button(ui) {
                                    copied = Some((addr.clone(), addr));
                                }
                            });
                        } else {
                            ui.label(RichText::new(tr("주소 없음", "No address")).size(22.0).color(p.weak));
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(hint(tr(
                                "다른 네트워크에서 ID로 들어오려면 설정 탭에서 중계 서버를 정하세요",
                                "To reach this PC by ID from other networks, set a relay server in Settings",
                            )));
                            if ui.small_button(tr("설정으로", "Open settings")).clicked() {
                                go_settings = true;
                            }
                        });
                    }

                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let (dc, head, head_color) = if running {
                            (GREEN, tr("호스팅 중", "Hosting").to_string(), p.text)
                        } else if !enabled {
                            (Color32::GRAY, tr("꺼져 있음", "Off").to_string(), p.weak)
                        } else {
                            (
                                ORANGE,
                                v["note"].as_str().filter(|s| !s.is_empty()).unwrap_or(tr("시작하는 중", "Starting")).to_string(),
                                ORANGE,
                            )
                        };
                        dot(ui, dc);
                        ui.label(RichText::new(head).size(13.5).color(head_color));
                        let mut meta = Vec::new();
                        if running && port > 0 {
                            meta.push(if ko() { format!("포트 {port}") } else { format!("port {port}") });
                        }
                        if let Some(ver) = svc_ver {
                            meta.push(format!("v{ver}"));
                        }
                        if !meta.is_empty() {
                            ui.label(RichText::new(format!("· {}", meta.join(" · "))).size(13.5).color(p.weak));
                        }
                    });
                });

                // 오른쪽: 호스팅 스위치 + 비밀번호 바꾸기 단추
                ui.allocate_ui_with_layout(egui::vec2(rw, 0.0), egui::Layout::top_down(egui::Align::Max), |ui| {
                    ui.allocate_ui_with_layout(egui::vec2(rw, 24.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut on = enabled;
                        if ui.add_enabled(can, toggle(&mut on)).changed() {
                            toggle_enabled = Some(on);
                        }
                        ui.label(RichText::new(tr("호스팅", "Hosting")).size(14.0).strong());
                    });
                    ui.add_space(10.0);
                    if ui.add_enabled(can, egui::Button::new(tr("비밀번호 바꾸기", "Change password"))).clicked() {
                        open_pw = true;
                    }
                });
            });

            if !admin {
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(tr(
                            "설정을 바꾸려면 이 PC의 관리자 계정으로 로그인해야 합니다.",
                            "Changing these settings requires an administrator account on this PC.",
                        ))
                        .color(ORANGE)
                        .size(13.0),
                    )
                    .wrap(),
                );
            }
            if let Some(b) = &self.busy {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{b}{}", tr(" 중…", "…")));
                });
            }
        });
        if let Some((raw, shown)) = copied {
            ui.ctx().copy_text(raw);
            self.note(format!("{}: {shown}", tr("복사했습니다", "Copied")), false);
        }
        if go_settings {
            self.tab = Tab::Settings;
        }
        if let Some(on) = toggle_enabled {
            let label = if on { tr("호스팅 켜기", "Turn hosting on") } else { tr("호스팅 끄기", "Turn hosting off") };
            self.action(&ctx, label, json!({"cmd": "set_enabled", "on": on}));
        }
        if open_pw {
            self.pw_open = true;
            // 입력 칸이 아래 보안 묶음에 열리므로 그리로 스크롤한다
            ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("pw_scroll"), true));
        }
        ui.add_space(CARD_GAP);

        // 지금 접속한 기기 (한 줄 묶음)
        self.ui_connected_device(ui, &v["agent"]);

        // 들어오는 방법 묶음
        section_title(ui, tr("들어오는 방법", "Ways to connect"));
        self.ui_ways_group(ui, &ctx, port, true, &r, &v["relay"], RelayHostKind::Installed { can });

        // 보안 묶음 (접속 비밀번호, 원격 Ctrl+Alt+Del 허용, 인증서 지문)
        section_title(ui, tr("보안", "Security"));
        if !has_pw {
            self.pw_open = true;
        }
        let mut pw_save: Option<String> = None;
        let mut sas_toggle: Option<bool> = None;
        let sas_obj = &v["sas"];
        let sas_present = sas_obj.is_object();
        let sas_on = sas_obj["enabled"].as_bool() == Some(true);
        let sas_policy_ok = sas_obj["policy_ok"].as_bool() == Some(true);
        let sas_managed = sas_obj["managed"].as_bool() == Some(true);
        let sas_supported = sas_obj["supported"].as_bool().unwrap_or(true);
        let sas_home = sas_obj["home"].as_bool() == Some(true);
        group(ui, |ui| {
            srow(
                ui,
                "sec_pw",
                tr("접속 비밀번호", "Connection password"),
                Some(tr("접속하는 기기에서 로그인할 때 씁니다", "Used by connecting devices to sign in")),
                |ui| {
                    if self.pw_open {
                        if has_pw && ui.button(tr("닫기", "Close")).clicked() {
                            self.pw1.clear();
                            self.pw2.clear();
                            self.pw_open = false;
                        }
                    } else if ui.add_enabled(can, egui::Button::new(tr("바꾸기", "Change"))).clicked() {
                        self.pw_open = true;
                    }
                },
            );
            if self.pw_open {
                row_sep(ui);
                group_body(ui, |ui| {
                    // 위 큰 카드에서 연 경우: 이리로 스크롤하고 첫 칸에 커서
                    let jump = ui.ctx().data_mut(|d| d.remove_temp::<bool>(egui::Id::new("pw_scroll"))).is_some();
                    if !has_pw {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "아직 비밀번호가 없어서 접속할 수 없습니다. 8자 이상으로 정하세요.",
                                    "No password yet, so nobody can connect. Set one with 8 or more characters.",
                                ))
                                .color(ORANGE)
                                .size(13.0),
                            )
                            .wrap(),
                        );
                    }
                    egui::Grid::new("pw").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label(tr("새 비밀번호", "New password"));
                        let r = ui.add(egui::TextEdit::singleline(&mut self.pw1).password(true).desired_width(220.0));
                        if jump {
                            r.request_focus();
                        }
                        ui.end_row();
                        ui.label(tr("한 번 더", "Again"));
                        ui.add(egui::TextEdit::singleline(&mut self.pw2).password(true).desired_width(220.0));
                        ui.end_row();
                    });
                    let n = self.pw1.chars().count();
                    let problem = if n == 0 {
                        None
                    } else if n < 8 {
                        Some(if ko() {
                            format!("{n}자 — 8자 이상이어야 합니다")
                        } else {
                            format!("{n} characters — needs 8 or more")
                        })
                    } else if self.pw1 != self.pw2 {
                        Some(tr("두 번 입력한 비밀번호가 다릅니다", "The two passwords don't match").to_string())
                    } else {
                        None
                    };
                    if let Some(prob) = &problem {
                        ui.label(RichText::new(prob).color(ORANGE).size(13.0));
                    }
                    ui.horizontal(|ui| {
                        let ok = n >= 8 && problem.is_none();
                        if ui.add_enabled(can && ok, primary(ui, tr("저장", "Save"))).clicked() {
                            pw_save = Some(std::mem::take(&mut self.pw1));
                            self.pw2.clear();
                            self.pw_open = false;
                        }
                        if has_pw && ui.button(tr("취소", "Cancel")).clicked() {
                            self.pw1.clear();
                            self.pw2.clear();
                            self.pw_open = false;
                        }
                    });
                    ui.add(
                        egui::Label::new(hint(tr(
                            "바꾸면 호스트가 다시 시작되고, 접속해 있던 기기는 새 비밀번호로 다시 로그인해야 합니다.",
                            "The host restarts, and connected devices have to sign in again with the new password.",
                        )))
                        .wrap(),
                    );
                    if jump {
                        ui.scroll_to_cursor(Some(egui::Align::Center));
                    }
                });
            }
            row_sep(ui);
            srow_with(
                ui,
                "sec_sas",
                |ui| {
                    ui.horizontal(|ui| {
                        let c = if sas_present && sas_supported { p.text } else { p.weak };
                        ui.label(ico(I_SHIELD).color(p.weak));
                        ui.label(RichText::new(tr("원격 Ctrl+Alt+Del 허용", "Allow remote Ctrl+Alt+Del")).size(14.5).color(c));
                    });
                    if !sas_present {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "이 호스트 서비스는 원격 Ctrl+Alt+Del 설정을 아직 지원하지 않습니다. 다시 설치해 업데이트하세요.",
                                    "This host service doesn't support remote Ctrl+Alt+Del settings yet. Reinstall to update.",
                                ))
                                .size(12.5)
                                .color(p.weak),
                            )
                            .wrap(),
                        );
                    } else if !sas_supported {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "이 PC에서는 Windows의 sas.dll을 찾을 수 없어 사용할 수 없습니다.",
                                    "Unavailable because Windows sas.dll was not found on this PC.",
                                ))
                                .size(12.5)
                                .color(p.weak),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "켜면 들락뿐 아니라 이 PC의 모든 서비스에 허용되며(SoftwareSASGeneration), 끄거나 제거하면 원래 값으로 되돌립니다.",
                                    "When on, allows all services on this PC, not just Deullak (SoftwareSASGeneration); turning it off or uninstalling restores the original value.",
                                ))
                                .size(12.5)
                                .color(p.weak),
                            )
                            .wrap(),
                        );
                        if sas_on && sas_home {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "이 PC는 Windows Home이라 이 설정을 켜도 원격 Ctrl+Alt+Del이 안 될 수 있습니다.",
                                        "This PC runs Windows Home, so remote Ctrl+Alt+Del may not work even when turned on.",
                                    ))
                                    .size(12.5)
                                    .color(ORANGE),
                                )
                                .wrap(),
                            );
                        }
                        if sas_on && !sas_policy_ok {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "허용은 켜져 있지만 현재 Windows 보안 정책이 서비스 전송을 막고 있습니다. 껐다가 다시 켜거나 그룹 정책을 확인하세요.",
                                        "Enabled, but current Windows policy blocks service SAS. Toggle off and back on, or check Group Policy.",
                                    ))
                                    .size(12.5)
                                    .color(ORANGE),
                                )
                                .wrap(),
                            );
                        } else if sas_on && sas_policy_ok && !sas_managed {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "Windows 정책이 이미 서비스 전송을 허용하고 있어 기존 값을 바꾸지 않았습니다.",
                                        "Windows policy already allows services, so the existing value was left unchanged.",
                                    ))
                                    .size(12.5)
                                    .color(p.weak),
                                )
                                .wrap(),
                            );
                        }
                    }
                },
                |ui| {
                    let mut checked = sas_present && sas_on;
                    let enabled_ui = can && sas_present && sas_supported;
                    if ui.add_enabled(enabled_ui, toggle(&mut checked)).changed() {
                        sas_toggle = Some(checked);
                    }
                },
            );
            if v["agent"]["fp"].as_str().is_some_and(|s| !s.is_empty()) {
                row_sep(ui);
                self.ui_cert_row(ui, &v["agent"]);
            }
        });
        if let Some(pw) = pw_save {
            self.action(&ctx, tr("비밀번호 바꾸기", "Change password"), json!({"cmd": "set_password", "pw": pw}));
        }
        if let Some(on) = sas_toggle {
            let label = if on {
                tr("원격 Ctrl+Alt+Del 허용 켜기", "Turn on remote Ctrl+Alt+Del")
            } else {
                tr("원격 Ctrl+Alt+Del 허용 끄기", "Turn off remote Ctrl+Alt+Del")
            };
            self.action(&ctx, label, json!({"cmd": "set_sas", "on": on}));
        }

        // 관리 묶음 (자동 시작, 포트, 다시 시작, 로그, 다시 설치, 제거)
        section_title(ui, tr("관리", "Manage"));
        let mut manage_act: Option<(&'static str, Value)> = None;
        let mut want_log = false;
        let mut want_install: Option<bool> = None;
        group(ui, |ui| {
            let mut need_sep = false;
            if let Some(mut auto) = v["autostart"].as_bool() {
                need_sep = true;
                srow(
                    ui,
                    "mng_auto",
                    tr("PC를 켜면 자동으로 시작", "Start with Windows"),
                    Some(tr("로그인 전에도 백그라운드에서 호스팅을 시작합니다", "Starts hosting in the background even before you sign in")),
                    |ui| {
                        if ui.add_enabled(can, toggle(&mut auto)).changed() {
                            manage_act = Some((tr("자동 시작 설정", "Start with Windows"), json!({"cmd": "set_autostart", "on": auto})));
                        }
                    },
                );
            }
            if need_sep {
                row_sep(ui);
            }
            srow(
                ui,
                "mng_port",
                tr("포트", "Port"),
                Some(tr(
                    "바꾸면 호스트가 다시 시작되고 방화벽 규칙도 바뀝니다. 접속하는 기기에서는 주소의 포트를 고쳐야 합니다.",
                    "The host restarts and the firewall rule changes. Update the port in the address on connecting devices.",
                )),
                |ui| {
                    // 오른쪽에서 왼쪽 배치: 단추 먼저, 입력 칸 나중
                    let n: Option<u16> = self.port.trim().parse().ok().filter(|p| *p >= 1024);
                    let changed = n.map(|n| Some(n as u64) != v["port"].as_u64()).unwrap_or(false);
                    if ui.add_enabled(can && changed, egui::Button::new(tr("바꾸기", "Change"))).clicked() {
                        manage_act = Some((tr("포트 바꾸기", "Change port"), json!({"cmd": "set_port", "port": n.unwrap_or(0)})));
                    }
                    ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(80.0));
                },
            );
            row_sep(ui);
            srow(
                ui,
                "mng_restart",
                tr("호스트 다시 시작", "Restart host"),
                Some(tr("화면이 멈추거나 연결이 꼬였을 때 호스트를 새로 띄웁니다", "Restarts the host if the screen freezes or connections get stuck")),
                |ui| {
                    if ui.add_enabled(can, egui::Button::new(tr("다시 시작", "Restart"))).clicked() {
                        manage_act = Some((tr("호스트 다시 시작", "Restart host"), json!({"cmd": "restart"})));
                    }
                },
            );
            row_sep(ui);
            srow(
                ui,
                "mng_log",
                tr("최근 로그", "Recent log"),
                Some(tr("호스트가 남긴 최근 기록을 확인합니다", "View recent logs written by the host")),
                |ui| {
                    if self.log.is_some() && ui.button(tr("닫기", "Close")).clicked() {
                        self.log = None;
                    }
                    let label = if self.log.is_some() { tr("새로 고침", "Refresh") } else { tr("보기", "Show") };
                    if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                        want_log = true;
                    }
                },
            );
            row_sep(ui);
            srow(
                ui,
                "mng_reinstall",
                tr("다시 설치 (이 프로그램으로 업데이트)", "Reinstall (update from this program)"),
                Some(tr("설치된 호스트를 현재 실행 중인 버전으로 덮어씌웁니다", "Updates the installed host to the version currently running")),
                |ui| {
                    if ui.add_enabled(!busy, egui::Button::new(tr("다시 설치", "Reinstall"))).clicked() {
                        want_install = Some(false);
                    }
                },
            );
            row_sep(ui);
            srow(
                ui,
                "mng_remove",
                tr("호스팅 제거", "Remove hosting"),
                Some(tr("호스트 서비스와 방화벽 규칙을 이 PC에서 지웁니다", "Removes the host service and firewall rule from this PC")),
                |ui| {
                    if ui.add_enabled(!busy, danger_button(ui, tr("제거", "Remove"))).clicked() {
                        want_install = Some(true);
                    }
                },
            );
        });
        if let Some((label, req)) = manage_act {
            self.action(&ctx, label, req);
        }
        if want_log {
            self.fetch_log(&ctx);
        }
        if let Some(remove) = want_install {
            self.install(&ctx, remove);
        }
        if let Some(log) = &self.log {
            ui.add_space(8.0);
            inset_box(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("log").max_height(260.0).stick_to_bottom(true).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(log).monospace().size(12.0)).wrap());
                });
            });
        }
    }

    /// 지금 접속한 기기 한 줄 묶음 (접속 중이면 IP·시간·영상 정보 + 배지, 없으면 흐리게 "없음")
    fn ui_connected_device(&self, ui: &mut egui::Ui, agent: &Value) {
        let p = pal(ui.visuals());
        let viewer = &agent["viewer"];
        let connected = viewer.is_object();
        group(ui, |ui| {
            srow_with(
                ui,
                "conn_dev",
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(ico(I_MONITOR).color(if connected { GREEN } else { p.weak }));
                        ui.label(RichText::new(tr("지금 접속한 기기", "Connected device")).size(14.5));
                    });
                    if connected {
                        let since = viewer["since"].as_u64().unwrap_or(0);
                        let ip = viewer["ip"].as_str().unwrap_or("?");
                        let mut parts = vec![if ko() {
                            format!("{ip} · {} 동안", duration(since))
                        } else {
                            format!("{ip} · for {}", duration(since))
                        }];
                        let vid = &viewer["video"];
                        if vid.is_object() {
                            let codec = CODECS.iter().find(|c| Some(c.0) == vid["codec"].as_str()).map(|c| c.1).unwrap_or("?");
                            let fps = viewer["stat"]["fps"].as_f64().map(|f| format!(" · {f:.0} fps")).unwrap_or_default();
                            let enc = vid["encoder"].as_str().unwrap_or("");
                            let enc_part = if enc.is_empty() { String::new() } else { format!(" · {enc}") };
                            parts.push(format!(
                                "{codec} {}×{}{fps}{enc_part}",
                                vid["w"].as_u64().unwrap_or(0),
                                vid["h"].as_u64().unwrap_or(0),
                            ));
                        }
                        ui.add(egui::Label::new(RichText::new(parts.join(" · ")).size(12.5).color(p.weak)).wrap());
                    }
                },
                |ui| {
                    if connected {
                        badge(ui, tr("접속 중", "Connected"), GREEN);
                    } else {
                        ui.label(RichText::new(tr("없음", "None")).size(13.5).color(p.weak));
                    }
                },
            );
        });
    }

    /// 들어오는 방법 묶음 (접속 주소, 들락 ID, 휴대폰 브라우저 접속·QR·내 도메인) — 설치됨·설치 없이 공용
    #[allow(clippy::too_many_arguments)]
    fn ui_ways_group(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        port: u64,
        show_relay: bool,
        r: &Value,
        cfg: &Value,
        kind: RelayHostKind,
    ) {
        self.refresh_addrs(ctx);
        if (port == 0 || self.addrs.is_empty()) && !show_relay {
            return;
        }
        let p = pal(ui.visuals());
        let addrs: Vec<(String, bool, String, Option<host::nets::Net>)> = self
            .addrs
            .iter()
            .map(|a| (a.ip.to_string(), a.tailscale, a.adapter.clone(), self.public_nets.iter().find(|n| n.0 == a.ip).map(|n| n.1.clone())))
            .collect();
        // 바꿀 권한이 있는 호스팅인지 (일반 권한으로 호스팅 중이면 바꾸는 곳만 알려 준다)
        let can_allow = match kind {
            RelayHostKind::Installed { can } | RelayHostKind::TempService { can } => Some(can),
            RelayHostKind::UserHost { .. } => None,
        };
        let mut allow: Option<String> = None;
        let mut copied: Option<(String, String)> = None;
        let mut go_settings = false;
        let mut apply_action: Option<(bool, String)> = None;

        group(ui, |ui| {
            let mut need_sep = false;

            // ① 로컬·Tailscale 접속 주소마다 한 줄
            if port > 0 {
                for (i, (ip, tailscale, adapter, public)) in addrs.iter().enumerate() {
                    if need_sep {
                        row_sep(ui);
                    }
                    need_sep = true;
                    let addr = format!("{ip}:{port}");
                    let (icon, name) = if *tailscale {
                        (I_GLOBE, tr("Tailscale (밖에서도)", "Tailscale (from outside too)").to_string())
                    } else {
                        (I_WIFI, format!("{} · {adapter}", tr("같은 네트워크", "Same network")))
                    };
                    srow_with(
                        ui,
                        ("way_addr", i),
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.label(ico(icon).color(p.weak));
                                ui.label(RichText::new(&name).size(14.5));
                            });
                            ui.label(RichText::new(&addr).monospace().size(13.0).color(p.weak));
                            if let Some(net) = public {
                                ui.add(egui::Label::new(RichText::new(public_text(&net.name, can_allow.is_some())).size(12.5).color(ORANGE)).wrap());
                            }
                        },
                        |ui| {
                            if copy_button(ui) {
                                copied = Some((addr.clone(), addr.clone()));
                            }
                            if let (Some(net), Some(can)) = (public, can_allow)
                                && ui.add_enabled(can, egui::Button::new(tr("허용", "Allow"))).clicked()
                            {
                                allow = Some(net.id.clone());
                            }
                        },
                    );
                }
            }

            if !show_relay {
                return;
            }

            // ② 들락 ID (인터넷 너머)
            if need_sep {
                row_sep(ui);
            }
            let state = r["state"].as_str().unwrap_or("off");
            let id = r["id"].as_str().unwrap_or("").to_string();
            let has_id = state != "off" && !id.is_empty();
            if !has_id {
                srow_with(
                    ui,
                    "way_relay_off",
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.label(ico(I_GLOBE).color(p.weak));
                            ui.label(RichText::new(tr("들락 ID (인터넷 너머)", "Deullak ID (over the internet)")).size(14.5));
                        });
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    "설정 탭에서 중계 서버를 정하면, 다른 네트워크에서도 이 PC의 ID로 접속할 수 있습니다.",
                                    "Set a relay server on the Settings tab to reach this PC by its ID from other networks.",
                                ))
                                .size(12.5)
                                .color(p.weak),
                            )
                            .wrap(),
                        );
                    },
                    |ui| {
                        if ui.button(tr("설정에서 정하기", "Set up in Settings")).clicked() {
                            go_settings = true;
                        }
                    },
                );
                return;
            }

            let fmt_id = relay::proto::format_id(&id);
            let (c, t) = match state {
                "connected" => (GREEN, tr("중계 서버에 연결됨", "Connected to the relay server")),
                "connecting" => (ORANGE, tr("중계 서버에 연결 중…", "Connecting to the relay server…")),
                _ => (RED, tr("중계 서버에 연결하지 못함", "Can't reach the relay server")),
            };
            srow_with(
                ui,
                "way_relay_id",
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(ico(I_GLOBE).color(p.weak));
                        ui.label(RichText::new(tr("들락 ID (인터넷 너머)", "Deullak ID (over the internet)")).size(14.5));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&fmt_id).monospace().size(13.5).strong());
                        dot(ui, c);
                        ui.label(RichText::new(t).size(12.5).color(p.weak));
                    });
                    if state == "error" {
                        let e = if ko() { r["error"].as_str() } else { r["en"].as_str().or(r["error"].as_str()) };
                        if let Some(e) = e.filter(|s| !s.is_empty()) {
                            ui.add(egui::Label::new(RichText::new(e).color(RED).size(12.5)).wrap());
                        }
                    }
                },
                |ui| {
                    if copy_button(ui) {
                        copied = Some((id.clone(), fmt_id.clone()));
                    }
                },
            );

            // ③ 휴대폰 브라우저 접속 허용 (중계 서버)
            let can = match kind {
                RelayHostKind::Installed { can } | RelayHostKind::TempService { can } | RelayHostKind::UserHost { can } => can,
            };
            let web_on = match kind {
                RelayHostKind::Installed { .. } => r["web"].as_bool().or_else(|| cfg["web"].as_bool()).unwrap_or(false),
                RelayHostKind::TempService { .. } => r["web"].as_bool().or_else(|| cfg["web"].as_bool()).unwrap_or(self.store.relay_web),
                RelayHostKind::UserHost { .. } => r["web"].as_bool().unwrap_or(self.store.relay_web),
            };
            let web_url = r["web_url"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            let host_domain = r["web_domain"]
                .as_str()
                .or_else(|| cfg["web_domain"].as_str())
                .or_else(|| cfg["relay_web_domain"].as_str())
                .map(str::to_string)
                .or_else(|| web_url.as_deref().and_then(custom_domain_from_url));
            if !self.relay_web_domain_init {
                self.relay_web_domain = match kind {
                    RelayHostKind::UserHost { .. } => self.store.relay_web_domain.clone(),
                    RelayHostKind::Installed { .. } | RelayHostKind::TempService { .. } => {
                        host_domain.clone().unwrap_or_else(|| self.store.relay_web_domain.clone())
                    }
                };
                self.relay_web_domain_init = true;
            } else if !self.relay_web_domain_edited && self.relay_web_domain.is_empty() {
                if let Some(d) = host_domain.filter(|d| !d.is_empty()) {
                    self.relay_web_domain = d;
                }
            }

            row_sep(ui);
            srow_with(
                ui,
                "way_phone",
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(ico(I_PHONE).color(p.weak));
                        ui.label(RichText::new(tr("휴대폰 브라우저로도 접속 (중계 서버)", "Also allow phone browsers (relay server)")).size(14.5));
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr(
                                "앱 없이 스마트폰 브라우저나 QR 코드로 바로 들어올 수 있습니다",
                                "Connect straight from a phone browser or QR code without an app",
                            ))
                            .size(12.5)
                            .color(p.weak),
                        )
                        .wrap(),
                    );
                },
                |ui| {
                    let mut checked = web_on;
                    if ui.add_enabled(can, toggle(&mut checked)).changed() {
                        apply_action = Some((checked, self.relay_web_domain.trim().to_string()));
                    }
                },
            );

            let web_err = if ko() {
                r["web_error"].as_str()
            } else {
                r["web_en"].as_str().or(r["web_error"].as_str())
            }
            .filter(|s| !s.is_empty());

            if !web_on || web_url.is_none() {
                self.qr_zoom = false;
            }

            if web_on || web_err.is_some() {
                row_sep(ui);
                group_body(ui, |ui| {
                    if web_on {
                        if let Some(url) = &web_url {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(url).monospace().size(13.5));
                                if copy_button(ui) {
                                    copied = Some((url.clone(), url.clone()));
                                }
                            });
                            if let Some(tex) = self.qr_texture(ctx, url) {
                                ui.horizontal(|ui| {
                                    let qr_clicked = egui::Frame::NONE
                                        .fill(Color32::WHITE)
                                        .stroke(egui::Stroke::new(1.0_f32, p.border))
                                        .corner_radius(egui::CornerRadius::same(8))
                                        .inner_margin(egui::Margin::same(3))
                                        .show(ui, |ui| {
                                            ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(108.0, 108.0)).sense(egui::Sense::click()))
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(tr("누르면 크게 봅니다", "Click to enlarge"))
                                                .clicked()
                                        })
                                        .inner;
                                    if qr_clicked {
                                        self.qr_zoom = true;
                                    }
                                    ui.add_space(4.0);
                                    ui.vertical(|ui| {
                                        ui.add(
                                            egui::Label::new(hint(tr(
                                                "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 이 탭의 지문과 같은지 확인하세요",
                                                "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on this tab",
                                            )))
                                            .wrap(),
                                        );
                                        ui.add_space(2.0);
                                        ui.horizontal(|ui| {
                                            ui.label(ico(I_QR).size(13.0).color(p.weak));
                                            ui.label(
                                                RichText::new(tr("QR 코드를 누르면 크게 볼 수 있습니다.", "Click the QR code to enlarge it."))
                                                    .size(12.0)
                                                    .color(p.weak),
                                            );
                                        });
                                    });
                                });
                            } else {
                                ui.add(
                                    egui::Label::new(hint(tr(
                                        "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 이 탭의 지문과 같은지 확인하세요",
                                        "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on this tab",
                                    )))
                                    .wrap(),
                                );
                            }
                        }
                    }

                    if let Some(err) = web_err {
                        ui.add(egui::Label::new(RichText::new(err).color(RED).size(13.0)).wrap());
                    }

                    egui::CollapsingHeader::new(tr("내 도메인 (선택)", "Own domain (optional)"))
                        .id_salt("relay_web_domain")
                        .show(ui, |ui| {
                            let mut apply = false;
                            ui.horizontal(|ui| {
                                let resp = ui.add_enabled(
                                    can,
                                    egui::TextEdit::singleline(&mut self.relay_web_domain)
                                        .hint_text(tr("예: myhome.duckdns.org", "e.g. myhome.duckdns.org"))
                                        .desired_width(240.0),
                                );
                                if resp.changed() {
                                    self.relay_web_domain_edited = true;
                                }
                                if can && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                    apply = true;
                                }
                                if ui.add_enabled(can, egui::Button::new(tr("적용", "Apply"))).clicked() {
                                    apply = true;
                                }
                            });
                            ui.add(
                                egui::Label::new(hint(tr(
                                    "비워 두면 sslip.io 자동 주소를 씁니다. 내 도메인을 쓰려면 *.도메인이 중계 서버 IP를 가리키게 하세요 (예: DuckDNS)",
                                    "Leave empty to use an automatic sslip.io address. For your own domain, point *.domain at the relay server's IP (e.g. DuckDNS)",
                                )))
                                .wrap(),
                            );
                            if apply {
                                self.relay_web_domain = self.relay_web_domain.trim().to_string();
                                self.relay_web_domain_edited = true;
                                apply_action = Some((web_on, self.relay_web_domain.clone()));
                            }
                        });
                });
            }
        });

        if let Some((raw, shown)) = copied {
            ui.ctx().copy_text(raw);
            self.note(format!("{}: {shown}", tr("복사했습니다", "Copied")), false);
        }
        if go_settings {
            self.tab = Tab::Settings;
        }
        if let Some(net) = allow {
            self.action(ctx, tr("같은 네트워크 허용", "Allow this network"), json!({"cmd": "allow_net", "net": net}));
        }
        if let Some((on, domain)) = apply_action {
            self.apply_relay_web(ctx, kind, on, domain);
        }
    }

    /// QR 텍스처 캐시: 주소가 바뀔 때만 새로 만든다
    fn qr_texture(&mut self, ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
        if self.qr_url != url {
            self.qr_url = url.to_string();
            self.qr_tex = make_qr_image(url).map(|img| ctx.load_texture("relay_web_qr", img, egui::TextureOptions::NEAREST));
        }
        self.qr_tex.clone()
    }

    /// 휴대폰 브라우저 접속 허용·내 도메인 적용 (설치형·임시 서비스·일반 권한 호스트)
    fn apply_relay_web(&mut self, ctx: &egui::Context, kind: RelayHostKind, on: bool, domain: String) {
        let domain = domain.trim().to_string();
        match kind {
            RelayHostKind::Installed { .. } => {
                // 호스트 상태에 도메인이 실리지 않을 때도 창을 다시 열면 유지되게 저장
                let d = domain.clone();
                self.store = store::update(|s| s.relay_web_domain = d);
                self.action(
                    ctx,
                    tr("휴대폰 브라우저 접속 설정", "Phone browser access"),
                    json!({"cmd": "set_relay_web", "on": on, "domain": domain}),
                );
            }
            RelayHostKind::TempService { .. } => {
                let d = domain.clone();
                self.store = store::update(|s| {
                    s.relay_web = on;
                    s.relay_web_domain = d;
                });
                self.action(
                    ctx,
                    tr("휴대폰 브라우저 접속 설정", "Phone browser access"),
                    json!({"cmd": "set_relay_web", "on": on, "domain": domain}),
                );
            }
            RelayHostKind::UserHost { .. } => {
                let d = domain.clone();
                self.store = store::update(|s| {
                    s.relay_web = on;
                    s.relay_web_domain = d;
                });
                if let Some(pw) = self.portable.as_ref().filter(|p| p.mode == Mode::User && !p.starting).map(|p| p.pw.clone()) {
                    self.change_portable_pw(ctx, pw);
                    self.note(tr("휴대폰 브라우저 접속 설정을 적용합니다", "Applying phone browser access settings"), false);
                } else {
                    let dir = host::config::user_host_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = host::config::update(&dir, |v| {
                        v.insert("relay_web".into(), on.into());
                        if domain.is_empty() {
                            v.remove("relay_web_domain");
                        } else {
                            v.insert("relay_web_domain".into(), domain.into());
                        }
                    });
                    self.note(
                        tr("저장했습니다 — 다음 호스팅 시작 때 적용됩니다", "Saved — takes effect the next time hosting starts"),
                        false,
                    );
                }
            }
        }
    }

    /// 보안 묶음 안의 인증서 지문 한 줄 (앞 8바이트 + 마우스를 올리면 전체 + 복사)
    fn ui_cert_row(&mut self, ui: &mut egui::Ui, agent: &Value) {
        let Some(fp) = agent["fp"].as_str().filter(|s| !s.is_empty()) else { return };
        let p = pal(ui.visuals());
        let short: Vec<&str> = fp.split(':').take(8).collect();
        let mut copied = false;
        srow_with(
            ui,
            "sec_cert",
            |ui| {
                ui.horizontal(|ui| {
                    ui.label(ico(I_SHIELD).color(p.weak));
                    ui.label(RichText::new(tr("인증서 지문", "Certificate fingerprint")).size(14.5));
                });
                ui.label(RichText::new(format!("{}…", short.join(":"))).monospace().size(13.0)).on_hover_text(fp);
                ui.add(
                    egui::Label::new(
                        RichText::new(tr(
                            "처음 접속할 때 나오는 지문과 같은지 확인하세요",
                            "Check that it matches the fingerprint shown on first connection",
                        ))
                        .size(12.5)
                        .color(p.weak),
                    )
                    .wrap(),
                );
            },
            |ui| {
                if copy_button(ui) {
                    ui.ctx().copy_text(fp.to_string());
                    copied = true;
                }
            },
        );
        if copied {
            self.note(tr("인증서 지문을 복사했습니다", "Copied the certificate fingerprint").to_string(), false);
        }
    }

    /// 호스팅하고 있지 않을 때: 두 길을 나란히 두 칸(좁으면 위아래)으로
    fn ui_start(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.busy.is_some();
        let avail = ui.available_width();
        if avail >= 620.0 {
            let col_w = ((avail - CARD_GAP) / 2.0).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = CARD_GAP;
                ui.allocate_ui_with_layout(egui::vec2(col_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(col_w);
                    self.ui_start_portable_card(ui, ctx, busy);
                });
                ui.allocate_ui_with_layout(egui::vec2(col_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(col_w);
                    self.ui_start_install_card(ui, ctx, busy);
                });
            });
        } else {
            self.ui_start_portable_card(ui, ctx, busy);
            ui.add_space(CARD_GAP);
            self.ui_start_install_card(ui, ctx, busy);
        }
    }

    fn ui_start_portable_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, busy: bool) {
        let p = pal(ui.visuals());
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(ico(I_PLAY).size(20.0).color(p.accent_text));
                card_title(ui, tr("지금 바로 (설치 없이)", "Right now (without installing)"));
            });
            ui.add_space(6.0);
            for line in [
                tr(
                    "이 창을 열어 두는 동안만 다른 기기에서 이 PC에 접속할 수 있습니다. 창을 닫으면 끝납니다.",
                    "Other devices can connect to this PC while this window is open. Closing it ends hosting.",
                ),
                tr(
                    "접속 비밀번호는 시작할 때마다 새로 만들어서 이 창에 보여 줍니다.",
                    "A new connection password is made each time and shown in this window.",
                ),
            ] {
                ui.horizontal_top(|ui| {
                    ui.label(ico(I_CHECK).size(13.0).color(p.accent_text));
                    ui.add(egui::Label::new(RichText::new(line).size(13.5).color(p.weak)).wrap());
                });
            }
            style::card_divider(ui);
            ui.horizontal(|ui| {
                let w = ui.available_width();
                let lw = (w - 48.0).max(120.0);
                ui.allocate_ui_with_layout(egui::vec2(lw, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_max_width(lw);
                    ui.label(RichText::new(tr("잠금 화면·UAC도 다루기", "Also handle lock screen & UAC")).size(14.0));
                });
                ui.allocate_ui_with_layout(egui::vec2(44.0, 22.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(toggle(&mut self.want_system));
                });
            });
            ui.add(
                egui::Label::new(hint(if self.want_system {
                    tr(
                        "잠깐 쓰는 서비스를 만들었다가, 끝나면 그 서비스와 방화벽 규칙을 지웁니다 (관리자 확인 한 번 필요).",
                        "A temporary service is created, and removed with its firewall rule when you stop (needs administrator approval once).",
                    )
                } else {
                    tr(
                        "처음에 Windows 방화벽 창이 뜨면 ‘허용’을 누르세요 (일반 사용자 계정이면 관리자 비밀번호가 필요합니다).",
                        "If a Windows Firewall prompt appears, choose ‘Allow’ (a standard account needs an administrator password).",
                    )
                }))
                .wrap(),
            );
            ui.add_space(12.0);
            let label = if self.want_system {
                tr("지금 호스팅 시작 (관리자 확인)", "Start hosting (administrator approval)")
            } else {
                tr("지금 호스팅 시작", "Start hosting")
            };
            if ui.add_enabled(!busy, primary_big(ui, label, ui.available_width())).clicked() {
                let mode = if self.want_system { Mode::System } else { Mode::User };
                self.start_portable(ctx, mode);
            }
        });
    }

    fn ui_start_install_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, busy: bool) {
        let p = pal(ui.visuals());
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(ico(I_MONITOR).size(20.0).color(p.weak));
                card_title(ui, tr("설치해서 늘 켜 두기", "Install to stay on"));
            });
            ui.add_space(6.0);
            for line in [
                tr("PC를 켜면 자동으로 시작됩니다.", "Starts automatically with Windows."),
                tr(
                    "잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다.",
                    "Works on the lock screen and administrator (UAC) prompts.",
                ),
                tr("내 PC를 늘 호스트로 쓸 때 추천합니다.", "For a PC you always want to reach."),
            ] {
                ui.horizontal_top(|ui| {
                    ui.label(ico(I_CHECK).size(13.0).color(p.weak));
                    ui.add(egui::Label::new(RichText::new(line).size(13.5).color(p.weak)).wrap());
                });
            }
            ui.add_space(14.0);
            let btn = egui::Button::new((
                egui::Atom::grow(),
                RichText::new(tr("설치 (관리자 확인)", "Install (administrator approval)")).size(14.5),
                egui::Atom::grow(),
            ))
                .corner_radius(egui::CornerRadius::same(10))
                .min_size(egui::vec2(ui.available_width(), 40.0));
            if ui.add_enabled(!busy, btn).clicked() {
                self.install(ctx, false);
            }
        });
    }

    /// 설치 없이 호스팅 중. v: 임시 서비스의 상태 (제어 파이프)
    fn ui_portable(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, v: Option<Value>) {
        self.refresh_addrs(ctx);
        let busy = self.busy.is_some();
        let mine = self.portable.is_some();
        let mode = self.portable.as_ref().map(|p| p.mode).unwrap_or(Mode::System);
        let starting = self.portable.as_ref().is_some_and(|p| p.starting);
        let failed = self.portable.as_ref().and_then(|p| p.failed.clone());
        // 상태: 호스트가 도는지, 포트, 호스트가 쓴 상태(접속한 기기)
        let (running, port, agent, note) = match mode {
            Mode::User => {
                let st = self.portable.as_ref().and_then(|p| p.status.clone());
                let port = st
                    .as_ref()
                    .and_then(|s| s["port"].as_u64())
                    .unwrap_or_else(|| host::config::load(&host::config::user_host_dir()).port as u64);
                (st.is_some(), port, st.unwrap_or(Value::Null), String::new())
            }
            Mode::System => match &v {
                Some(v) => (
                    v["running"].as_bool() == Some(true),
                    v["port"].as_u64().unwrap_or(0),
                    v["agent"].clone(),
                    v["note"].as_str().unwrap_or("").to_string(),
                ),
                None => (false, 0, Value::Null, String::new()),
            },
        };
        // (관리자 확인을 기다리는 동안은 못 끝냄 — 확인이 끝나면 끝낼 수 있다)
        let can_stop = (mine && !(starting && mode == Mode::System)) || v.as_ref().is_some_and(|v| v["admin"].as_bool() == Some(true));
        let cfg = v.as_ref().map(|v| v["relay"].clone()).unwrap_or(Value::Null);
        let r = relay_state(&agent, &cfg);
        let r_state = r["state"].as_str().unwrap_or("off");
        let r_id = r["id"].as_str().unwrap_or("").to_string();
        let has_relay_id = running && r_state != "off" && !r_id.is_empty();
        let first_addr = (port > 0).then(|| self.addrs.first().map(|a| format!("{}:{port}", a.ip))).flatten();
        let p = pal(ui.visuals());

        enum CustomAction {
            Save(String),
            Cancel,
        }
        let mut copy_pw: Option<String> = None;
        let mut copied: Option<(String, String)> = None;
        let mut renew_pw = false;
        let mut custom_act: Option<CustomAction> = None;
        let mut stop_clicked = false;
        let mut restart_clicked = false;

        if running && no_monitor(&agent) {
            no_monitor_card(ui);
        }

        // 맨 위 큰 카드 (접속 비밀번호 + 들락 ID/주소 + 상태 + 끝내기)
        card(ui, |ui| {
            ui.horizontal_top(|ui| {
                let w = ui.available_width();
                let rw = 140.0_f32.min(w * 0.34);
                let lw = (w - rw - 8.0).max(200.0);

                ui.allocate_ui_with_layout(egui::vec2(lw, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(lw);
                    ui.label(hint(tr("접속 비밀번호", "Connection password")));
                    if !mine {
                        ui.label(RichText::new(tr("시작한 창에 나옵니다.", "Shown in the window that started it.")).size(15.0).color(p.weak));
                    } else if let Some(pt) = self.portable.as_mut() {
                        if pt.pw.is_empty() {
                            ui.label(RichText::new("…").monospace().size(26.0).color(p.weak));
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&pt.pw).monospace().size(26.0).strong());
                                if copy_button(ui) {
                                    copy_pw = Some(pt.pw.clone());
                                }
                                if ui
                                    .add_enabled_ui(!busy && !pt.starting, |ui| icon_button(ui, I_REFRESH, tr("새로 만들기", "New")))
                                    .inner
                                    .clicked()
                                {
                                    renew_pw = true;
                                }
                                if pt.custom.is_none()
                                    && ui.add_enabled(!busy && !pt.starting, egui::Button::new(tr("직접 정하기", "Set my own")).small()).clicked()
                                {
                                    pt.custom = Some(String::new());
                                }
                            });
                            if let Some(c) = pt.custom.as_mut() {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(c)
                                            .password(true)
                                            .hint_text(tr("8자 이상", "8 or more characters"))
                                            .desired_width(200.0),
                                    );
                                    let n = c.chars().count();
                                    if ui.add_enabled(n >= 8 && !busy, primary(ui, tr("저장", "Save"))).clicked() {
                                        custom_act = Some(CustomAction::Save(c.clone()));
                                    }
                                    if ui.button(tr("취소", "Cancel")).clicked() {
                                        custom_act = Some(CustomAction::Cancel);
                                    }
                                });
                            }
                            if custom_act.is_some() {
                                pt.custom = None;
                            }
                            ui.add(
                                egui::Label::new(hint(tr(
                                    "호스팅을 끝내면 사라집니다. 바꾸면 접속해 있던 기기는 다시 로그인해야 합니다.",
                                    "It's gone when hosting stops. Changing it signs out connected devices.",
                                )))
                                .wrap(),
                            );
                        }
                    }

                    // 들락 ID (있으면) 또는 첫 접속 주소
                    if has_relay_id {
                        let fmt_id = relay::proto::format_id(&r_id);
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(hint(tr("들락 ID", "Deullak ID")));
                            ui.label(RichText::new(&fmt_id).monospace().size(16.0).strong());
                            if copy_button(ui) {
                                copied = Some((r_id.clone(), fmt_id));
                            }
                        });
                    } else if let Some(addr) = &first_addr {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(hint(tr("주소", "Address")));
                            ui.label(RichText::new(addr).monospace().size(16.0).strong());
                            if copy_button(ui) {
                                copied = Some((addr.clone(), addr.clone()));
                            }
                        });
                    }

                    // 상태 줄
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let (dc, text) = if failed.is_some() {
                            (RED, tr("호스트가 끝났습니다", "The host stopped").to_string())
                        } else if running && port > 0 {
                            (GREEN, if ko() { format!("호스팅 중 · 포트 {port}") } else { format!("Hosting · port {port}") })
                        } else if starting {
                            (
                                ORANGE,
                                if mode == Mode::System {
                                    tr("시작하는 중… (관리자 확인 창을 확인하세요)", "Starting… (check the administrator approval prompt)")
                                } else {
                                    tr("시작하는 중…", "Starting…")
                                }
                                .to_string(),
                            )
                        } else {
                            (ORANGE, if note.is_empty() { tr("시작하는 중…", "Starting…").to_string() } else { note.clone() })
                        };
                        dot(ui, dc);
                        ui.label(RichText::new(text).size(13.5));
                    });

                    // 모드 설명 두 줄
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(hint(match mode {
                            Mode::User => tr(
                                "설치 없이 · 일반 권한 — 잠금 화면과 관리자 확인 창(UAC)은 원격에서 다룰 수 없습니다",
                                "Without installing · normal rights — the lock screen and administrator (UAC) prompts can't be controlled",
                            ),
                            Mode::System => tr("설치 없이 · 잠금 화면·UAC 포함 (임시 서비스)", "Without installing · lock screen and UAC included (temporary service)"),
                        }))
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(hint(match (mine, mode) {
                            (true, Mode::User) => tr("이 창을 닫으면 호스팅이 끝납니다.", "Closing this window ends hosting."),
                            (true, Mode::System) => tr(
                                "이 창을 닫으면 호스팅이 끝나고, 임시 서비스와 방화벽 규칙은 지워집니다.",
                                "Closing this window ends hosting and removes the temporary service and its firewall rule.",
                            ),
                            (false, _) => tr(
                                "다른 들락 창에서 시작한 임시 호스팅입니다. 그 창을 닫으면 끝납니다.",
                                "Temporary hosting started from another Deullak window. It ends when that window closes.",
                            ),
                        }))
                        .wrap(),
                    );
                });

                // 오른쪽: 호스팅 끝내기 단추
                ui.allocate_ui_with_layout(egui::vec2(rw, 0.0), egui::Layout::top_down(egui::Align::Max), |ui| {
                    if ui.add_enabled(can_stop && !busy, egui::Button::new(tr("호스팅 끝내기", "Stop hosting"))).clicked() {
                        stop_clicked = true;
                    }
                });
            });

            if let Some(b) = &self.busy {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{b}{}", tr(" 중…", "…")));
                });
            }
            if let Some(log) = &failed {
                ui.add_space(8.0);
                inset_box(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(log).monospace().size(12.0).color(RED)).wrap());
                });
                ui.add_space(8.0);
                if ui.add(primary(ui, tr("다시 시작", "Start again"))).clicked() {
                    restart_clicked = true;
                }
            }
            if mode == Mode::User && failed.is_none() {
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(tr(
                            "다른 기기에서 접속이 안 되면, Windows 방화벽 창에서 ‘허용’을 눌렀는지 확인하세요.",
                            "If other devices can't connect, check that you chose ‘Allow’ in the Windows Firewall prompt.",
                        ))
                        .color(ORANGE)
                        .size(13.0),
                    )
                    .wrap(),
                );
            }
        });

        if let Some(pw) = copy_pw {
            ui.ctx().copy_text(pw);
            self.note(tr("비밀번호를 복사했습니다", "Password copied"), false);
        }
        if let Some((raw, shown)) = copied {
            ui.ctx().copy_text(raw);
            self.note(format!("{}: {shown}", tr("복사했습니다", "Copied")), false);
        }
        match custom_act {
            Some(CustomAction::Save(pw)) if !pw.is_empty() => self.change_portable_pw(ctx, pw),
            _ if renew_pw => self.change_portable_pw(ctx, host::config::temp_password()),
            _ => {}
        }
        if stop_clicked {
            if mine {
                self.stop_portable();
            } else {
                self.action(ctx, tr("호스팅 끝내기", "Stop hosting"), json!({"cmd": "stop"}));
            }
        }
        if restart_clicked {
            let pw = self.portable.as_ref().map(|p| p.pw.clone()).unwrap_or_default();
            if let Some(pt) = self.portable.as_mut() {
                pt.failed = None;
                pt.starting = true;
            }
            self.run_portable(ctx, Mode::User, pw);
        }

        ui.add_space(CARD_GAP);

        // 지금 접속한 기기 줄
        self.ui_connected_device(ui, &agent);

        // 들어오는 방법 묶음 (설치됨과 같은 함수)
        if port > 0 || running {
            section_title(ui, tr("들어오는 방법", "Ways to connect"));
            let kind = match mode {
                Mode::User => RelayHostKind::UserHost { can: !busy && !starting },
                Mode::System => {
                    let can = !busy && !starting && v.as_ref().is_some_and(|v| v["admin"].as_bool() == Some(true));
                    RelayHostKind::TempService { can }
                }
            };
            self.ui_ways_group(ui, ctx, port, running, &r, &cfg, kind);
        }

        // 보안 묶음 (인증서 지문, 원격 Ctrl+Alt+Del 불가 안내)
        if port > 0 || running {
            section_title(ui, tr("보안", "Security"));
            group(ui, |ui| {
                let has_fp = running && agent["fp"].as_str().is_some_and(|s| !s.is_empty());
                if has_fp {
                    self.ui_cert_row(ui, &agent);
                    row_sep(ui);
                }
                let reason = match mode {
                    Mode::User => tr(
                        "설치 없이 일반 권한으로 호스팅 중에는 사용할 수 없습니다. 설치해서 호스팅해야 합니다.",
                        "Unavailable while hosting without installing at normal rights. Installed hosting is required.",
                    ),
                    Mode::System => tr(
                        "임시 호스팅에서는 시스템 보안 정책을 바꾸지 않습니다. 설치해서 호스팅해야 합니다.",
                        "Temporary hosting does not change system security policy. Installed hosting is required.",
                    ),
                };
                srow_with(
                    ui,
                    "sec_sas_portable",
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.label(ico(I_SHIELD).color(p.weak));
                            ui.label(RichText::new(tr("원격 Ctrl+Alt+Del 허용", "Allow remote Ctrl+Alt+Del")).size(14.5).color(p.weak));
                        });
                        ui.add(egui::Label::new(RichText::new(reason).size(12.5).color(p.weak)).wrap());
                    },
                    |ui| {
                        let mut off = false;
                        ui.add_enabled(false, toggle(&mut off));
                    },
                );
            });
        }
    }
}

/// 공용 네트워크의 주소 밑에 나오는 글. can: 여기서 허용할 수 있는 호스팅인지
fn public_text(net: &str, can: bool) -> String {
    let net = if net.is_empty() { String::new() } else { format!("({net})") };
    match (ko(), can) {
        (true, true) => format!("Windows가 이 네트워크{net}를 공용으로 보고 있어 다른 기기가 이 주소로 들어오지 못합니다. 집이나 사무실처럼 믿을 수 있는 네트워크일 때만 허용하세요."),
        (true, false) => format!("Windows가 이 네트워크{net}를 공용으로 보고 있어 다른 기기가 이 주소로 들어오지 못할 수 있습니다. 믿을 수 있는 네트워크라면 Windows 설정 > 네트워크 및 인터넷에서 연결된 네트워크의 속성을 열고 '개인 네트워크'를 고르세요."),
        (false, true) => format!("Windows treats this network {net} as public, so other devices can't connect to this address. Allow it only on a network you trust, such as your home or office.").replace("  ", " "),
        (false, false) => format!("Windows treats this network {net} as public, so other devices may not be able to connect to this address. If you trust the network, open Windows Settings > Network & internet, open the properties of the connected network and choose 'Private network'.").replace("  ", " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use connect::tests::{click, draw_once, main_with};

    /// 공용 네트워크의 주소에는 까닭과 허용이 나오고, 누른 그 네트워크만 부탁한다. 저절로는 아무것도 부탁하지 않는다
    #[test]
    fn a_public_network_is_told_and_allowed_only_by_pressing() {
        let ctx = egui::Context::default();
        let entry = store::HostEntry { id: "a".into(), routes: vec![Default::default()], ..Default::default() };
        let mut main = main_with(&ctx, vec![entry], String::new());
        let card = |n: u8| host::addrs::Addr { ip: [192, 0, 2, n].into(), prefix: 24, adapter: "Wi-Fi".into(), tailscale: false, mac: None, guid: String::new() };
        let net = |id: &str| host::nets::Net { id: id.into(), name: format!("name-{id}"), kind: host::nets::Kind::Public };
        (main.addrs, main.addrs_at, main.tab) = (vec![card(1), card(2)], Instant::now() + Duration::from_secs(3600), Tab::Hosting);
        let status = |admin: bool| Some(Ok(json!({"ok": true, "admin": admin, "enabled": true, "running": true, "port": 8450, "bind": "0.0.0.0", "tls": true, "has_password": true})));
        main.svc = Some("Running".into());
        main.status = status(true);
        let allow = tr("허용", "Allow");
        let count = |t: &[(String, egui::Pos2)], what: &str| t.iter().filter(|(s, _)| s.contains(what)).count();
        let buttons = |t: &[(String, egui::Pos2)]| t.iter().filter(|(s, _)| s == allow).count();
        // 개인 네트워크뿐
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(count(&t, "192.0.2.") >= 2 && count(&t, "name-") == 0 && buttons(&t) == 0, "{t:?}");
        main.public_nets = vec![([192, 0, 2, 2].into(), net("two"))];
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(count(&t, "name-two") == 1 && buttons(&t) == 1, "{t:?}");
        assert!(main.sent.is_empty());
        click(&mut main, &ctx, allow);
        assert_eq!(main.sent.iter().map(|v| (v["cmd"].as_str().unwrap(), v["net"].as_str().unwrap())).collect::<Vec<_>>(), [("allow_net", "two")]);
        // 바꿀 권한이 없는 사용자는 누를 수 없다
        (main.busy, main.status) = (None, status(false));
        click(&mut main, &ctx, allow);
        assert_eq!(main.sent.len(), 1);
        // 설치 없이 일반 권한으로 호스팅 중: 단추 대신 바꾸는 곳
        assert!(public_text("x", false).contains(tr("Windows 설정", "Windows Settings")) && !public_text("x", true).contains(tr("Windows 설정", "Windows Settings")));
    }

    /// 넘겨받은 중계 서버는 이 PC의 설정 탭에서 보고 지울 수 있다. 칸은 밖에서 바뀐 것을 따라가되 넣는 중인 글은 지키고,
    /// 연결 문자열은 화면에 나오지 않는다
    #[test]
    fn a_handed_over_relay_is_seen_and_removed_in_settings() {
        let ctx = egui::Context::default();
        let entry = store::HostEntry { id: "a".into(), routes: vec![Default::default()], ..Default::default() };
        let mut main = main_with(&ctx, vec![entry], String::new());
        main.tab = Tab::Settings;
        let status = |admin: bool, set: bool, server: bool| {
            Some(Ok(json!({"ok": true, "admin": admin, "relay": {"set": set, "addr": "relay.example.com:8444"}, "relay_server": {"enabled": server}})))
        };
        let remove = tr("호스트에서 지우기", "Remove from the host");
        let shown = |t: &[(String, egui::Pos2)]| t.iter().any(|(s, _)| s == remove);
        for (set, server, want) in [(false, false, false), (true, true, false), (true, false, true)] {
            main.status = status(true, set, server);
            assert_eq!(shown(&draw_once(&mut main, &ctx, false, vec![])), want, "{set} {server}");
        }
        click(&mut main, &ctx, remove);
        assert_eq!(main.sent, [json!({"cmd": "set_relay", "relay": ""})]);
        (main.busy, main.status) = (None, status(false, true, false));
        click(&mut main, &ctx, remove);
        assert_eq!(main.sent.len(), 1, "관리자가 아님");
        // 설치 없이 호스팅하다가 넘겨받음: 칸이 따라간다
        main.store.viewer.relay = "one".into();
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(main.relay_edit == "one" && !shown(&t) && !t.iter().any(|(s, _)| s == "one"), "{t:?}");
        main.relay_edit = "typing".into();
        main.store.viewer.relay = "two".into();
        draw_once(&mut main, &ctx, false, vec![]);
        assert_eq!(main.relay_edit, "typing");
    }

    /// 모니터 수를 적지 않는 예전 호스트의 상태 파일, 아직 세지 못한 것(null)은 경고하지 않는다
    #[test]
    fn warns_only_when_the_host_counted_no_monitor() {
        for (agent, warn) in [
            (json!({"monitors": 0}), true), (json!({"monitors": 1}), false), (json!({"monitors": null}), false),
            (json!({"port": 8443}), false), (Value::Null, false),
        ] {
            assert_eq!(no_monitor(&agent), warn, "{agent}");
        }
    }
}
