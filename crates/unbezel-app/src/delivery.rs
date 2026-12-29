//! A drag uses the geometry shown in the last painted frame. It never inherits
//! the layout selection, the keyboard focus, or a previous file's destination.
use cpui::{Rect, Ui};

use crate::{NavTab, UiCommand, UnbezelApp, state::FileRecipient};

const CHOOSE: &str = "choose_file_recipient";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Destination {
    Device(FileRecipient),
    Table(String),
    TableOverlay(String),
    Choose,
    Blocked,
}

#[derive(Default)]
pub(super) struct Delivery {
    viewport: Option<Rect>,
    zones: Vec<(Rect, FileRecipient)>,
    obstacles: Vec<Rect>,
    composer_rect: Option<Rect>,
    popup_open: bool,
    preview: Option<Destination>,
    pending: Vec<String>,
}

impl Delivery {
    pub(super) fn set_viewport(&mut self, rect: Rect) {
        self.viewport = Some(rect);
    }

    pub(super) fn register(&mut self, rect: Rect, recipient: FileRecipient) {
        self.zones.push((rect, recipient));
    }

    /// Excludes overlaid interactive chrome (such as stage zoom, quick-dock controls,
    /// or floating tabletop panels) from acting as hidden drop targets.
    pub(super) fn block(&mut self, rect: Rect) {
        if rect.w > 0.0 && rect.h > 0.0 {
            self.obstacles.push(rect);
        }
    }

    /// Marks the tabletop note composer overlay so external text/file drops over its inputs
    /// never bypass the composer and publish straight onto the table.
    pub(super) fn block_composer(&mut self, rect: Rect) {
        if rect.w > 0.0 && rect.h > 0.0 {
            self.obstacles.push(rect);
            self.composer_rect = Some(rect);
        }
    }

    /// Marks an open popup menu/dropdown so external drops cannot pierce through it
    /// to underlying devices.
    pub(super) fn set_popup_open(&mut self) {
        self.popup_open = true;
    }

    pub(super) fn highlights(&self, id: &str) -> bool {
        matches!(&self.preview, Some(Destination::Device(peer)) if peer.id == id)
    }

    pub(super) fn highlights_table(&self, circle_id: &str) -> bool {
        matches!(&self.preview, Some(Destination::Table(id)) if id == circle_id)
    }

    fn hit(&self, pointer: Option<(f32, f32)>) -> Option<&FileRecipient> {
        let (x, y) = pointer?;
        if !self.viewport?.contains(x, y) {
            return None;
        }
        if self.obstacles.iter().any(|rect| rect.contains(x, y)) {
            return None;
        }
        self.zones
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, peer)| peer)
    }
}

impl UnbezelApp {
    fn destination(&self, ui: &Ui<'_>) -> Destination {
        if self.delivery.popup_open
            || [
                CHOOSE,
                crate::DIALOG_PAIR,
                crate::DIALOG_ADD_DEVICE,
                crate::DIALOG_CREATE_CIRCLE,
                crate::DIALOG_UPDATE,
                crate::DIALOG_REMOVE_PERSONAL,
                crate::desk::INBOUND_DIALOG,
                crate::table_drawer::DIALOG_WITHDRAW_ITEM,
            ]
            .iter()
            .any(|k| ui.is_dialog_open(*k))
            || ui.is_dialog_open(("退出个人空间", "leave-personal"))
            || self
                .snap
                .personal_devices
                .iter()
                .any(|m| ui.is_dialog_open(("移除设备", m.fingerprint.as_str())))
            || self
                .snap
                .connected_peers
                .iter()
                .any(|p| ui.is_dialog_open(("移除设备", p.fingerprint.as_str())))
        {
            return Destination::Blocked;
        }
        match self.active_tab {
            NavTab::Table => {
                let id = &self.table_circle_choice;
                let Some(table) = self.snap.circles.iter().find(|c| &c.circle_id == id) else {
                    return Destination::Blocked;
                };
                if ui.is_dialog_open(("退出", id.as_str()))
                    || ui.is_dialog_open(("解散", id.as_str()))
                    || table
                        .parties
                        .iter()
                        .any(|member| ui.is_dialog_open(("移出", format!("{id}:{}", member.id))))
                {
                    return Destination::Blocked;
                }
                if let Some((x, y)) = ui.pointer() {
                    let over_obstacle = self.delivery.obstacles.iter().any(|r| r.contains(x, y));
                    let outside_body = self
                        .delivery
                        .viewport
                        .is_some_and(|vp| !vp.contains(x, y));
                    if over_obstacle || outside_body {
                        return Destination::TableOverlay(id.clone());
                    }
                }
                Destination::Table(id.clone())
            }
            NavTab::Desk
                if !ui.dropped_files().is_empty()
                    || (ui.files_hovering() && ui.dropped_text().is_none()) =>
            {
                match self.delivery.hit(ui.pointer()) {
                    Some(peer) if self.snap.file_recipient(&peer.id).as_ref() == Some(peer) => {
                        Destination::Device(peer.clone())
                    }
                    _ => Destination::Choose,
                }
            }
            _ => Destination::Blocked,
        }
    }

