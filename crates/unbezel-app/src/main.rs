#![recursion_limit = "256"]
#![allow(clippy::unreadable_literal)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod remote_viewer;
mod stage;
mod state;
mod updater;

use std::sync::mpsc as std_mpsc;

use cpui::{
    App, AppControl, Appearance, Bitmap, Color, Options, Rect, Sizing, Style, Theme, Ui, Window,
};
use cpui_desktop::{Tray, TrayEvent, TrayItem, TrayMenu};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use unbezel_proto::{
    CirclePreset, DeviceMode, DeviceUpdateStatus, PeerRelation, PermissionPolicy, UpdateStage,
};

use crate::backend::{
    LaunchOptions, TraySnapshot, UiCommand, UiEventSink, UiPushEvent, spawn_backend,
};
use crate::remote_viewer::{
    ClickMode, LiveRefreshRate, RemoteViewerState, build_target_options,
    render_interactive_frame_surface, render_viewer_window, viewer_window, viewer_window_options,
};
use crate::stage::{StageAction, StageDragState, render_spatial_stage};
use crate::state::{
    AppSnapshot, CommandResultInfo, DiscoveredPeerInfo, LogEntryInfo, NetDoctorReport,
    PermissionsSnapshot, QrMatrix, ToastPayload, circle_preset_label, device_mode_label,
    format_bytes, format_time_hms, platform_enum_label, platform_label, relation_label,
};

#[cfg(target_os = "macos")]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/UnbezelTemplate@2x.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/black-32.png");

const MENU_ID_STATUS: &str = "tray_status";
const MENU_ID_SHOW: &str = "tray_show";
const MENU_ID_REMOTE_VIEWER: &str = "tray_remote_viewer";
const MENU_ID_TOGGLE_LISTEN: &str = "tray_toggle_listen";
const MENU_ID_ESCAPE: &str = "tray_escape";
const MENU_ID_STOP_ALL: &str = "tray_stop_all";
const MENU_ID_CHECK_UPDATE: &str = "tray_check_update";
const MENU_ID_QUIT: &str = "tray_quit";

const DIALOG_QR: &str = "qr_connect";
const DIALOG_PAIR: &str = "pair_confirm";
const DIALOG_UPDATE: &str = "app_update";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Desk,
    Share,
    Agent,
    Perms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogFilter {
    All,
    Issues,
}

#[derive(Debug, Clone)]
struct PendingPairModal {
    peer_id: String,
    platform: String,
    addr: String,
    fingerprint: String,
    remember: bool,
}

struct UnbezelApp {
    backend_tx: tokio_mpsc::UnboundedSender<UiCommand>,
    event_rx: std_mpsc::Receiver<UiPushEvent>,
    event_sink: UiEventSink,
    waker_bound: bool,

    // Native system tray (`cpui-desktop`)
    tray: Option<Tray>,
    tray_initialized: bool,
    tray_snapshot: TraySnapshot,
    hide_main_requested: bool,
    open_viewer_requested: bool,
    quit_requested: bool,

    // Application state hydrated from backend
    snap: AppSnapshot,
    active_tab: NavTab,
    appearance: Appearance,
    appearance_hydrated: bool,
    appearance_dirty: bool,
    selected_peer_id: Option<String>,
    stage_drag: StageDragState,

    // Option 2: Dedicated independent Remote Screen Viewer window state
    viewer: RemoteViewerState,

    // Form inputs & transient UI states
    manual_target_input: String,
    device_id_input: String,
    device_id_synced: String,
    owner_label_input: String,
    owner_label_synced: String,
    space_join_code_input: String,
    circle_name_input: String,
    circle_preset_choice: String,
    circle_join_code_input: String,
    circle_join_as_shared: bool,
    table_circle_choice: String,
    table_note_input: String,
    table_text_input: String,
    file_target_choice: String,
    clip_target_choice: String,
    clip_text_input: String,
    exec_target_choice: String,
    exec_cmd_input: String,
    exec_cwd_input: String,
    exec_running: bool,
    exec_result: Option<CommandResultInfo>,
    net_doctor_running: bool,
    net_doctor_report: Option<NetDoctorReport>,

    // P0 Permission Policy draft form
    policy_draft: PermissionPolicy,
    policy_roots_input: String,
    policy_hydrated: bool,

    // Logs & pending notifications
    logs: Vec<LogEntryInfo>,
    log_filter: LogFilter,
    pending_toasts: Vec<ToastPayload>,

    // Modals
    open_qr_dialog: bool,
    pending_pair: Option<PendingPairModal>,
    open_pair_dialog: bool,
    open_update_dialog: bool,
    update_manifest_input: String,
    update_manifest_synced: String,
}

impl UnbezelApp {
    fn new(
        backend_tx: tokio_mpsc::UnboundedSender<UiCommand>,
        event_rx: std_mpsc::Receiver<UiPushEvent>,
        event_sink: UiEventSink,
    ) -> Self {
        let _ = backend_tx.send(UiCommand::Init);
        Self {
            backend_tx,
            event_rx,
            event_sink,
            waker_bound: false,
            tray: None,
            tray_initialized: false,
            tray_snapshot: TraySnapshot {
                status_text: "Unbezel · 正在初始化".to_owned(),
                tooltip: "Unbezel — 多设备桌面空间".to_owned(),
                listening: false,
                connected_count: 0,
                minimize_to_tray: true,
                update_available_version: None,
                update_fleet_count: 0,
                update_in_progress: false,
            },
            hide_main_requested: false,
            open_viewer_requested: false,
            quit_requested: false,
            snap: AppSnapshot::default(),
            active_tab: NavTab::Desk,
            appearance: Appearance::System,
            appearance_hydrated: false,
            appearance_dirty: false,
            selected_peer_id: None,
            stage_drag: StageDragState::default(),
            viewer: RemoteViewerState::default(),
            manual_target_input: String::new(),
            device_id_input: String::new(),
            device_id_synced: String::new(),
            owner_label_input: String::new(),
            owner_label_synced: String::new(),
            space_join_code_input: String::new(),
            circle_name_input: "我家".to_owned(),
            circle_preset_choice: "home".to_owned(),
            circle_join_code_input: String::new(),
            circle_join_as_shared: false,
            table_circle_choice: String::new(),
            table_note_input: String::new(),
            table_text_input: String::new(),
            file_target_choice: String::new(),
            clip_target_choice: String::new(),
            clip_text_input: String::new(),
            exec_target_choice: String::new(),
            exec_cmd_input: String::new(),
            exec_cwd_input: String::new(),
            exec_running: false,
            exec_result: None,
            net_doctor_running: false,
            net_doctor_report: None,
            policy_draft: PermissionPolicy::default(),
            policy_roots_input: String::new(),
            policy_hydrated: false,
            logs: Vec::new(),
            log_filter: LogFilter::All,
            pending_toasts: Vec::new(),
            open_qr_dialog: false,
            pending_pair: None,
            open_pair_dialog: false,
            open_update_dialog: false,
            update_manifest_input: String::new(),
            update_manifest_synced: String::new(),
        }
    }

    fn send(&self, cmd: UiCommand) {
        let _ = self.backend_tx.send(cmd);
    }

