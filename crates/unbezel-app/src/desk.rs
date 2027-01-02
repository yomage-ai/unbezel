//! Device page and inbound pairing. Control focus, layout selection and file delivery are independent.
use cpui::{Color, ColorStop, CursorIcon, GradientShape, IconName, Painter, Rect, Sizing, Theme, Ui};
use unbezel_proto::DeviceInfo;

use crate::{
    UiCommand, UnbezelApp, brand_ink, brand_wash, device_icon, platform_enum_label,
    state::PendingInboundInfo,
};

pub(super) const INBOUND_DIALOG: &str = "review_inbound";

pub(super) fn personal_notice(ui: &mut Ui<'_>) {
    ui.text(
        "仅加入自己的设备。成员会同步设备列表和剪贴板，可添加或移除设备，并使用文件、键鼠、画面和茶几。",
    )
    .text_sm();
}

struct DeskRow<'a> {
    device: &'a DeviceInfo,
    detail: String,
    status_tooltip: String,
    status_dot: Color,
    focused: bool,
    selected: bool,
    receiving: bool,
    viewing: bool,
    screen_off: bool,
    dormant: bool,
}

pub(super) fn focus_ink(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x79E8BC)
    } else {
        Color::hex(0x097449)
    }
}

impl DeskRow<'_> {
    #[allow(clippy::too_many_lines)]
    fn label(&self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let id = self.device.id.as_str();
        let screen = self.device.display;
        let ink = brand_ink(&theme);
        ui.row()
            .p(9)
            .rounded(10)
            .bg(if self.selected {
                theme.surface
            } else {
                theme.background
            })
            .children(|ui| {
                ui.icon(device_icon(self.device.platform))
                    .size(22)
                    .text_color(if self.selected { ink } else { theme.foreground });
            });
        ui.column().w_fill().gap(4).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                // Compact connection status dot carrying path + RTT in hover tooltip
                let ((), dot_resp) = ui
                    .row()
                    .w(8)
                    .h(8)
                    .rounded(4)
                    .bg(self.status_dot)
                    .children_with_response(|_| {});
                if !self.status_tooltip.is_empty() {
                    ui.tooltip(&dot_resp, &self.status_tooltip);
                }
                ui.text(id)
                    .font_semibold()
                    .truncate()
                    .tooltip(if self.status_tooltip.is_empty() {
                        id.to_owned()
                    } else {
                        format!("{id} · {}", self.status_tooltip)
                    });
                if self.focused {
                    ui.row()
                        .px(8)
                        .py(2)
                        .gap(5)
                        .rounded(10)
                        .bg(if theme.is_dark() {
                            Color::hex(0x097449).alpha(0.24)
                        } else {
                            Color::hex(0xECFDF3)
                        })
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Keyboard)
                                .size(13)
                                .text_color(focus_ink(&theme));
                            ui.text("键鼠在此")
                                .text_sm()
                                .font_semibold()
                                .text_color(focus_ink(&theme));
                        });
                }
                if self.viewing {
                    let is_phone = crate::remote_viewer::is_phone_platform(self.device.platform);
                    ui.row()
                        .px(8)
                        .py(2)
                        .gap(5)
                        .rounded(10)
                        .bg(brand_wash(&theme))
                        .items_center()
                        .children(|ui| {
                            ui.icon(if is_phone {
                                IconName::Smartphone
                            } else {
                                IconName::Monitor
                            })
                            .size(13)
                            .text_color(ink);
                            ui.text(if is_phone { "小窗中" } else { "画面中" })
                                .text_sm()
                                .font_semibold()
                                .text_color(ink);
                        });
                }
                if self.receiving {
                    ui.row()
                        .px(8)
                        .py(2)
                        .rounded(10)
                        .bg(brand_wash(&theme))
                        .items_center()
                        .children(|ui| {
                            ui.text("接收文件")
                                .text_sm()
                                .font_semibold()
                                .text_color(ink);
                        });
                }
                if self.screen_off {
                    ui.badge("已息屏");
                }
            });
            let subtitle = if self.detail.is_empty() {
                platform_enum_label(Some(self.device.platform)).to_owned()
            } else {
                format!(
                    "{}  ·  {}",
                    platform_enum_label(Some(self.device.platform)),
                    self.detail
                )
            };
            let full_tip = if self.status_tooltip.is_empty() {
                format!(
                    "{subtitle}  ·  {} × {}",
                    screen.pixel_width, screen.pixel_height
                )
            } else if self.dormant {
                format!("{subtitle}  ·  {}", self.status_tooltip)
            } else {
                format!(
                    "{subtitle}  ·  {}  ·  {} × {}",
                    self.status_tooltip, screen.pixel_width, screen.pixel_height
                )
            };
            ui.text(&subtitle)
                .text_sm()
                .muted()
                .truncate()
                .tooltip(full_tip);
        });
    }
}