    pub(super) fn handle_drops(&mut self, ui: &mut Ui<'_>) -> Option<String> {
        let files = ui.dropped_files();
        let text = ui.dropped_text().map(str::trim).filter(|s| !s.is_empty());
        let dropped = !files.is_empty() || text.is_some();
        let hovering = ui.files_hovering() || ui.text_hovering();
        let previous = self.delivery.preview.take();
        let over_composer = ui
            .pointer()
            .is_some_and(|(x, y)| self.delivery.composer_rect.is_some_and(|r| r.contains(x, y)));
        if !hovering && !dropped {
            self.delivery.zones.clear();
            self.delivery.obstacles.clear();
            self.delivery.composer_rect = None;
            self.delivery.popup_open = false;
            return None;
        }
        let mut target = self.destination(ui);
        self.delivery.zones.clear();
        self.delivery.obstacles.clear();
        self.delivery.composer_rect = None;
        self.delivery.popup_open = false;
        // A disconnect can move the next device under a stationary pointer.
        // Require a fresh choice if the previewed recipient disappeared.
        if let Some(old) = previous.as_ref() {
            let lost = match old {
                Destination::Device(p) => self.snap.file_recipient(&p.id).as_ref() != Some(p),
                Destination::Table(cid) | Destination::TableOverlay(cid) => {
                    cid != &self.table_circle_choice
                }
                Destination::Blocked => true,
                Destination::Choose => false,
            };
            let text_dropped_into_composer = dropped
                && files.is_empty()
                && over_composer
                && matches!(target, Destination::TableOverlay(_));
            if lost || (dropped && &target != old && !text_dropped_into_composer) {
                target = Destination::Blocked;
            }
        }
        if !dropped {
            let message = match &target {
                Destination::Device(p) => format!("发送给「{}」", p.id),
                Destination::Table(_) => format!("放到「{}」，成员可取", self.active_circle_name()),
                Destination::TableOverlay(_) => {
                    if over_composer && ui.text_hovering() && !ui.files_hovering() {
                        "可在便签栏内编辑后再点「放便签」".into()
                    } else {
                        "请移到茶几空白处松手即可分享".into()
                    }
                }
                Destination::Choose => "拖到设备上发送，或松开后选择设备".into(),
                Destination::Blocked => "此处无法投放，请重新选择目标".into(),
            };
            self.delivery.preview = Some(target);
            return Some(message);
        }
        let paths: Vec<_> = files.iter().map(|p| p.display().to_string()).collect();
        match target {
            Destination::Table(circle_id) => {
                let drop_pos = self.main_table_board.resolved_drop_norm(ui.pointer());
                let note = self.table_note();
                if note.is_some() {
                    self.table_note_input.clear();
                }
                if !paths.is_empty() {
                    self.send(UiCommand::PublishTableFiles {
                        circle_id,
                        paths,
                        note,
                        drop_pos,
                    });
                } else if let Some(text) = text {
                    self.send(UiCommand::PublishTableText {
                        circle_id,
                        text: text.to_owned(),
                        note,
                        drop_pos,
                    });
                }
            }
            Destination::TableOverlay(_) => {
                // Dropping text onto the open note composer should stay inside the composer
                // without publishing directly or flashing a warning toast.
                if !(over_composer && paths.is_empty()) {
                    ui.toast("未发送")
                        .description("请拖到茶几空白处再松手。")
                        .warning();
                }
            }
            Destination::Device(recipient) => self.send(UiCommand::SendFiles { recipient, paths }),
            Destination::Choose => {
                self.delivery.pending = paths;
                ui.open_dialog(CHOOSE);
            }
            Destination::Blocked => {
                ui.toast("未发送")
                    .description("请重新拖到指定设备或已加入的茶几。")
                    .warning();
            }
        }
        None
    }

    pub(super) fn render_recipient_dialog(&mut self, ui: &mut Ui<'_>) {
        if self.delivery.pending.is_empty() {
            return;
        }
        let mut chosen = None;
        let mut cancel = false;
        ui.dialog(CHOOSE).title("选择接收设备").children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                let recipients: Vec<_> = self
                    .snap
                    .connected_peers
                    .iter()
                    .filter_map(|p| self.snap.file_recipient(p.device.id.as_str()))
                    .collect();
                if recipients.is_empty() {
                    ui.text("暂无可接收文件的设备，请先连接设备。").muted();
                } else {
                    ui.text(format!("将 {} 个项目发送给", self.delivery.pending.len()))
                        .muted();
                    ui.scroll()
                        .w_fill()
                        .h((recipients.len() as f32 * 46.).min(230.))
                        .children(|ui| {
                            for peer in recipients {
                                ui.key(&peer.id, |ui| {
                                    ui.row()
                                        .h(46)
                                        .w_fill()
                                        .gap(10)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(&peer.id).w_fill().truncate().tooltip(&peer.id);
                                            if ui.button("发送").outline().small().clicked() {
                                                chosen = Some(peer.clone());
                                            }
                                        });
                                });
                            }
                        });
                }
                cancel = ui.button("取消").ghost().clicked();
            });
        });
        if let Some(recipient) = chosen {
            let paths = std::mem::take(&mut self.delivery.pending);
            self.send(UiCommand::SendFiles { recipient, paths });
            ui.close_dialog(CHOOSE);
        } else if cancel || !ui.is_dialog_open(CHOOSE) {
            self.delivery.pending.clear();
            ui.close_dialog(CHOOSE);
        }
    }
}
