#![recursion_limit = "256"]
#![allow(clippy::unreadable_literal)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod delivery;
mod desk;
mod remote_viewer;
mod stage;
mod state;
mod table_drag;
mod table_drawer;
mod updater;

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use cpui::{
    App, AppControl, Appearance, Bitmap, Color, IconName, Options, Sizing, Theme, Ui, Window,
};
use cpui_desktop::{Tray, TrayEvent, TrayItem, TrayMenu};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use unbezel_proto::{
    CirclePreset, DeviceMode, DeviceUpdateStatus, Edge, PeerRelation, PermissionPolicy, Platform,
    UpdateStage,
};

use crate::backend::{
    LaunchOptions, TraySnapshot, UiCommand, UiEventSink, UiPushEvent, UiTarget, spawn_backend,
};
use crate::config::{DrawerMode, default_inbox_dir};
use crate::remote_viewer::{
    LiveRefreshRate, RemoteViewerState, build_target_options, render_viewer_window, viewer_window,
    viewer_window_options,
};
use crate::stage::StageDragState;
use crate::state::{
    AppSnapshot, CommandResultInfo, DiscoveredPeerInfo, LogEntryInfo, NetDoctorReport,
    PermissionsSnapshot, ToastPayload, command_outcome_label, format_bytes, format_time_hms,
    mime_types_label, parked_status_label, platform_enum_label, platform_label, relation_label,
};
use crate::table_drawer::{
    CoffeeTableBoardState, TableDrawerState, drawer_edge_to_str, drawer_window,
    drawer_window_options, parse_drawer_edge, render_coffee_table_canvas, render_table_drawer,
};

#[cfg(target_os = "macos")]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/UnbezelTemplate@2x.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/black-32.png");

const MENU_ID_STATUS: &str = "tray_status";
const MENU_ID_SHOW: &str = "tray_show";
const MENU_ID_TABLE_DRAWER: &str = "tray_table_drawer";
const MENU_ID_REMOTE_VIEWER: &str = "tray_remote_viewer";
const MENU_ID_TOGGLE_VISIBILITY: &str = "tray_toggle_visibility";
const MENU_ID_ESCAPE: &str = "tray_escape";
const MENU_ID_STOP_ALL: &str = "tray_stop_all";
const MENU_ID_CHECK_UPDATE: &str = "tray_check_update";
const MENU_ID_QUIT: &str = "tray_quit";

const DIALOG_ADD_DEVICE: &str = "add_device";
const DIALOG_PAIR: &str = "pair_confirm";
const DIALOG_CREATE_CIRCLE: &str = "create_circle";
const DIALOG_UPDATE: &str = "app_update";