impl UnbezelApp {
    pub(super) fn focus_screen(&mut self, _ui: &mut Ui<'_>, id: &str) {
        if let Some(peer) = self
            .snap
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id)
            .cloned()
        {
            if !peer.connected && !peer.reachable {
                return;
            }
            if peer.screen_off {
                self.begin_wake_remote_peer(id, true);
                return;
            }
            if !peer.connected && peer.reachable {
                self.enter_remote_workspace(id, Some(peer.fingerprint), false);
                return;
            }
        }
        self.send(UiCommand::FocusDevice {
            device_id: id.to_owned(),
        });
    }

    pub(super) fn remote_focus_active(&self) -> bool {
        let focus = self.snap.active_focus.as_str();
        !focus.is_empty()
            && focus != self.snap.local_id()
            && self
                .snap
                .screen_peers()
                .any(|p| p.connected && p.device.id.as_str() == focus)
    }

    // Return true to bring the canvas back into view after selecting a row far down the list.
    #[allow(clippy::too_many_lines)]
    pub(super) fn render_tab_desk(&mut self, ui: &mut Ui<'_>) -> bool {
        let has_screens = self.snap.screen_peers().next().is_some();
        let mut reveal = false;
        if has_screens {
            self.render_spatial_stage(ui);
        }
        let connected = self
            .snap
            .connected_peers
            .iter()
            .any(|p| p.connected || p.reachable);
        if self.snap.personal_blocked {
            ui.row().w_fill().items_center().children(|ui| {
                ui.text("名册保存失败，已暂停个人空间连接。").text_sm();
                ui.spacer();
                if ui.button("重试保存").outline().small().clicked() {
                    self.send(UiCommand::RetryPersonalSave);
                }
            });
        }
        if connected || self.snap.personal_joined {
            reveal = self.render_connected_devices(ui, has_screens);
        }
        if self.snap.pending_removals > 0 {
            let label = if self.snap.personal_joined {
                "已移除"
            } else {
                "已退出"
            };
            ui.text(format!(
                "{label}，另有 {} 台待同步",
                self.snap.pending_removals
            ))
            .muted()
            .text_sm();
        }
        let nearby: Vec<_> = self
            .snap
            .discovered_peers
            .iter()
            .filter(|d| {
                (d.supports_tables || d.relay_fingerprint.is_some())
                    && !d.fingerprint.is_empty()
                    && !self.snap.personal_devices.iter().any(|m| {
                        unbezel_transport::PeerFingerprint::from_hex(&m.fingerprint)
                            .is_some_and(|fp| fp.short_code().eq_ignore_ascii_case(&d.fingerprint))
                    })
                    && !self
                        .snap
                        .connected_peers
                        .iter()
                        .any(|p| p.connected && p.device.id.as_str() == d.id)
            })
            .cloned()
            .collect();
        if (!connected && !self.snap.personal_joined) || !nearby.is_empty() {
            let theme = ui.theme();
            ui.column()
                .w_fill()
                .px(18)
                .py(14)
                .gap(12)
                .rounded(16)
                .bg(theme.surface)
                .border(1, theme.border)
                .shadow(14, 3, crate::a_card_shadow())
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("附近设备").text_size(16).font_semibold();
                        ui.text(if self.snap.listening {
                            "自动发现中"
                        } else {
                            "本机暂不接收连接"
                        })
                        .muted()
                        .text_sm();
                        ui.spacer();
                        if !connected && !self.snap.personal_joined {
                            self.local_screen.button(ui);
                        }
                        if !connected
                            && !self.snap.personal_joined
                            && ui
                                .button("添加设备")
                                .icon(IconName::Plus)
                                .primary()
                                .small()
                                .clicked()
                        {
                            self.open_add_device_dialog = true;
                        }
                    });
                    if nearby.is_empty() {
                        self.render_discovery_guide(ui);
                    } else {
                        for peer in nearby {
                            self.render_discovered_peer_row(ui, &peer);
                        }
                        if !connected {
                            ui.text("找不到设备？请在两台设备上打开新版 Unbezel，确保连接同一网络或接入同一中继节点。")
                                .muted()
                                .text_sm();
                        }
                    }
                });
        }
        reveal
    }

    fn render_discovery_guide(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let fp = self.snap.fingerprint.clone();
        ui.stack()
            .w_fill()
            .h(232)
            .rounded(14)
            .border(1, theme.border)
            .children(|ui| {
                ui.canvas(Sizing::FILL, 232.0).rounded(14).paint(paint_empty_desk_stage);
                ui.column()
                    .w_fill()
                    .h(232)
                    .px(20)
                    .pt(118)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.text("在另一台设备上打开 Unbezel")
                            .text_size(16)
                            .font_semibold();
                        ui.text("确保两台设备连到同一网络或同一中继节点，发现后选择「加入我的设备」并核对配对码。")
                            .text_sm()
                            .muted();
                        ui.row().pt(4).gap(8).items_center().children(|ui| {
                            if !fp.is_empty() {
                                ui.row()
                                    .px(10)
                                    .py(4)
                                    .gap(6)
                                    .rounded(14)
                                    .bg(theme.surface)
                                    .border(1, theme.border)
                                    .items_center()
                                    .children(|ui| {
                                        ui.text("配对码").text_sm().muted();
                                        ui.text(&fp).text_sm().mono().font_semibold();
                                    });
                            }
                            if ui.button("找不到设备？").ghost().small().clicked() {
                                self.open_add_device_dialog = true;
                            }
                        });
                    });
            });
    }

    fn personal_header(&mut self, ui: &mut Ui<'_>) {
        let reachable_count = self
            .snap
            .personal_devices
            .iter()
            .filter(|m| {
                if m.paused {
                    return false;
                }
                let in_peers = self.snap.connected_peers.iter().any(|p| {
                    (p.connected || p.reachable)
                        && p.fingerprint.eq_ignore_ascii_case(&m.fingerprint)
                });
                let in_wan = self.snap.wan_peer_state(&m.fingerprint).is_some_and(|w| {
                    matches!(w.status.as_str(), "reachable" | "connecting")
                });
                in_peers || in_wan
            })
            .count()
            + 1;
        ui.text("我的设备").text_size(16).font_semibold();
        ui.text(format!(
            "共 {} 台，{reachable_count} 台可达",
            self.snap.personal_devices.len() + 1
        ))
        .ml(8)
        .muted()
        .text_sm();
        ui.spacer();
        self.local_screen.button(ui);
        if ui
            .button("添加设备")
            .icon(IconName::Plus)
            .primary()
            .small()
            .clicked()
        {
            self.open_add_device_dialog = true;
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_connected_devices(&mut self, ui: &mut Ui<'_>, has_screens: bool) -> bool {
        let mut reveal = false;
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .px(18)
            .py(12)
            .gap(6)
            .rounded(16)
            .bg(theme.surface)
            .border(1, theme.border)
            .shadow(14, 3, crate::a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .gap(8)
                    .items_center()
                    .py(3)
                    .children(|ui| {
                        if self.snap.personal_joined {
                            self.personal_header(ui);
                            return;
                        }
                        ui.text("已连接").text_size(16).font_semibold();
                        ui.spacer();
                        if has_screens && !self.remote_focus_active() {
                            ui.text("连按两次 Esc 收回键鼠").muted().text_sm();
                        }
                        self.local_screen.button(ui);
                        if ui
                            .button("添加设备")
                            .icon(IconName::Plus)
                            .primary()
                            .small()
                            .clicked()
                        {
                            self.open_add_device_dialog = true;
                        }
                    });
                if (has_screens || self.snap.personal_joined)
                    && let Some(local) = self.snap.local_device.clone()
                {
                    reveal |= self.desk_row(
                        ui,
                        &local,
                        "本机".into(),
                        "本机".into(),
                        Color::hex(0x10B981),
                        false,
                        false,
                        None,
                    );
                }
                if self.snap.personal_joined {
                    let members = self.snap.personal_devices.clone();
                    // Keep all non-paused personal devices in stable deterministic order so rows
                    // never jump up and down when a device sleeps or loses network; keep only
                    // paused members at the tail.
                    let mut paused_members = Vec::new();
                    for member in members {
                        if member.paused {
                            paused_members.push(member);
                            continue;
                        }
                        if let Some(peer) = self
                            .snap
                            .connected_peers
                            .iter()
                            .find(|p| {
                                (p.connected || p.reachable)
                                    && p.fingerprint.eq_ignore_ascii_case(&member.fingerprint)
                            })
                            .cloned()
                        {
                            let dormant = !peer.connected && peer.reachable;
                            let status_tip = crate::state::AppSnapshot::peer_path_tooltip(&peer);
                            let dot = if peer.screen_off {
                                Color::hex(0x94A3B8)
                            } else if dormant || peer.connection_path.is_relay() {
                                Color::hex(0x60A5FA)
                            } else {
                                Color::hex(0x10B981)
                            };
                            reveal |= self.desk_row(
                                ui,
                                &peer.device,
                                String::new(),
                                status_tip,
                                dot,
                                peer.screen_off,
                                dormant,
                                Some(member.fingerprint.as_str()),
                            );
                        } else if let Some(wan) = self.snap.wan_peer_state(&member.fingerprint)
                            && matches!(wan.status.as_str(), "reachable" | "connecting")
                        {
                            let status_tip = if wan.status == "connecting" {
                                "正在接通工作区…".to_owned()
                            } else {
                                "跨网待机 · 按需接通".to_owned()
                            };
                            let synthetic = DeviceInfo::new(
                                unbezel_proto::DeviceId::new(member.name.as_str()),
                                member.name.clone(),
                                member.platform,
                                unbezel_proto::DeviceRole::Control,
                                unbezel_proto::DisplaySpec::from_diagonal_inches(
                                    1920, 1080, 24.0, 1.0,
                                ),
                                unbezel_proto::DeviceCapabilities::desktop_full(),
                            );
                            reveal |= self.desk_row(
                                ui,
                                &synthetic,
                                String::new(),
                                status_tip,
                                Color::hex(0x60A5FA),
                                false,
                                true,
                                Some(member.fingerprint.as_str()),
                            );
                        } else {
                            reveal |= self.offline_member(ui, &member);
                        }
                    }
                    for member in paused_members {
                        let _ = self.offline_member(ui, &member);
                    }
                }
            });
        reveal
    }

    #[allow(clippy::too_many_lines)]
    fn offline_member(
        &mut self,
        ui: &mut Ui<'_>,
        member: &unbezel_runtime::personal::PersonalDevice,
    ) -> bool {
        let theme = ui.theme();
        let fp = &member.fingerprint;
        let wan = (!member.paused)
            .then(|| self.snap.wan_peer_state(fp))
            .flatten()
            .cloned();
        let wan_failed = wan.as_ref().is_some_and(|w| w.status == "failed");
        let wan_reason = wan
            .as_ref()
            .and_then(|w| w.detail.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未能接通工作区")
            .to_owned();
        let stage_id: Option<String> = (!member.paused)
            .then(|| {
                self.snap
                    .screen_peers()
                    .find(|p| p.fingerprint.eq_ignore_ascii_case(fp))
                    .map(|p| p.device.id.as_str().to_owned())
            })
            .flatten();
        let on_stage = stage_id.is_some();
        let selected = stage_id
            .as_deref()
            .is_some_and(|id| !ui.files_hovering() && self.selected_peer_id.as_deref() == Some(id));
        let bg = if selected {
            brand_wash(&theme).alpha(0.68)
        } else {
            theme.surface
        };
        ui.key(fp, |ui| {
            let ((), response) = ui
                .row()
                .w_fill()
                .px(12)
                .py(9)
                .gap(12)
                .rounded(10)
                .bg(bg)
                .hover(|s| {
                    if on_stage {
                        s.bg(if selected {
                            brand_wash(&theme)
                        } else {
                            theme.background
                        })
                    } else {
                        s
                    }
                })
                .items_center()
                .children_with_response(|ui| {
                    ui.row()
                        .p(9)
                        .rounded(10)
                        .bg(if selected {
                            theme.surface
                        } else {
                            theme.background
                        })
                        .children(|ui| {
                            ui.icon(device_icon(member.platform)).size(22).text_color(
                                if selected {
                                    brand_ink(&theme)
                                } else {
                                    theme.muted_foreground
                                },
                            );
                        });
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            if !member.paused {
                                let dot_col = if wan_failed {
                                    Color::hex(0xEF4444).alpha(0.85)
                                } else {
                                    Color::hex(0x94A3B8).alpha(0.55)
                                };
                                let ((), dot_resp) = ui
                                    .row()
                                    .w(8)
                                    .h(8)
                                    .rounded(4)
                                    .bg(dot_col)
                                    .children_with_response(|_| {});
                                ui.tooltip(
                                    &dot_resp,
                                    if wan_failed {
                                        wan_reason.as_str()
                                    } else {
                                        "当前离线 · 位置已保留，上线后自动同步"
                                    },
                                );
                            }
                            ui.text(&member.name)
                                .font_semibold()
                                .truncate()
                                .tooltip(&member.name);
                            if member.paused {
                                ui.badge("已暂停").warning();
                            } else if wan_failed {
                                ui.badge("跨网连接失败").danger();
                            } else {
                                ui.badge("离线");
                            }
                        });
                        let subtitle = if member.paused {
                            platform_enum_label(Some(member.platform)).to_owned()
                        } else if wan_failed {
                            format!(
                                "{}  ·  {wan_reason}",
                                platform_enum_label(Some(member.platform))
                            )
                        } else {
                            platform_enum_label(Some(member.platform)).to_owned()
                        };
                        ui.text(&subtitle)
                            .text_sm()
                            .muted()
                            .truncate()
                            .tooltip(&subtitle);
                    });
                    if member.paused {
                        if ui.button("恢复连接").outline().small().clicked() {
                            self.send(UiCommand::PausePersonal {
                                fingerprint: fp.clone(),
                                paused: false,
                            });
                        }
                    } else if wan_failed && ui.button("重试").outline().small().clicked() {
                        self.enter_remote_workspace(
                            stage_id.as_deref().unwrap_or(&member.name),
                            Some(fp.clone()),
                            false,
                        );
                    }
                    self.render_offline_member_menu(ui, fp, &member.name, member.paused);
                });
            if !on_stage {
                return false;
            }
            if response.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if response.clicked()
                && let Some(id) = stage_id
            {
                self.selected_peer_id = Some(id);
            }
            response.clicked()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn desk_row(
        &mut self,
        ui: &mut Ui<'_>,
        device: &DeviceInfo,
        detail: String,
        status_tooltip: String,
        status_dot: Color,
        screen_off: bool,
        dormant: bool,
        personal_fp: Option<&str>,
    ) -> bool {
        let id = device.id.as_str();
        let theme = ui.theme();
        let receiving = self.delivery.highlights(id);
        let remote = id != self.snap.local_id();
        let can_cross = !remote || self.snap.screen_peers().any(|p| p.device.id.as_str() == id);
        let recipient = self.snap.file_recipient(id).or_else(|| {
            dormant.then(|| {
                personal_fp.map(|fp| crate::state::FileRecipient {
                    id: id.to_owned(),
                    fingerprint: fp.to_owned(),
                })
            })?
        });
        let selected = if ui.files_hovering() {
            receiving
        } else {
            self.selected_peer_id.as_deref() == Some(id)
        };
        let viewing = remote && self.is_viewing_remote_peer(id);
        let row = DeskRow {
            device,
            detail,
            status_tooltip,
            status_dot,
            focused: self.snap.active_focus == id,
            selected,
            receiving,
            viewing,
            screen_off,
            dormant,
        };
        ui.key(id, |ui| {
            let bg = if selected {
                brand_wash(&theme).alpha(0.68)
            } else {
                theme.surface
            };
            let ((), response) = ui
                .row()
                .w_fill()
                .px(12)
                .py(10)
                .gap(12)
                .rounded(10)
                .bg(bg)
                .hover(|s| {
                    s.bg(if selected {
                        brand_wash(&theme)
                    } else {
                        theme.background
                    })
                })
                .items_center()
                .children_with_response(|ui| {
                    let is_phone = crate::remote_viewer::is_phone_platform(row.device.platform);
                    row.label(ui);
                    if remote {
                        if let Some(target) = &recipient
                            && ui.button("发文件").outline().small().clicked()
                        {
                            self.send(UiCommand::PickAndSendFiles {
                                recipient: target.clone(),
                            });
                        }
                        if remote_screen_action_button(ui, viewing, is_phone) {
                            self.enter_remote_workspace(
                                id,
                                personal_fp.map(str::to_owned),
                                true,
                            );
                        }
                        self.render_device_menu(ui, id);
                    }
                });
            if let Some(recipient) = recipient {
                self.delivery.register(response.rect(), recipient);
            }
            if !can_cross {
                return false;
            }
            if response.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if response.clicked() {
                self.selected_peer_id = Some(id.to_owned());
            }
            response.clicked()
        })
    }
}

