//! Device page and inbound pairing. Control focus, layout selection and file delivery are independent.
use cpui::{Color, CursorIcon, IconName, Theme, Ui};
use unbezel_proto::{DeviceInfo, PeerRelation};
#[cfg(test)]
use unbezel_runtime::HubPeerSnapshot;

use crate::{
    NavTab, UiCommand, UnbezelApp, brand_ink, brand_wash, device_icon, platform_enum_label,
    relation_label,
    state::{AppSnapshot, PendingInboundInfo},
};

pub(super) const INBOUND_DIALOG: &str = "review_inbound";

pub(super) fn personal_notice(ui: &mut Ui<'_>) {
    ui.text(
        "仅加入自己的设备。成员可添加和移除设备，自动同步剪贴板，并可使用文件、键鼠、画面和茶几。",
    )
    .text_sm();
    ui.text("首次加入前会备份旧配置。加入后停用这台设备的旧版配对。")
        .text_sm()
        .muted();
}

struct DeskRow<'a> {
    device: &'a DeviceInfo,
    detail: String,
    focused: bool,
    selected: bool,
    receiving: bool,
}

pub(super) fn focus_ink(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x79E8BC)
    } else {
        Color::hex(0x097449)
    }
}

impl DeskRow<'_> {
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
                if self.focused {
                    ui.row().gap(5).items_center().children(|ui| {
                        ui.icon(IconName::Keyboard)
                            .size(16)
                            .text_color(focus_ink(&theme));
                        ui.text("键鼠在此")
                            .w(50)
                            .text_sm()
                            .text_color(focus_ink(&theme));
                    });
                }
                if self.receiving {
                    ui.text("接收文件").w(50).text_sm().text_color(ink);
                }
            });
            let detail = format!(
                "{}  ·  {}",
                platform_enum_label(Some(self.device.platform)),
                self.detail
            );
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
                !self.snap.personal_devices.iter().any(|m| {
                    unbezel_transport::PeerFingerprint::from_hex(&m.fingerprint)
                        .is_some_and(|fp| fp.short_code().eq_ignore_ascii_case(&d.fingerprint))
                }) && !self
                    .snap
                    .connected_peers
                    .iter()
                    .any(|p| p.connected && p.device.id.as_str() == d.id)
            })
            .cloned()
            .collect();
        if (!connected && !self.snap.personal_joined) || !nearby.is_empty() {
            ui.row().w_fill().items_center().children(|ui| {
                ui.text("附近设备").text_size(16).font_semibold();
                ui.spacer();
                ui.text(if self.snap.listening {
                    "自动发现中"
                } else {
                    "本机暂不接收连接"
                })
                .muted()
                .text_sm();
            });
            if nearby.is_empty() {
                self.render_discovery_guide(ui);
            } else {
                for peer in nearby {
                    self.render_discovered_peer_row(ui, &peer);
                }
                if !connected {
                    ui.text("找不到设备？在另一台设备打开 Unbezel，或点「添加设备」输入地址。")
                        .muted()
                        .text_sm();
                }
            }
        }
        reveal
    }

    fn render_discovery_guide(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .py(38)
            .gap(12)
            .rounded(14)
            .bg(theme.background)
            .items_center()
            .children(|ui| {
                ui.row().gap(12).items_center().children(|ui| {
                    for (icon, size) in [
                        (IconName::Laptop, 42),
                        (IconName::ArrowLeftRight, 18),
                        (IconName::Monitor, 42),
                    ] {
                        ui.icon(icon).size(size).text_color(brand_ink(&theme));
                    }
                });
                ui.text("在另一台设备上打开 Unbezel")
                    .text_size(16)
                    .font_semibold();
                ui.text("确保两台设备连到同一网络，发现后即可连接。")
                    .muted();
                if ui.button("找不到设备？").ghost().small().clicked() {
                    self.open_add_device_dialog = true;
                }
            });
    }

    fn personal_header(&self, ui: &mut Ui<'_>) {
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
        .ml(10)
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
    }

    fn render_connected_devices(&mut self, ui: &mut Ui<'_>, has_screens: bool) -> bool {
        let mut reveal = false;
        ui.column().w_fill().gap(8).children(|ui| {
            ui.row().w_fill().items_center().py(3).children(|ui| {
                if self.snap.personal_joined {
                    self.personal_header(ui);
                    return;
                }
                ui.text("已连接").text_size(16).font_semibold();
                ui.spacer();
                if has_screens && !self.remote_focus_active() {
                    ui.text("连按两次 Esc 收回键鼠").muted().text_sm();
                }
            });
            if (has_screens || self.snap.personal_joined)
                && let Some(local) = self.snap.local_device.clone()
            {
                reveal |= self.desk_row(ui, &local, "本机".into(), None);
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
                        reveal |= self.desk_row(
                            ui,
                            &peer.device,
                            "在线".into(),
                            Some(PeerRelation::Personal),
                        );
                    } else {
                        self.offline_member(ui, &member);
                    }
                }
                if self.snap.connected_peers.iter().any(|p| {
                    p.connected
                        && self
                            .snap
                            .personal_fingerprint(p.device.id.as_str())
                            .is_none()
                }) {
                    ui.text("其他连接").text_size(16).font_semibold();
                }
            }
            for peer in self
                .snap
                .connected_peers
                .clone()
                .into_iter()
                .filter(|p| p.connected)
            {
                if self
                    .snap
                    .personal_fingerprint(peer.device.id.as_str())
                    .is_some()
                {
                    continue;
                }
                let relation = self
                    .snap
                    .profile_for_peer(&peer)
                    .map_or(PeerRelation::Personal, |p| p.relation);
                let detail = if self.snap.is_screen_peer(&peer) {
                    relation_label(relation).to_owned()
                } else if relation == PeerRelation::CircleMember {
                    "键鼠和剪贴板已隔离".to_owned()
                } else {
                    "已连接".to_owned()
                };
                reveal |= self.desk_row(ui, &peer.device, detail, Some(relation));
            }
        });
        reveal
    }

    fn offline_member(&self, ui: &mut Ui<'_>, member: &unbezel_runtime::personal::PersonalDevice) {
        let fp = &member.fingerprint;
        ui.key(fp, |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .py(8)
                .gap(10)
                .items_center()
                .children(|ui| {
                    ui.icon(device_icon(member.platform)).size(18);
                    ui.text(&member.name)
                        .w_fill()
                        .truncate()
                        .tooltip(&member.name);
                    ui.text(if member.paused { "已暂停" } else { "离线" })
                        .muted()
                        .text_sm();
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
        relation: Option<PeerRelation>,
    ) -> bool {
        let id = device.id.as_str();
        let theme = ui.theme();
        let receiving = self.delivery.highlights(id);
        let can_cross =
            relation.is_none() || self.snap.screen_peers().any(|p| p.device.id.as_str() == id);
        let recipient = self.snap.file_recipient(id);
        let selected = if ui.files_hovering() {
            receiving
        } else {
            self.selected_peer_id.as_deref() == Some(id)
        };
        let row = DeskRow {
            device,
            detail,
            focused: self.snap.active_focus == id,
            selected,
            receiving,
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
                    row.label(ui);
                    if let Some(relation) = relation {
                        if can_cross {
                            if ui.button("看画面").ghost().small().clicked() {
                                self.open_remote_viewer(id);
                            }
                        } else if let Some(table_id) = self.common_table(id) {
                            if ui.button("打开茶几").ghost().small().clicked() {
                                self.select_table(&table_id);
                                self.active_tab = NavTab::Table;
                            }
                        } else if self.snap.personal_fingerprint(id).is_none()
                            && ui.button("查看权限").ghost().small().clicked()
                        {
                            self.open_device_access(id);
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
                        self.render_device_menu(ui, id, relation);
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

impl UnbezelApp {
    fn common_table(&self, id: &str) -> Option<String> {
        let peer = self
            .snap
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id)?;
        let profile = self.snap.profile_for_peer(peer)?;
        self.snap
            .circles
            .iter()
            .filter(|c| profile.policy.shares_circle(&c.circle_id))
            .min_by_key(|c| c.circle_id != self.table_circle_choice)
            .map(|c| c.circle_id.clone())
    }
}

#[derive(Debug)]
pub(super) struct InboundReview {
    id: String,
    relation: Option<PeerRelation>,
    circles: Vec<String>,
}

impl InboundReview {
    fn new(request: &PendingInboundInfo) -> Self {
        Self {
            id: request.pending_id.clone(),
            relation: None,
            circles: Vec::new(),
        }
    }

    fn render_grants(
        &mut self,
        ui: &mut Ui<'_>,
        snap: &AppSnapshot,
        platform: Option<unbezel_proto::Platform>,
    ) {
        let phone = matches!(platform, Some(unbezel_proto::Platform::Ios));
        ui.text("允许这台设备做什么？").font_semibold();
        ui.radio(
            &mut self.relation,
            Some(PeerRelation::Personal),
            if phone {
                "我的设备 · 共享剪贴板和全部茶几"
            } else {
                "我的设备 · 共用键鼠、剪贴板和全部茶几"
            },
        );
        ui.radio(
            &mut self.relation,
            Some(PeerRelation::CircleMember),
            "互传文件 · 不共享键鼠和剪贴板",
        );
        if !phone {
            ui.radio(
                &mut self.relation,
                Some(PeerRelation::SharedDevice),
                "允许跨屏 · 不共享剪贴板",
            );
        }
        ui.text("共享茶几成员无法查看设备诊断和日志。")
            .text_sm()
            .muted();
        if self.relation == Some(PeerRelation::Personal) {
            ui.text("仅限你自己的设备。新版共享茶几请通过「加入我的设备」同步。")
                .muted()
                .text_sm();
        } else if self.relation.is_some() && snap.circles.iter().any(|c| c.party.is_none()) {
            ui.text("同时共享这些茶几（可选）").font_semibold();
            ui.scroll()
                .w_fill()
                .h((snap.circles.len() as f32 * 32.).min(96.))
                .children(|ui| {
                    for c in snap.circles.iter().filter(|c| c.party.is_none()) {
                        ui.key(&c.circle_id, |ui| {
                            let mut checked = self.circles.contains(&c.circle_id);
                            let (changed, row) = ui
                                .row()
                                .w_fill()
                                .h(32)
                                .items_center()
                                .children_with_response(|ui| {
                                    let changed =
                                        ui.checkbox(&mut checked, "").aria_label(&c.name).changed();
                                    ui.text(&c.name).w_fill().truncate();
                                    changed
                                });
                            ui.tooltip(&row, &c.name);
                            if row.clicked() && !changed {
                                checked = !checked;
                            }
                            if changed || row.clicked() {
                                if checked {
                                    self.circles.push(c.circle_id.clone());
                                } else {
                                    self.circles.retain(|id| id != &c.circle_id);
                                }
                            }
                        });
                    }
                });
        }
    }

    fn approve(&self, snap: &AppSnapshot) -> Option<UiCommand> {
        let relation = self.relation?;
        let circle_ids = snap
            .circles
            .iter()
            .filter(|c| {
                c.party.is_none()
                    && relation != PeerRelation::Personal
                    && self.circles.contains(&c.circle_id)
            })
            .map(|c| c.circle_id.clone())
            .collect();
        Some(UiCommand::ApprovePendingInbound {
            pending_id: self.id.clone(),
            remember: true,
            relation,
            circle_ids,
        })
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
        let Some(mut review) = self.inbound_review.take() else {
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
                        request.owner_label.trim(),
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
                    if request.personal_pair {
                        review.relation = Some(PeerRelation::Personal);
                        personal_notice(ui);
                    } else {
                        review.render_grants(ui, &self.snap, request.platform);
                    }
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
                        if ui
                            .button(if request.personal_pair {
                                "加入我的设备"
                            } else {
                                "允许并记住"
                            })
                            .primary()
                            .disabled(review.relation.is_none())
                            .clicked()
                            && let Some(command) = review.approve(&self.snap)
                        {
                            self.send(command);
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
