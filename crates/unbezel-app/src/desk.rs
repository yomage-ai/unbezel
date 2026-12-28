//! Device page and inbound pairing. Control focus, layout selection and file delivery are independent.
use cpui::{Color, ColorStop, CursorIcon, GradientShape, IconName, Painter, Rect, Sizing, Theme, Ui};
use unbezel_proto::DeviceInfo;
#[cfg(test)]
use unbezel_runtime::HubPeerSnapshot;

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
    focused: bool,
    selected: bool,
    receiving: bool,
    viewing: bool,
    slide_screen: bool,
    relayed: bool,
    p2p_wan: bool,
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
                ui.text(id).font_semibold().truncate().tooltip(id);
                if self.relayed {
                    ui.row()
                        .px(7)
                        .py(2)
                        .gap(4)
                        .rounded(10)
                        .bg(theme.muted)
                        .border(1, theme.border)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Globe)
                                .size(12)
                                .text_color(theme.muted_foreground);
                            ui.text("中继")
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.muted_foreground);
                        });
                } else if self.p2p_wan {
                    ui.row()
                        .px(7)
                        .py(2)
                        .gap(4)
                        .rounded(10)
                        .bg(if theme.is_dark() {
                            Color::hex(0x097449).alpha(0.22)
                        } else {
                            Color::hex(0xECFDF3)
                        })
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Globe)
                                .size(12)
                                .text_color(focus_ink(&theme));
                            ui.text("P2P")
                                .text_sm()
                                .font_semibold()
                                .text_color(focus_ink(&theme));
                        });
                }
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
            });
            let is_phone = crate::remote_viewer::is_phone_platform(self.device.platform);
            let detail = if self.slide_screen {
                format!(
                    "{}  ·  {}  ·  {}",
                    platform_enum_label(Some(self.device.platform)),
                    self.detail,
                    if is_phone { "滑出小窗" } else { "滑入本屏" }
                )
            } else {
                format!(
                    "{}  ·  {}",
                    platform_enum_label(Some(self.device.platform)),
                    self.detail
                )
            };
            ui.text(&detail)
                .text_sm()
                .muted()
                .truncate()
                .tooltip(format!(
                    "{detail}  ·  {} × {}",
                    screen.pixel_width, screen.pixel_height
                ));
        });
    }
}