fn remote_screen_action_button(ui: &mut Ui<'_>, viewing: bool, is_phone: bool) -> bool {
    let icon = if is_phone {
        IconName::Smartphone
    } else {
        IconName::Monitor
    };
    if viewing {
        let label = if is_phone { "回到小窗" } else { "回到画面" };
        let theme = ui.theme();
        let mut clicked = false;
        ui.with_theme(
            Theme {
                secondary: brand_wash(&theme),
                secondary_foreground: brand_ink(&theme),
                foreground: brand_ink(&theme),
                ..theme
            },
            |ui| {
                clicked = ui.button(label).icon(icon).small().clicked();
            },
        );
        clicked
    } else {
        let label = if is_phone { "手机小窗" } else { "进入画面" };
        ui.button(label).icon(icon).primary().small().clicked()
    }
}

fn paint_empty_desk_stage(p: &mut Painter<'_>) {
    let (width, height) = p.size();
    let theme = *p.theme();
    let stage = Rect::new(0.0, 0.0, width, height);
    let border_col = if theme.is_dark() {
        theme.border_strong
    } else {
        Color::hex(0xE6ECF5)
    };
    let stage_bg = if theme.is_dark() {
        theme.background
    } else {
        Color::hex(0xF7F9FC)
    };
    p.rounded(stage, 14.0, border_col);
    p.rounded(
        Rect::new(1.0, 1.0, (width - 2.0).max(1.0), (height - 2.0).max(1.0)),
        13.0,
        stage_bg,
    );
    // Soft cobalt studio glow strictly inside the rounded stage bounds
    let glow_d = (height * 0.92).min(width * 0.65);
    p.fill_gradient(
        Rect::new((width - glow_d) * 0.5, 4.0, glow_d, glow_d),
        glow_d * 0.5,
        GradientShape::Radial,
        &[
            ColorStop::new(theme.accent.alpha(0.11), 0.0),
            ColorStop::new(theme.accent.alpha(0.03), 0.54),
            ColorStop::new(theme.accent.alpha(0.0), 1.0),
        ],
    );
    // Light 22px studio dot grid
    let dot = Color::hex(0x94A3B8).alpha(0.24);
    let mut gy = 18.0;
    while gy < height - 10.0 {
        let mut gx = 18.0;
        while gx < width - 10.0 {
            p.rounded(Rect::new(gx, gy, 1.5, 1.5), 0.75, dot);
            gx += 22.0;
        }
        gy += 22.0;
    }

    // Two sleek miniature dark-bezel screens joined by a glowing cobalt seam bridge
    let cx = width * 0.5;
    let cy = 62.0;
    let left_r = Rect::new(cx - 102.0, cy - 28.0, 84.0, 54.0);
    let right_r = Rect::new(cx + 18.0, cy - 32.0, 88.0, 62.0);
    for (r, is_left) in [(left_r, true), (right_r, false)] {
        p.rounded(
            Rect::new(r.x, r.y + 4.0, r.w, r.h),
            8.0,
            Color::hex(0x0F172A).alpha(0.10),
        );
        p.rounded(r, 8.0, Color::hex(0x1E2538));
        let glass = Rect::new(r.x + 3.0, r.y + 3.0, r.w - 6.0, r.h - 6.0);
        p.fill_gradient(
            glass,
            5.5,
            GradientShape::Linear(135.),
            &[
                ColorStop::new(
                    if is_left { Color::hex(0x284EF5) } else { Color::hex(0x4F72FF) },
                    0.0,
                ),
                ColorStop::new(Color::hex(0x1631B8), 1.0),
            ],
        );
        // Subtle wave sheen
        p.rounded(
            Rect::new(glass.x + 8.0, glass.y + 10.0, glass.w - 16.0, 6.0),
            3.0,
            Color::hex(0xFFFFFF).alpha(0.20),
        );
    }
    // Glowing cobalt seam connector dot between the two miniature screens
    p.line(
        (left_r.x + left_r.w + 4.0, cy),
        (right_r.x - 4.0, cy),
        2.0,
        theme.accent.alpha(0.72),
    );
    p.rounded(
        Rect::new(cx - 10.0, cy - 10.0, 20.0, 20.0),
        10.0,
        theme.accent,
    );
    p.icon(
        IconName::ArrowLeftRight,
        Rect::new(cx - 6.0, cy - 6.0, 12.0, 12.0),
        Color::hex(0xFFFFFF),
    );
}