cpui::actions! {
    enum ToastNav {
        Desk = "toast-nav-desk",
        Table = "toast-nav-table",
        Share = "toast-nav-share",
        Agent = "toast-nav-agent",
        Security = "toast-nav-security",
        Settings = "toast-nav-settings",
        Permissions = "toast-nav-permissions",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NavTab {
    Desk,
    Table,
    Share,
    Terminal,
    Security,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Crossing,
    Permissions,
    Access,
    Updates,
    Diagnostics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CircleDialogStep {
    Create,
    Invite { circle_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogFilter {
    All,
    Issues,
}

#[derive(Debug, Clone)]
struct PendingPairModal {
    personal: bool,
    peer_id: String,
    platform: String,
    addr: String,
    fingerprint: String,
    remember: bool,
}

#[derive(serde::Deserialize)]
struct SentOffer {
    target: String,
    name: String,
    count: usize,
    ts_ms: u64,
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
    settings_tab: SettingsTab,
    show_table_members: bool,
    selected_peer_id: Option<String>,
    reveal_security_peer: Option<String>,
    stage_drag: StageDragState,
    visibility_choice: String,

    // Dedicated independent Remote Screen Viewer window state
    viewer: RemoteViewerState,

    // Form inputs & transient UI states
    manual_target_input: String,
    device_id_input: String,
    device_id_synced: String,
    owner_label_input: String,
    owner_label_synced: String,
    circle_name_input: String,
    circle_preset_choice: CirclePreset,
    circle_dialog_step: CircleDialogStep,
    table_circle_choice: String,
    table_note_input: String,
    show_table_note: bool,
    table_text_input: String,
    delivery: delivery::Delivery,
    clip_target_choice: Option<UiTarget>,
    clip_text_input: String,
    inbound_review: Option<desk::InboundReview>,
    exec_target_choice: String,
    exec_cmd_input: String,
    exec_cwd_input: String,
    exec_running: bool,
    exec_result: Option<CommandResultInfo>,
    net_doctor_running: bool,
    net_doctor_report: Option<NetDoctorReport>,

    // Granular Permission Policy form (live-synced when backend policy changes)
    policy_draft: PermissionPolicy,
    policy_roots_input: String,
    policy_synced_snapshot: Option<PermissionPolicy>,

    // Logs & pending notifications
    logs: Vec<LogEntryInfo>,
    log_filter: LogFilter,
    pending_toasts: Vec<ToastPayload>,
    recent_offers: Vec<SentOffer>,

    // Modals
    open_add_device_dialog: bool,
    pending_pair: Option<PendingPairModal>,
    open_pair_dialog: bool,
    open_create_circle_dialog: bool,
    open_update_dialog: bool,
    update_manifest_input: String,
    update_manifest_synced: String,

    // Floating Shared Coffee Table drawer window & main spatial board state
    drawer: TableDrawerState,
    drawer_open_edge: Option<Edge>,
    open_drawer_requested: bool,
    close_drawer_requested: bool,
    open_full_table_requested: bool,
    main_table_board: CoffeeTableBoardState,
    table_thumbs: HashMap<String, Vec<Bitmap>>,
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
            settings_tab: SettingsTab::General,
            show_table_members: false,
            selected_peer_id: None,
            reveal_security_peer: None,
            stage_drag: StageDragState::default(),
            visibility_choice: "discoverable".to_owned(),
            viewer: RemoteViewerState::default(),
            manual_target_input: String::new(),
            device_id_input: String::new(),
            device_id_synced: String::new(),
            owner_label_input: String::new(),
            owner_label_synced: String::new(),
            circle_name_input: "我家".to_owned(),
            circle_preset_choice: CirclePreset::Home,
            circle_dialog_step: CircleDialogStep::Create,
            table_circle_choice: String::new(),
            table_note_input: String::new(),
            show_table_note: false,
            table_text_input: String::new(),
            delivery: delivery::Delivery::default(),
            clip_target_choice: None,
            clip_text_input: String::new(),
            inbound_review: None,
            exec_target_choice: String::new(),
            exec_cmd_input: String::new(),
            exec_cwd_input: String::new(),
            exec_running: false,
            exec_result: None,
            net_doctor_running: false,
            net_doctor_report: None,
            policy_draft: PermissionPolicy::default(),
            policy_roots_input: String::new(),
            policy_synced_snapshot: None,
            logs: Vec::new(),
            log_filter: LogFilter::All,
            pending_toasts: Vec::new(),
            recent_offers: Vec::new(),
            open_add_device_dialog: false,
            pending_pair: None,
            open_pair_dialog: false,
            open_create_circle_dialog: false,
            open_update_dialog: false,
            update_manifest_input: String::new(),
            update_manifest_synced: String::new(),
            drawer: TableDrawerState::default(),
            drawer_open_edge: None,
            open_drawer_requested: false,
            close_drawer_requested: false,
            open_full_table_requested: false,
            main_table_board: CoffeeTableBoardState::default(),
            table_thumbs: HashMap::new(),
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
                UiPushEvent::TableDrawerApproach { edge, inside } => {
                    if self.snap.automatic_drawer_edge() == Some(edge) {
                        self.drawer.approach(inside);
                        if inside && self.drawer_open_edge.is_none() {
                            self.drawer.edge = edge;
                            self.open_drawer_requested = true;
                            self.close_drawer_requested = false;
                        }
                    }
                }
                UiPushEvent::TableDrawer { active, edge } => {
                    if self.snap.automatic_drawer_edge() != Some(edge) {
                        continue;
                    }
                    if self.drawer.on_drag_signal(active, edge) {
                        self.open_drawer_requested = true;
                        self.close_drawer_requested = false;
                    }
                }
                UiPushEvent::TableDrawerAtPointer { edge, point } => {
                    if self.snap.automatic_drawer_edge() == Some(edge) {
                        self.drawer.summon_at_pointer(point);
                    }
                }
                UiPushEvent::TableDrawerToggle { edge } => {
                    let edge = parse_drawer_edge(&self.snap.table_drawer_edge).unwrap_or(edge);
                    if self.drawer_open_edge.is_some() && self.drawer.expanded {
                        self.drawer.pinned = false;
                        self.drawer.auto_collapse_at = None;
                        self.drawer.expanded = false;
                    } else {
                        self.drawer
                            .open_expanded_pinned(edge, &self.table_circle_choice);
                        self.open_drawer_requested = true;
                        self.close_drawer_requested = false;
                    }
                }
                UiPushEvent::TableDrawerPeek { circle_id, summary } => {
                    if let Some(edge) = self.snap.automatic_drawer_edge() {
                        self.drawer.edge = edge;
                        self.drawer.on_remote_peek(&circle_id, &summary);
                        self.open_drawer_requested = true;
                        self.close_drawer_requested = false;
                    }
                }
                UiPushEvent::TableThumbnail {
                    key,
                    index,
                    width,
                    height,
                    rgba,
                } => {
                    if let Some(bmp) = Bitmap::from_rgba(width, height, rgba) {
                        if self.table_thumbs.len() >= 64 {
                            self.table_thumbs.retain(|key, _| {
                                self.snap
                                    .shared_table_items
                                    .iter()
                                    .any(|it| format!("{}:{}", it.source, it.id) == *key)
                            });
                        }
                        let slot = self.table_thumbs.entry(key).or_default();
                        if index < slot.len() {
                            slot[index] = bmp;
                        } else {
                            while slot.len() < index {
                                slot.push(bmp.clone());
                            }
                            slot.push(bmp);
                        }
                    }
                }
                UiPushEvent::OpenUpdateDialog => {
                    self.open_update_dialog = true;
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
            "files_offered" => {
                if let Ok(offer) = serde_json::from_value::<SentOffer>(data) {
                    self.recent_offers.insert(0, offer);
                    self.recent_offers.truncate(6);
                }
            }
            "permissions" => {
                if let Ok(perms) = serde_json::from_value::<PermissionsSnapshot>(data) {
                    self.snap.windows_elevated = perms.windows_elevated.clone();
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
            "circle_created" => {
                if let Some(cid) = data.get("circle_id").and_then(Value::as_str) {
                    self.select_table(cid);
                    self.circle_dialog_step = CircleDialogStep::Invite {
                        circle_id: cid.to_owned(),
                    };
                    self.open_create_circle_dialog = true;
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
                if let Some(text) = data.get("text").and_then(Value::as_str)
                    && let Some(target) = data
                        .get("target")
                        .and_then(|v| serde_json::from_value::<UiTarget>(v.clone()).ok())
                    && self.clip_target_choice.as_ref() == Some(&target)
                {
                    text.clone_into(&mut self.clip_text_input);
                }
            }
            "screenshot_error" => {
                let target = data
                    .get("target")
                    .and_then(|v| serde_json::from_value::<UiTarget>(v.clone()).ok());
                let request_id = data.get("request_id").and_then(Value::as_u64).unwrap_or(0);
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("获取远端画面失败")
                    .to_owned();
                self.viewer
                    .on_capture_error(target.as_ref(), request_id, err);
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

        let vis = next.visibility_mode();
        if self.visibility_choice != vis {
            vis.clone_into(&mut self.visibility_choice);
        }

        let table_circle_valid = !self.table_circle_choice.is_empty()
            && next
                .circles
                .iter()
                .any(|c| c.circle_id == self.table_circle_choice);
        if !table_circle_valid {
            self.select_table(next.circles.first().map_or("", |c| c.circle_id.as_str()));
        }

        // Keep unsaved choices until the backend policy itself changes.
        if self.policy_synced_snapshot.as_ref() != Some(&next.permission_policy) {
            self.policy_synced_snapshot = Some(next.permission_policy.clone());
            self.policy_draft = next.permission_policy.clone();
            self.policy_roots_input = next.permission_policy.allowed_file_roots.join(", ");
        }

        if self.logs.is_empty() && !next.recent_logs.is_empty() {
            self.logs.clone_from(&next.recent_logs);
        }

        // A layout selection is deliberate and independent of both focus and file routing.
        if self.selected_peer_id.as_deref().is_some_and(|id| {
            next.screen_peers().next().is_none()
                || (id != next.local_id()
                    && !next.screen_peers().any(|p| p.device.id.as_str() == id))
        }) {
            self.selected_peer_id = None;
        }
        self.stage_drag.retain_connected(&next);

        let clip_valid = match &self.clip_target_choice {
            Some(UiTarget::Local) => true,
            Some(UiTarget::Peer(id)) => next
                .connected_peers
                .iter()
                .any(|p| p.connected && p.device.id.as_str() == id),
            None => false,
        };
        if !clip_valid && self.clip_target_choice.is_some() {
            self.clip_text_input.clear();
            self.clip_target_choice = None;
        }

        let exec_targets = build_exec_target_options(&next);
        if !exec_targets
            .iter()
            .any(|(v, _)| *v == self.exec_target_choice)
        {
            self.exec_target_choice.clear();
            self.exec_cmd_input.clear();
            self.exec_cwd_input.clear();
        }

        self.viewer.sync_target_from_snapshot(&next);
        self.drawer.sync_from_snapshot(&next);
        // Payload counters can be reused after a publisher restarts.
        for old in &self.snap.shared_table_items {
            if !next.shared_table_items.iter().any(|it| {
                it.source == old.source && it.id == old.id && it.created_at_ms == old.created_at_ms
            }) {
                self.table_thumbs
                    .remove(&format!("{}:{}", old.source, old.id));
            }
        }
        self.main_table_board.sync_positions(&next);
        let next_edge = next.automatic_drawer_edge();
        if next_edge != self.snap.automatic_drawer_edge() {
            self.drawer.reset_window();
            self.open_drawer_requested = next_edge.is_some();
            self.close_drawer_requested = next_edge.is_none();
            if let Some(edge) = next_edge {
                self.drawer.edge = edge;
            }
        }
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
        let vis_label = if snap.listening {
            "暂停接收新连接（隐身）"
        } else {
            "恢复局域网可被发现"
        };
        let update_label = if snap.update_in_progress {
            "正在更新 Unbezel…".to_owned()
        } else if let Some(ref ver) = snap.update_available_version {
            if snap.update_fleet_count > 1 {
                format!("{} 台设备有更新", snap.update_fleet_count)
            } else {
                format!("查看版本更新 v{ver}…")
            }
        } else {
            "检查更新…".to_owned()
        };
        let menu = TrayMenu::new()
            .item(TrayItem::new(MENU_ID_STATUS, &snap.status_text).disabled(true))
            .separator()
            .item(TrayItem::new(MENU_ID_SHOW, "打开主窗口"))
            .item(TrayItem::new(MENU_ID_TABLE_DRAWER, "打开茶几小窗"))
            .item(TrayItem::new(MENU_ID_REMOTE_VIEWER, "打开独立实时画面窗口"))
            .item(TrayItem::new(MENU_ID_TOGGLE_VISIBILITY, vis_label))
            .item(TrayItem::new(MENU_ID_ESCAPE, "紧急收回焦点（双击 Esc）"))
            .item(
                TrayItem::new(MENU_ID_STOP_ALL, "断开全部设备").disabled(snap.connected_count == 0),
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
                    MENU_ID_TABLE_DRAWER => {
                        self.open_pinned_table_drawer();
                    }
                    MENU_ID_REMOTE_VIEWER => {
                        self.open_viewer_requested = true;
                    }
                    MENU_ID_TOGGLE_VISIBILITY => {
                        let next_mode = if self.tray_snapshot.listening {
                            "hidden"
                        } else {
                            "discoverable"
                        };
                        self.send(UiCommand::SetVisibility {
                            mode: next_mode.to_owned(),
                        });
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

    fn open_remote_viewer(&mut self, id: &str) {
        self.viewer.select_target(UiTarget::Peer(id.to_owned()));
        self.open_viewer_requested = true;
        if let Some(cmd) = self.viewer.request_capture(None) {
            self.send(cmd);
        }
    }

    fn select_table(&mut self, id: &str) {
        if self.table_circle_choice != id {
            self.show_table_note = false;
            self.table_note_input.clear();
            self.table_text_input.clear();
            self.show_table_members = false;
            id.clone_into(&mut self.table_circle_choice);
        }
    }

    fn open_create_circle_wizard(&mut self) {
        self.circle_dialog_step = CircleDialogStep::Create;
        self.circle_preset_choice = CirclePreset::Home;
        "我家".clone_into(&mut self.circle_name_input);
        self.open_create_circle_dialog = true;
    }

    fn open_invite_circle_modal(&mut self, circle_id: String) {
        self.circle_dialog_step = CircleDialogStep::Invite { circle_id };
        self.open_create_circle_dialog = true;
    }

    fn open_pinned_table_drawer(&mut self) {
        let edge = parse_drawer_edge(&self.snap.table_drawer_edge).unwrap_or(Edge::Top);
        self.drawer
            .open_expanded_pinned(edge, &self.table_circle_choice);
        self.open_drawer_requested = true;
        self.close_drawer_requested = false;
    }

    fn handle_toast_navigation(&mut self, ui: &Ui<'_>) {
        if ui.action(ToastNav::Desk) {
            self.active_tab = NavTab::Desk;
        } else if ui.action(ToastNav::Table) {
            self.active_tab = NavTab::Table;
        } else if ui.action(ToastNav::Share) {
            self.active_tab = NavTab::Share;
        } else if ui.action(ToastNav::Agent) {
            self.active_tab = NavTab::Terminal;
        } else if ui.action(ToastNav::Security) {
            self.active_tab = NavTab::Security;
        } else if ui.action(ToastNav::Settings) {
            self.active_tab = NavTab::Settings;
            self.settings_tab = SettingsTab::General;
        } else if ui.action(ToastNav::Permissions) {
            self.active_tab = NavTab::Settings;
            self.settings_tab = SettingsTab::Permissions;
        }
    }

    fn flush_toasts(&mut self, ui: &mut Ui<'_>) {
        for item in self.pending_toasts.drain(..) {
            let mut toast = ui.toast(&item.title);
            if !item.message.is_empty() {
                toast = toast.description(&item.message);
            }
            if let Some(ref tab) = item.action_tab {
                let (label, action) = match tab.as_str() {
                    "desk" => ("去设备页", ToastNav::Desk),
                    "table" | "share_table" => ("去共享茶几", ToastNav::Table),
                    "share" => ("去查看", ToastNav::Share),
                    "agent" => ("查看终端", ToastNav::Agent),
                    "security" => ("查看设备权限", ToastNav::Security),
                    "perms" => ("查看权限", ToastNav::Permissions),
                    "settings" => ("去设置", ToastNav::Settings),
                    _ => ("去查看", ToastNav::Desk),
                };
                toast = toast.action(label, action);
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

    fn active_circle_name(&self) -> String {
        self.snap
            .circles
            .iter()
            .find(|c| c.circle_id == self.table_circle_choice)
            .map_or_else(|| "共享茶几".to_owned(), |c| c.name.clone())
    }

    #[allow(clippy::too_many_lines)]
    fn render_main_window(&mut self, ui: &mut Ui<'_>) {
        self.handle_toast_navigation(ui);
        self.flush_toasts(ui);

        let hover_message = self.handle_drops(ui);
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
                    .bg(theme.surface)
                    .children(|ui| {
                        self.render_topbar(ui, hover_message.as_deref());
                        self.render_global_banners(ui);

                        ui.key(self.active_tab, |ui| {
                            let mut reveal_stage = false;
                            let ((), body) = ui
                                .scroll()
                                .w_fill()
                                .h(Sizing::FILL)
                                .children_with_response(|ui| {
                                    ui.column().w_fill().px(26).pt(14).pb(24).gap(18).children(
                                        |ui| match self.active_tab {
                                            NavTab::Desk => reveal_stage = self.render_tab_desk(ui),
                                            NavTab::Table => self.render_shared_table_card(ui),
                                            NavTab::Share => self.render_tab_share(ui),
                                            NavTab::Terminal => self.render_agent_shell_card(ui),
                                            NavTab::Security => self.render_tab_security(ui),
                                            NavTab::Settings => self.render_tab_settings(ui),
                                        },
                                    );
                                });
                            self.delivery.set_viewport(body.rect());
                            if reveal_stage {
                                ui.set_scroll_offset(&body, 0);
                            }
                        });
                    });
            });

        self.render_dialogs(ui);
    }

    fn render_sidebar(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w(210)
            .h_fill()
            .px(14)
            .py(16)
            .gap(10)
            .bg(theme.background)
            .children(|ui| {
                ui.row().px(8).pb(12).children(|ui| {
                    ui.image(wordmark()).size(124, 40);
                });
                self.render_navigation(ui);
                ui.spacer();
                ui.column().w_fill().px(3).gap(8).children(|ui| {
                    ui.row().w_fill().items_center().gap(7).children(|ui| {
                        ui.icon(IconName::Laptop)
                            .size(17)
                            .text_color(theme.muted_foreground);
                        ui.text(self.snap.local_id())
                            .w(Sizing::FILL)
                            .font_semibold()
                            .truncate();
                    });
                    let vis_opts = [
                        ("discoverable".to_owned(), "可被附近设备发现".to_owned()),
                        ("trusted_only".to_owned(), "仅允许已配对设备".to_owned()),
                        ("hidden".to_owned(), "暂不接收新连接".to_owned()),
                    ];
                    if ui
                        .select(&mut self.visibility_choice, &vis_opts)
                        .small()
                        .w_fill()
                        .changed()
                    {
                        self.send(UiCommand::SetVisibility {
                            mode: self.visibility_choice.clone(),
                        });
                    }
                    ui.row().w_fill().items_center().gap(4).children(|ui| {
                        let fp = &self.snap.fingerprint;
                        ui.text(if fp.is_empty() {
                            "等待生成配对码"
                        } else {
                            fp
                        })
                        .text_sm()
                        .mono()
                        .truncate()
                        .w(Sizing::FILL)
                        .tooltip(format!("本机配对码 {fp}"));
                        if ui
                            .button("复制配对码")
                            .icon(IconName::Copy)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(fp.is_empty())
                            .tooltip("复制本机配对码")
                            .clicked()
                        {
                            ui.copy_text(fp);
                            ui.toast("已复制本机配对码").success();
                        }
                    });
                });
                ui.separator();
                self.render_sidebar_update_footer(ui);
            });
    }

    fn render_navigation(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let items = [
            (
                NavTab::Desk,
                "设备",
                IconName::Monitor,
                self.snap
                    .connected_peers
                    .iter()
                    .filter(|p| p.connected)
                    .count(),
            ),
            (
                NavTab::Table,
                "共享茶几",
                IconName::Coffee,
                self.snap.pending_circle_invites.len(),
            ),
            (
                NavTab::Share,
                "传输记录",
                IconName::Inbox,
                self.snap.parked_shelf.len(),
            ),
            (
                NavTab::Settings,
                "设置",
                IconName::Settings,
                usize::from(
                    self.snap.permissions.needs_accessibility_prompt
                        && !self.snap.permissions.accessibility,
                ),
            ),
        ];
        ui.column().w_fill().gap(5).children(|ui| {
            for (tab, label, icon, count) in items {
                if tab == NavTab::Share {
                    ui.separator();
                }
                let mut current = match self.active_tab {
                    NavTab::Terminal | NavTab::Security => NavTab::Desk,
                    tab => tab,
                };
                let selected = current == tab;
                let ink = if selected {
                    brand_ink(&theme)
                } else {
                    theme.foreground
                };
                ui.with_theme(
                    Theme {
                        foreground: ink,
                        muted_foreground: if selected {
                            ink
                        } else {
                            theme.muted_foreground
                        },
                        muted: brand_wash(&theme),
                        row_height: 40.0,
                        radius_sm: 9.0,
                        font_size: 14.0,
                        ..theme
                    },
                    |ui| {
                        let item = ui.sidebar_item(&mut current, tab, label).icon(icon);
                        let item = if count > 0 {
                            item.badge(if tab == NavTab::Settings {
                                "!".to_owned()
                            } else {
                                count.to_string()
                            })
                        } else {
                            item
                        };
                        let response = item.response();
                        if response.changed() || response.clicked() {
                            self.active_tab = tab;
                        }
                    },
                );
            }
        });
    }

    fn render_topbar(&mut self, ui: &mut Ui<'_>, drop_hint: Option<&str>) {
        let title = match self.active_tab {
            NavTab::Desk => "设备",
            NavTab::Table => "共享茶几",
            NavTab::Share => "传输记录",
            NavTab::Terminal => "终端",
            NavTab::Security => "设备权限",
            NavTab::Settings => "设置",
        };
        ui.row()
            .w_fill()
            .px(26)
            .pt(22)
            .pb(4)
            .gap(8)
            .items_center()
            .children(|ui| {
                if let Some(hint) = drop_hint {
                    ui.row().w_fill().h(36).items_center().children(|ui| {
                        ui.text(hint)
                            .w_fill()
                            .font_semibold()
                            .truncate()
                            .tooltip(hint);
                    });
                    return;
                }
                if matches!(self.active_tab, NavTab::Security | NavTab::Terminal)
                    && ui.button("返回设备").ghost().small().clicked()
                {
                    self.active_tab = NavTab::Desk;
                }
                ui.text(title).text_size(23).font_bold();
                ui.spacer();
                match self.active_tab {
                    NavTab::Desk => {
                        if self.remote_focus_active()
                            && ui
                                .button("收回键鼠   Esc × 2")
                                .icon(IconName::Keyboard)
                                .primary()
                                .tooltip(format!(
                                    "键鼠在「{}」，连按两次 Esc 收回",
                                    self.snap.active_focus
                                ))
                                .clicked()
                        {
                            self.send(UiCommand::EmergencyEscape);
                        }
                        if ui.button("设备权限").ghost().small().clicked() {
                            self.active_tab = NavTab::Security;
                            self.reveal_security_peer = None;
                        }
                        if ui
                            .button("添加设备")
                            .icon(IconName::Plus)
                            .outline()
                            .clicked()
                        {
                            self.open_add_device_dialog = true;
                        }
                    }
                    NavTab::Share => {
                        if ui
                            .button("收件箱")
                            .icon(IconName::Inbox)
                            .outline()
                            .clicked()
                        {
                            self.send(UiCommand::OpenInbox);
                        }
                    }
                    NavTab::Table if !self.snap.circles.is_empty() => {
                        if ui.button("新建茶几").icon(IconName::Plus).ghost().clicked() {
                            self.open_create_circle_wizard();
                        }
                        if ui
                            .button("打开小窗")
                            .icon(IconName::WindowRestore)
                            .outline()
                            .clicked()
                        {
                            self.open_pinned_table_drawer();
                        }
                    }
                    NavTab::Security => {
                        if ui.button("本机远程访问").outline().clicked() {
                            self.settings_tab = SettingsTab::Access;
                            self.active_tab = NavTab::Settings;
                        }
                    }
                    NavTab::Settings => self.render_settings_actions(ui),
                    NavTab::Terminal | NavTab::Table => {}
                }
            });
    }

    fn render_settings_actions(&mut self, ui: &mut Ui<'_>) {
        match self.settings_tab {
            SettingsTab::Permissions => {
                if ui.button("刷新权限").outline().clicked() {
                    self.send(UiCommand::RefreshPermissions);
                }
            }
            SettingsTab::Diagnostics => {
                let label = if self.net_doctor_running {
                    "检测中…"
                } else {
                    "运行网络自检"
                };
                if ui
                    .button(label)
                    .primary()
                    .disabled(self.net_doctor_running)
                    .clicked()
                {
                    self.net_doctor_running = true;
                    self.send(UiCommand::RunNetDoctor);
                }
            }
            SettingsTab::Access => {
                if ui.button("终端与 SSH 主机").outline().clicked() {
                    self.active_tab = NavTab::Terminal;
                }
            }
            SettingsTab::General | SettingsTab::Crossing | SettingsTab::Updates => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_global_banners(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        // macOS Accessibility prompt banner
        if self.snap.permissions.needs_accessibility_prompt && !self.snap.permissions.accessibility
        {
            ui.row().w_fill().px(20).pt(10).children(|ui| {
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
                        ui.text("开启「辅助功能」权限，即可发现设备并跨屏使用键鼠。")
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

        // Protocol version mismatch banner
        if self.active_tab == NavTab::Desk
            && let Some(mismatch) = self.snap.version_mismatches.first().cloned()
        {
            ui.row().w_fill().px(20).pt(10).children(|ui| {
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
                            if ui.button("查看更新").primary().small().clicked() {
                                self.open_update_dialog = true;
                                self.send(UiCommand::CheckForUpdates {
                                    manual: true,
                                    include_peers: true,
                                });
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

        // Pending incoming LAN Shared Circle invitation banner
        if let Some(inv) = self.snap.pending_circle_invites.first().cloned() {
            let owner_text = if inv.inviter_owner.trim().is_empty() {
                inv.inviter_device_id.clone()
            } else {
                format!("{}（{}）", inv.inviter_owner, inv.inviter_device_id)
            };
            let mut respond_cmd: Option<UiCommand> = None;

            ui.row().w_fill().px(20).pt(10).children(|ui| {
                ui.column()
                    .w_fill()
                    .p(12)
                    .gap(8)
                    .rounded(10)
                    .bg(brand_wash(&theme))
                    .border(1, theme.accent.alpha(0.42))
                    .children(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.icon(IconName::Users)
                                .size(18)
                                .text_color(brand_ink(&theme));
                            ui.text(format!("邀请你加入「{}」", inv.circle_name))
                                .w_fill()
                                .text_sm()
                                .font_bold()
                                .truncate()
                                .tooltip(&inv.circle_name);
                            if inv.preset == CirclePreset::Guest {
                                ui.badge("临时 · 24 小时").primary();
                            }
                        });
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            ui.text(&owner_text)
                                .text_sm()
                                .muted()
                                .w_fill()
                                .truncate()
                                .tooltip(format!("{owner_text} · {}", inv.remote_addr));
                            ui.text(format!("核对配对码  {}", inv.inviter_fingerprint))
                                .text_sm()
                                .mono();
                        });
                        ui.text("你的设备都能访问这张茶几。加入不会新增键鼠或剪贴板权限。")
                            .text_sm()
                            .muted();
                        ui.row().gap(8).children(|ui| {
                            if ui.button("加入茶几").primary().small().clicked() {
                                respond_cmd = Some(UiCommand::RespondCircleInvite {
                                    pending_invite_id: inv.pending_invite_id.clone(),
                                    accept: true,
                                    as_shared_device: false,
                                });
                            }
                            if ui.button("拒绝").danger().small().clicked() {
                                respond_cmd = Some(UiCommand::RespondCircleInvite {
                                    pending_invite_id: inv.pending_invite_id.clone(),
                                    accept: false,
                                    as_shared_device: false,
                                });
                            }
                        });
                    });
            });

            if let Some(cmd) = respond_cmd {
                self.send(cmd);
            }
        }

        self.render_inbound_request(ui);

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
                                "公共设备模式：当前正由「{label}」（{holder}）操控本机键鼠（剪贴板已隔离）"
                            ))
                            .text_sm()
                            .font_semibold();
                            if ui.button("立即收回控制权").outline().small().clicked() {
                                self.send(UiCommand::ReleaseControlLease);
                            }
                        });
                });
        }

        // On the desk the fixed header owns the emergency action.
        if self.active_tab != NavTab::Desk && self.remote_focus_active() {
            ui.row().w_fill().px(20).pt(10).children(|ui| {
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
                        .w_fill()
                        .text_sm()
                        .font_semibold()
                        .truncate()
                        .tooltip(&self.snap.active_focus);
                        if ui.button("收回键鼠   Esc × 2").outline().small().clicked() {
                            self.send(UiCommand::EmergencyEscape);
                        }
                    });
            });
        }
    }

    fn open_device_access(&mut self, id: &str) {
        self.reveal_security_peer = Some(id.to_owned());
        let target = UiTarget::Peer(id.to_owned());
        if self.clip_target_choice.as_ref() != Some(&target) {
            self.clip_text_input.clear();
            self.clip_target_choice = Some(target);
        }
        self.active_tab = NavTab::Security;
    }

    fn review_pair(&mut self, peer: &DiscoveredPeerInfo, personal: bool) {
        self.pending_pair = Some(PendingPairModal {
            personal,
            peer_id: peer.id.clone(),
            platform: platform_label(&peer.platform).to_owned(),
            addr: peer.addr.clone(),
            fingerprint: peer.fingerprint.clone(),
            remember: true,
        });
        self.open_pair_dialog = true;
    }

    fn render_device_menu(&mut self, ui: &mut Ui<'_>, id: &str, relation: PeerRelation) -> bool {
        let more = ui
            .button("更多操作")
            .icon(IconName::More)
            .icon_only()
            .ghost()
            .small()
            .tooltip("更多操作")
            .response();
        ui.dropdown_menu(&more)
            .children(|ui| {
                let personal = self.snap.personal_fingerprint(id).is_some();
                if !personal {
                    if relation == PeerRelation::Personal
                        && let Some(peer) = self
                            .snap
                            .discovered_peers
                            .iter()
                            .find(|d| {
                                d.id == id
                                    && self.snap.connected_peers.iter().any(|p| {
                                        p.device.id.as_str() == id
                                            && p.fingerprint.eq_ignore_ascii_case(&d.fingerprint)
                                    })
                            })
                            .cloned()
                        && ui.menu_item("加入我的设备").clicked()
                    {
                        self.review_pair(&peer, true);
                    }
                    if ui.menu_item("设备权限").clicked() {
                        self.open_device_access(id);
                    }
                }
                if ui.menu_item("打开终端").clicked() {
                    if !self.exec_running && self.exec_target_choice != id {
                        self.exec_cmd_input.clear();
                        self.exec_cwd_input.clear();
                        id.clone_into(&mut self.exec_target_choice);
                    }
                    self.active_tab = NavTab::Terminal;
                }
                if self.snap.screen_peers().any(|p| p.device.id.as_str() == id) {
                    if relation != PeerRelation::CircleMember
                        && ui.menu_item("切换键鼠焦点").clicked()
                    {
                        self.send(UiCommand::FocusDevice {
                            device_id: id.to_owned(),
                        });
                    }
                    ui.menu_separator();
                    for (edge, label) in [
                        ("left", "左侧"),
                        ("right", "右侧"),
                        ("top", "上方"),
                        ("bottom", "下方"),
                    ] {
                        if ui.menu_item(format!("移至本机{label}")).clicked()
                            && let Some(generation) = self.snap.screen_generation(id)
                        {
                            self.send(UiCommand::PlacePeerRelative {
                                generation,
                                device_id: id.to_owned(),
                                edge: edge.to_owned(),
                            });
                        }
                    }
                } else if ui.menu_item("看画面").clicked() {
                    self.open_remote_viewer(id);
                }
                ui.menu_separator();
                if ui
                    .menu_item(if personal {
                        "暂停连接"
                    } else {
                        "断开连接"
                    })
                    .danger()
                    .clicked()
                {
                    self.send(UiCommand::DisconnectPeer {
                        device_id: id.to_owned(),
                    });
                }
            })
            .is_some()
    }

    #[allow(clippy::too_many_lines)]
    fn render_discovered_peer_row(&mut self, ui: &mut Ui<'_>, peer: &DiscoveredPeerInfo) {
        let theme = ui.theme();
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
                .p(14)
                .gap(12)
                .bg(theme.background)
                .rounded(12)
                .items_center()
                .children(|ui| {
                    let icon = match peer.platform.to_ascii_lowercase().as_str() {
                        "android" | "ios" => IconName::Smartphone,
                        "macos" => IconName::Laptop,
                        _ => IconName::Monitor,
                    };
                    ui.icon(icon).size(26).text_color(brand_ink(&theme));
                    ui.column().gap(4).w(Sizing::FILL).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            discovered_device_label(ui, peer);
                            if version_incompatible {
                                if peer_proto < local_proto {
                                    ui.badge("对方版本过旧").danger();
                                } else {
                                    ui.badge("需升级本机").danger();
                                }
                            } else if let Some(prof) = self
                                .snap
                                .peer_profiles
                                .get(&peer.fingerprint.to_ascii_uppercase())
                            {
                                ui.badge(relation_label(prof.relation)).success();
                            } else if is_trusted {
                                ui.badge("已配对").success();
                            }
                        });
                        if version_incompatible {
                            let hint = if peer_proto < local_proto {
                                format!("请先升级「{}」上的 Unbezel 后再连接", peer.id)
                            } else {
                                "请先升级本机 Unbezel 后再连接".to_owned()
                            };
                            ui.text(hint).text_sm().text_color(theme.danger).truncate();
                        }
                    });

                    if version_incompatible {
                        let _ = ui.button("版本不兼容").outline().small().disabled(true);
                    } else {
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui
                                .button("加入我的设备")
                                .primary()
                                .disabled(peer.fingerprint.is_empty() || self.snap.personal_blocked)
                                .clicked()
                            {
                                self.review_pair(peer, true);
                            }
                            if ui
                                .button("连接")
                                .outline()
                                .tooltip("使用旧版配对方式连接")
                                .clicked()
                            {
                                if is_trusted {
                                    self.send(UiCommand::ConnectPeer {
                                        target: peer.addr.clone(),
                                        expected_fingerprint: Some(peer.fingerprint.clone()),
                                        remember_trust: true,
                                    });
                                } else {
                                    self.review_pair(peer, false);
                                }
                            }
                        });
                    }
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_share(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        if !self.recent_offers.is_empty() {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("最近发送").text_size(16).font_semibold();
                for offer in &self.recent_offers {
                    ui.row().w_fill().items_center().gap(12).children(|ui| {
                        ui.icon(IconName::File)
                            .size(18)
                            .text_color(brand_ink(&theme));
                        let summary = if offer.count > 1 {
                            format!("{} 等 {} 个文件", offer.name, offer.count)
                        } else {
                            offer.name.clone()
                        };
                        ui.text(summary).w(Sizing::FILL).truncate();
                        ui.text(format!("已通知 {}", offer.target))
                            .text_sm()
                            .muted()
                            .truncate();
                        ui.text(format_time_hms(offer.ts_ms)).text_sm().muted();
                    });
                }
            });
        }
        self.render_incoming_files(ui);
    }

    fn render_clipboard(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.separator();
        ui.column().w_fill().gap(8).children(|ui| {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.icon(IconName::Clipboard)
                    .size(18)
                    .text_color(brand_ink(&theme));
                ui.text("跨设备剪贴板").text_size(16).font_semibold();
            });
            if let Some(offer) = &self.snap.last_offer {
                ui.text(format!(
                    "最近来自 {} · {} · {}",
                    offer.source,
                    mime_types_label(&offer.mime_types),
                    format_bytes(offer.total_bytes)
                ))
                .muted()
                .text_sm()
                .truncate();
            } else {
                ui.text("在「我的设备」间复制和粘贴文本或图片。加入茶几不会自动共享个人剪贴板。")
                    .text_sm()
                    .muted();
            }
            ui.collapsible("手动同步与读写").children(|ui| {
                ui.row().gap(8).children(|ui| {
                    if ui
                        .button("手动拉取远端剪贴板")
                        .outline()
                        .small()
                        .disabled(self.snap.connected_peers.is_empty())
                        .clicked()
                    {
                        self.send(UiCommand::PasteRemoteClipboard);
                    }
                    if ui
                        .button("立即推送本机剪贴板")
                        .ghost()
                        .small()
                        .disabled(self.snap.connected_peers.is_empty())
                        .clicked()
                    {
                        self.send(UiCommand::PublishLocalClipboard);
                    }
                });

                ui.text("按设备读写文本").text_sm().muted();
                let mut targets = build_target_options(&self.snap);
                targets.insert(0, (None, "请选择设备".into()));
                ui.row()
                    .w_fill()
                    .pt(6)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        if ui
                            .select(&mut self.clip_target_choice, &targets)
                            .small()
                            .w(130)
                            .changed()
                        {
                            self.clip_text_input.clear();
                        }
                        ui.text_input(&mut self.clip_text_input)
                            .placeholder("输入或读取目标设备的文本剪贴板")
                            .w(Sizing::FILL)
                            .small();
                        if ui
                            .button("写入")
                            .outline()
                            .small()
                            .disabled(self.clip_target_choice.is_none())
                            .clicked()
                            && let Some(target) = self.clip_target_choice.clone()
                        {
                            self.send(UiCommand::ClipboardWrite {
                                target,
                                text: self.clip_text_input.clone(),
                            });
                        }
                        if ui
                            .button("读取")
                            .outline()
                            .small()
                            .disabled(self.clip_target_choice.is_none())
                            .clicked()
                            && let Some(target) = self.clip_target_choice.clone()
                        {
                            self.send(UiCommand::ClipboardRead { target });
                        }
                    });
            });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_incoming_files(&mut self, ui: &mut Ui<'_>) {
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
                            ui.text("待接收文件").text_size(16).font_semibold();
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
                                            format!(
                                                "{} 等 {} 个文件",
                                                item.files[0],
                                                item.files.len()
                                            )
                                        };
                                        ui.text(summary).font_semibold().truncate();
                                        let meta = if let Some(ref err) = item.error {
                                            format!(
                                                "来自 {} · {} · 失败：{err}",
                                                item.source,
                                                format_bytes(item.total_bytes)
                                            )
                                        } else {
                                            format!(
                                                "来自 {} · {} · {}",
                                                item.source,
                                                format_bytes(item.total_bytes),
                                                parked_status_label(&item.status)
                                            )
                                        };
                                        ui.text(meta).text_sm().muted();
                                        if item.status == "receiving" {
                                            let total = item.files.len();
                                            let left = item.remaining_files.len();
                                            let done = total.saturating_sub(left);
                                            if total > 1 && left <= total {
                                                ui.text(format!(
                                                    "已接收 {done} / {total} · 剩余 {left} 个文件"
                                                ))
                                                .text_sm()
                                                .muted();
                                                ui.progress(done as f64 / total as f64).w_fill();
                                            } else {
                                                ui.progress(None).w_fill();
                                            }
                                        }
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        let busy = item.status == "receiving";
                                        if ui
                                            .button(if busy {
                                                "接收中…"
                                            } else {
                                                "立即接收"
                                            })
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
                    .gap(8)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("已接收文件").text_size(16).font_semibold();
                            ui.text(format!("保存位置：{}", self.snap.inbox_dir))
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui.button("更改目录").ghost().small().clicked() {
                                self.send(UiCommand::PickInboxDir);
                            }
                        });
                    });

                if shelf_files.is_empty() {
                    ui.text("还没有接收记录。文件接收后会自动校验并保存。")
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
                                        ui.text(&file.relative_path).font_semibold().truncate();
                                        let speed = if file.elapsed_ms > 0 && file.bytes > 0 {
                                            let rate =
                                                file.bytes.saturating_mul(1000) / file.elapsed_ms;
                                            format!(" · 平均 {}/s", format_bytes(rate))
                                        } else {
                                            String::new()
                                        };
                                        ui.text(format!(
                                            "{}{} · {} · 已校验",
                                            format_bytes(file.bytes),
                                            speed,
                                            format_time_hms(file.ts_ms)
                                        ))
                                        .text_sm()
                                        .muted();
                                    });
                                    if ui.button("在文件夹中显示").outline().small().clicked()
                                    {
                                        self.send(UiCommand::RevealFile { id: file.id });
                                    }
                                });
                        });
                    }
                }
            });
    }

    fn table_note(&self) -> Option<String> {
        let note = self.table_note_input.trim();
        (!note.is_empty()).then(|| note.to_owned())
    }

    fn clear_table_positions(&mut self, circle_id: String) {
        self.main_table_board.clear_optimistic_positions();
        self.drawer.board.clear_optimistic_positions();
        self.send(UiCommand::ClearTableItemPositions { circle_id });
    }

    fn render_table_toolbar(&mut self, ui: &mut Ui<'_>) {
        let opts: Vec<_> = self
            .snap
            .circles
            .iter()
            .map(|c| (c.circle_id.clone(), c.name.clone()))
            .collect();
        let can_invite = self.snap.circles.iter().any(|c| {
            c.circle_id == self.table_circle_choice && c.can_invite()
        });
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            if opts.len() == 1 {
                ui.text(&opts[0].1)
                    .w(164)
                    .font_semibold()
                    .truncate()
                    .tooltip(&opts[0].1);
            } else {
                let mut selected = self.table_circle_choice.clone();
                if ui.select(&mut selected, &opts).w(164).changed() {
                    self.select_table(&selected);
                }
            }
            if ui
                .button(if self.show_table_members {
                    "收起成员"
                } else {
                    "成员"
                })
                .icon(IconName::Users)
                .ghost()
                .small()
                .clicked()
            {
                self.show_table_members = !self.show_table_members;
            }
            if can_invite && ui
                .button("邀请")
                .icon(IconName::UserPlus)
                .ghost()
                .small()
                .clicked()
            {
                self.open_invite_circle_modal(self.table_circle_choice.clone());
            }
            ui.spacer();
            let files = ui
                .button("放文件")
                .icon(IconName::Upload)
                .primary()
                .clicked();
            let mut folder = false;
            let more = ui
                .button("更多操作")
                .icon(IconName::More)
                .icon_only()
                .ghost()
                .tooltip("更多操作")
                .response();
            ui.dropdown_menu(&more).children(|ui| {
                folder = ui.menu_item("放文件夹").clicked();
                if ui
                    .menu_item(if self.show_table_note {
                        "移除备注"
                    } else {
                        "添加备注"
                    })
                    .clicked()
                {
                    self.show_table_note = !self.show_table_note;
                    self.table_note_input.clear();
                }
                if self
                    .snap
                    .shared_table_items
                    .iter()
                    .any(|it| it.circle_id == self.table_circle_choice)
                    && ui.menu_item("整理布局（所有成员可见）").clicked()
                {
                    self.clear_table_positions(self.table_circle_choice.clone());
                }
            });
            if files || folder {
                self.send(UiCommand::PickTableFiles {
                    circle_id: self.table_circle_choice.clone(),
                    note: self.table_note(),
                    pick_folder: folder,
                });
            }
        });
    }

    fn render_table_members(&self, ui: &mut Ui<'_>) -> f32 {
        let Some(circle) = self
            .snap
            .circles
            .iter()
            .find(|c| c.circle_id == self.table_circle_choice)
        else {
            return 0.;
        };
        let profiles: Vec<_> = self
            .snap
            .peer_profiles
            .values()
            .filter(|p| p.policy.shares_circle(&circle.circle_id))
            .collect();
        let separate: Vec<_> = profiles
            .iter()
            .filter(|p| {
                p.relation != PeerRelation::Personal
                    && !circle
                        .member_spaces
                        .iter()
                        .any(|m| m.space_fp.eq_ignore_ascii_case(&p.space_fp))
            })
            .collect();
        let mut audience = vec!["我的设备".to_owned()];
        audience.extend(circle.parties.iter().map(|member| member.label.clone()));
        for member in &circle.member_spaces {
            audience.push(member_name(member, &profiles).to_owned());
        }
        audience.extend(separate.iter().map(|p| p.device_id.clone()));
        let scope = if circle.party.is_some() {
            "可见范围"
        } else {
            "旧版茶几 · 可见范围"
        };
        let summary = format!("{scope}  ·  {}", audience.join("、"));
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.text(&summary)
                .w_fill()
                .muted()
                .text_sm()
                .truncate()
                .tooltip(&summary);
            if let Some(expires) = circle.expires_at_ms {
                ui.text(format!("{} 自动关闭", format_time_hms(expires)))
                    .text_sm()
                    .muted();
            }
        });
        if !self.show_table_members {
            return 0.;
        }
        let background = ui.theme().background;
        let ((), panel) = ui
            .column()
            .w_fill()
            .gap(6)
            .p(12)
            .rounded(10)
            .bg(background)
            .children_with_response(|ui| {
                ui.key(&circle.circle_id, |ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("我的设备").font_semibold();
                        ui.spacer();
                        if confirm_removal(
                            ui,
                            if circle.manages() { "解散" } else { "退出" },
                            &circle.circle_id,
                            &circle.name,
                            if circle.manages() {
                                "所有成员的设备都将失去访问权，已下载的文件保留。"
                            } else {
                                "你的所有个人设备都将失去访问权，已下载的文件保留。"
                            },
                        ) {
                            self.send(UiCommand::LeaveCircle {
                                circle_id: circle.circle_id.clone(),
                            });
                        }
                    });
                    for member in &circle.parties {
                        self.render_table_party(ui, circle, member);
                    }
                    for member in &circle.member_spaces {
                        self.render_table_member(ui, circle, member, &profiles);
                    }
                    for p in separate {
                        ui.row().w_fill().items_center().gap(8).children(|ui| {
                            ui.text(&p.device_id)
                                .w_fill()
                                .truncate()
                                .tooltip(&p.device_id);
                            ui.text("单独授权 · 在设备权限中管理").text_sm().muted();
                        });
                    }
                });
            });
        panel.rect().h + 14.
    }

    fn render_table_party(
        &self,
        ui: &mut Ui<'_>,
        circle: &state::CircleInfo,
        member: &state::TableParty,
    ) {
        ui.key(&member.id, |ui| {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.text(&member.label)
                    .w_fill()
                    .font_semibold()
                    .truncate()
                    .tooltip(&member.label);
                if circle.manages()
                    && confirm_removal(
                        ui,
                        "移出",
                        &format!("{}:{}", circle.circle_id, member.id),
                        &member.label,
                        "该成员的所有个人设备都将失去访问权，已下载的文件保留。",
                    )
                {
                    self.send(UiCommand::RemoveTableParty {
                        circle_id: circle.circle_id.clone(),
                        party: member.id.clone(),
                    });
                }
            });
        });
    }

    fn render_table_member(
        &self,
        ui: &mut Ui<'_>,
        circle: &state::CircleInfo,
        member: &unbezel_proto::AuthorizedSpace,
        profiles: &[&state::PeerProfileInfo],
    ) {
        let name = member_name(member, profiles);
        let devices: Vec<_> = profiles
            .iter()
            .filter(|p| p.space_fp.eq_ignore_ascii_case(&member.space_fp))
            .map(|p| p.device_id.as_str())
            .collect();
        ui.key(&member.space_pubkey_b64, |ui| {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.text(name)
                    .w_fill()
                    .font_semibold()
                    .truncate()
                    .tooltip(format!("{name} · {}", member.space_fp));
                if !devices.is_empty() {
                    ui.text(format!("{} 台设备", devices.len()))
                        .text_sm()
                        .muted()
                        .tooltip(devices.join("、"));
                }
                if confirm_removal(
                    ui,
                    "移出",
                    &format!("{}:{}", circle.circle_id, member.space_fp),
                    name,
                    &format!("该成员的所有个人设备将失去「{}」的访问权限。", circle.name),
                ) {
                    self.send(UiCommand::RemoveCircleMemberSpace {
                        circle_id: circle.circle_id.clone(),
                        space_pubkey_b64: member.space_pubkey_b64.clone(),
                    });
                }
            });
        });
    }

    fn render_table_composer(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let submitted = ui
                .text_input(&mut self.table_text_input)
                .placeholder("写便签或粘贴链接，按 Enter 放到茶几")
                .w(Sizing::FILL)
                .response()
                .submitted();
            if self.show_table_note {
                ui.text_input(&mut self.table_note_input)
                    .placeholder("附加备注")
                    .tooltip("备注会随文件、文件夹或便签一起分享")
                    .w(158);
            }
            let empty = self.table_text_input.trim().is_empty();
            let clicked = ui
                .button("放便签")
                .icon(IconName::Send)
                .outline()
                .disabled(empty)
                .clicked();
            if (submitted || clicked) && !empty {
                self.send(UiCommand::PublishTableText {
                    circle_id: self.table_circle_choice.clone(),
                    text: self.table_text_input.trim().to_owned(),
                    note: self.table_note(),
                    drop_pos: None,
                });
                self.table_text_input.clear();
            }
        });
    }

    fn render_shared_table_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column().w_fill().gap(14).children(|ui| {
            if self.snap.circles.is_empty() {
                ui.column()
                    .w_fill()
                    .py(64)
                    .gap(12)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Users).size(38).text_color(theme.accent);
                        ui.text("和家人或同事共享文件").text_size(16).font_bold();
                        ui.text("放在这里，成员就能自己来拿。你也可以等别人邀请你加入。")
                            .muted();
                        ui.row().gap(8).pt(6).children(|ui| {
                            if ui
                                .button("新建茶几")
                                .icon(IconName::Plus)
                                .primary()
                                .clicked()
                            {
                                self.open_create_circle_wizard();
                            }
                        });
                    });
                return;
            }

            self.render_table_toolbar(ui);
            let member_height = self.render_table_members(ui);
            let active_cid = &self.table_circle_choice;
            self.drawer.mark_read(active_cid);
            let count = self
                .snap
                .shared_table_items
                .iter()
                .filter(|it| &it.circle_id == active_cid)
                .count();
            let mut board_cmds = Vec::new();
            let mut board_feedback = None;
            let height = (ui.window_size().1 - 252.0 - member_height).clamp(192.0, 760.0);
            let _ = render_coffee_table_canvas(
                ui,
                &self.snap,
                active_cid,
                height,
                ui.files_hovering() || ui.text_hovering(),
                None,
                &self.table_thumbs,
                &mut self.main_table_board,
                &self.backend_tx,
                &mut board_cmds,
                &mut board_feedback,
            );
            for cmd in board_cmds {
                self.send(cmd);
            }
            if let Some(msg) = board_feedback {
                ui.toast(&msg).primary();
            }
            if count > 0 {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.text(format!("{count} 项")).text_sm().font_semibold();
                    ui.text(if unbezel_platform::SUPPORTS_FILE_DRAG {
                        "拖入分享，拖出保存，在茶几内拖动可调整位置"
                    } else {
                        "拖入文件即可分享，拖动卡片可调整位置"
                    })
                    .text_sm()
                    .muted();
                });
            }
            self.render_table_composer(ui);
        });
    }

    fn render_drawer_preference(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut mode = self.snap.table_drawer_mode;
        let mut edge = parse_drawer_edge(&self.snap.table_drawer_edge).unwrap_or(Edge::Top);
        let previous = (mode, edge);
        ui.column()
            .w_fill()
            .px(18)
            .py(14)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.icon(IconName::Coffee).size(18).text_color(theme.accent);
                    ui.text("茶几小窗").font_semibold();
                    ui.spacer();
                    ui.text(if cfg!(target_os = "macos") {
                        "⌥ ⇧ T"
                    } else {
                        "Alt + Shift + T"
                    })
                    .text_sm()
                    .muted();
                });
                ui.segmented(&mut mode)
                    .aria_label("小窗显示方式")
                    .children(|group| {
                        group.item(DrawerMode::Smart, "智能隐藏");
                        group.item(DrawerMode::Minimal, "极简常驻");
                        group.item(DrawerMode::Always, "始终显示");
                        group.item(DrawerMode::Off, "关闭");
                    });
                ui.text(match mode {
                    DrawerMode::Smart => "在屏幕边缘中央停留片刻显示入口，点击或继续停留展开。",
                    DrawerMode::Minimal => "边缘保留一条短线，点击或悬停展开。",
                    DrawerMode::Always => "边缘始终显示茶几名称和项目数。",
                    DrawerMode::Off => "仅通过快捷键、托盘或茶几页面手动打开。",
                })
                .text_sm()
                .muted();
                if mode != DrawerMode::Off {
                    ui.row().w_fill().items_center().gap(12).children(|ui| {
                        ui.text("停靠位置").text_sm().muted();
                        ui.segmented(&mut edge)
                            .aria_label("小窗停靠位置")
                            .children(|group| {
                                group.item(Edge::Left, "左侧");
                                group.item(Edge::Top, "顶部");
                                group.item(Edge::Right, "右侧");
                            });
                    });
                    if self.snap.circles.is_empty() {
                        ui.text("加入茶几后显示悬浮入口。").text_sm().muted();
                    } else {
                        ui.text("拖文件时，按住 Shift 或快速来回晃动鼠标，可在指针处打开茶几。")
                            .text_sm()
                            .muted();
                    }
                }
            });
        if (mode, edge) != previous {
            self.snap.table_drawer_mode = mode;
            drawer_edge_to_str(Some(edge)).clone_into(&mut self.snap.table_drawer_edge);
            self.drawer.reset_window();
            self.drawer.edge = edge;
            self.open_drawer_requested = self.snap.automatic_drawer_edge().is_some();
            self.close_drawer_requested = !self.open_drawer_requested;
            self.send(UiCommand::SetTableDrawer { edge, mode });
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_agent_mcp_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mcp_json = self.snap.mcp_config_json();
        let cli_ok = self.snap.cli_available();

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
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("MCP 接入配置").font_semibold();
                                if cli_ok {
                                    ui.badge("已检测到 unbezel-cli").success();
                                } else {
                                    ui.badge("未检测到 CLI 可执行文件").warning();
                                }
                            });
                            ui.text("复制配置并粘贴到 AI 客户端的 MCP 设置中。")
                                .text_sm()
                                .muted();
                        });
                        if ui.button("复制 MCP 配置").icon(IconName::Copy).primary().clicked() {
                            ui.copy_text(&mcp_json);
                            ui.toast("已复制 MCP 配置 JSON").success();
                        }
                    });

                ui.collapsible("查看配置 JSON").children(|ui|{
                    ui.text(&mcp_json).w_fill().text_sm().mono().selectable();
                });
                ui.collapsible("如何配置到 T3 Code / Claude / Cursor").children(|ui| {
                    ui.column().gap(4).pt(6).children(|ui| {
                        ui.text("1. 保持本机 Unbezel 桌面端运行，并连接需要操作的设备。")
                            .text_sm()
                            .muted();
                        ui.text("2. 在 AI 客户端的 MCP Server 设置中粘贴上方配置（command 指向本机 unbezel-cli）。")
                            .text_sm()
                            .muted();
                        ui.text("3. 如果要操作远端设备的屏幕或执行命令，请在目标设备的「设置 → 远程访问」中按需勾选权限。")
                            .text_sm()
                            .muted();
                        ui.text(format!(
                            "本地控制通道：127.0.0.1:{} · {}",
                            self.snap.ctl_port, self.snap.control_file
                        ))
                        .text_sm()
                        .mono()
                        .muted();
                    });
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_agent_shell_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut exec_targets = build_exec_target_options(&self.snap);
        if self.exec_target_choice.is_empty() {
            exec_targets.insert(0, (String::new(), "请选择目标设备".into()));
        }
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
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.text("远程命令执行").font_semibold();
                            ui.text("可选择本机、已连接设备或 SSH 主机。")
                                .text_sm()
                                .muted();
                        });
                        if ui
                            .select(&mut self.exec_target_choice, &exec_targets)
                            .small()
                            .w(180)
                            .changed()
                        {
                            self.exec_cmd_input.clear();
                            self.exec_cwd_input.clear();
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
                        .button(if self.exec_running {
                            "执行中…"
                        } else {
                            "执行"
                        })
                        .outline()
                        .small()
                        .disabled(self.exec_running || self.exec_target_choice.is_empty())
                        .clicked();
                    if !self.exec_running
                        && (cmd_resp.submitted() || run_clicked)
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
                    let exit_str = res
                        .exit_code
                        .map_or_else(|| "无".to_owned(), |c| c.to_string());
                    let channel = if res.transport.eq_ignore_ascii_case("ssh") {
                        "SSH"
                    } else if res.transport.eq_ignore_ascii_case("local") {
                        "本机"
                    } else {
                        "直连终端"
                    };
                    let meta = format!(
                        "{}（{} · 账号 {}）· {} · 退出码 {} · {}ms",
                        res.target_device,
                        channel,
                        res.execution_account,
                        command_outcome_label(&res.outcome),
                        exit_str,
                        res.duration_ms
                    );
                    ui.text(meta).text_sm().muted();

                    let mut output = String::new();
                    if let Some(ref err) = res.error {
                        output.push_str("[错误] ");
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
                        output.push_str("[标准错误]\n");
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
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_security(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let reveal = self.reveal_security_peer.take();

        // Keep device order stable while changing permissions.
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
        let rel_options = [
            (PeerRelation::Personal, "我的设备 · 键鼠和剪贴板"),
            (PeerRelation::SharedDevice, "允许跨屏 · 隔离剪贴板"),
            (PeerRelation::CircleMember, "不共享键鼠和剪贴板"),
        ];

        let phone_options = [
            (PeerRelation::Personal, "我的设备 · 剪贴板和全部茶几"),
            (PeerRelation::CircleMember, "不共享键鼠和剪贴板"),
        ];
        ui.column().w_fill().gap(10).children(|ui| {
            ui.column().gap(2).children(|ui| {
                ui.text("已配对设备").text_size(16).font_semibold();
                ui.text(
                    "更改立即生效。「我的设备」会同步全部茶几。已连接设备可查看 Unbezel 诊断日志。",
                )
                .text_sm()
                .muted();
            });

            if trusted.is_empty() {
                ui.text("暂无已配对设备，在「设备」连接并信任设备后会显示在此。")
                    .text_sm()
                    .muted();
            }
            for (fp, dev_id) in &trusted {
                let norm_fp = fp.to_ascii_uppercase();
                let profile_opt = self.snap.peer_profiles.get(&norm_fp).cloned();
                let live = self.snap.connected_peers.iter().find(|peer| {
                    peer.connected
                        && self
                            .snap
                            .peer_fingerprints
                            .get(peer.device.id.as_str())
                            .map_or(peer.fingerprint.as_str(), String::as_str)
                            .eq_ignore_ascii_case(fp)
                });
                let online_id = live.map(|peer| peer.device.id.to_string());
                let status = match live {
                    None => "离线",
                    Some(peer) if peer.device.role == unbezel_proto::DeviceRole::Pocket => {
                        "在线 · 不支持跨屏"
                    }
                    Some(_) => "在线",
                };
                let mut current_rel = profile_opt
                    .as_ref()
                    .map_or(PeerRelation::Personal, |p| p.relation);
                let choices = if live
                    .is_some_and(|p| p.device.role == unbezel_proto::DeviceRole::Pocket)
                    && current_rel != PeerRelation::SharedDevice
                {
                    &phone_options[..]
                } else {
                    &rel_options[..]
                };
                let granted_circles = profile_opt
                    .as_ref()
                    .map_or_default(|p| p.granted_circles.clone());
                let local_circles: Vec<_> = self
                    .snap
                    .circles
                    .iter()
                    .filter(|c| c.party.is_none())
                    .collect();
                ui.key(fp, |ui| {
                    let ((), panel) = ui
                        .column()
                        .w_fill()
                        .p(10)
                        .gap(8)
                        .bg(theme.muted)
                        .rounded(8)
                        .children_with_response(|ui| {
                            ui.row()
                                .w_fill()
                                .gap(10)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        ui.text(dev_id).font_semibold().truncate().tooltip(dev_id);
                                        ui.text(status)
                                            .text_sm()
                                            .muted()
                                            .tooltip(format!("配对码 {fp}"));
                                    });
                                    ui.row().gap(8).items_center().children(|ui| {
                                        if ui
                                            .select(&mut current_rel, choices)
                                            .small()
                                            .w(196)
                                            .changed()
                                        {
                                            self.send(UiCommand::SetPeerRelation {
                                                fingerprint: fp.clone(),
                                                device_id: dev_id.clone(),
                                                relation: current_rel,
                                            });
                                        }
                                        if let Some(id) = &online_id
                                            && ui.button("断开").small().ghost().clicked()
                                        {
                                            self.send(UiCommand::DisconnectPeer {
                                                device_id: id.clone(),
                                            });
                                        }
                                        if confirm_removal(
                                            ui,
                                            "撤销配对",
                                            fp,
                                            dev_id,
                                            "再次连接此设备时需要重新配对。",
                                        ) {
                                            self.send(UiCommand::RevokeTrustedPeer {
                                                fingerprint: fp.clone(),
                                            });
                                        }
                                    });
                                });
                            if current_rel != PeerRelation::Personal && !local_circles.is_empty() {
                                ui.collapsible(format!(
                                    "单独授权的茶几 · {}",
                                    granted_circles.len()
                                ))
                                .children(|ui| {
                                    for c in local_circles {
                                        let mut allowed = granted_circles.contains(&c.circle_id);
                                        if ui.checkbox(&mut allowed, &c.name).changed() {
                                            let mut next_circles = granted_circles.clone();
                                            if allowed {
                                                if !next_circles.contains(&c.circle_id) {
                                                    next_circles.push(c.circle_id.clone());
                                                }
                                            } else {
                                                next_circles.retain(|x| x != &c.circle_id);
                                            }
                                            self.send(UiCommand::SetPeerCircles {
                                                fingerprint: fp.clone(),
                                                circle_ids: next_circles,
                                            });
                                        }
                                    }
                                });
                            }
                        });
                    if reveal.is_some() && reveal == online_id {
                        ui.scroll_into_view(&panel);
                    }
                });
            }
            let guests: Vec<_> = self
                .snap
                .connected_peers
                .iter()
                .filter(|p| {
                    let fp = self
                        .snap
                        .peer_fingerprints
                        .get(p.device.id.as_str())
                        .map_or(p.fingerprint.as_str(), String::as_str);
                    !trusted
                        .iter()
                        .any(|(saved, _)| saved.eq_ignore_ascii_case(fp))
                })
                .cloned()
                .collect();
            if !guests.is_empty() {
                ui.text("本次连接").text_sm().font_semibold().muted();
                for peer in guests {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        let detail = if peer.device.role == unbezel_proto::DeviceRole::Pocket {
                            "在线 · 不支持跨屏"
                        } else {
                            "在线"
                        };
                        device_label(ui, &peer.device, detail, false);
                        let disconnect = ui.button("断开").small().ghost().response();
                        if reveal.as_deref() == Some(peer.device.id.as_str()) {
                            ui.scroll_into_view(&disconnect);
                        }
                        if disconnect.clicked() {
                            self.send(UiCommand::DisconnectPeer {
                                device_id: peer.device.id.to_string(),
                            });
                        }
                    });
                }
            }
        });

        self.render_clipboard(ui);
    }

    #[allow(clippy::too_many_lines)]
    fn render_access(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column().w_fill().gap(10).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.text("远程与自动化权限").text_size(16).font_semibold();
                        ui.text("开启远端键鼠输入后，已授权的调用方可操作本机可见窗口。")
                            .text_sm()
                            .muted();
                    });
                    if ui.button("保存授权").primary().small().clicked() {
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

            let policy = &mut self.policy_draft;
            ui.row().w_fill().gap(16).children(|ui| {
                ui.column().w(Sizing::FILL).gap(8).children(|ui| {
                    ui.text("画面与控制").text_sm().muted();
                    ui.checkbox(&mut policy.screenshot, "查看画面与截屏");
                    ui.checkbox(&mut policy.input, "远端键鼠输入");
                });
                ui.column().w(Sizing::FILL).gap(8).children(|ui| {
                    ui.text("授权目录").text_sm().muted();
                    ui.checkbox(&mut policy.file_read, "读取文件");
                    ui.checkbox(&mut policy.file_write, "写入文件");
                });
                ui.column().w(Sizing::FILL).gap(8).children(|ui| {
                    ui.text("其他操作").text_sm().muted();
                    ui.checkbox(&mut policy.clipboard, "读写剪贴板");
                    ui.checkbox(&mut policy.command_exec, "执行远程命令");
                });
            });
            if policy.file_read || policy.file_write {
                let root = default_inbox_dir();
                ui.text_input(&mut self.policy_roots_input)
                    .placeholder("授权目录，多个路径用英文逗号分隔")
                    .w_fill();
                ui.text(format!(
                    "留空时仅授权 {}，更改收件箱不会扩大授权范围。",
                    root.display()
                ))
                .w_fill()
                .text_sm()
                .muted();
            }
        });
        ui.separator();

        ui.collapsible("AI 接入 · MCP")
            .children(|ui| self.render_agent_mcp_card(ui));

        let callers = self.snap.callers.clone();
        let records = self.snap.activity_records.clone();
        if callers.is_empty() && records.is_empty() {
            return;
        }
        ui.column().w_fill().gap(10).children(|ui| {
            ui.text("AI / CLI 调用端与活动记录")
                .text_size(16)
                .font_semibold();
            if !callers.is_empty() {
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
                                    ui.text(&caller.caller_id).font_semibold().mono().truncate();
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
                                } else if confirm_removal(
                                    ui,
                                    "撤销授权",
                                    &caller.caller_id,
                                    &caller.caller_id,
                                    "该调用端将失去访问权限，可在这里恢复。",
                                ) {
                                    self.send(UiCommand::RevokeCaller {
                                        caller_id: caller.caller_id.clone(),
                                    });
                                }
                            });
                    });
                }
            }

            if !records.is_empty() {
                ui.collapsible("查看最近操作审计记录").children(|ui| {
                    ui.column().gap(4).pt(6).children(|ui| {
                        for rec in records.iter().take(10) {
                            let status = if rec.ok { "允许" } else { "拒绝" };
                            ui.text(format!(
                                "[{}] {} -> {} · {}（{}）· {}",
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
                    });
                });
            }
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_settings(&mut self, ui: &mut Ui<'_>) {
        ui.tabs(
            &mut self.settings_tab,
            &[
                (SettingsTab::General, "常规"),
                (SettingsTab::Crossing, "跨屏与茶几"),
                (SettingsTab::Permissions, "系统权限"),
                (SettingsTab::Access, "远程访问"),
                (SettingsTab::Updates, "更新"),
                (SettingsTab::Diagnostics, "网络与日志"),
            ],
        );
        match self.settings_tab {
            SettingsTab::General => self.render_general(ui),
            SettingsTab::Crossing => self.render_crossing(ui),
            SettingsTab::Permissions => self.render_permissions(ui),
            SettingsTab::Access => self.render_access(ui),
            SettingsTab::Updates => self.render_update_management_card(ui),
            SettingsTab::Diagnostics => self.render_diagnostics(ui),
        }
    }

    fn render_crossing(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().items_center().children(|ui| {
            ui.text("跨屏手感").text_size(16).font_semibold();
            ui.spacer();
            if ui.button("管理设备跨屏权限").outline().small().clicked() {
                self.active_tab = NavTab::Security;
                self.reveal_security_peer = None;
            }
        });
        let mut edge_resist = self.snap.edge_dwell_ms > 0;
        if render_pref_switch(
            ui,
            "跨屏前短暂停留",
            "开启后，鼠标在屏幕边缘停留 80 毫秒才会跨屏，减少误触。",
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
            });
        }

        self.render_drawer_preference(ui);
        ui.collapsible("跨屏操作与快捷键").children(|ui| {
            ui.text("拖动屏幕贴合边缘后，沿蓝色边缘移动鼠标，或双击屏幕切换焦点。");
            ui.text(
                "连按两次 Esc 收回键鼠。Mac 与 Windows 会自动转换 Ctrl 和 Cmd，终端保留 Ctrl。",
            );
            ui.text("控制 Android 时，右键或 Esc 返回，中键或 Win / Cmd 回到桌面，滚轮滑动。");
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_general(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        // Card 1: Local Device & General Preferences
        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.text("本机与常规设置").font_semibold();

                // Device Name + Owner Label
                ui.row().w_fill().gap(16).items_center().children(|ui| {
                    ui.row()
                        .w(Sizing::FILL)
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
                                    });
                                }
                            });
                        });

                    ui.row()
                        .w(Sizing::FILL)
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.text("我的称呼").text_sm().muted();
                            ui.row().gap(6).items_center().children(|ui| {
                                let resp = ui
                                    .text_input(&mut self.owner_label_input)
                                    .placeholder("我 / 小熊 / 客厅")
                                    .w(150)
                                    .small()
                                    .response();
                                let saved = ui.button("保存").outline().small().clicked();
                                if (resp.submitted() || saved)
                                    && !self.owner_label_input.trim().is_empty()
                                {
                                    self.send(UiCommand::SetLocalProfile {
                                        owner_label: Some(self.owner_label_input.trim().to_owned()),
                                        device_mode: None,
                                    });
                                }
                            });
                        });
                });

                ui.separator();

                // Received Files Inbox Directory
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(10)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("接收文件保存目录").font_semibold();
                            ui.text(&self.snap.inbox_dir)
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui.button("更改目录").outline().small().clicked() {
                                self.send(UiCommand::PickInboxDir);
                            }
                            if ui.button("恢复默认").ghost().small().clicked() {
                                self.send(UiCommand::ResetInboxDir);
                            }
                            if ui.button("打开").ghost().small().clicked() {
                                self.send(UiCommand::OpenInbox);
                            }
                        });
                    });

                ui.separator();

                let mut min_tray = self.snap.minimize_to_tray;
                if render_pref_switch(
                    ui,
                    "关闭窗口时常驻菜单栏 / 托盘",
                    "点击关闭按钮隐藏至后台继续保持跨屏连接不断开",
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
                    });
                }

                let mut is_shared = self.snap.device_mode == DeviceMode::Shared;
                if render_pref_switch(
                    ui,
                    "设为公用电脑",
                    "已授权成员可以依次跨屏控制这台电脑，个人剪贴板保持隔离。",
                    &mut is_shared,
                ) {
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
    }
    fn render_permissions(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .p(16)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(12)
            .children(|ui| {
                ui.text("系统权限").font_semibold();
                if self.snap.os == "macos" {
                    render_perm_row(
                        ui,
                        "1. 辅助功能（跨屏必需）",
                        "用于捕获屏幕边缘鼠标移动、隐藏本机光标以及注入远端键鼠操作。",
                        self.snap.permissions.accessibility,
                        || {
                            self.send(UiCommand::RequestPermission {
                                kind: "accessibility".to_owned(),
                            });
                        },
                        || {
                            self.send(UiCommand::OpenPermissionSettings {
                                kind: "accessibility".to_owned(),
                            });
                        },
                    );
                    ui.separator();
                    render_perm_row(
                        ui,
                        "2. 屏幕录制（看屏 / AI 截屏需要）",
                        "用于远端查看本机画面或 AI 截屏；若只需跨屏键鼠可暂不开启。",
                        self.snap.permissions.screen_recording,
                        || {
                            self.send(UiCommand::RequestPermission {
                                kind: "screen_recording".to_owned(),
                            });
                        },
                        || {
                            self.send(UiCommand::OpenPermissionSettings {
                                kind: "screen_recording".to_owned(),
                            });
                        },
                    );
                } else if self.snap.os == "windows" {
                    self.render_windows_permissions(ui);
                } else {
                    ui.text("当前平台无需额外系统权限配置。").text_sm().muted();
                }
            });
    }

    fn render_windows_permissions(&mut self, ui: &mut Ui<'_>) {
        let elev = self.snap.windows_elevated.clone();
        let active = elev.process_elevated || elev.helper_connected;
        let busy = self.snap.win_elevated_busy;
        let auto_connect = self.snap.win_elevated_input;
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(10)
            .children(|ui| {
                ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("管理员窗口控制").font_semibold();
                        if busy {
                            ui.badge("处理中…").primary();
                        } else if active {
                            ui.badge("已启用").success();
                        } else if elev.helper_outdated {
                            ui.badge("需更新").warning();
                        } else if elev.task_installed {
                            ui.badge("未连接").warning();
                        } else if elev.uipi_blocked_count > 0 {
                            ui.badge("注入受阻").warning();
                        } else {
                            ui.badge("未开启");
                        }
                    });
                    let desc = if busy {
                        "正在等待系统管理员授权或连接提权输入助手…"
                    } else if elev.process_elevated {
                        "当前进程已具备管理员权限，可直接操作任务管理器等管理员窗口。"
                    } else if elev.helper_connected {
                        if auto_connect {
                            "主程序保持普通权限（保留文件拖拽与静默更新），提权助手已连接且已开启启动自动连接。"
                        } else {
                            "主程序保持普通权限（保留文件拖拽与静默更新），提权助手已连接。"
                        }
                    } else if elev.helper_outdated {
                        "主程序已更新，受保护的提权输入助手需同步更新后才能继续控制管理员窗口。"
                    } else if elev.task_installed {
                        if auto_connect {
                            "计划任务已就绪（启动自动连接：已开启），点击「连接助手」可立即恢复控制管理员窗口。"
                        } else {
                            "计划任务已就绪（启动自动连接：未开启），点击「连接助手」即可启用并自动记忆。"
                        }
                    } else if elev.uipi_blocked_count > 0 {
                        "检测到远端输入注入失败（可能是任务管理器等管理员窗口拦截）；开启后首次需一次 UAC 授权，后续自动生效。"
                    } else {
                        "主程序保持普通权限，按需通过受保护的提权助手操作任务管理器等管理员窗口；首次开启需一次 UAC 授权。"
                    };
                    ui.text(desc).text_sm().muted();
                });
                ui.row().gap(6).children(|ui| {
                    if busy {
                        ui.text("请稍候…").text_sm().muted();
                    } else if elev.process_elevated {
                        ui.text("已提权").text_sm().muted();
                    } else if elev.helper_connected {
                        if ui.button("关闭").outline().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: false });
                        }
                    } else if elev.helper_outdated {
                        if ui.button("更新助手").primary().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: true });
                        }
                        if ui.button("关闭").outline().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: false });
                        }
                    } else if elev.task_installed {
                        if ui.button("连接助手").primary().small().clicked() {
                            self.send(UiCommand::ReconnectWinElevatedInput);
                        }
                        if ui.button("关闭").outline().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: false });
                        }
                    } else if ui.button("开启").primary().small().clicked() {
                        self.send(UiCommand::SetWinElevatedInput { enabled: true });
                    }
                });
            });
        ui.separator();
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(10)
            .children(|ui| {
                ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                    ui.text("Windows 防火墙").font_semibold();
                    ui.text("首次连接请在防火墙弹窗勾选「专用网络」允许访问。")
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
    #[allow(clippy::too_many_lines)]
    fn render_diagnostics(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        // Card 4: Network Doctor & Collapsible Runtime Logs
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
                        ui.text("局域网自检与运行日志").font_semibold();
                        if ui.button("系统网络设置").outline().small().clicked() {
                            self.send(UiCommand::OpenPermissionSettings {
                                kind: "local_network".to_owned(),
                            });
                        }
                    });

                if let Some(ref rep) = self.net_doctor_report {
                    let mut lines = vec![
                        format!(
                            "主局域网 IP: {}   全部地址: {}",
                            rep.primary_ip.as_deref().unwrap_or("未检测到"),
                            rep.all_ips.join(", ")
                        ),
                        format!(
                            "UDP 通信: {}   局域网发现: {}   代理虚拟网卡: {}",
                            if rep.udp_bind_ok { "正常" } else { "异常" },
                            if rep.mdns_ok { "正常" } else { "异常" },
                            if rep.tun_proxy {
                                "检测到（建议把局域网网段设为直连）"
                            } else {
                                "未检测到"
                            },
                        ),
                    ];
                    for n in &rep.notes {
                        lines.push(format!("• {n}"));
                    }
                    ui.text(lines.join("\n")).text_sm().mono().selectable();
                } else {
                    ui.text("点击右上角「运行网络自检」，快速排查局域网 IP、代理网卡、UDP 端口与自动发现服务。")
                        .text_sm()
                        .muted();
                }

                ui.separator();

                ui.collapsible("查看运行日志").children(|ui| {
                    ui.column().w_fill().gap(8).pt(6).children(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.segmented(&mut self.log_filter).small().children(|s| {
                                    s.item(LogFilter::All, "全部");
                                    s.item(LogFilter::Issues, "仅警告与错误");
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
                                    if ui.button("清空").ghost().small().clicked() {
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
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_dialogs(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.open_add_device_dialog) {
            ui.open_dialog(DIALOG_ADD_DEVICE);
        }
        if std::mem::take(&mut self.open_pair_dialog) {
            ui.open_dialog(DIALOG_PAIR);
        }
        if std::mem::take(&mut self.open_create_circle_dialog) {
            ui.open_dialog(DIALOG_CREATE_CIRCLE);
        }
        if std::mem::take(&mut self.open_update_dialog) {
            ui.open_dialog(DIALOG_UPDATE);
        }

        self.render_recipient_dialog(ui);
        self.render_inbound_dialog(ui);
        self.render_add_device_dialog(ui);
        self.render_pair_confirm_dialog(ui);
        self.render_create_circle_dialog(ui);
        self.render_update_dialog(ui);
    }

    #[allow(clippy::too_many_lines)]
    fn render_add_device_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let listen_addr = self.snap.listen_addr.clone();
        let usable_addr = self.snap.has_usable_listen_addr();
        let fp = self.snap.fingerprint.clone();
        let mut close_add = false;

        ui.dialog(DIALOG_ADD_DEVICE)
            .title("添加设备")
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    // Section 1: Local direct LAN address & pairing code
                    ui.text("让另一台设备连接本机").font_semibold();
                    ui.text("在另一台设备的「添加设备」中输入本机地址。")
                        .text_sm()
                        .muted();
                    if usable_addr && let Some(addr) = &listen_addr {
                        ui.column().w_fill().gap(8).children(|ui| {
                            ui.row()
                                .w_fill()
                                .p(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.text(addr).w_fill().text_sm().mono().truncate().tooltip(addr);
                                    if ui.button("复制地址").outline().small().clicked() {
                                        ui.copy_text(addr);
                                        ui.toast("已复制本机直连地址").success();
                                    }
                                });
                            ui.row()
                                .w_fill()
                                .p(8)
                                .bg(theme.muted)
                                .rounded(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.text(format!("配对码 {fp}"))
                                        .w_fill()
                                        .text_sm()
                                        .mono()
                                        .truncate()
                                        .tooltip(&fp);
                                    if ui
                                        .button("复制配对码")
                                        .ghost()
                                        .small()
                                        .disabled(fp.is_empty())
                                        .clicked()
                                    {
                                        ui.copy_text(&fp);
                                        ui.toast("已复制本机配对码").success();
                                    }
                                });
                        });
                        if self.snap.require_trusted_pairing {
                            if self.snap.temp_pairing_remaining_secs > 0 {
                                let rem = self.snap.temp_pairing_remaining_secs;
                                ui.row()
                                    .w_fill()
                                    .p(10)
                                    .gap(8)
                                    .bg(theme.accent.alpha(0.11))
                                    .border(1, theme.accent.alpha(0.38))
                                    .rounded(8)
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.text(format!(
                                            "已临时开放新设备配对窗口（剩余 {} 分 {:02} 秒后自动恢复「仅已配对」模式）。",
                                            rem / 60,
                                            rem % 60
                                        ))
                                        .text_sm()
                                        .w(Sizing::FILL);
                                        if ui.button("立即恢复").outline().small().clicked() {
                                            self.send(UiCommand::CancelTemporaryPairing);
                                        }
                                    });
                            } else {
                                ui.row()
                                    .w_fill()
                                    .p(10)
                                    .gap(8)
                                    .bg(theme.warning.alpha(0.12))
                                    .border(1, theme.warning.alpha(0.4))
                                    .rounded(8)
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.text("当前为「仅允许已配对设备」模式，新设备直连请求会被拦截；可临时开放 5 分钟配对窗口。")
                                            .text_sm()
                                            .w(Sizing::FILL);
                                        if ui.button("临时开放 5 分钟").outline().small().clicked() {
                                            self.send(UiCommand::EnableTemporaryPairing {
                                                duration_secs: 300,
                                            });
                                        }
                                    });
                            }
                        }
                    } else if self.snap.listening {
                        ui.alert("未检测到可用局域网 IP（请先连接 Wi-Fi 或以太网，恢复联网后将自动显示本机直连地址）。")
                            .warning();
                    } else if let Some(err) = self
                        .snap
                        .listen_error
                        .as_deref()
                        .or(self.snap.permissions.platform_error.as_deref())
                    {
                        ui.row()
                            .w_fill()
                            .p(12)
                            .gap(8)
                            .bg(theme.danger.alpha(0.12))
                            .border(1, theme.danger.alpha(0.4))
                            .rounded(8)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(format!("本机局域网接入未就绪：{err}"))
                                    .text_sm()
                                    .w(Sizing::FILL);
                                if ui.button("重试").outline().small().clicked() {
                                    self.send(UiCommand::SetVisibility {
                                        mode: "discoverable".to_owned(),
                                    });
                                }
                            });
                    } else {
                        ui.row()
                            .w_fill()
                            .p(12)
                            .bg(theme.muted)
                            .rounded(8)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text("当前处于「暂不接收」状态，恢复可被发现后即可让附近设备连接本机。")
                                    .text_sm()
                                    .muted()
                                    .w(Sizing::FILL);
                                if ui.button("恢复可被发现").primary().small().clicked() {
                                    self.send(UiCommand::SetVisibility {
                                        mode: "discoverable".to_owned(),
                                    });
                                }
                            });
                    }

                    ui.separator();

                    // Section 2: Manual IP:port fallback
                    ui.text("输入另一台设备的地址").font_semibold();
                    ui.text("仅连接自己的设备，连接后可共享键鼠、剪贴板和全部茶几。").text_sm().muted();
                    let input_resp = ui
                        .text_input(&mut self.manual_target_input)
                        .placeholder("192.168.x.x:端口")
                        .w_fill()
                        .small()
                        .response();
                    let trimmed_input = self.manual_target_input.trim().to_owned();
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button("取消").ghost().clicked() {
                            close_add = true;
                        }
                        let clicked = ui
                            .button("连接")
                            .primary()
                            .disabled(trimmed_input.is_empty())
                            .clicked();
                        if (input_resp.submitted() || clicked) && !trimmed_input.is_empty() {
                            self.manual_target_input.clear();
                            self.send(UiCommand::ConnectPeer {
                                target: trimmed_input,
                                expected_fingerprint: None,
                                remember_trust: false,
                            });
                            close_add = true;
                        }
                    });
                });
            });

        if close_add {
            ui.close_dialog(DIALOG_ADD_DEVICE);
        }
    }

    fn render_pair_confirm_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut confirm_connect: Option<(String, String, bool, bool)> = None;
        let mut close_pair = false;

        ui.dialog(DIALOG_PAIR)
            .title("核对设备配对码")
            .children(|ui| {
                if let Some(ref mut pair) = self.pending_pair {
                    ui.column().w_fill().gap(12).children(|ui| {
                        ui.text(&pair.peer_id)
                            .w_fill()
                            .font_semibold()
                            .truncate()
                            .tooltip(&pair.peer_id);
                        ui.text(format!("{} · {}", pair.platform, pair.addr))
                            .text_sm()
                            .muted();
                        ui.text("请确认配对码与对方设备上显示的一致。")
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
                                    .w_fill()
                                    .text_align(cpui::Align::Center)
                                    .text_size(18)
                                    .font_bold()
                                    .mono()
                                    .selectable();
                            });
                        if pair.personal {
                            desk::personal_notice(ui);
                        } else {
                            ui.text("仅连接自己的设备，连接后可共享键鼠、剪贴板和全部茶几。")
                                .text_sm();
                        }
                        ui.text("如果要与他人分享文件，请在「共享茶几」中邀请对方。")
                            .text_sm()
                            .muted();
                        if !pair.personal {
                            ui.checkbox(&mut pair.remember, "记住此设备，下次自动重连");
                        }
                        ui.row().w_fill().justify_end().gap(8).children(|ui| {
                            if ui.button("取消").outline().small().clicked() {
                                close_pair = true;
                            }
                            if ui
                                .button(if pair.personal {
                                    "确认加入"
                                } else {
                                    "确认连接"
                                })
                                .primary()
                                .small()
                                .clicked()
                            {
                                confirm_connect = Some((
                                    pair.addr.clone(),
                                    pair.fingerprint.clone(),
                                    pair.remember,
                                    pair.personal,
                                ));
                                close_pair = true;
                            }
                        });
                    });
                }
            });

        if close_pair {
            ui.close_dialog(DIALOG_PAIR);
            self.pending_pair = None;
        }
        if let Some((addr, fp, remember, personal)) = confirm_connect {
            if personal {
                self.send(UiCommand::JoinPersonal { addr, code: fp });
                return;
            }
            self.send(UiCommand::ConnectPeer {
                target: addr,
                expected_fingerprint: Some(fp),
                remember_trust: remember,
            });
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_create_circle_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut close_circle = false;
        let step = self.circle_dialog_step.clone();
        let dialog_title = match step {
            CircleDialogStep::Create => "新建茶几",
            CircleDialogStep::Invite { .. } => "邀请成员加入茶几",
        };

        ui.dialog(DIALOG_CREATE_CIRCLE)
            .title(dialog_title)
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| match step {
                    CircleDialogStep::Create => {
                        ui.text("成员可以拿取你放在这里的文件和便签。").muted().text_sm();
                        let mut temporary = self.circle_preset_choice == CirclePreset::Guest;
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("茶几名称").text_sm().muted();
                            ui.text_input(&mut self.circle_name_input)
                                .placeholder("例如：我家 / 设计组 / 会议临时桌")
                                .w(Sizing::FILL)
                                .small();
                        });

                        if ui.checkbox(&mut temporary, "24 小时后关闭").changed() {
                            self.circle_preset_choice = if temporary {CirclePreset::Guest} else {CirclePreset::Home};
                        }
                        ui.row().w_fill().justify_end().gap(8).children(|ui| {
                            if ui.button("取消").outline().small().clicked() {
                                close_circle = true;
                            }
                            if ui.button("创建并邀请").primary().small().disabled(self.circle_name_input.trim().is_empty()).clicked() {
                                self.send(UiCommand::CreateCircle {
                                    name: self.circle_name_input.trim().to_owned(),
                                    preset: self.circle_preset_choice,
                                });
                            }
                        });
                    }
                    CircleDialogStep::Invite { circle_id } => {
                        let circle = self
                            .snap
                            .circles
                            .iter()
                            .find(|c| c.circle_id == circle_id)
                            .cloned();

                        if let Some(c) = circle {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(&c.name).font_bold().truncate().tooltip(&c.name);
                                if c.expires_at_ms.is_some() { ui.badge("临时 · 24 小时").primary(); }
                            });
                            ui.text("选择对方的一台设备发送邀请。对方接受后，其他个人设备也能访问这张茶几。")
                                .text_sm()
                                .muted();

                            let connected = if c.party.is_some() {
                                Vec::new()
                            } else {
                                self.snap.connected_peers.clone()
                            };
                            let nearby: Vec<_> = self
                                .snap
                                .discovered_peers
                                .iter()
                                .filter(|d| {
                                    if c.party.is_some() {
                                        return self.snap.can_invite_to_table(&c, d);
                                    }
                                    !connected.iter().any(|p| {
                                        p.device.id.as_str() == d.id
                                            || (!d.fingerprint.is_empty()
                                                && self
                                                    .snap
                                                    .peer_fingerprints
                                                    .get(p.device.id.as_str())
                                                    .is_some_and(|fp| {
                                                        fp.eq_ignore_ascii_case(&d.fingerprint)
                                                    }))
                                    })
                                })
                                .cloned()
                                .collect();
                            let local_proto = self.snap.protocol_version;

                            if connected.is_empty() && nearby.is_empty() {
                                ui.column()
                                    .w_fill()
                                    .p(16)
                                    .gap(8)
                                    .bg(theme.muted)
                                    .rounded(8)
                                    .items_center()
                                    .children(|ui| {
                                        ui.text(if c.party.is_some() { "附近没有可邀请的设备" } else { "暂未发现同一局域网内的其他设备" })
                                            .font_semibold()
                                            .text_sm();
                                        ui.text("请对方在同一局域网打开新版 Unbezel，自己的设备会自动加入。")
                                            .text_sm()
                                            .muted();
                                        if ui.button("手动添加设备").outline().small().clicked() {
                                            close_circle = true;
                                            self.open_add_device_dialog = true;
                                        }
                                    });
                            } else {
                                ui.scroll().w_fill().max_h(270).children(|ui| {
                                    ui.column().w_fill().gap(8).children(|ui| {
                                        for peer in &connected {
                                            let dev_id = peer.device.id.as_str();
                                            let fp = self
                                                .snap
                                                .peer_fingerprints
                                                .get(dev_id)
                                                .cloned()
                                                .unwrap_or_default();
                                            let relation = self.snap.peer_relation(dev_id);
                                            let already_in = relation != PeerRelation::Personal
                                                && !fp.is_empty()
                                                && self
                                                    .snap
                                                    .peer_profiles
                                                    .get(&fp.to_ascii_uppercase())
                                                    .is_some_and(|p| {
                                                        p.policy.circle_ids.contains(&c.circle_id)
                                                    });
                                            let is_pending = self
                                                .snap
                                                .pending_outbound_circle_invites
                                                .iter()
                                                .any(|inv| {
                                                    inv.circle_id == c.circle_id
                                                        && (inv.target_device_id == dev_id
                                                            || (!fp.is_empty()
                                                                && inv
                                                                    .target_fingerprint
                                                                    .eq_ignore_ascii_case(&fp)))
                                                });
                                            ui.key(("conn", dev_id), |ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .p(10)
                                                    .gap(8)
                                                    .bg(theme.muted)
                                                    .rounded(8)
                                                    .items_center()
                                                    .justify_between()
                                                    .children(|ui| {
                                                        ui.column()
                                                            .gap(2)
                                                            .w(Sizing::FILL)
                                                            .children(|ui| {
                                                                ui.row()
                                                                    .w_fill()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        ui.text(dev_id)
                                                                            .font_semibold()
                                                                            .truncate()
                                                                            .tooltip(dev_id);
                                                                        ui.badge("已连接").success();
                                                                        ui.badge(relation_label(
                                                                            relation,
                                                                        ));
                                                                    });
                                                                if !fp.is_empty() {
                                                                    ui.text(format!(
                                                                        "配对码 {fp}"
                                                                    ))
                                                                    .text_sm()
                                                                    .mono()
                                                                    .muted()
                                                                    .truncate();
                                                                }
                                                            });
                                                        if already_in {
                                                            ui.badge("已加入").success();
                                                        } else if is_pending {
                                                            let _ = ui
                                                                .button("等待确认…")
                                                                .outline()
                                                                .small()
                                                                .disabled(true);
                                                        } else if ui
                                                            .button("发送邀请")
                                                            .primary()
                                                            .small()
                                                            .clicked()
                                                        {
                                                            self.send(
                                                                UiCommand::InvitePeerToCircle {
                                                                    circle_id: c.circle_id.clone(),
                                                                    device_id: dev_id.to_owned(),
                                                                    addr: None,
                                                                    fingerprint: (!fp.is_empty())
                                                                        .then_some(fp),
                                                                },
                                                            );
                                                        }
                                                    });
                                            });
                                        }

                                        for peer in &nearby {
                                            let peer_proto = if peer.protocol_version == 0 {
                                                1
                                            } else {
                                                peer.protocol_version
                                            };
                                            let version_incompatible =
                                                c.party.is_none() && local_proto > 0 && peer_proto != local_proto;
                                            let already_in = !peer.fingerprint.is_empty()
                                                && peer.circle_ids.contains(&c.circle_id)
                                                && self
                                                    .snap
                                                    .peer_profiles
                                                    .get(&peer.fingerprint.to_ascii_uppercase())
                                                    .is_some_and(|p| {
                                                        p.policy.circle_ids.contains(&c.circle_id)
                                                    });
                                            let is_pending = self
                                                .snap
                                                .pending_outbound_circle_invites
                                                .iter()
                                                .any(|inv| {
                                                    inv.circle_id == c.circle_id
                                                        && (inv.target_device_id == peer.id
                                                            || (!peer.fingerprint.is_empty()
                                                                && inv
                                                                    .target_fingerprint
                                                                    .eq_ignore_ascii_case(
                                                                        &peer.fingerprint,
                                                                    )))
                                                });
                                            ui.key(("near", &peer.id), |ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .p(10)
                                                    .gap(8)
                                                    .bg(theme.muted)
                                                    .rounded(8)
                                                    .items_center()
                                                    .justify_between()
                                                    .children(|ui| {
                                                        ui.column()
                                                            .gap(2)
                                                            .w(Sizing::FILL)
                                                            .children(|ui| {
                                                                ui.row()
                                                                    .w_fill()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        discovered_device_label(ui, peer);
                                                                    });
                                                                ui.text(if peer
                                                                    .fingerprint
                                                                    .is_empty()
                                                                {
                                                                    peer.addr.clone()
                                                                } else {
                                                                    format!(
                                                                        "{} · 配对码 {}",
                                                                        peer.addr, peer.fingerprint
                                                                    )
                                                                })
                                                                .text_sm()
                                                                .mono()
                                                                .muted()
                                                                .truncate();
                                                            });
                                                        if version_incompatible {
                                                            let _ = ui
                                                                .button("版本不兼容")
                                                                .outline()
                                                                .small()
                                                                .disabled(true);
                                                        } else if already_in {
                                                            ui.badge("已加入").success();
                                                        } else if is_pending {
                                                            let _ = ui
                                                                .button("等待确认…")
                                                                .outline()
                                                                .small()
                                                                .disabled(true);
                                                        } else if ui
                                                            .button("发送邀请")
                                                            .primary()
                                                            .small()
                                                            .clicked()
                                                        {
                                                            self.send(
                                                                UiCommand::InvitePeerToCircle {
                                                                    circle_id: c.circle_id.clone(),
                                                                    device_id: peer.id.clone(),
                                                                    addr: Some(peer.addr.clone()),
                                                                    fingerprint: (!peer
                                                                        .fingerprint
                                                                        .is_empty())
                                                                    .then(|| {
                                                                        peer.fingerprint.clone()
                                                                    }),
                                                                },
                                                            );
                                                        }
                                                    });
                                            });
                                        }
                                    });
                                });
                            }

                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    if ui.button("打开茶几").ghost().small().clicked() {
                                        self.select_table(&c.circle_id);
                                        self.active_tab = NavTab::Table;
                                        close_circle = true;
                                    }
                                    if ui.button("完成").primary().small().clicked() {
                                        close_circle = true;
                                    }
                                });
                        } else {
                            ui.text("未找到该茶几").text_sm().muted();
                            ui.row().w_fill().justify_end().children(|ui| {
                                if ui.button("关闭").outline().small().clicked() {
                                    close_circle = true;
                                }
                            });
                        }
                    }
                });
            });

        if close_circle {
            ui.close_dialog(DIALOG_CREATE_CIRCLE);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_update_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut close_update = false;
        let updates = &self.snap.updates;
        let upgradable = updates.found;
        let installing = self.snap.any_update_installing();
        let has_peers = updates.devices.len() > 1;
        let local_only = updates.ready == 1
            && updates
                .devices
                .iter()
                .any(|d| d.local && d.target.is_some());
        let local_version = updates
            .devices
            .iter()
            .find(|d| d.local)
            .and_then(|d| d.available.as_deref());
        let notes = local_version
            .and(self.snap.local_update.release_notes.as_deref())
            .unwrap_or_default()
            .trim();
        let dialog_title = local_version
            .filter(|v| v.len() <= 28)
            .map_or_else(|| "版本更新".to_owned(), |ver| format!("版本更新 · v{ver}"));

        ui.dialog(DIALOG_UPDATE)
            .title(&dialog_title)
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    if has_peers {
                        ui.text(updates.summary()).w_fill().text_sm().muted();
                    } else if upgradable > 0 || installing {
                        ui.text("更新完成后 Unbezel 将自动重启，并重新连接设备。")
                            .w_fill()
                            .text_sm()
                            .muted();
                    }

                    if !notes.is_empty() {
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(4)
                            .bg(theme.muted)
                            .rounded(8)
                            .children(|ui| {
                                ui.text("更新说明").text_sm().font_semibold();
                                ui.scroll().w_fill().max_h(90).children(|ui| {
                                    ui.text(notes).w_fill().text_sm().selectable();
                                });
                            });
                    }

                    // Let only the list grow until the footer would leave the minimum window.
                    ui.scroll().w_fill().max_h(240).children(|ui| {
                        self.render_space_update_device_rows(ui, updates.ready > 1);
                    });
                    ui.separator();

                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .pt(4)
                        .children(|ui| {
                            ui.row().gap(6).children(|ui| {
                                if ui
                                    .button(
                                        if self.snap.local_update.stage == UpdateStage::Checking {
                                            "检查中…"
                                        } else {
                                            "重新检查"
                                        },
                                    )
                                    .outline()
                                    .small()
                                    .disabled(self.snap.local_update.stage.is_busy())
                                    .clicked()
                                {
                                    self.send(UiCommand::CheckForUpdates {
                                        manual: true,
                                        include_peers: true,
                                    });
                                }
                                if !installing
                                    && let Some(ver) = local_version
                                    && upgradable > 0
                                    && ui.button("跳过此版本").ghost().small().clicked()
                                {
                                    self.send(UiCommand::SkipUpdateVersion {
                                        version: ver.to_owned(),
                                    });
                                    close_update = true;
                                }
                            });
                            ui.row().gap(8).children(|ui| {
                                if ui.button("关闭").outline().small().clicked() {
                                    close_update = true;
                                }
                                if updates.ready > 0 {
                                    let action_label = if updates.ready > 1 {
                                        format!("更新 {} 台设备", updates.ready)
                                    } else if local_only {
                                        "立即更新并重启".to_owned()
                                    } else {
                                        "更新此设备".to_owned()
                                    };
                                    if ui.button(&action_label).primary().small().clicked() {
                                        self.send(UiCommand::InstallUpdates(updates.targets()));
                                    }
                                }
                            });
                        });
                });
            });

        if close_update {
            ui.close_dialog(DIALOG_UPDATE);
        }
    }

    fn render_sidebar_update_footer(&mut self, ui: &mut Ui<'_>) {
        let checking = self.snap.local_update.stage == UpdateStage::Checking;
        ui.row()
            .w_fill()
            .h(30)
            .px(4)
            .items_center()
            .justify_between()
            .gap(6)
            .children(|ui| {
                if self.snap.any_update_installing() {
                    let progress = if self.snap.local_update.stage.is_busy() {
                        format!(
                            "更新中 · {}",
                            format_update_status_brief(&self.snap.local_update)
                        )
                    } else {
                        "正在同步更新…".to_owned()
                    };
                    if ui.button(progress).primary().small().w_fill().clicked() {
                        self.open_update_dialog = true;
                    }
                } else if let Some((ver, count)) = self.snap.sidebar_update() {
                    let label = if count > 1 {
                        format!("{count} 台设备有更新")
                    } else if ver.len() <= 12 {
                        format!("发现新版本 v{ver}")
                    } else {
                        "查看版本更新".to_owned()
                    };
                    if ui
                        .button(label)
                        .primary()
                        .small()
                        .w_fill()
                        .tooltip(self.snap.updates.summary())
                        .clicked()
                    {
                        self.open_update_dialog = true;
                    }
                } else {
                    ui.text(format!("v{}", self.snap.app_version))
                        .truncate()
                        .text_sm()
                        .mono()
                        .muted()
                        .tooltip(format!(
                            "Unbezel v{} · 协议 v{}",
                            self.snap.app_version, self.snap.protocol_version
                        ));
                    let btn_label = if checking {
                        "检查中…"
                    } else {
                        "检查更新"
                    };
                    if ui
                        .button(btn_label)
                        .ghost()
                        .small()
                        .disabled(checking)
                        .clicked()
                    {
                        self.send(UiCommand::CheckForUpdates {
                            manual: true,
                            include_peers: true,
                        });
                    }
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_update_management_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let upgradable = self.snap.updates.found;
        let local_busy = self.snap.local_update.stage.is_busy();
        let has_personal_peers = self.snap.updates.devices.len() > 1;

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
                            ui.text("版本与多设备更新").font_semibold();
                            let versions = if has_personal_peers {
                                self.snap.updates.summary()
                            } else if let Some(ver) = self.snap.updates.notice(None) {
                                format!("当前 v{} · 可升级至 v{ver}", self.snap.app_version)
                            } else {
                                format!(
                                    "当前 v{} · {}",
                                    self.snap.app_version,
                                    self.snap.local_update.stage.label()
                                )
                            };
                            ui.text(&versions)
                                .text_sm()
                                .muted()
                                .truncate()
                                .tooltip(&versions);
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui
                                .button(if self.snap.local_update.stage == UpdateStage::Checking {
                                    "检查中…"
                                } else {
                                    "检查更新"
                                })
                                .outline()
                                .small()
                                .disabled(local_busy)
                                .clicked()
                            {
                                self.send(UiCommand::CheckForUpdates {
                                    manual: true,
                                    include_peers: true,
                                });
                            }
                            if upgradable > 0
                                || has_personal_peers
                                || self.snap.any_update_installing()
                            {
                                let action_label = if self.snap.any_update_installing() {
                                    "查看更新进度".to_owned()
                                } else if upgradable > 1 {
                                    "查看可用更新".to_owned()
                                } else if upgradable == 1 {
                                    "查看更新".to_owned()
                                } else {
                                    "设备版本详情".to_owned()
                                };
                                let clicked = if upgradable > 0 {
                                    ui.button(&action_label).primary().small().clicked()
                                } else {
                                    ui.button(&action_label).outline().small().clicked()
                                };
                                if clicked {
                                    self.open_update_dialog = true;
                                }
                            }
                        });
                    });

                if matches!(
                    self.snap.local_update.stage,
                    UpdateStage::Failed | UpdateStage::Unsupported
                ) && let Some(ref msg) = self.snap.local_update.message
                {
                    ui.text(msg)
                        .text_sm()
                        .text_color(theme.danger)
                        .w_fill();
                }

                if has_personal_peers || upgradable > 0 || self.snap.any_update_installing() {
                    self.render_space_update_device_rows(ui, false);
                }

                ui.collapsible("高级更新偏好").children(|ui| {
                    ui.column().w_fill().gap(10).pt(8).children(|ui| {
                        let mut auto_check = self.snap.auto_check_updates;
                        if render_pref_switch(
                            ui,
                            "后台自动检查更新",
                            "启动 5 秒后检查一次，之后每 6 小时检查一次。有新版本时，左下角会显示更新按钮。",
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
                            "允许我的其他设备触发本机更新",
                            "开启后，你的其他个人设备可一键发起本机更新；其他成员无权触发。",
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
                            ui.text("自定义更新源").text_sm().muted();
                            ui.text_input(&mut self.update_manifest_input)
                                .placeholder(
                                    "留空默认 GitHub Releases；可填自建 HTTPS latest.json 地址",
                                )
                                .w(Sizing::FILL)
                                .small();
                            if ui.button("保存").outline().small().clicked() {
                                let url = self.update_manifest_input.trim().to_owned();
                                self.send(UiCommand::SetUpdatePrefs {
                                    auto_check_updates: None,
                                    allow_remote_update: None,
                                    update_manifest_url: Some(url),
                                });
                            }
                        });
                    });
                });
            });
    }

    fn render_space_update_device_rows(&self, ui: &mut Ui<'_>, actions: bool) {
        ui.column().w_fill().gap(6).children(|ui| {
            for row in &self.snap.updates.devices {
                ui.key(&row.fingerprint, |ui| {
                    let target = row.target.as_ref().filter(|_| actions);
                    if update_device_row(ui, row, &self.snap.local_update, target.is_some())
                        && let Some(t) = target
                    {
                        self.send(UiCommand::InstallUpdates(vec![t.clone()]));
                    }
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
        if ui.window() == drawer_window() {
            let mut cmds = Vec::new();
            let mut open_full = false;
            let mut close_drawer = false;
            render_table_drawer(
                ui,
                &self.snap,
                &self.table_thumbs,
                &mut self.drawer,
                &self.backend_tx,
                &mut cmds,
                &mut open_full,
                &mut close_drawer,
            );
            for cmd in cmds {
                if let UiCommand::ClearTableItemPositions { circle_id } = cmd {
                    self.clear_table_positions(circle_id);
                } else {
                    self.send(cmd);
                }
            }
            if open_full {
                self.open_full_table_requested = true;
                ui.request_repaint();
            }
            if close_drawer {
                self.drawer.reset_window();
                self.drawer_open_edge = None;
                ui.close_window();
            }
            return;
        }
        self.render_main_window(ui);
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == viewer_window() {
            self.viewer.refresh_rate = LiveRefreshRate::Manual;
            self.viewer.fullscreen = false;
            self.viewer.always_on_top = false;
            return true;
        }
        if window == drawer_window() {
            self.drawer.reset_window();
            self.drawer_open_edge = None;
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

        if std::mem::take(&mut self.open_full_table_requested) {
            self.select_table(&self.drawer.circle_id.clone());
            self.active_tab = NavTab::Table;
            if app.windows().contains(&Window::MAIN) {
                app.focus_window(Window::MAIN);
            } else {
                app.open_window(Window::MAIN, main_window_options());
            }
        }

        if std::mem::take(&mut self.close_drawer_requested) {
            let win = drawer_window();
            if app.windows().contains(&win) {
                app.close_window(win);
            }
            self.drawer.reset_window();
            self.drawer_open_edge = None;
        }

        if std::mem::take(&mut self.open_drawer_requested) {
            let win = drawer_window();
            let edge = self.drawer.edge;
            let already_open = app.windows().contains(&win);
            if already_open && self.drawer_open_edge == Some(edge) {
                // Window is already visible on this edge; avoid redundant macOS `orderFront:`
                // during active Finder drags so AppKit's NSDraggingSession stays uninterrupted.
            } else {
                if already_open {
                    app.close_window(win);
                }
                let display = self.snap.local_device.as_ref().map(|d| d.display);
                self.drawer.anim_t = if self.drawer.expanded { 0.01 } else { 0.0 };
                app.open_window(
                    win,
                    drawer_window_options(
                        edge,
                        display,
                        &mut self.drawer,
                        self.snap.table_drawer_mode,
                    ),
                );
                self.drawer_open_edge = Some(edge);
            }
        }

        if std::mem::take(&mut self.open_viewer_requested) {
            let win = viewer_window();
            if app.windows().contains(&win) {
                app.focus_window(win);
            } else {
                app.open_window(
                    win,
                    viewer_window_options(self.viewer.target.as_ref(), self.snap.local_id()),
                );
            }
        }

        if self.quit_requested {
            unbezel_platform::disconnect_windows_elevated_input();
            self.tray = None;
            app.quit();
        } else if app.windows().is_empty() && self.tray.is_none() {
            unbezel_platform::disconnect_windows_elevated_input();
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
                if !granted && ui.button("申请授权").primary().small().clicked() {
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
    for peer in snap.connected_peers.iter().filter(|p| p.connected) {
        let id = peer.device.id.as_str().to_owned();
        out.push((id.clone(), format!("{id}（直连终端）")));
    }
    for ssh in &snap.ssh_hosts {
        let key = format!("ssh:{}", ssh.alias);
        out.push((key, format!("ssh:{}（SSH）", ssh.alias)));
    }
    let local = snap.local_id().to_owned();
    out.push((local.clone(), format!("{local}（本机）")));
    out
}

fn member_name<'a>(
    member: &'a unbezel_proto::AuthorizedSpace,
    profiles: &[&'a state::PeerProfileInfo],
) -> &'a str {
    if !member.owner_label.trim().is_empty() {
        return &member.owner_label;
    }
    profiles
        .iter()
        .find(|p| !p.device_id.is_empty() && p.space_fp.eq_ignore_ascii_case(&member.space_fp))
        .map_or("未命名成员", |p| p.device_id.as_str())
}

fn confirm_removal(ui: &mut Ui<'_>, action: &str, id: &str, name: &str, description: &str) -> bool {
    let key = (action, id);
    if ui.button(action).small().ghost().clicked() {
        ui.open_dialog(key);
    }
    ui.alert_dialog(key, format!("确认{action}「{name}」？"))
        .description(description)
        .cancel("取消")
        .confirm(action)
        .danger()
        .confirmed()
}

fn truncate_to_width(p: &cpui::Painter<'_>, font: cpui::Font, text: &str, max_w: f32) -> String {
    if p.measure(font, text) <= max_w {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        candidate.push('…');
        if p.measure(font, &candidate) > max_w {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "…".to_owned()
    } else {
        out.push('…');
        out
    }
}

fn wordmark() -> &'static Bitmap {
    use std::sync::OnceLock;
    static WORDMARK: OnceLock<Bitmap> = OnceLock::new();
    WORDMARK.get_or_init(|| {
        Bitmap::from_png(include_bytes!("../../../assets/brand/png/horizontal.png"))
            .expect("embedded Unbezel wordmark")
    })
}

fn brand_ink(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x9DB4FF)
    } else {
        theme.accent
    }
}
fn brand_wash(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x243456)
    } else {
        Color::hex(0xE9EEFF)
    }
}
fn device_icon(platform: Platform) -> IconName {
    match platform {
        Platform::Android | Platform::Ios => IconName::Smartphone,
        Platform::MacOs => IconName::Laptop,
        _ => IconName::Monitor,
    }
}

fn discovered_device_label(ui: &mut Ui<'_>, peer: &DiscoveredPeerInfo) {
    let owner = peer.owner_label.trim();
    let name = if peer.device_mode == DeviceMode::Shared || owner.is_empty() {
        peer.id.clone()
    } else {
        format!("{} · {owner}", peer.id)
    };
    ui.text(&name)
        .font_semibold()
        .truncate()
        .tooltip(format!("{name} · {}", peer.addr));
    ui.badge(platform_label(&peer.platform));
    if peer.device_mode == DeviceMode::Shared {
        ui.badge("公用电脑").warning();
    }
}

fn device_label(ui: &mut Ui<'_>, device: &unbezel_proto::DeviceInfo, detail: &str, focus: bool) {
    let theme = ui.theme();
    ui.row()
        .p(10)
        .rounded(12)
        .bg(theme.background)
        .children(|ui| {
            ui.icon(device_icon(device.platform))
                .size(22)
                .text_color(theme.foreground);
        });
    ui.column().w(Sizing::FILL).gap(4).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text(device.id.as_str())
                .font_semibold()
                .truncate()
                .tooltip(device.id.as_str());
            if focus {
                ui.icon(IconName::Keyboard)
                    .size(16)
                    .text_color(brand_ink(&theme));
                ui.text("键鼠在此")
                    .w(50)
                    .text_sm()
                    .text_color(brand_ink(&theme));
            }
        });
        ui.text(format!(
            "{} · {} × {} · {detail}",
            platform_enum_label(Some(device.platform)),
            device.display.pixel_width,
            device.display.pixel_height
        ))
        .text_sm()
        .muted()
        .truncate();
    });
}