impl UnbezelApp {
    pub(super) fn focus_screen(&self, ui: &mut Ui<'_>, id: &str) {
        if self
            .snap
            .connected_peers
            .iter()
            .any(|p| p.screen_off && p.device.id.as_str() == id)
        {
            ui.toast(format!("「{id}」已息屏，亮屏后再切换键鼠"));
            return;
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
                .any(|p| p.device.id.as_str() == focus)
    }

    // Return true to bring the canvas back into view after selecting a row far down the list.
    pub(super) fn render_tab_desk(&mut self, ui: &mut Ui<'_>) -> bool {
        let has_screens = self.snap.screen_peers().next().is_some();
        let mut reveal = false;
        if has_screens {
            self.render_spatial_stage(ui);
        }
        let connected = self.snap.connected_peers.iter().any(|p| p.connected);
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
                d.supports_tables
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
                            ui.text("找不到设备？请在两台设备上打开新版 Unbezel，确保连接同一网络。")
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
                        ui.text("确保两台设备连到同一网络，发现后选择「加入我的设备」并核对配对码。")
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
        let online = self
            .snap
            .connected_peers
            .iter()
            .filter(|p| {
                self.snap
                    .personal_fingerprint(p.device.id.as_str())
                    .is_some()
            })
            .count()
            + 1;
        ui.text("我的设备").text_size(16).font_semibold();
        ui.text(format!(
            "共 {} 台，{online} 台在线",
            self.snap.personal_devices.len() + 1
        ))
        .ml(8)
        .muted()
        .text_sm();
        ui.spacer();
        let local = self
            .snap
            .local_device
            .as_ref()
            .map_or("本机", |d| d.id.as_str());
        if crate::confirm_removal(
            ui,
            "退出个人空间",
            "leave-personal",
            local,
            "本机将停止与个人设备协作。其他设备仍可互联，已下载的文件会保留。",
        ) {
            self.send(UiCommand::LeavePersonal);
        }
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
                ui.row().w_fill().gap(8).items_center().py(3).children(|ui| {
                    if self.snap.personal_joined {
                        self.personal_header(ui);
                        return;
                    }
                    ui.text("已连接").text_size(16).font_semibold();
                    ui.spacer();
                    if has_screens && !self.remote_focus_active() {
                        ui.text("连按两次 Esc 收回键鼠").muted().text_sm();
                    }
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
                    reveal |= self.desk_row(ui, &local, "本机".into(), false, false);
                }
                if self.snap.personal_joined {
                    for member in self.snap.personal_devices.clone() {
                        if let Some(peer) = self
                            .snap
                            .connected_peers
                            .iter()
                            .find(|p| {
                                p.connected
                                    && !member.paused
                                    && p.fingerprint.eq_ignore_ascii_case(&member.fingerprint)
                            })
                            .cloned()
                        {
                            let (path_label, relayed) =
                                crate::state::AppSnapshot::peer_path_info(&peer);
                            let p2p_wan = peer.connection_path.is_p2p_wan();
                            let path_with_rtt = if peer.rtt_ms > 0.0 {
                                format!(
                                    "{path_label} · {}",
                                    crate::state::format_rtt_ms(peer.rtt_ms)
                                )
                            } else {
                                path_label.to_owned()
                            };
                            let state = if peer.screen_off {
                                format!("已息屏  ·  {path_with_rtt}")
                            } else {
                                path_with_rtt
                            };
                            reveal |= self.desk_row(ui, &peer.device, state, relayed, p2p_wan);
                        } else {
                            self.offline_member(ui, &member);
                        }
                    }
                }
            });
        reveal
    }