#[derive(Debug)]
pub(super) struct InboundReview {
    id: String,
}

impl InboundReview {
    fn new(request: &PendingInboundInfo) -> Self {
        Self {
            id: request.pending_id.clone(),
        }
    }
}

impl UnbezelApp {
    pub(super) fn render_inbound_request(&mut self, ui: &mut Ui<'_>) {
        let Some(request) = self.snap.pending_inbound.first().cloned() else {
            return;
        };
        let theme = ui.theme();
        ui.key(&request.pending_id, |ui| {
            ui.row().w_fill().px(26).pt(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .rounded(10)
                    .px(12)
                    .py(7)
                    .gap(10)
                    .items_center()
                    .bg(brand_wash(&theme))
                    .children(|ui| {
                        ui.icon(request.platform.map_or(IconName::Monitor, device_icon))
                            .size(18)
                            .text_color(brand_ink(&theme));
                        ui.text(&request.device_id)
                            .font_semibold()
                            .truncate()
                            .tooltip(&request.device_id);
                        ui.text("请求连接").text_sm().w(54);
                        ui.spacer();
                        if ui.button("拒绝").ghost().small().clicked() {
                            self.send(UiCommand::RejectPendingInbound {
                                pending_id: request.pending_id.clone(),
                            });
                        }
                        if ui.button("查看请求").outline().small().clicked() {
                            self.inbound_review = Some(InboundReview::new(&request));
                            ui.open_dialog(INBOUND_DIALOG);
                        }
                    });
            });
        });
    }

    pub(super) fn render_inbound_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(review) = self.inbound_review.take() else {
            return;
        };
        // If the original request expires, never transfer this approval to the next request.
        let Some(request) = self
            .snap
            .pending_inbound
            .iter()
            .find(|p| p.pending_id == review.id)
        else {
            ui.close_dialog(INBOUND_DIALOG);
            return;
        };
        let theme = ui.theme();
        let mut close = false;
        ui.dialog(INBOUND_DIALOG)
            .title("查看连接请求")
            .children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.text(&request.device_id)
                        .font_semibold()
                        .w_fill()
                        .truncate()
                        .tooltip(&request.device_id);
                    let info = [
                        platform_enum_label(request.platform),
                        request.remote_addr.trim(),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                    ui.text(&info)
                        .w_fill()
                        .muted()
                        .text_sm()
                        .truncate()
                        .tooltip(&info);
                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(4)
                        .bg(theme.background)
                        .rounded(9)
                        .children(|ui| {
                            ui.text("请与对方核对配对码").text_sm().muted();
                            ui.text(&request.fingerprint)
                                .w_fill()
                                .mono()
                                .font_bold()
                                .text_size(17)
                                .selectable();
                        });
                    personal_notice(ui);
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui.button("拒绝").ghost().clicked() {
                            self.send(UiCommand::RejectPendingInbound {
                                pending_id: review.id.clone(),
                            });
                            close = true;
                        }
                        ui.spacer();
                        if ui.button("稍后").outline().clicked() {
                            close = true;
                        }
                        if ui.button("加入我的设备").primary().clicked() {
                            self.send(UiCommand::ApprovePendingInbound {
                                pending_id: review.id.clone(),
                            });
                            close = true;
                        }
                    });
                });
            });
        if close {
            ui.close_dialog(INBOUND_DIALOG);
        } else if ui.is_dialog_open(INBOUND_DIALOG) {
            self.inbound_review = Some(review);
        }
    }
}

#[cfg(test)]
mod tests;