fn unbezel_theme() -> Theme {
    Theme {
        font_size: 14.0,
        font_size_sm: 12.0,
        control_height: 36.0,
        control_height_sm: 30.0,
        radius: 9.0,
        radius_lg: 14.0,
        motion: 0.15,
        accent_foreground: Color::hex(0xFFFFFF),
        accent_hover: Color::hex(0x2144DD),
        accent_active: Color::hex(0x1737C7),
        background: Color::hex(0xF7F9FC),
        foreground: Color::hex(0x14161C),
        muted_foreground: Color::hex(0x667085),
        surface: Color::hex(0xFFFFFF),
        muted: Color::hex(0xF0F3F9),
        border: Color::hex(0xE5E9F0),
        border_strong: Color::hex(0xD0D5DD),
        ..Theme::light().with_accent(Color::hex(0x284EF5))
    }
}

fn desktop_window(title: impl Into<String>) -> Options {
    Options::new(title)
        .appearance(Appearance::Light)
        .theme(unbezel_theme())
}

fn main_window_options() -> Options {
    desktop_window("Unbezel")
        .app_id("com.yomage.unbezel")
        .size(1180, 780)
        .min_size(920, 620)
        .centered()
}

// Keep variable-width names and versions in the flexible column. Badges and actions
// have short, fixed labels so they remain reachable even inside a narrow dialog.
fn update_device_row(
    ui: &mut Ui<'_>,
    row: &unbezel_runtime::personal::updates::DeviceUpdate,
    local: &DeviceUpdateStatus,
    action: bool,
) -> bool {
    let mut clicked = false;
    let bg = ui.theme().muted;
    ui.row()
        .w_fill()
        .p(10)
        .gap(10)
        .rounded(9)
        .bg(bg)
        .items_center()
        .children(|ui| {
            ui.column().w(Sizing::FILL).gap(3).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text(&row.name)
                        .font_semibold()
                        .truncate()
                        .tooltip(&row.name);
                    if row.local {
                        ui.badge("本机");
                    } else if row.paused {
                        ui.badge("已暂停");
                    } else if !row.online {
                        ui.badge("离线");
                    }
                });
                let versions = row.version_line(platform_enum_label(Some(row.platform)));
                ui.text(&versions)
                    .text_sm()
                    .muted()
                    .truncate()
                    .tooltip(&versions);
                if row.local && row.stage == UpdateStage::Downloading {
                    ui.text(format_download_detail(local))
                        .text_sm()
                        .muted()
                        .w_fill();
                } else if row.local
                    && row.stage == UpdateStage::Failed
                    && let Some(msg) = &local.message
                {
                    ui.text(msg).text_sm().muted().w_fill().selectable();
                }
            });
            if row.local && row.stage == local.stage && row.stage != UpdateStage::Available {
                render_update_stage_badge(ui, local);
            } else {
                ui.badge(row.label());
            }
            if action {
                clicked = ui
                    .button(if row.local {
                        "仅更新本机"
                    } else {
                        "更新此设备"
                    })
                    .outline()
                    .small()
                    .clicked();
            }
        });
    clicked
}