    fn drain_backend_events(&mut self, app: &mut AppControl<'_>) {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                UiPushEvent::Json(raw) => self.handle_json_event(&raw),
                UiPushEvent::Screenshot(frame) => {
                    self.viewer.on_frame(frame);
                }
                UiPushEvent::TraySync(snap) => {
                    self.tray_snapshot = snap;
                    self.sync_tray_menu();
                }
                UiPushEvent::AttentionPendingInbound => {
                    self.active_tab = NavTab::Desk;
                    app.focus_window(Window::MAIN);
                }
                UiPushEvent::QuitForUpdate => {
                    self.quit_requested = true;
                }
            }
        }
    }

    fn handle_json_event(&mut self, raw: &str) {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(kind) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let data = val.get("data").cloned().unwrap_or(Value::Null);

        match kind {
            "state" => {
                if let Ok(next) = serde_json::from_value::<AppSnapshot>(data) {
                    self.apply_snapshot(next);
                }
            }
            "permissions" => {
                if let Ok(perms) = serde_json::from_value::<PermissionsSnapshot>(data) {
                    self.snap.permissions = perms;
                }
            }
            "log" => {
                if let Ok(entry) = serde_json::from_value::<LogEntryInfo>(data) {
                    if self.logs.len() >= 120 {
                        self.logs.remove(0);
                    }
                    self.logs.push(entry);
                }
            }
            "toast" => {
                if let Ok(toast) = serde_json::from_value::<ToastPayload>(data) {
                    self.pending_toasts.push(toast);
                }
            }
            "net_doctor" => {
                self.net_doctor_running = false;
                if let Ok(report) = serde_json::from_value::<NetDoctorReport>(data) {
                    self.net_doctor_report = Some(report);
                }
            }
            "command_result" => {
                self.exec_running = false;
                if let Ok(res) = serde_json::from_value::<CommandResultInfo>(data) {
                    self.exec_result = Some(res);
                }
            }
            "clipboard_read" => {
                if let Some(text) = data.get("text").and_then(Value::as_str) {
                    text.clone_into(&mut self.clip_text_input);
                }
            }
            "screenshot_error" => {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("获取远端画面失败")
                    .to_owned();
                self.viewer.on_capture_error(err);
            }
            _ => {}
        }
    }

    fn apply_snapshot(&mut self, next: AppSnapshot) {
        let local_id = next.local_id().to_owned();
        if self.device_id_synced != local_id {
            self.device_id_synced.clone_from(&local_id);
            self.device_id_input = local_id;
        }
        if self.owner_label_synced != next.owner_label {
            self.owner_label_synced.clone_from(&next.owner_label);
            self.owner_label_input.clone_from(&next.owner_label);
        }
        if self.update_manifest_synced != next.update_manifest_url {
            self.update_manifest_synced
                .clone_from(&next.update_manifest_url);
            self.update_manifest_input
                .clone_from(&next.update_manifest_url);
        }
        let table_circle_valid = !self.table_circle_choice.is_empty()
            && next
                .circles
                .iter()
                .any(|c| c.circle_id == self.table_circle_choice);
        if !table_circle_valid {
            self.table_circle_choice = next
                .circles
                .first()
                .map_or_default(|c| c.circle_id.clone());
        }

        if !self.appearance_hydrated {
            self.appearance_hydrated = true;
            self.appearance = theme_str_to_appearance(&next.theme);
            self.appearance_dirty = true;
        }

        if !self.policy_hydrated {
            self.policy_hydrated = true;
            self.policy_draft = next.permission_policy.clone();
            self.policy_roots_input = next.permission_policy.allowed_file_roots.join(", ");
        }

        if self.logs.is_empty() && !next.recent_logs.is_empty() {
            self.logs.clone_from(&next.recent_logs);
        }

        // Keep selected peer valid
        let peer_valid = self.selected_peer_id.as_deref().is_some_and(|id| {
            next.connected_peers
                .iter()
                .any(|p| p.device.id.as_str() == id)
        });
        if !peer_valid {
            self.selected_peer_id = next
                .connected_peers
                .first()
                .map(|p| p.device.id.as_str().to_owned());
        }

        // Keep file/clipboard/exec target selectors hydrated
        if let Some(ref ft) = next.file_target_device_id {
            self.file_target_choice.clone_from(ft);
        } else if let Some(first) = next.connected_peers.first() {
            self.file_target_choice = first.device.id.as_str().to_owned();
        } else {
            self.file_target_choice.clear();
        }

        let clip_valid = !self.clip_target_choice.is_empty()
            && (self.clip_target_choice == next.local_id()
                || next
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == self.clip_target_choice));
        if !clip_valid {
            self.clip_target_choice = next
                .connected_peers
                .first()
                .map_or_else(|| next.local_id().to_owned(), |p| p.device.id.as_str().to_owned());
        }

        let exec_targets = build_exec_target_options(&next);
        if !exec_targets.iter().any(|(v, _)| *v == self.exec_target_choice) {
            self.exec_target_choice = exec_targets
                .first()
                .map_or_default(|(v, _)| v.clone());
        }

        self.viewer.sync_target_from_snapshot(&next);
        self.snap = next;
    }

    fn init_tray(&mut self, app: &mut AppControl<'_>) {
        if self.tray_initialized {
            return;
        }
        self.tray_initialized = true;
        let icon = Bitmap::from_png(TRAY_ICON_PNG).unwrap_or_else(|_| {
            Bitmap::from_rgba(16, 16, [0x28, 0x4E, 0xF5, 0xFF].repeat(16 * 16))
                .expect("fallback tray bitmap")
        });
        if let Ok(tray) = Tray::new("com.yomage.unbezel", &icon) {
            tray.wake_with(app.waker());
            self.tray = Some(tray);
            self.sync_tray_menu();
        }
    }

    fn sync_tray_menu(&self) {
        let Some(ref tray) = self.tray else {
            return;
        };
        let snap = &self.tray_snapshot;
        tray.set_tooltip(&snap.tooltip);
        let listen_label = if snap.listening {
            "停止监听"
        } else {
            "启动多机监听"
        };
        let update_label = if snap.update_in_progress {
            "正在更新 Unbezel…".to_owned()
        } else if let Some(ref ver) = snap.update_available_version {
            if snap.update_fleet_count > 1 {
                format!("更新到 v{ver}（{} 台设备可更新）", snap.update_fleet_count)
            } else {
                format!("更新到 v{ver}…")
            }
        } else {
            "检查更新…".to_owned()
        };
        let menu = TrayMenu::new()
            .item(TrayItem::new(MENU_ID_STATUS, &snap.status_text).disabled(true))
            .separator()
            .item(TrayItem::new(MENU_ID_SHOW, "打开桌面空间"))
            .item(TrayItem::new(MENU_ID_REMOTE_VIEWER, "打开独立实时画面窗口"))
            .item(TrayItem::new(MENU_ID_TOGGLE_LISTEN, listen_label))
            .item(TrayItem::new(MENU_ID_ESCAPE, "紧急收回焦点（双击 Esc）"))
            .item(
                TrayItem::new(MENU_ID_STOP_ALL, "断开全部连接")
                    .disabled(!(snap.listening || snap.connected_count > 0)),
            )
            .separator()
            .item(TrayItem::new(MENU_ID_CHECK_UPDATE, &update_label))
            .item(TrayItem::new(MENU_ID_QUIT, "退出 Unbezel"));
        tray.set_menu(&menu);
    }

    fn handle_tray_events(&mut self, app: &mut AppControl<'_>) {
        let events: Vec<TrayEvent> = self.tray.iter().flat_map(Tray::events).collect();
        for event in events {
            match event {
                TrayEvent::Clicked => {
                    app.focus_window(Window::MAIN);
                }
                TrayEvent::Menu(id) => match id.as_str() {
                    MENU_ID_SHOW => {
                        app.focus_window(Window::MAIN);
                    }
                    MENU_ID_REMOTE_VIEWER => {
                        self.open_viewer_requested = true;
                    }
                    MENU_ID_TOGGLE_LISTEN => {
                        if self.tray_snapshot.listening {
                            self.send(UiCommand::StopListen);
                        } else {
                            self.send(UiCommand::StartListen { port: Some(0) });
                        }
                    }
                    MENU_ID_ESCAPE => {
                        self.send(UiCommand::EmergencyEscape);
                    }
                    MENU_ID_STOP_ALL => {
                        self.send(UiCommand::StopSession);
                    }
                    MENU_ID_CHECK_UPDATE => {
                        app.focus_window(Window::MAIN);
                        if self.tray_snapshot.update_available_version.is_some()
                            || self.tray_snapshot.update_in_progress
                        {
                            self.open_update_dialog = true;
                        } else {
                            self.open_update_dialog = true;
                            self.send(UiCommand::CheckForUpdates {
                                manual: true,
                                include_peers: true,
                            });
                        }
                    }
                    MENU_ID_QUIT => {
                        self.send(UiCommand::StopSession);
                        self.quit_requested = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    fn cycle_theme(&mut self) {
        self.appearance = match self.appearance {
            Appearance::System => Appearance::Light,
            Appearance::Light => Appearance::Dark,
            Appearance::Dark => Appearance::System,
        };
        self.appearance_dirty = true;
        let theme_str = appearance_to_theme_str(self.appearance).to_owned();
        self.snap.theme.clone_from(&theme_str);
        self.send(UiCommand::SetConfig {
            device_id: None,
            peer_side: None,
            allow_agent: None,
            edge_dwell_ms: None,
            target_device_id: None,
            auto_listen: None,
            minimize_to_tray: None,
            theme: Some(theme_str),
        });
    }

    fn open_remote_viewer(&mut self, target: Option<&str>) {
        if let Some(t) = target {
            t.clone_into(&mut self.viewer.target);
        } else {
            self.viewer.sync_target_from_snapshot(&self.snap);
        }
        self.open_viewer_requested = true;
        if let Some(cmd) = self.viewer.request_capture(None) {
            self.send(cmd);
        }
    }

    fn flush_toasts(&mut self, ui: &mut Ui<'_>) {
        for item in self.pending_toasts.drain(..) {
            let mut toast = ui.toast(&item.title);
            if !item.message.is_empty() {
                toast = toast.description(&item.message);
            }
            match item.level.as_str() {
                "ok" | "success" => {
                    let _ = toast.success();
                }
                "warn" | "warning" => {
                    let _ = toast.warning();
                }
                "error" | "danger" => {
                    let _ = toast.danger();
                }
                _ => {
                    let _ = toast.primary();
                }
            }
        }
    }

    fn render_main_window(&mut self, ui: &mut Ui<'_>) {
        if self.appearance_dirty {
            self.appearance_dirty = false;
            ui.set_appearance(self.appearance);
        }

        // Flush backend toast notifications
        self.flush_toasts(ui);

        // Native file drag-and-drop directly onto the CPUI window
        let dropped: Vec<String> = ui
            .dropped_files()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        if !dropped.is_empty() {
            let target = (!self.file_target_choice.is_empty())
                .then(|| self.file_target_choice.clone());
            self.send(UiCommand::SendFiles {
                target_device_id: target,
                edge: None,
                paths: dropped,
            });
        }

        let hovering_files = ui.files_hovering();
        let theme = ui.theme();

        ui.row()
            .w_fill()
            .h_fill()
            .bg(theme.background)
            .children(|ui| {
                self.render_sidebar(ui);
                ui.vertical_separator();

                ui.column()
                    .w(Sizing::FILL)
                    .h_fill()
                    .children(|ui| {
                        self.render_topbar(ui);
                        ui.separator();

                        if hovering_files {
                            let target_label = if self.file_target_choice.is_empty() {
                                "请先连接设备后再拖入文件".to_owned()
                            } else {
                                format!("松开鼠标即可发送文件至「{}」", self.file_target_choice)
                            };
                            ui.container(Style::row().w_fill().px(20).pt(10))
                                .children(|ui| {
                                    ui.alert(&target_label).primary();
                                });
                        }

                        self.render_global_banners(ui);

                        ui.scroll()
                            .w_fill()
                            .h(Sizing::FILL)
                            .children(|ui| {
                                ui.column()
                                    .w_fill()
                                    .p(20)
                                    .gap(16)
                                    .children(|ui| match self.active_tab {
                                        NavTab::Desk => self.render_tab_desk(ui),
                                        NavTab::Share => self.render_tab_share(ui),
                                        NavTab::Agent => self.render_tab_agent(ui),
                                        NavTab::Perms => self.render_tab_perms(ui),
                                    });
                            });
                    });
            });

        self.render_dialogs(ui);
    }

    #[allow(clippy::too_many_lines)]
    fn render_sidebar(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w(244)
            .h_fill()
            .p(14)
            .gap(10)
            .bg(theme.surface)
            .children(|ui| {
                // Brand header + theme switcher
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .pb(6)
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.canvas(22, 22).paint(|p| {
                                p.rounded(Rect::new(0.0, 0.0, 22.0, 22.0), 6.0, Color::hex(0x284EF5));
                                p.rounded(Rect::new(4.0, 5.0, 9.0, 12.0), 2.0, Color::hex(0xFFFFFF));
                                p.rounded(
                                    Rect::new(14.5, 7.0, 3.5, 8.0),
                                    1.5,
                                    Color::hex(0x93C5FD),
                                );
                            });
                            ui.text("Unbezel").text_size(16).font_bold();
                        });

                        let theme_label = match self.appearance {
                            Appearance::System => "自动",
                            Appearance::Light => "浅色",
                            Appearance::Dark => "深色",
                        };
                        if ui
                            .button(theme_label)
                            .ghost()
                            .small()
                            .tooltip("切换外观主题（跟随系统 / 浅色 / 深色）")
                            .clicked()
                        {
                            self.cycle_theme();
                        }
                    });

                // Navigation buttons
                let peer_count = self.snap.connected_peers.len();
                let share_count = self.snap.parked_shelf.len();
                let perm_warn = (self.snap.permissions.needs_accessibility_prompt
                    && !self.snap.permissions.accessibility)
                    || !self.snap.pending_inbound.is_empty();

                let nav_items = [
                    (
                        NavTab::Desk,
                        if peer_count > 0 {
                            format!("桌面空间 ({peer_count})")
                        } else {
                            "桌面空间".to_owned()
                        },
                    ),
                    (
                        NavTab::Share,
                        if share_count > 0 {
                            format!("文件与剪贴板 ({share_count})")
                        } else {
                            "文件与剪贴板".to_owned()
                        },
                    ),
                    (NavTab::Agent, "远程画面 & AI".to_owned()),
                    (
                        NavTab::Perms,
                        if perm_warn {
                            "权限与诊断 ●".to_owned()
                        } else {
                            "权限与诊断".to_owned()
                        },
                    ),
                ];

                ui.column().w_fill().gap(4).children(|ui| {
                    for (tab, label) in nav_items {
                        let is_active = self.active_tab == tab;
                        let btn = if is_active {
                            ui.button(&label).primary().w_fill()
                        } else {
                            ui.button(&label).ghost().w_fill()
                        };
                        if btn.clicked() {
                            self.active_tab = tab;
                        }
                    }
                });

                ui.spacer();

                // Local device status card
                ui.column()
                    .w_fill()
                    .p(12)
                    .gap(8)
                    .bg(theme.muted)
                    .border(1, theme.border)
                    .rounded(10)
                    .children(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(self.snap.local_id()).font_semibold().truncate();
                                match self.snap.mode.as_str() {
                                    "connected" => {
                                        ui.badge("已连接").success();
                                    }
                                    "listening" => {
                                        ui.badge("监听中").primary();
                                    }
                                    "connecting" => {
                                        ui.badge("连接中").warning();
                                    }
                                    _ => {
                                        ui.badge("未连接");
                                    }
                                }
                            });

                        let addr = self
                            .snap
                            .listen_addr
                            .as_deref()
                            .unwrap_or(self.snap.lan_ip.as_str())
                            .to_owned();
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(6)
                            .children(|ui| {
                                ui.text(format!("地址 {addr}"))
                                    .text_sm()
                                    .mono()
                                    .muted()
                                    .truncate();
                                if ui.button("复制").ghost().small().clicked() {
                                    ui.copy_text(&addr);
                                    ui.toast("已复制本机地址").success();
                                }
                            });

                        let fp = if self.snap.fingerprint.is_empty() {
                            "--".to_owned()
                        } else {
                            self.snap.fingerprint.clone()
                        };
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(6)
                            .children(|ui| {
                                ui.text(format!("配对码 {fp}"))
                                    .text_sm()
                                    .mono()
                                    .muted()
                                    .truncate();
                                if ui.button("二维码").ghost().small().clicked() {
                                    self.open_qr_dialog = true;
                                }
                            });

                        if ui
                            .button("收回键鼠焦点（双击 Esc）")
                            .outline()
                            .small()
                            .w_fill()
                            .clicked()
                        {
                            self.send(UiCommand::EmergencyEscape);
                        }

                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(6)
                            .children(|ui| {
                                ui.text(format!(
                                    "v{} · 协议 v{}",
                                    self.snap.app_version, self.snap.protocol_version
                                ))
                                .text_sm()
                                .mono()
                                .muted();
                                let btn_label = if self.snap.any_update_busy() {
                                    "更新中…".to_owned()
                                } else if let Some(ver) = self.snap.latest_available_version() {
                                    format!("升级 v{ver}")
                                } else {
                                    "检查更新".to_owned()
                                };
                                let has_avail = self.snap.latest_available_version().is_some();
                                let clicked = if has_avail {
                                    ui.button(&btn_label).primary().small().clicked()
                                } else {
                                    ui.button(&btn_label).ghost().small().clicked()
                                };
                                if clicked {
                                    self.open_update_dialog = true;
                                    if !has_avail && !self.snap.any_update_busy() {
                                        self.send(UiCommand::CheckForUpdates {
                                            manual: true,
                                            include_peers: true,
                                        });
                                    }
                                }
                            });
                    });
            });
    }

    fn render_topbar(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let (title, sub) = match self.active_tab {
            NavTab::Desk => (
                "桌面空间",
                "拖动调整屏幕位置，鼠标滑过蓝色高亮边缘即可无缝跨屏",
            ),
            NavTab::Share => (
                "文件与剪贴板",
                "拖入任意文件高速局域网传输，跨设备剪贴板按需惰性同步",
            ),
            NavTab::Agent => (
                "远程画面 & AI",
                "支持弹出独立实时画面窗口操控远端设备，或通过原生 Shell / SSH / MCP 自动化",
            ),
            NavTab::Perms => (
                "权限与诊断",
                "管理系统授权、分项安全策略、局域网自检与运行日志",
            ),
        };

        ui.row()
            .w_fill()
            .px(20)
            .py(12)
            .gap(10)
            .bg(theme.surface)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text(title).text_size(16).font_bold();
                    ui.text(sub).text_sm().muted();
                });

                ui.row().gap(8).items_center().children(|ui| {
                    if let Some(rtt) = self.snap.connected_rtt_ms
                        && !self.snap.connected_peers.is_empty()
                    {
                        ui.badge(format!("RTT {rtt:.1} ms")).success();
                    }

                    if ui.button("独立画面").outline().small().clicked() {
                        let target = self.selected_peer_id.clone();
                        self.open_remote_viewer(target.as_deref());
                    }

                    if ui.button("扫码连接").outline().small().clicked() {
                        self.open_qr_dialog = true;
                    }

                    if self.snap.listening {
                        if ui.button("停止监听").small().clicked() {
                            self.send(UiCommand::StopListen);
                        }
                    } else if ui.button("启动监听").primary().small().clicked() {
                        self.send(UiCommand::StartListen { port: Some(0) });
                    }

                    if (self.snap.listening || !self.snap.connected_peers.is_empty())
                        && ui.button("断开全部").danger().small().clicked()
                    {
                        self.send(UiCommand::StopSession);
                    }
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_global_banners(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        // macOS Accessibility prompt banner
        if self.snap.permissions.needs_accessibility_prompt
            && !self.snap.permissions.accessibility
        {
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.warning.alpha(0.14))
                        .border(1, theme.warning.alpha(0.4))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(
                                "尚未授予 Unbezel「辅助功能」权限，请先授权以启用跨屏键鼠接管（授权后 2 秒内自动生效）。",
                            )
                            .text_sm()
                            .w(Sizing::FILL);
                            ui.row().gap(6).children(|ui| {
                                if ui.button("一键申请").primary().small().clicked() {
                                    self.send(UiCommand::RequestPermission {
                                        kind: "accessibility".to_owned(),
                                    });
                                }
                                if ui.button("打开系统设置").outline().small().clicked() {
                                    self.send(UiCommand::OpenPermissionSettings {
                                        kind: "accessibility".to_owned(),
                                    });
                                }
                            });
                        });
                });
        }

        // Protocol version mismatch banner (explains why an old/new peer was rejected)
        if let Some(mismatch) = self.snap.version_mismatches.first().cloned() {
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.danger.alpha(0.12))
                        .border(1, theme.danger.alpha(0.4))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(&mismatch.message)
                                .text_sm()
                                .font_semibold()
                                .w(Sizing::FILL);
                            ui.row().gap(6).children(|ui| {
                                if ui.button("一键更新全部").primary().small().clicked() {
                                    self.open_update_dialog = true;
                                    self.send(UiCommand::StartSpaceUpdateAll);
                                }
                                if ui.button("知道了").outline().small().clicked() {
                                    self.send(UiCommand::DismissVersionMismatch {
                                        peer_id: mismatch.peer_id.clone(),
                                    });
                                }
                            });
                        });
                });
        }

        // In-app & space-wide self-update banner
        if self.snap.should_show_update_banner() {
            let latest_ver = self.snap.latest_available_version();
            let upgradable = self.snap.upgradable_device_count();
            let busy = self.snap.any_update_busy();
            let summary = self.format_update_banner_summary(latest_ver.as_deref(), upgradable);
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.accent.alpha(0.12))
                        .border(1, theme.accent.alpha(0.38))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.row()
                                .gap(8)
                                .items_center()
                                .w(Sizing::FILL)
                                .children(|ui| {
                                    if busy {
                                        ui.badge("更新中").primary();
                                    } else {
                                        ui.badge("新版本").primary();
                                    }
                                    ui.text(&summary)
                                        .text_sm()
                                        .font_semibold()
                                        .w(Sizing::FILL);
                                });
                            ui.row().gap(6).children(|ui| {
                                if !busy {
                                    let primary_text = if upgradable > 1 {
                                        format!("一键更新全部 ({upgradable} 台)")
                                    } else if self.snap.local_update.available_version.is_some() {
                                        "一键更新并重启".to_owned()
                                    } else {
                                        "一键更新空间设备".to_owned()
                                    };
                                    if ui.button(&primary_text).primary().small().clicked() {
                                        self.open_update_dialog = true;
                                        self.send(UiCommand::StartSpaceUpdateAll);
                                    }
                                }
                                if ui.button("查看详情").outline().small().clicked() {
                                    self.open_update_dialog = true;
                                }
                                if !busy
                                    && let Some(ref ver) = latest_ver
                                    && ui.button("跳过").ghost().small().clicked()
                                {
                                    self.send(UiCommand::SkipUpdateVersion {
                                        version: ver.clone(),
                                    });
                                }
                            });
                        });
                });
        }

        // Pending inbound peer approval banner (with relationship selection for isolation)
        if let Some(pending) = self.snap.pending_inbound.first().cloned() {
            let owner_suffix = if pending.owner_label.trim().is_empty() {
                String::new()
            } else {
                format!(" · 归属: {}", pending.owner_label)
            };
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.accent.alpha(0.12))
                        .border(1, theme.accent.alpha(0.4))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(format!(
                                "新设备请求接入：{}（{} · {}{}）· 配对码 {}",
                                pending.device_id,
                                platform_enum_label(pending.platform),
                                pending.remote_addr,
                                owner_suffix,
                                pending.fingerprint,
                            ))
                            .text_sm()
                            .font_semibold()
                            .w(Sizing::FILL);
                            ui.row().gap(6).children(|ui| {
                                if ui.button("我的设备").primary().small().clicked() {
                                    self.send(UiCommand::ApprovePendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                        remember: true,
                                        relation: PeerRelation::Personal,
                                    });
                                }
                                if ui.button("共享设备").outline().small().clicked() {
                                    self.send(UiCommand::ApprovePendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                        remember: true,
                                        relation: PeerRelation::SharedDevice,
                                    });
                                }
                                if ui.button("仅共享茶几").outline().small().clicked() {
                                    self.send(UiCommand::ApprovePendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                        remember: true,
                                        relation: PeerRelation::CircleMember,
                                    });
                                }
                                if ui.button("拒绝").danger().small().clicked() {
                                    self.send(UiCommand::RejectPendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                    });
                                }
                            });
                        });
                });
        }

        // Shared Device active remote control lease banner
        if self.snap.device_mode == DeviceMode::Shared
            && let Some(ref holder) = self.snap.control_lease.holder
        {
            let label = self
                .snap
                .control_lease
                .holder_label
                .as_deref()
                .unwrap_or(holder.as_str());
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.warning.alpha(0.14))
                        .border(1, theme.warning.alpha(0.4))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(format!(
                                "共享设备模式：当前正由「{label}」（{holder}）操控本机键鼠（剪贴板已隔离）"
                            ))
                            .text_sm()
                            .font_semibold();
                            if ui.button("立即收回控制权").outline().small().clicked() {
                                self.send(UiCommand::ReleaseControlLease);
                            }
                        });
                });
        }

        // Remote focus active banner
        if !self.snap.active_focus.is_empty()
            && self.snap.active_focus != self.snap.local_id()
            && !self.snap.connected_peers.is_empty()
        {
            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(10)
                        .rounded(10)
                        .bg(theme.success.alpha(0.14))
                        .border(1, theme.success.alpha(0.4))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(format!(
                                "当前键鼠焦点位于远端设备「{}」（{}）",
                                self.snap.active_focus, self.snap.focus_reason
                            ))
                            .text_sm()
                            .font_semibold();
                            if ui.button("收回焦点（双击 Esc）").outline().small().clicked() {
                                self.send(UiCommand::EmergencyEscape);
                            }
                        });
                });
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_desk(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        // Spatial Stage Card
        ui.column()
            .w_fill()
            .p(14)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("多设备屏幕布局").font_semibold();
                            if let Some(ref sel) = self.selected_peer_id {
                                ui.badge(format!("已选: {sel}")).primary();
                            }
                        });

                        ui.row().gap(6).items_center().children(|ui| {
                            if let Some(sel) = self.selected_peer_id.clone() {
                                for (edge, label) in [
                                    ("left", "左"),
                                    ("right", "右"),
                                    ("top", "上"),
                                    ("bottom", "下"),
                                ] {
                                    if ui.button(label).outline().small().clicked() {
                                        self.send(UiCommand::PlacePeerRelative {
                                            device_id: sel.clone(),
                                            edge: edge.to_owned(),
                                        });
                                    }
                                }
                                if ui.button("切焦点").small().clicked() {
                                    self.send(UiCommand::FocusDevice {
                                        device_id: sel.clone(),
                                    });
                                }
                                if ui.button("独立画面").primary().small().clicked() {
                                    self.open_remote_viewer(Some(&sel));
                                }
                                if ui.button("断开").danger().small().clicked() {
                                    self.send(UiCommand::DisconnectPeer { device_id: sel });
                                }
                            } else {
                                ui.text("连接设备后可快捷吸附左 / 右 / 上 / 下")
                                    .text_sm()
                                    .muted();
                            }
                        });
                    });

                let stage_action = render_spatial_stage(
                    ui,
                    &self.snap,
                    self.selected_peer_id.as_deref(),
                    &mut self.stage_drag,
                );
                if let Some(act) = stage_action {
                    match act {
                        StageAction::SelectPeer(id) => {
                            self.selected_peer_id = Some(id);
                        }
                        StageAction::FocusDevice(id) => {
                            self.send(UiCommand::FocusDevice { device_id: id });
                        }
                        StageAction::CommitPosition {
                            device_id,
                            origin_x_mm,
                            origin_y_mm,
                        } => {
                            self.send(UiCommand::UpdateDevicePosition {
                                device_id,
                                origin_x_mm,
                                origin_y_mm,
                            });
                        }
                    }
                }
            });

        // Two-column grid: Discovered Devices + Local Preferences
        ui.row().w_fill().gap(16).items_start().children(|ui| {
            // Left: Discovered LAN peers & manual connect
            ui.column()
                .w(Sizing::FILL)
                .p(16)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(12)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("附近局域网设备").font_semibold();
                            ui.badge("自动发现中").primary();
                        });

                    if self.snap.discovered_peers.is_empty() {
                        ui.column()
                            .w_fill()
                            .p(16)
                            .gap(4)
                            .bg(theme.muted)
                            .rounded(8)
                            .items_center()
                            .children(|ui| {
                                ui.text("暂未发现其他 Unbezel 设备").text_sm().font_medium();
                                ui.text("请在另一台 Mac、Windows、Android 或 iPhone 上打开 Unbezel 并开启监听")
                                    .text_sm()
                                    .muted();
                            });
                    } else {
                        let discovered = self.snap.discovered_peers.clone();
                        for peer in discovered {
                            self.render_discovered_peer_row(ui, &peer);
                        }
                    }

                    ui.separator();

                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("手动直连").text_sm().muted();
                        let resp = ui
                            .text_input(&mut self.manual_target_input)
                            .placeholder("192.168.x.x:端口 或 unbezel://...")
                            .w(Sizing::FILL)
                            .small()
                            .response();
                        let clicked = ui.button("连接").primary().small().clicked();
                        if (resp.submitted() || clicked)
                            && !self.manual_target_input.trim().is_empty()
                        {
                            let target = self.manual_target_input.trim().to_owned();
                            self.send(UiCommand::ConnectPeer {
                                target,
                                expected_fingerprint: None,
                                remember_trust: false,
                            });
                        }
                    });
                });

            // Right: Local Preferences
            ui.column()
                .w(Sizing::FILL)
                .p(16)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(12)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("本机偏好设置").font_semibold();
                            if let Some(addr) = self.snap.listen_addr.clone()
                                && ui.button(&addr).small().clicked()
                            {
                                ui.copy_text(&addr);
                                ui.toast("已复制本机监听地址").success();
                            }
                        });

                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.text("本机设备名称").text_sm().muted();
                            ui.row().gap(6).items_center().children(|ui| {
                                let resp = ui
                                    .text_input(&mut self.device_id_input)
                                    .placeholder("mac / win")
                                    .w(150)
                                    .small()
                                    .response();
                                let saved = ui.button("保存").outline().small().clicked();
                                if (resp.submitted() || saved)
                                    && !self.device_id_input.trim().is_empty()
                                {
                                    self.send(UiCommand::SetConfig {
                                        device_id: Some(self.device_id_input.trim().to_owned()),
                                        peer_side: None,
                                        allow_agent: None,
                                        edge_dwell_ms: None,
                                        target_device_id: None,
                                        auto_listen: None,
                                        minimize_to_tray: None,
                                        theme: None,
                                    });
                                }
                            });
                        });

                    ui.separator();

                    let mut edge_resist = self.snap.edge_dwell_ms > 0;
                    if render_pref_switch(
                        ui,
                        "边缘防误触阻尼",
                        "关闭时鼠标平滑直跨；开启后在屏幕边缘轻停 80ms 再跨屏",
                        &mut edge_resist,
                    ) {
                        let dwell = if edge_resist { 80 } else { 0 };
                        self.snap.edge_dwell_ms = dwell;
                        self.send(UiCommand::SetConfig {
                            device_id: None,
                            peer_side: None,
                            allow_agent: None,
                            edge_dwell_ms: Some(dwell),
                            target_device_id: None,
                            auto_listen: None,
                            minimize_to_tray: None,
                            theme: None,
                        });
                    }

                    let mut auto_listen = self.snap.auto_listen;
                    if render_pref_switch(
                        ui,
                        "启动时自动开启监听",
                        "打开应用后自动等待附近已配对设备发现和接入",
                        &mut auto_listen,
                    ) {
                        self.snap.auto_listen = auto_listen;
                        self.send(UiCommand::SetConfig {
                            device_id: None,
                            peer_side: None,
                            allow_agent: None,
                            edge_dwell_ms: None,
                            target_device_id: None,
                            auto_listen: Some(auto_listen),
                            minimize_to_tray: None,
                            theme: None,
                        });
                    }

                    let mut min_tray = self.snap.minimize_to_tray;
                    if render_pref_switch(
                        ui,
                        "关闭窗口时常驻托盘",
                        "点击关闭隐藏至菜单栏/系统托盘，保持跨屏连接不断开",
                        &mut min_tray,
                    ) {
                        self.snap.minimize_to_tray = min_tray;
                        self.send(UiCommand::SetConfig {
                            device_id: None,
                            peer_side: None,
                            allow_agent: None,
                            edge_dwell_ms: None,
                            target_device_id: None,
                            auto_listen: None,
                            minimize_to_tray: Some(min_tray),
                            theme: None,
                        });
                    }

                    let mut allow_agent = self.snap.allow_agent;
                    if render_pref_switch(
                        ui,
                        "允许远端 AI 截屏与操控",
                        "默认关闭。开启后，已连接设备与本机 MCP / CLI 可截屏和模拟输入",
                        &mut allow_agent,
                    ) {
                        self.snap.allow_agent = allow_agent;
                        self.send(UiCommand::SetConfig {
                            device_id: None,
                            peer_side: None,
                            allow_agent: Some(allow_agent),
                            edge_dwell_ms: None,
                            target_device_id: None,
                            auto_listen: None,
                            minimize_to_tray: None,
                            theme: None,
                        });
                    }
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_discovered_peer_row(&mut self, ui: &mut Ui<'_>, peer: &DiscoveredPeerInfo) {
        let theme = ui.theme();
        let is_connected = self
            .snap
            .connected_peers
            .iter()
            .any(|p| p.device.id.as_str() == peer.id);
        let is_trusted = !peer.fingerprint.is_empty()
            && self
                .snap
                .trusted_fingerprints
                .contains_key(&peer.fingerprint);

        let local_proto = self.snap.protocol_version;
        let peer_proto = if peer.protocol_version == 0 {
            1
        } else {
            peer.protocol_version
        };
        let version_incompatible = local_proto > 0 && peer_proto != local_proto;

        ui.key(&peer.id, |ui| {
            ui.row()
                .w_fill()
                .p(10)
                .gap(8)
                .bg(theme.muted)
                .rounded(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.text(&peer.id).font_semibold();
                            ui.badge(platform_label(&peer.platform));
                            if version_incompatible {
                                if peer_proto < local_proto {
                                    ui.badge(format!("旧版本 v{peer_proto}（不兼容）")).danger();
                                } else {
                                    ui.badge(format!("新版 v{peer_proto}（请升级本机）")).danger();
                                }
                            } else {
                                if peer.device_mode == DeviceMode::Shared {
                                    ui.badge("共享设备").warning();
                                } else if !peer.owner_label.trim().is_empty() {
                                    ui.badge(format!("归属: {}", peer.owner_label));
                                }
                                if let Some(prof) = self
                                    .snap
                                    .peer_profiles
                                    .get(&peer.fingerprint.to_ascii_uppercase())
                                {
                                    ui.badge(relation_label(prof.relation)).success();
                                } else if is_trusted {
                                    ui.badge("已信任").success();
                                }
                            }
                        });
                        if version_incompatible {
                            let hint = if peer_proto < local_proto {
                                format!(
                                    "协议 v{peer_proto} 与本机 v{local_proto} 不兼容，请先升级「{}」上的 Unbezel",
                                    peer.id
                                )
                            } else {
                                format!(
                                    "协议 v{peer_proto} 高于本机 v{local_proto}，请先升级本机 Unbezel"
                                )
                            };
                            ui.text(hint).text_sm().text_color(theme.danger).truncate();
                        } else {
                            let ver_suffix = if peer.app_version.is_empty() {
                                format!(" · v{peer_proto}")
                            } else {
                                format!(" · v{} (协议 v{peer_proto})", peer.app_version)
                            };
                            ui.text(format!(
                                "{} · 配对码 {}{ver_suffix}",
                                peer.addr, peer.fingerprint
                            ))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                        }
                    });

                    if is_connected {
                        if ui.button("断开").danger().small().clicked() {
                            self.send(UiCommand::DisconnectPeer {
                                device_id: peer.id.clone(),
                            });
                        }
                    } else if version_incompatible {
                        let _ = ui.button("版本不兼容").outline().small().disabled(true);
                    } else if ui.button("连接").primary().small().clicked() {
                        if is_trusted {
                            self.send(UiCommand::ConnectPeer {
                                target: peer.addr.clone(),
                                expected_fingerprint: Some(peer.fingerprint.clone()),
                                remember_trust: true,
                            });
                        } else {
                            self.pending_pair = Some(PendingPairModal {
                                peer_id: peer.id.clone(),
                                platform: platform_label(&peer.platform).to_owned(),
                                addr: peer.addr.clone(),
                                fingerprint: peer.fingerprint.clone(),
                                remember: true,
                            });
                            self.open_pair_dialog = true;
                        }
                    }
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_share(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        // Shared Coffee Table (共享茶几)
        self.render_shared_table_card(ui);

        // Parked Incoming Files
        if !self.snap.parked_shelf.is_empty() {
            let parked = self.snap.parked_shelf.clone();
            ui.column()
                .w_fill()
                .p(16)
                .gap(10)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(12)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("待接收文件").font_semibold();
                            ui.badge("按需拉取").primary();
                        });

                    for item in parked {
                        ui.key(item.id, |ui| {
                            ui.row()
                                .w_fill()
                                .p(10)
                                .gap(10)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        let summary = if item.files.is_empty() {
                                            format!("文件包 #{}", item.id)
                                        } else if item.files.len() == 1 {
                                            item.files[0].clone()
                                        } else {
                                            format!("{} 等 {} 个文件", item.files[0], item.files.len())
                                        };
                                        ui.text(summary).font_semibold();
                                        let meta = if let Some(ref err) = item.error {
                                            format!("来自 {} · {} · 错误: {err}", item.source, format_bytes(item.total_bytes))
                                        } else {
                                            format!(
                                                "来自 {} · {} · 状态: {}",
                                                item.source,
                                                format_bytes(item.total_bytes),
                                                item.status
                                            )
                                        };
                                        ui.text(meta).text_sm().muted();
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        let busy = item.status == "receiving";
                                        if ui
                                            .button(if busy { "接收中…" } else { "立即接收" })
                                            .primary()
                                            .small()
                                            .disabled(busy)
                                            .clicked()
                                        {
                                            self.send(UiCommand::TakeShelfItem {
                                                payload_id: item.id,
                                                from: Some(item.source.clone()),
                                            });
                                        }
                                        if ui.button("忽略").outline().small().clicked() {
                                            self.send(UiCommand::DismissParkedShelf {
                                                payload_id: item.id,
                                            });
                                        }
                                    });
                                });
                        });
                    }
                });
        }

        // Send files + Shared clipboard side-by-side
        ui.row().w_fill().gap(16).items_start().children(|ui| {
            // Send Files Card
            ui.column()
                .w(Sizing::FILL)
                .p(16)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(12)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.text("发送文件").font_semibold();
                            let peer_opts: Vec<(String, String)> = self
                                .snap
                                .connected_peers
                                .iter()
                                .map(|p| {
                                    let id = p.device.id.as_str().to_owned();
                                    (id.clone(), id)
                                })
                                .collect();
                            if peer_opts.is_empty() {
                                ui.badge("未连接设备");
                            } else if ui
                                .select(&mut self.file_target_choice, &peer_opts)
                                .small()
                                .w(140)
                                .changed()
                            {
                                self.send(UiCommand::SetFileTarget {
                                    device_id: self.file_target_choice.clone(),
                                });
                            }
                        });

                    ui.column()
                        .w_fill()
                        .p(20)
                        .gap(8)
                        .bg(theme.muted)
                        .border(1, theme.border_strong)
                        .rounded(10)
                        .items_center()
                        .children(|ui| {
                            ui.text("拖入任意文件到此窗口，或点击下方按钮选择")
                                .font_semibold();
                            ui.text("BLAKE3 流式校验 + QUIC 独立低优信道，传大文件不卡鼠标")
                                .text_sm()
                                .muted();
                            if ui
                                .button("选择文件发送")
                                .primary()
                                .small()
                                .disabled(self.snap.connected_peers.is_empty())
                                .clicked()
                            {
                                let target = (!self.file_target_choice.is_empty())
                                    .then(|| self.file_target_choice.clone());
                                self.send(UiCommand::PickAndSendFiles {
                                    target_device_id: target,
                                    edge: None,
                                });
                            }
                        });
                });

            // Shared Clipboard Card
            ui.column()
                .w(Sizing::FILL)
                .p(16)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(12)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("跨设备剪贴板").font_semibold();
                            ui.badge("惰性同步").success();
                        });

                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(4)
                        .bg(theme.muted)
                        .rounded(8)
                        .children(|ui| {
                            if let Some(ref offer) = self.snap.last_offer {
                                ui.text(format!(
                                    "最新来自「{}」· {}",
                                    offer.source,
                                    format_bytes(offer.total_bytes)
                                ))
                                .font_semibold();
                                ui.text(format!("MIME: {}", offer.mime_types.join(", ")))
                                    .text_sm()
                                    .mono()
                                    .muted();
                            } else {
                                ui.text("等待远端复制内容").font_medium();
                                ui.text("跨屏复制文字或图片时仅广播元数据，粘贴或拉取时按需传输")
                                    .text_sm()
                                    .muted();
                            }
                        });

                    ui.row().gap(8).children(|ui| {
                        if ui.button("拉取远端剪贴板到本机").primary().small().clicked() {
                            self.send(UiCommand::PasteRemoteClipboard);
                        }
                        if ui.button("同步本机剪贴板").outline().small().clicked() {
                            self.send(UiCommand::PublishLocalClipboard);
                        }
                    });

                    ui.separator();

                    let targets = build_target_options(&self.snap);
                    ui.text("按设备读写文本剪贴板").text_sm().muted();
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.select(&mut self.clip_target_choice, &targets)
                            .small()
                            .w(125);
                        ui.text_input(&mut self.clip_text_input)
                            .placeholder("输入或读取文本剪贴板")
                            .w(Sizing::FILL)
                            .small();
                        if ui.button("写入").outline().small().clicked()
                            && !self.clip_target_choice.is_empty()
                        {
                            self.send(UiCommand::ClipboardWrite {
                                target: self.clip_target_choice.clone(),
                                text: self.clip_text_input.clone(),
                            });
                        }
                        if ui.button("读取").outline().small().clicked()
                            && !self.clip_target_choice.is_empty()
                        {
                            self.send(UiCommand::ClipboardRead {
                                target: self.clip_target_choice.clone(),
                            });
                        }
                    });
                });
        });

        // Received Files Card
        let shelf_files = self.snap.shelf_files.clone();
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("已接收文件").font_semibold();
                            ui.text(&self.snap.inbox_dir).text_sm().mono().muted();
                        });
                        if ui.button("打开收件箱").outline().small().clicked() {
                            self.send(UiCommand::OpenInbox);
                        }
                    });

                if shelf_files.is_empty() {
                    ui.text("暂无已接收文件，从其他设备发来的文件会自动校验 BLAKE3 完整性并保存到此处")
                        .text_sm()
                        .muted();
                } else {
                    for file in shelf_files {
                        ui.key(file.id, |ui| {
                            ui.row()
                                .w_fill()
                                .p(10)
                                .gap(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        ui.text(&file.relative_path).font_semibold();
                                        ui.text(format!(
                                            "{} · {} · {}",
                                            format_bytes(file.bytes),
                                            file.blake3.chars().take(12).collect::<String>(),
                                            format_time_hms(file.ts_ms)
                                        ))
                                        .text_sm()
                                        .mono()
                                        .muted();
                                    });
                                    if ui.button("在文件夹中显示").outline().small().clicked() {
                                        self.send(UiCommand::RevealFile { id: file.id });
                                    }
                                });
                        });
                    }
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_agent(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let targets = build_target_options(&self.snap);
        let mut viewer_cmds = Vec::new();
        if let Some(cmd) = self.viewer.poll_scheduled_capture(ui) {
            viewer_cmds.push(cmd);
        }

        // Option 2 Remote Screen Control Card (with launch button for independent window + quick inline preview)
        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("远端实时画面与点击控制").font_semibold();
                            ui.select(&mut self.viewer.target, &targets).small().w(140);
                            ui.segmented(&mut self.viewer.click_mode)
                                .small()
                                .children(|s| {
                                    s.item(ClickMode::Left, "左键");
                                    s.item(ClickMode::Double, "双击");
                                    s.item(ClickMode::Right, "右键");
                                });
                        });

                        ui.row().gap(8).items_center().children(|ui| {
                            if ui
                                .button(if self.viewer.in_flight {
                                    "获取中…"
                                } else {
                                    "获取画面"
                                })
                                .outline()
                                .small()
                                .disabled(self.viewer.in_flight)
                                .clicked()
                                && let Some(cmd) = self.viewer.request_capture(None)
                            {
                                viewer_cmds.push(cmd);
                            }
                            if ui.button("弹出独立实时画面窗口").primary().small().clicked() {
                                self.open_remote_viewer(None);
                            }
                        });
                    });

                // Inline compact preview box
                ui.container(
                    Style::column()
                        .w_fill()
                        .p(12)
                        .bg(Color::hex(0x0D111A))
                        .rounded(10)
                        .items_center()
                        .justify_center(),
                )
                .children(|ui| {
                    render_interactive_frame_surface(
                        ui,
                        &mut self.viewer,
                        760.0,
                        320.0,
                        &mut viewer_cmds,
                    );
                });

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let resp = ui
                        .text_input(&mut self.viewer.type_input)
                        .placeholder("输入文本发送到目标设备（支持中文，按 Enter 立即发送）")
                        .w(Sizing::FILL)
                        .small()
                        .response();
                    let clicked = ui.button("发送文本").primary().small().clicked();
                    if (resp.submitted() || clicked) && !self.viewer.type_input.is_empty() {
                        let text = std::mem::take(&mut self.viewer.type_input);
                        viewer_cmds.push(UiCommand::RemoteType {
                            target: self.viewer.target.clone(),
                            text,
                        });
                        self.viewer.schedule_post_action_refresh();
                    }
                });
            });

        for cmd in viewer_cmds {
            self.send(cmd);
        }

        // Remote Command Execution (QUIC Native Shell + SSH)
        let exec_targets = build_exec_target_options(&self.snap);
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("远程命令执行（原生 Shell / SSH）").font_semibold();
                            ui.text("直接获取退出码、stdout 与 stderr，无需模拟打字")
                                .text_sm()
                                .muted();
                        });
                        if !exec_targets.is_empty() {
                            ui.select(&mut self.exec_target_choice, &exec_targets)
                                .small()
                                .w(180);
                        }
                    });

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let cmd_resp = ui
                        .text_input(&mut self.exec_cmd_input)
                        .placeholder("输入命令，例如 hostname 或 cargo test")
                        .w(Sizing::FILL)
                        .small()
                        .response();
                    ui.text_input(&mut self.exec_cwd_input)
                        .placeholder("工作目录（可选）")
                        .w(170)
                        .small();
                    let run_clicked = ui
                        .button(if self.exec_running { "执行中…" } else { "执行" })
                        .primary()
                        .small()
                        .disabled(self.exec_running || self.exec_target_choice.is_empty())
                        .clicked();
                    if (cmd_resp.submitted() || run_clicked)
                        && !self.exec_cmd_input.trim().is_empty()
                        && !self.exec_target_choice.is_empty()
                    {
                        self.exec_running = true;
                        let cwd = (!self.exec_cwd_input.trim().is_empty())
                            .then(|| self.exec_cwd_input.trim().to_owned());
                        self.send(UiCommand::ExecRemoteCommand {
                            target: self.exec_target_choice.clone(),
                            command: self.exec_cmd_input.trim().to_owned(),
                            cwd,
                        });
                    }
                });

                if let Some(ref res) = self.exec_result {
                    let meta = format!(
                        "{} via {} (user={}) · outcome={} · exit={:?} · {}ms",
                        res.target_device,
                        res.transport,
                        res.execution_account,
                        res.outcome,
                        res.exit_code,
                        res.duration_ms
                    );
                    ui.text(meta).text_sm().mono().muted();

                    let mut output = String::new();
                    if let Some(ref err) = res.error {
                        output.push_str("[error] ");
                        output.push_str(err);
                        output.push('\n');
                    }
                    if !res.stdout.is_empty() {
                        output.push_str(&res.stdout);
                    }
                    if !res.stderr.is_empty() {
                        if !output.is_empty() && !output.ends_with('\n') {
                            output.push('\n');
                        }
                        output.push_str("[stderr]\n");
                        output.push_str(&res.stderr);
                    }
                    if output.is_empty() {
                        output.push_str("(无输出)");
                    }

                    ui.scroll()
                        .w_fill()
                        .h(160)
                        .p(10)
                        .bg(theme.muted)
                        .rounded(8)
                        .children(|ui| {
                            ui.text(&output).text_sm().mono().selectable();
                        });
                }
            });

        // MCP & CLI Card
        let mcp_json = self.snap.mcp_config_json();
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("AI 客户端（MCP）与命令行接入").font_semibold();
                            ui.text("本机已连接的全部设备可直接被支持 MCP 的客户端或 CLI 复用")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(8).items_center().children(|ui| {
                            if self.snap.allow_agent {
                                ui.badge("本机自动化：已开启").success();
                            } else {
                                ui.badge("本机自动化：已关闭");
                            }
                            if ui.button("一键复制 MCP 配置").small().clicked() {
                                ui.copy_text(&mcp_json);
                                ui.toast("已复制 MCP 配置 JSON").success();
                            }
                        });
                    });

                ui.column()
                    .w_fill()
                    .p(10)
                    .bg(theme.muted)
                    .rounded(8)
                    .children(|ui| {
                        ui.text(&mcp_json).text_sm().mono().selectable();
                    });

                ui.text(format!(
                    "本地控制通道：127.0.0.1:{} · {}",
                    self.snap.ctl_port, self.snap.control_file
                ))
                .text_sm()
                .mono()
                .muted();
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_perms(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        // Header actions
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("系统权限与网络自检").font_semibold();
                    ui.text("检查当前系统跨屏所需的权限与局域网连通状态")
                        .text_sm()
                        .muted();
                });
                ui.row().gap(8).children(|ui| {
                    if ui.button("刷新状态").outline().small().clicked() {
                        self.send(UiCommand::RefreshPermissions);
                    }
                    if ui
                        .button(if self.net_doctor_running {
                            "检测中…"
                        } else {
                            "运行网络自检"
                        })
                        .primary()
                        .small()
                        .disabled(self.net_doctor_running)
                        .clicked()
                    {
                        self.net_doctor_running = true;
                        self.send(UiCommand::RunNetDoctor);
                    }
                });
            });

        // In-app & Space-wide Self-Update Card
        self.render_update_management_card(ui);

        // OS Permission Card
        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                if self.snap.os == "macos" {
                    render_perm_row(
                        ui,
                        "1. 辅助功能 / 无障碍（Accessibility）",
                        "用于捕获屏幕边缘鼠标移动、隐藏本机光标以及注入远端键鼠操作（跨屏必需）。",
                        self.snap.permissions.accessibility,
                        || self.send(UiCommand::RequestPermission { kind: "accessibility".to_owned() }),
                        || self.send(UiCommand::OpenPermissionSettings { kind: "accessibility".to_owned() }),
                    );
                    ui.separator();
                    render_perm_row(
                        ui,
                        "2. 屏幕录制（Screen Recording）",
                        "用于实时远程画面与 AI 截屏；若只需键鼠跨屏可暂不开启。",
                        self.snap.permissions.screen_recording,
                        || self.send(UiCommand::RequestPermission { kind: "screen_recording".to_owned() }),
                        || self.send(UiCommand::OpenPermissionSettings { kind: "screen_recording".to_owned() }),
                    );
                } else {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text("Windows 防火墙 UDP 放行与 UAC 说明").font_semibold();
                                ui.text("首次启动监听请在防火墙弹窗勾选「专用网络」允许访问；操作管理员窗口时请以管理员身份运行 Unbezel。")
                                    .text_sm()
                                    .muted();
                            });
                            if ui.button("防火墙设置").outline().small().clicked() {
                                self.send(UiCommand::OpenPermissionSettings {
                                    kind: "local_network".to_owned(),
                                });
                            }
                        });
                }
            });

        // Network Doctor Card
        ui.column()
            .w_fill()
            .p(16)
            .gap(8)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("局域网连通性自检").font_semibold();
                        if ui.button("系统网络设置").outline().small().clicked() {
                            self.send(UiCommand::OpenPermissionSettings {
                                kind: "local_network".to_owned(),
                            });
                        }
                    });

                if let Some(ref rep) = self.net_doctor_report {
                    let mut lines = vec![
                        format!(
                            "主局域网 IP: {}   全部 IPv4: {}",
                            rep.primary_ip.as_deref().unwrap_or("未检测到"),
                            rep.all_ips.join(", ")
                        ),
                        format!(
                            "UDP 绑定: {}   mDNS 发现: {}   代理 TUN 网卡: {}",
                            if rep.udp_bind_ok { "正常" } else { "异常" },
                            if rep.mdns_ok { "正常" } else { "异常" },
                            if rep.tun_proxy { "检测到（注意直连网段）" } else { "未检测到" },
                        ),
                    ];
                    for n in &rep.notes {
                        lines.push(format!("• {n}"));
                    }
                    ui.text(lines.join("\n")).text_sm().mono().selectable();
                } else {
                    ui.text("点击上方「运行网络自检」，快速排查局域网 IP、代理虚拟网卡（TUN）、UDP 端口与 mDNS 服务。")
                        .text_sm()
                        .muted();
                }
            });

        // Space & Circles Management Card
        self.render_space_and_circles_card(ui);

        // Trusted Devices Card (with live per-peer relation switcher for clipboard/input isolation)
        let trusted: Vec<(String, String)> = {
            let mut v: Vec<_> = self
                .snap
                .trusted_fingerprints
                .iter()
                .map(|(fp, id)| (fp.clone(), id.clone()))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v
        };
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("已信任设备与隔离关系").font_semibold();
                        let mut strict = self.snap.require_trusted_pairing;
                        if ui.checkbox(&mut strict, "仅允许已信任设备握手").changed() {
                            self.snap.require_trusted_pairing = strict;
                            self.send(UiCommand::SetRequireTrustedPairing { require: strict });
                        }
                    });

                if trusted.is_empty() {
                    ui.text("暂无已记住的信任设备").text_sm().muted();
                } else {
                    for (fp, dev_id) in trusted {
                        let norm_fp = fp.to_ascii_uppercase();
                        let current_rel = self
                            .snap
                            .peer_profiles
                            .get(&norm_fp)
                            .map_or(PeerRelation::Personal, |p| p.relation);
                        ui.key(&fp, |ui| {
                            ui.row()
                                .w_fill()
                                .p(8)
                                .gap(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&dev_id).font_semibold();
                                        ui.badge(relation_label(current_rel));
                                        ui.text(&fp).text_sm().mono().muted();
                                    });
                                    ui.row().gap(4).items_center().children(|ui| {
                                        if current_rel != PeerRelation::Personal
                                            && ui.button("设为我的设备").outline().small().clicked()
                                        {
                                            self.send(UiCommand::SetPeerRelation {
                                                fingerprint: fp.clone(),
                                                device_id: dev_id.clone(),
                                                relation: PeerRelation::Personal,
                                            });
                                        }
                                        if current_rel != PeerRelation::SharedDevice
                                            && ui.button("设为共享设备").outline().small().clicked()
                                        {
                                            self.send(UiCommand::SetPeerRelation {
                                                fingerprint: fp.clone(),
                                                device_id: dev_id.clone(),
                                                relation: PeerRelation::SharedDevice,
                                            });
                                        }
                                        if current_rel != PeerRelation::CircleMember
                                            && ui.button("仅共享茶几").outline().small().clicked()
                                        {
                                            self.send(UiCommand::SetPeerRelation {
                                                fingerprint: fp.clone(),
                                                device_id: dev_id.clone(),
                                                relation: PeerRelation::CircleMember,
                                            });
                                        }
                                        if ui.button("撤销信任").danger().small().clicked() {
                                            self.send(UiCommand::RevokeTrustedPeer {
                                                fingerprint: fp.clone(),
                                            });
                                        }
                                    });
                                });
                        });
                    }
                }
            });

        // P0 Fine-Grained Permission Policy Card
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("分项能力授权策略（P0）").font_semibold();
                            ui.text("分开控制截屏、键鼠、剪贴板、文件读写与原生命令执行")
                                .text_sm()
                                .muted();
                        });
                        if ui.button("保存策略").primary().small().clicked() {
                            let mut policy = self.policy_draft.clone();
                            policy.allowed_file_roots = self
                                .policy_roots_input
                                .split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect();
                            self.send(UiCommand::SetPermissionPolicy { policy });
                        }
                    });

                ui.row().w_fill().gap(14).children(|ui| {
                    ui.checkbox(&mut self.policy_draft.screenshot, "远端截屏");
                    ui.checkbox(&mut self.policy_draft.input, "远端键鼠输入");
                    ui.checkbox(&mut self.policy_draft.clipboard, "剪贴板读写");
                    ui.checkbox(&mut self.policy_draft.file_read, "授权目录读文件");
                    ui.checkbox(&mut self.policy_draft.file_write, "授权目录写文件");
                    ui.checkbox(&mut self.policy_draft.command_exec, "原生远程命令");
                });

                ui.text_input(&mut self.policy_roots_input)
                    .placeholder("授权读写目录白名单（多个目录用英文逗号分隔；留空默认仅限收件箱目录）")
                    .w_fill()
                    .small();
            });

        // Callers & Audit Card
        let callers = self.snap.callers.clone();
        let records = self.snap.activity_records.clone();
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.text("调用端授权与活动审计").font_semibold();
                if callers.is_empty() {
                    ui.text("暂无外部 CLI / MCP 调用记录").text_sm().muted();
                } else {
                    for caller in callers {
                        ui.key(&caller.caller_id, |ui| {
                            ui.row()
                                .w_fill()
                                .p(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&caller.caller_id).font_semibold().mono();
                                        ui.text(format!("{} 次调用", caller.request_count))
                                            .text_sm()
                                            .muted();
                                        if caller.revoked {
                                            ui.badge("已撤销").danger();
                                        }
                                    });
                                    if caller.revoked {
                                        if ui.button("恢复").outline().small().clicked() {
                                            self.send(UiCommand::RestoreCaller {
                                                caller_id: caller.caller_id.clone(),
                                            });
                                        }
                                    } else if ui.button("撤销").danger().small().clicked() {
                                        self.send(UiCommand::RevokeCaller {
                                            caller_id: caller.caller_id.clone(),
                                        });
                                    }
                                });
                        });
                    }
                }

                if !records.is_empty() {
                    ui.separator();
                    for rec in records.iter().take(8) {
                        let status = if rec.ok { "OK" } else { "DENY" };
                        ui.text(format!(
                            "[{}] {} -> {} · {} ({}) · {}",
                            format_time_hms(rec.timestamp_ms),
                            rec.caller_id,
                            rec.target_device,
                            rec.operation,
                            status,
                            rec.summary
                        ))
                        .text_sm()
                        .mono()
                        .muted();
                    }
                }
            });

        // Runtime Logs Card
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("运行日志").font_semibold();
                            ui.segmented(&mut self.log_filter).small().children(|s| {
                                s.item(LogFilter::All, "全部");
                                s.item(LogFilter::Issues, "仅警告与错误");
                            });
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui.button("复制日志").outline().small().clicked() {
                                let all: String = self
                                    .logs
                                    .iter()
                                    .map(|l| {
                                        format!(
                                            "[{}] [{}] {}",
                                            format_time_hms(l.ts_ms),
                                            l.level,
                                            l.message
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                ui.copy_text(&all);
                                ui.toast("已复制运行日志").success();
                            }
                            if ui.button("清空").outline().small().clicked() {
                                self.logs.clear();
                            }
                        });
                    });

                ui.scroll()
                    .w_fill()
                    .h(180)
                    .p(10)
                    .bg(Color::hex(0x11141C))
                    .rounded(8)
                    .children(|ui| {
                        let filtered: Vec<&LogEntryInfo> = self
                            .logs
                            .iter()
                            .rev()
                            .filter(|l| {
                                self.log_filter == LogFilter::All
                                    || matches!(l.level.as_str(), "warn" | "error")
                            })
                            .collect();
                        if filtered.is_empty() {
                            ui.text("暂无日志")
                                .text_sm()
                                .mono()
                                .text_color(Color::hex(0x94A3B8));
                        } else {
                            for entry in filtered {
                                let color = match entry.level.as_str() {
                                    "error" => Color::hex(0xFDA29B),
                                    "warn" => Color::hex(0xFEC84B),
                                    "ok" => Color::hex(0x6CE9A6),
                                    _ => Color::hex(0xCBD5E1),
                                };
                                ui.text(format!(
                                    "{}  {}",
                                    format_time_hms(entry.ts_ms),
                                    entry.message
                                ))
                                .text_sm()
                                .mono()
                                .text_color(color);
                            }
                        }
                    });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_shared_table_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let circles = self.snap.circles.clone();
        ui.column()
            .w_fill()
            .p(16)
            .gap(10)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("共享茶几").font_semibold();
                                ui.badge("多方自取 · 剪贴板隔离").primary();
                            });
                            ui.text("把文件、文件夹或文字放上茶几，同一共享圈内所有成员随时自取副本，无需暴露个人剪贴板")
                                .text_sm()
                                .muted();
                        });
                        if !circles.is_empty() {
                            let opts: Vec<(String, String)> = circles
                                .iter()
                                .map(|c| {
                                    (
                                        c.circle_id.clone(),
                                        format!("{}（{}）", c.name, circle_preset_label(c.preset)),
                                    )
                                })
                                .collect();
                            let _ = ui.select(&mut self.table_circle_choice, &opts).small().w(180);
                        }
                    });

                if circles.is_empty() {
                    ui.row()
                        .w_fill()
                        .p(12)
                        .gap(10)
                        .bg(theme.muted)
                        .rounded(8)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("尚未加入共享圈。创建一个「我家」或「团队」共享圈即可启用共享茶几。")
                                .text_sm()
                                .muted();
                            ui.row().gap(6).children(|ui| {
                                if ui.button("一键创建「我家」").primary().small().clicked() {
                                    self.send(UiCommand::CreateCircle {
                                        name: "我家".to_owned(),
                                        preset: CirclePreset::Home,
                                    });
                                }
                                if ui.button("前往空间与共享圈设置").outline().small().clicked() {
                                    self.active_tab = NavTab::Perms;
                                }
                            });
                        });
                    return;
                }

                let active_cid = self.table_circle_choice.clone();
                // Controls row: pick files / pick folder + optional note
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut self.table_note_input)
                        .placeholder("可选备注（如：周末照片 / 发票）")
                        .w(210)
                        .small();
                    if ui.button("放文件到茶几").primary().small().clicked() {
                        let note = (!self.table_note_input.trim().is_empty())
                            .then(|| self.table_note_input.trim().to_owned());
                        self.send(UiCommand::PickTableFiles {
                            circle_id: active_cid.clone(),
                            note,
                            pick_folder: false,
                        });
                    }
                    if ui.button("放文件夹到茶几").outline().small().clicked() {
                        let note = (!self.table_note_input.trim().is_empty())
                            .then(|| self.table_note_input.trim().to_owned());
                        self.send(UiCommand::PickTableFiles {
                            circle_id: active_cid.clone(),
                            note,
                            pick_folder: true,
                        });
                    }
                });

                // Quick text / URL snippet row (safe alternative to shared clipboard)
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let resp = ui
                        .text_input(&mut self.table_text_input)
                        .placeholder("放一段链接、取件码或文字到茶几（供家人/成员按需复制）")
                        .w(Sizing::FILL)
                        .small()
                        .response();
                    let clicked = ui.button("放到茶几").outline().small().clicked();
                    if (resp.submitted() || clicked) && !self.table_text_input.trim().is_empty() {
                        let text = self.table_text_input.trim().to_owned();
                        let note = (!self.table_note_input.trim().is_empty())
                            .then(|| self.table_note_input.trim().to_owned());
                        self.table_text_input.clear();
                        self.send(UiCommand::PublishTableText {
                            circle_id: active_cid.clone(),
                            text,
                            note,
                        });
                    }
                });

                // Active items on this circle's Shared Coffee Table
                let items: Vec<_> = self
                    .snap
                    .shared_table_items
                    .iter()
                    .filter(|it| it.circle_id == active_cid)
                    .cloned()
                    .collect();

                if items.is_empty() {
                    ui.text("茶几上现在空空的，拖放文件或输入一段文字放上来吧。")
                        .text_sm()
                        .muted();
                } else {
                    for item in items {
                        ui.key((item.source.clone(), item.id), |ui| {
                            ui.row()
                                .w_fill()
                                .p(10)
                                .gap(10)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.badge(if item.is_text { "文字" } else { "文件" });
                                            ui.text(&item.preview).font_semibold().truncate();
                                            if !item.source_online {
                                                ui.badge("来源离线").warning();
                                            }
                                        });
                                        let mut meta = format!(
                                            "来自 {}（{}）· {} · {}",
                                            item.owner_label,
                                            item.source,
                                            format_bytes(item.total_bytes),
                                            format_time_hms(item.created_at_ms),
                                        );
                                        if let Some(ref note) = item.note {
                                            meta.push_str(" · 备注: ");
                                            meta.push_str(note);
                                        }
                                        ui.text(meta).text_sm().muted().truncate();
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        if item.is_text {
                                            if ui.button("复制文字").primary().small().clicked() {
                                                ui.copy_text(&item.text);
                                                ui.toast("已复制茶几文字到本机剪贴板").success();
                                            }
                                        } else if !item.is_local
                                            && ui
                                                .button("拿到本机")
                                                .primary()
                                                .small()
                                                .disabled(!item.source_online)
                                                .clicked()
                                        {
                                            self.send(UiCommand::TakeTableItem {
                                                circle_id: item.circle_id.clone(),
                                                payload_id: item.id,
                                                from: item.source.clone(),
                                            });
                                        }
                                        if item.is_local
                                            && ui.button("撤回").danger().small().clicked()
                                        {
                                            self.send(UiCommand::RemoveTableItem {
                                                circle_id: item.circle_id.clone(),
                                                payload_id: item.id,
                                            });
                                        }
                                    });
                                });
                        });
                    }
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_space_and_circles_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let circles = self.snap.circles.clone();
        let space_fp = self.snap.space_fp.clone();
        let space_invite = self.snap.space_invite_code.clone();
        let device_mode = self.snap.device_mode;

        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("个人空间与共享圈").font_semibold();
                                ui.badge(device_mode_label(device_mode)).primary();
                                if !space_fp.is_empty() {
                                    ui.badge(&space_fp);
                                }
                            });
                            ui.text("同个人空间设备自动剪贴板互通；共享设备与共享圈成员默认剪贴板完全隔离")
                                .text_sm()
                                .muted();
                        });
                        if !space_invite.is_empty()
                            && ui.button("复制「我的空间」加入码").outline().small().clicked()
                        {
                            ui.copy_text(&space_invite);
                            ui.toast("已复制个人空间加入码，粘贴到你的另一台设备即可自动互认")
                                .success();
                        }
                    });

                // Owner label + Personal / Shared Device Mode toggle
                ui.row().w_fill().gap(10).items_center().justify_between().children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.text("本机归属称呼").text_sm().muted();
                        let resp = ui
                            .text_input(&mut self.owner_label_input)
                            .placeholder("如：我 / 家人 / 客厅")
                            .w(140)
                            .small()
                            .response();
                        let clicked = ui.button("保存").outline().small().clicked();
                        if (resp.submitted() || clicked)
                            && !self.owner_label_input.trim().is_empty()
                        {
                            self.send(UiCommand::SetLocalProfile {
                                owner_label: Some(self.owner_label_input.trim().to_owned()),
                                device_mode: None,
                            });
                        }
                    });

                    let mut is_shared = device_mode == DeviceMode::Shared;
                    if ui
                        .checkbox(&mut is_shared, "设为共享设备（剪贴板隔离 + 多人排队跨屏）")
                        .changed()
                    {
                        let next_mode = if is_shared {
                            DeviceMode::Shared
                        } else {
                            DeviceMode::Personal
                        };
                        self.snap.device_mode = next_mode;
                        self.send(UiCommand::SetLocalProfile {
                            owner_label: None,
                            device_mode: Some(next_mode),
                        });
                    }
                });

                // Join personal space by invite code
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut self.space_join_code_input)
                        .placeholder("粘贴 UBZ-SPACE:... 加入我的个人空间（让你的多台设备自动互认）")
                        .w(Sizing::FILL)
                        .small();
                    if ui.button("加入我的空间").outline().small().clicked()
                        && !self.space_join_code_input.trim().is_empty()
                    {
                        let code = self.space_join_code_input.trim().to_owned();
                        self.space_join_code_input.clear();
                        self.send(UiCommand::JoinSpaceByCode { code });
                    }
                });

                ui.separator();

                // Create circle row
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("新建共享圈").text_sm().font_semibold();
                    ui.text_input(&mut self.circle_name_input)
                        .placeholder("名称（如：我家 / 开发组）")
                        .w(160)
                        .small();
                    let preset_opts = vec![
                        ("home".to_owned(), "家庭".to_owned()),
                        ("team".to_owned(), "团队".to_owned()),
                        ("guest".to_owned(), "临时桌(24h)".to_owned()),
                    ];
                    let _ = ui.select(&mut self.circle_preset_choice, &preset_opts).small().w(120);
                    if ui.button("创建共享圈").primary().small().clicked() {
                        let preset = CirclePreset::from_str_lossy(&self.circle_preset_choice);
                        self.send(UiCommand::CreateCircle {
                            name: self.circle_name_input.trim().to_owned(),
                            preset,
                        });
                    }
                });

                // Join circle by invite code
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut self.circle_join_code_input)
                        .placeholder("粘贴 UBZ-CIRCLE:... 邀请码加入共享圈")
                        .w(Sizing::FILL)
                        .small();
                    ui.checkbox(&mut self.circle_join_as_shared, "作为共享设备加入");
                    if ui.button("加入共享圈").outline().small().clicked()
                        && !self.circle_join_code_input.trim().is_empty()
                    {
                        let code = self.circle_join_code_input.trim().to_owned();
                        self.circle_join_code_input.clear();
                        self.send(UiCommand::JoinCircleByCode {
                            code,
                            as_shared_device: self.circle_join_as_shared,
                        });
                    }
                });

                // Active circles list
                if circles.is_empty() {
                    ui.text("尚未加入任何共享圈").text_sm().muted();
                } else {
                    for circle in circles {
                        ui.key(&circle.circle_id, |ui| {
                            ui.row()
                                .w_fill()
                                .p(8)
                                .gap(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&circle.name).font_semibold();
                                        ui.badge(circle_preset_label(circle.preset));
                                        ui.text(&circle.circle_id).text_sm().mono().muted();
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        if !circle.invite_code.is_empty()
                                            && ui.button("复制邀请码").primary().small().clicked()
                                        {
                                            ui.copy_text(&circle.invite_code);
                                            ui.toast("已复制共享圈邀请码，发给家人或粘贴到共享设备即可加入")
                                                .success();
                                        }
                                        if ui.button("退出").danger().small().clicked() {
                                            self.send(UiCommand::LeaveCircle {
                                                circle_id: circle.circle_id.clone(),
                                            });
                                        }
                                    });
                                });
                        });
                    }
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_dialogs(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.open_qr_dialog) {
            ui.open_dialog(DIALOG_QR);
        }
        if std::mem::take(&mut self.open_pair_dialog) {
            ui.open_dialog(DIALOG_PAIR);
        }
        if std::mem::take(&mut self.open_update_dialog) {
            ui.open_dialog(DIALOG_UPDATE);
        }

        // QR Connect Dialog
        let theme = ui.theme();
        let listen_addr = self.snap.listen_addr.clone();
        let qr_uri = self.snap.qr_uri();
        let fp = self.snap.fingerprint.clone();
        ui.dialog(DIALOG_QR)
            .title("扫码或复制地址连接本机")
            .children(|ui| {
                if let (Some(addr), Some(uri)) = (&listen_addr, &qr_uri) {
                    if let Some(qr) = QrMatrix::encode(uri) {
                        ui.row().w_fill().justify_center().py(6).children(|ui| {
                            ui.canvas(212, 212).rounded(8).paint(|p| {
                                p.opaque();
                                p.rounded(
                                    Rect::new(0.0, 0.0, 212.0, 212.0),
                                    8.0,
                                    Color::hex(0xFFFFFF),
                                );
                                let quiet = 4usize;
                                let total = (qr.size + quiet * 2) as f32;
                                let cell = (212.0 / total).floor().max(2.0);
                                let offset = (212.0 - cell * (qr.size as f32)) * 0.5;
                                let ink = Color::hex(0x14161C);
                                for r in 0..qr.size {
                                    for c in 0..qr.size {
                                        if qr.get(r, c) {
                                            p.rect(
                                                Rect::new(
                                                    offset + (c as f32) * cell,
                                                    offset + (r as f32) * cell,
                                                    cell,
                                                    cell,
                                                ),
                                                ink,
                                            );
                                        }
                                    }
                                }
                            });
                        });
                    }
                    ui.text("用手机相机扫描，或复制下方地址至另一台设备的直连框即可接入")
                        .text_sm()
                        .muted();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .p(8)
                        .bg(theme.muted)
                        .rounded(8)
                        .children(|ui| {
                            ui.text(format!("直连地址: {addr}")).text_sm().mono();
                            if ui.button("复制地址").small().clicked() {
                                ui.copy_text(addr);
                                ui.toast("已复制直连地址").success();
                            }
                        });
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .p(8)
                        .bg(theme.muted)
                        .rounded(8)
                        .children(|ui| {
                            ui.text(format!("配对码: {fp}")).text_sm().mono();
                            if ui.button("复制链接").outline().small().clicked() {
                                ui.copy_text(uri);
                                ui.toast("已复制连接链接").success();
                            }
                        });
                } else {
                    ui.text("开启监听后会自动生成局域网直连地址与二维码，方便手机或其他电脑快速接入。")
                        .text_sm()
                        .muted();
                    if ui
                        .button("立即启动监听并生成二维码")
                        .primary()
                        .w_fill()
                        .clicked()
                    {
                        self.send(UiCommand::StartListen { port: Some(0) });
                    }
                }
                ui.row().w_fill().justify_end().children(|ui| {
                    if ui.button("关闭").outline().small().clicked() {
                        ui.close_dialog(DIALOG_QR);
                    }
                });
            });

        // Pairing Confirmation Dialog
        let mut confirm_connect: Option<(String, String, bool)> = None;
        let mut close_pair = false;
        ui.dialog(DIALOG_PAIR)
            .title("核对设备配对码")
            .children(|ui| {
                if let Some(ref mut pair) = self.pending_pair {
                    ui.text(format!(
                        "即将连接 {}（{} · {}），请确认对方界面显示的配对码一致：",
                        pair.peer_id, pair.platform, pair.addr
                    ))
                    .text_sm()
                    .muted();
                    ui.row()
                        .w_fill()
                        .p(12)
                        .bg(theme.muted)
                        .rounded(8)
                        .justify_center()
                        .children(|ui| {
                            ui.text(&pair.fingerprint)
                                .text_size(18)
                                .font_bold()
                                .mono()
                                .selectable();
                        });
                    ui.checkbox(&mut pair.remember, "信任并记住此设备，下次连接不再提示");
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button("取消").outline().small().clicked() {
                            close_pair = true;
                        }
                        if ui.button("确认连接").primary().small().clicked() {
                            confirm_connect = Some((
                                pair.addr.clone(),
                                pair.fingerprint.clone(),
                                pair.remember,
                            ));
                            close_pair = true;
                        }
                    });
                }
            });
        if close_pair {
            ui.close_dialog(DIALOG_PAIR);
            self.pending_pair = None;
        }
        if let Some((addr, fp, remember)) = confirm_connect {
            self.send(UiCommand::ConnectPeer {
                target: addr,
                expected_fingerprint: Some(fp),
                remember_trust: remember,
            });
        }

        // In-app & Space-wide Update Dialog
        let mut close_update = false;
        let latest_ver = self.snap.latest_available_version();
        let upgradable = self.snap.upgradable_device_count();
        let busy = self.snap.any_update_busy();
        let notes = self
            .snap
            .local_update
            .release_notes
            .clone()
            .or_else(|| {
                self.snap
                    .peer_updates
                    .values()
                    .find_map(|u| u.release_notes.clone())
            })
            .unwrap_or_default();
        let dialog_title = if let Some(ref ver) = latest_ver {
            format!("空间版本更新 · v{ver}")
        } else {
            format!("应用更新与空间版本同步（当前 v{}）", self.snap.app_version)
        };
        ui.dialog(DIALOG_UPDATE)
            .title(&dialog_title)
            .children(|ui| {
                ui.column().w(520).gap(12).children(|ui| {
                    ui.text(
                        "主控端可一键升级当前个人空间内的全部在线设备；各设备会各自从受信任更新源校验下载，替换重启后自动重连回空间。",
                    )
                    .text_sm()
                    .muted();

                    if !notes.trim().is_empty() {
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(4)
                            .bg(theme.muted)
                            .rounded(8)
                            .children(|ui| {
                                ui.text("更新说明").text_sm().font_semibold();
                                ui.scroll().w_fill().h(96).children(|ui| {
                                    ui.text(&notes).text_sm().selectable();
                                });
                            });
                    }

                    self.render_space_update_device_rows(ui);

                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .pt(4)
                        .children(|ui| {
                            if ui
                                .button("重新检查全部")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                self.send(UiCommand::CheckForUpdates {
                                    manual: true,
                                    include_peers: true,
                                });
                            }
                            ui.row().gap(8).children(|ui| {
                                if ui.button("关闭").outline().small().clicked() {
                                    close_update = true;
                                }
                                if self.snap.local_update.available_version.is_some()
                                    && upgradable > 1
                                    && ui
                                        .button("仅更新本机")
                                        .outline()
                                        .small()
                                        .disabled(self.snap.local_update.stage.is_busy())
                                        .clicked()
                                {
                                    self.send(UiCommand::StartLocalUpdate);
                                }
                                let all_label = if busy {
                                    "正在更新…".to_owned()
                                } else if upgradable > 1 {
                                    format!("一键更新全部 ({upgradable} 台)")
                                } else {
                                    "一键立即更新".to_owned()
                                };
                                if ui
                                    .button(&all_label)
                                    .primary()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    self.send(UiCommand::StartSpaceUpdateAll);
                                }
                            });
                        });
                });
            });
        if close_update {
            ui.close_dialog(DIALOG_UPDATE);
        }
    }

    fn format_update_banner_summary(&self, latest_ver: Option<&str>, upgradable: usize) -> String {
        if self.snap.any_update_busy() {
            let mut parts = Vec::new();
            if self.snap.local_update.stage.is_busy() {
                parts.push(format!(
                    "本机({}) {}",
                    self.snap.local_id(),
                    format_update_status_brief(&self.snap.local_update)
                ));
            }
            for peer in &self.snap.connected_peers {
                let id = peer.device.id.as_str();
                if let Some(st) = self.snap.peer_updates.get(id)
                    && st.stage.is_busy()
                {
                    parts.push(format!("{id} {}", format_update_status_brief(st)));
                }
            }
            if parts.is_empty() {
                return "正在同步空间内设备更新…".to_owned();
            }
            return format!("正在更新：{}", parts.join(" · "));
        }
        if let Some(ver) = latest_ver {
            if upgradable > 1 {
                format!(
                    "发现新版本 v{ver}：当前个人空间有 {upgradable} 台设备可一键同步更新"
                )
            } else if self.snap.local_update.available_version.is_some() {
                format!(
                    "发现新版本 v{ver}（当前 v{}），点击按钮即可自动校验下载并重启更新",
                    self.snap.app_version
                )
            } else {
                format!("空间内有 {upgradable} 台设备落后于 v{ver}，可一键远程更新")
            }
        } else {
            "空间设备更新状态已就绪".to_owned()
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_update_management_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let latest_ver = self.snap.latest_available_version();
        let upgradable = self.snap.upgradable_device_count();
        let busy = self.snap.any_update_busy();

        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(10)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("应用更新与空间一键更新").font_semibold();
                                ui.badge(format!("本机 v{}", self.snap.app_version));
                                if let Some(ref ver) = latest_ver {
                                    ui.badge(format!("最新 v{ver}")).primary();
                                } else if self.snap.local_update.stage == UpdateStage::UpToDate {
                                    ui.badge("已是最新").success();
                                }
                            });
                            ui.text("可在此一键检查并同步升级当前个人空间内的所有在线设备，无需逐台手动下载安装。")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui
                                .button(if self.snap.local_update.stage == UpdateStage::Checking {
                                    "检查中…"
                                } else {
                                    "检查全部设备"
                                })
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                self.send(UiCommand::CheckForUpdates {
                                    manual: true,
                                    include_peers: true,
                                });
                            }
                            let all_btn = if busy {
                                "更新中…".to_owned()
                            } else if upgradable > 1 {
                                format!("一键全部更新 ({upgradable} 台)")
                            } else {
                                "一键全部更新".to_owned()
                            };
                            if ui
                                .button(&all_btn)
                                .primary()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                self.open_update_dialog = true;
                                self.send(UiCommand::StartSpaceUpdateAll);
                            }
                        });
                    });

                self.render_space_update_device_rows(ui);

                ui.separator();

                let mut auto_check = self.snap.auto_check_updates;
                if render_pref_switch(
                    ui,
                    "启动时自动检查更新",
                    "应用启动 5 秒后在后台静默检查新版本，不打断正常操作。",
                    &mut auto_check,
                ) {
                    self.snap.auto_check_updates = auto_check;
                    self.send(UiCommand::SetUpdatePrefs {
                        auto_check_updates: Some(auto_check),
                        allow_remote_update: None,
                        update_manifest_url: None,
                    });
                }

                let mut allow_remote = self.snap.allow_remote_update;
                if render_pref_switch(
                    ui,
                    "允许同个人空间主控端触发本机更新",
                    "开启后，你的其他个人空间设备可一键指挥本机从受信任更新源校验下载并重启；共享圈外人始终无权触发。",
                    &mut allow_remote,
                ) {
                    self.snap.allow_remote_update = allow_remote;
                    self.send(UiCommand::SetUpdatePrefs {
                        auto_check_updates: None,
                        allow_remote_update: Some(allow_remote),
                        update_manifest_url: None,
                    });
                }

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("更新清单源").text_sm().font_semibold();
                    ui.text_input(&mut self.update_manifest_input)
                        .placeholder("留空默认 GitHub Releases；可填自定义公网 HTTPS 镜像 latest.json 地址")
                        .w(Sizing::FILL)
                        .small();
                    if ui.button("保存更新源").outline().small().clicked() {
                        let url = self.update_manifest_input.trim().to_owned();
                        self.send(UiCommand::SetUpdatePrefs {
                            auto_check_updates: None,
                            allow_remote_update: None,
                            update_manifest_url: Some(url),
                        });
                    }
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_space_update_device_rows(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let latest_ver = self.snap.latest_available_version();
        let local_id = self.snap.local_id().to_owned();
        let local_status = self.snap.local_update.clone();

        // Collect personal peers (plus any restarting peer waiting to reconnect)
        let mut peer_rows: Vec<(String, String, Option<DeviceUpdateStatus>, bool)> = Vec::new();
        for peer in &self.snap.connected_peers {
            let id = peer.device.id.as_str().to_owned();
            if !self.snap.is_peer_personal(&id) {
                continue;
            }
            let plat = platform_enum_label(Some(peer.device.platform)).to_owned();
            let st = self.snap.peer_updates.get(&id).cloned();
            peer_rows.push((id, plat, st, true));
        }
        for (id, st) in &self.snap.peer_updates {
            if st.stage == UpdateStage::Restarting
                && !peer_rows.iter().any(|(existing, _, _, _)| existing == id)
            {
                let plat = platform_enum_label(Some(st.platform)).to_owned();
                peer_rows.push((id.clone(), plat, Some(st.clone()), false));
            }
        }

        ui.column().w_fill().gap(6).children(|ui| {
            // Local device row
            ui.row()
                .w_fill()
                .p(8)
                .gap(8)
                .bg(theme.muted)
                .rounded(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.text(format!("{local_id}（本机）")).font_semibold();
                            ui.badge(platform_label(&self.snap.os));
                            ui.badge(format!("v{}", local_status.current_version));
                            render_update_stage_badge(ui, &local_status);
                        });
                        if let Some(ref msg) = local_status.message {
                            ui.text(msg).text_sm().muted();
                        } else if local_status.stage == UpdateStage::Downloading {
                            ui.text(format_download_detail(&local_status))
                                .text_sm()
                                .muted();
                        }
                    });
                    if local_status.self_update_supported && !local_status.stage.is_busy() {
                        let btn_text = if let Some(ref v) = local_status.available_version {
                            format!("更新至 v{v}")
                        } else {
                            "更新本机".to_owned()
                        };
                        let clicked = if local_status.available_version.is_some() {
                            ui.button(&btn_text).primary().small().clicked()
                        } else {
                            ui.button(&btn_text).outline().small().clicked()
                        };
                        if clicked {
                            self.send(UiCommand::StartLocalUpdate);
                        }
                    }
                });

            // Remote personal-space devices
            for (peer_id, plat_label, maybe_status, online) in peer_rows {
                ui.key(&peer_id, |ui| {
                    ui.row()
                        .w_fill()
                        .p(8)
                        .gap(8)
                        .bg(theme.muted)
                        .rounded(8)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.text(&peer_id).font_semibold();
                                    ui.badge(&plat_label);
                                    if let Some(ref st) = maybe_status {
                                        ui.badge(format!("v{}", st.current_version));
                                        render_update_stage_badge(ui, st);
                                    } else {
                                        ui.badge("版本未知");
                                    }
                                    if !online {
                                        ui.badge("重启重连中").warning();
                                    }
                                });
                                if let Some(ref st) = maybe_status {
                                    if st.stage == UpdateStage::Downloading {
                                        ui.text(format_download_detail(st)).text_sm().muted();
                                    } else if let Some(ref msg) = st.message {
                                        ui.text(msg).text_sm().muted();
                                    }
                                } else {
                                    ui.text("已连接，可点击「检查全部设备」或直接远程触发更新")
                                        .text_sm()
                                        .muted();
                                }
                            });
                            let can_trigger = online
                                && maybe_status
                                    .as_ref()
                                    .is_none_or(|st| !st.stage.is_busy() && st.self_update_supported);
                            if can_trigger {
                                let needs_upgrade = maybe_status.as_ref().is_some_and(|st| {
                                    st.available_version.is_some()
                                        || latest_ver.as_deref().is_some_and(|lv| {
                                            updater::is_newer_version(&st.current_version, lv)
                                        })
                                });
                                let clicked = if needs_upgrade {
                                    ui.button("更新此设备").primary().small().clicked()
                                } else {
                                    ui.button("更新此设备").outline().small().clicked()
                                };
                                if clicked {
                                    self.send(UiCommand::TriggerPeerUpdate {
                                        device_id: peer_id.clone(),
                                    });
                                }
                            }
                        });
                });
            }
        });
    }
}

