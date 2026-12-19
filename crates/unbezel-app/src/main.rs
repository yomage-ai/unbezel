#![recursion_limit = "256"]
#![allow(clippy::unreadable_literal)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod remote_viewer;
mod stage;
mod state;
mod table_drawer;
mod updater;

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;

use cpui::{
    App, AppControl, Appearance, Bitmap, Color, IconName, Options, Sizing, Style, Theme, Ui, Window,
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
    ClickMode, LiveRefreshRate, RemoteViewerState, build_target_options,
    render_interactive_frame_surface, render_viewer_window, viewer_window, viewer_window_options,
};
use crate::stage::{StageAction, StageDragState, render_spatial_stage};
use crate::state::{
    AppSnapshot, CommandResultInfo, DiscoveredPeerInfo, LogEntryInfo, NetDoctorReport,
    PermissionsSnapshot, ToastPayload, circle_preset_desc, circle_preset_label,
    command_outcome_label, format_bytes, format_time_hms, mime_types_label, parked_status_label,
    platform_enum_label, platform_label, relation_label, relation_short_desc,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum DropAction {
    PublishTable { circle_id: String },
    BlockedEmptyTable,
    DirectSend { target: Option<String> },
}

fn classify_drop_action(
    active_tab: NavTab,
    table_circle_choice: &str,
    file_target_choice: &str,
) -> DropAction {
    if active_tab == NavTab::Table {
        if table_circle_choice.is_empty() {
            DropAction::BlockedEmptyTable
        } else {
            DropAction::PublishTable {
                circle_id: table_circle_choice.to_owned(),
            }
        }
    } else {
        DropAction::DirectSend {
            target: (!file_target_choice.is_empty()).then(|| file_target_choice.to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NavTab {
    Desk,
    Table,
    Share,
    Agent,
    Security,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Crossing,
    Permissions,
    Updates,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentSubTab {
    Screen,
    Mcp,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CircleJoinRole {
    Personal,
    Shared,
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
    agent_sub_tab: AgentSubTab,
    appearance: Appearance,
    appearance_hydrated: bool,
    appearance_dirty: bool,
    selected_peer_id: Option<String>,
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
    pending_circle_invite_role: Option<(String, CircleJoinRole)>,
    table_circle_choice: String,
    table_note_input: String,
    table_text_input: String,
    file_target_choice: String,
    clip_target_choice: Option<UiTarget>,
    clip_text_input: String,
    pending_approve_circles: Option<(String, Vec<String>)>,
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
            agent_sub_tab: AgentSubTab::Screen,
            appearance: Appearance::System,
            appearance_hydrated: false,
            appearance_dirty: false,
            selected_peer_id: None,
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
            pending_circle_invite_role: None,
            table_circle_choice: String::new(),
            table_note_input: String::new(),
            table_text_input: String::new(),
            file_target_choice: String::new(),
            clip_target_choice: None,
            clip_text_input: String::new(),
            pending_approve_circles: None,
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
                            self.table_thumbs.clear();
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
                    cid.clone_into(&mut self.table_circle_choice);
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
                if let Some(text) = data.get("text").and_then(Value::as_str) {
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
            self.table_circle_choice = next.circles.first().map_or_default(|c| c.circle_id.clone());
        }

        if !self.appearance_hydrated {
            self.appearance_hydrated = true;
            self.appearance = theme_str_to_appearance(&next.theme);
            self.appearance_dirty = true;
        }

        // Live-sync permission policy whenever the backend policy changes (e.g. MCP quick switch or CLI)
        if self.policy_synced_snapshot.as_ref() != Some(&next.permission_policy) {
            self.policy_synced_snapshot = Some(next.permission_policy.clone());
            self.policy_draft = next.permission_policy.clone();
            self.policy_roots_input = next.permission_policy.allowed_file_roots.join(", ");
        }

        if self.logs.is_empty() && !next.recent_logs.is_empty() {
            self.logs.clone_from(&next.recent_logs);
        }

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

        if let Some(ref ft) = next.file_target_device_id {
            self.file_target_choice.clone_from(ft);
        } else if let Some(first) = next.connected_peers.first() {
            self.file_target_choice = first.device.id.as_str().to_owned();
        } else {
            self.file_target_choice.clear();
        }

        let clip_valid = match &self.clip_target_choice {
            Some(UiTarget::Local) => true,
            Some(UiTarget::Peer(id)) => next
                .connected_peers
                .iter()
                .any(|p| p.device.id.as_str() == id),
            None => false,
        };
        if !clip_valid {
            self.clip_target_choice =
                Some(next.connected_peers.first().map_or(UiTarget::Local, |p| {
                    UiTarget::Peer(p.device.id.as_str().to_owned())
                }));
        }

        let exec_targets = build_exec_target_options(&next);
        if !exec_targets
            .iter()
            .any(|(v, _)| *v == self.exec_target_choice)
        {
            self.exec_target_choice = exec_targets.first().map_or_default(|(v, _)| v.clone());
        }

        self.viewer.sync_target_from_snapshot(&next);
        self.drawer.sync_from_snapshot(&next);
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
            .item(TrayItem::new(MENU_ID_SHOW, "打开主窗口"))
            .item(TrayItem::new(MENU_ID_TABLE_DRAWER, "打开共享茶几悬浮抽屉"))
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

    fn set_appearance(&mut self, appearance: Appearance) {
        self.appearance = appearance;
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

    fn open_remote_viewer(&mut self, target: Option<UiTarget>) {
        if let Some(t) = target {
            self.viewer.select_target(t);
        } else {
            self.viewer.sync_target_from_snapshot(&self.snap);
        }
        self.open_viewer_requested = true;
        if let Some(cmd) = self.viewer.request_capture(None) {
            self.send(cmd);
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
            self.active_tab = NavTab::Agent;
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
                    "agent" => ("去远程页", ToastNav::Agent),
                    "security" => ("去安全页", ToastNav::Security),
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

    fn current_drop_action(&self) -> DropAction {
        classify_drop_action(
            self.active_tab,
            &self.table_circle_choice,
            &self.file_target_choice,
        )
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
        if self.appearance_dirty {
            self.appearance_dirty = false;
            ui.set_appearance(self.appearance);
        }

        self.handle_toast_navigation(ui);
        self.flush_toasts(ui);

        // Context-aware file drag-and-drop: branch on the active page first so drops on
        // an empty Shared Coffee Table never silently leak to an individual peer.
        let dropped: Vec<String> = ui
            .dropped_files()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        if !dropped.is_empty() {
            match self.current_drop_action() {
                DropAction::PublishTable { circle_id } => {
                    let note = self.table_note();
                    let drop_pos = self.main_table_board.pointer_to_drop_norm(ui.pointer());
                    self.send(UiCommand::PublishTableFiles {
                        circle_id,
                        paths: dropped,
                        note,
                        drop_pos,
                    });
                }
                DropAction::BlockedEmptyTable => {
                    ui.toast("尚未加入共享圈")
                        .description("请先创建或加入一个共享圈，再把文件拖到共享茶几。")
                        .warning();
                }
                DropAction::DirectSend { target } => {
                    self.send(UiCommand::SendFiles {
                        target_device_id: target,
                        edge: None,
                        paths: dropped,
                    });
                }
            }
        } else if let Some(text) = ui.dropped_text() {
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && let DropAction::PublishTable { circle_id } = self.current_drop_action()
            {
                let note = self.table_note();
                let drop_pos = self.main_table_board.pointer_to_drop_norm(ui.pointer());
                self.send(UiCommand::PublishTableText {
                    circle_id,
                    text: trimmed.to_owned(),
                    note,
                    drop_pos,
                });
            }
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
                    .bg(theme.surface)
                    .children(|ui| {
                        self.render_topbar(ui);

                        if hovering_files {
                            let (target_label, is_warn) = match self.current_drop_action() {
                                DropAction::PublishTable { .. } => (
                                    format!(
                                        "松开鼠标即可将文件放到共享茶几「{}」",
                                        self.active_circle_name()
                                    ),
                                    false,
                                ),
                                DropAction::BlockedEmptyTable => (
                                    "当前尚未加入共享圈：请先创建或加入共享圈后再拖放文件到茶几"
                                        .to_owned(),
                                    true,
                                ),
                                DropAction::DirectSend { target: None } => (
                                    "请先连接设备后再拖入文件（或切换到「共享茶几」投放）"
                                        .to_owned(),
                                    true,
                                ),
                                DropAction::DirectSend { target: Some(t) } => {
                                    (format!("松开鼠标即可发送文件至「{t}」"), false)
                                }
                            };
                            ui.container(Style::row().w_fill().px(20).pt(10))
                                .children(|ui| {
                                    if is_warn {
                                        ui.alert(&target_label).warning();
                                    } else {
                                        ui.alert(&target_label).primary();
                                    }
                                });
                        }

                        self.render_global_banners(ui);

                        ui.key(self.active_tab, |ui| {
                            ui.scroll().w_fill().h(Sizing::FILL).children(|ui| {
                                ui.column()
                                    .w_fill()
                                    .px(26)
                                    .pt(14)
                                    .pb(24)
                                    .gap(18)
                                    .children(|ui| match self.active_tab {
                                        NavTab::Desk => self.render_tab_desk(ui),
                                        NavTab::Table => self.render_shared_table_card(ui),
                                        NavTab::Share => self.render_tab_share(ui),
                                        NavTab::Agent => self.render_tab_agent(ui),
                                        NavTab::Security => self.render_tab_security(ui),
                                        NavTab::Settings => self.render_tab_settings(ui),
                                    });
                            });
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
                    ui.image(wordmark(theme.is_dark())).size(124, 40);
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
                "设备与屏幕",
                IconName::Monitor,
                self.snap.connected_peers.len(),
            ),
            (
                NavTab::Table,
                "共享茶几",
                IconName::Coffee,
                self.snap.shared_table_items.len(),
            ),
            (
                NavTab::Share,
                "文件与剪贴板",
                IconName::Folder,
                self.snap.parked_shelf.len(),
            ),
            (NavTab::Agent, "远程与 AI", IconName::Terminal, 0),
            (
                NavTab::Security,
                "共享圈与安全",
                IconName::ShieldCheck,
                self.snap.pending_inbound.len() + self.snap.pending_circle_invites.len(),
            ),
            (
                NavTab::Settings,
                "设置与诊断",
                IconName::Settings,
                usize::from(
                    self.snap.permissions.needs_accessibility_prompt
                        && !self.snap.permissions.accessibility,
                ),
            ),
        ];
        ui.column().w_fill().gap(5).children(|ui| {
            for (tab, label, icon, count) in items {
                if tab == NavTab::Desk || tab == NavTab::Security {
                    ui.row()
                        .px(10)
                        .pt(if tab == NavTab::Desk { 0 } else { 16 })
                        .pb(3)
                        .children(|ui| {
                            ui.text(if tab == NavTab::Desk {
                                "工作区"
                            } else {
                                "管理"
                            })
                            .text_sm()
                            .muted();
                        });
                }
                let selected = self.active_tab == tab;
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
                        let item = ui.sidebar_item(&mut self.active_tab, tab, label).icon(icon);
                        if count > 0 {
                            item.badge(if tab == NavTab::Settings {
                                "!".to_owned()
                            } else {
                                count.to_string()
                            });
                        }
                    },
                );
            }
        });
    }

    fn render_topbar(&mut self, ui: &mut Ui<'_>) {
        let title = match self.active_tab {
            NavTab::Desk => "设备与屏幕",
            NavTab::Table => "共享茶几",
            NavTab::Share => "文件与剪贴板",
            NavTab::Agent => "远程与 AI",
            NavTab::Security => "共享圈与安全",
            NavTab::Settings => "设置与诊断",
        };
        ui.row()
            .w_fill()
            .px(26)
            .pt(22)
            .pb(4)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text(title).text_size(23).font_bold();
                ui.spacer();
                match self.active_tab {
                    NavTab::Desk => {
                        if ui
                            .button("添加设备")
                            .icon(IconName::Plus)
                            .primary()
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
                    NavTab::Agent if self.agent_sub_tab == AgentSubTab::Screen => {
                        if ui
                            .button("独立窗口")
                            .icon(IconName::WindowRestore)
                            .outline()
                            .clicked()
                        {
                            self.open_remote_viewer(None);
                        }
                    }
                    NavTab::Table => {
                        if ui.button("收件箱").icon(IconName::Inbox).ghost().clicked() {
                            self.send(UiCommand::OpenInbox);
                        }
                        if ui
                            .button("打开抽屉")
                            .icon(IconName::WindowRestore)
                            .outline()
                            .clicked()
                        {
                            self.open_pinned_table_drawer();
                        }
                    }
                    NavTab::Security => {
                        if ui
                            .button("创建共享圈")
                            .icon(IconName::Plus)
                            .primary()
                            .clicked()
                        {
                            self.open_create_circle_wizard();
                        }
                    }
                    NavTab::Settings => self.render_settings_actions(ui),
                    NavTab::Agent => {}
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
            if self
                .pending_circle_invite_role
                .as_ref()
                .is_none_or(|(id, _)| id != &inv.pending_invite_id)
            {
                self.pending_circle_invite_role =
                    Some((inv.pending_invite_id.clone(), CircleJoinRole::Personal));
            }
            let owner_text = if inv.inviter_owner.trim().is_empty() {
                inv.inviter_device_id.clone()
            } else {
                format!("{}（{}）", inv.inviter_owner, inv.inviter_device_id)
            };
            let addr_suffix = if inv.remote_addr.trim().is_empty() {
                String::new()
            } else {
                format!(" · {}", inv.remote_addr)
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
                            ui.text(format!("收到共享圈邀请：「{}」", inv.circle_name))
                                .text_sm()
                                .font_bold()
                                .truncate()
                                .tooltip(&inv.circle_name);
                            ui.badge(circle_preset_label(inv.preset)).primary();
                        });
                        ui.text(format!(
                            "邀请人：{owner_text}{addr_suffix} · 配对码 {}",
                            inv.inviter_fingerprint
                        ))
                        .text_sm()
                        .mono()
                        .muted();
                        if let Some((_, ref mut role)) = self.pending_circle_invite_role {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.radio(
                                    role,
                                    CircleJoinRole::Personal,
                                    "我的个人设备（推荐，仅共享茶几，不跨屏且剪贴板隔离）",
                                );
                                ui.radio(
                                    role,
                                    CircleJoinRole::Shared,
                                    "公共 / 共享设备（允许对方跨屏操控本机，剪贴板隔离）",
                                );
                            });
                        }
                        let as_shared_device = self
                            .pending_circle_invite_role
                            .as_ref()
                            .is_some_and(|(_, r)| *r == CircleJoinRole::Shared);
                        ui.row().gap(8).children(|ui| {
                            if ui.button("接受并加入").primary().small().clicked() {
                                respond_cmd = Some(UiCommand::RespondCircleInvite {
                                    pending_invite_id: inv.pending_invite_id.clone(),
                                    accept: true,
                                    as_shared_device,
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
                self.pending_circle_invite_role = None;
                self.send(cmd);
            }
        } else {
            self.pending_circle_invite_role = None;
        }

        // Pending inbound peer approval banner (highlights suggested_relation + explicit circle binding)
        if let Some(pending) = self.snap.pending_inbound.first().cloned() {
            if self
                .pending_approve_circles
                .as_ref()
                .is_none_or(|(id, _)| id != &pending.pending_id)
            {
                self.pending_approve_circles = Some((
                    pending.pending_id.clone(),
                    pending.suggested_circles.clone(),
                ));
            }
            let local_circles = self.snap.circles.clone();
            let owner_suffix = if pending.owner_label.trim().is_empty() {
                String::new()
            } else {
                format!(" · 归属: {}", pending.owner_label)
            };
            let suggested = pending.suggested_relation;
            let mut approve_cmd: Option<UiCommand> = None;
            let mut reject_cmd: Option<UiCommand> = None;

            ui.row()
                .w_fill()
                .px(20)
                .pt(10)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(8)
                        .rounded(10)
                        .bg(theme.accent.alpha(0.11))
                        .border(1, theme.accent.alpha(0.38))
                        .children(|ui| {
                            ui.column()
                                .w_fill()
                                .gap(10)
                                .children(|ui| {
                                    ui.column().gap(4).w_fill().children(|ui| {
                                        ui.text(format!(
                                            "新设备请求连接：{}（{} · {}{}）· 配对码 {}",
                                            pending.device_id,
                                            platform_enum_label(pending.platform),
                                            pending.remote_addr,
                                            owner_suffix,
                                            pending.fingerprint,
                                        ))
                                        .text_sm()
                                        .font_semibold();
                                        ui.text(
                                            "我的设备：跨屏+自动剪贴板  ·  共享设备：仅跨屏，剪贴板隔离  ·  仅共享茶几：只互传，不控屏",
                                        )
                                        .text_sm()
                                        .muted();
                                    });
                                    let chosen_circles = self
                                        .pending_approve_circles
                                        .as_ref()
                                        .map_or_else(Vec::new, |(_, c)| c.clone());
                                    ui.row().gap(6).children(|ui| {
                                        for (rel, label) in [
                                            (PeerRelation::Personal, "我的设备"),
                                            (PeerRelation::SharedDevice, "共享设备"),
                                            (PeerRelation::CircleMember, "仅共享茶几"),
                                        ] {
                                            let is_rec = rel == suggested;
                                            let btn_text = if is_rec {
                                                format!("{label}（推荐）")
                                            } else {
                                                label.to_owned()
                                            };
                                            let clicked = if is_rec {
                                                ui.button(&btn_text)
                                                    .primary()
                                                    .small()
                                                    .tooltip(relation_short_desc(rel))
                                                    .clicked()
                                            } else {
                                                ui.button(&btn_text)
                                                    .outline()
                                                    .small()
                                                    .tooltip(relation_short_desc(rel))
                                                    .clicked()
                                            };
                                            if clicked {
                                                approve_cmd =
                                                    Some(UiCommand::ApprovePendingInbound {
                                                        pending_id: pending.pending_id.clone(),
                                                        remember: true,
                                                        relation: rel,
                                                        circle_ids: chosen_circles.clone(),
                                                    });
                                            }
                                        }
                                        if ui.button("拒绝").danger().small().clicked() {
                                            reject_cmd = Some(UiCommand::RejectPendingInbound {
                                                pending_id: pending.pending_id.clone(),
                                            });
                                        }
                                    });
                                });

                            if !local_circles.is_empty()
                                && let Some((_, ref mut selected)) = self.pending_approve_circles
                            {
                                ui.collapsible("为共享设备或茶几成员选择共享圈").default_open(true).children(|ui| {
                                    ui.scroll().w_fill().h((local_circles.len() as f32 * 32.0).min(100.0)).children(|ui|{
                                    for c in &local_circles {
                                        let mut checked =
                                            selected.iter().any(|x| x == &c.circle_id);
                                        if ui.checkbox(&mut checked, &c.name).changed() {
                                            if checked {
                                                if !selected.contains(&c.circle_id) {
                                                    selected.push(c.circle_id.clone());
                                                }
                                            } else {
                                                selected.retain(|x| x != &c.circle_id);
                                            }
                                        }
                                    }
                                    });
                                });
                            }
                        });
                });

            if let Some(cmd) = approve_cmd {
                self.pending_approve_circles = None;
                self.send(cmd);
            } else if let Some(cmd) = reject_cmd {
                self.pending_approve_circles = None;
                self.send(cmd);
            }
        } else {
            self.pending_approve_circles = None;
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

        // Remote focus active banner (only visible while cursor is actually on a remote peer)
        if !self.snap.active_focus.is_empty()
            && self.snap.active_focus != self.snap.local_id()
            && !self.snap.connected_peers.is_empty()
        {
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
                        .text_sm()
                        .font_semibold();
                        if ui
                            .button("收回焦点（双击 Esc）")
                            .outline()
                            .small()
                            .clicked()
                        {
                            self.send(UiCommand::EmergencyEscape);
                        }
                    });
            });
        }
    }

    fn render_tab_desk(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        if self.snap.connected_peers.is_empty() {
            ui.column()
                .w_fill()
                .py(38)
                .gap(10)
                .rounded(16)
                .bg(theme.background)
                .items_center()
                .children(|ui| {
                    ui.row().gap(12).items_center().children(|ui| {
                        for (icon, size) in [
                            (IconName::Laptop, 54),
                            (IconName::ArrowLeftRight, 22),
                            (IconName::Monitor, 54),
                        ] {
                            ui.icon(icon).size(size).text_color(brand_ink(&theme));
                        }
                    });
                    ui.text("用一套键鼠，操作多台设备")
                        .text_size(18)
                        .font_semibold();
                    ui.text("在同一局域网的另一台设备上打开 Unbezel，即可自动发现并一键连接。")
                        .muted();
                });
        } else {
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

            self.render_connected_devices(ui);
        }
        let nearby: Vec<_> = self
            .snap
            .discovered_peers
            .iter()
            .filter(|d| {
                !self
                    .snap
                    .connected_peers
                    .iter()
                    .any(|c| c.device.id.as_str() == d.id)
            })
            .cloned()
            .collect();
        if !nearby.is_empty() || self.snap.connected_peers.is_empty() {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                ui.text("附近设备").text_size(16).font_semibold();
                ui.text(if self.snap.listening {
                    "自动发现中"
                } else {
                    "本机已暂停广播"
                })
                .muted()
                .text_sm();
            });
            if nearby.is_empty() {
                ui.text("暂未发现设备，请确认两台设备连接到同一网络。")
                    .muted();
            }
            for peer in nearby {
                self.render_discovered_peer_row(ui, &peer);
            }
        }
    }

    fn render_connected_devices(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().items_center().children(|ui| {
            ui.text("已连接设备").text_size(16).font_semibold();
            ui.spacer();
            ui.text("连按两次 Esc 收回键鼠").muted().text_sm();
        });
        ui.column().w_fill().gap(8).children(|ui| {
            if let Some(local) = &self.snap.local_device {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(12)
                    .py(5)
                    .children(|ui| {
                        device_label(
                            ui,
                            local,
                            "本机",
                            self.snap.active_focus == self.snap.local_id(),
                        );
                    });
            }
            for peer in self.snap.connected_peers.clone() {
                let id = peer.device.id.as_str();
                let relation = self.snap.peer_relation(id);
                ui.separator();
                ui.key(id, |ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .gap(10)
                        .py(5)
                        .children(|ui| {
                            let detail =
                                format!("{} · {:.1} ms", relation_label(relation), peer.rtt_ms);
                            device_label(ui, &peer.device, &detail, self.snap.active_focus == id);
                            if ui.button("看画面").ghost().small().clicked() {
                                self.open_remote_viewer(Some(UiTarget::Peer(id.to_owned())));
                            }
                            if ui.button("传文件").outline().small().clicked() {
                                id.clone_into(&mut self.file_target_choice);
                                self.send(UiCommand::SetFileTarget {
                                    device_id: id.to_owned(),
                                });
                                self.active_tab = NavTab::Share;
                            }
                            self.render_device_menu(ui, id, relation);
                        });
                });
            }
        });
    }

    fn render_device_menu(&mut self, ui: &mut Ui<'_>, id: &str, relation: PeerRelation) {
        let more = ui
            .button("更多操作")
            .icon(IconName::More)
            .icon_only()
            .ghost()
            .small()
            .tooltip("更多操作")
            .response();
        ui.dropdown_menu(&more).children(|ui| {
            if ui.menu_item("在画布中选中").clicked() {
                self.selected_peer_id = Some(id.to_owned());
            }
            if relation != PeerRelation::CircleMember && ui.menu_item("切换键鼠焦点").clicked()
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
                if ui.menu_item(format!("移至本机{label}")).clicked() {
                    self.send(UiCommand::PlacePeerRelative {
                        device_id: id.to_owned(),
                        edge: edge.to_owned(),
                    });
                }
            }
            if !self.snap.circles.is_empty() {
                let peer_fp = self.snap.peer_fingerprints.get(id).cloned();
                let circles_to_invite: Vec<_> = self
                    .snap
                    .circles
                    .iter()
                    .filter(|c| {
                        let already_granted_non_personal = relation != PeerRelation::Personal
                            && peer_fp.as_deref().is_some_and(|fp| {
                                self.snap
                                    .peer_profiles
                                    .get(&fp.to_ascii_uppercase())
                                    .is_some_and(|p| p.policy.circle_ids.contains(&c.circle_id))
                            });
                        !already_granted_non_personal
                    })
                    .cloned()
                    .collect();
                if !circles_to_invite.is_empty() {
                    ui.menu_separator();
                    for c in circles_to_invite {
                        if ui.menu_item(format!("邀请加入「{}」", c.name)).clicked() {
                            self.send(UiCommand::InvitePeerToCircle {
                                circle_id: c.circle_id,
                                device_id: id.to_owned(),
                                addr: None,
                                fingerprint: peer_fp.clone(),
                            });
                        }
                    }
                }
            }
            ui.menu_separator();
            if ui.menu_item("断开连接").danger().clicked() {
                self.send(UiCommand::DisconnectPeer {
                    device_id: id.to_owned(),
                });
            }
        });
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
                .p(10)
                .gap(8)
                .bg(theme.muted)
                .rounded(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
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
                        } else {
                            ui.text(if peer.fingerprint.is_empty() {
                                peer.addr.clone()
                            } else {
                                format!("{} · 配对码 {}", peer.addr, peer.fingerprint)
                            })
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                        }
                    });

                    if version_incompatible {
                        let _ = ui.button("版本不兼容").outline().small().disabled(true);
                    } else {
                        let circles = self.snap.circles.clone();
                        ui.row().gap(6).items_center().children(|ui| {
                            if !circles.is_empty() {
                                let pending_any =
                                    self.snap.pending_outbound_circle_invites.iter().any(|inv| {
                                        inv.target_device_id == peer.id
                                            || (!peer.fingerprint.is_empty()
                                                && inv
                                                    .target_fingerprint
                                                    .eq_ignore_ascii_case(&peer.fingerprint))
                                    });
                                if circles.len() == 1 {
                                    let only = &circles[0];
                                    let btn_label = if pending_any {
                                        "等待确认…"
                                    } else {
                                        "邀入圈"
                                    };
                                    if ui
                                        .button(btn_label)
                                        .ghost()
                                        .small()
                                        .disabled(pending_any)
                                        .tooltip(format!(
                                            "直接邀请「{}」加入共享圈「{}」",
                                            peer.id, only.name
                                        ))
                                        .clicked()
                                    {
                                        self.send(UiCommand::InvitePeerToCircle {
                                            circle_id: only.circle_id.clone(),
                                            device_id: peer.id.clone(),
                                            addr: Some(peer.addr.clone()),
                                            fingerprint: (!peer.fingerprint.is_empty())
                                                .then(|| peer.fingerprint.clone()),
                                        });
                                    }
                                } else {
                                    let inv_trigger = ui
                                        .button(if pending_any {
                                            "等待确认…"
                                        } else {
                                            "邀入圈"
                                        })
                                        .ghost()
                                        .small()
                                        .tooltip("直接向该设备发送共享圈邀请")
                                        .response();
                                    ui.dropdown_menu(&inv_trigger).children(|ui| {
                                        for c in &circles {
                                            if ui
                                                .menu_item(format!("邀请加入「{}」", c.name))
                                                .clicked()
                                            {
                                                self.send(UiCommand::InvitePeerToCircle {
                                                    circle_id: c.circle_id.clone(),
                                                    device_id: peer.id.clone(),
                                                    addr: Some(peer.addr.clone()),
                                                    fingerprint: (!peer.fingerprint.is_empty())
                                                        .then(|| peer.fingerprint.clone()),
                                                });
                                            }
                                        }
                                    });
                                }
                            }
                            if ui.button("连接").outline().small().clicked() {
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
                    }
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_share(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        let peers: Vec<_> = self
            .snap
            .connected_peers
            .iter()
            .map(|p| {
                let id = p.device.id.as_str().to_owned();
                (id.clone(), id)
            })
            .collect();
        ui.row().w_fill().gap(12).items_center().children(|ui| {
            ui.text("发送至").font_semibold();
            if peers.is_empty() {
                ui.text("暂无已连接设备").muted();
                if ui
                    .button("添加设备")
                    .icon(IconName::Plus)
                    .primary()
                    .clicked()
                {
                    self.open_add_device_dialog = true;
                }
            } else if ui
                .select(&mut self.file_target_choice, &peers)
                .w(225)
                .changed()
            {
                self.send(UiCommand::SetFileTarget {
                    device_id: self.file_target_choice.clone(),
                });
            }
        });
        let connected = peers.iter().any(|(id, _)| id == &self.file_target_choice);
        ui.column()
            .w_fill()
            .py(24)
            .gap(9)
            .rounded(16)
            .bg(theme.background)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Upload)
                    .size(34)
                    .text_color(brand_ink(&theme));
                ui.text(if connected {
                    "拖入文件，发送到所选设备"
                } else {
                    "连接设备后即可发送文件"
                })
                .text_size(16)
                .font_semibold();
                ui.text(if connected {
                    "对方确认接收后开始传输"
                } else {
                    "在另一台设备上打开 Unbezel，然后添加设备。"
                })
                .muted()
                .text_sm();
                if connected
                    && ui
                        .button("选择文件")
                        .icon(IconName::FolderOpen)
                        .primary()
                        .clicked()
                {
                    self.send(UiCommand::PickAndSendFiles {
                        target_device_id: Some(self.file_target_choice.clone()),
                        edge: None,
                    });
                }
            });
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
                ui.text("在「我的设备」间复制和粘贴文本或图片。加入共享圈不会自动共享个人剪贴板。")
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
                let targets = build_target_options(&self.snap);
                ui.row()
                    .w_fill()
                    .pt(6)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.select(&mut self.clip_target_choice, &targets)
                            .small()
                            .w(130);
                        ui.text_input(&mut self.clip_text_input)
                            .placeholder("输入或读取目标设备的文本剪贴板")
                            .w(Sizing::FILL)
                            .small();
                        if ui.button("写入").outline().small().clicked()
                            && let Some(target) = self.clip_target_choice.clone()
                        {
                            self.send(UiCommand::ClipboardWrite {
                                target,
                                text: self.clip_text_input.clone(),
                            });
                        }
                        if ui.button("读取").outline().small().clicked()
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

    fn clear_table_positions(&mut self) {
        self.main_table_board.clear_optimistic_positions();
        self.drawer.board.clear_optimistic_positions();
        self.snap.table_item_positions.clear();
        self.send(UiCommand::ClearTableItemPositions);
    }

    fn render_table_toolbar(&mut self, ui: &mut Ui<'_>) {
        let opts: Vec<_> = self
            .snap
            .circles
            .iter()
            .map(|c| {
                (
                    c.circle_id.clone(),
                    format!("{}（{}）", c.name, circle_preset_label(c.preset)),
                )
            })
            .collect();
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.select(&mut self.table_circle_choice, &opts).w(168);
            if ui
                .button("邀请成员")
                .icon(IconName::UserPlus)
                .ghost()
                .clicked()
            {
                self.open_invite_circle_modal(self.table_circle_choice.clone());
            }
            ui.spacer();
            if !self.snap.table_item_positions.is_empty()
                && ui
                    .button("整理")
                    .icon(IconName::Layers)
                    .ghost()
                    .tooltip("重置所有共享圈的卡片位置，按网格排列")
                    .clicked()
            {
                self.clear_table_positions();
            }
            let folder = ui
                .button("文件夹")
                .icon(IconName::FolderPlus)
                .outline()
                .clicked();
            let files = ui
                .button("放文件")
                .icon(IconName::Upload)
                .primary()
                .clicked();
            if files || folder {
                self.send(UiCommand::PickTableFiles {
                    circle_id: self.table_circle_choice.clone(),
                    note: self.table_note(),
                    pick_folder: folder,
                });
            }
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
            ui.text_input(&mut self.table_note_input)
                .placeholder("附加备注（可选）")
                .tooltip("备注会随文件、文件夹或便签一起分享")
                .w(158);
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
                        ui.text("先创建共享圈，或等待局域网邀请")
                            .text_size(16)
                            .font_bold();
                        ui.text("和家人或同事共享文件、照片和便签，各自剪贴板保持独立。创建后可直接选择局域网设备发送邀请。")
                            .muted();
                        ui.row().gap(8).pt(6).children(|ui| {
                            if ui
                                .button("创建共享圈")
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
            let height = (ui.window_size().1 - 252.0).clamp(260.0, 760.0);
            let _ = render_coffee_table_canvas(
                ui,
                &self.snap,
                active_cid,
                height,
                ui.files_hovering() || ui.text_hovering(),
                None,
                &self.table_thumbs,
                &mut self.main_table_board,
                &mut board_cmds,
                &mut board_feedback,
            );
            for cmd in board_cmds {
                self.send(cmd);
            }
            if let Some(msg) = board_feedback {
                ui.toast(&msg).success();
            }
            if count > 0 || !self.snap.shelf_files.is_empty() {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.text(format!("{count} 项")).text_sm().font_semibold();
                    ui.text("拖入文件即可分享，拖动卡片可调整位置")
                        .text_sm()
                        .muted();
                    ui.spacer();
                    if let Some(latest) = self.snap.shelf_files.first()
                        && ui
                            .button("显示最近下载")
                            .icon(IconName::FolderOpen)
                            .ghost()
                            .small()
                            .tooltip(&latest.relative_path)
                            .clicked()
                    {
                        self.send(UiCommand::RevealFile { id: latest.id });
                    }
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
                    ui.text("共享茶几悬浮抽屉").font_semibold();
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
                    .aria_label("抽屉显示方式")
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
                            .aria_label("抽屉停靠位置")
                            .children(|group| {
                                group.item(Edge::Left, "左侧");
                                group.item(Edge::Top, "顶部");
                                group.item(Edge::Right, "右侧");
                            });
                    });
                    if self.snap.circles.is_empty() {
                        ui.text("加入共享圈后显示悬浮入口。").text_sm().muted();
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

    fn render_tab_agent(&mut self, ui: &mut Ui<'_>) {
        ui.segmented(&mut self.agent_sub_tab)
            .aria_label("远程工具")
            .children(|group| {
                group
                    .item(AgentSubTab::Screen, "远程画面")
                    .icon(IconName::Monitor);
                group
                    .item(AgentSubTab::Shell, "远程终端")
                    .icon(IconName::Terminal);
                group.item(AgentSubTab::Mcp, "AI 接入").icon(IconName::Code);
            });
        match self.agent_sub_tab {
            AgentSubTab::Screen => self.render_remote_screen(ui),
            AgentSubTab::Shell => self.render_agent_shell_card(ui),
            AgentSubTab::Mcp => self.render_agent_mcp_card(ui),
        }
    }

    fn render_remote_screen(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let targets = build_target_options(&self.snap);
        let mut viewer_cmds = Vec::new();
        if let Some(cmd) = self.viewer.poll_scheduled_capture(ui) {
            viewer_cmds.push(cmd);
        }

        ui.column().w_fill().gap(12).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("目标设备").font_semibold();
                        if ui
                            .select(&mut self.viewer.target, &targets)
                            .small()
                            .w(194)
                            .changed()
                        {
                            self.viewer.clear_frame_state();
                        }
                        ui.segmented(&mut self.viewer.click_mode)
                            .small()
                            .children(|s| {
                                s.item(ClickMode::Left, "左键");
                                s.item(ClickMode::Double, "双击");
                                s.item(ClickMode::Right, "右键");
                            });
                    });

                    if self.viewer.last_frame.is_some()
                        && ui
                            .button(if self.viewer.in_flight {
                                "获取中…"
                            } else {
                                "刷新画面"
                            })
                            .outline()
                            .small()
                            .disabled(self.viewer.in_flight || self.viewer.target.is_none())
                            .clicked()
                        && let Some(cmd) = self.viewer.request_capture(None)
                    {
                        viewer_cmds.push(cmd);
                    }
                });

            ui.container(
                Style::column()
                    .w_fill()
                    .p(12)
                    .bg(if self.viewer.last_frame.is_some() {
                        Color::hex(0x0D111A)
                    } else {
                        theme.background
                    })
                    .rounded(10)
                    .items_center()
                    .justify_center(),
            )
            .children(|ui| {
                let max_width = (ui.available_width() - 24.0).clamp(120.0, 960.0);
                let max_height = (ui.window_size().1 - 310.0).clamp(200.0, 600.0);
                render_interactive_frame_surface(
                    ui,
                    &self.snap,
                    &mut self.viewer,
                    max_width,
                    max_height,
                    false,
                    &mut viewer_cmds,
                );
            });

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let resp = ui
                    .text_input(&mut self.viewer.type_input)
                    .placeholder("输入文本发送到目标设备（支持中文输入，按 Enter 立即发送）")
                    .w(Sizing::FILL)
                    .small()
                    .response();
                let clicked = ui
                    .button("发送文本")
                    .outline()
                    .small()
                    .disabled(self.viewer.target.is_none())
                    .clicked();
                if (resp.submitted() || clicked)
                    && !self.viewer.type_input.is_empty()
                    && let Some(target) = self.viewer.target.clone()
                {
                    let text = std::mem::take(&mut self.viewer.type_input);
                    viewer_cmds.push(UiCommand::RemoteType { target, text });
                    self.viewer.schedule_post_action_refresh();
                }
            });
        });

        for cmd in viewer_cmds {
            self.send(cmd);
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

                let mut allow_agent = self.snap.allow_agent;
                if render_pref_switch(
                    ui,
                    "允许本机被远端查看画面与自动化操控",
                    "开启后，独立画面窗口及授权的 CLI / MCP 可截屏、输入和读取受限目录；更细粒度的开关可在「共享圈与安全」调整。",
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
                        ui.text("3. 如果要操作远端设备的屏幕或执行命令，请在目标设备的「共享圈与安全」中按需勾选对应权限。")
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
                            ui.text("远程命令执行").font_semibold();
                            ui.text("直接返回退出码与命令输出，无需模拟打字（支持已连接设备直连终端或 ~/.ssh/config 主机）")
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
                        .outline()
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

        // Card 1: Shared Circles (clean list; creation & joining live in guided modals!)
        ui.column().w_fill().gap(10).children(|ui| {
            ui.text("我的共享圈").text_size(16).font_semibold();
            ui.text("共享圈内可互传文件和便签，个人剪贴板保持独立。")
                .text_sm()
                .muted();
            if self.snap.circles.is_empty() {
                ui.text("创建共享圈后，可直接选择局域网内的设备发送邀请，或等待他人邀请你加入。")
                    .muted();
            }
            for circle in self.snap.circles.clone() {
                ui.key(&circle.circle_id, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.row()
                            .p(10)
                            .rounded(12)
                            .bg(brand_wash(&theme))
                            .children(|ui| {
                                ui.icon(IconName::Users)
                                    .size(20)
                                    .text_color(brand_ink(&theme));
                            });
                        ui.column().w(Sizing::FILL).gap(3).children(|ui| {
                            ui.text(&circle.name).font_semibold().truncate();
                            let count = self
                                .snap
                                .peer_profiles
                                .values()
                                .filter(|p| p.policy.circle_ids.contains(&circle.circle_id))
                                .count();
                            let preset = circle_preset_label(circle.preset);
                            ui.text(if count == 0 {
                                preset.to_owned()
                            } else {
                                format!("{preset} · 已授权 {count} 台设备")
                            })
                            .text_sm()
                            .muted();
                        });
                        if ui.button("打开茶几").ghost().small().clicked() {
                            self.table_circle_choice.clone_from(&circle.circle_id);
                            self.active_tab = NavTab::Table;
                        }
                        if ui.button("邀请成员").outline().small().clicked() {
                            self.open_invite_circle_modal(circle.circle_id.clone());
                        }
                        if confirm_removal(
                            ui,
                            "退出",
                            &circle.circle_id,
                            &circle.name,
                            "退出后将无法访问这个共享圈的茶几。",
                        ) {
                            self.send(UiCommand::LeaveCircle {
                                circle_id: circle.circle_id.clone(),
                            });
                        }
                    });
                });
            }
        });
        ui.separator();
        // Card 2: Trusted Devices & Per-Peer Relationship (compact dropdown + Revoke)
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
            (PeerRelation::Personal, "我的设备（跨屏+剪贴板）"),
            (PeerRelation::SharedDevice, "共享设备（仅跨屏）"),
            (PeerRelation::CircleMember, "仅共享茶几（不跨屏）"),
        ];

        ui.column().w_fill().gap(10).children(|ui| {
            ui.column().gap(2).children(|ui| {
                ui.text("已配对设备").text_size(16).font_semibold();
                ui.text("修改设备权限后立即生效。").text_sm().muted();
            });

            if trusted.is_empty() {
                ui.text("暂无已配对设备，在「设备与屏幕」连接并信任设备后会显示在此。")
                    .text_sm()
                    .muted();
            } else {
                for (fp, dev_id) in trusted {
                    let norm_fp = fp.to_ascii_uppercase();
                    let profile_opt = self.snap.peer_profiles.get(&norm_fp).cloned();
                    let mut current_rel = profile_opt
                        .as_ref()
                        .map_or(PeerRelation::Personal, |p| p.relation);
                    let granted_circles = profile_opt
                        .as_ref()
                        .map_or_default(|p| p.granted_circles.clone());
                    let local_circles = self.snap.circles.clone();
                    ui.key(&fp, |ui| {
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(8)
                            .bg(theme.muted)
                            .rounded(8)
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .gap(10)
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                            ui.text(&dev_id).font_semibold().truncate();
                                            ui.text(format!("配对码 {fp}"))
                                                .text_sm()
                                                .mono()
                                                .muted();
                                        });
                                        ui.row().gap(8).items_center().children(|ui| {
                                            if ui
                                                .select(&mut current_rel, &rel_options)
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
                                            if confirm_removal(
                                                ui,
                                                "撤销配对",
                                                &fp,
                                                &dev_id,
                                                "再次连接此设备时需要重新配对。",
                                            ) {
                                                self.send(UiCommand::RevokeTrustedPeer {
                                                    fingerprint: fp.clone(),
                                                });
                                            }
                                        });
                                    });
                                if current_rel != PeerRelation::Personal
                                    && !local_circles.is_empty()
                                {
                                    ui.column().w_fill().gap(6).children(|ui| {
                                        ui.text("可访问的共享圈").text_sm().muted();
                                        for c in &local_circles {
                                            let mut allowed =
                                                granted_circles.contains(&c.circle_id);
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
                    });
                }
            }
        });

        ui.separator();
        // Card 3: Granular Remote & Automation Capability Authorization (single source of truth, live-synced!)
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
        });
        ui.separator();

        // Card 4: Callers & Audit
        let callers = self.snap.callers.clone();
        let records = self.snap.activity_records.clone();
        ui.column().w_fill().gap(10).children(|ui| {
            ui.text("AI / CLI 调用端与活动记录")
                .text_size(16)
                .font_semibold();
            if callers.is_empty() {
                ui.text("暂无外部 CLI 或 MCP 客户端调用记录")
                    .text_sm()
                    .muted();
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
                (SettingsTab::Updates, "更新"),
                (SettingsTab::Diagnostics, "网络与日志"),
            ],
        );
        match self.settings_tab {
            SettingsTab::General => self.render_general(ui),
            SettingsTab::Crossing => self.render_crossing(ui),
            SettingsTab::Permissions => self.render_permissions(ui),
            SettingsTab::Updates => self.render_update_management_card(ui),
            SettingsTab::Diagnostics => self.render_diagnostics(ui),
        }
    }

    fn render_crossing(&mut self, ui: &mut Ui<'_>) {
        ui.text("跨屏控制").text_size(16).font_semibold();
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
                theme: None,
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
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text("外观").text_size(16).font_semibold();
                let mut appearance = self.appearance;
                if ui
                    .segmented(&mut appearance)
                    .aria_label("外观")
                    .children(|group| {
                        group.item(Appearance::System, "跟随系统");
                        group.item(Appearance::Light, "浅色");
                        group.item(Appearance::Dark, "深色");
                    })
                {
                    self.set_appearance(appearance);
                }
            });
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
                                        theme: None,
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
                            ui.text("本机归属称呼").text_sm().muted();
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
                        theme: None,
                    });
                }

                let mut is_shared = self.snap.device_mode == DeviceMode::Shared;
                if render_pref_switch(
                    ui,
                    "设为公共 / 共享设备",
                    "适用于客厅主机或团队测试机：允许共享圈成员排队跨屏操控，自动隔离剪贴板",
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
                } else {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text("Windows 防火墙与 UAC 说明").font_semibold();
                                ui.text("首次连接请在防火墙弹窗勾选「专用网络」允许访问；操作管理员窗口时请以管理员身份运行 Unbezel。")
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
                    ui.text("本机局域网直连信息").font_semibold();
                    ui.text("同一局域网设备通常会自动出现在「附近设备」中；若跨网段或未自动发现，可在另一台设备输入下方地址直连。")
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
                    ui.text("手动输入地址连接").font_semibold();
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
        let mut confirm_connect: Option<(String, String, bool)> = None;
        let mut close_pair = false;

        ui.dialog(DIALOG_PAIR)
            .title("核对设备配对码")
            .children(|ui| {
                if let Some(ref mut pair) = self.pending_pair {
                    ui.column().w_fill().gap(12).children(|ui| {
                        ui.text(format!(
                            "即将连接 {}（{} · {}），请确认对方左下角显示的配对码一致：",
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
                                    .w_fill()
                                    .text_align(cpui::Align::Center)
                                    .text_size(18)
                                    .font_bold()
                                    .mono()
                                    .selectable();
                            });
                        ui.checkbox(&mut pair.remember, "记住此设备，下次自动重连不再提示");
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

    #[allow(clippy::too_many_lines)]
    fn render_create_circle_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut close_circle = false;
        let step = self.circle_dialog_step.clone();
        let dialog_title = match step {
            CircleDialogStep::Create => "创建共享圈",
            CircleDialogStep::Invite { .. } => "邀请成员加入共享圈",
        };

        ui.dialog(DIALOG_CREATE_CIRCLE)
            .title(dialog_title)
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| match step {
                    CircleDialogStep::Create => {
                        ui.text("选择共享场景，圈内成员可共用共享茶几传文件与文字，各自剪贴板默认完全隔离。")
                            .text_sm()
                            .muted();

                        let presets = [
                            (CirclePreset::Home, "家庭共享圈", "我家"),
                            (CirclePreset::Team, "团队协作圈", "开发团队"),
                            (CirclePreset::Guest, "临时共享桌 (24h)", "临时茶几"),
                        ];
                        for (preset, title, default_name) in presets {
                            let selected = self.circle_preset_choice == preset;
                            ui.column()
                                .w_fill()
                                .p(10)
                                .gap(4)
                                .bg(if selected {
                                    theme.accent.alpha(0.10)
                                } else {
                                    theme.muted
                                })
                                .border(
                                    1,
                                    if selected {
                                        theme.accent.alpha(0.45)
                                    } else {
                                        theme.border
                                    },
                                )
                                .rounded(8)
                                .children(|ui| {
                                    if ui
                                        .radio(&mut self.circle_preset_choice, preset, title)
                                        .changed()
                                    {
                                        default_name.clone_into(&mut self.circle_name_input);
                                    }
                                    ui.text(circle_preset_desc(preset)).text_sm().muted();
                                });
                        }

                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("共享圈名称").text_sm().muted();
                            ui.text_input(&mut self.circle_name_input)
                                .placeholder("例如：我家 / 设计组 / 会议临时桌")
                                .w(Sizing::FILL)
                                .small();
                        });

                        ui.row().w_fill().justify_end().gap(8).children(|ui| {
                            if ui.button("取消").outline().small().clicked() {
                                close_circle = true;
                            }
                            if ui.button("创建并邀请设备").primary().small().clicked() {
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
                                ui.badge(circle_preset_label(c.preset)).primary();
                            });
                            ui.text("直接选择下方局域网设备发送邀请，对方点击顶部横幅确认后即可共享茶几。")
                                .text_sm()
                                .muted();

                            let connected = self.snap.connected_peers.clone();
                            let nearby: Vec<_> = self
                                .snap
                                .discovered_peers
                                .iter()
                                .filter(|d| {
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
                                        ui.text("暂未发现同一局域网内的其他设备")
                                            .font_semibold()
                                            .text_sm();
                                        ui.text("请确认对方已打开 Unbezel 并处于同一 Wi-Fi / 局域网，设备出现后可随时回来邀请。")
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
                                                            ui.badge("已在圈内").success();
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
                                                local_proto > 0 && peer_proto != local_proto;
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
                                                            ui.badge("已在圈内").success();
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
                                    if ui.button("去共享茶几").ghost().small().clicked() {
                                        self.table_circle_choice.clone_from(&c.circle_id);
                                        self.active_tab = NavTab::Table;
                                        close_circle = true;
                                    }
                                    if ui.button("完成").primary().small().clicked() {
                                        close_circle = true;
                                    }
                                });
                        } else {
                            ui.text("未找到该共享圈").text_sm().muted();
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
        let latest_ver = self.snap.latest_available_version();
        let upgradable = self.snap.upgradable_device_count();
        let busy = self.snap.any_update_busy();
        let installing = self.snap.any_update_installing();
        let local_only = upgradable == 1 && self.snap.local_update.available_version.is_some();
        let notes = self
            .snap
            .local_update
            .release_notes
            .as_deref()
            .or_else(|| {
                self.snap
                    .peer_updates
                    .values()
                    .find_map(|u| u.release_notes.as_deref())
            })
            .unwrap_or_default()
            .trim();
        let dialog_title = latest_ver
            .as_deref()
            .filter(|v| v.len() <= 28)
            .map_or_else(|| "版本更新".to_owned(), |ver| format!("版本更新 · v{ver}"));
        let has_peers = self
            .snap
            .connected_peers
            .iter()
            .any(|peer| self.snap.is_peer_personal(peer.device.id.as_str()));

        ui.dialog(DIALOG_UPDATE)
            .title(&dialog_title)
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    if upgradable > 0 || installing {
                        let hint = if has_peers {
                            "在线的个人设备会分别下载并校验更新，重启后自动重连。"
                        } else {
                            "更新完成后 Unbezel 将自动重启，并重新连接设备。"
                        };
                        ui.text(hint).w_fill().text_sm().muted();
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
                        self.render_space_update_device_rows(ui, upgradable > 1);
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
                                    .disabled(busy)
                                    .clicked()
                                {
                                    self.send(UiCommand::CheckForUpdates {
                                        manual: true,
                                        include_peers: true,
                                    });
                                }
                                if !busy
                                    && let Some(ref ver) = latest_ver
                                    && upgradable > 0
                                    && ui.button("跳过此版本").ghost().small().clicked()
                                {
                                    self.send(UiCommand::SkipUpdateVersion {
                                        version: ver.clone(),
                                    });
                                    close_update = true;
                                }
                            });
                            ui.row().gap(8).children(|ui| {
                                if ui.button("关闭").outline().small().clicked() {
                                    close_update = true;
                                }
                                if upgradable > 0 || installing {
                                    let action_label = if installing {
                                        "正在更新…".to_owned()
                                    } else if upgradable > 1 {
                                        format!("更新全部 ({upgradable} 台)")
                                    } else if local_only {
                                        "立即更新并重启".to_owned()
                                    } else {
                                        "更新在线设备".to_owned()
                                    };
                                    if ui
                                        .button(&action_label)
                                        .primary()
                                        .small()
                                        .disabled(busy)
                                        .clicked()
                                    {
                                        self.send(if local_only {
                                            UiCommand::StartLocalUpdate
                                        } else {
                                            UiCommand::StartSpaceUpdateAll
                                        });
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
        let installing = self.snap.any_update_installing();
        let checking = self.snap.local_update.stage == UpdateStage::Checking;
        let has_unskipped = self.snap.has_unskipped_update();
        let latest_ver = self.snap.latest_available_version();
        let upgradable = self.snap.upgradable_device_count();

        ui.row()
            .w_fill()
            .h(30)
            .px(4)
            .items_center()
            .justify_between()
            .gap(6)
            .children(|ui| {
                if installing {
                    let progress_label = if self.snap.local_update.stage.is_busy() {
                        format!(
                            "更新中 · {}",
                            format_update_status_brief(&self.snap.local_update)
                        )
                    } else {
                        "正在同步更新…".to_owned()
                    };
                    if ui
                        .button(&progress_label)
                        .primary()
                        .small()
                        .w_fill()
                        .clicked()
                    {
                        self.open_update_dialog = true;
                    }
                } else if has_unskipped && let Some(ref ver) = latest_ver {
                    let label = if upgradable > 1 {
                        format!("更新 {upgradable} 台设备")
                    } else if ver.len() <= 12 {
                        format!("更新至 v{ver}")
                    } else {
                        "查看版本更新".to_owned()
                    };
                    if ui
                        .button(&label)
                        .primary()
                        .small()
                        .w_fill()
                        .tooltip(format!("可更新至 v{ver}"))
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
        let latest_ver = self.snap.latest_available_version();
        let upgradable = self.snap.upgradable_device_count();
        let busy = self.snap.any_update_busy();
        let has_personal_peers = self
            .snap
            .connected_peers
            .iter()
            .any(|p| self.snap.is_peer_personal(p.device.id.as_str()));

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
                            let versions = if let Some(ver) = &latest_ver {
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
                                .disabled(busy)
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
                                    format!("更新全部 ({upgradable} 台)")
                                } else if upgradable == 1 {
                                    "立即更新".to_owned()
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

                if has_personal_peers || upgradable > 0 || self.snap.any_update_installing() {
                    self.render_space_update_device_rows(ui, upgradable > 1);
                }

                ui.collapsible("高级更新偏好").children(|ui| {
                    ui.column().w_fill().gap(10).pt(8).children(|ui| {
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
                            "允许我的其他设备触发本机更新",
                            "开启后，你的其他个人设备可一键发起本机更新；共享圈外人始终无权触发。",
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

    fn render_space_update_device_rows(&self, ui: &mut Ui<'_>, show_local_action: bool) {
        let latest = self.snap.latest_available_version();
        let local = &self.snap.local_update;
        let can_update_local = show_local_action
            && local.self_update_supported
            && !local.stage.is_busy()
            && local.available_version.is_some();
        ui.column().w_fill().gap(6).children(|ui| {
            if update_device_row(
                ui,
                self.snap.local_id(),
                platform_label(&self.snap.os),
                Some(local),
                true,
                can_update_local.then_some("仅更新本机"),
            ) {
                self.send(UiCommand::StartLocalUpdate);
            }
            for peer in &self.snap.connected_peers {
                let id = peer.device.id.as_str();
                if !self.snap.is_peer_personal(id) {
                    continue;
                }
                let status = self.snap.peer_updates.get(id);
                let can_update = status.is_some_and(|st| {
                    st.self_update_supported
                        && !st.stage.is_busy()
                        && (st.available_version.is_some()
                            || latest
                                .as_deref()
                                .is_some_and(|v| updater::is_newer_version(&st.current_version, v)))
                });
                ui.key(id, |ui| {
                    if update_device_row(
                        ui,
                        id,
                        platform_enum_label(Some(peer.device.platform)),
                        status,
                        false,
                        can_update.then_some("更新此设备"),
                    ) {
                        self.send(UiCommand::TriggerPeerUpdate {
                            device_id: id.to_owned(),
                        });
                    }
                });
            }
            for (id, st) in &self.snap.peer_updates {
                if st.stage == UpdateStage::Restarting
                    && !self
                        .snap
                        .connected_peers
                        .iter()
                        .any(|p| p.device.id.as_str() == id)
                {
                    ui.key(id, |ui| {
                        update_device_row(
                            ui,
                            id,
                            platform_enum_label(Some(st.platform)),
                            Some(st),
                            false,
                            None,
                        );
                    });
                }
            }
        });
    }
}

impl App for UnbezelApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == viewer_window() {
            ui.set_appearance(self.appearance);
            let mut cmds = Vec::new();
            render_viewer_window(ui, &self.snap, &mut self.viewer, &mut cmds);
            for cmd in cmds {
                self.send(cmd);
            }
            return;
        }
        if ui.window() == drawer_window() {
            ui.set_appearance(self.appearance);
            let mut cmds = Vec::new();
            let mut open_full = false;
            let mut close_drawer = false;
            render_table_drawer(
                ui,
                &self.snap,
                &self.table_thumbs,
                &mut self.drawer,
                &mut cmds,
                &mut open_full,
                &mut close_drawer,
            );
            for cmd in cmds {
                if matches!(cmd, UiCommand::ClearTableItemPositions) {
                    self.clear_table_positions();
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
            self.table_circle_choice.clone_from(&self.drawer.circle_id);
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
                        &unbezel_themes(),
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
    for peer in &snap.connected_peers {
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

fn theme_str_to_appearance(s: &str) -> Appearance {
    match s {
        "light" => Appearance::Light,
        "dark" => Appearance::Dark,
        _ => Appearance::System,
    }
}

const fn appearance_to_theme_str(a: Appearance) -> &'static str {
    match a {
        Appearance::System => "auto",
        Appearance::Light => "light",
        Appearance::Dark => "dark",
    }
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

fn wordmark(dark: bool) -> &'static Bitmap {
    use std::sync::OnceLock;
    static LIGHT: OnceLock<Bitmap> = OnceLock::new();
    static DARK: OnceLock<Bitmap> = OnceLock::new();
    let (slot, bytes): (_, &[u8]) = if dark {
        (
            &DARK,
            include_bytes!("../../../assets/brand/png/horizontal-white.png"),
        )
    } else {
        (
            &LIGHT,
            include_bytes!("../../../assets/brand/png/horizontal.png"),
        )
    };
    slot.get_or_init(|| Bitmap::from_png(bytes).expect("embedded Unbezel wordmark"))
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
    ui.text(&name).font_semibold().truncate().tooltip(&name);
    ui.badge(platform_label(&peer.platform));
    if peer.device_mode == DeviceMode::Shared {
        ui.badge("共享设备").warning();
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

fn unbezel_themes() -> (Theme, Theme) {
    let controls = |theme: Theme| Theme {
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
        ..theme
    };
    let light = Theme {
        background: Color::hex(0xF7F9FC),
        foreground: Color::hex(0x14161C),
        muted_foreground: Color::hex(0x667085),
        surface: Color::hex(0xFFFFFF),
        muted: Color::hex(0xF0F3F9),
        border: Color::hex(0xE5E9F0),
        border_strong: Color::hex(0xD0D5DD),
        ..controls(Theme::light().with_accent(Color::hex(0x284EF5)))
    };
    let dark = Theme {
        background: Color::hex(0x0F1218),
        surface: Color::hex(0x161B24),
        muted: Color::hex(0x1C2330),
        border: Color::hex(0x252C3B),
        border_strong: Color::hex(0x343E52),
        ..controls(Theme::dark().with_accent(Color::hex(0x375BED)))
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

// Keep variable-width names and versions in the flexible column. Badges and actions
// have short, fixed labels so they remain reachable even inside a narrow dialog.
fn update_device_row(
    ui: &mut Ui<'_>,
    name: &str,
    platform: &str,
    status: Option<&DeviceUpdateStatus>,
    local: bool,
    action: Option<&str>,
) -> bool {
    let theme = ui.theme();
    let mut clicked = false;
    ui.row()
        .w_fill()
        .p(10)
        .gap(10)
        .rounded(9)
        .bg(theme.muted)
        .items_center()
        .children(|ui| {
            ui.column().w(Sizing::FILL).gap(3).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text(name).font_semibold().truncate().tooltip(name);
                    if local {
                        ui.badge("本机");
                    }
                });
                if let Some(st) = status {
                    let mut versions = format!("{platform} · v{}", st.current_version);
                    if let Some(next) = &st.available_version {
                        versions.push_str(" → v");
                        versions.push_str(next);
                    }
                    ui.text(&versions)
                        .text_sm()
                        .muted()
                        .truncate()
                        .tooltip(&versions);
                    if st.stage == UpdateStage::Downloading {
                        ui.text(format_download_detail(st))
                            .text_sm()
                            .muted()
                            .w_fill();
                    } else if let Some(msg) = &st.message
                        && st
                            .available_version
                            .as_deref()
                            .is_none_or(|v| msg.strip_prefix("可更新至 v") != Some(v))
                    {
                        ui.text(msg).text_sm().muted().w_fill().selectable();
                    }
                } else {
                    ui.text(format!("{platform} · 检查更新以获取版本信息"))
                        .text_sm()
                        .muted()
                        .w_fill();
                }
            });
            if let Some(st) = status {
                render_update_stage_badge(ui, st);
            } else {
                ui.badge("版本未知");
            }
            if let Some(label) = action {
                clicked = ui.button(label).outline().small().clicked();
            }
        });
    clicked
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

#[cfg(test)]
mod tests {
    use super::*;

    // Use the rendered bounds so the test also accounts for CPUI's own dialog padding.
    fn check_dialog_layout(app: &mut UnbezelApp, actions: &[&str]) -> f64 {
        use cpui::accesskit::Role;
        let mut theme = unbezel_themes().0;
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
        let actions = ["重新检查", "跳过此版本", "关闭", "立即更新并重启"];
        app.open_update_dialog = true;
        let short = check_dialog_layout(&mut app, &actions);
        app.snap.local_update.release_notes = Some("修复窗口布局。\n".repeat(24));
        app.open_update_dialog = true;
        let long = check_dialog_layout(&mut app, &actions);
        assert!(short + 40. < long, "short {short}, long {long}");

        // A long list of reconnecting devices must not push the footer out of view.
        for i in 0..8 {
            app.snap.peer_updates.insert(
                format!("设备 {i}"),
                DeviceUpdateStatus {
                    stage: UpdateStage::Restarting,
                    ..Default::default()
                },
            );
        }
        app.open_update_dialog = true;
        check_dialog_layout(&mut app, &["关闭"]);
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
    fn drop_on_empty_table_never_falls_through_to_direct_peer() {
        // Connected peer selected as file_target_choice, but active view is empty Shared Coffee Table.
        let action = classify_drop_action(NavTab::Table, "", "peer-mac");
        assert_eq!(action, DropAction::BlockedEmptyTable);
    }

    #[test]
    fn drop_on_active_table_publishes_to_selected_circle() {
        let action = classify_drop_action(NavTab::Table, "circle-home", "peer-mac");
        assert_eq!(
            action,
            DropAction::PublishTable {
                circle_id: "circle-home".to_owned()
            }
        );
    }

    #[test]
    fn drop_on_direct_or_desk_tab_routes_to_direct_send() {
        let action = classify_drop_action(NavTab::Share, "circle-home", "peer-win");
        assert_eq!(
            action,
            DropAction::DirectSend {
                target: Some("peer-win".to_owned())
            }
        );

        let desk_action = classify_drop_action(NavTab::Desk, "", "");
        assert_eq!(desk_action, DropAction::DirectSend { target: None });
    }
}
