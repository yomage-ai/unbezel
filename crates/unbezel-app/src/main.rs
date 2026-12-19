#![recursion_limit = "256"]
#![allow(clippy::unreadable_literal)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod remote_viewer;
mod stage;
mod state;

use std::sync::mpsc as std_mpsc;

use cpui::{
    App, AppControl, Appearance, Bitmap, Color, Options, Rect, Sizing, Style, Theme, Ui, Window,
};
use cpui_desktop::{Tray, TrayEvent, TrayItem, TrayMenu};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use unbezel_proto::PermissionPolicy;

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
    PermissionsSnapshot, QrMatrix, ToastPayload, format_bytes, format_time_hms,
    platform_enum_label, platform_label,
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
const MENU_ID_QUIT: &str = "tray_quit";

const DIALOG_QR: &str = "qr_connect";
const DIALOG_PAIR: &str = "pair_confirm";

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
                let perm_warn = self.snap.permissions.needs_accessibility_prompt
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
        if self.snap.permissions.needs_accessibility_prompt {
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

        // Pending inbound peer approval banner
        if let Some(pending) = self.snap.pending_inbound.first().cloned() {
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
                                "新设备请求接入：{}（{} · {}）· 配对码 {}",
                                pending.device_id,
                                platform_enum_label(pending.platform),
                                pending.remote_addr,
                                pending.fingerprint,
                            ))
                            .text_sm()
                            .font_semibold()
                            .w(Sizing::FILL);
                            ui.row().gap(6).children(|ui| {
                                if ui.button("允许并信任").primary().small().clicked() {
                                    self.send(UiCommand::ApprovePendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                        remember: true,
                                    });
                                }
                                if ui.button("仅本次允许").outline().small().clicked() {
                                    self.send(UiCommand::ApprovePendingInbound {
                                        pending_id: pending.pending_id.clone(),
                                        remember: false,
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
                            if is_trusted {
                                ui.badge("已信任").success();
                            }
                        });
                        ui.text(format!("{} · 配对码 {}", peer.addr, peer.fingerprint))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                    });

                    if is_connected {
                        if ui.button("断开").danger().small().clicked() {
                            self.send(UiCommand::DisconnectPeer {
                                device_id: peer.id.clone(),
                            });
                        }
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

        // Trusted Devices Card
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
                        ui.text("已信任设备记录").font_semibold();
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
                        ui.key(&fp, |ui| {
                            ui.row()
                                .w_fill()
                                .p(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&dev_id).font_semibold();
                                        ui.text(&fp).text_sm().mono().muted();
                                    });
                                    if ui.button("撤销信任").danger().small().clicked() {
                                        self.send(UiCommand::RevokeTrustedPeer {
                                            fingerprint: fp.clone(),
                                        });
                                    }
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
    fn render_dialogs(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.open_qr_dialog) {
            ui.open_dialog(DIALOG_QR);
        }
        if std::mem::take(&mut self.open_pair_dialog) {
            ui.open_dialog(DIALOG_PAIR);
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
    let launch_opts = parse_launch_options();
    let (event_sink, event_rx) = UiEventSink::new();
    let backend_tx = spawn_backend(event_sink.clone(), launch_opts);
    let app = UnbezelApp::new(backend_tx, event_rx, event_sink);
    if let Err(err) = cpui::run(main_window_options(), app) {
        eprintln!("Unbezel CPUI startup failed: {err}");
    }
}