impl App for UnbezelApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == viewer_window() {
            let mut cmds = Vec::new();
            render_viewer_window(ui, &self.snap, &mut self.viewer, &mut cmds);
            for cmd in cmds {
                self.send(cmd);
            }
            return;
        }
        self.render_main_window(ui);
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == viewer_window() {
            // Stop continuous live polling when the dedicated screen viewer window closes
            self.viewer.refresh_rate = LiveRefreshRate::Manual;
            self.viewer.fullscreen = false;
            self.viewer.always_on_top = false;
            return true;
        }
        if window == Window::MAIN && self.tray_snapshot.minimize_to_tray && self.tray.is_some() {
            self.hide_main_requested = true;
            self.send(UiCommand::NotifyMinimizedToTray);
            return false;
        }
        self.send(UiCommand::StopSession);
        self.quit_requested = true;
        true
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.waker_bound {
            self.waker_bound = true;
            self.event_sink.attach_waker(app.waker());
        }
        self.init_tray(app);
        self.drain_backend_events(app);
        self.handle_tray_events(app);

        if app.reopened() {
            if app.windows().contains(&Window::MAIN) {
                app.focus_window(Window::MAIN);
            } else {
                app.open_window(Window::MAIN, main_window_options());
            }
        }

        if std::mem::take(&mut self.hide_main_requested) {
            app.hide_window(Window::MAIN);
        }

        if std::mem::take(&mut self.open_viewer_requested) {
            let win = viewer_window();
            if app.windows().contains(&win) {
                app.focus_window(win);
            } else {
                app.open_window(win, viewer_window_options(&self.viewer.target));
            }
        }

        if self.quit_requested {
            self.tray = None;
            app.quit();
        } else if app.windows().is_empty() && self.tray.is_none() {
            app.quit();
        }
    }
}