    #[allow(clippy::too_many_lines)]
    fn offline_member(&self, ui: &mut Ui<'_>, member: &unbezel_runtime::personal::PersonalDevice) {
        let theme = ui.theme();
        let fp = &member.fingerprint;
        let wan = (!member.paused)
            .then(|| self.snap.wan_peer_state(fp))
            .flatten();
        let wan_status = wan.map_or("", |w| w.status.as_str());
        let is_phone = crate::remote_viewer::is_phone_platform(member.platform);
        ui.key(fp, |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .py(9)
                .gap(12)
                .rounded(10)
                .items_center()
                .children(|ui| {
                    ui.row()
                        .p(9)
                        .rounded(10)
                        .bg(if wan_status == "reachable" || wan_status == "connecting" {
                            brand_wash(&theme)
                        } else {
                            theme.background
                        })
                        .children(|ui| {
                            ui.icon(device_icon(member.platform)).size(22).text_color(
                                if wan_status == "reachable" || wan_status == "connecting" {
                                    brand_ink(&theme)
                                } else {
                                    theme.muted_foreground
                                },
                            );
                        });
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text(&member.name)
                                .font_semibold()
                                .truncate()
                                .tooltip(&member.name);
                            if member.paused {
                                ui.badge("已暂停").warning();
                            } else if wan_status == "reachable" {
                                ui.badge("可跨网连接").primary();
                            } else if wan_status == "connecting" {
                                ui.badge("中继连接中…").primary();
                            } else if wan_status == "failed" {
                                ui.badge("跨网连接失败").warning();
                            } else {
                                ui.badge("离线");
                            }
                        });
                        let subtitle = if member.paused {
                            platform_enum_label(Some(member.platform)).to_owned()
                        } else if wan_status == "reachable" {
                            format!(
                                "{}  ·  跨网中继在线，按需建立安全会话",
                                platform_enum_label(Some(member.platform))
                            )
                        } else if wan_status == "connecting" {
                            format!(
                                "{}  ·  正在通过中继节点建立连接…",
                                platform_enum_label(Some(member.platform))
                            )
                        } else if wan_status == "failed" {
                            let reason = wan
                                .and_then(|w| w.detail.as_deref())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("中继握手未完成");
                            format!("{}  ·  {reason}", platform_enum_label(Some(member.platform)))
                        } else {
                            platform_enum_label(Some(member.platform)).to_owned()
                        };
                        ui.text(&subtitle)
                            .text_sm()
                            .muted()
                            .truncate()
                            .tooltip(&subtitle);
                    });
                    if !member.paused {
                        if wan_status == "reachable" {
                            let viewer_label = if is_phone { "手机小窗" } else { "远程画面" };
                            let viewer_icon = if is_phone {
                                IconName::Smartphone
                            } else {
                                IconName::Monitor
                            };
                            if ui
                                .button(viewer_label)
                                .icon(viewer_icon)
                                .primary()
                                .small()
                                .clicked()
                            {
                                self.send(UiCommand::ConnectPeerViaRelay {
                                    fingerprint: fp.clone(),
                                    open_viewer: true,
                                });
                            }
                            if ui.button("连接").outline().small().clicked() {
                                self.send(UiCommand::ConnectPeerViaRelay {
                                    fingerprint: fp.clone(),
                                    open_viewer: false,
                                });
                            }
                        } else if wan_status == "failed"
                            && ui.button("重试").outline().small().clicked()
                        {
                            self.send(UiCommand::ConnectPeerViaRelay {
                                fingerprint: fp.clone(),
                                open_viewer: false,
                            });
                        }
                    }
                    if ui
                        .button(if member.paused {
                            "恢复连接"
                        } else {
                            "暂停连接"
                        })
                        .outline()
                        .small()
                        .clicked()
                    {
                        self.send(UiCommand::PausePersonal {
                            fingerprint: fp.clone(),
                            paused: !member.paused,
                        });
                    }
                    self.remove_personal_button(ui, fp, &member.name);
                });
        });
    }

    fn remove_personal_button(&self, ui: &mut Ui<'_>, fp: &str, name: &str) {
        if crate::confirm_removal(
            ui,
            "移除设备",
            fp,
            name,
            "所有个人设备收到变更后都会停止与它协作。再次加入需要双方重新配对。",
        ) {
            self.send(UiCommand::RemovePersonal {
                fingerprint: fp.to_owned(),
            });
        }
    }

    fn desk_row(
        &mut self,
        ui: &mut Ui<'_>,
        device: &DeviceInfo,
        detail: String,
        relayed: bool,
        p2p_wan: bool,
    ) -> bool {
        let id = device.id.as_str();
        let theme = ui.theme();
        let receiving = self.delivery.highlights(id);
        let remote = id != self.snap.local_id();
        let can_cross = !remote || self.snap.screen_peers().any(|p| p.device.id.as_str() == id);
        let recipient = self.snap.file_recipient(id);
        let selected = if ui.files_hovering() {
            receiving
        } else {
            self.selected_peer_id.as_deref() == Some(id)
        };
        let viewing = remote && self.active_remote_screen_id() == Some(id);
        let slide_screen = remote && (relayed || p2p_wan || self.snap.is_slide_screen(id));
        let row = DeskRow {
            device,
            detail,
            focused: self.snap.active_focus == id,
            selected,
            receiving,
            viewing,
            slide_screen,
            relayed,
            p2p_wan,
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
                        if remote_screen_action_button(ui, viewing, is_phone) {
                            self.open_remote_viewer(id);
                        }
                        if let Some(target) = &recipient
                            && ui.button("发文件").outline().small().clicked()
                        {
                            self.send(UiCommand::PickAndSendFiles {
                                recipient: target.clone(),
                            });
                        }
                        if let Some(fp) = self.snap.personal_fingerprint(id) {
                            self.remove_personal_button(ui, fp, id);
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
        let label = if is_phone { "手机小窗" } else { "远程画面" };
        ui.button(label).icon(icon).ghost().small().clicked()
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