fn render_update_stage_badge(ui: &mut Ui<'_>, status: &DeviceUpdateStatus) {
    match status.stage {
        UpdateStage::Idle => {
            ui.badge("待检查");
        }
        UpdateStage::Checking => {
            ui.badge("检查中…").primary();
        }
        UpdateStage::UpToDate => {
            ui.badge("已是最新").success();
        }
        UpdateStage::Available => {
            ui.badge("可升级").primary();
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

struct SingleInstanceGuard {
    _lock_file: std::fs::File,
}

fn single_instance_lock_path() -> std::path::PathBuf {
    config::AppConfig::path()
        .parent()
        .map_or_else(|| std::path::PathBuf::from(".unbezel"), std::path::Path::to_path_buf)
        .join("unbezel-app.lock")
}

fn acquire_single_instance_lock_at(
    path: &std::path::Path,
    max_wait: Duration,
) -> Result<Option<SingleInstanceGuard>, std::io::Error> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    let deadline = Instant::now() + max_wait;
    loop {
        match file.try_lock() {
            Ok(()) => {
                use std::io::{Seek, SeekFrom, Write};
                let mut f = file;
                let _ = f.set_len(0);
                let _ = f.seek(SeekFrom::Start(0));
                let _ = writeln!(f, "{}", std::process::id());
                let _ = f.flush();
                return Ok(Some(SingleInstanceGuard { _lock_file: f }));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

fn main() {
    if let Some(code) = updater::maybe_run_cli_mode() {
        std::process::exit(code);
    }
    if let Some(code) = unbezel_platform::maybe_run_windows_helper_cli() {
        std::process::exit(code);
    }
    let post_update_relaunch = std::env::args().any(|a| a == "--cleanup-old");
    let lock_wait = if post_update_relaunch {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(400)
    };
    let _instance_guard = match acquire_single_instance_lock_at(&single_instance_lock_path(), lock_wait) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            eprintln!("Unbezel is already running; skipping duplicate instance launch.");
            std::process::exit(0);
        }
        Err(err) => {
            eprintln!("Warning: could not acquire single-instance lock: {err}");
            None
        }
    };
    let launch_opts = parse_launch_options();
    let (event_sink, event_rx) = UiEventSink::new();
    let backend_tx = spawn_backend(event_sink.clone(), launch_opts);
    let app = UnbezelApp::new(backend_tx, event_rx, event_sink);
    if let Err(err) = cpui::run(main_window_options(), app) {
        eprintln!("Unbezel CPUI startup failed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_desktop_windows_use_light_appearance_even_with_legacy_preferences() {
        let cfg: config::AppConfig =
            serde_json::from_str(r#"{"theme":"dark","auto_check_updates":false}"#).unwrap();
        assert!(!cfg.auto_check_updates);
        let mut drawer = TableDrawerState::default();
        let light = unbezel_theme();
        assert!(!light.is_dark());
        for window in [
            main_window_options(),
            viewer_window_options(None, "Mac"),
            drawer_window_options(Edge::Top, None, &mut drawer, config::DrawerMode::Smart),
        ] {
            assert_eq!(window.appearance, Appearance::Light);
            assert_eq!(window.themes, (light, light));
        }
    }

    // Use the rendered bounds so the test also accounts for CPUI's own dialog padding.
    fn check_dialog_layout(app: &mut UnbezelApp, actions: &[&str]) -> f64 {
        use cpui::accesskit::Role;
        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(920., 620., 1.).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, app);
        }
        let nodes = ctx.accessibility().nodes;
        let panel = nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Dialog)
            .and_then(|(_, n)| n.bounds())
            .expect("dialog bounds");
        assert!(panel.y0 >= 0.0 && panel.y1 <= 620.0);
        for &label in actions {
            let button = nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing button {label}"));
            assert!(
                button.x0 >= panel.x0 + 12.
                    && button.x1 <= panel.x1 - 12.
                    && button.y0 >= panel.y0
                    && button.y1 <= panel.y1 - 12.,
                "{label} {button:?} clipped in {panel:?}"
            );
        }
        panel.y1 - panel.y0
    }

    #[test]
    fn update_dialog_fits_actions_and_sizes_notes_to_content() {
        use unbezel_runtime::personal::updates::UpdateInfo;
        let (sink, rx) = UiEventSink::new();
        let (tx, _commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        app.snap.local_update = DeviceUpdateStatus {
            current_version: "0.2.0".into(),
            available_version: Some("0.2.1".into()),
            release_notes: Some("修复窗口布局。".into()),
            stage: UpdateStage::Available,
            self_update_supported: true,
            ..Default::default()
        };
        app.snap.local_update.updated_at_ms = 1;
        let mut info = UpdateInfo::desktop(&app.snap.local_update, "stable");
        app.snap.updates.add(
            "local",
            "",
            1,
            "本机设备",
            Platform::MacOs,
            true,
            false,
            Some(0),
            Some(&info),
            1,
        );
        let actions = ["重新检查", "跳过此版本", "关闭", "立即更新并重启"];
        app.open_update_dialog = true;
        let short = check_dialog_layout(&mut app, &actions);
        app.snap.local_update.release_notes = Some("修复窗口布局。\n".repeat(24));
        app.open_update_dialog = true;
        let long = check_dialog_layout(&mut app, &actions);
        assert!(short + 40. < long, "short {short}, long {long}");

        // A long list of reconnecting devices must not push the footer out of view.
        for i in 0..8 {
            info.stage = if i == 0 {
                UpdateStage::Available
            } else {
                UpdateStage::Restarting
            };
            app.snap.updates.add(
                &format!("fp{i}"),
                "admission",
                1,
                &format!("{} {i}", "设备".repeat(28)),
                Platform::Windows,
                false,
                false,
                Some(1),
                Some(&info),
                1,
            );
        }
        app.open_update_dialog = true;
        check_dialog_layout(&mut app, &["关闭", "更新 2 台设备"]);
    }

    #[test]
    fn invite_dialog_keeps_actions_visible_with_long_names() {
        let (sink, rx) = UiEventSink::new();
        let (tx, _commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        app.snap.circles.push(state::CircleInfo {
            circle_id: "test".into(),
            name: "长名称".repeat(30),
            ..Default::default()
        });
        app.snap.discovered_peers.push(DiscoveredPeerInfo {
            id: "设备".repeat(30),
            owner_label: "归属人".repeat(30),
            platform: "Windows".into(),
            protocol_version: app.snap.protocol_version,
            ..Default::default()
        });
        app.open_invite_circle_modal("test".into());
        check_dialog_layout(&mut app, &["发送邀请", "完成"]);
    }

    #[test]
    fn signed_table_invites_only_nearby_devices_outside_the_table() {
        let (sink, rx) = UiEventSink::new();
        let (tx, _commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        let circle = state::CircleInfo {
            circle_id: "tea:host".into(),
            name: "长名称".repeat(30),
            party: Some("host".into()),
            table_codes: vec!["AAAA-BBBB-CCCC".into()],
            ..Default::default()
        };
        let mut peer = DiscoveredPeerInfo {
            id: "设备".repeat(30),
            name: "一台手机".repeat(25),
            platform: "Android".into(),
            fingerprint: "aaaa-bbbb-cccc".into(),
            supports_tables: true,
            ..Default::default()
        };
        assert!(!app.snap.can_invite_to_table(&circle, &peer));
        peer.fingerprint = "DDDD-EEEE-FFFF".into();
        peer.supports_tables = false;
        assert!(!app.snap.can_invite_to_table(&circle, &peer));
        peer.supports_tables = true;
        assert!(app.snap.can_invite_to_table(&circle, &peer));
        app.snap.circles.push(circle);
        app.snap.discovered_peers.push(peer);
        app.open_invite_circle_modal("tea:host".into());
        check_dialog_layout(&mut app, &["发送邀请", "完成"]);
    }

    #[test]
    fn session_history_keeps_only_the_six_latest_offers() {
        let (sink, rx) = UiEventSink::new();
        let (tx, _commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        for n in 1..=8 {
            let event = serde_json::json!({
                "type":"files_offered",
                "data":{"name":"sample.txt", "target":"peer", "count":n, "ts_ms":n}
            });
            app.handle_json_event(&event.to_string());
        }
        assert_eq!(app.recent_offers.len(), 6);
        assert_eq!(app.recent_offers[0].count, 8);
        assert_eq!(app.recent_offers[5].ts_ms, 3);
        assert!(app.snap.shelf_files.is_empty());
    }

    #[test]
    fn pocket_peer_stays_manageable_outside_the_screen_layout() {
        use cpui::accesskit::Role;
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
            let (sink, rx) = UiEventSink::new();
            let (tx, _commands) = tokio_mpsc::unbounded_channel();
            let mut app = UnbezelApp::new(tx, rx, sink);
            let name = "Pocket 测试手机".repeat(8);
            app.snap
                .trusted_fingerprints
                .insert("1234-1234-1234".into(), name.clone());
            app.snap
                .connected_peers
                .push(unbezel_runtime::HubPeerSnapshot {
                    generation: 0,
                    layout_conflict: false,
                    device: DeviceInfo::new(
                        DeviceId::new("phone"),
                        name,
                        Platform::Ios,
                        DeviceRole::Pocket,
                        DisplaySpec::from_diagonal_inches(1170, 2532, 6.1, 1.0),
                        DeviceCapabilities::desktop_full(),
                    ),
                    fingerprint: "1234-1234-1234".into(),
                    origin_x_mm: 0.0,
                    origin_y_mm: 0.0,
                    rtt_ms: 1.0,
                    remote_addr: String::new(),
                    connected: true,
                });
            for (tab, label) in [(NavTab::Desk, "发文件"), (NavTab::Security, "断开")] {
                app.active_tab = tab;
                let mut ctx = cpui::Context::new(theme);
                let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                let bounds = nodes
                    .iter()
                    .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .unwrap_or_else(|| panic!("missing {label} at {w}x{h}"));
                assert!(bounds.x0 >= 0.0 && bounds.x1 <= f64::from(w), "{bounds:?}");
            }
        }
    }

    #[test]
    fn windows_permissions_card_renders_cleanly_across_sizes_and_states() {
        use cpui::accesskit::Role;
        let states = [
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    task_installed: false,
                    helper_connected: false,
                    helper_outdated: false,
                    uipi_blocked_count: 0,
                    helper_failed_count: 0,
                },
                vec!["开启", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    task_installed: true,
                    helper_connected: false,
                    helper_outdated: false,
                    uipi_blocked_count: 3,
                    helper_failed_count: 0,
                },
                vec!["连接助手", "关闭", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    task_installed: true,
                    helper_connected: false,
                    helper_outdated: true,
                    uipi_blocked_count: 0,
                    helper_failed_count: 0,
                },
                vec!["更新助手", "关闭", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    task_installed: true,
                    helper_connected: true,
                    helper_outdated: false,
                    uipi_blocked_count: 0,
                    helper_failed_count: 0,
                },
                vec!["关闭", "防火墙设置"],
            ),
        ];

        for (elev_status, expected_buttons) in states {
            let mut theme = unbezel_theme();
            theme.motion = 0.0;
            for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
                let (sink, rx) = UiEventSink::new();
                let (tx, _commands) = tokio_mpsc::unbounded_channel();
                let mut app = UnbezelApp::new(tx, rx, sink);
                app.active_tab = NavTab::Settings;
                app.settings_tab = SettingsTab::Permissions;
                app.snap.os = "windows".to_owned();
                app.snap.windows_elevated = elev_status.clone();

                let mut ctx = cpui::Context::new(theme);
                let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                for &label in &expected_buttons {
                    let bounds = nodes
                        .iter()
                        .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                        .and_then(|(_, n)| n.bounds())
                        .unwrap_or_else(|| {
                            panic!("missing Windows permission button `{label}` at {w}x{h}")
                        });
                    assert!(
                        bounds.x0 >= 0.0
                            && bounds.x1 <= f64::from(w)
                            && bounds.y0 >= 0.0
                            && bounds.y1 <= f64::from(h),
                        "button `{label}` out of bounds at {w}x{h}: {bounds:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn table_renders_members_cleanly_across_sizes_and_themes() {
        use cpui::accesskit::Role;
        for mut theme in [unbezel_theme(), Theme::dark()] {
            theme.motion = 0.0;
            for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
                let (sink, rx) = UiEventSink::new();
                let (tx, _commands) = tokio_mpsc::unbounded_channel();
                let mut app = UnbezelApp::new(tx, rx, sink);
                app.active_tab = NavTab::Table;
                app.table_circle_choice = "CR-HOME-1234".into();
                app.show_table_members = true;
                app.snap.circles.push(state::CircleInfo {
                    circle_id: "CR-HOME-1234".into(),
                    name: "我家（非常长的测试茶几名称）".into(),
                    member_spaces: vec![unbezel_proto::AuthorizedSpace {
                        space_fp: "SP-AAAA-1111".into(),
                        space_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
                        owner_label: "家人（包含 Mac 与 Windows 多设备）".into(),
                        added_at_ms: 1_000,
                    }],
                    ..Default::default()
                });

                let mut ctx = cpui::Context::new(theme);
                let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                for label in ["收起成员", "邀请", "退出", "移出", "放文件", "放便签"]
                {
                    let bounds = nodes
                        .iter()
                        .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                        .and_then(|(_, n)| n.bounds())
                        .unwrap_or_else(|| panic!("missing table button `{label}` at {w}x{h}"));
                    assert!(
                        bounds.x0 >= 0.0
                            && bounds.x1 <= f64::from(w)
                            && bounds.y0 >= 0.0
                            && bounds.y1 <= f64::from(h),
                        "button `{label}` out of bounds at {w}x{h}: {bounds:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn signed_table_controls_follow_the_party_across_window_sizes() {
        use cpui::accesskit::Role;
        for creator in [true, false] {
            for (w, h) in [(920., 620.), (1180., 780.)] {
                let (sink, rx) = UiEventSink::new();
                let (tx, _commands) = tokio_mpsc::unbounded_channel();
                let mut app = UnbezelApp::new(tx, rx, sink);
                app.active_tab = NavTab::Table;
                app.table_circle_choice = "tea:host".into();
                app.show_table_members = true;
                app.snap.circles.push(state::CircleInfo {
                    circle_id: app.table_circle_choice.clone(),
                    name: "周末旅行".into(),
                    party: Some(if creator { "host" } else { "guest" }.into()),
                    parties: vec![state::TableParty {
                        id: if creator { "guest" } else { "host" }.into(),
                        label: "成员的一台名称非常长的移动设备".repeat(5),
                    }],
                    ..Default::default()
                });
                let mut theme = unbezel_theme();
                theme.motion = 0.;
                let mut ctx = cpui::Context::new(theme);
                let mut surface = cpui::Offscreen::new(w, h, 1.).unwrap();
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                for (label, visible) in [
                    ("邀请", creator),
                    ("移出", creator),
                    ("解散", creator),
                    ("退出", !creator),
                    ("放文件", true),
                    ("放便签", true),
                ] {
                    let bounds = nodes
                        .iter()
                        .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                        .and_then(|(_, n)| n.bounds());
                    assert_eq!(bounds.is_some(), visible, "{label} creator={creator}");
                    if let Some(b) = bounds {
                        assert!(
                            b.x0 >= 0.
                                && b.y0 >= 0.
                                && b.x1 <= f64::from(w)
                                && b.y1 <= f64::from(h)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn single_instance_lock_blocks_second_holder_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("unbezel-app.lock");
        let first = acquire_single_instance_lock_at(&lock_path, Duration::from_millis(50))
            .unwrap()
            .expect("first holder must acquire lock");
        let second =
            acquire_single_instance_lock_at(&lock_path, Duration::from_millis(50)).unwrap();
        assert!(second.is_none(), "second holder must be blocked while first is alive");
        drop(first);
        let third = acquire_single_instance_lock_at(&lock_path, Duration::from_millis(50))
            .unwrap()
            .expect("lock must be re-acquirable after first exits");
        drop(third);
    }
}