fn render_pref_switch(ui: &mut Ui<'_>, title: &str, subtitle: &str, value: &mut bool) -> bool {
    let mut changed = false;
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .gap(12)
        .children(|ui| {
            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                ui.text(title).font_semibold();
                ui.text(subtitle).text_sm().muted();
            });
            if ui.switch(value, "").aria_label(title).changed() {
                changed = true;
            }
        });
    changed
}

fn render_perm_row(
    ui: &mut Ui<'_>,
    title: &str,
    desc: &str,
    granted: bool,
    on_request: impl FnOnce(),
    on_open_settings: impl FnOnce(),
) {
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .gap(10)
        .children(|ui| {
            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(title).font_semibold();
                    if granted {
                        ui.badge("已授权").success();
                    } else {
                        ui.badge("未授权").warning();
                    }
                });
                ui.text(desc).text_sm().muted();
            });
            ui.row().gap(6).children(|ui| {
                if ui.button("申请授权").primary().small().clicked() {
                    on_request();
                }
                if ui.button("系统设置").outline().small().clicked() {
                    on_open_settings();
                }
            });
        });
}

fn build_exec_target_options(snap: &AppSnapshot) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for peer in &snap.connected_peers {
        let id = peer.device.id.as_str().to_owned();
        out.push((id.clone(), format!("{id}（QUIC 原生）")));
    }
    for ssh in &snap.ssh_hosts {
        let key = format!("ssh:{}", ssh.alias);
        out.push((key, format!("ssh:{}（SSH）", ssh.alias)));
    }
    let local = snap.local_id().to_owned();
    out.push((local.clone(), format!("{local}（本机）")));
    out
}

fn theme_str_to_appearance(s: &str) -> Appearance {
    match s {
        "light" => Appearance::Light,
        "dark" => Appearance::Dark,
        _ => Appearance::System,
    }
}

fn appearance_to_theme_str(a: Appearance) -> &'static str {
    match a {
        Appearance::System => "auto",
        Appearance::Light => "light",
        Appearance::Dark => "dark",
    }
}

fn unbezel_themes() -> (Theme, Theme) {
    let light = Theme {
        background: Color::hex(0xF5F7FB),
        surface: Color::hex(0xFFFFFF),
        muted: Color::hex(0xF0F3F9),
        border: Color::hex(0xE4E7EC),
        border_strong: Color::hex(0xD0D5DD),
        ..Theme::light().with_accent(Color::hex(0x284EF5))
    };
    let dark = Theme {
        background: Color::hex(0x0F1218),
        surface: Color::hex(0x161B24),
        muted: Color::hex(0x1C2330),
        border: Color::hex(0x252C3B),
        border_strong: Color::hex(0x343E52),
        ..Theme::dark().with_accent(Color::hex(0x4F73FF))
    };
    (light, dark)
}

fn main_window_options() -> Options {
    let (light, dark) = unbezel_themes();
    Options::new("Unbezel")
        .app_id("com.yomage.unbezel")
        .size(1180, 780)
        .min_size(920, 620)
        .centered()
        .themes(light, dark)
}

fn render_update_stage_badge(ui: &mut Ui<'_>, status: &DeviceUpdateStatus) {
    match status.stage {
        UpdateStage::Idle => {
            ui.badge("未检查");
        }
        UpdateStage::Checking => {
            ui.badge("检查中…").primary();
        }
        UpdateStage::UpToDate => {
            ui.badge("已是最新").success();
        }
        UpdateStage::Available => {
            if let Some(ref v) = status.available_version {
                ui.badge(format!("可升级 v{v}")).primary();
            } else {
                ui.badge("有新版本").primary();
            }
        }
        UpdateStage::Downloading => {
            let label = status
                .downloaded_bytes
                .saturating_mul(100)
                .checked_div(status.total_bytes)
                .map_or_else(
                    || "下载中…".to_owned(),
                    |pct| format!("下载中 {}%", pct.min(100)),
                );
            ui.badge(&label).primary();
        }
        UpdateStage::Verifying => {
            ui.badge("校验中…").primary();
        }
        UpdateStage::Installing => {
            ui.badge("安装中…").warning();
        }
        UpdateStage::Restarting => {
            ui.badge("正在重启…").warning();
        }
        UpdateStage::Unsupported => {
            ui.badge("需手动更新");
        }
        UpdateStage::Denied => {
            ui.badge("已拒绝").warning();
        }
        UpdateStage::Failed => {
            ui.badge("更新失败").danger();
        }
    }
}

fn format_update_status_brief(status: &DeviceUpdateStatus) -> String {
    match status.stage {
        UpdateStage::Downloading if status.total_bytes > 0 => {
            let pct = (status.downloaded_bytes.saturating_mul(100) / status.total_bytes).min(100);
            format!("下载中 {pct}%")
        }
        other => other.label().to_owned(),
    }
}

fn format_download_detail(status: &DeviceUpdateStatus) -> String {
    if let Some(pct) = status
        .downloaded_bytes
        .saturating_mul(100)
        .checked_div(status.total_bytes)
    {
        format!(
            "已下载 {} / {}（{}%）",
            format_bytes(status.downloaded_bytes),
            format_bytes(status.total_bytes),
            pct.min(100)
        )
    } else {
        format!("已下载 {}", format_bytes(status.downloaded_bytes))
    }
}

fn parse_launch_options() -> LaunchOptions {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut auto_listen = false;
    let mut port: u16 = 0;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--auto-listen" => auto_listen = true,
            "--port" => {
                if let Some(p) = args.get(idx + 1).and_then(|s| s.parse::<u16>().ok()) {
                    port = p;
                    idx += 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    LaunchOptions { auto_listen, port }
}

fn main() {
    if let Some(code) = updater::maybe_run_cli_mode() {
        std::process::exit(code);
    }
    let launch_opts = parse_launch_options();
    let (event_sink, event_rx) = UiEventSink::new();
    let backend_tx = spawn_backend(event_sink.clone(), launch_opts);
    let app = UnbezelApp::new(backend_tx, event_rx, event_sink);
    if let Err(err) = cpui::run(main_window_options(), app) {
        eprintln!("Unbezel CPUI startup failed: {err}");
    }
}
