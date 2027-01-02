#![recursion_limit = "256"]
#![allow(clippy::unreadable_literal)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod control_banner;
mod delivery;
mod desk;
mod local_screen;
mod notify_hud;
mod otp_hud;
mod paste_hud;
mod remote_viewer;
mod slide_viewport;
mod stage;
mod state;
mod switcher;
mod table_drag;
mod table_drawer;
mod updater;

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use cpui::{
    App, AppControl, Appearance, Bitmap, Color, IconName, Options, Rect, Sizing, Theme, Ui, Window,
};
use cpui_desktop::{Tray, TrayEvent, TrayItem, TrayMenu};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use unbezel_proto::{
    CirclePreset, DeviceUpdateStatus, Edge, PermissionPolicy, Platform, UpdateStage,
};
use unbezel_runtime::{
    CrossingMode, DiagnosticBundleReport, RuntimeTrafficSnapshot, TraceStatus,
};

use crate::backend::{
    LaunchOptions, NotifyHudDismissEvent, SecretRelayToken, SecretRelayUri, TraySnapshot,
    UiCommand, UiEventSink, UiPushEvent, UiTarget, spawn_backend,
};
use crate::config::{DrawerMode, WorkspaceModePref, default_inbox_dir};
use crate::control_banner::{
    ControlBannerState, control_banner_window, control_banner_window_options,
    render_control_banner_window, render_inline_host_control_banner,
};
use crate::notify_hud::{
    NotifyHudState, notify_hud_window, notify_hud_window_options, render_notify_hud,
    should_suppress_peer_notification,
};
use crate::otp_hud::{
    OtpHudState, current_local_pointer_hint, otp_hud_window, otp_hud_window_options,
    render_otp_hud,
};
use crate::remote_viewer::{
    LiveRefreshRate, RemoteTransitionPhase, RemoteViewerState, StreamResolutionPreset,
    build_target_options, is_phone_platform, is_phone_target, phone_target_aspect,
    render_viewer_window_with_focus, viewer_window, viewer_window_options,
};
use crate::slide_viewport::{
    EdgeGlowState, SlidePhase, SlidePresentation, SlideReturnStripState, SlideViewportState,
    current_pointer_monitor_index, edge_glow_portal_window_options, edge_glow_window,
    is_local_return_edge_occupied, render_edge_glow_window, render_slide_return_strip_window,
    render_slide_viewport_window_with_focus, slide_return_strip_window,
    slide_return_strip_window_options, slide_viewport_window_for, slide_viewport_window_options,
};
#[cfg(test)]
use crate::remote_viewer::render_viewer_window;
#[cfg(test)]
use crate::slide_viewport::edge_glow_window_options;
use crate::stage::StageDragState;
use crate::state::{
    AppSnapshot, CommandResultInfo, DiscoveredPeerInfo, LogEntryInfo, NetDoctorReport,
    PermissionsSnapshot, RelayProbeSnapshot, ToastPayload, command_outcome_label, format_bytes,
    format_rtt_ms, format_time_hms, mime_types_label, parked_status_label, platform_enum_label,
    platform_label,
};
use crate::switcher::{
    SpaceSwitcherState, SwitcherAction, render_space_switcher_window_for_active, switcher_window,
    switcher_window_options,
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
const MENU_ID_SWITCHER: &str = "tray_switcher";
const MENU_ID_WORKSPACE_MODE: &str = "tray_workspace_mode";
const MENU_ID_PULL_SCREEN: &str = "tray_pull_screen";
const MENU_ID_PEER_PREFIX: &str = "tray_peer:";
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
const DIALOG_REMOVE_PERSONAL: &str = "remove_personal_device";

cpui::actions! {
    enum ToastNav {
        Desk = "toast-nav-desk",
        Table = "toast-nav-table",
        Share = "toast-nav-share",
        Agent = "toast-nav-agent",
        Settings = "toast-nav-settings",
        Relay = "toast-nav-relay",
        Permissions = "toast-nav-permissions",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NavTab {
    Desk,
    Table,
    Share,
    Terminal,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Relay,
    Crossing,
    Permissions,
    Access,
    Updates,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayModeChoice {
    Custom,
    Official,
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
    relay_fingerprint: Option<String>,
}

impl PendingPairModal {
    fn new(peer: &DiscoveredPeerInfo) -> Self {
        Self {
            peer_id: peer.id.clone(),
            platform: platform_label(&peer.platform).to_owned(),
            addr: peer.addr.clone(),
            fingerprint: peer.fingerprint.clone(),
            relay_fingerprint: peer.relay_fingerprint.clone(),
        }
    }

    fn still_nearby(&self, snap: &AppSnapshot) -> bool {
        !snap.personal_blocked
            && snap.discovered_peers.iter().any(|peer| {
                (peer.supports_tables || peer.relay_fingerprint.is_some())
                    && peer.id == self.peer_id
                    && peer.addr == self.addr
                    && peer.relay_fingerprint == self.relay_fingerprint
                    && peer.fingerprint.eq_ignore_ascii_case(&self.fingerprint)
                    && (snap.protocol_version == 0
                        || peer.protocol_version == snap.protocol_version)
            })
    }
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
    stage_drag: StageDragState,
    local_screen: local_screen::LocalScreen,
    visibility_choice: String,

    // Dedicated independent Remote Screen Viewer window & per-monitor borderless Edge Slide-In Viewports
    viewer: RemoteViewerState,
    viewer_window_open: bool,
    close_viewer_requested: bool,
    slide_viewports: BTreeMap<usize, SlideViewportState>,
    slide_viewport_open_presentations: BTreeMap<usize, SlidePresentation>,
    slide_focus_requested_monitor: Option<usize>,
    active_slide_focus_monitor: Option<usize>,
    edge_glow: EdgeGlowState,
    edge_glow_open_key: Option<(Edge, usize, Rect, bool)>,
    edge_glow_reopens_in_burst: u32,
    edge_glow_last_reopen_log: Option<Instant>,
    slide_return_strip: SlideReturnStripState,
    slide_return_strip_open_key: Option<(usize, usize, Edge)>,
    local_os_monitors: Vec<Rect>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    local_os_monitor_scales: Vec<f32>,
    local_snapshot_req_id: u64,
    local_snapshot_reqs: HashMap<u64, usize>,

    // Global Space Switcher overlay (`Option/Alt + Space`, tray, or header button)
    switcher: SpaceSwitcherState,
    thumbnail_worker: remote_viewer::SwitcherThumbnailWorker,
    switcher_window_open: bool,
    open_switcher_requested: bool,
    close_switcher_requested: bool,

    // Form inputs & transient UI states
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
    show_table_note_composer: bool,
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
    diag_exporting: bool,
    last_diag_export: Option<DiagnosticBundleReport>,
    trace_status: TraceStatus,
    traffic_summary: RuntimeTrafficSnapshot,
    edge_approach_started: Option<(usize, String, Instant)>,
    recent_edge_approach_ended: Option<(usize, String, Instant, Instant)>,
    edge_approach_burst: Option<(usize, String, Instant, u32, Instant)>,
    pending_slide_startups: BTreeMap<usize, (String, Instant, u64)>,
    pending_slide_edge_bursts: BTreeMap<usize, (u32, u64, u32)>,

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
    pending_remove_personal: Option<(String, String)>,
    open_remove_personal_dialog: bool,
    update_manifest_input: String,
    update_manifest_synced: String,

    // WAN Relay settings form & probe state (never stores plaintext token across snapshots)
    relay_mode_choice: RelayModeChoice,
    relay_uri_input: String,
    relay_addr_input: String,
    relay_addr_synced: String,
    relay_pin_input: String,
    relay_pin_synced: String,
    relay_name_input: String,
    relay_name_synced: String,
    relay_token_input: String,
    relay_probe_running: bool,
    relay_probe_report: Option<RelayProbeSnapshot>,
    pending_copy_relay_uri: Option<SecretRelayUri>,

    // Floating Shared Coffee Table drawer window & main spatial board state
    drawer: TableDrawerState,
    drawer_open_edge: Option<Edge>,
    open_drawer_requested: bool,
    close_drawer_requested: bool,
    open_full_table_requested: bool,
    main_table_board: CoffeeTableBoardState,
    table_chrome_h: f32,
    table_thumbs: HashMap<String, Vec<Bitmap>>,

    // Floating cursor-side SMS OTP HUD window state
    otp_hud: OtpHudState,
    open_otp_hud_requested: bool,

    paste: Option<paste_hud::PasteHud>,

    // Floating primary top-right stacked cross-device notification HUD window state
    notify_hud: NotifyHudState,
    open_notify_hud_requested: bool,
    close_notify_hud_requested: bool,

    // Controlled-side floating top-center remote control banner window state
    control_banner: ControlBannerState,

    // Quiet background UI main-thread stall watchdog (enabled only during live desktop runs)
    watchdog: Option<unbezel_runtime::MainThreadWatchdog>,
}

impl UnbezelApp {
    #[allow(clippy::too_many_lines)]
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
                update_in_progress: false,
                workspace_mode: WorkspaceModePref::Desk,
                reachable_peers: Vec::new(),
            },
            hide_main_requested: false,
            open_viewer_requested: false,
            quit_requested: false,
            snap: AppSnapshot::default(),
            active_tab: NavTab::Desk,
            settings_tab: SettingsTab::General,
            show_table_members: false,
            selected_peer_id: None,
            stage_drag: StageDragState::default(),
            local_screen: local_screen::LocalScreen::default(),
            visibility_choice: "discoverable".to_owned(),
            viewer: RemoteViewerState::default(),
            viewer_window_open: false,
            close_viewer_requested: false,
            slide_viewports: BTreeMap::new(),
            slide_viewport_open_presentations: BTreeMap::new(),
            slide_focus_requested_monitor: None,
            active_slide_focus_monitor: None,
            edge_glow: EdgeGlowState::default(),
            edge_glow_open_key: None,
            edge_glow_reopens_in_burst: 0,
            edge_glow_last_reopen_log: None,
            slide_return_strip: SlideReturnStripState::default(),
            slide_return_strip_open_key: None,
            local_os_monitors: Vec::new(),
            local_os_monitor_scales: Vec::new(),
            local_snapshot_req_id: 0,
            local_snapshot_reqs: HashMap::new(),
            switcher: SpaceSwitcherState::default(),
            thumbnail_worker: remote_viewer::SwitcherThumbnailWorker::new(),
            switcher_window_open: false,
            open_switcher_requested: false,
            close_switcher_requested: false,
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
            show_table_note_composer: false,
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
            diag_exporting: false,
            last_diag_export: None,
            trace_status: TraceStatus::default(),
            traffic_summary: RuntimeTrafficSnapshot::default(),
            edge_approach_started: None,
            recent_edge_approach_ended: None,
            edge_approach_burst: None,
            pending_slide_startups: BTreeMap::new(),
            pending_slide_edge_bursts: BTreeMap::new(),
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
            pending_remove_personal: None,
            open_remove_personal_dialog: false,
            update_manifest_input: String::new(),
            update_manifest_synced: String::new(),
            relay_mode_choice: RelayModeChoice::Custom,
            relay_uri_input: String::new(),
            relay_addr_input: String::new(),
            relay_addr_synced: String::new(),
            relay_pin_input: String::new(),
            relay_pin_synced: String::new(),
            relay_name_input: String::new(),
            relay_name_synced: String::new(),
            relay_token_input: String::new(),
            relay_probe_running: false,
            relay_probe_report: None,
            pending_copy_relay_uri: None,
            drawer: TableDrawerState::default(),
            drawer_open_edge: None,
            open_drawer_requested: false,
            close_drawer_requested: false,
            open_full_table_requested: false,
            main_table_board: CoffeeTableBoardState::default(),
            table_chrome_h: 0.0,
            table_thumbs: HashMap::new(),
            otp_hud: OtpHudState::default(),
            open_otp_hud_requested: false,
            paste: None,
            notify_hud: NotifyHudState::default(),
            open_notify_hud_requested: false,
            close_notify_hud_requested: false,
            control_banner: ControlBannerState::default(),
            watchdog: None,
        }
    }

    fn enable_watchdog(&mut self) {
        if self.watchdog.is_none() {
            self.watchdog = Some(unbezel_runtime::MainThreadWatchdog::spawn_ui_default());
        }
    }

    fn send(&self, cmd: UiCommand) {
        let _ = self.backend_tx.send(cmd);
    }

    fn dismiss_notifications_for_peer(&mut self, peer_id: &str) {
        if self.notify_hud.dismiss_all_from_peer(peer_id) > 0 && self.notify_hud.is_empty() {
            self.close_notify_hud_requested = true;
            self.open_notify_hud_requested = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn slide_viewport(&self, monitor_index: usize) -> Option<&SlideViewportState> {
        self.slide_viewports.get(&monitor_index)
    }

    pub(crate) fn slide_viewport_mut(&mut self, monitor_index: usize) -> &mut SlideViewportState {
        let trace_status = self.trace_status.clone();
        let traffic_summary = self.traffic_summary.clone();
        self.slide_viewports
            .entry(monitor_index)
            .or_insert_with(|| {
                let mut vp = SlideViewportState {
                    monitor_index,
                    ..SlideViewportState::default()
                };
                vp.viewer.trace_status = trace_status;
                vp.viewer.traffic_summary = traffic_summary;
                vp
            })
    }

    fn is_slide_viewport_visible_on(&self, monitor_index: usize) -> bool {
        self.slide_viewports
            .get(&monitor_index)
            .is_some_and(SlideViewportState::is_visible)
    }

    fn has_any_visible_slide_viewport(&self) -> bool {
        self.slide_viewports.values().any(SlideViewportState::is_visible)
    }

    fn slide_monitor_for_peer(&self, peer_id: &str) -> Option<usize> {
        if let Some((&idx, _)) = self
            .slide_viewports
            .iter()
            .find(|(_, vp)| vp.is_visible() && vp.active_peer_id() == Some(peer_id))
        {
            return Some(idx);
        }
        self.slide_viewports
            .iter()
            .find(|(_, vp)| vp.parked_peer_id() == Some(peer_id))
            .map(|(&idx, _)| idx)
    }

    fn target_monitor_for_manual_entry(&self) -> usize {
        if let Some(idx) = current_pointer_monitor_index(&self.local_os_monitors) {
            return idx;
        }
        0
    }

    pub(crate) fn is_viewing_remote_peer(&self, id: &str) -> bool {
        if self
            .slide_viewports
            .values()
            .any(|vp| vp.active_peer_id() == Some(id))
        {
            return true;
        }
        self.viewer_window_open && self.viewer.target == Some(UiTarget::Peer(id.to_owned()))
    }

    fn active_remote_screen_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .slide_viewports
            .values()
            .filter_map(|vp| vp.active_peer_id().map(str::to_owned))
            .collect();
        if self.viewer_window_open
            && let Some(UiTarget::Peer(ref id)) = self.viewer.target
            && !ids.iter().any(|existing| existing == id)
        {
            ids.push(id.clone());
        }
        ids
    }

    fn active_remote_screen_id(&self) -> Option<&str> {
        if let Some(idx) = self.active_slide_focus_monitor
            && let Some(id) = self
                .slide_viewports
                .get(&idx)
                .and_then(SlideViewportState::active_peer_id)
        {
            return Some(id);
        }
        if let Some(id) = self
            .slide_viewports
            .values()
            .find_map(SlideViewportState::active_peer_id)
        {
            return Some(id);
        }
        if self.viewer_window_open
            && let Some(UiTarget::Peer(ref id)) = self.viewer.target
        {
            return Some(id.as_str());
        }
        None
    }

    /// Releases keyboard passthrough, relative pointer lock, and active mouse drags on every
    /// remote window OTHER than the one about to claim focus, preserving `InputFocus.tla`'s
    /// single-owner invariant across concurrent multi-monitor viewports.
    fn release_other_remote_kb_focus(
        &mut self,
        keep_slide_monitor: Option<usize>,
        keep_standalone_viewer: bool,
    ) {
        let mut release_cmds = Vec::new();
        for (&idx, vp) in &mut self.slide_viewports {
            if Some(idx) == keep_slide_monitor {
                continue;
            }
            if vp.viewer.kb_passthrough_active
                || vp.viewer.relative_pointer_lock
                || vp.viewer.drag_left_down
                || vp.viewer.drag_middle_down
            {
                release_cmds.extend(vp.viewer.release_all_control_now());
            } else {
                vp.viewer.kb_passthrough_target = None;
            }
        }
        if !keep_standalone_viewer {
            if self.viewer.kb_passthrough_active
                || self.viewer.relative_pointer_lock
                || self.viewer.drag_left_down
                || self.viewer.drag_middle_down
            {
                release_cmds.extend(self.viewer.release_all_control_now());
            } else {
                self.viewer.kb_passthrough_target = None;
            }
        }
        for cmd in release_cmds {
            self.send(cmd);
        }
    }

    /// Enforces single-source `slide_audio_follow` across concurrent `FullDisplay` slide viewports:
    /// mutes every non-focused `FullDisplay` slide viewport and unmutes only `focused_monitor`
    /// (respecting `user_muted_override` and leaving `PhoneDrawer` manual mute untouched).
    fn sync_multi_viewport_audio_follow(&mut self, focused_monitor: usize) {
        if !self.snap.slide_audio_follow {
            return;
        }
        let mut audio_cmds = Vec::new();
        for (&idx, vp) in &mut self.slide_viewports {
            if idx == focused_monitor {
                continue;
            }
            if vp.presentation == SlidePresentation::FullDisplay && vp.viewer.is_remote_target() {
                vp.audio_follow_active = false;
                if !vp.viewer.audio_muted {
                    vp.viewer.audio_muted = true;
                    if let Some(session_id) = vp.viewer.active_stream_session_id {
                        audio_cmds.push(UiCommand::SetUspAudioMuted {
                            session_id: Some(session_id),
                            muted: true,
                        });
                    }
                }
            }
        }
        if let Some(vp) = self.slide_viewports.get_mut(&focused_monitor)
            && let Some(cmd) = vp.apply_slide_audio_follow(&self.snap, true)
        {
            audio_cmds.push(cmd);
        }
        for cmd in audio_cmds {
            self.send(cmd);
        }
    }

    /// Coordinates OS window focus changes for `slide_viewports[monitor_index]`, returning whether
    /// that viewport may emit `SetRemoteWindowControl` in this frame.
    fn prepare_slide_viewport_focus(&mut self, monitor_index: usize, window_focused: bool) -> bool {
        if window_focused {
            let switched = self.active_slide_focus_monitor != Some(monitor_index);
            if switched || self.viewer.kb_passthrough_active {
                self.release_other_remote_kb_focus(Some(monitor_index), false);
            }
            self.active_slide_focus_monitor = Some(monitor_index);
            if switched
                && self
                    .slide_viewports
                    .get(&monitor_index)
                    .is_some_and(|vp| vp.presentation == SlidePresentation::FullDisplay)
            {
                self.sync_multi_viewport_audio_follow(monitor_index);
            }
            true
        } else if self.active_slide_focus_monitor == Some(monitor_index) {
            // This viewport just lost OS focus (e.g. user clicked another native desktop monitor):
            // pause keyboard passthrough cleanly without closing the viewport.
            self.active_slide_focus_monitor = None;
            true
        } else if self.active_slide_focus_monitor.is_some() || self.viewer.kb_passthrough_active {
            // Another remote window holds active input focus; never overwrite its control target.
            false
        } else {
            self.slide_viewports
                .get(&monitor_index)
                .is_some_and(|vp| vp.viewer.kb_passthrough_active)
        }
    }

    /// Coordinates OS window focus changes for the standalone `viewer_window()`, preventing it
    /// from clobbering an active focused slide viewport's keyboard capture.
    fn prepare_standalone_viewer_focus(&mut self, window_focused: bool) -> bool {
        if window_focused {
            if self.active_slide_focus_monitor.is_some()
                || self
                    .slide_viewports
                    .values()
                    .any(|vp| vp.viewer.kb_passthrough_active)
            {
                self.release_other_remote_kb_focus(None, true);
                self.active_slide_focus_monitor = None;
            }
            true
        } else if self.active_slide_focus_monitor.is_some() {
            false
        } else {
            self.viewer.kb_passthrough_active
        }
    }

    fn local_monitor_bounds(&self, monitor_index: usize) -> Rect {
        resolve_fallback_monitor_bounds(
            &self.local_os_monitors,
            self.snap.local_device.as_ref().map(|d| d.display),
            monitor_index,
            cfg!(target_os = "macos"),
        )
    }

    /// Computes where a phone peer is positioned along the local monitor's `edge` (`0.0..=1.0`,
    /// defaulting to `0.5`) from the 2D physical layout so the Phone Drawer slides out right from
    /// the peer's spatial anchor on the desk.
    fn phone_anchor_fraction_for_peer(&self, device_id: &str, edge: Edge) -> f32 {
        let Some(local) = self.snap.local_device.as_ref() else {
            return 0.5;
        };
        let Some(peer) = self
            .snap
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == device_id)
        else {
            return 0.5;
        };
        let lw = local.display.physical_width_mm.max(30.0);
        let lh = local.display.physical_height_mm.max(30.0);
        let pw = peer.device.display.physical_width_mm.max(30.0);
        let ph = peer.device.display.physical_height_mm.max(30.0);
        match edge {
            Edge::Left | Edge::Right => ((peer.origin_y_mm + ph * 0.5) / lh).clamp(0.0, 1.0),
            Edge::Top | Edge::Bottom => ((peer.origin_x_mm + pw * 0.5) / lw).clamp(0.0, 1.0),
        }
    }

    fn peer_dock_edge(&self, id: &str) -> Edge {
        let Some(peer) = self.snap.peer_by_id(id) else {
            return Edge::Right;
        };
        if let Some(edge) = peer.seam_edge {
            return edge;
        }
        if let Some(ref local) = self.snap.local_device {
            let lw = local.display.physical_width_mm;
            let lh = local.display.physical_height_mm;
            if peer.origin_x_mm + peer.device.display.physical_width_mm <= 1.0 {
                return Edge::Left;
            }
            if peer.origin_x_mm >= lw - 1.0 {
                return Edge::Right;
            }
            if peer.origin_y_mm + peer.device.display.physical_height_mm <= 1.0 {
                return Edge::Top;
            }
            if peer.origin_y_mm >= lh - 1.0 {
                return Edge::Bottom;
            }
        }
        Edge::Right
    }

    fn handoff_slide_to_viewer(&mut self, monitor_index: usize) {
        let session_id = self
            .slide_viewports
            .get(&monitor_index)
            .and_then(|vp| vp.viewer.active_stream_session_id);
        self.send(UiCommand::CancelSlideStreamKeepWarm { session_id });
        if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
            let cmds = vp.handoff_to_viewer(&mut self.viewer);
            for cmd in cmds {
                self.send(cmd);
            }
        }
        if self.active_slide_focus_monitor == Some(monitor_index) {
            self.active_slide_focus_monitor = None;
        }
        if self.has_any_visible_slide_viewport() {
            self.send(UiCommand::ExitSlideMonitor { monitor_index });
        } else {
            let local_id = self.snap.local_id().to_owned();
            if !local_id.is_empty() {
                self.send(UiCommand::FocusDevice {
                    device_id: local_id,
                });
            }
        }
        self.open_viewer_requested = true;
        self.close_viewer_requested = false;
        self.sync_tray_menu();
    }

    fn handoff_viewer_to_slide(&mut self) {
        let Some(target) = self.viewer.target.clone() else {
            return;
        };
        let UiTarget::Peer(ref id) = target else {
            return;
        };
        let monitor_index = self.target_monitor_for_manual_entry();
        let dock_edge = self.peer_dock_edge(id);
        let bounds = self.local_monitor_bounds(monitor_index);
        let return_edge_occupied =
            is_local_return_edge_occupied(&self.snap, monitor_index, dock_edge.opposite());
        let is_phone = is_phone_target(&self.snap, Some(&target));
        let presentation = if is_phone {
            SlidePresentation::PhoneDrawer
        } else {
            SlidePresentation::FullDisplay
        };
        let phone_aspect =
            phone_target_aspect(&self.snap, Some(&target), self.viewer.last_frame.as_ref());
        let anchor_frac = self.phone_anchor_fraction_for_peer(id, dock_edge);
        let now = Instant::now();
        let session_id = self.viewer.active_stream_session_id;
        self.send(UiCommand::CancelSlideStreamKeepWarm { session_id });
        // Evict any other monitor slot that previously hosted `target` WITHOUT stopping the live
        // stream being handed off from standalone `self.viewer`.
        let other_same_peer_monitors: Vec<usize> = self
            .slide_viewports
            .iter()
            .filter_map(|(&idx, vp)| {
                (idx != monitor_index && vp.target.as_ref() == Some(&target)).then_some(idx)
            })
            .collect();
        for other_idx in other_same_peer_monitors {
            if let Some(old_vp) = self.slide_viewports.get_mut(&other_idx) {
                old_vp.viewer.active_stream_session_id = None;
                old_vp.viewer.stream_status = crate::remote_viewer::UspStreamStatus::Idle;
                old_vp.viewer.target = None;
                let reset_cmds = old_vp.reset();
                for cmd in reset_cmds {
                    self.send(cmd);
                }
            }
            if self.active_slide_focus_monitor == Some(other_idx) {
                self.active_slide_focus_monitor = None;
            }
        }
        let trace_status = self.trace_status.clone();
        let traffic_summary = self.traffic_summary.clone();
        let vp = self
            .slide_viewports
            .entry(monitor_index)
            .or_insert_with(|| {
                let mut vp = SlideViewportState {
                    monitor_index,
                    ..SlideViewportState::default()
                };
                vp.viewer.trace_status = trace_status;
                vp.viewer.traffic_summary = traffic_summary;
                vp
            });
        let cmds = vp.handoff_from_viewer(
            &mut self.viewer,
            dock_edge,
            bounds,
            monitor_index,
            presentation,
            phone_aspect,
            anchor_frac,
            now,
        );
        vp.return_edge_occupied = return_edge_occupied;
        for cmd in cmds {
            self.send(cmd);
        }
        self.send(UiCommand::SyncSlideViewportTarget {
            device_id: id.clone(),
            monitor_index,
            edge: Some(dock_edge),
        });
        if !is_phone {
            self.release_other_remote_kb_focus(Some(monitor_index), false);
            self.active_slide_focus_monitor = Some(monitor_index);
            self.sync_multi_viewport_audio_follow(monitor_index);
        }
        self.viewer_window_open = false;
        self.close_viewer_requested = true;
        self.open_viewer_requested = false;
        self.slide_focus_requested_monitor = (!is_phone).then_some(monitor_index);
        self.sync_tray_menu();
    }

    pub(crate) fn begin_wake_remote_peer(&mut self, id: &str, slide_in: bool) {
        let target = UiTarget::Peer(id.to_owned());
        if slide_in {
            let monitor_index = self.target_monitor_for_manual_entry();
            let dock_edge = self.peer_dock_edge(id);
            let bounds = self.local_monitor_bounds(monitor_index);
            let return_edge_occupied =
                is_local_return_edge_occupied(&self.snap, monitor_index, dock_edge.opposite());
            let now = Instant::now();
            let cmds = {
                let vp = self.slide_viewport_mut(monitor_index);
                let cmds = vp.begin_connecting_or_waking(
                    target,
                    RemoteTransitionPhase::WakingDisplay,
                    dock_edge,
                    bounds,
                    monitor_index,
                    now,
                );
                vp.return_edge_occupied = return_edge_occupied;
                cmds
            };
            for cmd in cmds {
                self.send(cmd);
            }
            self.slide_focus_requested_monitor = Some(monitor_index);
        } else {
            if self.viewer.target.as_ref() != Some(&target) {
                if let Some(stop_cmd) = self.viewer.select_target(target) {
                    self.send(stop_cmd);
                }
                for cmd in self.viewer.take_pending_control_release() {
                    self.send(cmd);
                }
            }
            self.viewer.auto_stream_pending = false;
            self.viewer.transition_phase = RemoteTransitionPhase::WakingDisplay;
            self.viewer.last_error = None;
            self.open_viewer_requested = true;
            self.close_viewer_requested = false;
        }
        self.send(UiCommand::WakeRemoteDisplay {
            device_id: id.to_owned(),
            slide_in,
        });
    }

    pub(crate) fn enter_remote_workspace(
        &mut self,
        id: &str,
        fingerprint: Option<String>,
        as_window: bool,
    ) {
        self.dismiss_notifications_for_peer(id);
        let peer_info = self
            .snap
            .peer_by_id(id)
            .map(|p| (p.connected, p.screen_off, p.fingerprint.clone()));
        let resolved_fp = fingerprint.or_else(|| peer_info.as_ref().map(|(_, _, fp)| fp.clone()));

        if let Some((connected, screen_off, _)) = peer_info {
            if screen_off {
                self.begin_wake_remote_peer(id, !as_window);
                return;
            }
            if connected {
                if as_window {
                    self.open_remote_viewer(id);
                } else {
                    if let Some((&idx, _)) = self
                        .slide_viewports
                        .iter()
                        .find(|(_, vp)| vp.is_visible() && vp.active_peer_id() == Some(id))
                    {
                        self.slide_focus_requested_monitor = Some(idx);
                        return;
                    }
                    if self.viewer_window_open
                        && self.viewer.target == Some(UiTarget::Peer(id.to_owned()))
                    {
                        self.handoff_viewer_to_slide();
                        return;
                    }
                    self.send(UiCommand::EnterRemoteWorkspace {
                        device_id: id.to_owned(),
                        fingerprint: resolved_fp,
                        as_window: false,
                    });
                }
                return;
            }
        }

        // Dormant WAN-reachable peer: open the lightweight on-demand connecting transition
        // immediately (`正在接通工作区…`, `按 Esc × 2 取消`) while backend auto-dials!
        let target = UiTarget::Peer(id.to_owned());
        if as_window {
            if self.viewer.target.as_ref() != Some(&target) {
                if let Some(stop_cmd) = self.viewer.select_target(target) {
                    self.send(stop_cmd);
                }
                for cmd in self.viewer.take_pending_control_release() {
                    self.send(cmd);
                }
            }
            self.viewer.auto_stream_pending = false;
            self.viewer.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;
            self.viewer.last_error = None;
            self.open_viewer_requested = true;
            self.close_viewer_requested = false;
        } else {
            let monitor_index = self.target_monitor_for_manual_entry();
            let dock_edge = self.peer_dock_edge(id);
            let bounds = self.local_monitor_bounds(monitor_index);
            let return_edge_occupied =
                is_local_return_edge_occupied(&self.snap, monitor_index, dock_edge.opposite());
            let cmds = {
                let vp = self.slide_viewport_mut(monitor_index);
                let cmds = vp.begin_connecting_or_waking(
                    target,
                    RemoteTransitionPhase::ConnectingWorkspace,
                    dock_edge,
                    bounds,
                    monitor_index,
                    Instant::now(),
                );
                vp.return_edge_occupied = return_edge_occupied;
                cmds
            };
            for cmd in cmds {
                self.send(cmd);
            }
            self.slide_focus_requested_monitor = Some(monitor_index);
        }
        self.send(UiCommand::EnterRemoteWorkspace {
            device_id: id.to_owned(),
            fingerprint: resolved_fp,
            as_window,
        });
    }

    fn retry_remote_entry(&mut self, id: &str, as_window: bool) {
        let is_asleep = self.snap.peer_by_id(id).is_some_and(|p| p.screen_off);
        if is_asleep {
            self.begin_wake_remote_peer(id, !as_window);
        } else {
            self.enter_remote_workspace(id, None, as_window);
        }
    }

    fn toggle_space_switcher(&mut self) {
        if self.switcher.open {
            self.switcher.close();
            self.close_switcher_requested = true;
            self.open_switcher_requested = false;
        } else {
            // Reclaim local input focus / pause remote keyboard capture immediately when opening
            // the Space Switcher so typing, Arrows, Enter, and Esc always work locally instead of
            // being swallowed by an active remote peer.
            if self.remote_focus_active() {
                let local_id = self.snap.local_id().to_owned();
                if !local_id.is_empty() {
                    self.send(UiCommand::FocusDevice {
                        device_id: local_id,
                    });
                }
            }
            for viewer in std::iter::once(&mut self.viewer)
                .chain(self.slide_viewports.values_mut().map(|vp| &mut vp.viewer))
            {
                if viewer.relative_pointer_lock {
                    viewer.relative_pointer_lock = false;
                    let _ = self.backend_tx.send(UiCommand::SetRemoteWindowRelativeLock {
                        target: None,
                        locked: false,
                    });
                }
                if viewer.kb_passthrough_active {
                    viewer.kb_passthrough_active = false;
                    let _ = self.backend_tx.send(UiCommand::SetRemoteWindowControl {
                        target: viewer.kb_passthrough_target.clone(),
                        keyboard_capture: false,
                    });
                }
            }
            self.active_slide_focus_monitor = None;
            self.switcher.open_fresh();
            self.open_switcher_requested = true;
            self.close_switcher_requested = false;
        }
    }

    fn handle_switcher_action(&mut self, action: SwitcherAction) {
        match action {
            SwitcherAction::FocusLocal => {
                let local_id = self.snap.local_id().to_owned();
                if !local_id.is_empty() {
                    self.send(UiCommand::FocusDevice {
                        device_id: local_id,
                    });
                }
                let now = Instant::now();
                let mut exit_cmds = Vec::new();
                for vp in self.slide_viewports.values_mut() {
                    if vp.is_visible() {
                        exit_cmds.extend(vp.begin_slide_out(now));
                    }
                }
                for cmd in exit_cmds {
                    self.send(cmd);
                }
                self.active_slide_focus_monitor = None;
                self.close_switcher_requested = true;
            }
            SwitcherAction::SlideEnter {
                device_id,
                fingerprint,
            } => {
                self.enter_remote_workspace(&device_id, fingerprint, false);
                self.close_switcher_requested = true;
            }
            SwitcherAction::OpenWindow {
                device_id,
                fingerprint,
            } => {
                self.enter_remote_workspace(&device_id, fingerprint, true);
                self.close_switcher_requested = true;
            }
            SwitcherAction::PhysicalFocusOrSlide {
                device_id,
                fingerprint,
                physical_ok,
            } => {
                if physical_ok {
                    self.send(UiCommand::FocusDevice { device_id });
                } else {
                    self.enter_remote_workspace(&device_id, fingerprint, false);
                }
                self.close_switcher_requested = true;
            }
            SwitcherAction::DropFiles { recipient, paths } => {
                let label = recipient.id.clone();
                self.send(UiCommand::SendFiles { recipient, paths });
                self.pending_toasts.push(ToastPayload {
                    title: format!("已发给 {label}"),
                    message: String::new(),
                    level: "ok".to_owned(),
                    action_tab: None,
                });
                self.close_switcher_requested = true;
            }
            SwitcherAction::ToggleWorkspaceMode(mode) => {
                self.snap.workspace_mode = mode;
                self.send(UiCommand::SetWorkspaceMode {
                    mode: mode.to_runtime(),
                });
            }
            SwitcherAction::Close => {
                self.close_switcher_requested = true;
            }
        }
    }

    fn drain_backend_events(&mut self, app: &mut AppControl<'_>) {
        if self.drain_backend_events_inner() {
            app.focus_window(Window::MAIN);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn drain_backend_events_inner(&mut self) -> bool {
        let mut focus_main = false;
        let mut latest_viewer_usp_frame = None;
        let mut latest_slide_usp_frames: BTreeMap<usize, crate::backend::UspUiFrame> =
            BTreeMap::new();
        for (pid, bmp) in self.thumbnail_worker.drain_completed() {
            self.switcher.record_thumbnail(&pid, bmp);
        }
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                UiPushEvent::Json(raw) => self.handle_json_event(&raw),
                UiPushEvent::Screenshot(frame) => {
                    self.viewer.on_frame(frame);
                }
                UiPushEvent::UspStreamStarted {
                    request_id,
                    session_id,
                    target,
                    width,
                    height,
                    mode,
                } => {
                    self.viewer.on_usp_started_with_dims(
                        request_id, session_id, &target, width, height, mode,
                    );
                    let mut mute_sync_cmds = Vec::new();
                    for vp in self.slide_viewports.values_mut() {
                        vp.on_usp_started_with_dims(
                            request_id, session_id, &target, width, height, mode,
                        );
                        // Pre-publish exact steady-state `CpuScaled` dimensions on non-macOS hosts
                        // (Windows/Linux) as soon as `UspStreamStarted` arrives — even while the
                        // slide viewport is still hidden during edge pre-warm — so frame 0 scales
                        // straight to the final physical target without an unscaled readback or
                        // 1px scaler/pool teardown bounce.
                        #[cfg(not(target_os = "macos"))]
                        if vp.viewer.active_stream_session_id == Some(session_id)
                            && vp.viewer.last_frame.is_none()
                            && width > 0
                            && height > 0
                        {
                            let scale = resolve_slide_monitor_scale(
                                &self.local_os_monitor_scales,
                                &self.snap.local_monitors,
                                self.snap.local_device.as_ref().map(|d| d.display),
                                vp.monitor_index,
                                vp.monitor_bounds,
                            );
                            if let Some(pres) =
                                vp.compute_pre_first_frame_cpu_presentation(width, height, scale)
                            {
                                vp.viewer.sync_usp_viewer_presentation(Some(pres));
                            }
                        }
                        // If this viewport adopted `session_id` and is locally muted (e.g. non-focused
                        // sibling monitor under `slide_audio_follow` or manual mute override), push the
                        // mute state to the runtime immediately so background monitors never play audio.
                        if vp.viewer.active_stream_session_id == Some(session_id)
                            && vp.viewer.audio_muted
                        {
                            mute_sync_cmds.push(UiCommand::SetUspAudioMuted {
                                session_id: Some(session_id),
                                muted: true,
                            });
                        }
                    }
                    for cmd in mute_sync_cmds {
                        self.send(cmd);
                    }
                }
                UiPushEvent::UspStreamFrame(frame) => {
                    // Coalesce burst frames per-viewport within a single UI tick so concurrent
                    // multi-monitor streams never clobber one another's newest RGBA frame.
                    let mut matched_monitors = Vec::new();
                    for (&idx, vp) in &self.slide_viewports {
                        if vp.matches_active_usp_frame(&frame) {
                            matched_monitors.push(idx);
                        }
                    }
                    let matched_viewer = self.viewer.matches_active_usp_frame(&frame);
                    if matched_monitors.len() == 1 && !matched_viewer {
                        latest_slide_usp_frames.insert(matched_monitors[0], *frame);
                    } else {
                        for idx in matched_monitors {
                            latest_slide_usp_frames.insert(idx, (*frame).clone());
                        }
                        if matched_viewer {
                            latest_viewer_usp_frame = Some(*frame);
                        }
                    }
                }
                UiPushEvent::UspStreamCursor(cursor) => {
                    let cur = *cursor;
                    for vp in self.slide_viewports.values_mut() {
                        vp.on_usp_cursor(cur.clone());
                    }
                    self.viewer.on_usp_cursor(cur);
                }
                UiPushEvent::UspStreamTelemetry {
                    request_id,
                    target,
                    telemetry,
                } => {
                    let tel = *telemetry;
                    self.viewer
                        .on_usp_telemetry(request_id, &target, tel.clone());
                    for vp in self.slide_viewports.values_mut() {
                        vp.on_usp_telemetry(request_id, &target, tel.clone());
                    }
                }
                UiPushEvent::UspStreamStopped {
                    request_id,
                    session_id,
                    target,
                    reason,
                    is_error,
                } => {
                    let matches_stop = |f: &crate::backend::UspUiFrame| {
                        f.target == target
                            && (request_id == 0 || f.request_id == request_id)
                            && session_id.is_none_or(|id| f.session_id == id)
                    };
                    if latest_viewer_usp_frame.as_ref().is_some_and(matches_stop) {
                        latest_viewer_usp_frame = None;
                    }
                    latest_slide_usp_frames.retain(|_, f| !matches_stop(f));
                    self.viewer.on_usp_stopped(
                        request_id,
                        session_id,
                        &target,
                        reason.clone(),
                        is_error,
                    );
                    let mut pending_cmds = self.viewer.take_pending_control_release();
                    let host_revoked = reason
                        .as_deref()
                        .is_some_and(remote_viewer::is_host_revoked_error);
                    let now = Instant::now();
                    for (&idx, vp) in &mut self.slide_viewports {
                        let was_active = vp.viewer.target.as_ref() == Some(&target)
                            && vp.viewer.stream_status != remote_viewer::UspStreamStatus::Idle;
                        vp.on_usp_stopped(
                            request_id,
                            session_id,
                            &target,
                            reason.clone(),
                            is_error,
                        );
                        pending_cmds.extend(vp.viewer.take_pending_control_release());
                        if was_active
                            && vp.viewer.stream_status == remote_viewer::UspStreamStatus::Idle
                            && host_revoked
                            && vp.is_visible()
                            && vp.phase != SlidePhase::SlidingOut
                        {
                            pending_cmds.extend(vp.begin_slide_out(now));
                            if self.active_slide_focus_monitor == Some(idx) {
                                self.active_slide_focus_monitor = None;
                            }
                        }
                    }
                    for cmd in pending_cmds {
                        self.send(cmd);
                    }
                }
                UiPushEvent::HostDisconnectedControl { target, reason } => {
                    if latest_viewer_usp_frame
                        .as_ref()
                        .is_some_and(|f| f.target == target)
                    {
                        latest_viewer_usp_frame = None;
                    }
                    latest_slide_usp_frames.retain(|_, f| f.target != target);
                    let mut pending_cmds = Vec::new();
                    if let Some(stop_cmd) = self
                        .viewer
                        .on_host_disconnected_control(&target, reason.clone())
                    {
                        pending_cmds.push(stop_cmd);
                    }
                    pending_cmds.extend(self.viewer.take_pending_control_release());
                    let now = Instant::now();
                    for (&idx, vp) in &mut self.slide_viewports {
                        if vp.viewer.target.as_ref() == Some(&target) {
                            if let Some(stop_cmd) = vp
                                .viewer
                                .on_host_disconnected_control(&target, reason.clone())
                            {
                                pending_cmds.push(stop_cmd);
                            }
                            pending_cmds.extend(vp.viewer.take_pending_control_release());
                            if vp.is_visible() && vp.phase != SlidePhase::SlidingOut {
                                pending_cmds.extend(vp.begin_slide_out(now));
                                if self.active_slide_focus_monitor == Some(idx) {
                                    self.active_slide_focus_monitor = None;
                                }
                            }
                        }
                    }
                    for cmd in pending_cmds {
                        self.send(cmd);
                    }
                }
                UiPushEvent::TraySync(snap) => {
                    self.tray_snapshot = snap;
                    self.sync_tray_menu();
                }
                UiPushEvent::AttentionPendingInbound => {
                    self.active_tab = NavTab::Desk;
                    focus_main = true;
                }
                UiPushEvent::EdgeApproach {
                    device_id,
                    device_name,
                    edge,
                    progress,
                    start_ratio,
                    end_ratio,
                    monitor_index,
                    needs_connect,
                    target_asleep,
                    file_drag,
                } => {
                    let bounds = self.local_monitor_bounds(monitor_index);
                    let mon_visible = self.is_slide_viewport_visible_on(monitor_index);
                    if progress > 0.0 && !mon_visible {
                        let now = Instant::now();
                        self.recent_edge_approach_ended = None;
                        let same_peer = self
                            .edge_approach_started
                            .as_ref()
                            .is_some_and(|(m, id, _)| *m == monitor_index && id == &device_id);
                        if !same_peer {
                            self.edge_approach_started =
                                Some((monitor_index, device_id.clone(), now));
                            match self.edge_approach_burst.as_mut() {
                                Some((m, id, _, cnt, last_at))
                                    if *m == monitor_index
                                        && *id == device_id
                                        && now.saturating_duration_since(*last_at)
                                            <= Duration::from_secs(5) =>
                                {
                                    *cnt = cnt.saturating_add(1);
                                    *last_at = now;
                                }
                                _ => {
                                    self.edge_approach_burst =
                                        Some((monitor_index, device_id.clone(), now, 1, now));
                                    self.edge_glow_reopens_in_burst = 0;
                                    self.edge_glow_last_reopen_log = None;
                                }
                            }
                        } else if let Some((m, id, _, _, last_at)) =
                            self.edge_approach_burst.as_mut()
                            && *m == monitor_index
                            && *id == device_id
                        {
                            *last_at = now;
                        }
                    } else if progress <= 0.0
                        && self
                            .edge_approach_started
                            .as_ref()
                            .is_some_and(|(m, _, _)| *m == monitor_index)
                        && let Some((m, id, started)) = self.edge_approach_started.take()
                    {
                        let now = Instant::now();
                        if let Some((bm, bid, _, _, last_at)) = self.edge_approach_burst.as_mut()
                            && *bm == m
                            && *bid == id
                        {
                            *last_at = now;
                        }
                        self.recent_edge_approach_ended = Some((m, id, started, now));
                    }
                    if mon_visible {
                        if self.edge_glow.monitor_index == monitor_index {
                            self.edge_glow.progress = 0.0;
                        }
                    } else {
                        let resolved_name = if device_name.trim().is_empty() {
                            device_id.clone()
                        } else {
                            device_name
                        };
                        let same_slot = self.edge_glow.placed
                            && self.edge_glow.edge == edge
                            && self.edge_glow.monitor_index == monitor_index
                            && self.edge_glow.has_target_label() != resolved_name.trim().is_empty();
                        let same_drag_target = file_drag
                            && self.edge_glow.file_drag
                            && self.edge_glow.device_id == device_id
                            && self.edge_glow.edge == edge
                            && self.edge_glow.monitor_index == monitor_index;
                        let drag_dwell_since = if same_drag_target {
                            self.edge_glow.drag_dwell_since
                        } else {
                            None
                        };
                        let drag_triggered = if same_drag_target {
                            self.edge_glow.drag_triggered
                        } else {
                            false
                        };
                        self.edge_glow = EdgeGlowState {
                            device_id: device_id.clone(),
                            device_name: resolved_name,
                            edge,
                            progress: progress.clamp(0.0, 1.0),
                            start_ratio,
                            end_ratio,
                            needs_connect,
                            target_asleep,
                            file_drag,
                            drag_dwell_since,
                            drag_triggered,
                            monitor_bounds: bounds,
                            monitor_index,
                            placed: same_slot,
                        };
                        if progress >= 0.25 && !needs_connect && !target_asleep {
                            let target = UiTarget::Peer(device_id);
                            let viewer_already_streaming = self.viewer.target.as_ref()
                                == Some(&target)
                                && self.viewer.is_usp_active();
                            if !viewer_already_streaming {
                                let cmds = self.slide_viewport_mut(monitor_index).attach_hub_prewarm(
                                    target,
                                    edge,
                                    bounds,
                                    monitor_index,
                                );
                                for cmd in cmds {
                                    self.send(cmd);
                                }
                            }
                        }
                    }
                }
                UiPushEvent::SlideFocusEntered {
                    device_id,
                    edge,
                    travel_edge,
                    entry_display_index,
                    has_chained_parent,
                    monitor_index,
                    return_edge_occupied,
                    cursor_anchor_frac,
                    needs_connect,
                } => {
                    self.dismiss_notifications_for_peer(&device_id);
                    if self.edge_glow.monitor_index == monitor_index {
                        self.edge_glow.progress = 0.0;
                    }
                    let bounds = self.local_monitor_bounds(monitor_index);
                    let target = UiTarget::Peer(device_id.clone());
                    let is_phone = is_phone_target(&self.snap, Some(&target));
                    let effective_return_occupied = return_edge_occupied
                        || is_local_return_edge_occupied(&self.snap, monitor_index, edge.opposite());

                    // Enforce same-peer mutual exclusion across local monitors:
                    // if another monitor hosted `target` (parked, active, OR already `SlidingOut`
                    // from a preceding `SlideFocusExited`), adopt its live stream into `monitor_index`
                    // FIRST and evict `other_idx` cleanly so `other_idx.reset()` never kills the
                    // migrated session!
                    let other_same_peer_monitors: Vec<usize> = self
                        .slide_viewports
                        .iter()
                        .filter_map(|(&idx, vp)| {
                            (idx != monitor_index && vp.target.as_ref() == Some(&target))
                                .then_some(idx)
                        })
                        .collect();
                    let now = Instant::now();
                    for other_idx in other_same_peer_monitors {
                        let Some(mut old_vp) = self.slide_viewports.remove(&other_idx) else {
                            continue;
                        };
                        let dst_already_live = self
                            .slide_viewports
                            .get(&monitor_index)
                            .is_some_and(|vp| {
                                vp.target.as_ref() == Some(&target) && vp.viewer.is_usp_active()
                            });
                        if old_vp.viewer.is_usp_active() && !dst_already_live {
                            let dst_vp = self.slide_viewport_mut(monitor_index);
                            let handoff_cmds = old_vp.viewer.handoff_stream_to(&mut dst_vp.viewer);
                            dst_vp.target = Some(target.clone());
                            for cmd in handoff_cmds {
                                self.send(cmd);
                            }
                        } else {
                            // Clear session/status before resetting so evicting the old slot
                            // cannot stop the stream owned by `monitor_index`.
                            old_vp.viewer.active_stream_session_id = None;
                            old_vp.viewer.stream_status =
                                crate::remote_viewer::UspStreamStatus::Idle;
                            old_vp.viewer.target = None;
                        }
                        let evict_cmds = old_vp.reset();
                        for cmd in evict_cmds {
                            self.send(cmd);
                        }
                        if self.active_slide_focus_monitor == Some(other_idx) {
                            self.active_slide_focus_monitor = None;
                        }
                    }

                    let chaining_from_peer = self.slide_viewports.get(&monitor_index).is_some_and(
                        |vp| {
                            vp.is_visible()
                                && vp.target.as_ref() != Some(&target)
                                && vp.viewer.last_frame.is_some()
                        },
                    );
                    if !is_phone && !chaining_from_peer {
                        self.local_snapshot_req_id = self.local_snapshot_req_id.saturating_add(1);
                        let req_id = self.local_snapshot_req_id;
                        self.local_snapshot_reqs.insert(req_id, monitor_index);
                        if self.local_snapshot_reqs.len() > 16 {
                            let cutoff = req_id.saturating_sub(16);
                            self.local_snapshot_reqs.retain(|&id, _| id >= cutoff);
                        }
                        self.send(UiCommand::GrabLocalMonitorSnapshot {
                            monitor_index,
                            request_id: req_id,
                        });
                    }
                    if self.viewer.target.as_ref() == Some(&target) && self.viewer.is_usp_active() {
                        let trace_status = self.trace_status.clone();
                        let traffic_summary = self.traffic_summary.clone();
                        let dst_vp =
                            self.slide_viewports
                                .entry(monitor_index)
                                .or_insert_with(|| {
                                    let mut vp = SlideViewportState {
                                        monitor_index,
                                        ..SlideViewportState::default()
                                    };
                                    vp.viewer.trace_status = trace_status;
                                    vp.viewer.traffic_summary = traffic_summary;
                                    vp
                                });
                        let handoff_cmds = self.viewer.handoff_stream_to(&mut dst_vp.viewer);
                        dst_vp.target = Some(target.clone());
                        for cmd in handoff_cmds {
                            self.send(cmd);
                        }
                        if self.viewer_window_open {
                            self.close_viewer_requested = true;
                        }
                    }
                    let keep_warm_sid = self
                        .slide_viewports
                        .get(&monitor_index)
                        .and_then(|vp| vp.viewer.active_stream_session_id);
                    if let Some(sid) = keep_warm_sid {
                        self.send(UiCommand::CancelSlideStreamKeepWarm {
                            session_id: Some(sid),
                        });
                    }
                    let approach_t0 = self
                        .edge_approach_started
                        .take()
                        .filter(|(m, id, _)| *m == monitor_index && id == &device_id)
                        .map(|(_, _, t0)| t0)
                        .or_else(|| {
                            self.recent_edge_approach_ended
                                .take()
                                .filter(|(m, id, _, ended)| {
                                    *m == monitor_index
                                        && id == &device_id
                                        && now.saturating_duration_since(*ended)
                                            <= Duration::from_millis(250)
                                })
                                .map(|(_, _, t0, _)| t0)
                        });
                    let edge_to_enter_ms = approach_t0.map_or(0, |t0| {
                        u64::try_from(now.saturating_duration_since(t0).as_millis())
                            .unwrap_or(u64::MAX)
                    });
                    let presentation = if is_phone {
                        SlidePresentation::PhoneDrawer
                    } else {
                        SlidePresentation::FullDisplay
                    };
                    let anchor_frac = cursor_anchor_frac
                        .filter(|f| f.is_finite())
                        .map_or_else(
                            || self.phone_anchor_fraction_for_peer(&device_id, edge),
                            |f| f.clamp(0.0, 1.0),
                        );
                    let (begin_cmds, had_prewarm_frame) = {
                        let snap_ref = &self.snap;
                        let trace_status = self.trace_status.clone();
                        let vp = self
                            .slide_viewports
                            .entry(monitor_index)
                            .or_insert_with(|| {
                                let mut vp = SlideViewportState {
                                    monitor_index,
                                    ..SlideViewportState::default()
                                };
                                vp.viewer.trace_status = trace_status;
                                vp
                            });
                        let cmds = vp.begin_slide_in_with_hub_stream_ex(
                            target.clone(),
                            edge,
                            travel_edge,
                            entry_display_index,
                            has_chained_parent,
                            effective_return_occupied,
                            needs_connect,
                            bounds,
                            monitor_index,
                            now,
                        );
                        vp.sync_authoritative_slide_stack(snap_ref);
                        if needs_connect && vp.viewer.last_frame.is_none() {
                            vp.viewer.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;
                        } else if !needs_connect
                            && vp.viewer.transition_phase
                                == RemoteTransitionPhase::ConnectingWorkspace
                        {
                            vp.viewer.transition_phase = RemoteTransitionPhase::None;
                        }
                        let had_prewarm = vp.viewer.last_frame.is_some();
                        if had_prewarm {
                            vp.viewer.last_slide_startup_ms = Some((edge_to_enter_ms, 0, true));
                        } else {
                            vp.viewer.last_slide_startup_ms = None;
                        }
                        let phone_aspect = phone_target_aspect(
                            snap_ref,
                            Some(&target),
                            vp.viewer.last_frame.as_ref(),
                        );
                        vp.configure_presentation(presentation, phone_aspect, anchor_frac, now);
                        (cmds, had_prewarm)
                    };
                    for cmd in begin_cmds {
                        self.send(cmd);
                    }
                    self.slide_focus_requested_monitor = (!is_phone).then_some(monitor_index);
                    let (burst_attempts, burst_total_ms) = match self.edge_approach_burst.take() {
                        Some((m, id, first_at, cnt, _))
                            if m == monitor_index && id == device_id =>
                        {
                            (
                                cnt,
                                u64::try_from(now.saturating_duration_since(first_at).as_millis())
                                    .unwrap_or(u64::MAX),
                            )
                        }
                        other => {
                            self.edge_approach_burst = other;
                            (1, edge_to_enter_ms)
                        }
                    };
                    let glow_reopens = std::mem::take(&mut self.edge_glow_reopens_in_burst);
                    self.edge_glow_last_reopen_log = None;
                    if had_prewarm_frame {
                        self.pending_slide_startups.remove(&monitor_index);
                        self.pending_slide_edge_bursts.remove(&monitor_index);
                        self.send(UiCommand::RecordDiagnosticLog {
                            level: "info".to_owned(),
                            subsystem: "slide".to_owned(),
                            message: format!(
                                "slide enter mon={monitor_index} peer={device_id} phone={is_phone} edge_to_enter={edge_to_enter_ms}ms attempts={burst_attempts} burst_ms={burst_total_ms}ms glow_reopens={glow_reopens} first_frame=0ms (prewarm_hit)"
                            ),
                        });
                    } else {
                        self.pending_slide_startups
                            .insert(monitor_index, (device_id.clone(), now, edge_to_enter_ms));
                        self.pending_slide_edge_bursts.insert(
                            monitor_index,
                            (burst_attempts, burst_total_ms, glow_reopens),
                        );
                    }
                    if !is_phone {
                        self.release_other_remote_kb_focus(Some(monitor_index), false);
                        self.active_slide_focus_monitor = Some(monitor_index);
                        self.sync_multi_viewport_audio_follow(monitor_index);
                    }
                    if self.slide_return_strip.active
                        && self.slide_return_strip.source_monitor_index == monitor_index
                    {
                        self.slide_return_strip.clear();
                    }
                    self.sync_tray_menu();
                }
                UiPushEvent::SlideFocusExited {
                    device_id,
                    edge,
                    monitor_index,
                } => {
                    let target_mon = if self
                        .slide_viewports
                        .get(&monitor_index)
                        .is_some_and(|vp| {
                            vp.is_visible() && vp.active_peer_id() == Some(device_id.as_str())
                        }) {
                        Some(monitor_index)
                    } else {
                        self.slide_viewports
                            .iter()
                            .find(|(_, vp)| {
                                vp.is_visible() && vp.active_peer_id() == Some(device_id.as_str())
                            })
                            .map(|(&idx, _)| idx)
                    };
                    if let Some(idx) = target_mon {
                        let cmds = if let Some(vp) = self.slide_viewports.get_mut(&idx) {
                            vp.edge = edge;
                            vp.begin_slide_out(Instant::now())
                        } else {
                            Vec::new()
                        };
                        for cmd in cmds {
                            self.send(cmd);
                        }
                        if self.active_slide_focus_monitor == Some(idx) {
                            self.active_slide_focus_monitor = None;
                        }
                        if self.slide_return_strip.active
                            && self.slide_return_strip.source_monitor_index == idx
                        {
                            self.slide_return_strip.clear();
                        }
                    }
                }
                UiPushEvent::SlideStacksUpdated(stacks) => {
                    self.snap.slide_stacks = stacks;
                    let snap_ref = &self.snap;
                    for vp in self.slide_viewports.values_mut() {
                        vp.sync_authoritative_slide_stack(snap_ref);
                    }
                }
                UiPushEvent::SlideReturnStripOffered {
                    device_id,
                    device_name,
                    source_monitor_index,
                    exit_monitor_index,
                    exit_edge,
                    anchor_frac,
                } => {
                    let source_active = self.slide_viewports.get(&source_monitor_index).is_some_and(
                        |vp| {
                            vp.is_visible()
                                && vp.phase != SlidePhase::SlidingOut
                                && vp.presentation == SlidePresentation::FullDisplay
                        },
                    );
                    if source_active {
                        let exit_bounds = self.local_monitor_bounds(exit_monitor_index);
                        let source_bounds = self.local_monitor_bounds(source_monitor_index);
                        let resolved_name = if device_name.trim().is_empty() {
                            device_id.clone()
                        } else {
                            device_name
                        };
                        self.slide_return_strip.show(
                            device_id,
                            resolved_name,
                            source_monitor_index,
                            exit_monitor_index,
                            exit_edge,
                            anchor_frac,
                            exit_bounds,
                            source_bounds,
                            Instant::now(),
                        );
                    }
                }
                UiPushEvent::ViewModeHandoff { device_id, to } => {
                    if to == CrossingMode::Physical {
                        let mut demote_cmds = Vec::new();
                        let now = Instant::now();
                        for (&idx, vp) in &mut self.slide_viewports {
                            if vp.is_visible()
                                && vp.phase != SlidePhase::SlidingOut
                                && vp.active_peer_id() == Some(device_id.as_str())
                            {
                                demote_cmds.extend(vp.begin_slide_out_for_demote(now));
                                if self.active_slide_focus_monitor == Some(idx) {
                                    self.active_slide_focus_monitor = None;
                                }
                                if self.slide_return_strip.active
                                    && self.slide_return_strip.source_monitor_index == idx
                                {
                                    self.slide_return_strip.clear();
                                }
                            }
                        }
                        for cmd in demote_cmds {
                            self.send(cmd);
                        }
                    }
                }
                UiPushEvent::WakeDisplayRequested {
                    device_id,
                    slide_in,
                } => {
                    let target = UiTarget::Peer(device_id.clone());
                    if slide_in {
                        if let Some((&_idx, vp)) = self
                            .slide_viewports
                            .iter_mut()
                            .find(|(_, vp)| vp.is_visible() && vp.target.as_ref() == Some(&target))
                        {
                            vp.viewer.transition_phase = RemoteTransitionPhase::WakingDisplay;
                        } else {
                            let monitor_index = self.target_monitor_for_manual_entry();
                            let dock_edge = self.peer_dock_edge(&device_id);
                            let bounds = self.local_monitor_bounds(monitor_index);
                            let return_edge_occupied = is_local_return_edge_occupied(
                                &self.snap,
                                monitor_index,
                                dock_edge.opposite(),
                            );
                            let cmds = {
                                let vp = self.slide_viewport_mut(monitor_index);
                                let cmds = vp.begin_connecting_or_waking(
                                    target,
                                    RemoteTransitionPhase::WakingDisplay,
                                    dock_edge,
                                    bounds,
                                    monitor_index,
                                    Instant::now(),
                                );
                                vp.return_edge_occupied = return_edge_occupied;
                                cmds
                            };
                            for cmd in cmds {
                                self.send(cmd);
                            }
                            self.slide_focus_requested_monitor = Some(monitor_index);
                        }
                    } else if self.viewer.target.as_ref() == Some(&target) {
                        self.viewer.transition_phase = RemoteTransitionPhase::WakingDisplay;
                    }
                }
                UiPushEvent::WakeDisplayResult { device_id, result } => {
                    let target = UiTarget::Peer(device_id);
                    if result.awake {
                        let mut start_cmds = Vec::new();
                        for vp in self.slide_viewports.values_mut() {
                            if vp.target.as_ref() == Some(&target)
                                && vp.viewer.transition_phase
                                    == RemoteTransitionPhase::WakingDisplay
                            {
                                vp.viewer.transition_phase = RemoteTransitionPhase::None;
                                if !vp.viewer.is_usp_active()
                                    && let Some(cmd) = vp.viewer.start_stream()
                                {
                                    start_cmds.push(cmd);
                                }
                            }
                        }
                        for cmd in start_cmds {
                            self.send(cmd);
                        }
                        if self.viewer.target.as_ref() == Some(&target)
                            && self.viewer.transition_phase == RemoteTransitionPhase::WakingDisplay
                        {
                            self.viewer.transition_phase = RemoteTransitionPhase::None;
                            if !self.viewer.is_usp_active()
                                && let Some(cmd) = self.viewer.start_stream()
                            {
                                self.send(cmd);
                            }
                        }
                    } else {
                        let fail = RemoteTransitionPhase::Failed {
                            title: "未能唤醒屏幕".to_owned(),
                            detail: "未能唤醒屏幕，请在设备端亮屏后重试".to_owned(),
                        };
                        for vp in self.slide_viewports.values_mut() {
                            if vp.target.as_ref() == Some(&target) {
                                vp.viewer.transition_phase = fail.clone();
                            }
                        }
                        if self.viewer.target.as_ref() == Some(&target) {
                            self.viewer.transition_phase = fail;
                        }
                    }
                }
                UiPushEvent::DisplayProfileChanged { is_local, ack } => {
                    if is_local {
                        self.snap.local_display_adapted = ack.applied && !ack.restored;
                    } else if !ack.applied
                        && let Some(err) = ack.error.filter(|e| !e.trim().is_empty())
                    {
                        self.pending_toasts.push(ToastPayload {
                            title: "未能适配屏幕尺寸".to_owned(),
                            message: err,
                            level: "warn".to_owned(),
                            action_tab: None,
                        });
                    }
                }
                UiPushEvent::PrivacyCurtainChanged {
                    device_id,
                    is_local,
                    state,
                } => {
                    if is_local {
                        self.snap.local_privacy_curtain = state;
                    } else {
                        let active = state.curtain_active;
                        let lock_armed = state.lock_on_disconnect_armed;
                        let target = UiTarget::Peer(device_id);
                        if self.viewer.target.as_ref() == Some(&target) {
                            self.viewer.remote_privacy_curtain_active = active;
                            self.viewer.remote_lock_on_disconnect = lock_armed;
                        }
                        for vp in self.slide_viewports.values_mut() {
                            if vp.target.as_ref() == Some(&target) {
                                vp.viewer.remote_privacy_curtain_active = active;
                                vp.viewer.remote_lock_on_disconnect = lock_armed;
                            }
                        }
                    }
                }
                UiPushEvent::OnDemandDialFailed {
                    device_id,
                    fingerprint,
                    error,
                } => {
                    let fail = RemoteTransitionPhase::Failed {
                        title: "无法接通工作区".to_owned(),
                        detail: error,
                    };
                    let matches_target = |target: Option<&UiTarget>| {
                        let Some(UiTarget::Peer(tid)) = target else {
                            return false;
                        };
                        if tid == &device_id {
                            return true;
                        }
                        !fingerprint.is_empty()
                            && self
                                .snap
                                .personal_fingerprint(tid)
                                .is_some_and(|fp| fp.eq_ignore_ascii_case(&fingerprint))
                    };
                    for vp in self.slide_viewports.values_mut() {
                        if matches_target(vp.target.as_ref())
                            && vp.viewer.transition_phase.is_in_progress()
                        {
                            vp.viewer.transition_phase = fail.clone();
                        }
                    }
                    if matches_target(self.viewer.target.as_ref())
                        && self.viewer.transition_phase.is_in_progress()
                    {
                        self.viewer.transition_phase = fail;
                    }
                }
                UiPushEvent::ToggleSpaceSwitcher => {
                    self.toggle_space_switcher();
                }
                UiPushEvent::PeerElevatedInputStatus {
                    device_id,
                    supported,
                    helper_connected,
                    process_elevated,
                    uipi_blocked_count,
                } => {
                    self.viewer.on_peer_elevated_input_status(
                        &device_id,
                        supported,
                        helper_connected,
                        process_elevated,
                        uipi_blocked_count,
                    );
                    for vp in self.slide_viewports.values_mut() {
                        vp.viewer.on_peer_elevated_input_status(
                            &device_id,
                            supported,
                            helper_connected,
                            process_elevated,
                            uipi_blocked_count,
                        );
                    }
                }
                UiPushEvent::LocalMonitorSnapshot {
                    request_id,
                    monitor_index,
                    width,
                    height,
                    rgba,
                } => {
                    let expected_mon = self
                        .local_snapshot_reqs
                        .remove(&request_id)
                        .or_else(|| (request_id == self.local_snapshot_req_id).then_some(monitor_index));
                    if expected_mon == Some(monitor_index)
                        && let Some(vp) = self.slide_viewports.get_mut(&monitor_index)
                        && vp.is_visible()
                    {
                        let _ = vp.set_local_snapshot(width, height, rgba);
                    }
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
                UiPushEvent::TableDrawer {
                    active,
                    edge,
                    placement,
                } => {
                    if self.snap.automatic_drawer_edge() != Some(edge) {
                        continue;
                    }
                    if self.drawer.on_drag_signal(active, edge, placement) {
                        self.open_drawer_requested = true;
                        self.close_drawer_requested = false;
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
                UiPushEvent::FilePaste(progress) => {
                    self.paste = Some(paste_hud::PasteHud::new(progress));
                }
                UiPushEvent::OtpHud(ev) => {
                    let pointer_hint = current_local_pointer_hint();
                    self.otp_hud.show(ev, pointer_hint);
                    self.open_otp_hud_requested = true;
                }
                UiPushEvent::NotifyHud(ev) => {
                    let active_viewers = self.active_remote_screen_ids();
                    if !should_suppress_peer_notification(
                        &self.snap,
                        &ev.peer_id,
                        &ev.app_id,
                        &active_viewers,
                        &self.snap,
                    ) {
                        self.notify_hud.push(*ev);
                        if self.snap.cross_device_notify_sound {
                            unbezel_platform::play_otp_chime();
                        }
                        self.open_notify_hud_requested = true;
                        self.close_notify_hud_requested = false;
                    }
                }
                UiPushEvent::NotifyHudDismiss(dismiss) => {
                    match dismiss {
                        NotifyHudDismissEvent::ById {
                            peer_id,
                            notification_id,
                        } => {
                            self.notify_hud.dismiss_by_id(&peer_id, &notification_id);
                        }
                        NotifyHudDismissEvent::ByApp { peer_id, app_id } => {
                            if peer_id.is_empty() {
                                self.notify_hud.dismiss_by_app_all_peers(&app_id);
                            } else {
                                self.notify_hud.dismiss_by_app(&peer_id, &app_id);
                            }
                        }
                        NotifyHudDismissEvent::AllFromPeer { peer_id } => {
                            self.notify_hud.dismiss_all_from_peer(&peer_id);
                        }
                    }
                    if self.notify_hud.is_empty() {
                        self.close_notify_hud_requested = true;
                        self.open_notify_hud_requested = false;
                    }
                }
                UiPushEvent::CopyRelayUri(uri) => {
                    self.pending_copy_relay_uri = Some(uri);
                }
            }
        }
        if let Some(frame) = latest_viewer_usp_frame {
            let thumb_peer = match &frame.target {
                UiTarget::Peer(id) => Some(id.clone()),
                UiTarget::Local => None,
            };
            self.viewer.on_usp_frame(frame);
            if let (Some(pid), Some(decoded)) = (thumb_peer, self.viewer.last_frame.as_ref()) {
                if let Some(bmp) = decoded.bitmap_if_ready().cloned() {
                    self.switcher.record_thumbnail(&pid, bmp);
                } else if let Some(surf) = decoded.gpu_surface.as_ref()
                    && self.switcher.thumbnail_needs_refresh(
                        &pid,
                        remote_viewer::SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
                    )
                {
                    self.thumbnail_worker.submit_if_due(
                        &pid,
                        std::sync::Arc::clone(surf),
                        decoded.width,
                        decoded.height,
                        remote_viewer::SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
                    );
                }
            }
        }
        for (monitor_index, frame) in latest_slide_usp_frames {
            if let Some((peer_id, enter_at, edge_ms)) = self.pending_slide_startups.get(&monitor_index).cloned()
                && frame.target == UiTarget::Peer(peer_id.clone())
            {
                let enter_to_first_ms =
                    u64::try_from(enter_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                let tel = &frame.telemetry;
                if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
                    vp.viewer.last_slide_startup_ms = Some((edge_ms, enter_to_first_ms, false));
                }
                let (burst_attempts, burst_total_ms, glow_reopens) = self
                    .pending_slide_edge_bursts
                    .remove(&monitor_index)
                    .unwrap_or((1, edge_ms, 0));
                self.send(UiCommand::RecordDiagnosticLog {
                    level: "info".to_owned(),
                    subsystem: "slide".to_owned(),
                    message: format!(
                        "slide first frame mon={monitor_index} peer={peer_id} edge_to_enter={edge_ms}ms attempts={burst_attempts} burst_ms={burst_total_ms}ms glow_reopens={glow_reopens} enter_to_first={enter_to_first_ms}ms usp_startup={}ms(offer_accept={}ms) transport={} codec={} decode={}us prep={}us",
                        tel.startup_first_frame_ms,
                        tel.startup_offer_to_accept_ms,
                        tel.transport_label(),
                        tel.codec_label,
                        tel.decode_us,
                        tel.frame_prep_us
                    ),
                });
                self.pending_slide_startups.remove(&monitor_index);
            }
            let thumb_peer = match &frame.target {
                UiTarget::Peer(id) => Some(id.clone()),
                UiTarget::Local => None,
            };
            if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
                vp.on_usp_frame(frame);
                if let (Some(pid), Some(decoded)) = (thumb_peer, vp.viewer.last_frame.as_ref()) {
                    if let Some(bmp) = decoded.bitmap_if_ready().cloned() {
                        self.switcher.record_thumbnail(&pid, bmp);
                    } else if let Some(surf) = decoded.gpu_surface.as_ref()
                        && self.switcher.thumbnail_needs_refresh(
                            &pid,
                            remote_viewer::SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
                        )
                    {
                        self.thumbnail_worker.submit_if_due(
                            &pid,
                            std::sync::Arc::clone(surf),
                            decoded.width,
                            decoded.height,
                            remote_viewer::SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
                        );
                    }
                }
            }
        }
        focus_main
    }

    #[allow(clippy::too_many_lines)]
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
            "diag_export" => {
                self.diag_exporting = false;
                if let Ok(report) = serde_json::from_value::<DiagnosticBundleReport>(data) {
                    self.last_diag_export = Some(report);
                }
            }
            "diag_export_cancelled" => {
                self.diag_exporting = false;
            }
            "trace_status" => {
                if let Ok(status) = serde_json::from_value::<TraceStatus>(data) {
                    self.viewer.trace_status = status.clone();
                    for vp in self.slide_viewports.values_mut() {
                        vp.viewer.trace_status = status.clone();
                    }
                    self.trace_status = status;
                }
            }
            "traffic_summary" => {
                if let Ok(summary) = serde_json::from_value::<RuntimeTrafficSnapshot>(data) {
                    self.viewer.traffic_summary = summary.clone();
                    for vp in self.slide_viewports.values_mut() {
                        vp.viewer.traffic_summary = summary.clone();
                    }
                    self.traffic_summary = summary;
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
            "relay_probe" => {
                self.relay_probe_running = false;
                if let Ok(report) = serde_json::from_value::<RelayProbeSnapshot>(data) {
                    self.relay_probe_report = Some(report);
                }
            }
            "relay_uri_imported" => {
                self.relay_uri_input.clear();
                self.relay_token_input.clear();
                self.relay_addr_synced.clear();
                self.relay_pin_synced.clear();
                self.relay_name_synced.clear();
            }
            "open_remote_viewer" => {
                let is_local = data
                    .get("is_local")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let device_id = data.get("device_id").and_then(Value::as_str);
                let mode = data.get("mode").and_then(Value::as_str).and_then(|s| {
                    match s.trim().to_ascii_lowercase().as_str() {
                        "hybrid" | "hybrid_adaptive" => {
                            Some(unbezel_runtime::UspStreamMode::HybridAdaptive)
                        }
                        "video" | "ultra_low_latency_video" => {
                            Some(unbezel_runtime::UspStreamMode::UltraLowLatencyVideo)
                        }
                        "sharp" | "sharp_desktop" => {
                            Some(unbezel_runtime::UspStreamMode::SharpDesktop)
                        }
                        _ => None,
                    }
                });
                let max_width = data
                    .get("max_width")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                let display_index = data
                    .get("display_index")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                let audio = data.get("audio").and_then(Value::as_bool);
                // A new CLI start has a fresh stats record even when its options match.
                if data.get("restart_stream") == Some(&Value::Bool(true))
                    && self
                        .viewer
                        .target
                        .as_ref()
                        .is_some_and(|current| match current {
                            UiTarget::Peer(id) => !is_local && Some(id.as_str()) == device_id,
                            UiTarget::Local => is_local,
                        })
                    && let Some(stop) = self.viewer.stop_stream()
                {
                    self.send(stop);
                }
                if is_local {
                    self.open_remote_viewer_with_options(
                        UiTarget::Local,
                        mode,
                        max_width,
                        display_index,
                        audio,
                    );
                } else if let Some(id) = device_id
                    && !id.trim().is_empty()
                {
                    self.open_remote_viewer_with_options(
                        UiTarget::Peer(id.to_owned()),
                        mode,
                        max_width,
                        display_index,
                        audio,
                    );
                }
            }
            "close_remote_viewer" => {
                let device_id = data.get("device_id").and_then(Value::as_str);
                self.close_remote_viewer(device_id);
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_lines)]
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
        let next_relay_mode = if next.relay.mode.eq_ignore_ascii_case("official") {
            RelayModeChoice::Official
        } else {
            RelayModeChoice::Custom
        };
        if self.relay_mode_choice != next_relay_mode
            && self.snap.relay.mode != next.relay.mode
        {
            self.relay_mode_choice = next_relay_mode;
        }
        if self.relay_addr_synced != next.relay.control_addr {
            self.relay_addr_synced.clone_from(&next.relay.control_addr);
            self.relay_addr_input.clone_from(&next.relay.control_addr);
        }
        if self.relay_pin_synced != next.relay.tls_sha256_pin {
            self.relay_pin_synced.clone_from(&next.relay.tls_sha256_pin);
            self.relay_pin_input.clone_from(&next.relay.tls_sha256_pin);
        }
        if self.relay_name_synced != next.relay.node_name {
            self.relay_name_synced.clone_from(&next.relay.node_name);
            self.relay_name_input.clone_from(&next.relay.node_name);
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

        if let Some(cmd) = self.viewer.sync_target_from_snapshot(&next) {
            self.send(cmd);
        }
        for cmd in self.viewer.take_pending_control_release() {
            self.send(cmd);
        }
        let mut slide_cmds = Vec::new();
        let now = Instant::now();
        for (&idx, vp) in &mut self.slide_viewports {
            if let Some(cmd) = vp.viewer.sync_target_from_snapshot(&next) {
                slide_cmds.push(cmd);
            }
            slide_cmds.extend(vp.viewer.take_pending_control_release());
            vp.target = vp.viewer.target.clone();
            if vp.is_visible() && vp.target.is_none() && vp.phase != SlidePhase::SlidingOut {
                slide_cmds.extend(vp.begin_slide_out(now));
                if self.active_slide_focus_monitor == Some(idx) {
                    self.active_slide_focus_monitor = None;
                }
            }
        }
        for cmd in slide_cmds {
            self.send(cmd);
        }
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
        if next.cross_device_notify_receive {
            if !next.active_focus.is_empty() && next.active_focus != next.local_id() {
                self.dismiss_notifications_for_peer(&next.active_focus);
            }
            for muted in &next.cross_device_notify_muted_apps {
                if self.notify_hud.dismiss_by_app_all_peers(muted) > 0 && self.notify_hud.is_empty()
                {
                    self.close_notify_hud_requested = true;
                    self.open_notify_hud_requested = false;
                }
            }
        } else if !self.notify_hud.is_empty() {
            self.notify_hud.clear();
            self.close_notify_hud_requested = true;
            self.open_notify_hud_requested = false;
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
            format!("查看版本更新 v{ver}…")
        } else {
            "检查更新…".to_owned()
        };
        let viewer_label = if self.active_remote_screen_id().is_some() {
            "回到画面"
        } else {
            "进入画面"
        };
        let mode_label = format!("工作模式：{}", snap.workspace_mode.label_zh());
        let mut menu = TrayMenu::new()
            .item(TrayItem::new(MENU_ID_STATUS, &snap.status_text).disabled(true))
            .separator()
            .item(TrayItem::new(MENU_ID_SWITCHER, "切换工作区…"))
            .item(TrayItem::new(MENU_ID_WORKSPACE_MODE, &mode_label));
        if self.remote_focus_active() && !self.has_any_visible_slide_viewport() {
            menu = menu.item(TrayItem::new(MENU_ID_PULL_SCREEN, "拉入当前画面"));
        }
        if !snap.reachable_peers.is_empty() {
            menu = menu.separator();
            for (peer_id, label, is_phone) in snap.reachable_peers.iter().take(6) {
                let prefix = if *is_phone { "手机小窗" } else { "进入画面" };
                let item_id = format!("{MENU_ID_PEER_PREFIX}{peer_id}");
                menu = menu.item(TrayItem::new(&item_id, format!("{prefix} · {label}")));
            }
        }
        let menu = menu
            .separator()
            .item(TrayItem::new(MENU_ID_SHOW, "打开主窗口"))
            .item(TrayItem::new(MENU_ID_TABLE_DRAWER, "打开茶几小窗"))
            .item(TrayItem::new(MENU_ID_REMOTE_VIEWER, viewer_label))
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
                    MENU_ID_SWITCHER => {
                        self.toggle_space_switcher();
                    }
                    MENU_ID_WORKSPACE_MODE => {
                        let next = self.snap.workspace_mode.toggled();
                        self.snap.workspace_mode = next;
                        self.send(UiCommand::SetWorkspaceMode {
                            mode: next.to_runtime(),
                        });
                    }
                    MENU_ID_PULL_SCREEN => {
                        self.send(UiCommand::PromotePhysicalToSlide { edge: None });
                    }
                    other if other.starts_with(MENU_ID_PEER_PREFIX) => {
                        if let Some(peer_id) = other.strip_prefix(MENU_ID_PEER_PREFIX)
                            && !peer_id.is_empty()
                        {
                            self.enter_remote_workspace(peer_id, None, false);
                        }
                    }
                    MENU_ID_SHOW => {
                        app.focus_window(Window::MAIN);
                    }
                    MENU_ID_TABLE_DRAWER => {
                        self.open_pinned_table_drawer();
                    }
                    MENU_ID_REMOTE_VIEWER => {
                        if let Some(active_id) =
                            self.active_remote_screen_id().map(str::to_owned)
                        {
                            self.open_remote_viewer(&active_id);
                        } else if self.viewer.target.is_some() {
                            self.open_viewer_requested = true;
                        } else if let Some(peer_id) = self
                            .snap
                            .connected_peers
                            .iter()
                            .find(|p| p.connected || p.reachable)
                            .map(|p| p.device.id.as_str().to_owned())
                        {
                            self.enter_remote_workspace(&peer_id, None, true);
                        } else {
                            self.open_viewer_requested = true;
                        }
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
        self.open_remote_viewer_with_options(UiTarget::Peer(id.to_owned()), None, None, None, None);
    }

    fn open_remote_viewer_with_options(
        &mut self,
        target: UiTarget,
        mode: Option<unbezel_runtime::UspStreamMode>,
        max_width: Option<u32>,
        display_index: Option<u32>,
        audio: Option<bool>,
    ) {
        let apply_opts = |viewer: &mut RemoteViewerState| -> bool {
            let mut changed = false;
            if let Some(m) = mode
                && viewer.stream_mode != m
            {
                viewer.stream_mode = m;
                changed = true;
            }
            if let Some(w) = max_width {
                let preset = match w.clamp(64, 3840) {
                    1600 => StreamResolutionPreset::Standard1600,
                    2560 => StreamResolutionPreset::Qhd2560,
                    3840 => StreamResolutionPreset::Native4K,
                    width => StreamResolutionPreset::Custom(width),
                };
                if viewer.resolution_preset != preset {
                    viewer.resolution_preset = preset;
                    changed = true;
                }
            }
            if let Some(idx) = display_index
                && viewer.display_index != idx
            {
                viewer.display_index = idx;
                changed = true;
            }
            if let Some(en) = audio
                && viewer.audio_enabled != en
            {
                viewer.audio_enabled = en;
                changed = true;
            }
            changed
        };

        let has_explicit_opts =
            mode.is_some() || max_width.is_some() || display_index.is_some() || audio.is_some();
        if !has_explicit_opts
            && let UiTarget::Peer(ref id) = target
            && let Some(mon_idx) = self.slide_monitor_for_peer(id)
        {
            self.handoff_slide_to_viewer(mon_idx);
            return;
        }
        if self.viewer_window_open && self.viewer.target.as_ref() == Some(&target) {
            let options_changed = apply_opts(&mut self.viewer);
            self.viewer.transition_phase = RemoteTransitionPhase::None;
            self.viewer.last_error = None;
            self.open_viewer_requested = true;
            self.close_viewer_requested = false;
            if options_changed && let Some(stop_cmd) = self.viewer.stop_stream() {
                self.send(stop_cmd);
            }
            if !self.viewer.is_usp_active()
                && let Some(cmd) = self.viewer.start_stream()
            {
                self.send(cmd);
            }
            return;
        }
        if let Some(stop_cmd) = self.viewer.select_target(target) {
            self.send(stop_cmd);
        }
        let _ = apply_opts(&mut self.viewer);
        for cmd in self.viewer.take_pending_control_release() {
            self.send(cmd);
        }
        self.open_viewer_requested = true;
        self.close_viewer_requested = false;
        if !self.viewer.is_usp_active()
            && let Some(cmd) = self.viewer.start_stream()
        {
            self.send(cmd);
        }
        self.sync_tray_menu();
    }

    fn close_remote_viewer(&mut self, device_id: Option<&str>) {
        if let Some(target_id) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
            let matches_viewer = match self.viewer.target.as_ref() {
                Some(UiTarget::Peer(id)) => id == target_id,
                Some(UiTarget::Local) => target_id == self.snap.local_id(),
                None => false,
            };
            if !matches_viewer {
                return;
            }
        }
        if let Some(stop_cmd) = self.viewer.stop_stream() {
            self.send(stop_cmd);
        }
        for cmd in self.viewer.take_pending_control_release() {
            self.send(cmd);
        }
        self.viewer_window_open = false;
        self.close_viewer_requested = true;
        self.open_viewer_requested = false;
        self.sync_tray_menu();
    }

    fn select_table(&mut self, id: &str) {
        if self.table_circle_choice != id {
            self.show_table_note = false;
            self.show_table_note_composer = false;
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
        } else if ui.action(ToastNav::Settings) {
            self.active_tab = NavTab::Settings;
            self.settings_tab = SettingsTab::General;
        } else if ui.action(ToastNav::Relay) {
            self.active_tab = NavTab::Settings;
            self.settings_tab = SettingsTab::Relay;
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
                    "desk" => ("去工作空间", ToastNav::Desk),
                    "table" | "share_table" => ("去共享茶几", ToastNav::Table),
                    "share" => ("去查看", ToastNav::Share),
                    "agent" => ("查看终端", ToastNav::Agent),
                    "perms" => ("查看权限", ToastNav::Permissions),
                    "relay" => ("跨网设置", ToastNav::Relay),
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
        let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
        let os_scales: Vec<f32> = ui.monitors().iter().map(|m| m.scale).collect();
        if !os_monitors.is_empty() {
            self.local_os_monitors = os_monitors;
            self.local_os_monitor_scales = os_scales;
        }
        self.handle_toast_navigation(ui);
        self.flush_toasts(ui);
        if let Some(uri) = self.pending_copy_relay_uri.take() {
            ui.copy_text(&uri.0);
            ui.toast("已复制中继配置链接")
                .description("链接内含账号访问凭据，仅粘贴到自己的其他设备使用。")
                .success();
        }

        let hover_message = self.handle_drops(ui);
        let theme = ui.theme();
        let workspace_bg = if self.active_tab == NavTab::Table && !theme.is_dark() {
            Color::hex(0xF3F0E8)
        } else {
            theme.background
        };

        ui.column()
            .w_fill()
            .h_fill()
            .bg(workspace_bg)
            .children(|ui| {
                let ((), top_chrome) = ui.column().w_fill().children_with_response(|ui| {
                    self.render_ac_header(ui, hover_message.as_deref());
                    ui.separator();
                    self.render_global_banners(ui);
                });

                ui.key(self.active_tab, |ui| {
                    if self.active_tab == NavTab::Table {
                        let ((), body) = ui
                            .column()
                            .w_fill()
                            .h(Sizing::FILL)
                            .children_with_response(|ui| self.render_shared_table_card(ui));
                        self.delivery.set_viewport(body.rect());
                    } else {
                        let mut reveal_stage = false;
                        let ((), body) = ui
                            .scroll()
                            .w_fill()
                            .h(Sizing::FILL)
                            .children_with_response(|ui| {
                                ui.column()
                                    .w_fill()
                                    .px(26)
                                    .pt(14)
                                    .pb(18)
                                    .gap(14)
                                    .children(|ui| match self.active_tab {
                                        NavTab::Desk => reveal_stage = self.render_tab_desk(ui),
                                        NavTab::Table => {}
                                        NavTab::Share => {
                                            self.render_page_subhead(ui, "传输记录");
                                            self.render_tab_share(ui);
                                        }
                                        NavTab::Terminal => {
                                            self.render_page_subhead(ui, "终端");
                                            self.render_agent_shell_card(ui);
                                        }
                                        NavTab::Settings => {
                                            self.render_page_subhead(ui, "设置");
                                            self.render_tab_settings(ui);
                                        }
                                    });
                            });
                        self.delivery.set_viewport(body.rect());
                        if reveal_stage {
                            ui.set_scroll_offset(&body, 0);
                        }
                    }
                });

                let ((), bottom_chrome) = ui.column().w_fill().children_with_response(|ui| {
                    ui.separator();
                    self.render_status_footer(ui);
                });
                let measured_chrome = top_chrome.rect().h + bottom_chrome.rect().h;
                if measured_chrome > 0.0 && (measured_chrome - self.table_chrome_h).abs() > 0.5 {
                    self.table_chrome_h = measured_chrome;
                    ui.request_repaint();
                }
            });

        self.render_dialogs(ui);
    }

    fn render_reclaim_button(&mut self, ui: &mut Ui<'_>) {
        if !self.remote_focus_active() {
            return;
        }
        if !self.has_any_visible_slide_viewport()
            && ui
                .button("拉入画面")
                .icon(IconName::Monitor)
                .outline()
                .small()
                .tooltip("把当前远端屏幕直接拉入本机全屏滑入")
                .clicked()
        {
            self.send(UiCommand::PromotePhysicalToSlide { edge: None });
        }
        if ui
            .button("收回键鼠   Esc × 2")
            .icon(IconName::Keyboard)
            .primary()
            .small()
            .tooltip(format!(
                "键鼠在「{}」，连按两次 Esc 收回",
                self.snap.active_focus
            ))
            .clicked()
        {
            self.send(UiCommand::EmergencyEscape);
        }
    }

    fn render_ac_header_left(&mut self, ui: &mut Ui<'_>) {
        ui.image(wordmark()).size(112, 36);
        // Workspace Mode pill switch (`同桌态` / `随身态`) balanced cleanly on the left side.
        let mode = self.snap.workspace_mode;
        let is_portable = mode.is_portable();
        let mode_tip = if is_portable {
            "随身态：所有已配置桌面跨屏自动滑入本机屏幕（点击切回同桌态 · Cmd/Ctrl + Shift + M）"
        } else {
            "同桌态：局域网邻屏按实体方位跨屏，跨网/滑入设备滑入本机（点击切换随身态 · Cmd/Ctrl + Shift + M）"
        };
        let mode_btn = ui.button(mode.label_zh()).small().tooltip(mode_tip);
        let mode_clicked = if is_portable {
            mode_btn.primary().clicked()
        } else {
            mode_btn.outline().clicked()
        };
        if mode_clicked {
            let next = mode.toggled();
            self.snap.workspace_mode = next;
            self.send(UiCommand::SetWorkspaceMode {
                mode: next.to_runtime(),
            });
        }
        if self.active_tab == NavTab::Table && ui.window_size().0 >= 1140. {
            let visibility = match self.visibility_choice.as_str() {
                "discoverable" => "可发现",
                "trusted_only" => "仅已配对",
                _ => "暂不接收",
            };
            let surface = ui.theme().surface;
            ui.row()
                .max_w(146)
                .items_center()
                .gap(5)
                .px(8)
                .py(4)
                .rounded(14)
                .bg(surface)
                .children(|ui| {
                    ui.text(self.snap.local_id())
                        .text_sm()
                        .truncate()
                        .tooltip(self.snap.local_id());
                    ui.text(visibility).text_sm().muted();
                });
        }
        if matches!(self.active_tab, NavTab::Terminal)
            && ui
                .button("返回工作空间")
                .icon(IconName::ChevronLeft)
                .ghost()
                .small()
                .clicked()
        {
            self.active_tab = NavTab::Desk;
        }
    }

    fn render_ac_header_right(&mut self, ui: &mut Ui<'_>) {
        let compact_tools = self.active_tab == NavTab::Table || self.remote_focus_active();
        self.render_reclaim_button(ui);

        // Global Space Switcher button (`Option/Alt + Space`) — always crisp icon-only tool
        if header_tool_button(
            ui,
            "切换工作区…",
            IconName::Search,
            self.switcher.open,
            "全局工作区切换器（Option/Alt + Space）",
            true,
        ) {
            self.toggle_space_switcher();
        }

        let parked_count = self.snap.parked_shelf.len();
        let share_tip = if parked_count > 0 {
            format!("传输记录 · {parked_count} 项待接收")
        } else {
            "传输记录".to_owned()
        };
        if header_tool_button(
            ui,
            "传输记录",
            IconName::Inbox,
            self.active_tab == NavTab::Share,
            &share_tip,
            compact_tools,
        ) {
            self.active_tab = NavTab::Share;
        }
        if parked_count > 0 {
            ui.badge(parked_count.to_string()).primary();
        }

        let needs_perm = self.snap.permissions.needs_accessibility_prompt
            && !self.snap.permissions.accessibility;
        let settings_tip = if needs_perm {
            "设置 · 需要系统权限"
        } else {
            "设置"
        };
        if header_tool_button(
            ui,
            "设置",
            IconName::Settings,
            self.active_tab == NavTab::Settings,
            settings_tip,
            compact_tools,
        ) {
            self.active_tab = NavTab::Settings;
        }
        if needs_perm {
            ui.badge("!").warning();
        }
    }

    fn render_ac_header(&mut self, ui: &mut Ui<'_>, drop_hint: Option<&str>) {
        let theme = ui.theme();
        let bar_bg = if self.active_tab == NavTab::Table && !theme.is_dark() {
            Color::hex(0xFAF8F3)
        } else {
            theme.surface
        };
        let capsule_bg = if self.active_tab == NavTab::Table && !theme.is_dark() {
            Color::hex(0xFFFFFF)
        } else {
            theme.muted
        };
        // Keep the workspace capsule truly centered via symmetric side columns whenever
        // both sides comfortably fit; fall back to compact spacers at narrow widths with reclaim shown.
        let symmetric = !(self.remote_focus_active() && ui.window_size().0 < 1080.);

        ui.row()
            .w_fill()
            .h(58)
            .px(22)
            .gap(12)
            .bg(bar_bg)
            .items_center()
            .children(|ui| {
                if let Some(hint) = drop_hint {
                    ui.row()
                        .w(Sizing::FILL)
                        .gap(10)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Upload)
                                .size(18)
                                .text_color(brand_ink(&theme));
                            ui.text(hint)
                                .w_fill()
                                .font_semibold()
                                .text_color(brand_ink(&theme))
                                .truncate()
                                .tooltip(hint);
                        });
                    self.render_reclaim_button(ui);
                    return;
                }

                if symmetric {
                    ui.row()
                        .w(Sizing::FILL)
                        .gap(12)
                        .items_center()
                        .children(|ui| self.render_ac_header_left(ui));
                    self.render_workspace_capsule(ui, capsule_bg);
                    ui.row()
                        .w(Sizing::FILL)
                        .gap(10)
                        .items_center()
                        .justify_end()
                        .children(|ui| self.render_ac_header_right(ui));
                } else {
                    self.render_ac_header_left(ui);
                    ui.spacer();
                    self.render_workspace_capsule(ui, capsule_bg);
                    ui.spacer();
                    self.render_ac_header_right(ui);
                }
            });
    }

    fn render_workspace_capsule(&mut self, ui: &mut Ui<'_>, capsule_bg: Color) {
        let reachable_count = self
            .snap
            .connected_peers
            .iter()
            .filter(|p| p.connected || p.reachable)
            .count();
        let invites_count = self.snap.pending_circle_invites.len();
        let desk_active = matches!(self.active_tab, NavTab::Desk | NavTab::Terminal);
        let table_active = self.active_tab == NavTab::Table;

        ui.row()
            .p(4)
            .gap(4)
            .rounded(18)
            .bg(capsule_bg)
            .items_center()
            .children(|ui| {
                let desk_tip = if reachable_count > 0 {
                    format!("工作空间 · {reachable_count} 台可达")
                } else {
                    "工作空间".to_owned()
                };
                let desk_btn = ui
                    .button("工作空间")
                    .icon(IconName::Monitor)
                    .small()
                    .tooltip(desk_tip);
                let desk_clicked = if desk_active {
                    desk_btn.primary().clicked()
                } else {
                    desk_btn.ghost().clicked()
                };
                if desk_clicked {
                    self.active_tab = NavTab::Desk;
                }

                let table_tip = if invites_count > 0 {
                    format!("共享茶几 · {invites_count} 条待处理邀请")
                } else {
                    "共享茶几".to_owned()
                };
                let table_btn = ui
                    .button("共享茶几")
                    .icon(IconName::Layers)
                    .small()
                    .tooltip(table_tip);
                let table_clicked = if table_active {
                    table_btn.primary().clicked()
                } else {
                    table_btn.ghost().clicked()
                };
                if table_clicked {
                    self.active_tab = NavTab::Table;
                }
                if invites_count > 0 && !table_active {
                    ui.badge(invites_count.to_string()).primary();
                }
            });
    }

    fn render_page_subhead(&mut self, ui: &mut Ui<'_>, title: &str) {
        ui.row()
            .w_fill()
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text(title).text_size(21).font_bold();
                ui.spacer();
                match self.active_tab {
                    NavTab::Share => {
                        if ui
                            .button("收件箱")
                            .icon(IconName::Inbox)
                            .outline()
                            .small()
                            .clicked()
                        {
                            self.send(UiCommand::OpenInbox);
                        }
                    }
                    NavTab::Settings => self.render_settings_actions(ui),
                    NavTab::Desk | NavTab::Table | NavTab::Terminal => {}
                }
            });
    }

    fn render_status_footer(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let bar_bg = if self.active_tab == NavTab::Table && !theme.is_dark() {
            Color::hex(0xFAF8F3)
        } else {
            theme.surface
        };
        let vis_opts = [
            ("discoverable", "可被附近设备发现"),
            ("trusted_only", "仅允许已配对设备"),
            ("hidden", "暂不接收新连接"),
        ];
        let current_vis_label = vis_opts
            .iter()
            .find(|(mode, _)| *mode == self.visibility_choice)
            .map_or("可被附近设备发现", |(_, label)| *label);

        ui.row()
            .w_fill()
            .h(40)
            .px(20)
            .gap(10)
            .bg(bar_bg)
            .items_center()
            .children(|ui| {
                ui.row()
                    .w(Sizing::FILL)
                    .gap(10)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Laptop)
                            .size(16)
                            .text_color(theme.muted_foreground);
                        let local_max_w = if self.snap.relay.enabled { 148 } else { 190 };
                        ui.row().max_w(local_max_w).items_center().children(|ui| {
                            ui.text(self.snap.local_id())
                                .text_sm()
                                .font_semibold()
                                .truncate()
                                .tooltip(self.snap.local_id());
                        });
                        let vis_trigger = ui
                            .button(current_vis_label)
                            .outline()
                            .small()
                            .icon_end(IconName::ChevronDown)
                            .tooltip("本机发现与连接可见性")
                            .response();
                        let vis_open = ui
                            .dropdown_menu(&vis_trigger)
                            .children(|ui| {
                                for (mode, label) in vis_opts {
                                    let active = self.visibility_choice == mode;
                                    if ui.menu_item(label).checked(active).clicked() && !active {
                                        mode.clone_into(&mut self.visibility_choice);
                                        self.send(UiCommand::SetVisibility {
                                            mode: mode.to_owned(),
                                        });
                                    }
                                }
                            })
                            .is_some();
                        if vis_open {
                            self.delivery.set_popup_open();
                        }
                        let fp = &self.snap.fingerprint;
                        let fp_max_w = if self.snap.relay.enabled { 126 } else { 150 };
                        ui.row().max_w(fp_max_w).items_center().children(|ui| {
                            ui.text(if fp.is_empty() {
                                "等待生成配对码"
                            } else {
                                fp
                            })
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate()
                            .tooltip(format!("本机配对码 {fp}"));
                        });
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

                self.render_relay_status_footer_chip(ui);
                self.render_sidebar_update_footer(ui);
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
                ui.row().gap(8).items_center().children(|ui| {
                    let trace_active = remote_viewer::trace_is_active(&self.trace_status);
                    let trace_label = if trace_active {
                        let rem = remote_viewer::trace_remaining_secs(&self.trace_status);
                        if rem > 0 {
                            format!("停止追踪 ({rem}s)")
                        } else {
                            "停止追踪".to_owned()
                        }
                    } else {
                        "录制 15s 延迟追踪".to_owned()
                    };
                    let trace_btn = ui.button(&trace_label);
                    let trace_btn = if trace_active {
                        trace_btn.primary()
                    } else {
                        trace_btn.outline()
                    };
                    if trace_btn.clicked() {
                        if trace_active {
                            self.send(UiCommand::StopLatencyTrace);
                        } else {
                            self.send(UiCommand::StartLatencyTrace { duration_secs: 15 });
                        }
                    }
                    if ui
                        .button(if self.diag_exporting {
                            "导出中…"
                        } else {
                            "导出诊断包"
                        })
                        .outline()
                        .disabled(self.diag_exporting)
                        .clicked()
                    {
                        self.diag_exporting = true;
                        self.send(UiCommand::ExportDiagnosticBundle { target_peer: None });
                    }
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
                });
            }
            SettingsTab::Access => {
                if ui.button("终端与 SSH 主机").outline().clicked() {
                    self.active_tab = NavTab::Terminal;
                }
            }
            SettingsTab::General
            | SettingsTab::Relay
            | SettingsTab::Crossing
            | SettingsTab::Updates => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_global_banners(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();

        // Active controlled-side remote viewing / control banner with one-click disconnect
        if let Some(status) = self.snap.controlled_by.clone() {
            let mut cmds = Vec::new();
            render_inline_host_control_banner(ui, &self.snap, &status, &mut cmds);
            for cmd in cmds {
                self.send(cmd);
            }
        }

        // macOS Accessibility prompt banner
        if self.snap.permissions.needs_accessibility_prompt && !self.snap.permissions.accessibility
        {
            ui.row().w_fill().px(20).pt(10).children(|ui| {
                ui.row()
                    .w_fill()
                    .px(14)
                    .py(10)
                    .gap(10)
                    .rounded(14)
                    .bg(Color::hex(0xFFFBEB))
                    .border(1, theme.warning.alpha(0.45))
                    .shadow(12, 3, a_card_shadow())
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Shield,
                            theme.warning.alpha(0.18),
                            Color::hex(0xB45309),
                        );
                        ui.text("开启「辅助功能」权限，即可发现设备并跨屏使用键鼠。")
                            .text_sm()
                            .font_semibold()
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
                    .px(14)
                    .py(10)
                    .gap(10)
                    .rounded(14)
                    .bg(Color::hex(0xFEF2F2))
                    .border(1, theme.danger.alpha(0.42))
                    .shadow(12, 3, a_card_shadow())
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Warning,
                            theme.danger.alpha(0.15),
                            theme.danger,
                        );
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
                    .px(16)
                    .py(12)
                    .gap(8)
                    .rounded(14)
                    .bg(theme.surface)
                    .border(1, theme.accent.alpha(0.40))
                    .shadow(16, 4, a_card_shadow())
                    .children(|ui| {
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            render_section_badge(
                                ui,
                                IconName::Users,
                                brand_wash(&theme),
                                brand_ink(&theme),
                            );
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
                                });
                            }
                            if ui.button("拒绝").danger().small().clicked() {
                                respond_cmd = Some(UiCommand::RespondCircleInvite {
                                    pending_invite_id: inv.pending_invite_id.clone(),
                                    accept: false,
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
    }

    fn review_pair(&mut self, pair: PendingPairModal) {
        self.pending_pair = Some(pair);
        self.open_pair_dialog = true;
    }

    #[allow(clippy::too_many_lines)]
    fn render_device_menu(&mut self, ui: &mut Ui<'_>, id: &str) -> bool {
        let more = ui
            .button("更多操作")
            .icon(IconName::More)
            .icon_only()
            .ghost()
            .small()
            .tooltip("更多操作")
            .response();
        let is_screen_peer = self.snap.screen_peers().any(|p| p.device.id.as_str() == id);
        let is_slide_peer = self.snap.is_configured_slide_screen(id);
        let peer_info = self.snap.peer_by_id(id).map(|p| {
            (
                p.connected,
                p.reachable,
                p.device.platform,
                p.fingerprint.clone(),
            )
        });
        let is_connected = peer_info.as_ref().is_some_and(|(c, _, _, _)| *c);
        let is_reachable = peer_info.as_ref().is_some_and(|(c, r, _, _)| *c || *r);
        let is_phone_peer = peer_info
            .as_ref()
            .is_some_and(|(_, _, plat, _)| is_phone_platform(*plat));
        let personal_fp = self.snap.personal_fingerprint(id).map(str::to_owned);
        let remote_label = if self.active_remote_screen_id() == Some(id) {
            if is_phone_peer {
                "回到小窗"
            } else {
                "回到画面"
            }
        } else if is_phone_peer {
            "手机小窗"
        } else {
            "进入画面"
        };
        let open = ui
            .dropdown_menu(&more)
            .children(|ui| {
                if is_reachable && ui.menu_item(remote_label).clicked() {
                    self.enter_remote_workspace(id, personal_fp.clone(), true);
                }
                if let Some(recipient) = self.snap.file_recipient(id)
                    && ui.menu_item("发文件夹").clicked()
                {
                    self.send(UiCommand::PickAndSendFolder { recipient });
                }
                if is_connected && ui.menu_item("打开终端").clicked() {
                    if !self.exec_running && self.exec_target_choice != id {
                        self.exec_cmd_input.clear();
                        self.exec_cwd_input.clear();
                        id.clone_into(&mut self.exec_target_choice);
                    }
                    self.active_tab = NavTab::Terminal;
                }
                if is_screen_peer {
                    if is_reachable {
                        if ui.menu_item("切换键鼠焦点").clicked() {
                            self.focus_screen(ui, id);
                        }
                        let slide_toggle_label = if is_slide_peer {
                            "切换为实体邻屏"
                        } else if is_phone_peer {
                            "滑出小窗"
                        } else {
                            "滑入本屏"
                        };
                        if ui.menu_item(slide_toggle_label).clicked() {
                            self.send(UiCommand::SetPeerSlideMode {
                                device_id: id.to_owned(),
                                enabled: !is_slide_peer,
                            });
                        }
                        ui.menu_separator();
                    }
                    for (edge, label) in [
                        ("left", "左侧"),
                        ("right", "右侧"),
                        ("top", "上方"),
                        ("bottom", "下方"),
                    ] {
                        if ui.menu_item(format!("移至本机{label}")).clicked()
                            && let Some((generation, fingerprint, admission)) =
                                self.snap.screen_edit_identity(id)
                        {
                            self.send(UiCommand::PlacePeerRelative {
                                generation,
                                fingerprint,
                                admission,
                                device_id: id.to_owned(),
                                edge: edge.to_owned(),
                            });
                        }
                    }
                }
                ui.menu_separator();
                if ui.menu_item("暂停连接").clicked() {
                    if let Some(ref fp) = personal_fp {
                        self.send(UiCommand::PausePersonal {
                            fingerprint: fp.clone(),
                            paused: true,
                        });
                    } else {
                        self.send(UiCommand::DisconnectPeer {
                            device_id: id.to_owned(),
                        });
                    }
                }
                if let Some(ref fp) = personal_fp
                    && ui.menu_item("移除设备").danger().clicked()
                {
                    self.pending_remove_personal = Some((fp.clone(), id.to_owned()));
                    self.open_remove_personal_dialog = true;
                }
            })
            .is_some();
        if open {
            self.delivery.set_popup_open();
        }
        open
    }

    pub(crate) fn render_offline_member_menu(
        &mut self,
        ui: &mut Ui<'_>,
        fp: &str,
        name: &str,
        paused: bool,
    ) {
        let more = ui
            .button("更多操作")
            .icon(IconName::More)
            .icon_only()
            .ghost()
            .small()
            .tooltip("更多操作")
            .response();
        let open = ui
            .dropdown_menu(&more)
            .children(|ui| {
                let toggle_label = if paused { "恢复连接" } else { "暂停连接" };
                if ui.menu_item(toggle_label).clicked() {
                    self.send(UiCommand::PausePersonal {
                        fingerprint: fp.to_owned(),
                        paused: !paused,
                    });
                }
                ui.menu_separator();
                if ui.menu_item("移除设备").danger().clicked() {
                    self.pending_remove_personal = Some((fp.to_owned(), name.to_owned()));
                    self.open_remove_personal_dialog = true;
                }
            })
            .is_some();
        if open {
            self.delivery.set_popup_open();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_discovered_peer_row(&mut self, ui: &mut Ui<'_>, peer: &DiscoveredPeerInfo) {
        let theme = ui.theme();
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
                                self.review_pair(PendingPairModal::new(peer));
                            }
                        });
                    }
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_tab_share(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        self.render_parked_files_card(ui);
        self.render_clipboard(ui);

        if !self.recent_offers.is_empty() {
            ui.column()
                .w_fill()
                .p(18)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(16)
                .shadow(14, 3, a_card_shadow())
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        render_section_badge(ui, IconName::Upload, brand_wash(&theme), brand_ink(&theme));
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("最近发送").text_size(16).font_semibold();
                            ui.text("本次运行发出的直传取件通知（保留最近 6 条）")
                                .text_sm()
                                .muted();
                        });
                    });
                    for offer in &self.recent_offers {
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(10)
                            .gap(10)
                            .rounded(10)
                            .bg(theme.background)
                            .items_center()
                            .children(|ui| {
                                ui.icon(IconName::FileText)
                                    .size(16)
                                    .text_color(brand_ink(&theme));
                                let summary = if offer.count > 1 {
                                    format!("{} 等 {} 个文件", offer.name, offer.count)
                                } else {
                                    offer.name.clone()
                                };
                                ui.text(summary).font_semibold().w(Sizing::FILL).truncate();
                                ui.text(format!("已通知 {}", offer.target))
                                    .text_sm()
                                    .muted()
                                    .truncate();
                                ui.text(format_time_hms(offer.ts_ms))
                                    .text_sm()
                                    .mono()
                                    .muted();
                            });
                    }
                });
        }
        self.render_received_files_card(ui);
    }

    #[allow(clippy::too_many_lines)]
    fn render_clipboard(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let has_retained_inline = self
            .snap
            .last_offer
            .as_ref()
            .is_some_and(|offer| offer.retained_inline);
        let has_files = self.snap.last_offer.as_ref().is_some_and(|offer| {
            offer
                .mime_types
                .iter()
                .any(|m| m == unbezel_proto::payload::FILE_CLIPBOARD_MIME)
        });
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                if let Some(paste) = &self.paste {
                    paste.content(ui);
                }
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Clipboard,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("跨设备剪贴板").text_size(16).font_semibold();
                            if self.snap.auto_sync_clipboard {
                                ui.badge("自动同步已开").success();
                            } else {
                                ui.badge("手动同步");
                            }
                        });
                        if let Some(offer) = &self.snap.last_offer {
                            ui.text(format!(
                                "最近来自 {} · {} · {}",
                                offer.source,
                                if has_files {
                                    "文件 · 在访达或文件资源管理器中粘贴".to_owned()
                                } else {
                                    mime_types_label(&offer.mime_types)
                                },
                                format_bytes(offer.total_bytes)
                            ))
                            .muted()
                            .text_sm()
                            .truncate();
                        } else {
                            ui.text(if self.snap.auto_sync_clipboard {
                                "已自动同步「我的设备」间的文本、图片（≤ 8 MB）与短信验证码，可直接粘贴。加入茶几不会共享个人剪贴板。"
                            } else {
                                "已在设置中关闭自动同步，可手动拉取或推送。加入茶几不会共享个人剪贴板。"
                            })
                            .text_sm()
                            .muted();
                        }
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        let has_connected_peer =
                            self.snap.connected_peers.iter().any(|p| p.connected);
                        if ui
                            .button("手动拉取远端剪贴板")
                            .outline()
                            .small()
                            .disabled(has_files || (!has_connected_peer && !has_retained_inline))
                            .clicked()
                        {
                            self.send(UiCommand::PasteRemoteClipboard);
                        }
                        if ui
                            .button("立即推送本机剪贴板")
                            .outline()
                            .small()
                            .disabled(!has_connected_peer)
                            .clicked()
                        {
                            self.send(UiCommand::PublishLocalClipboard);
                        }
                    });
                });

                ui.collapsible("按设备读写文本").children(|ui| {
                    let mut targets = build_target_options(&self.snap);
                    targets.insert(0, (None, "请选择设备".into()));
                    ui.row()
                        .w_fill()
                        .pt(8)
                        .gap(8)
                        .items_center()
                        .children(|ui| {
                            if ui
                                .select(&mut self.clip_target_choice, &targets)
                                .small()
                                .w(140)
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
    fn render_parked_files_card(&mut self, ui: &mut Ui<'_>) {
        if self.snap.parked_shelf.is_empty() {
            return;
        }
        let theme = ui.theme();
        let parked = self.snap.parked_shelf.clone();
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.accent.alpha(0.38))
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .gap(10)
                    .items_center()
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Download,
                            brand_wash(&theme),
                            brand_ink(&theme),
                        );
                        ui.text("待接收文件").text_size(16).font_semibold();
                        ui.badge(format!("{} 项", parked.len())).primary();
                        ui.spacer();
                    });

                for item in parked {
                    ui.key(item.id, |ui| {
                        ui.row()
                            .w_fill()
                            .px(14)
                            .py(12)
                            .gap(12)
                            .bg(theme.background)
                            .rounded(12)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.column().gap(3).w(Sizing::FILL).children(|ui| {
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

    fn render_received_files_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let shelf_files = self.snap.shelf_files.clone();
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(10)
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Inbox,
                            Color::hex(0xECFDF3),
                            Color::hex(0x067647),
                        );
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("已接收文件").text_size(16).font_semibold();
                            ui.text(format!("保存位置：{}", self.snap.inbox_dir))
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui.button("更改目录").outline().small().clicked() {
                                self.send(UiCommand::PickInboxDir);
                            }
                        });
                    });

                if shelf_files.is_empty() {
                    ui.column()
                        .w_fill()
                        .py(28)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.background)
                        .items_center()
                        .children(|ui| {
                            render_section_badge(
                                ui,
                                IconName::Inbox,
                                brand_wash(&theme),
                                brand_ink(&theme),
                            );
                            ui.text("还没有接收记录").font_semibold();
                            ui.text("从其他设备发送或共享茶几拿取的文件，校验完成后会自动保存在这里。")
                                .text_sm()
                                .muted();
                        });
                } else {
                    for file in shelf_files {
                        ui.key(file.id, |ui| {
                            ui.row()
                                .w_fill()
                                .px(14)
                                .py(10)
                                .gap(10)
                                .bg(theme.background)
                                .rounded(10)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.icon(IconName::FileText)
                                        .size(16)
                                        .text_color(brand_ink(&theme));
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
        if !self.show_table_note || !self.show_table_note_composer {
            return None;
        }
        let note = self.table_note_input.trim();
        (!note.is_empty()).then(|| note.to_owned())
    }

    fn clear_table_positions(&mut self, circle_id: String) {
        self.main_table_board.clear_optimistic_positions();
        self.drawer.board.clear_optimistic_positions();
        self.send(UiCommand::ClearTableItemPositions { circle_id });
    }

    #[allow(clippy::too_many_lines)]
    fn render_table_floating_subhead(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let dark = theme.is_dark();
        let circles: Vec<(String, String)> = self
            .snap
            .circles
            .iter()
            .map(|c| (c.circle_id.clone(), c.name.clone()))
            .collect();
        let active_circle = self
            .snap
            .circles
            .iter()
            .find(|c| c.circle_id == self.table_circle_choice);
        let active_name = active_circle.map_or_else(|| "共享茶几".to_owned(), |c| c.name.clone());
        let can_invite = active_circle.is_some_and(state::CircleInfo::can_invite);
        let expires_at = active_circle.and_then(|c| c.expires_at_ms);
        let mut initials = vec!["我".to_owned()];
        let other_parties: Vec<&state::TableParty> = active_circle.map_or_default(|c| {
            c.parties
                .iter()
                .filter(|p| Some(p.id.as_str()) != c.party.as_deref())
                .collect()
        });
        let party_count = other_parties.len();
        for party in other_parties.iter().take(3) {
            initials.push(avatar_initial(&party.label));
        }
        let total_members = party_count + 1;
        let pill_theme = Theme {
            radius: 18.0,
            surface: if dark {
                theme.surface
            } else {
                Color::hex(0xFFFFFF).alpha(0.92)
            },
            border_strong: if dark {
                theme.border_strong
            } else {
                Color::hex(0xDED8CB)
            },
            ..theme
        };

        let mut pick_folder = false;
        let mut open_drawer = false;
        let mut open_create = false;
        let mut open_invite = false;
        let mut toggle_members = false;
        let mut selected_table: Option<String> = None;

        ui.row()
            .w_fill()
            .h(60)
            .px(26)
            .gap(12)
            .items_center()
            .children(|ui| {
                // Left: Bold C-style table name switcher ("我家 ⌄") + overlapping avatar member pill
                let title_theme = Theme {
                    font_size: 22.0,
                    control_height: 40.0,
                    radius: 12.0,
                    muted: if dark {
                        theme.muted
                    } else {
                        Color::hex(0xFFFFFF).alpha(0.62)
                    },
                    ..theme
                };
                let title_trigger = ui.with_theme(title_theme, |ui| {
                    ui.row().max_w(260).items_center().children(|ui| {
                        ui.button(&active_name)
                            .ghost()
                            .icon_end(IconName::ChevronDown)
                            .tooltip(&active_name)
                            .response()
                    })
                });
                let title_open = ui
                    .dropdown_menu(&title_trigger)
                    .children(|ui| {
                        for (cid, cname) in &circles {
                            ui.key(cid, |ui| {
                                let active = *cid == self.table_circle_choice;
                                let mut item = ui.menu_item(cname);
                                if active {
                                    item = item
                                        .icon(IconName::Check)
                                        .aria_description("当前已选中");
                                }
                                if item.clicked() && !active {
                                    selected_table = Some(cid.clone());
                                }
                            });
                        }
                        ui.menu_separator();
                        if ui.menu_item("新建茶几").icon(IconName::Plus).clicked() {
                            open_create = true;
                        }
                    })
                    .is_some();
                if title_open {
                    self.delivery.set_popup_open();
                }

                // Overlapping colorful member avatar stack + member visibility button
                let avatar_w = 26.0 + (initials.len().saturating_sub(1) as f32) * 19.0;
                ui.row().gap(6).items_center().children(|ui| {
                    let ring = if dark {
                        theme.background
                    } else {
                        Color::hex(0xF6F3EC)
                    };
                    let av_list = initials.clone();
                    ui.canvas(avatar_w, 28.0).paint(move |p| {
                        paint_member_avatars(p, &av_list, ring);
                    });
                    let members_lbl = if self.show_table_members {
                        "收起成员".to_owned()
                    } else {
                        format!("仅 {total_members} 位成员可见")
                    };
                    let member_theme = Theme {
                        radius: 16.0,
                        foreground: if dark {
                            theme.muted_foreground
                        } else {
                            Color::hex(0x585147)
                        },
                        muted: if dark {
                            theme.muted
                        } else {
                            Color::hex(0xFFFFFF).alpha(0.68)
                        },
                        ..theme
                    };
                    ui.with_theme(member_theme, |ui| {
                        if ui
                            .button(&members_lbl)
                            .ghost()
                            .small()
                            .tooltip("查看或管理茶几成员")
                            .clicked()
                        {
                            toggle_members = true;
                        }
                    });
                });

                if let Some(expires) = expires_at
                    && ui.window_size().0 >= 1040.
                {
                    ui.text(format!("{} 自动关闭", format_time_hms(expires)))
                        .text_sm()
                        .muted();
                }

                ui.spacer();

                // Right: crisp frosted white pill "邀请成员" + compact "..." menu
                ui.with_theme(pill_theme, |ui| {
                    if can_invite
                        && ui
                            .button("邀请成员")
                            .icon(IconName::UserPlus)
                            .outline()
                            .small()
                            .clicked()
                    {
                        open_invite = true;
                    }
                    let more = ui
                        .button("更多操作")
                        .icon(IconName::More)
                        .icon_only()
                        .outline()
                        .small()
                        .tooltip("更多操作")
                        .response();
                    let more_open = ui
                        .dropdown_menu(&more)
                        .children(|ui| {
                            if ui
                                .menu_item("打开茶几小窗")
                                .icon(IconName::WindowRestore)
                                .clicked()
                            {
                                open_drawer = true;
                            }
                            if ui
                                .menu_item("放文件夹")
                                .icon(IconName::FolderOpen)
                                .clicked()
                            {
                                pick_folder = true;
                            }
                            if ui
                                .menu_item(if self.show_table_note {
                                    "移除备注"
                                } else {
                                    "添加备注"
                                })
                                .icon(IconName::Edit)
                                .clicked()
                            {
                                self.show_table_note = !self.show_table_note;
                                self.table_note_input.clear();
                                if self.show_table_note {
                                    self.show_table_note_composer = true;
                                }
                            }
                            ui.menu_separator();
                            if ui.menu_item("新建茶几").icon(IconName::Plus).clicked() {
                                open_create = true;
                            }
                        })
                        .is_some();
                    if more_open {
                        self.delivery.set_popup_open();
                    }
                });
            });

        if let Some(cid) = selected_table {
            self.select_table(&cid);
        }
        if toggle_members {
            self.show_table_members = !self.show_table_members;
        }
        if open_invite {
            self.open_invite_circle_modal(self.table_circle_choice.clone());
        }
        if open_create {
            self.open_create_circle_wizard();
        }
        if open_drawer {
            self.open_pinned_table_drawer();
        }
        if pick_folder {
            self.send(UiCommand::PickTableFiles {
                circle_id: self.table_circle_choice.clone(),
                note: self.table_note(),
                pick_folder: true,
            });
        }
    }

    fn render_table_members_popover(&self, ui: &mut Ui<'_>, table_height: f32) -> Option<cpui::Rect> {
        if !self.show_table_members {
            return None;
        }
        let circle = self
            .snap
            .circles
            .iter()
            .find(|c| c.circle_id == self.table_circle_choice)?;
        let theme = ui.theme();
        let border = if theme.is_dark() {
            theme.border_strong
        } else {
            Color::hex(0xDFD9CC)
        };
        let panel_w = (ui.window_size().0 - 52.0).min(380.0);
        let max_panel_h = (table_height - 144.0).clamp(150.0, 360.0);
        let others: Vec<&state::TableParty> = circle
            .parties
            .iter()
            .filter(|m| Some(m.id.as_str()) != circle.party.as_deref())
            .collect();
        let list_cap = (max_panel_h - 86.0).max(72.0);
        let needs_scroll = (others.len() as f32) * 38.0 > list_cap;

        let ((), resp) = ui
            .column()
            .absolute()
            .top(58)
            .left(26)
            .w(panel_w)
            .gap(8)
            .p(14)
            .rounded(14)
            .bg(theme.surface)
            .border(1, border)
            .shadow(20, 8, Color::hex(0x281F10).alpha(0.14))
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
                    if needs_scroll {
                        ui.scroll().w_fill().h(list_cap).children(|ui| {
                            ui.column().w_fill().gap(8).children(|ui| {
                                for member in &others {
                                    self.render_table_party(ui, circle, member);
                                }
                            });
                        });
                    } else {
                        for member in &others {
                            self.render_table_party(ui, circle, member);
                        }
                    }
                    if let Some(expires) = circle.expires_at_ms {
                        ui.text(format!("{} 自动关闭", format_time_hms(expires)))
                            .text_sm()
                            .muted();
                    }
                });
            });
        Some(resp.rect())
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

    fn render_table_floating_composer(&mut self, ui: &mut Ui<'_>) -> Option<cpui::Rect> {
        if !self.show_table_note_composer {
            return None;
        }
        let theme = ui.theme();
        let border = if theme.is_dark() {
            theme.border_strong
        } else {
            Color::hex(0xDFD9CC)
        };
        let card_w = (ui.window_size().0 - 52.0).min(540.0);
        let mut card_rect = None;
        ui.row()
            .absolute()
            .inset_x(20)
            .bottom(76)
            .justify_center()
            .children(|ui| {
                let ((), resp) = ui
                    .row()
                    .w(card_w)
                    .p(10)
                    .gap(8)
                    .rounded(16)
                    .bg(theme.surface)
                    .border(1, border)
                    .shadow(22, 8, Color::hex(0x281F10).alpha(0.14))
                    .items_center()
                    .children_with_response(|ui| {
                        let text_resp = ui
                            .text_input(&mut self.table_text_input)
                            .placeholder("写便签或粘贴链接，按 Enter 放到茶几")
                            .w(Sizing::FILL)
                            .small()
                            .response();
                        if render_tracked_edit_menu(ui, &text_resp, &self.table_text_input) {
                            self.delivery.set_popup_open();
                        }
                        let submitted = text_resp.submitted();
                        if self.show_table_note {
                            let note_resp = ui
                                .text_input(&mut self.table_note_input)
                                .placeholder("附加备注")
                                .tooltip("备注会随文件、文件夹或便签一起分享")
                                .small()
                                .w(136)
                                .response();
                            if render_tracked_edit_menu(ui, &note_resp, &self.table_note_input) {
                                self.delivery.set_popup_open();
                            }
                        }
                        let empty = self.table_text_input.trim().is_empty();
                        let clicked = ui
                            .button("放便签")
                            .icon(IconName::Send)
                            .primary()
                            .small()
                            .disabled(empty)
                            .clicked();
                        if (submitted || clicked) && !empty {
                            let note = self.table_note();
                            self.send(UiCommand::PublishTableText {
                                circle_id: self.table_circle_choice.clone(),
                                text: self.table_text_input.trim().to_owned(),
                                note,
                                drop_pos: None,
                            });
                            self.table_text_input.clear();
                            self.table_note_input.clear();
                            self.show_table_note_composer = false;
                        }
                        if ui
                            .button("关闭便签栏")
                            .icon(IconName::Close)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("收起便签输入")
                            .clicked()
                        {
                            self.show_table_note_composer = false;
                        }
                    });
                card_rect = Some(resp.rect());
            });
        card_rect
    }

    fn render_table_dock_pill(
        ui: &mut Ui<'_>,
        count: usize,
        composer_open: bool,
        do_sort: &mut bool,
        do_toggle_note: &mut bool,
        do_pick_files: &mut bool,
    ) -> cpui::Rect {
        let theme = ui.theme();
        let dark = theme.is_dark();
        let dock_bg = if dark {
            theme.surface.alpha(0.95)
        } else {
            Color::hex(0xFFFFFF).alpha(0.93)
        };
        let dock_border = if dark {
            theme.border_strong
        } else {
            Color::hex(0xE6E2D8)
        };
        let dock_shadow = if dark {
            Color::hex(0x000000).alpha(0.40)
        } else {
            Color::hex(0x281F10).alpha(0.14)
        };
        let dock_theme = Theme {
            radius: 20.0,
            control_height: 36.0,
            ..theme
        };

        let ((), resp) = ui
            .row()
            .px(7)
            .py(5)
            .gap(4)
            .rounded(26)
            .bg(dock_bg)
            .border(1, dock_border)
            .shadow(24, 8, dock_shadow)
            .items_center()
            .children_with_response(|ui| {
                ui.with_theme(dock_theme, |ui| {
                    if ui
                        .button("整理")
                        .icon(IconName::Modules)
                        .ghost()
                        .disabled(count == 0)
                        .tooltip("整理当前茶几（所有成员可见）")
                        .clicked()
                    {
                        *do_sort = true;
                    }
                    ui.vertical_separator();
                    let note_btn = ui
                        .button("写便签")
                        .icon(IconName::Edit)
                        .tooltip("在茶几上放一张便签或链接");
                    let note_clicked = if composer_open {
                        note_btn.outline().clicked()
                    } else {
                        note_btn.ghost().clicked()
                    };
                    if note_clicked {
                        *do_toggle_note = true;
                    }
                    if ui
                        .button("放文件")
                        .icon(IconName::Plus)
                        .primary()
                        .tooltip("选择文件放到当前茶几")
                        .clicked()
                    {
                        *do_pick_files = true;
                    }
                });
            });
        resp.rect()
    }

    fn render_table_floating_dock(&mut self, ui: &mut Ui<'_>, count: usize) -> cpui::Rect {
        let theme = ui.theme();
        let foot_ink = if theme.is_dark() {
            theme.muted_foreground
        } else {
            Color::hex(0x665F54)
        };
        let focus_name = if self.snap.active_focus.is_empty() {
            self.snap.local_id()
        } else {
            &self.snap.active_focus
        };
        let show_side_notes = ui.window_size().0 >= 960.0;
        let composer_open = self.show_table_note_composer;
        let mut do_sort = false;
        let mut do_toggle_note = false;
        let mut do_pick_files = false;
        let mut dock_rect = cpui::Rect::new(0.0, 0.0, 0.0, 0.0);

        ui.row()
            .absolute()
            .inset_x(26)
            .bottom(14)
            .h(52)
            .gap(12)
            .items_center()
            .children(|ui| {
                if show_side_notes {
                    ui.row()
                        .w(Sizing::FILL)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Layers).size(15).text_color(foot_ink);
                            ui.text(if count > 0 {
                                format!("{count} 件物品 · 拖动自由摆放")
                            } else {
                                "拖入文件或写便签".to_owned()
                            })
                            .text_sm()
                            .text_color(foot_ink)
                            .truncate();
                        });
                } else {
                    ui.spacer();
                }

                dock_rect = Self::render_table_dock_pill(
                    ui,
                    count,
                    composer_open,
                    &mut do_sort,
                    &mut do_toggle_note,
                    &mut do_pick_files,
                );

                if show_side_notes {
                    ui.row()
                        .w(Sizing::FILL)
                        .gap(6)
                        .items_center()
                        .justify_end()
                        .children(|ui| {
                            ui.icon(IconName::Keyboard).size(15).text_color(foot_ink);
                            ui.text(format!("键鼠在 {focus_name}"))
                                .text_sm()
                                .text_color(foot_ink)
                                .truncate();
                        });
                } else {
                    ui.spacer();
                }
            });

        if do_sort {
            self.clear_table_positions(self.table_circle_choice.clone());
        }
        if do_toggle_note {
            self.show_table_note_composer = !self.show_table_note_composer;
        }
        if do_pick_files {
            self.send(UiCommand::PickTableFiles {
                circle_id: self.table_circle_choice.clone(),
                note: self.table_note(),
                pick_folder: false,
            });
        }
        dock_rect
    }

    fn render_shared_table_card(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let chrome_h = if self.table_chrome_h > 0.0 {
            self.table_chrome_h
        } else {
            100.0
        };
        let height = (ui.window_size().1 - chrome_h).max(200.0);

        if self.snap.circles.is_empty() {
            ui.stack().w_fill().h(height).children(|ui| {
                ui.canvas(Sizing::FILL, height).paint(|p| {
                    table_drawer::paint_full_tabletop_backdrop(p, false);
                });
                ui.column()
                    .w_fill()
                    .h(height)
                    .gap(12)
                    .items_center()
                    .justify_center()
                    .children(|ui| {
                        ui.icon(IconName::Layers).size(40).text_color(brand_ink(&theme));
                        ui.text("和家人或同事共享文件").text_size(17).font_bold();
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
            });
            return;
        }

        let active_cid = self.table_circle_choice.clone();
        self.drawer.mark_read(&active_cid);
        let count = self
            .snap
            .shared_table_items
            .iter()
            .filter(|it| it.circle_id == active_cid)
            .count();

        let mut board_cmds = Vec::new();
        let mut board_feedback = None;

        ui.stack().w_fill().h(height).children(|ui| {
            // Full-bleed sunlit tabletop canvas underneath floating header & capsule dock
            let _ = render_coffee_table_canvas(
                ui,
                &self.snap,
                &active_cid,
                height,
                self.delivery.highlights_table(&active_cid),
                None,
                &self.table_thumbs,
                &mut self.main_table_board,
                &self.backend_tx,
                &mut board_cmds,
                &mut board_feedback,
            );
            if self.main_table_board.context_menu_open {
                self.delivery.set_popup_open();
            }

            self.main_table_board.begin_overlays();

            // Floating transparent subhead at top of tabletop
            let ((), subhead_resp) = ui
                .column()
                .absolute()
                .top(0)
                .inset_x(0)
                .children_with_response(|ui| {
                    self.render_table_floating_subhead(ui);
                });
            self.main_table_board.block_overlay(subhead_resp.rect());
            self.delivery.block(subhead_resp.rect());

            if let Some(pop_rect) = self.render_table_members_popover(ui, height) {
                self.main_table_board.block_overlay(pop_rect);
                self.delivery.block(pop_rect);
            }
            if let Some(comp_rect) = self.render_table_floating_composer(ui) {
                self.main_table_board.block_overlay(comp_rect);
                self.delivery.block_composer(comp_rect);
            }
            let dock_rect = self.render_table_floating_dock(ui, count);
            self.main_table_board.block_overlay(dock_rect);
            self.delivery.block(dock_rect);
        });

        for cmd in board_cmds {
            self.send(cmd);
        }
        if let Some(msg) = board_feedback {
            ui.toast(&msg).primary();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_drawer_preference(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut mode = self.snap.table_drawer_mode;
        let mut edge = parse_drawer_edge(&self.snap.table_drawer_edge).unwrap_or(Edge::Top);
        let previous = (mode, edge);
        ui.column()
            .w_fill()
            .p(18)
            .gap(14)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Coffee,
                        Color::hex(0xF6EFE1),
                        Color::hex(0x8C5E1A),
                    );
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.text("茶几小窗").text_size(16).font_semibold();
                        ui.text("悬停或拖文件到屏幕边缘快速唤出轻量茶几")
                            .text_sm()
                            .muted();
                    });
                    ui.badge(if cfg!(target_os = "macos") {
                        "⌥ ⇧ T"
                    } else {
                        "Alt + Shift + T"
                    });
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
                    ui.separator();
                    ui.column().w(284).gap(8).children(|ui| {
                        ui.text("停靠位置").text_sm().font_semibold();
                        // Interactive visual mini-display previews synced with the semantic RadioGroup below
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            for candidate in [Edge::Left, Edge::Top, Edge::Right] {
                                let selected = edge == candidate;
                                ui.column()
                                    .w(88)
                                    .p(8)
                                    .rounded(12)
                                    .bg(if selected {
                                        brand_wash(&theme).alpha(0.75)
                                    } else {
                                        theme.background
                                    })
                                    .border(
                                        1,
                                        if selected {
                                            theme.accent
                                        } else {
                                            theme.border
                                        },
                                    )
                                    .items_center()
                                    .children(|ui| {
                                        let preview_resp = ui
                                            .canvas(68.0, 42.0)
                                            .track_pointer()
                                            .paint(move |p| {
                                                paint_drawer_edge_preview(p, candidate, selected);
                                            });
                                        if preview_resp.hovered() {
                                            ui.set_cursor(cpui::CursorIcon::Pointer);
                                        }
                                        if preview_resp.clicked() {
                                            edge = candidate;
                                        }
                                    });
                            }
                        });
                        ui.segmented(&mut edge)
                            .w_fill()
                            .small()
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
        let mcp_json = self.snap.mcp_config_json();
        let cli_ok = self.snap.cli_available();

        ui.column()
            .w_fill()
            .pt(10)
            .gap(12)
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
                        if ui.button("复制 MCP 配置").icon(IconName::Copy).primary().small().clicked() {
                            ui.copy_text(&mcp_json);
                            ui.toast("已复制 MCP 配置 JSON").success();
                        }
                    });

                ui.collapsible("查看配置 JSON").children(|ui| {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .mt(6)
                        .rounded(10)
                        .bg(Color::hex(0x11141C))
                        .children(|ui| {
                            ui.text(&mcp_json)
                                .w_fill()
                                .text_sm()
                                .mono()
                                .text_color(Color::hex(0xE2E8F0))
                                .selectable();
                        });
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
            .p(18)
            .gap(14)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(10)
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Terminal,
                            Color::hex(0xEEF2FF),
                            brand_ink(&theme),
                        );
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.text("远程命令执行").text_size(16).font_semibold();
                            ui.text("可选择本机、已连接设备或 SSH 主机。")
                                .text_sm()
                                .muted();
                        });
                        if ui
                            .select(&mut self.exec_target_choice, &exec_targets)
                            .small()
                            .w(196)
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
                        .w(180)
                        .small();
                    let run_clicked = ui
                        .button(if self.exec_running {
                            "执行中…"
                        } else {
                            "执行"
                        })
                        .primary()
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
                    let exit_ok = res.exit_code == Some(0) && res.error.is_none();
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

                    // Deep charcoal terminal output console with top metadata header & copy action
                    ui.column()
                        .w_fill()
                        .rounded(12)
                        .bg(Color::hex(0x11141C))
                        .border(1, Color::hex(0x23293A))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(8)
                                .gap(8)
                                .bg(Color::hex(0x181D29))
                                .rounded(11)
                                .items_center()
                                .children(|ui| {
                                    ui.text(format!(
                                        "{} · {} ({}) · {}ms",
                                        res.target_device,
                                        channel,
                                        res.execution_account,
                                        res.duration_ms
                                    ))
                                    .text_sm()
                                    .mono()
                                    .text_color(Color::hex(0x94A3B8))
                                    .w(Sizing::FILL)
                                    .truncate();
                                    let status_txt = format!(
                                        "{} · 退出码 {}",
                                        command_outcome_label(&res.outcome),
                                        exit_str
                                    );
                                    let (pill_bg, pill_fg) = if exit_ok {
                                        (Color::hex(0x0B3B2E), Color::hex(0x6EE7B7))
                                    } else {
                                        (Color::hex(0x45121B), Color::hex(0xFDA4AF))
                                    };
                                    ui.row()
                                        .px(9)
                                        .py(3)
                                        .rounded(99)
                                        .bg(pill_bg)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(status_txt)
                                                .text_size(11.5)
                                                .font_semibold()
                                                .text_color(pill_fg);
                                        });
                                    let dark_btn_theme = Theme {
                                        foreground: Color::hex(0xE2E8F0),
                                        muted: Color::hex(0x283044),
                                        border: Color::hex(0x334155),
                                        ..theme
                                    };
                                    ui.with_theme(dark_btn_theme, |ui| {
                                        if ui
                                            .button("复制输出")
                                            .icon(IconName::Copy)
                                            .ghost()
                                            .small()
                                            .clicked()
                                        {
                                            ui.copy_text(&output);
                                            ui.toast("已复制终端输出").success();
                                        }
                                    });
                                });
                            ui.scroll()
                                .w_fill()
                                .h(220)
                                .p(12)
                                .children(|ui| {
                                    ui.text(&output)
                                        .text_sm()
                                        .mono()
                                        .text_color(Color::hex(0xE2E8F0))
                                        .selectable();
                                });
                        });
                } else {
                    ui.column()
                        .w_fill()
                        .py(28)
                        .gap(6)
                        .rounded(12)
                        .bg(Color::hex(0x11141C))
                        .items_center()
                        .children(|ui| {
                            ui.text("输入命令并回车即可在目标设备上执行")
                                .text_sm()
                                .mono()
                                .text_color(Color::hex(0x94A3B8));
                        });
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_access(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .p(18)
            .gap(14)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(10)
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Shield,
                            brand_wash(&theme),
                            brand_ink(&theme),
                        );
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

                ui.separator();

                let policy = &mut self.policy_draft;
                ui.row().w_fill().gap(16).children(|ui| {
                    ui.column()
                        .w(Sizing::FILL)
                        .p(12)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.background)
                        .children(|ui| {
                            ui.text("画面与控制").text_sm().font_semibold().muted();
                            ui.checkbox(&mut policy.screenshot, "查看画面与截屏");
                            ui.checkbox(&mut policy.input, "远端键鼠输入");
                        });
                    ui.column()
                        .w(Sizing::FILL)
                        .p(12)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.background)
                        .children(|ui| {
                            ui.text("授权目录").text_sm().font_semibold().muted();
                            ui.checkbox(&mut policy.file_read, "读取文件");
                            ui.checkbox(&mut policy.file_write, "写入文件");
                        });
                    ui.column()
                        .w(Sizing::FILL)
                        .p(12)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.background)
                        .children(|ui| {
                            ui.text("其他操作").text_sm().font_semibold().muted();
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

        // Card 2: Privacy Curtain & Lock-on-Disconnect (P3 controlled-side safety)
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Lock,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                        ui.text("被控端隐私与锁屏").text_size(16).font_semibold();
                        ui.text("本机被远端接入控制时，可保护物理屏幕隐私并在断开后自动锁定。")
                            .text_sm()
                            .muted();
                    });
                });

                let mut allow_curtain = self.snap.allow_privacy_curtain;
                if render_pref_switch(
                    ui,
                    "远控时开启隐私黑屏",
                    "允许主控端在接入本机画面时遮挡本机物理屏幕，本机连按 Esc × 3 可随时解除。",
                    &mut allow_curtain,
                ) {
                    self.snap.allow_privacy_curtain = allow_curtain;
                    self.send(UiCommand::SetPrivacySettings {
                        allow_privacy_curtain: allow_curtain,
                        lock_on_remote_disconnect: self.snap.lock_on_remote_disconnect,
                    });
                }

                ui.separator();

                let mut lock_on_disc = self.snap.lock_on_remote_disconnect;
                if render_pref_switch(
                    ui,
                    "断开远控后自动锁屏",
                    "当远端查看或控制会话结束时，自动锁定本机屏幕，防止无人值守设备暴露。",
                    &mut lock_on_disc,
                ) {
                    self.snap.lock_on_remote_disconnect = lock_on_disc;
                    self.send(UiCommand::SetPrivacySettings {
                        allow_privacy_curtain: self.snap.allow_privacy_curtain,
                        lock_on_remote_disconnect: lock_on_disc,
                    });
                }
            });

        ui.column()
            .w_fill()
            .p(18)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.collapsible("AI 接入 · MCP")
                    .children(|ui| self.render_agent_mcp_card(ui));
            });

        let callers = self.snap.callers.clone();
        let records = self.snap.activity_records.clone();
        if callers.is_empty() && records.is_empty() {
            return;
        }
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.text("AI / CLI 调用端与活动记录")
                    .text_size(16)
                    .font_semibold();
                if !callers.is_empty() {
                    for caller in callers {
                        ui.key(&caller.caller_id, |ui| {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(10)
                                .bg(theme.background)
                                .rounded(10)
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

    fn render_tab_settings(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let tab_theme = Theme {
            radius: 18.0,
            radius_sm: 15.0,
            control_height: 36.0,
            muted: if theme.is_dark() {
                theme.muted
            } else {
                Color::hex(0xECEFF5)
            },
            foreground: brand_ink(&theme),
            ..theme
        };

        // Semantic TabList styled as a floating capsule track matching the top A+C header
        ui.with_theme(tab_theme, |ui| {
            ui.tabs(
                &mut self.settings_tab,
                &[
                    (SettingsTab::General, "常规"),
                    (SettingsTab::Relay, "跨网连接"),
                    (SettingsTab::Crossing, "跨屏与茶几"),
                    (SettingsTab::Permissions, "系统权限"),
                    (SettingsTab::Access, "远程访问"),
                    (SettingsTab::Updates, "更新"),
                    (SettingsTab::Diagnostics, "网络与日志"),
                ],
            );
        });

        match self.settings_tab {
            SettingsTab::General => self.render_general(ui),
            SettingsTab::Relay => self.render_relay(ui),
            SettingsTab::Crossing => self.render_crossing(ui),
            SettingsTab::Permissions => self.render_permissions(ui),
            SettingsTab::Access => self.render_access(ui),
            SettingsTab::Updates => self.render_update_management_card(ui),
            SettingsTab::Diagnostics => self.render_diagnostics(ui),
        }
    }

    fn render_relay_status_footer_chip(&mut self, ui: &mut Ui<'_>) {
        if !self.snap.relay.enabled {
            return;
        }
        let st = &self.snap.relay_status;
        let (icon, label, tip) = match st.state.as_str() {
            "ready" => {
                let rtt = st
                    .udp_rtt_ms
                    .or(st.tls_rtt_ms)
                    .map(format_rtt_ms);
                let label = rtt
                    .as_deref()
                    .map_or_else(|| "跨网就绪".to_owned(), |r| format!("跨网 {r}"));
                let node = if self.snap.relay.node_name.trim().is_empty() {
                    self.snap.relay.control_addr.as_str()
                } else {
                    self.snap.relay.node_name.as_str()
                };
                (
                    IconName::Globe,
                    label,
                    format!("跨网中继已就绪（{node}）· 点击进入设置"),
                )
            }
            "connecting" => (
                IconName::Globe,
                "跨网连接中".to_owned(),
                "正在连接跨网中继节点 · 不影响局域网使用 · 点击查看".to_owned(),
            ),
            "auth_failed" => (
                IconName::Warning,
                "跨网认证失败".to_owned(),
                "跨网中继认证失败（不影响局域网）· 点击核对凭据".to_owned(),
            ),
            "udp_blocked" => (
                IconName::Warning,
                "跨网 UDP 受阻".to_owned(),
                "跨网 UDP 转发探测受阻（不影响局域网）· 点击排查".to_owned(),
            ),
            "unconfigured" => (
                IconName::Globe,
                "跨网待配置".to_owned(),
                "跨网连接已开启但节点配置未完成 · 点击前往设置".to_owned(),
            ),
            _ => (
                IconName::Warning,
                "跨网暂不可用".to_owned(),
                st.error
                    .clone()
                    .unwrap_or_else(|| "跨网中继暂不可用（不影响局域网）· 点击查看".to_owned()),
            ),
        };
        if ui
            .button(label)
            .icon(icon)
            .ghost()
            .small()
            .tooltip(tip)
            .clicked()
        {
            self.active_tab = NavTab::Settings;
            self.settings_tab = SettingsTab::Relay;
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_relay(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let st = self.snap.relay_status.clone();
        let cfg = self.snap.relay.clone();

        // Card 1: Master switch, status badge, mode selector, URI bar, node credentials & probe
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Globe,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.text("工作空间中继节点").text_size(16).font_semibold();
                    if cfg.enabled {
                        match st.state.as_str() {
                            "ready" => {
                                let label = st.udp_rtt_ms.or(st.tls_rtt_ms).map_or_else(
                                    || "已就绪".to_owned(),
                                    |ms| format!("已就绪 · {}", format_rtt_ms(ms)),
                                );
                                ui.badge(label).success();
                            }
                            "connecting" => {
                                ui.badge("连接中…").primary();
                            }
                            "udp_blocked" => {
                                ui.badge("UDP 受阻").warning();
                            }
                            "auth_failed" => {
                                ui.badge("认证失败").danger();
                            }
                            "unconfigured" => {
                                ui.badge("待配置").warning();
                            }
                            _ => {
                                ui.badge("连接异常").warning();
                            }
                        }
                    } else {
                        ui.badge("未开启");
                    }
                    if cfg.workspace_synced {
                        ui.badge("已同步至工作空间").primary();
                    } else if !self.snap.personal_joined {
                        ui.badge("未加入空间 · 配对后自动同步");
                    }
                    ui.spacer();
                    if cfg.enabled && st.online_peer_count > 0 {
                        ui.text(format!("{} 台个人设备跨网在线", st.online_peer_count))
                            .text_sm()
                            .muted();
                    }
                });
                ui.text("配置一次即通过端到端加密自动同步至「我的设备」中的所有成员；同局域网设备仍始终优先直连。")
                    .text_sm()
                    .muted();

                let mut enabled = cfg.enabled;
                if render_pref_switch(
                    ui,
                    "启用跨网连接",
                    "开启后，工作空间内的个人设备分处不同网络时可自动互连并打开远程画面；接入同一中继凭据的可发现设备也可跨网首次配对。",
                    &mut enabled,
                ) {
                    self.snap.relay.enabled = enabled;
                    self.send(UiCommand::SaveRelayConfig {
                        enabled: Some(enabled),
                        mode: None,
                        control_addr: None,
                        tls_sha256_pin: None,
                        node_name: None,
                        bearer_token: None,
                        on_demand_only: None,
                        sync_clipboard_over_wan: None,
                        auto_upgrade_lan: None,
                        enable_p2p: None,
                    });
                }

                // Pre-enable / always-clear privacy boundary callout
                ui.row()
                    .w_fill()
                    .p(12)
                    .gap(10)
                    .rounded(12)
                    .bg(theme.background)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Shield)
                            .size(16)
                            .text_color(brand_ink(&theme));
                        ui.text("同中继节点下的可发现设备支持跨网首次配对（需在两端人工核对配对码）；日常跨网连接仅限个人空间内已配对且未暂停的成员，剪贴板统一跟随「自动同步剪贴板」（纯中继自动预拉上限 256 KB，大图与文件按需传输）。中继仅转发端到端密文，无法读取任何内容。")
                            .text_sm()
                            .muted()
                            .w(Sizing::FILL);
                    });

                if cfg.enabled
                    && let Some(ref err) = st.error
                    && !err.trim().is_empty()
                {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(8)
                        .rounded(10)
                        .bg(if st.state == "auth_failed" {
                            Color::hex(0xFEF3F2)
                        } else {
                            Color::hex(0xFFFAEB)
                        })
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Warning).size(15).text_color(
                                if st.state == "auth_failed" {
                                    Color::hex(0xB42318)
                                } else {
                                    Color::hex(0xB54708)
                                },
                            );
                            ui.text(err)
                                .text_sm()
                                .text_color(if st.state == "auth_failed" {
                                    Color::hex(0xB42318)
                                } else {
                                    Color::hex(0xB54708)
                                })
                                .w(Sizing::FILL);
                        });
                }

                ui.separator();

                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("连接方式").font_semibold();
                            ui.text("支持接入自己的公网中继节点；官方托管云服务即将分批开放。")
                                .text_sm()
                                .muted();
                        });
                        let prev_mode = self.relay_mode_choice;
                        ui.segmented(&mut self.relay_mode_choice)
                            .small()
                            .children(|s| {
                                s.item(RelayModeChoice::Custom, "自建中继节点");
                                s.item(RelayModeChoice::Official, "官方云服务（即将开放）");
                            });
                        if self.relay_mode_choice != prev_mode {
                            let mode_str = match self.relay_mode_choice {
                                RelayModeChoice::Custom => "custom",
                                RelayModeChoice::Official => "official",
                            };
                            mode_str.clone_into(&mut self.snap.relay.mode);
                            self.send(UiCommand::SaveRelayConfig {
                                enabled: None,
                                mode: Some(mode_str.to_owned()),
                                control_addr: None,
                                tls_sha256_pin: None,
                                node_name: None,
                                bearer_token: None,
                                on_demand_only: None,
                                sync_clipboard_over_wan: None,
                                auto_upgrade_lan: None,
                                enable_p2p: None,
                            });
                        }
                    });

                if self.relay_mode_choice == RelayModeChoice::Official {
                    ui.row()
                        .w_fill()
                        .p(14)
                        .gap(12)
                        .rounded(12)
                        .bg(brand_wash(&theme).alpha(0.55))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.column().gap(3).w(Sizing::FILL).children(|ui| {
                                ui.text("Unbezel Cloud 官方跨网服务即将开放")
                                    .font_semibold()
                                    .text_color(brand_ink(&theme));
                                ui.text("无需手动填写节点地址或证书指纹，支持就近接入与免配置漫游。现阶段可切换至「自建中继节点」立即使用。")
                                    .text_sm()
                                    .muted();
                            });
                            if ui.button("切回自建节点").outline().small().clicked() {
                                self.relay_mode_choice = RelayModeChoice::Custom;
                                "custom".clone_into(&mut self.snap.relay.mode);
                                self.send(UiCommand::SaveRelayConfig {
                                    enabled: None,
                                    mode: Some("custom".to_owned()),
                                    control_addr: None,
                                    tls_sha256_pin: None,
                                    node_name: None,
                                    bearer_token: None,
                                    on_demand_only: None,
                                    sync_clipboard_over_wan: None,
                                    auto_upgrade_lan: None,
                                    enable_p2p: None,
                                });
                            }
                        });
                } else {
                    ui.separator();

                    // One-click URI import / copy bar
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("一键导入 / 复制配置链接").font_semibold();
                        ui.text("粘贴 unbezel-relay:// 链接即可自动填入节点地址、证书指纹和访问凭据，无需逐项手抄。")
                            .text_sm()
                            .muted();
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            let resp = ui
                                .text_input(&mut self.relay_uri_input)
                                .placeholder("unbezel-relay://host:44781?pin=...&token=...")
                                .password()
                                .revealable()
                                .w(Sizing::FILL)
                                .small()
                                .response();
                            let import_clicked = ui
                                .button("导入")
                                .outline()
                                .small()
                                .disabled(self.relay_uri_input.trim().is_empty())
                                .clicked();
                            if (resp.submitted() || import_clicked)
                                && !self.relay_uri_input.trim().is_empty()
                            {
                                let raw = self.relay_uri_input.trim().to_owned();
                                self.send(UiCommand::ImportRelayUri {
                                    uri: SecretRelayUri(raw),
                                });
                            }
                            if ui
                                .button("复制配置链接")
                                .icon(IconName::Copy)
                                .ghost()
                                .small()
                                .disabled(
                                    cfg.control_addr.trim().is_empty()
                                        || cfg.tls_sha256_pin.trim().len() != 64
                                        || !cfg.has_token,
                                )
                                .clicked()
                            {
                                self.send(UiCommand::CopyRelayUri);
                            }
                        });
                    });

                    ui.separator();

                    // Manual node fields: Control Address + Node Name
                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.column().gap(4).w(Sizing::FILL).children(|ui| {
                            ui.text("控制面地址（Host:Port）").text_sm().font_semibold();
                            ui.text_input(&mut self.relay_addr_input)
                                .placeholder("例如：168.107.59.157:44781")
                                .w_fill()
                                .small();
                        });
                        ui.column().gap(4).w(220).children(|ui| {
                            ui.text("节点名称（可选）").text_sm().font_semibold();
                            ui.text_input(&mut self.relay_name_input)
                                .placeholder("例如：Tokyo 节点")
                                .w_fill()
                                .small();
                        });
                    });

                    // TLS SHA-256 Pin
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.text("TLS 证书 SHA-256 指纹（64 位十六进制）")
                            .text_sm()
                            .font_semibold();
                        ui.text_input(&mut self.relay_pin_input)
                            .placeholder("64 位小写十六进制 SHA-256 证书指纹")
                            .w_fill()
                            .small();
                    });

                    // Masked Bearer Token
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("账号访问凭据（Bearer Token）")
                                .text_sm()
                                .font_semibold();
                            if cfg.has_token {
                                ui.badge("已安全保存").success();
                            } else {
                                ui.badge("未设置").warning();
                            }
                        });
                        let token_placeholder = if cfg.has_token {
                            if cfg.workspace_synced {
                                "已加密同步至工作空间密钥库（留空保持不变，输入新值可轮换全空间凭据）"
                            } else {
                                "已单独保存在本机密钥库（留空保持不变，输入新值可替换）"
                            }
                        } else {
                            "输入中继节点签发的账号访问凭据"
                        };
                        ui.text_input(&mut self.relay_token_input)
                            .placeholder(token_placeholder)
                            .password()
                            .revealable()
                            .w_fill()
                            .small();
                    });

                    // Save & Probe buttons
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui.button("保存").primary().small().clicked() {
                            let new_token = (!self.relay_token_input.trim().is_empty())
                                .then(|| SecretRelayToken(self.relay_token_input.trim().to_owned()));
                            self.send(UiCommand::SaveRelayConfig {
                                enabled: None,
                                mode: Some("custom".to_owned()),
                                control_addr: Some(self.relay_addr_input.trim().to_owned()),
                                tls_sha256_pin: Some(self.relay_pin_input.trim().to_owned()),
                                node_name: Some(self.relay_name_input.trim().to_owned()),
                                bearer_token: new_token,
                                on_demand_only: None,
                                sync_clipboard_over_wan: None,
                                auto_upgrade_lan: None,
                                enable_p2p: None,
                            });
                            self.relay_token_input.clear();
                        }
                        if ui
                            .button(if self.relay_probe_running {
                                "测试中…"
                            } else {
                                "测试连通性"
                            })
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .disabled(self.relay_probe_running)
                            .clicked()
                        {
                            self.relay_probe_running = true;
                            let draft_token = (!self.relay_token_input.trim().is_empty())
                                .then(|| SecretRelayToken(self.relay_token_input.trim().to_owned()));
                            self.send(UiCommand::TestRelayConnection {
                                control_addr: Some(self.relay_addr_input.trim().to_owned()),
                                tls_sha256_pin: Some(self.relay_pin_input.trim().to_owned()),
                                bearer_token: draft_token,
                            });
                        }
                        if !cfg.enabled && cfg.has_token && !cfg.control_addr.trim().is_empty() {
                            ui.spacer();
                            if ui.button("立即启用跨网连接").primary().small().clicked() {
                                self.snap.relay.enabled = true;
                                self.send(UiCommand::SaveRelayConfig {
                                    enabled: Some(true),
                                    mode: None,
                                    control_addr: None,
                                    tls_sha256_pin: None,
                                    node_name: None,
                                    bearer_token: None,
                                    on_demand_only: None,
                                    sync_clipboard_over_wan: None,
                                    auto_upgrade_lan: None,
                                    enable_p2p: None,
                                });
                            }
                        }
                    });

                    // Inline probe results (TLS / Auth / UDP RTT capsules)
                    if let Some(ref rep) = self.relay_probe_report {
                        ui.column()
                            .w_fill()
                            .p(12)
                            .gap(8)
                            .rounded(12)
                            .bg(theme.background)
                            .children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if rep.tls_ok {
                                        let lbl = rep.tls_rtt_ms.map_or_else(
                                            || "TLS 正常".to_owned(),
                                            |ms| format!("TLS · {}", format_rtt_ms(ms)),
                                        );
                                        ui.badge(lbl).success();
                                    } else {
                                        ui.badge("TLS 失败").danger();
                                    }
                                    if rep.auth_ok {
                                        ui.badge("鉴权通过").success();
                                    } else if rep.tls_ok {
                                        ui.badge("鉴权失败").danger();
                                    } else {
                                        ui.badge("鉴权未执行");
                                    }
                                    if rep.udp_ok {
                                        let lbl = rep.udp_rtt_ms.map_or_else(
                                            || "UDP 正常".to_owned(),
                                            |ms| format!("UDP · {}", format_rtt_ms(ms)),
                                        );
                                        ui.badge(lbl).success();
                                    } else if rep.auth_ok {
                                        ui.badge("UDP 受阻").warning();
                                    } else {
                                        ui.badge("UDP 未执行");
                                    }
                                    if let Some(ref udp_addr) = rep.udp_addr {
                                        ui.spacer();
                                        ui.text(format!("UDP {udp_addr}"))
                                            .text_sm()
                                            .mono()
                                            .muted();
                                    }
                                });
                                if let Some(ref err) = rep.error
                                    && !err.trim().is_empty()
                                {
                                    ui.text(err).text_sm().muted().selectable();
                                }
                            });
                    }
                }
            });

        // Card 2: WAN behavior & privacy switches
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::ShieldCheck,
                        Color::hex(0xECFDF3),
                        Color::hex(0x067647),
                    );
                    ui.text("跨网行为与隐私").text_size(16).font_semibold();
                });

                let mut enable_p2p = cfg.enable_p2p;
                if render_pref_switch(
                    ui,
                    "优先尝试 P2P 跨网直连（NAT 打洞）",
                    "跨网建连后自动借助中继节点完成 UDP 打洞，打通后键鼠、画面与文件直连传输以降低延迟；若处于对称型 NAT 则无感保持中继转发。",
                    &mut enable_p2p,
                ) {
                    self.snap.relay.enable_p2p = enable_p2p;
                    self.send(UiCommand::SaveRelayConfig {
                        enabled: None,
                        mode: None,
                        control_addr: None,
                        tls_sha256_pin: None,
                        node_name: None,
                        bearer_token: None,
                        on_demand_only: None,
                        sync_clipboard_over_wan: None,
                        auto_upgrade_lan: None,
                        enable_p2p: Some(enable_p2p),
                    });
                }

                ui.separator();

                let mut on_demand = cfg.on_demand_only;
                if render_pref_switch(
                    ui,
                    "仅在需要时建立跨网连接（省流量）",
                    "本机偏好：默认在后台维持轻量跨网长连（空闲 15 秒心跳、零视频流）并自动升级 P2P 直连，切屏时秒开画面；开启后本机空闲时不保持连接，仅在点击或推边时临时建连。",
                    &mut on_demand,
                ) {
                    self.snap.relay.on_demand_only = on_demand;
                    self.send(UiCommand::SaveRelayConfig {
                        enabled: None,
                        mode: None,
                        control_addr: None,
                        tls_sha256_pin: None,
                        node_name: None,
                        bearer_token: None,
                        on_demand_only: Some(on_demand),
                        sync_clipboard_over_wan: None,
                        auto_upgrade_lan: None,
                        enable_p2p: None,
                    });
                }

                ui.separator();

                let mut auto_upgrade = cfg.auto_upgrade_lan;
                if render_pref_switch(
                    ui,
                    "回到局域网时自动切回直连",
                    "当跨网连接的设备重新在局域网被发现且当前未在远端输入时，自动无感切回低延迟局域网直连并保留屏幕布局。",
                    &mut auto_upgrade,
                ) {
                    self.snap.relay.auto_upgrade_lan = auto_upgrade;
                    self.send(UiCommand::SaveRelayConfig {
                        enabled: None,
                        mode: None,
                        control_addr: None,
                        tls_sha256_pin: None,
                        node_name: None,
                        bearer_token: None,
                        on_demand_only: None,
                        sync_clipboard_over_wan: None,
                        auto_upgrade_lan: Some(auto_upgrade),
                        enable_p2p: None,
                    });
                }
            });

        // Card 3 (collapsible): Security & self-hosted node notes
        ui.column()
            .w_fill()
            .p(18)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.collapsible("跨网安全与自建节点说明").children(|ui| {
                    ui.column().gap(6).pt(8).children(|ui| {
                        ui.text("• 端到端加密：设备间仍执行完整的双向 mTLS QUIC 握手与个人空间名册准入，中继节点只转发密文包，无法解密画面、键鼠、剪贴板或文件。")
                            .text_sm()
                            .muted();
                        ui.text("• 凭据同步与隔离：中继配置通过已准入成员间的端到端 mTLS 个人空间流自动同步（名册仅存 BLAKE3 摘要，凭据单独存于本机 0600 密钥文件），绝不写入 app-config.json、运行日志或导出的诊断包。若设备丢失，移除设备后请同步轮换自建节点的 Bearer Token。")
                            .text_sm()
                            .muted();
                        ui.text("• 自建节点：在公网服务器运行 unbezel-relay node（开放 TCP 44781 控制面与 UDP 44780 数据面/STUN），将生成的 unbezel-relay:// 链接粘贴到各设备导入即可；开启 P2P 打洞后无需额外开放端口。")
                            .text_sm()
                            .muted();
                    });
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_crossing(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::ArrowLeftRight,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.text("跨屏手感").text_size(16).font_semibold();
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
            });

        self.render_drawer_preference(ui);

        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("默认工作模式").font_semibold();
                            ui.text("同桌态保留局域网实体跨屏；随身态下所有跨屏自动滑入本机屏幕。")
                                .text_sm()
                                .muted();
                        });
                        let mut mode = self.snap.workspace_mode;
                        if ui.segmented(&mut mode).small().children(|s| {
                            s.item(WorkspaceModePref::Desk, "同桌态");
                            s.item(WorkspaceModePref::Portable, "随身态");
                        }) {
                            self.snap.workspace_mode = mode;
                            self.send(UiCommand::SetWorkspaceMode {
                                mode: mode.to_runtime(),
                            });
                        }
                    });

                ui.separator();

                let mut audio_follow = self.snap.slide_audio_follow;
                if render_pref_switch(
                    ui,
                    "滑入时自动跟随声音",
                    "全屏滑入远端桌面时自动开启远端声音，滑回本机时自动静音；独立窗口与手机小窗保持手动静音状态。",
                    &mut audio_follow,
                ) {
                    self.snap.slide_audio_follow = audio_follow;
                    self.send(UiCommand::SetSlideAudioFollow {
                        enabled: audio_follow,
                    });
                }
            });

        ui.column()
            .w_fill()
            .p(18)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.collapsible("跨屏操作与快捷键").children(|ui| {
                    ui.column().gap(6).pt(8).children(|ui| {
                        ui.text("• Option / Alt + Space：打开全局工作区切换器。")
                            .text_sm()
                            .muted();
                        ui.text("• Cmd / Ctrl + Shift + M：快速切换「同桌态 / 随身态」。")
                            .text_sm()
                            .muted();
                        ui.text("• 按住 Option / Alt 推边：在同桌态下临时以滑入方式进入实体邻屏。")
                            .text_sm()
                            .muted();
                        ui.text(
                            "• 连按两次 Esc 收回键鼠。Mac 与 Windows 会自动转换 Ctrl 和 Cmd，终端保留 Ctrl。",
                        )
                        .text_sm()
                        .muted();
                        ui.text("• 控制 Android 时，右键或 Esc 返回，中键或 Win / Cmd 回到桌面，滚轮滑动。")
                            .text_sm()
                            .muted();
                        for warn in &self.snap.shortcut_warnings {
                            ui.alert(warn).warning();
                        }
                    });
                });
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_general(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        // Card 1: Local Identity & Inbox Directory
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Laptop,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.text("本机身份与存储").text_size(16).font_semibold();
                });

                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("本机设备名称").font_semibold();
                            ui.text("在跨屏画布与附近设备列表中显示的名称")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            let resp = ui
                                .text_input(&mut self.device_id_input)
                                .placeholder("mac / win")
                                .w(180)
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

                ui.separator();

                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("我的称呼").font_semibold();
                            ui.text("共享茶几中向其他成员显示的署名与头像首字")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            let resp = ui
                                .text_input(&mut self.owner_label_input)
                                .placeholder("我 / 小熊 / 客厅")
                                .w(180)
                                .small()
                                .response();
                            let saved = ui.button("保存").outline().small().clicked();
                            if (resp.submitted() || saved)
                                && !self.owner_label_input.trim().is_empty()
                            {
                                self.send(UiCommand::SetLocalProfile {
                                    owner_label: Some(self.owner_label_input.trim().to_owned()),
                                });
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
            });

        // Card 2: Sync, OTP HUD & System Tray Preferences
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Clipboard,
                        Color::hex(0xECFDF3),
                        Color::hex(0x067647),
                    );
                    ui.text("同步、验证码与后台运行").text_size(16).font_semibold();
                });

                let mut auto_clip = self.snap.auto_sync_clipboard;
                if render_pref_switch(
                    ui,
                    "我的设备间自动同步剪贴板",
                    "自动写入在线个人设备复制的文本、截图（≤ 8 MB）与短信验证码，可直接粘贴；不影响共享茶几。",
                    &mut auto_clip,
                ) {
                    self.snap.auto_sync_clipboard = auto_clip;
                    self.send(UiCommand::SetAutoSyncClipboard { enabled: auto_clip });
                }

                ui.separator();

                if self.snap.auto_sync_clipboard {
                    let mut files = self.snap.file_clipboard;
                    if render_pref_switch(
                        ui,
                        "跨设备复制文件和文件夹",
                        "仅限局域网内的个人电脑。复制时共享文件清单，应用读取时才传输内容。源文件始终保留。",
                        &mut files,
                    ) {
                        self.snap.file_clipboard = files;
                        self.send(UiCommand::SetFileClipboard { enabled: files });
                    }
                    ui.separator();
                }

                let mut hide_otp = self.snap.otp_hud_hide_digits;
                if render_pref_switch(
                    ui,
                    "验证码浮窗隐藏明文",
                    "收到短信验证码弹出鼠标旁浮窗时默认显示为 ••• •••，鼠标悬停再显示数字，适合投屏或录屏场景。",
                    &mut hide_otp,
                ) {
                    self.snap.otp_hud_hide_digits = hide_otp;
                    self.send(UiCommand::SetOtpHudPrefs {
                        hide_digits: Some(hide_otp),
                        sound: None,
                    });
                }

                ui.separator();

                let mut otp_sound = self.snap.otp_hud_sound;
                if render_pref_switch(
                    ui,
                    "验证码到达时播放轻微提示音",
                    "收到短信验证码并弹出浮窗时播放一声轻微系统提示音。",
                    &mut otp_sound,
                ) {
                    self.snap.otp_hud_sound = otp_sound;
                    self.send(UiCommand::SetOtpHudPrefs {
                        hide_digits: None,
                        sound: Some(otp_sound),
                    });
                }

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
            });

        // Card 3: Cross-device privacy-first notifications ("不用抓全文")
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Bell,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.text("跨设备通知提醒").text_size(16).font_semibold();
                });

                ui.row()
                    .w_fill()
                    .px(10)
                    .py(8)
                    .gap(8)
                    .rounded(9)
                    .bg(theme.muted)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::ShieldCheck)
                            .size(15)
                            .text_color(brand_ink(&theme));
                        ui.text("仅同步应用名称与未读提醒，不读取消息正文；仅在我的设备之间生效")
                            .text_sm()
                            .muted();
                    });

                let mut notify_receive = self.snap.cross_device_notify_receive;
                if render_pref_switch(
                    ui,
                    "接收其他个人设备的通知提醒",
                    "当其他个人设备有应用提醒时在主屏右上角弹出浮窗，点击「进入画面」或「手机小窗」直达；正在查看或操控该设备时自动静默。",
                    &mut notify_receive,
                ) {
                    self.snap.cross_device_notify_receive = notify_receive;
                    if !notify_receive && !self.notify_hud.is_empty() {
                        self.notify_hud.clear();
                        self.close_notify_hud_requested = true;
                        self.open_notify_hud_requested = false;
                    }
                    self.send(UiCommand::SetCrossDeviceNotifyPrefs {
                        receive: Some(notify_receive),
                        send: None,
                        sound: None,
                    });
                }

                ui.separator();

                let mut notify_send = self.snap.cross_device_notify_send;
                if render_pref_switch(
                    ui,
                    "向其他个人设备发送本机应用提醒",
                    "默认关闭。开启后仅同步应用名称与未读状态（macOS 通过辅助功能监听程序坞未读角标，Windows 监听任务栏提醒），不抓取聊天标题与正文。",
                    &mut notify_send,
                ) {
                    self.snap.cross_device_notify_send = notify_send;
                    self.send(UiCommand::SetCrossDeviceNotifyPrefs {
                        receive: None,
                        send: Some(notify_send),
                        sound: None,
                    });
                }

                if cfg!(target_os = "macos")
                    && self.snap.cross_device_notify_send
                    && !self.snap.permissions.accessibility
                {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(10)
                        .rounded(9)
                        .bg(Color::hex(0xFFFBEB))
                        .border(1, Color::hex(0xFDE68A))
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("macOS 监听程序坞未读角标需要「辅助功能」权限。")
                                .text_sm()
                                .text_color(Color::hex(0x92400E));
                            if ui.button("前往系统权限").outline().small().clicked() {
                                self.settings_tab = SettingsTab::Permissions;
                            }
                        });
                }

                ui.separator();

                let mut notify_sound = self.snap.cross_device_notify_sound;
                if render_pref_switch(
                    ui,
                    "收到跨设备通知时播放轻微提示音",
                    "右上角弹出跨设备通知浮窗时播放一声轻微系统提示音；自动静默的提醒不会发声。",
                    &mut notify_sound,
                ) {
                    self.snap.cross_device_notify_sound = notify_sound;
                    self.send(UiCommand::SetCrossDeviceNotifyPrefs {
                        receive: None,
                        send: None,
                        sound: Some(notify_sound),
                    });
                }

                if !self.snap.cross_device_notify_muted_apps.is_empty() {
                    ui.separator();
                    let muted_apps = self.snap.cross_device_notify_muted_apps.clone();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(10)
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text(format!("已静音的应用（{} 个）", muted_apps.len()))
                                    .font_semibold();
                                ui.text("这些应用的跨设备通知浮窗已被静音，可单独恢复或全部清空。")
                                    .text_sm()
                                    .muted();
                            });
                            if ui.button("清空静音列表").ghost().small().clicked() {
                                self.snap.cross_device_notify_muted_apps.clear();
                                self.send(UiCommand::ClearMutedCrossDeviceNotifyApps);
                            }
                        });
                    ui.column().w_fill().gap(6).children(|ui| {
                        for app_id in muted_apps {
                            ui.key(&app_id, |ui| {
                                ui.row()
                                    .w_fill()
                                    .px(10)
                                    .py(6)
                                    .gap(8)
                                    .rounded(9)
                                    .bg(theme.muted)
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.text(&app_id).text_sm().mono().truncate();
                                        if ui.button("取消静音").ghost().small().clicked() {
                                            self.snap
                                                .cross_device_notify_muted_apps
                                                .retain(|entry| !entry.eq_ignore_ascii_case(&app_id));
                                            self.send(UiCommand::UnmuteCrossDeviceNotifyApp {
                                                app_id: app_id.clone(),
                                            });
                                        }
                                    });
                            });
                        }
                    });
                }
            });

        // Card 4: Personal Space Management (`退出个人空间` tucked cleanly into Settings -> General)
        if self.snap.personal_joined {
            ui.column()
                .w_fill()
                .p(18)
                .gap(12)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(16)
                .shadow(14, 3, a_card_shadow())
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(12)
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text("个人空间管理").text_size(16).font_semibold();
                                ui.text("退出后本机将断开与其他个人设备的自动互连，可随时重新配对加入。")
                                    .text_sm()
                                    .muted();
                            });
                            if confirm_removal(
                                ui,
                                "退出个人空间",
                                "leave-personal",
                                "我的设备",
                                "本机退出后不再自动连接原有个人设备，也不会影响其他设备之间的关系。",
                            ) {
                                self.send(UiCommand::LeavePersonal);
                            }
                        });
                });
        }
    }
    fn render_permissions(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    render_section_badge(
                        ui,
                        IconName::Shield,
                        brand_wash(&theme),
                        brand_ink(&theme),
                    );
                    ui.text("系统权限").text_size(16).font_semibold();
                });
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
                        "2. 屏幕录制",
                        "用于本机虚拟屏幕、远端查看本机画面或 AI 截屏。只用跨屏键鼠时可以不开启。",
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

    #[allow(clippy::too_many_lines)]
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
                        } else if elev.service_installed && elev.helper_connected {
                            ui.badge("系统服务运行中").success();
                        } else if active {
                            ui.badge("已启用").success();
                        } else if elev.helper_outdated {
                            ui.badge("需更新").warning();
                        } else if elev.service_installed {
                            ui.badge(if elev.service_running {
                                "未连接"
                            } else {
                                "服务已停止"
                            })
                            .warning();
                        } else if elev.task_installed {
                            ui.badge("未连接").warning();
                        } else if elev.uipi_blocked_count > 0 {
                            ui.badge("注入受阻").warning();
                        } else {
                            ui.badge("未开启");
                        }
                    });
                    let desc = if busy {
                        "正在等待系统管理员授权或连接 Unbezel 系统输入服务…"
                    } else if elev.process_elevated {
                        "当前进程已具备管理员权限，可直接操作任务管理器与管理员控制台。"
                    } else if elev.service_installed && elev.helper_connected {
                        "Unbezel 系统输入服务（LocalSystem）运行中，主程序保持普通权限（保留文件拖拽），可直接操作管理员窗口、控制台、任务管理器与 UAC 安全桌面。"
                    } else if elev.helper_connected {
                        if auto_connect {
                            "主程序保持普通权限（保留文件拖拽），提权输入助手已连接且已开启启动自动连接。"
                        } else {
                            "主程序保持普通权限（保留文件拖拽），提权输入助手已连接。"
                        }
                    } else if elev.helper_outdated {
                        "主程序已更新，系统输入服务需同步更新后才能继续控制管理员窗口。"
                    } else if elev.service_installed {
                        if elev.service_running {
                            "Unbezel 系统输入服务正在运行，点击「连接服务」可立即恢复管理员窗口控制。"
                        } else {
                            "Unbezel 系统输入服务已注册但未运行，点击「启动服务」即可恢复。"
                        }
                    } else if elev.task_installed {
                        if auto_connect {
                            "旧版计划任务已就绪（启动自动连接：已开启），点击「连接助手」恢复控制，或重新开启升级为系统输入服务。"
                        } else {
                            "旧版计划任务已就绪，点击「连接助手」即可启用。"
                        }
                    } else if elev.uipi_blocked_count > 0 {
                        "检测到远端输入注入受阻（目标窗口为管理员权限）；开启系统输入服务后即可直接操作管理员窗口与 UAC。"
                    } else {
                        "安装 Unbezel 系统输入服务（LocalSystem），主程序保持普通权限保留文件拖拽，同时支持操作管理员窗口、控制台与 UAC 安全桌面。"
                    };
                    ui.text(desc).text_sm().muted();
                });
                ui.row().gap(6).children(|ui| {
                    if busy {
                        ui.text("请稍候…").text_sm().muted();
                    } else if elev.process_elevated {
                        ui.text("已提权").text_sm().muted();
                    } else if elev.helper_connected {
                        if ui
                            .button(if elev.service_installed {
                                "卸载服务"
                            } else {
                                "关闭"
                            })
                            .outline()
                            .small()
                            .clicked()
                        {
                            self.send(UiCommand::SetWinElevatedInput { enabled: false });
                        }
                    } else if elev.helper_outdated {
                        if ui
                            .button(if elev.service_installed {
                                "更新服务"
                            } else {
                                "更新助手"
                            })
                            .primary()
                            .small()
                            .clicked()
                        {
                            self.send(UiCommand::SetWinElevatedInput { enabled: true });
                        }
                        if ui.button("关闭").outline().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: false });
                        }
                    } else if elev.service_installed {
                        if elev.service_running {
                            if ui.button("连接服务").primary().small().clicked() {
                                self.send(UiCommand::ReconnectWinElevatedInput);
                            }
                        } else if ui.button("启动服务").primary().small().clicked() {
                            self.send(UiCommand::SetWinElevatedInput { enabled: true });
                        }
                        if ui.button("卸载服务").outline().small().clicked() {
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
        ui.column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(10)
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Wifi,
                            brand_wash(&theme),
                            brand_ink(&theme),
                        );
                        ui.text("局域网自检与运行日志")
                            .text_size(16)
                            .font_semibold()
                            .w(Sizing::FILL);
                        if ui.button("系统网络设置").outline().small().clicked() {
                            self.send(UiCommand::OpenPermissionSettings {
                                kind: "local_network".to_owned(),
                            });
                        }
                    });

                if let Some(ref rep) = self.net_doctor_report {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.background)
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                if rep.udp_bind_ok {
                                    ui.badge("UDP 通信正常").success();
                                } else {
                                    ui.badge("UDP 通信异常").danger();
                                }
                                if rep.mdns_ok {
                                    ui.badge("局域网发现正常").success();
                                } else {
                                    ui.badge("局域网发现异常").danger();
                                }
                                if rep.tun_proxy {
                                    ui.badge("检测到代理虚拟网卡").warning();
                                } else {
                                    ui.badge("未检测到代理网卡");
                                }
                            });
                            let mut lines = vec![format!(
                                "主局域网 IP: {}   全部地址: {}",
                                rep.primary_ip.as_deref().unwrap_or("未检测到"),
                                rep.all_ips.join(", ")
                            )];
                            for n in &rep.notes {
                                lines.push(format!("• {n}"));
                            }
                            ui.text(lines.join("\n")).text_sm().mono().selectable();
                        });
                } else {
                    ui.text("点击右上角「运行网络自检」排查局域网与代理网卡；黑匣子已常驻低开销记录逐帧与卡顿异常并自动冻结现场，如遇轻微卡顿可点击「标记卡顿」或「录制 15s 延迟追踪」复现，再点击「导出诊断包」一键打包双端指标与日志。")
                        .text_sm()
                        .muted();
                }

                let trace_active = remote_viewer::trace_is_active(&self.trace_status);
                if self.trace_status.always_on
                    || trace_active
                    || self.trace_status.sample_count > 0
                    || self.trace_status.anomaly_count > 0
                    || self.last_diag_export.is_some()
                {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(6)
                        .rounded(12)
                        .bg(theme.background)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .gap(8)
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        if trace_active {
                                            let rem = remote_viewer::trace_remaining_secs(
                                                &self.trace_status,
                                            );
                                            ui.badge(if rem > 0 {
                                                format!("高频追踪录制中 · {rem}s")
                                            } else {
                                                "高频追踪录制中".to_owned()
                                            })
                                            .primary();
                                            let extra = if self.trace_status.anomaly_count > 0 {
                                                format!(
                                                    " · 已锁定 {} 份卡顿现场",
                                                    self.trace_status.anomaly_count
                                                )
                                            } else {
                                                String::new()
                                            };
                                            ui.text(format!(
                                                "已采集 {} 条样本{extra}（结束后点击「导出诊断包」保存）",
                                                self.trace_status.sample_count
                                            ))
                                            .text_sm()
                                            .muted();
                                        } else if self.trace_status.freeze_pending {
                                            ui.badge("正在锁定卡顿现场…").primary();
                                            ui.text(format!(
                                                "正续录后 5 秒窗口（已缓存 {} 条样本 · 共 {} 份现场）",
                                                self.trace_status.sample_count,
                                                self.trace_status.anomaly_count
                                            ))
                                            .text_sm()
                                            .muted();
                                        } else if self.trace_status.anomaly_count > 0 {
                                            ui.badge(format!(
                                                "已锁定 {} 份卡顿现场",
                                                self.trace_status.anomaly_count
                                            ))
                                            .warning();
                                            let reason_suffix = self
                                                .trace_status
                                                .last_anomaly_reason
                                                .as_deref()
                                                .map_or_default(|r| format!("最近：{r} · "));
                                            ui.text(format!(
                                                "{reason_suffix}黑匣子已缓存 {} 条样本，导出诊断包时将自动附带",
                                                self.trace_status.sample_count
                                            ))
                                            .text_sm()
                                            .muted();
                                        } else {
                                            ui.badge("黑匣子常驻追踪中").success();
                                            ui.text(format!(
                                                "低开销常驻记录（已缓存 {} 条样本），掉帧/拥塞/主线程卡顿时自动冻结前 20s + 后 5s",
                                                self.trace_status.sample_count
                                            ))
                                            .text_sm()
                                            .muted();
                                        }
                                    });
                                    ui.row().gap(6).items_center().children(|ui| {
                                        if ui
                                            .button("标记卡顿")
                                            .outline()
                                            .small()
                                            .tooltip(
                                                "立即锁定此刻前 20 秒 + 后 5 秒的卡顿现场，避免轻微体感卡顿漏抓",
                                            )
                                            .clicked()
                                        {
                                            self.send(UiCommand::MarkLatencyAnomaly {
                                                reason: None,
                                            });
                                        }
                                        if trace_active
                                            && ui.button("停止追踪").outline().small().clicked()
                                        {
                                            self.send(UiCommand::StopLatencyTrace);
                                        }
                                    });
                                });
                            if let Some(ref rep) = self.last_diag_export {
                                let anomaly_note = if rep.anomaly_count > 0 {
                                    format!(" · {} 份卡顿现场", rep.anomaly_count)
                                } else {
                                    String::new()
                                };
                                ui.text(format!(
                                    "最近导出：{}（{} · {} 台对端 · {} 条日志 · {} 条追踪{anomaly_note}）",
                                    rep.path,
                                    format_bytes(rep.bytes),
                                    rep.peer_count,
                                    rep.local_log_count,
                                    rep.trace_sample_count
                                ))
                                .text_sm()
                                .mono()
                                .selectable();
                                if !rep.hints.is_empty() {
                                    let hint_lines: Vec<String> = rep
                                        .hints
                                        .iter()
                                        .take(5)
                                        .map(|h| format!("• {h}"))
                                        .collect();
                                    ui.text(hint_lines.join("\n"))
                                        .text_sm()
                                        .muted()
                                        .selectable();
                                }
                            }
                        });
                }

                ui.separator();

                // Per-peer connection path & RTT table (LAN direct vs WAN relay)
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("当前设备连接路径与延迟").font_semibold();
                            if self.snap.relay.enabled
                                && ui.button("跨网设置").ghost().small().clicked()
                            {
                                self.settings_tab = SettingsTab::Relay;
                            }
                        });
                    let diag_peers: Vec<_> = self
                        .snap
                        .connected_peers
                        .iter()
                        .filter(|p| p.connected || p.reachable)
                        .collect();
                    if diag_peers.is_empty() {
                        ui.text("当前暂无已连接或可达设备。").text_sm().muted();
                    } else {
                        for peer in diag_peers {
                            let (path_label, relayed) = if peer.connected {
                                AppSnapshot::peer_path_info(peer)
                            } else {
                                ("跨网待机 · 按需接通", true)
                            };
                            let rtt_str = if peer.connected {
                                format!("RTT {}", format_rtt_ms(peer.rtt_ms))
                            } else {
                                "待机".to_owned()
                            };
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(8)
                                .gap(10)
                                .rounded(10)
                                .bg(theme.background)
                                .items_center()
                                .children(|ui| {
                                    ui.icon(device_icon(peer.device.platform))
                                        .size(16)
                                        .text_color(theme.foreground);
                                    ui.text(peer.device.id.as_str())
                                        .font_semibold()
                                        .truncate()
                                        .tooltip(peer.device.id.as_str());
                                    if !peer.connected {
                                        ui.badge(path_label);
                                    } else if relayed {
                                        ui.badge(path_label).primary();
                                    } else {
                                        ui.badge(path_label).success();
                                    }
                                    ui.text(rtt_str)
                                        .text_sm()
                                        .mono()
                                        .muted();
                                    if let Some(peer_traffic) = self
                                        .traffic_summary
                                        .usp
                                        .peers
                                        .iter()
                                        .find(|p| p.peer_id == peer.device.id.as_str())
                                        .filter(|p| p.totals.total_bytes() > 0)
                                    {
                                        let t = &peer_traffic.totals;
                                        let tip = format!(
                                            "本次运行远控累计 {}（↓{} · ↑{}，{} 次串流，直连 {} / 中继 {}）",
                                            format_bytes(t.total_bytes()),
                                            format_bytes(t.rx_bytes),
                                            format_bytes(t.tx_bytes),
                                            t.sessions,
                                            format_bytes(t.direct_bytes),
                                            format_bytes(t.relay_bytes),
                                        );
                                        ui.text(format!("流量 {}", format_bytes(t.total_bytes())))
                                            .text_sm()
                                            .mono()
                                            .muted()
                                            .tooltip(&tip);
                                    }
                                    ui.spacer();
                                    if !peer.remote_addr.is_empty() {
                                        ui.text(&peer.remote_addr)
                                            .text_sm()
                                            .mono()
                                            .muted()
                                            .truncate();
                                    }
                                });
                        }
                    }
                    if self.snap.relay.enabled {
                        let relay_summary = match self.snap.relay_status.state.as_str() {
                            "ready" => format!(
                                "跨网中继控制面：已就绪（TLS {}，UDP {}，{} 台个人设备在线）",
                                self.snap
                                    .relay_status
                                    .tls_rtt_ms
                                    .map_or_else(|| "-".to_owned(), format_rtt_ms),
                                self.snap
                                    .relay_status
                                    .udp_rtt_ms
                                    .map_or_else(|| "-".to_owned(), format_rtt_ms),
                                self.snap.relay_status.online_peer_count
                            ),
                            other => format!(
                                "跨网中继控制面：{other}{}",
                                self.snap
                                    .relay_status
                                    .error
                                    .as_deref()
                                    .map_or_else(String::new, |e| format!("（{e}）"))
                            ),
                        };
                        ui.text(relay_summary).text_sm().muted();
                    }
                });

                // Lifetime traffic summary across USP real-time streams (direct vs relay) and bulk transfers
                ui.column()
                    .w_fill()
                    .p(12)
                    .gap(6)
                    .rounded(12)
                    .bg(theme.background)
                    .children(|ui| {
                        let ts = &self.traffic_summary;
                        let usp = &ts.usp.total;
                        let bulk_total = ts.bulk_bytes_rx.saturating_add(ts.bulk_bytes_tx);
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(8)
                            .children(|ui| {
                                ui.text("本次运行流量统计").text_sm().font_semibold();
                                if let Some(pct) = usp.direct_ratio_pct() {
                                    if usp.relay_bytes == 0 {
                                        ui.badge("直连占比 100%").success();
                                    } else if pct >= 50.0 {
                                        ui.badge(format!("直连占比 {pct:.0}%")).success();
                                    } else {
                                        ui.badge(format!("直连占比 {pct:.0}%")).primary();
                                    }
                                } else {
                                    ui.badge("暂无串流流量");
                                }
                            });
                        if ts.total_bytes() == 0 && usp.sessions == 0 {
                            ui.text("本次运行尚未产生远程画面或文件传输流量。")
                                .text_sm()
                                .muted();
                        } else {
                            ui.text(format!(
                                "总计 {}（↓{} · ↑{}）",
                                format_bytes(ts.total_bytes()),
                                format_bytes(ts.total_rx_bytes()),
                                format_bytes(ts.total_tx_bytes()),
                            ))
                            .text_sm()
                            .mono()
                            .selectable();
                            let bulk_part = if bulk_total > 0 {
                                format!(
                                    " · 文件/剪贴板 {}（↓{} · ↑{}）",
                                    format_bytes(bulk_total),
                                    format_bytes(ts.bulk_bytes_rx),
                                    format_bytes(ts.bulk_bytes_tx),
                                )
                            } else {
                                String::new()
                            };
                            ui.text(format!(
                                "远控画面 {}（{} 次串流 · 直连 {} · 中继 {}）{bulk_part}",
                                format_bytes(usp.total_bytes()),
                                usp.sessions,
                                format_bytes(usp.direct_bytes),
                                format_bytes(usp.relay_bytes),
                            ))
                            .text_sm()
                            .mono()
                            .muted()
                            .selectable();

                            let offline_peers: Vec<_> = ts
                                .usp
                                .peers
                                .iter()
                                .filter(|pt| {
                                    pt.totals.total_bytes() > 0
                                        && !self.snap.connected_peers.iter().any(|cp| {
                                            (cp.connected || cp.reachable)
                                                && cp.device.id.as_str() == pt.peer_id
                                        })
                                })
                                .collect();
                            if !offline_peers.is_empty() || !ts.usp.overflow.is_empty() {
                                let header = if offline_peers.is_empty() {
                                    "历史设备累计流量".to_owned()
                                } else {
                                    format!("已断开设备累计流量（{} 台）", offline_peers.len())
                                };
                                ui.collapsible(header).children(|ui| {
                                    ui.column().w_fill().gap(4).pt(4).children(|ui| {
                                        for pt in &offline_peers {
                                            let t = &pt.totals;
                                            let tip = format!(
                                                "{}：本次运行远控累计 {}（↓{} · ↑{}，{} 次串流，直连 {} / 中继 {}）",
                                                pt.peer_id,
                                                format_bytes(t.total_bytes()),
                                                format_bytes(t.rx_bytes),
                                                format_bytes(t.tx_bytes),
                                                t.sessions,
                                                format_bytes(t.direct_bytes),
                                                format_bytes(t.relay_bytes),
                                            );
                                            ui.row()
                                                .w_fill()
                                                .items_center()
                                                .justify_between()
                                                .gap(8)
                                                .children(|ui| {
                                                    ui.text(&pt.peer_id)
                                                        .text_sm()
                                                        .muted()
                                                        .truncate()
                                                        .tooltip(&tip);
                                                    ui.text(format_bytes(t.total_bytes()))
                                                        .text_sm()
                                                        .mono()
                                                        .muted()
                                                        .tooltip(&tip);
                                                });
                                        }
                                        if !ts.usp.overflow.is_empty() {
                                            let o = &ts.usp.overflow;
                                            let tip = format!(
                                                "其余历史设备累计 {}（↓{} · ↑{}，{} 次串流，直连 {} / 中继 {}）",
                                                format_bytes(o.total_bytes()),
                                                format_bytes(o.rx_bytes),
                                                format_bytes(o.tx_bytes),
                                                o.sessions,
                                                format_bytes(o.direct_bytes),
                                                format_bytes(o.relay_bytes),
                                            );
                                            ui.row()
                                                .w_fill()
                                                .items_center()
                                                .justify_between()
                                                .gap(8)
                                                .children(|ui| {
                                                    ui.text("其余历史设备")
                                                        .text_sm()
                                                        .muted()
                                                        .tooltip(&tip);
                                                    ui.text(format_bytes(o.total_bytes()))
                                                        .text_sm()
                                                        .mono()
                                                        .muted()
                                                        .tooltip(&tip);
                                                });
                                        }
                                    });
                                });
                            }
                        }
                    });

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
                            .p(12)
                            .bg(Color::hex(0x11141C))
                            .rounded(10)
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
        if std::mem::take(&mut self.open_remove_personal_dialog) {
            ui.open_dialog(DIALOG_REMOVE_PERSONAL);
        }

        self.render_recipient_dialog(ui);
        self.render_inbound_dialog(ui);
        self.local_screen.dialog(ui, &self.backend_tx);
        self.render_add_device_dialog(ui);
        self.render_pair_confirm_dialog(ui);
        self.render_create_circle_dialog(ui);
        self.render_update_dialog(ui);
        self.render_remove_personal_dialog(ui);
    }

    fn render_remove_personal_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((fp, name)) = self.pending_remove_personal.clone() else {
            return;
        };
        let desc = if self.snap.relay.workspace_synced || self.snap.relay.has_token {
            "将从个人空间中移出该设备，之后需重新配对。若该设备已丢失且曾同步自建中继节点，建议同时轮换中继节点的 Bearer Token。"
        } else {
            "将从个人空间中移出该设备，之后需重新配对。"
        };
        if ui
            .alert_dialog(DIALOG_REMOVE_PERSONAL, format!("确认移除设备「{name}」？"))
            .description(desc)
            .cancel("取消")
            .confirm("移除设备")
            .danger()
            .confirmed()
        {
            self.send(UiCommand::RemovePersonal { fingerprint: fp });
            self.pending_remove_personal = None;
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_add_device_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let usable_addr = self.snap.has_usable_listen_addr();
        let relay_discoverable = self.snap.listening
            && self.snap.relay.enabled
            && self.snap.relay_status.state == "ready";
        let fp = self.snap.fingerprint.clone();

        ui.dialog(DIALOG_ADD_DEVICE)
            .title("添加设备")
            .children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    ui.text("在另一台设备的「附近设备」（同一局域网或同一中继节点）中找到本机，选择「加入我的设备」，并在两端核对配对码。")
                        .text_sm()
                        .muted();
                    if usable_addr || relay_discoverable {
                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(8)
                            .bg(brand_wash(&theme).alpha(0.55))
                            .border(1, theme.accent.alpha(0.28))
                            .rounded(12)
                            .items_center()
                            .children(|ui| {
                                ui.text("本机配对码").text_sm().muted();
                                ui.text(if fp.is_empty() { "等待生成配对码" } else { &fp })
                                    .w_fill()
                                    .text_align(cpui::Align::Center)
                                    .text_size(20)
                                    .font_bold()
                                    .mono()
                                    .selectable()
                                    .tooltip(&fp);
                                if ui
                                    .button("复制配对码")
                                    .icon(IconName::Copy)
                                    .outline()
                                    .small()
                                    .disabled(fp.is_empty())
                                    .clicked()
                                {
                                    ui.copy_text(&fp);
                                    ui.toast("已复制本机配对码").success();
                                }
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
                                        ui.text("当前为「仅允许已配对设备」模式，可临时开放 5 分钟，接收新设备配对请求。")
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
                        ui.alert("请先连接 Wi-Fi 或以太网。")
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
                });
            });
    }

    fn render_pair_confirm_dialog(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut confirm_connect: Option<(String, String, Option<String>)> = None;
        let mut close_pair = false;

        ui.dialog(DIALOG_PAIR)
            .title("核对设备配对码")
            .children(|ui| {
                if let Some(ref mut pair) = self.pending_pair {
                    let via_desc = if pair.addr.trim().is_empty() {
                        "同中继可发现"
                    } else {
                        pair.addr.as_str()
                    };
                    ui.column().w_fill().gap(12).children(|ui| {
                        ui.text(&pair.peer_id)
                            .w_fill()
                            .font_semibold()
                            .truncate()
                            .tooltip(&pair.peer_id);
                        ui.text(format!("{} · {via_desc}", pair.platform))
                            .text_sm()
                            .muted();
                        ui.text("请确认配对码与对方设备上显示的一致。")
                            .text_sm()
                            .muted();
                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(4)
                            .bg(brand_wash(&theme).alpha(0.6))
                            .border(1, theme.accent.alpha(0.32))
                            .rounded(12)
                            .items_center()
                            .children(|ui| {
                                ui.text("配对码").text_sm().muted();
                                ui.text(&pair.fingerprint)
                                    .w_fill()
                                    .text_align(cpui::Align::Center)
                                    .text_size(22)
                                    .font_bold()
                                    .mono()
                                    .selectable();
                            });
                        desk::personal_notice(ui);
                        ui.text("如果要与他人分享文件，请在「共享茶几」中邀请对方。")
                            .text_sm()
                            .muted();
                        ui.row().w_fill().justify_end().gap(8).children(|ui| {
                            if ui.button("取消").outline().small().clicked() {
                                close_pair = true;
                            }
                            if ui.button("确认加入").primary().small().clicked() {
                                if pair.still_nearby(&self.snap) {
                                    confirm_connect = Some((
                                        pair.addr.clone(),
                                        pair.fingerprint.clone(),
                                        pair.relay_fingerprint.clone(),
                                    ));
                                } else {
                                    ui.toast("连接已变化，请重新选择设备并核对配对码").warning();
                                }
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
        if let Some((addr, code, relay_fingerprint)) = confirm_connect {
            self.send(UiCommand::JoinPersonal {
                addr,
                code,
                relay_fingerprint,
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

                            let nearby: Vec<_> = self
                                .snap
                                .discovered_peers
                                .iter()
                                .filter(|d| self.snap.can_invite_to_table(&c, d))
                                .cloned()
                                .collect();
                            if nearby.is_empty() {
                                ui.column()
                                    .w_fill()
                                    .p(16)
                                    .gap(8)
                                    .bg(theme.muted)
                                    .rounded(8)
                                    .items_center()
                                    .children(|ui| {
                                        ui.text("附近没有可邀请的设备")
                                            .font_semibold()
                                            .text_sm();
                                        ui.text("请对方在同一局域网打开新版 Unbezel，自己的设备会自动加入。")
                                            .text_sm()
                                            .muted();
                                    });
                            } else {
                                ui.scroll().w_fill().max_h(270).children(|ui| {
                                    ui.column().w_fill().gap(8).children(|ui| {
                                        for peer in &nearby {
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
                                                let av_label = if peer.owner_label.trim().is_empty() {
                                                    avatar_initial(&peer.id)
                                                } else {
                                                    avatar_initial(&peer.owner_label)
                                                };
                                                let ring_col = theme.background;
                                                ui.row()
                                                    .w_fill()
                                                    .px(12)
                                                    .py(10)
                                                    .gap(10)
                                                    .bg(theme.background)
                                                    .rounded(12)
                                                    .items_center()
                                                    .justify_between()
                                                    .children(|ui| {
                                                        let one = vec![av_label.clone()];
                                                        ui.canvas(28.0, 28.0).paint(move |p| {
                                                            paint_member_avatars(p, &one, ring_col);
                                                        });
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
                                                    if is_pending {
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
            .h(30)
            .items_center()
            .gap(8)
            .children(|ui| {
                if self.snap.local_update.stage.is_installing() {
                    let progress = format!(
                        "更新中 · {}",
                        format_update_status_brief(&self.snap.local_update)
                    );
                    if ui.button(progress).primary().small().clicked() {
                        self.open_update_dialog = true;
                    }
                } else if let Some(ver) = self.snap.sidebar_update() {
                    let label = if ver.len() <= 12 {
                        format!("发现新版本 v{ver}")
                    } else {
                        "查看版本更新".to_owned()
                    };
                    if ui
                        .button(label)
                        .primary()
                        .small()
                        .tooltip(format!(
                            "当前 v{} · 可更新至 v{ver}",
                            self.snap.app_version
                        ))
                        .clicked()
                    {
                        self.open_update_dialog = true;
                    }
                } else {
                    ui.text(format!("v{}", self.snap.app_version))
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
            .p(18)
            .gap(12)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(16)
            .shadow(14, 3, a_card_shadow())
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(10)
                    .children(|ui| {
                        render_section_badge(
                            ui,
                            IconName::Download,
                            brand_wash(&theme),
                            brand_ink(&theme),
                        );
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("版本与多设备更新").text_size(16).font_semibold();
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
                            "启动 5 秒后检查一次，之后每 6 小时检查一次。有新版本时，底栏右侧会显示更新按钮。",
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

    fn sync_notify_hud_window(&mut self, app: &mut AppControl<'_>) {
        if std::mem::take(&mut self.close_notify_hud_requested) {
            let win = notify_hud_window();
            if app.windows().contains(&win) {
                app.close_window(win);
            }
            self.open_notify_hud_requested = false;
        }
        if std::mem::take(&mut self.open_notify_hud_requested) {
            let win = notify_hud_window();
            if !self.notify_hud.is_empty() && !app.windows().contains(&win) {
                let otp_in_top_right = self.otp_hud.occupies_primary_top_right(&self.snap);
                app.open_window(
                    win,
                    notify_hud_window_options(
                        &self.snap,
                        self.notify_hud.visible_count(),
                        otp_in_top_right,
                    ),
                );
            }
        }
    }

    fn sync_control_banner_window(&mut self, app: &mut AppControl<'_>) {
        let banner_win = control_banner_window();
        let banner_open = app.windows().contains(&banner_win);
        if self.snap.controlled_by.is_some() {
            if !banner_open {
                self.control_banner.reset();
                app.open_window(
                    banner_win,
                    control_banner_window_options(&self.snap, self.control_banner.collapsed),
                );
            }
        } else if banner_open {
            self.control_banner.reset();
            app.close_window(banner_win);
        }
    }

    fn sync_edge_glow_window(&mut self, app: &mut AppControl<'_>) {
        let glow_win = edge_glow_window();
        let glow_open = app.windows().contains(&glow_win);
        let mon_visible = self.is_slide_viewport_visible_on(self.edge_glow.monitor_index);
        if !mon_visible && self.edge_glow.progress > 0.005 {
            let has_label = self.edge_glow.has_target_label();
            let desired = (
                self.edge_glow.edge,
                self.edge_glow.monitor_index,
                self.edge_glow.monitor_bounds,
                has_label,
            );
            if glow_open && self.edge_glow_open_key == Some(desired) {
                return;
            }
            if glow_open {
                self.edge_glow_reopens_in_burst =
                    self.edge_glow_reopens_in_burst.saturating_add(1);
                let now = Instant::now();
                let should_emit = self.edge_glow_reopens_in_burst <= 8
                    || self.edge_glow_last_reopen_log.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= Duration::from_millis(250)
                    });
                if should_emit {
                    self.edge_glow_last_reopen_log = Some(now);
                    let prev_desc = self.edge_glow_open_key.map_or_else(
                        || "none".to_owned(),
                        |(pe, pm, pb, pl)| {
                            format!(
                                "mon={pm} edge={pe:?} bounds=({:.0},{:.0},{:.0}x{:.0}) label={pl}",
                                pb.x, pb.y, pb.w, pb.h
                            )
                        },
                    );
                    let db = desired.2;
                    self.send(UiCommand::RecordEdgeGlowEvent {
                        reopen: true,
                        detail: format!(
                            "edge_glow reopen mon={} edge={:?} progress={:.2} prev=[{prev_desc}] desired=[bounds=({:.0},{:.0},{:.0}x{:.0}) label={}] local_os_monitors={} burst_reopens={}",
                            desired.1,
                            desired.0,
                            self.edge_glow.progress,
                            db.x,
                            db.y,
                            db.w,
                            db.h,
                            desired.3,
                            self.local_os_monitors.len(),
                            self.edge_glow_reopens_in_burst,
                        ),
                    });
                }
                app.close_window(glow_win);
            }
            self.edge_glow.placed = false;
            app.open_window(
                glow_win,
                edge_glow_portal_window_options(desired.0, desired.2, desired.3),
            );
            self.edge_glow_open_key = Some(desired);
        } else if glow_open {
            if !mon_visible {
                let prev_bounds = self.edge_glow_open_key.map_or_else(
                    || "none".to_owned(),
                    |(_, _, pb, _)| format!("({:.0},{:.0},{:.0}x{:.0})", pb.x, pb.y, pb.w, pb.h),
                );
                self.send(UiCommand::RecordEdgeGlowEvent {
                    reopen: false,
                    detail: format!(
                        "edge_glow close mon={} edge={:?} progress={:.3} prev_bounds={prev_bounds} local_os_monitors={} burst_reopens={}",
                        self.edge_glow.monitor_index,
                        self.edge_glow.edge,
                        self.edge_glow.progress,
                        self.local_os_monitors.len(),
                        self.edge_glow_reopens_in_burst,
                    ),
                });
            }
            app.close_window(glow_win);
            self.edge_glow.placed = false;
            self.edge_glow_open_key = None;
        } else {
            self.edge_glow_open_key = None;
        }
    }

    fn sync_slide_return_strip_window(&mut self, app: &mut AppControl<'_>) {
        let strip_win = slide_return_strip_window();
        let strip_open = app.windows().contains(&strip_win);
        let source_visible = self
            .slide_viewports
            .get(&self.slide_return_strip.source_monitor_index)
            .is_some_and(|vp| {
                vp.is_visible()
                    && vp.phase != SlidePhase::SlidingOut
                    && vp.presentation == SlidePresentation::FullDisplay
            });
        if self.slide_return_strip.active && source_visible {
            let desired = (
                self.slide_return_strip.source_monitor_index,
                self.slide_return_strip.exit_monitor_index,
                self.slide_return_strip.exit_edge,
            );
            if strip_open && self.slide_return_strip_open_key == Some(desired) {
                return;
            }
            if strip_open {
                app.close_window(strip_win);
            }
            self.slide_return_strip.placed_bounds = None;
            let bounds = self.slide_return_strip.window_bounds();
            app.open_window(strip_win, slide_return_strip_window_options(bounds));
            self.slide_return_strip_open_key = Some(desired);
        } else {
            if strip_open {
                app.close_window(strip_win);
            }
            if !source_visible {
                self.slide_return_strip.clear();
            }
            self.slide_return_strip_open_key = None;
        }
    }

    fn sync_switcher_window(&mut self, app: &mut AppControl<'_>) {
        let win = switcher_window();
        if std::mem::take(&mut self.close_switcher_requested) || !self.switcher.open {
            if app.windows().contains(&win) {
                app.close_window(win);
            }
            self.switcher.close();
            self.switcher_window_open = false;
            return;
        }
        if std::mem::take(&mut self.open_switcher_requested) {
            if app.windows().contains(&win) {
                app.focus_window(win);
            } else {
                app.open_window(win, switcher_window_options(&self.snap));
                app.focus_window(win);
            }
        }
        self.switcher_window_open = app.windows().contains(&win);
    }

    fn sync_slide_viewport_windows(&mut self, app: &mut AppControl<'_>) {
        let mut monitor_indices: Vec<usize> = self
            .slide_viewports
            .keys()
            .chain(self.slide_viewport_open_presentations.keys())
            .copied()
            .collect();
        monitor_indices.sort_unstable();
        monitor_indices.dedup();

        for monitor_index in monitor_indices {
            let slide_win = slide_viewport_window_for(monitor_index);
            let slide_open = app.windows().contains(&slide_win);
            let visible_presentation = self
                .slide_viewports
                .get(&monitor_index)
                .filter(|vp| vp.is_visible())
                .map(|vp| (vp.presentation, vp.window_bounds()));

            if let Some((presentation, bounds)) = visible_presentation {
                let open_pres = self.slide_viewport_open_presentations.get(&monitor_index).copied();
                if !slide_open || open_pres != Some(presentation) {
                    if slide_open {
                        app.close_window(slide_win);
                    }
                    if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
                        vp.placed = false;
                    }
                    app.open_window(
                        slide_win,
                        slide_viewport_window_options(monitor_index, bounds, presentation),
                    );
                    if presentation == SlidePresentation::FullDisplay {
                        app.focus_window(slide_win);
                    }
                    self.slide_viewport_open_presentations
                        .insert(monitor_index, presentation);
                    if self.slide_focus_requested_monitor == Some(monitor_index) {
                        self.slide_focus_requested_monitor = None;
                    }
                } else if self.slide_focus_requested_monitor == Some(monitor_index) {
                    self.slide_focus_requested_monitor = None;
                    app.focus_window(slide_win);
                }
            } else {
                if slide_open {
                    app.close_window(slide_win);
                }
                self.slide_viewport_open_presentations.remove(&monitor_index);
                if self.slide_focus_requested_monitor == Some(monitor_index) {
                    self.slide_focus_requested_monitor = None;
                }
                if self.active_slide_focus_monitor == Some(monitor_index) {
                    self.active_slide_focus_monitor = None;
                }
            }
        }

        // Prune completely idle non-parked, non-prewarming monitor slots.
        self.slide_viewports.retain(|_, vp| {
            vp.is_visible()
                || vp.parked_peer_id().is_some()
                || vp.viewer.is_usp_active()
                || vp.viewer.awaiting_hub_prewarm_min_request_id.is_some()
        });
    }

    fn sync_viewer_window(&mut self, app: &mut AppControl<'_>) {
        let prev_viewer_open = self.viewer_window_open;
        let win = viewer_window();
        if std::mem::take(&mut self.close_viewer_requested) && app.windows().contains(&win) {
            self.viewer.hide_mac_video_layer();
            app.close_window(win);
        }
        if std::mem::take(&mut self.open_viewer_requested) {
            if app.windows().contains(&win) {
                app.focus_window(win);
            } else {
                let is_phone = is_phone_target(&self.snap, self.viewer.target.as_ref());
                app.open_window(
                    win,
                    viewer_window_options(
                        self.viewer.target.as_ref(),
                        self.snap.local_id(),
                        is_phone,
                    ),
                );
            }
        }
        self.viewer_window_open = app.windows().contains(&win);
        if self.viewer_window_open != prev_viewer_open {
            self.sync_tray_menu();
        }
    }

    fn render_slide_viewport_ui(&mut self, ui: &mut Ui<'_>, monitor_index: usize) {
        let allow_kb_sync = self.prepare_slide_viewport_focus(monitor_index, ui.window_focused());
        let mut cmds = Vec::new();
        let Some(actions) = self.slide_viewports.get_mut(&monitor_index).map(|vp| {
            render_slide_viewport_window_with_focus(ui, &self.snap, vp, allow_kb_sync, &mut cmds)
        }) else {
            ui.close_window();
            return;
        };
        for cmd in cmds {
            self.send(cmd);
        }
        if actions.handoff_to_window {
            self.handoff_slide_to_viewer(monitor_index);
            ui.close_window();
        } else if actions.demote_to_physical {
            if self.active_slide_focus_monitor == Some(monitor_index) {
                self.active_slide_focus_monitor = None;
            }
            // Lossless slide-out and `UiCommand::DemoteTargetToPhysical` were already emitted by
            // the HUD; keep remote physical focus lease intact (do NOT send FocusDevice(local)).
        } else if actions.retry_connect {
            let retry_id = self
                .slide_viewports
                .get(&monitor_index)
                .and_then(|vp| match vp.target.as_ref() {
                    Some(UiTarget::Peer(id)) => Some(id.clone()),
                    _ => None,
                });
            if let Some(id) = retry_id {
                self.retry_remote_entry(&id, false);
            }
        } else if actions.close_viewport {
            let keep_warm_phone = self.slide_viewports.get(&monitor_index).is_some_and(|vp| {
                vp.presentation == SlidePresentation::PhoneDrawer
                    && vp.viewer.is_usp_active()
                    && matches!(
                        vp.target.as_ref(),
                        Some(UiTarget::Peer(id))
                            if self
                                .snap
                                .connected_peers
                                .iter()
                                .any(|p| p.device.id.as_str() == id && p.connected)
                    )
            });
            let close_cmds = if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
                if keep_warm_phone {
                    vp.park_hidden_keep_warm()
                } else {
                    vp.reset()
                }
            } else {
                Vec::new()
            };
            for cmd in close_cmds {
                self.send(cmd);
            }
            if self.active_slide_focus_monitor == Some(monitor_index) {
                self.active_slide_focus_monitor = None;
            }
            self.slide_viewport_open_presentations.remove(&monitor_index);
            self.sync_tray_menu();
            ui.close_window();
        } else if actions.return_to_local {
            if self.active_slide_focus_monitor == Some(monitor_index) {
                self.active_slide_focus_monitor = None;
            }
            let out_cmds = if let Some(vp) = self.slide_viewports.get_mut(&monitor_index)
                && vp.is_visible()
                && vp.phase != SlidePhase::SlidingOut
            {
                vp.begin_slide_out(Instant::now())
            } else {
                Vec::new()
            };
            for cmd in out_cmds {
                self.send(cmd);
            }
        }
    }
}

impl App for UnbezelApp {
    #[allow(clippy::too_many_lines)]
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let _watchdog_frame = self
            .watchdog
            .as_ref()
            .map(unbezel_runtime::MainThreadWatchdog::enter_frame);
        if ui.window() == edge_glow_window() {
            let mut close_glow = false;
            let mut cmds = Vec::new();
            render_edge_glow_window(ui, &mut self.edge_glow, &mut close_glow, &mut cmds);
            for cmd in cmds {
                self.send(cmd);
            }
            if close_glow {
                let mon_visible = self.is_slide_viewport_visible_on(self.edge_glow.monitor_index);
                if !mon_visible && self.edge_glow_open_key.is_some() {
                    let prev_bounds = self.edge_glow_open_key.map_or_else(
                        || "none".to_owned(),
                        |(_, _, pb, _)| format!("({:.0},{:.0},{:.0}x{:.0})", pb.x, pb.y, pb.w, pb.h),
                    );
                    self.send(UiCommand::RecordEdgeGlowEvent {
                        reopen: false,
                        detail: format!(
                            "edge_glow close(render) mon={} edge={:?} progress={:.3} prev_bounds={prev_bounds} local_os_monitors={} burst_reopens={}",
                            self.edge_glow.monitor_index,
                            self.edge_glow.edge,
                            self.edge_glow.progress,
                            self.local_os_monitors.len(),
                            self.edge_glow_reopens_in_burst,
                        ),
                    });
                }
                self.edge_glow.progress = 0.0;
                self.edge_glow.placed = false;
                self.edge_glow_open_key = None;
                ui.close_window();
            }
            return;
        }
        if ui.window() == slide_return_strip_window() {
            let source_visible = self
                .slide_viewports
                .get(&self.slide_return_strip.source_monitor_index)
                .is_some_and(|vp| {
                    vp.is_visible()
                        && vp.phase != SlidePhase::SlidingOut
                        && vp.presentation == SlidePresentation::FullDisplay
                });
            let actions =
                render_slide_return_strip_window(ui, &mut self.slide_return_strip, source_visible);
            if let Some(src_mon) = actions.restore_source_monitor {
                if let Some(vp) = self.slide_viewports.get_mut(&src_mon) {
                    let cmds = vp.begin_slide_out(Instant::now());
                    for cmd in cmds {
                        self.send(cmd);
                    }
                }
                if self.active_slide_focus_monitor == Some(src_mon) {
                    self.active_slide_focus_monitor = None;
                }
                self.send(UiCommand::ExitSlideMonitor {
                    monitor_index: src_mon,
                });
            }
            if actions.close_strip {
                self.slide_return_strip.clear();
                self.slide_return_strip_open_key = None;
                ui.close_window();
            }
            return;
        }
        if ui.window() == switcher_window() {
            let mut cmds = Vec::new();
            let active_remotes = self.active_remote_screen_ids();
            let action = render_space_switcher_window_for_active(
                ui,
                &self.snap,
                &active_remotes,
                &mut self.switcher,
                &mut cmds,
            );
            for cmd in cmds {
                self.send(cmd);
            }
            if let Some(act) = action {
                self.handle_switcher_action(act);
            }
            if !self.switcher.open || self.close_switcher_requested {
                self.switcher.close();
                self.switcher_window_open = false;
                ui.close_window();
            }
            return;
        }
        if let Some(&monitor_index) = self
            .slide_viewports
            .keys()
            .chain(self.slide_viewport_open_presentations.keys())
            .find(|&&idx| ui.window() == slide_viewport_window_for(idx))
        {
            self.render_slide_viewport_ui(ui, monitor_index);
            return;
        }
        if ui.window() == otp_hud_window() {
            let mut cmds = Vec::new();
            let mut close_hud = false;
            render_otp_hud(ui, &self.snap, &mut self.otp_hud, &mut cmds, &mut close_hud);
            for cmd in cmds {
                self.send(cmd);
            }
            if close_hud {
                self.otp_hud.clear();
                ui.close_window();
            }
            return;
        }
        if ui.window() == paste_hud::window() {
            if self.paste.as_mut().is_none_or(|paste| paste.render(ui)) {
                self.paste = None;
                ui.close_window();
            }
            return;
        }
        if ui.window() == notify_hud_window() {
            let mut cmds = Vec::new();
            let mut close_hud = false;
            let otp_in_top_right = self.otp_hud.occupies_primary_top_right(&self.snap);
            render_notify_hud(
                ui,
                &self.snap,
                &mut self.notify_hud,
                otp_in_top_right,
                &mut cmds,
                &mut close_hud,
            );
            for cmd in cmds {
                if let UiCommand::EnterRemoteWorkspace {
                    device_id,
                    fingerprint,
                    as_window,
                } = cmd
                {
                    self.enter_remote_workspace(&device_id, fingerprint, as_window);
                } else {
                    self.send(cmd);
                }
            }
            if close_hud {
                self.notify_hud.clear();
                self.open_notify_hud_requested = false;
                self.close_notify_hud_requested = false;
                ui.close_window();
            }
            return;
        }
        if ui.window() == control_banner_window() {
            let mut cmds = Vec::new();
            let mut close_banner = false;
            render_control_banner_window(
                ui,
                &self.snap,
                &mut self.control_banner,
                &mut cmds,
                &mut close_banner,
            );
            for cmd in cmds {
                self.send(cmd);
            }
            if close_banner {
                self.control_banner.reset();
                ui.close_window();
            }
            return;
        }
        if ui.window() == viewer_window() {
            let allow_kb_sync = self.prepare_standalone_viewer_focus(ui.window_focused());
            let mut cmds = Vec::new();
            render_viewer_window_with_focus(
                ui,
                &self.snap,
                &mut self.viewer,
                allow_kb_sync,
                &mut cmds,
            );
            for cmd in cmds {
                self.send(cmd);
            }
            if std::mem::take(&mut self.viewer.pending_handoff_to_slide) {
                self.handoff_viewer_to_slide();
                ui.close_window();
            } else if std::mem::take(&mut self.viewer.pending_demote_to_physical) {
                if let Some(UiTarget::Peer(pid)) = self.viewer.target.clone() {
                    self.viewer
                        .clear_local_control_tracking_without_focus_leave();
                    self.send(UiCommand::DemoteTargetToPhysical { device_id: pid });
                    if let Some(stop_cmd) = self.viewer.stop_stream() {
                        self.send(stop_cmd);
                    }
                    self.viewer_window_open = false;
                    self.sync_tray_menu();
                    ui.close_window();
                }
            } else if std::mem::take(&mut self.viewer.pending_return_to_local) {
                self.viewer.transition_phase = RemoteTransitionPhase::None;
                self.send(UiCommand::EmergencyEscape);
                for cmd in self.viewer.release_all_control_now() {
                    self.send(cmd);
                }
                if let Some(stop_cmd) = self.viewer.stop_stream() {
                    self.send(stop_cmd);
                }
                self.viewer_window_open = false;
                self.sync_tray_menu();
                ui.close_window();
            } else if std::mem::take(&mut self.viewer.pending_retry_connect)
                && let Some(UiTarget::Peer(id)) = self.viewer.target.clone()
            {
                self.retry_remote_entry(&id, true);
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
        if window == edge_glow_window() {
            self.edge_glow.progress = 0.0;
            self.edge_glow_open_key = None;
            return true;
        }
        if window == slide_return_strip_window() {
            self.slide_return_strip.clear();
            self.slide_return_strip_open_key = None;
            return true;
        }
        if window == switcher_window() {
            self.switcher.close();
            self.switcher_window_open = false;
            self.open_switcher_requested = false;
            self.close_switcher_requested = false;
            return true;
        }
        if let Some(&monitor_index) = self
            .slide_viewports
            .keys()
            .chain(self.slide_viewport_open_presentations.keys())
            .find(|&&idx| window == slide_viewport_window_for(idx))
        {
            let should_exit = self
                .slide_viewports
                .get(&monitor_index)
                .is_some_and(|vp| vp.is_visible() && !vp.demoting_to_physical);
            if should_exit {
                self.send(UiCommand::ExitSlideMonitor { monitor_index });
            }
            if let Some(vp) = self.slide_viewports.get_mut(&monitor_index) {
                let cmds = vp.reset();
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            if self.active_slide_focus_monitor == Some(monitor_index) {
                self.active_slide_focus_monitor = None;
            }
            self.slide_viewport_open_presentations.remove(&monitor_index);
            self.sync_tray_menu();
            return true;
        }
        if window == otp_hud_window() {
            self.otp_hud.clear();
            return true;
        }
        if window == paste_hud::window() {
            self.paste = None;
            return true;
        }
        if window == notify_hud_window() {
            self.notify_hud.clear();
            self.open_notify_hud_requested = false;
            self.close_notify_hud_requested = false;
            return true;
        }
        if window == control_banner_window() {
            self.control_banner.reset();
            return true;
        }
        if window == viewer_window() {
            self.viewer_window_open = false;
            self.viewer.hide_mac_video_layer();
            self.viewer.refresh_rate = LiveRefreshRate::Manual;
            self.viewer.fullscreen = false;
            self.viewer.always_on_top = false;
            for cmd in self.viewer.release_all_control_now() {
                self.send(cmd);
            }
            if let Some(cmd) = self.viewer.stop_stream() {
                self.send(cmd);
            }
            self.sync_tray_menu();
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
                let display = self.snap.local_device.as_ref().map(|d| {
                    unbezel_platform::DesktopGeometry::drawer_display(d.display, &self.snap.local_monitors)
                });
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

        if std::mem::take(&mut self.open_otp_hud_requested) {
            let win = otp_hud_window();
            if app.windows().contains(&win) {
                app.close_window(win);
            }
            if let Some(active) = self.otp_hud.active.as_ref() {
                app.open_window(win, otp_hud_window_options(&self.snap, active.pointer_hint));
            }
        }

        if self.paste.is_some() && !app.windows().contains(&paste_hud::window()) {
            app.open_window(paste_hud::window(), paste_hud::options(&self.snap));
        }
        self.sync_notify_hud_window(app);
        self.sync_control_banner_window(app);
        self.sync_edge_glow_window(app);
        self.sync_slide_return_strip_window(app);
        self.sync_switcher_window(app);
        self.sync_slide_viewport_windows(app);
        self.sync_viewer_window(app);

        if self.quit_requested || (app.windows().is_empty() && self.tray.is_none()) {
            self.local_screen.stop();
            unbezel_platform::disconnect_windows_elevated_input();
            self.tray = None;
            app.quit();
        }
    }
}

pub(crate) fn a_card_shadow() -> Color {
    Color::hex(0x0F172A).alpha(0.055)
}

/// Resolves initial logical OS monitor bounds before `ui.monitors()` runs inside the opened window:
/// prefers cached signed OS monitor bounds from `cpui::Ui::monitors()`, falling back to `DisplaySpec`
/// scaled by `scale_factor.max(1.0)` on non-macOS platforms (matching `table_drawer.rs`).
fn resolve_fallback_monitor_bounds(
    os_monitors: &[Rect],
    display: Option<unbezel_proto::DisplaySpec>,
    monitor_index: usize,
    is_macos: bool,
) -> Rect {
    if let Some(&b) = os_monitors
        .get(monitor_index)
        .or_else(|| os_monitors.first())
        && b.w >= 320.0
        && b.h >= 240.0
    {
        return b;
    }
    if let Some(d) = display
        && d.pixel_width > 0
        && d.pixel_height > 0
    {
        let (w, h) = if is_macos {
            (
                d.pixel_width.max(640) as f32,
                d.pixel_height.max(480) as f32,
            )
        } else {
            let scale = d.scale_factor.max(1.0);
            (
                (d.pixel_width.max(640) as f32 / scale).max(640.0),
                (d.pixel_height.max(480) as f32 / scale).max(480.0),
            )
        };
        return Rect::new(0.0, 0.0, w, h);
    }
    Rect::new(0.0, 0.0, 1440.0, 900.0)
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn resolve_slide_monitor_scale(
    os_scales: &[f32],
    local_monitors: &[unbezel_proto::MonitorRect],
    display: Option<unbezel_proto::DisplaySpec>,
    monitor_index: usize,
    logical_bounds: Rect,
) -> f32 {
    if let Some(&s) = os_scales
        .get(monitor_index)
        .or_else(|| os_scales.first())
        .filter(|s| s.is_finite() && **s > 0.0)
    {
        return s.clamp(1.0, 4.0);
    }
    if logical_bounds.w >= 120.0
        && let Some(m) = local_monitors
            .get(monitor_index)
            .or_else(|| local_monitors.first())
        && m.width > 0
    {
        let ratio = (m.width as f32) / logical_bounds.w;
        if ratio.is_finite() && (0.95..=4.05).contains(&ratio) {
            return ratio.clamp(1.0, 4.0);
        }
    }
    display
        .map(|d| d.scale_factor)
        .filter(|s| s.is_finite() && *s > 0.0)
        .map_or(1.0, |s| s.clamp(1.0, 4.0))
}

fn render_section_badge(ui: &mut Ui<'_>, icon: IconName, bg: Color, fg: Color) {
    ui.row()
        .w(34)
        .h(34)
        .rounded(10)
        .bg(bg)
        .items_center()
        .justify_center()
        .children(|ui| {
            ui.icon(icon).size(18).text_color(fg);
        });
}

fn paint_drawer_edge_preview(p: &mut cpui::Painter<'_>, edge: Edge, selected: bool) {
    let (w, h) = p.size();
    let theme = *p.theme();
    let frame = cpui::Rect::new(2.0, 2.0, (w - 4.0).max(12.0), (h - 4.0).max(12.0));
    p.rounded(
        frame,
        6.0,
        if selected {
            theme.accent
        } else {
            Color::hex(0xCBD5E1)
        },
    );
    let inner = cpui::Rect::new(
        frame.x + 1.5,
        frame.y + 1.5,
        (frame.w - 3.0).max(8.0),
        (frame.h - 3.0).max(8.0),
    );
    p.rounded(inner, 4.5, Color::hex(0xFFFFFF));
    // Subtle sunlit dot inside mini-screen
    p.rounded(
        cpui::Rect::new(inner.x + 4.0, inner.y + 4.0, (inner.w - 8.0).max(2.0), (inner.h - 8.0).max(2.0)),
        3.0,
        Color::hex(0xF6F3EC),
    );
    let dock_col = if selected {
        theme.accent
    } else {
        Color::hex(0x64748B)
    };
    let pill = match edge {
        Edge::Left => cpui::Rect::new(inner.x + 2.0, inner.y + (inner.h - 18.0) * 0.5, 4.5, 18.0),
        Edge::Right => cpui::Rect::new(
            inner.x + inner.w - 6.5,
            inner.y + (inner.h - 18.0) * 0.5,
            4.5,
            18.0,
        ),
        _ => cpui::Rect::new(inner.x + (inner.w - 24.0) * 0.5, inner.y + 2.0, 24.0, 4.5),
    };
    p.rounded(pill, 2.25, dock_col);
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

fn render_tracked_edit_menu(ui: &mut Ui<'_>, resp: &cpui::Response, value: &str) -> bool {
    let sel = ui.text_selection(resp);
    let range = sel.map_or(value.len()..value.len(), |s| s.range());
    let has_selection = !range.is_empty()
        && range.end <= value.len()
        && value.is_char_boundary(range.start)
        && value.is_char_boundary(range.end);
    let mut chosen = false;
    let open = ui
        .context_menu(resp)
        .children(|ui| {
            // Read the OS clipboard lazily only while the context menu is actually open so
            // Table panel repaints never hit `[NSPasteboard generalPasteboard]` every frame.
            let clip = ui.clipboard_text().filter(|s| !s.is_empty());
            if ui
                .menu_item("剪切")
                .shortcut(cpui::Shortcut::command('x'))
                .disabled(!has_selection)
                .clicked()
            {
                chosen = true;
                ui.copy_text(&value[range.clone()]);
                ui.replace_text(resp, range.clone(), "");
            }
            if ui
                .menu_item("复制")
                .shortcut(cpui::Shortcut::command('c'))
                .disabled(!has_selection)
                .clicked()
            {
                chosen = true;
                ui.copy_text(&value[range.clone()]);
            }
            if ui
                .menu_item("粘贴")
                .shortcut(cpui::Shortcut::command('v'))
                .disabled(clip.is_none())
                .clicked()
                && let Some(text) = clip.as_deref()
            {
                chosen = true;
                let single = text.replace(['\r', '\n'], " ");
                ui.replace_text(resp, range.clone(), &single);
            }
            ui.menu_separator();
            if ui
                .menu_item("全选")
                .shortcut(cpui::Shortcut::command('a'))
                .disabled(value.is_empty())
                .clicked()
            {
                chosen = true;
                ui.select_text(resp, 0..value.len());
            }
        })
        .is_some();
    open && !chosen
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

fn avatar_initial(label: &str) -> String {
    let base = label
        .split(['（', '(', '·', ' '])
        .next()
        .unwrap_or(label)
        .trim();
    let chars: Vec<char> = base.chars().collect();
    if chars.is_empty() {
        return "友".to_owned();
    }
    let ch = if (2..=3).contains(&chars.len()) && !chars[0].is_ascii() {
        *chars.last().unwrap()
    } else {
        chars[0].to_ascii_uppercase()
    };
    ch.to_string()
}

fn paint_member_avatars(p: &mut cpui::Painter<'_>, initials: &[String], ring: Color) {
    let palette = [
        (Color::hex(0xC9D4FF), Color::hex(0x2042C5)),
        (Color::hex(0xFFCAAA), Color::hex(0x89452C)),
        (Color::hex(0xB8DFCC), Color::hex(0x0D5E49)),
        (Color::hex(0xE4D2FA), Color::hex(0x5C2F9E)),
    ];
    let font = cpui::Font::ui(11.5).bold();
    for (idx, ch) in initials.iter().enumerate() {
        let (bg, fg) = palette[idx % palette.len()];
        let x = idx as f32 * 19.0;
        let y = 1.0;
        p.rounded(cpui::Rect::new(x, y, 26.0, 26.0), 13.0, ring);
        p.rounded(cpui::Rect::new(x + 2.0, y + 2.0, 22.0, 22.0), 11.0, bg);
        let tw = p.measure(font, ch);
        p.text(font, (x + (26.0 - tw) * 0.5, y + 6.0), ch, fg);
    }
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

fn header_tool_button(
    ui: &mut Ui<'_>,
    label: &str,
    icon: IconName,
    active: bool,
    tooltip: &str,
    compact: bool,
) -> bool {
    if compact {
        return ui
            .button(label)
            .icon(icon)
            .icon_only()
            .ghost()
            .small()
            .tooltip(tooltip)
            .clicked();
    }
    let theme = ui.theme();
    if active {
        let mut clicked = false;
        ui.with_theme(
            Theme {
                secondary: brand_wash(&theme),
                secondary_foreground: brand_ink(&theme),
                foreground: brand_ink(&theme),
                ..theme
            },
            |ui| {
                clicked = ui.button(label).icon(icon).small().tooltip(tooltip).clicked();
            },
        );
        clicked
    } else {
        ui.button(label)
            .icon(icon)
            .ghost()
            .small()
            .tooltip(tooltip)
            .clicked()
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
    let name = if owner.is_empty() {
        peer.id.clone()
    } else {
        format!("{} · {owner}", peer.id)
    };
    let is_relay_only = peer.addr.trim().is_empty();
    let tip = if is_relay_only {
        format!("{name} · 同中继可发现")
    } else {
        format!("{name} · {}", peer.addr)
    };
    ui.text(&name).font_semibold().truncate().tooltip(tip);
    ui.badge(platform_label(&peer.platform));
    if is_relay_only {
        ui.text("同中继可发现").text_sm().muted();
    }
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
    unbezel_transport::storage::data_dir().join("unbezel-app.lock")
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

struct GuiPasteboardModeGuard;

impl Drop for GuiPasteboardModeGuard {
    fn drop(&mut self) {
        unbezel_platform::shutdown_gui_pasteboard_main_thread_mode();
    }
}

fn main() {
    unbezel_runtime::install_panic_hook("unbezel-app");
    #[cfg(windows)]
    if let Some(code) = unbezel_platform::virtual_screen::run_screen_worker() {
        std::process::exit(code);
    }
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
    let _instance_guard =
        match acquire_single_instance_lock_at(&single_instance_lock_path(), lock_wait) {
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
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    unbezel_runtime::set_usp_prefer_gpu_surface(true);
    unbezel_platform::enable_gui_pasteboard_main_thread_mode();
    let _gui_pasteboard_guard = GuiPasteboardModeGuard;
    let (event_sink, event_rx) = UiEventSink::new();
    let backend_tx = spawn_backend(event_sink.clone(), launch_opts);
    let mut app = UnbezelApp::new(backend_tx, event_rx, event_sink);
    app.enable_watchdog();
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
        let slide_bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        for window in vec![
            main_window_options(),
            viewer_window_options(None, "Mac", false),
            viewer_window_options(None, "Mac", true),
            drawer_window_options(Edge::Top, None, &mut drawer, config::DrawerMode::Smart),
            slide_viewport_window_options(0, slide_bounds, SlidePresentation::FullDisplay),
            slide_viewport_window_options(0, slide_bounds, SlidePresentation::PhoneDrawer),
            slide_viewport_window_options(1, slide_bounds, SlidePresentation::FullDisplay),
            edge_glow_window_options(Edge::Right, slide_bounds),
            edge_glow_portal_window_options(Edge::Right, slide_bounds, true),
            switcher_window_options(&AppSnapshot::default()),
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
            circle_id: "tea:test".into(),
            party: Some("test".into()),
            name: "长名称".repeat(30),
            ..Default::default()
        });
        app.snap.discovered_peers.push(DiscoveredPeerInfo {
            id: "设备".repeat(30),
            owner_label: "归属人".repeat(30),
            platform: "Windows".into(),
            protocol_version: app.snap.protocol_version,
            fingerprint: "BEEF-ABCD-1234".into(),
            supports_tables: true,
            ..Default::default()
        });
        app.open_invite_circle_modal("tea:test".into());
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
            app.snap.personal_joined = true;
            app.snap
                .personal_devices
                .push(unbezel_runtime::personal::PersonalDevice {
                    name: "phone".into(),
                    fingerprint: "1234-1234-1234".into(),
                    platform: Platform::Ios,
                    paused: false,
                });
            app.snap.connected_peers.push(crate::state::test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new("phone"),
                    name,
                    Platform::Ios,
                    DeviceRole::Pocket,
                    DisplaySpec::from_diagonal_inches(1170, 2532, 6.1, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                "1234-1234-1234",
                0.0,
                0.0,
                true,
            ));
            for (tab, label) in [(NavTab::Desk, "发文件"), (NavTab::Desk, "更多操作")] {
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
    #[allow(clippy::too_many_lines)]
    fn windows_permissions_card_renders_cleanly_across_sizes_and_states() {
        use cpui::accesskit::Role;
        let states = [
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    service_installed: false,
                    service_running: false,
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
                    service_installed: true,
                    service_running: true,
                    task_installed: false,
                    helper_connected: true,
                    helper_outdated: false,
                    uipi_blocked_count: 0,
                    helper_failed_count: 0,
                },
                vec!["卸载服务", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    service_installed: true,
                    service_running: false,
                    task_installed: false,
                    helper_connected: false,
                    helper_outdated: false,
                    uipi_blocked_count: 2,
                    helper_failed_count: 0,
                },
                vec!["启动服务", "卸载服务", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    service_installed: true,
                    service_running: true,
                    task_installed: false,
                    helper_connected: false,
                    helper_outdated: true,
                    uipi_blocked_count: 0,
                    helper_failed_count: 0,
                },
                vec!["更新服务", "关闭", "防火墙设置"],
            ),
            (
                unbezel_platform::WindowsElevatedInputStatus {
                    supported: true,
                    process_elevated: false,
                    service_installed: false,
                    service_running: false,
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
                    service_installed: false,
                    service_running: false,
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
                    service_installed: false,
                    service_running: false,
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
                app.table_circle_choice = "tea:home".into();
                app.show_table_members = true;
                app.snap.circles.push(state::CircleInfo {
                    circle_id: "tea:home".into(),
                    name: "我家（非常长的测试茶几名称）".into(),
                    party: Some("home".into()),
                    parties: vec![state::TableParty {
                        id: "other".into(),
                        label: "家人（包含 Mac 与 Windows 多设备）".into(),
                    }],
                    ..Default::default()
                });

                let mut ctx = cpui::Context::new(theme);
                let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                for label in ["收起成员", "邀请成员", "解散", "移出", "整理", "写便签", "放文件"]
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
                // Opening the floating note composer exposes the explicit "放便签" submit button inside bounds.
                app.show_table_note_composer = true;
                for _ in 0..2 {
                    ctx.frame(&mut surface, &mut app);
                }
                let post_bounds = ctx
                    .accessibility()
                    .nodes
                    .iter()
                    .find(|(_, n)| n.role() == Role::Button && n.label() == Some("放便签"))
                    .and_then(|(_, n)| n.bounds())
                    .unwrap_or_else(|| panic!("missing floating composer button `放便签` at {w}x{h}"));
                assert!(
                    post_bounds.x0 >= 0.0
                        && post_bounds.x1 <= f64::from(w)
                        && post_bounds.y0 >= 0.0
                        && post_bounds.y1 <= f64::from(h)
                );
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
                    ("邀请成员", creator),
                    ("移出", creator),
                    ("解散", creator),
                    ("退出", !creator),
                    ("写便签", true),
                    ("放文件", true),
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
        assert!(
            second.is_none(),
            "second holder must be blocked while first is alive"
        );
        drop(first);
        let third = acquire_single_instance_lock_at(&lock_path, Duration::from_millis(50))
            .unwrap()
            .expect("lock must be re-acquirable after first exits");
        drop(third);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn table_composer_closes_with_remark_and_dock_stays_visible_with_banners_and_many_members() {
        use cpui::accesskit::Role;
        let (sink, rx) = UiEventSink::new();
        let (tx, _commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        app.active_tab = NavTab::Table;
        app.table_circle_choice = "tea:me".into();
        app.show_table_members = true;
        app.show_table_note = true;
        app.show_table_note_composer = true;
        app.table_note_input = "随行备注".into();
        app.snap.circles.push(state::CircleInfo {
            circle_id: "tea:me".into(),
            name: "大家庭".into(),
            party: Some("me".into()),
            parties: (0..14)
                .map(|i| state::TableParty {
                    id: format!("p{i}"),
                    label: format!("成员 {i}"),
                })
                .collect(),
            ..Default::default()
        });
        app.snap.pending_circle_invites.push(state::PendingCircleInviteInfo {
            pending_invite_id: "inv-1".into(),
            invite_id: 1,
            circle_id: "tea:other".into(),
            circle_name: "临时茶几".into(),
            inviter_device_id: "iPhone".into(),
            inviter_owner: "朋友".into(),
            inviter_fingerprint: "ABCD-EFGH".into(),
            ..Default::default()
        });

        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
        for _ in 0..4 {
            ctx.frame(&mut surface, &mut app);
        }

        // Dock buttons must fit strictly above the 40px status bar even with an invitation banner.
        let nodes = ctx.accessibility().nodes;
        let dock_y0 = ["整理", "写便签", "放文件"]
            .into_iter()
            .map(|label| {
                let b = nodes
                    .iter()
                    .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .unwrap_or_else(|| panic!("missing Dock button `{label}`"));
                assert!(
                    b.y0 >= 0.0 && b.y1 <= 580.0,
                    "Dock button `{label}` clipped by banner/footer at 920x620: {b:?}"
                );
                b.y0
            })
            .fold(f64::INFINITY, f64::min);

        // Members popover must stay bounded above the Dock with its 14 members scrollable.
        let remove_buttons: Vec<_> = nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::Button && n.label() == Some("移出"))
            .filter_map(|(_, n)| n.bounds())
            .collect();
        assert_eq!(remove_buttons.len(), 14, "all 14 members should be in the scrollable list");
        let scroll_list_center = (
            f64::midpoint(remove_buttons[0].x0, remove_buttons[0].x1) as f32,
            f64::midpoint(remove_buttons[0].y0, remove_buttons[0].y1) as f32,
        );
        // Verify members popover overlay blocker itself is height-bounded above the Dock.
        assert!(
            app.main_table_board
                .overlay_rects_for_test()
                .iter()
                .any(|r| r.x < 40.0 && r.w > 200.0 && f64::from(r.y + r.h) <= dock_y0 + 16.0),
            "members popover must stay bounded above the Dock"
        );
        // Scroll the member list downward so the final member's 移出 button scrolls into view.
        ctx.input.pointer = Some(scroll_list_center);
        ctx.input.scroll = 900.0;
        ctx.frame(&mut surface, &mut app);
        ctx.input.scroll = 0.0;
        ctx.frame(&mut surface, &mut app);
        let last_remove_after = ctx
            .accessibility()
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::Button && n.label() == Some("移出"))
            .filter_map(|(_, n)| n.bounds())
            .next_back()
            .expect("last member remove button");
        assert!(
            last_remove_after.y1 <= dock_y0 + 16.0 && last_remove_after.y0 >= 0.0,
            "scrolling member list must bring last member's 移出 button into reachable view: {last_remove_after:?} vs dock_y0={dock_y0}"
        );

        // Remark is active while composer is open, and stops attaching once closed.
        assert_eq!(app.table_note().as_deref(), Some("随行备注"));

        // Close button in floating composer must actually close it even when `show_table_note` is on.
        let close_b = nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("关闭便签栏"))
            .and_then(|(_, n)| n.bounds())
            .expect("composer close button must be visible");
        assert!(close_b.y1 <= dock_y0 + 2.0, "composer must sit above Dock");
        let close_pt = (
            f64::midpoint(close_b.x0, close_b.x1) as f32,
            f64::midpoint(close_b.y0, close_b.y1) as f32,
        );
        for down in [true, false] {
            ctx.input.pointer = Some(close_pt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        ctx.frame(&mut surface, &mut app);
        assert!(
            !app.show_table_note_composer,
            "clicking 关闭便签栏 must close composer even when show_table_note is true"
        );
        assert!(
            app.table_note().is_none(),
            "closing composer must stop silently attaching hidden remark to subsequent files"
        );
        let still_open = ctx
            .accessibility()
            .nodes
            .iter()
            .any(|(_, n)| n.role() == Role::Button && n.label() == Some("放便签"));
        assert!(!still_open, "floating composer must be gone after closing");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn refreshed_desktop_views_stay_in_bounds_and_dock_picker_works() {
        use cpui::accesskit::Role;

        struct ViewerHarness {
            snap: state::AppSnapshot,
            viewer: RemoteViewerState,
        }
        impl App for ViewerHarness {
            #[allow(clippy::too_many_lines)]
    fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut cmds = Vec::new();
                render_viewer_window(ui, &self.snap, &mut self.viewer, &mut cmds);
            }
        }

        let mut theme = unbezel_theme();
        theme.motion = 0.0;

        for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
            let (sink, rx) = UiEventSink::new();
            let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
            let mut app = UnbezelApp::new(tx, rx, sink);
            app.snap.os = "macos".into();
            app.snap.fingerprint = "A92F-4C1B-883D".into();
            app.snap.inbox_dir = "/tmp/unbezel-inbox".into();
            app.snap.auto_sync_clipboard = true;
            app.snap.table_drawer_mode = DrawerMode::Smart;
            app.snap.table_drawer_edge = "top".into();
            app.snap.parked_shelf.push(state::ParkedShelfInfo {
                id: 1,
                source: "Studio Mac".into(),
                total_bytes: 10_240,
                files: vec!["demo.pdf".into()],
                remaining_files: vec!["demo.pdf".into()],
                status: "waiting".into(),
                ..Default::default()
            });
            app.exec_target_choice = app.snap.local_id().to_owned();
            app.exec_result = Some(state::CommandResultInfo {
                target_device: "本机".into(),
                transport: "local".into(),
                execution_account: "user".into(),
                outcome: "completed".into(),
                exit_code: Some(0),
                stdout: "ok\n".into(),
                stderr: String::new(),
                duration_ms: 12,
                error: None,
            });

            let mut ctx = cpui::Context::new(theme);
            let mut surf = cpui::Offscreen::new(w, h, 1.0).unwrap();

            // Empty Desk studio stage + Share + Terminal must stay cleanly inside bounds
            for tab in [NavTab::Desk, NavTab::Share, NavTab::Terminal] {
                app.active_tab = tab;
                ctx.frame(&mut surf, &mut app);
                ctx.frame(&mut surf, &mut app);
                for (_, node) in &ctx.accessibility().nodes {
                    if node.role() == Role::Button
                        && let Some(r) = node.bounds()
                        && r.x1 > r.x0
                        && r.y1 > r.y0
                    {
                        assert!(
                            r.x0 >= -1.0 && r.x1 <= f64::from(w) + 1.0,
                            "button {:?} overflowed horizontally on {:?} at {w}x{h}: {r:?}",
                            node.label(),
                            tab
                        );
                    }
                }
            }

            // Settings: semantic TabList + Tab items fit horizontally, expose selected state,
            // and support Right-arrow keyboard navigation.
            app.active_tab = NavTab::Settings;
            app.settings_tab = SettingsTab::General;
            ctx.frame(&mut surf, &mut app);
            ctx.frame(&mut surf, &mut app);
            let a11y = ctx.accessibility();
            assert!(
                a11y.nodes.iter().any(|(_, n)| n.role() == Role::TabList),
                "settings navigation must expose Role::TabList"
            );
            for label in [
                "常规",
                "跨网连接",
                "跨屏与茶几",
                "系统权限",
                "远程访问",
                "更新",
                "网络与日志",
            ] {
                let (_, node) = a11y
                    .nodes
                    .iter()
                    .find(|(_, n)| n.role() == Role::Tab && n.label() == Some(label))
                    .unwrap_or_else(|| panic!("settings tab {label:?} missing at {w}x{h}"));
                let rect = node.bounds().unwrap();
                assert!(
                    rect.x0 >= 0.0 && rect.x1 <= f64::from(w) + 0.5,
                    "settings tab {label:?} clipped at {w}x{h}: {rect:?}"
                );
                assert_eq!(
                    node.is_selected(),
                    Some(label == "常规"),
                    "settings tab {label:?} selection state mismatch"
                );
            }

            // Click 「跨屏与茶几」 then verify semantic RadioGroup 「小窗停靠位置」 & arrow navigation
            let crossing_rect = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Tab && n.label() == Some("跨屏与茶几"))
                .and_then(|(_, n)| n.bounds())
                .unwrap();
            let pt = (
                f64::midpoint(crossing_rect.x0, crossing_rect.x1) as f32,
                f64::midpoint(crossing_rect.y0, crossing_rect.y1) as f32,
            );
            for down in [false, true, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(&mut surf, &mut app);
            }
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.frame(&mut surf, &mut app);
            assert_eq!(app.settings_tab, SettingsTab::Crossing);

            // Move keyboard focus onto the TabList via Tab, then verify Right/Left arrow switching
            let tablist_id = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::TabList)
                .map(|(id, _)| *id)
                .expect("TabList node id must exist");
            let mut tablist_focused = false;
            for _ in 0..24 {
                if ctx.accessibility().focus == tablist_id {
                    tablist_focused = true;
                    break;
                }
                ctx.input.keys.push(cpui::Key::Tab);
                ctx.frame(&mut surf, &mut app);
                ctx.input.keys.clear();
            }
            assert!(tablist_focused, "TabList must be reachable via keyboard Tab");
            ctx.input.keys.push(cpui::Key::Right);
            ctx.frame(&mut surf, &mut app);
            ctx.input.keys.clear();
            ctx.frame(&mut surf, &mut app);
            assert_eq!(app.settings_tab, SettingsTab::Permissions);
            ctx.input.keys.push(cpui::Key::Left);
            ctx.frame(&mut surf, &mut app);
            ctx.input.keys.clear();
            ctx.frame(&mut surf, &mut app);
            assert_eq!(app.settings_tab, SettingsTab::Crossing);

            let crossing_a11y = ctx.accessibility();
            assert!(
                crossing_a11y
                    .nodes
                    .iter()
                    .any(|(_, n)| n.role() == Role::RadioGroup && n.label() == Some("小窗停靠位置")),
                "dock edge picker must expose named Role::RadioGroup"
            );
            let top_radio = crossing_a11y
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::RadioButton && n.label() == Some("顶部"))
                .map(|(_, n)| n)
                .expect("dock edge picker 「顶部」 radio must exist");
            assert_eq!(
                top_radio.toggled(),
                Some(cpui::accesskit::Toggled::True),
                "currently selected edge 「顶部」 must expose toggled=true"
            );

            let right_rect = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::RadioButton && n.label() == Some("右侧"))
                .and_then(|(_, n)| n.bounds())
                .expect("dock edge picker 「右侧」 radio must exist");
            let rpt = (
                f64::midpoint(right_rect.x0, right_rect.x1) as f32,
                f64::midpoint(right_rect.y0, right_rect.y1) as f32,
            );
            for down in [false, true, false] {
                ctx.input.pointer = Some(rpt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(&mut surf, &mut app);
            }
            ctx.input.pressed = false;
            ctx.input.released = false;
            let mut saw_right = false;
            while let Ok(cmd) = cmds.try_recv() {
                if matches!(cmd, UiCommand::SetTableDrawer { edge: Edge::Right, .. }) {
                    saw_right = true;
                }
            }
            assert!(
                saw_right,
                "clicking dock-edge picker 「右侧」 at {w}x{h} must emit SetTableDrawer(Right)"
            );
            // Move keyboard focus onto the selected 「右侧」 radio via Tab, then press Left -> Top
            ctx.frame(&mut surf, &mut app);
            let right_id = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::RadioButton && n.label() == Some("右侧"))
                .map(|(id, _)| *id)
                .expect("dock edge 「右侧」 radio id must exist");
            let mut radio_focused = false;
            for _ in 0..32 {
                if ctx.accessibility().focus == right_id {
                    radio_focused = true;
                    break;
                }
                ctx.input.keys.push(cpui::Key::Tab);
                ctx.frame(&mut surf, &mut app);
                ctx.input.keys.clear();
            }
            assert!(radio_focused, "dock edge RadioGroup must be reachable via keyboard Tab");
            ctx.input.keys.push(cpui::Key::Left);
            ctx.frame(&mut surf, &mut app);
            ctx.input.keys.clear();
            let mut saw_top = false;
            while let Ok(cmd) = cmds.try_recv() {
                if matches!(cmd, UiCommand::SetTableDrawer { edge: Edge::Top, .. }) {
                    saw_top = true;
                }
            }
            assert!(
                saw_top,
                "pressing Left arrow in dock-edge RadioGroup at {w}x{h} must emit SetTableDrawer(Top)"
            );
        }

        // Compact 640x420 Remote Viewer dark showcase keeps primary controls visible & in bounds
        let mut vh = ViewerHarness {
            snap: state::AppSnapshot::default(),
            viewer: RemoteViewerState::default(),
        };
        let mut vctx = cpui::Context::new(theme);
        let mut vsurf = cpui::Offscreen::new(640.0, 420.0, 1.0).unwrap();
        vctx.frame(&mut vsurf, &mut vh);
        vctx.frame(&mut vsurf, &mut vh);
        for label in ["可控制", "仅查看", "画质", "文本输入", "快捷键", "置顶", "全屏"] {
            let rect = vctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("viewer button {label:?} missing at 640x420"));
            assert!(
                rect.x0 >= -0.5 && rect.x1 <= 640.5 && rect.y0 >= -0.5 && rect.y1 <= 420.5,
                "viewer button {label:?} overflowed at 640x420: {rect:?}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn main_table_overlays_and_context_menu_block_external_drops() {
        use cpui::accesskit::Role;

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        app.active_tab = NavTab::Table;
        app.snap.circles = vec![state::CircleInfo {
            circle_id: "tea:home".into(),
            name: "我家".into(),
            party: Some("me".into()),
            ..Default::default()
        }];
        app.select_table("tea:home");
        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surf = cpui::Offscreen::new(1180.0, 780.0, 1.0).unwrap();
        ctx.frame(&mut surf, &mut app);
        while cmds.try_recv().is_ok() {}

        // 1. Open floating note composer: dropping text or files over composer must NEVER publish
        app.show_table_note_composer = true;
        ctx.frame(&mut surf, &mut app);
        ctx.frame(&mut surf, &mut app);
        let composer_btn = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("放便签"))
            .and_then(|(_, n)| n.bounds())
            .expect("floating composer 「放便签」 button must exist");
        let comp_pt = (
            f64::midpoint(composer_btn.x0, composer_btn.x1) as f32,
            f64::midpoint(composer_btn.y0, composer_btn.y1) as f32,
        );
        ctx.input.pointer = Some(comp_pt);
        ctx.input.text_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.text_hover = false;
        ctx.input.dropped_text = Some("draft text dropped into composer".into());
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped_text = None;
        ctx.input.file_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/over-composer.pdf"));
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped.clear();
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(
                    cmd,
                    UiCommand::PublishTableFiles { .. } | UiCommand::PublishTableText { .. }
                ),
                "drop over floating composer must not publish directly: {cmd:?}"
            );
        }
        // 1b. Fast drop: hover text on open tabletop then release straight onto composer input
        //     must stay blocked from direct publish without flashing a false warning.
        ctx.input.pointer = Some((590.0_f32, 320.0_f32));
        ctx.input.text_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.pointer = Some(comp_pt);
        ctx.input.text_hover = false;
        ctx.input.dropped_text = Some("fast text into composer".into());
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped_text = None;
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::PublishTableText { .. }),
                "fast text drop into composer must not publish directly: {cmd:?}"
            );
        }

        // 1c. Right-clicking the composer text input opens a tracked edit menu; dropping files
        //     or text outside the composer bar (e.g., where the popup menu extends) is blocked.
        let text_input_rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::TextInput)
            .and_then(|(_, n)| n.bounds())
            .expect("composer text input must exist");
        let input_pt = (
            f64::midpoint(text_input_rect.x0, text_input_rect.x1) as f32,
            f64::midpoint(text_input_rect.y0, text_input_rect.y1) as f32,
        );
        ctx.input.pointer = Some(input_pt);
        ctx.input.secondary = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.secondary = false;
        ctx.frame(&mut surf, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("粘贴")),
            "composer text input must open its tracked edit menu on right-click"
        );
        // Drop outside composer rect (over open tabletop / overflowed menu zone) while edit menu is open
        ctx.input.pointer = Some((590.0_f32, 260.0_f32));
        ctx.input.file_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/over-edit-menu.pdf"));
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped.clear();
        ctx.input.text_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.text_hover = false;
        ctx.input.dropped_text = Some("leaked over edit menu".into());
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped_text = None;
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(
                    cmd,
                    UiCommand::PublishTableFiles { .. } | UiCommand::PublishTableText { .. }
                ),
                "drop while composer edit menu is open must never publish: {cmd:?}"
            );
        }
        // Dismiss edit menu via Escape
        ctx.input.keys.push(cpui::Key::Escape);
        ctx.frame(&mut surf, &mut app);
        ctx.input.keys.clear();
        app.show_table_note_composer = false;

        // 2. Open members popover: dropping files over members popover must NEVER publish
        app.show_table_members = true;
        ctx.frame(&mut surf, &mut app);
        ctx.frame(&mut surf, &mut app);
        let leave_btn = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("退出"))
            .and_then(|(_, n)| n.bounds())
            .expect("members popover 「退出」 button must exist");
        let pop_pt = (
            f64::midpoint(leave_btn.x0, leave_btn.x1) as f32,
            f64::midpoint(leave_btn.y0, leave_btn.y1) as f32,
        );
        ctx.input.pointer = Some(pop_pt);
        ctx.input.file_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/over-members.pdf"));
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped.clear();
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::PublishTableFiles { .. }),
                "drop over members popover must not publish: {cmd:?}"
            );
        }
        app.show_table_members = false;
        ctx.frame(&mut surf, &mut app);

        // 3. Open right-click canvas context menu: dropping files anywhere must be blocked
        let open_pt = (590.0_f32, 390.0_f32);
        ctx.input.pointer = Some(open_pt);
        ctx.input.secondary = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.secondary = false;
        ctx.frame(&mut surf, &mut app);
        assert!(
            app.main_table_board.context_menu_open,
            "main table canvas context menu must track open state"
        );
        ctx.input.file_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/over-context.pdf"));
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped.clear();
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::PublishTableFiles { .. }),
                "drop while main table context menu is open must not publish: {cmd:?}"
            );
        }

        // 4. Close context menu and drop on open tabletop -> publishes cleanly
        ctx.input.keys.push(cpui::Key::Escape);
        ctx.frame(&mut surf, &mut app);
        ctx.input.keys.clear();
        ctx.frame(&mut surf, &mut app);
        ctx.input.pointer = Some(open_pt);
        ctx.input.file_hover = true;
        ctx.frame(&mut surf, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/open-table.pdf"));
        ctx.frame(&mut surf, &mut app);
        ctx.input.dropped.clear();
        let mut published = false;
        while let Ok(cmd) = cmds.try_recv() {
            if matches!(cmd, UiCommand::PublishTableFiles { ref circle_id, .. } if circle_id == "tea:home")
            {
                published = true;
            }
        }
        assert!(published, "drop on uncovered tabletop after closing overlays must publish");
    }

    #[test]
    fn active_remote_screen_id_tracks_slide_viewport_and_viewer_window() {
        let (sink, rx) = UiEventSink::new();
        let (tx, _cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);

        assert_eq!(app.active_remote_screen_id(), None);

        // Standalone viewer target only counts when viewer_window_open is true and target is Peer.
        app.viewer.target = Some(UiTarget::Peer("win-pc".into()));
        assert_eq!(app.active_remote_screen_id(), None);
        app.viewer_window_open = true;
        assert_eq!(app.active_remote_screen_id(), Some("win-pc"));

        app.viewer.target = Some(UiTarget::Local);
        assert_eq!(app.active_remote_screen_id(), None);

        // Visible slide viewport takes precedence over closed/other standalone viewer.
        app.viewer.target = Some(UiTarget::Peer("win-pc".into()));
        app.slide_viewport_mut(0).begin_slide_in_with_hub_stream(
            UiTarget::Peer("ipad".into()),
            Edge::Right,
            Rect::new(0.0, 0.0, 1440.0, 900.0),
            0,
            Instant::now(),
        );
        assert_eq!(app.active_remote_screen_id(), Some("ipad"));
        assert!(app.is_viewing_remote_peer("ipad"));
        assert!(app.is_viewing_remote_peer("win-pc"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn slide_events_prewarm_receive_frames_without_duplicates_and_handoff_cleanly() {
        use std::sync::Arc;
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
        };
        use unbezel_runtime::{
            StreamTelemetrySnapshot, USP_PREWARM_REQUEST_ID, UspStreamMode,
        };

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}

        let local_dev = DeviceInfo::new(
            DeviceId::new("mac-local"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1440, 900, 14.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let peer_dev = DeviceInfo::new(
            DeviceId::new("win-peer"),
            "Windows",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        app.snap.local_device = Some(local_dev);
        app.local_os_monitors = vec![
            Rect::new(-1440.0, 0.0, 1440.0, 900.0),
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
        ];
        app.snap.local_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
            },
            MonitorRect {
                x: 1440,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let mut peer_snap =
            crate::state::test_hub_peer(peer_dev, "aa".repeat(32), 400.0, 0.0, true);
        peer_snap.generation = 1;
        peer_snap.rtt_ms = 1.0;
        app.snap.connected_peers.push(peer_snap);

        // 1. EdgeApproach >= 0.25 updates edge glow on monitor 1 and attaches hub pre-warm
        //    without emitting a duplicate StartUspStream command.
        sink.send_event(UiPushEvent::EdgeApproach {
            device_id: "win-peer".into(),
            device_name: "办公 Windows".into(),
            edge: Edge::Right,
            progress: 0.6,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 1,
            needs_connect: false,
            target_asleep: false,
            file_drag: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 77,
            target: UiTarget::Peer("win-peer".into()),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        let prewarm_frame = crate::backend::UspUiFrame {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 77,
            target: UiTarget::Peer("win-peer".into()),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0xFF; 4 * 4 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 77,
                fps: 60.0,
                bitrate_kbps: 2400,
                rtt_us: 900,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.0,
                mode_label: "混合自适应".into(),
                frame_prep_us: 100,
                quic_fallback: false,
                audio_active: false,
                audio_frames_rx: 0,
                audio_plc_frames: 0,
                relay_active: false,
                gpu_zero_copy: true,
                gpu_cas_active: false,
                ..StreamTelemetrySnapshot::default()
            },
        };
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(prewarm_frame)))
            .unwrap();
        let _ = app.drain_backend_events_inner();

        assert!((app.edge_glow.progress - 0.6).abs() < 0.001);
        assert_eq!(app.edge_glow.monitor_index, 1);
        assert_eq!(
            app.edge_glow.monitor_bounds,
            Rect::new(0.0, 0.0, 1920.0, 1080.0)
        );
        assert_eq!(
            app.slide_viewport(1)
                .unwrap()
                .viewer
                .active_stream_session_id,
            Some(77)
        );
        assert!(app.slide_viewport(1).unwrap().viewer.last_frame.is_some());
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::StartUspStream { .. }),
                "prewarm must not emit duplicate StartUspStream: {cmd:?}"
            );
        }

        // 2. SlideFocusEntered clears glow, grabs local monitor 1 snapshot, starts slide-in
        //    reusing pre-warmed session 77 with zero duplicate StartUspStream.
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "win-peer".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 1,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert_eq!(app.edge_glow.progress, 0.0);
        assert_eq!(app.slide_viewport(1).unwrap().phase, SlidePhase::SlidingIn);
        assert!(app.slide_viewport(1).unwrap().return_edge_occupied);
        assert_eq!(
            app.slide_viewport(1).unwrap().monitor_bounds,
            Rect::new(0.0, 0.0, 1920.0, 1080.0)
        );
        assert_eq!(app.active_remote_screen_id(), Some("win-peer"));
        assert_eq!(
            app.slide_viewport(1)
                .unwrap()
                .viewer
                .active_stream_session_id,
            Some(77)
        );
        let mut saw_snapshot_grab = false;
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::StartUspStream { .. }),
                "SlideFocusEntered must reuse hub stream without duplicate StartUspStream: {cmd:?}"
            );
            if let UiCommand::GrabLocalMonitorSnapshot {
                monitor_index,
                request_id,
            } = cmd
            {
                assert_eq!(monitor_index, 1);
                assert_eq!(request_id, app.local_snapshot_req_id);
                saw_snapshot_grab = true;
            }
        }
        assert!(saw_snapshot_grab, "SlideFocusEntered must request GrabLocalMonitorSnapshot");

        // LocalMonitorSnapshot attaches cleanly to monitor 1's slide viewport.
        sink.send_event(UiPushEvent::LocalMonitorSnapshot {
            request_id: app.local_snapshot_req_id,
            monitor_index: 1,
            width: 4,
            height: 4,
            rgba: Arc::from(vec![0x33; 4 * 4 * 4]),
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.slide_viewport(1).unwrap().local_snapshot.is_some());

        // 3. Seamless handoff to standalone remote_viewer: preserves session 77 & frame,
        //    emits FocusDevice(local) and zero StopUspStream.
        app.handoff_slide_to_viewer(1);
        assert!(!app.is_slide_viewport_visible_on(1));
        assert!(app.open_viewer_requested);
        assert_eq!(app.viewer.target, Some(UiTarget::Peer("win-peer".into())));
        assert_eq!(app.viewer.active_stream_session_id, Some(77));
        assert!(app.viewer.last_frame.is_some());
        let mut saw_focus_local = false;
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::StopUspStream { .. }),
                "handoff must never stop live USP stream: {cmd:?}"
            );
            if matches!(cmd, UiCommand::FocusDevice { ref device_id } if device_id == "mac-local") {
                saw_focus_local = true;
            }
        }
        assert!(saw_focus_local, "handoff must release slide focus back to local");

        // 4. Subsequent SlideFocusExited after handoff must NOT kill standalone viewer stream.
        app.viewer_window_open = true;
        sink.send_event(UiPushEvent::SlideFocusExited {
            device_id: "win-peer".into(),
            edge: Edge::Right,
            monitor_index: 1,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert_eq!(app.viewer.active_stream_session_id, Some(77));
        assert!(app.viewer.is_usp_active());

        // 5. Re-clicking open_remote_viewer("win-peer") while viewer_window_open focuses without
        //    restarting the stream.
        app.open_viewer_requested = false;
        app.open_remote_viewer("win-peer");
        assert!(app.open_viewer_requested);
        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::StartUspStream { .. } | UiCommand::StopUspStream { .. }),
                "open_remote_viewer on already-active peer must focus without restarting: {cmd:?}"
            );
        }

        // 6. Normal SlideFocusExited while slide_viewport is visible begins slide-out.
        app.slide_viewport_mut(0).begin_slide_in_with_hub_stream(
            UiTarget::Peer("win-peer".into()),
            Edge::Right,
            Rect::new(0.0, 0.0, 1440.0, 900.0),
            0,
            Instant::now(),
        );
        sink.send_event(UiPushEvent::SlideFocusExited {
            device_id: "win-peer".into(),
            edge: Edge::Right,
            monitor_index: 0,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert_eq!(app.slide_viewport(0).unwrap().phase, SlidePhase::SlidingOut);
    }

    #[test]
    fn fallback_monitor_bounds_handles_negative_origin_and_windows_hidpi_scale() {
        let win_4k_150 = unbezel_proto::DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5);
        // Without cached OS monitors: Windows divides physical pixels by scale_factor (1.5 -> 2560x1440).
        let win_logical = resolve_fallback_monitor_bounds(&[], Some(win_4k_150), 0, false);
        assert_eq!(win_logical, Rect::new(0.0, 0.0, 2560.0, 1440.0));

        // macOS DisplaySpec is already logical points (not divided again).
        let mac_logical = resolve_fallback_monitor_bounds(
            &[],
            Some(unbezel_proto::DisplaySpec::from_diagonal_inches(
                1512, 982, 14.2, 2.0,
            )),
            0,
            true,
        );
        assert_eq!(mac_logical, Rect::new(0.0, 0.0, 1512.0, 982.0));

        // Cached signed OS monitors take priority, preserving negative secondary origins.
        let neg_left = Rect::new(-1920.0, -200.0, 1920.0, 1080.0);
        let primary = Rect::new(0.0, 0.0, 2560.0, 1440.0);
        assert_eq!(
            resolve_fallback_monitor_bounds(&[neg_left, primary], Some(win_4k_150), 0, false),
            neg_left
        );
        assert_eq!(
            resolve_fallback_monitor_bounds(&[neg_left, primary], Some(win_4k_150), 1, false),
            primary
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn phone_slide_focus_opens_phone_drawer_without_snapshot_grab_and_shows_phone_copy() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};
        use unbezel_runtime::{USP_PREWARM_REQUEST_ID, UspStreamMode};

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}
        let local_display = DisplaySpec::from_diagonal_inches(1440, 900, 14.2, 2.0);
        let local_h_mm = local_display.physical_height_mm;
        let phone_display = DisplaySpec::from_diagonal_inches(1080, 2400, 6.7, 3.0);
        let phone_h_mm = phone_display.physical_height_mm;

        app.snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("mac-local"),
            "MacBook",
            Platform::MacOs,
            DeviceRole::Control,
            local_display,
            DeviceCapabilities::desktop_full(),
        ));
        app.local_os_monitors = vec![Rect::new(0.0, 0.0, 1440.0, 900.0)];
        let mut phone_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("pixel-9"),
                "Pixel 9",
                Platform::Android,
                DeviceRole::Control,
                phone_display,
                DeviceCapabilities::desktop_full(),
            ),
            "bb".repeat(32),
            local_display.physical_width_mm,
            (local_h_mm - phone_h_mm).max(0.0),
            true,
        );
        phone_peer.rtt_ms = 1.1;
        phone_peer.generation = 1;
        app.snap.connected_peers.push(phone_peer);
        app.snap.personal_joined = true;
        app.snap
            .personal_devices
            .push(unbezel_runtime::personal::PersonalDevice {
                fingerprint: "bb".repeat(32),
                name: "Pixel 9".to_owned(),
                platform: Platform::Android,
                paused: false,
            });
        app.snap.slide_screen_peers.push("pixel-9".to_owned());
        app.selected_peer_id = Some("pixel-9".to_owned());
        while cmds.try_recv().is_ok() {}

        // 1. Desk quick position dock & device row use phone-specific 「滑出小窗」/「手机小窗」 wording.
        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120.0, 740.0, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        let labels: Vec<String> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert!(
            labels.iter().any(|l| l == "滑出小窗"),
            "phone peer quick dock must show 「滑出小窗」, labels={labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "手机小窗"),
            "phone peer controls must show 「手机小窗」, labels={labels:?}"
        );

        // 2. SlideFocusEntered for Android peer opens compact PhoneDrawer anchored near bottom-right,
        //    skipping unnecessary GrabLocalMonitorSnapshot.
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 99,
            target: UiTarget::Peer("pixel-9".into()),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "pixel-9".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();

        let vp0 = app.slide_viewport(0).expect("monitor 0 PhoneDrawer");
        assert_eq!(vp0.phase, SlidePhase::SlidingIn);
        assert_eq!(vp0.presentation, SlidePresentation::PhoneDrawer);
        assert!(
            vp0.drawer_anchor_frac > 0.55,
            "bottom-right docked phone should anchor in lower half: {}",
            vp0.drawer_anchor_frac
        );
        let drawer_rect = vp0.window_bounds();
        assert!(
            drawer_rect.w < 460.0,
            "PhoneDrawer must stay compact instead of full 1440px monitor: {drawer_rect:?}"
        );
        assert_eq!(drawer_rect.x + drawer_rect.w, 1440.0);

        while let Ok(cmd) = cmds.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::GrabLocalMonitorSnapshot { .. }),
                "PhoneDrawer must skip GrabLocalMonitorSnapshot: {cmd:?}"
            );
        }

        // 3. Handoff from PhoneDrawer to standalone Phone Window preserves always_on_top.
        app.handoff_slide_to_viewer(0);
        assert!(app.viewer.always_on_top);
        assert!(app.open_viewer_requested);
        assert_eq!(app.viewer.target, Some(UiTarget::Peer("pixel-9".into())));
    }

    #[test]
    fn edge_approach_zero_before_slide_enter_preserves_edge_to_enter_timing() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let (sink, rx) = UiEventSink::new();
        let (tx, _cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        let local_display = DisplaySpec::from_diagonal_inches(1440, 900, 14.2, 2.0);
        app.snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("mac-local"),
            "MacBook",
            Platform::MacOs,
            DeviceRole::Control,
            local_display,
            DeviceCapabilities::desktop_full(),
        ));
        app.local_os_monitors = vec![Rect::new(0.0, 0.0, 1440.0, 900.0)];

        // Simulate `EdgeApproach(0.4)` -> brief push -> `clear_edge_approach(0.0)` -> `SlideFocusEntered`.
        app.edge_approach_started = Some((
            0,
            "pixel-9".to_owned(),
            Instant::now()
                .checked_sub(Duration::from_millis(85))
                .expect("instant minus 85ms"),
        ));
        sink.send_event(UiPushEvent::EdgeApproach {
            device_id: "pixel-9".into(),
            device_name: "Pixel 9".into(),
            edge: Edge::Right,
            progress: 0.0,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
            needs_connect: false,
            target_asleep: false,
            file_drag: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "pixel-9".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();

        let (peer, _, edge_to_enter_ms) = app
            .pending_slide_startups
            .get(&0)
            .expect("cold slide enter should record pending_slide_startups");
        assert_eq!(peer, "pixel-9");
        assert!(
            *edge_to_enter_ms >= 80,
            "edge_to_enter_ms must survive EdgeApproach(0.0) immediately preceding SlideFocusEntered, got {edge_to_enter_ms}ms"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::field_reassign_with_default)]
    fn relay_settings_footer_chip_diagnostics_and_open_viewer_work_at_1180_and_920() {
        use cpui::accesskit::Role;
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let mut theme = unbezel_theme();
        theme.motion = 0.0;

        for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
            let (sink, rx) = UiEventSink::new();
            let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
            let mut app = UnbezelApp::new(tx, rx, sink.clone());
            assert!(matches!(cmds.try_recv(), Ok(UiCommand::Init)));

            let mut snap = AppSnapshot::default();
            snap.local_device = Some(DeviceInfo::new(
                DeviceId::new("MacBook-Pro"),
                "MacBook Pro",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1728, 1117, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            ));
            snap.fingerprint = "AA11-BB22-CC33".into();
            snap.listening = true;
            snap.permissions.accessibility = true;
            snap.permissions.screen_recording = true;
            snap.permissions.platform_ready = true;
            snap.relay.enabled = true;
            snap.relay.mode = "custom".into();
            snap.relay.control_addr = "168.107.59.157:44781".into();
            snap.relay.tls_sha256_pin = "a".repeat(64);
            snap.relay.node_name = "Oracle Tokyo".into();
            snap.relay.has_token = true;
            snap.relay_status.state = "ready".into();
            snap.relay_status.tls_rtt_ms = Some(28.4);
            snap.relay_status.udp_rtt_ms = Some(41.2);
            snap.relay_status.online_peer_count = 1;
            snap.personal_joined = true;
            snap.personal_devices
                .push(unbezel_runtime::personal::PersonalDevice {
                    name: "Studio-Win".into(),
                    fingerprint: "b".repeat(64),
                    platform: Platform::Windows,
                    paused: false,
                });
            let mut studio_peer = crate::state::test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new("Studio-Win"),
                    "Studio-Win",
                    Platform::Windows,
                    DeviceRole::Control,
                    DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                "b".repeat(64),
                344.0,
                0.0,
                true,
            );
            studio_peer.generation = 1;
            studio_peer.rtt_ms = 42.0;
            studio_peer.remote_addr = "168.107.59.157:44780".into();
            studio_peer.connection_path = unbezel_transport::ConnectionPath::Relay {
                udp_addr: "168.107.59.157:44780".parse().unwrap(),
                circuit_id: 42,
            };
            snap.connected_peers.push(studio_peer);
            app.apply_snapshot(snap);

            // Simulate relay_probe event so inline TLS/Auth/UDP RTT capsules render.
            sink.send_event(UiPushEvent::Json(
                serde_json::json!({
                    "type": "relay_probe",
                    "data": {
                        "tls_ok": true,
                        "auth_ok": true,
                        "udp_ok": true,
                        "tls_rtt_ms": 24.5,
                        "udp_rtt_ms": 38.0,
                        "udp_addr": "168.107.59.157:44780",
                        "error": null
                    }
                })
                .to_string(),
            ))
            .unwrap();
            let _ = app.drain_backend_events_inner();

            let mut ctx = cpui::Context::new(theme);
            let mut surf = cpui::Offscreen::new(w, h, 1.0).unwrap();

            // 1. On Desk tab, bottom status bar shows subtle relay chip; clicking jumps to Settings -> Relay.
            app.active_tab = NavTab::Desk;
            ctx.frame(&mut surf, &mut app);
            ctx.frame(&mut surf, &mut app);
            let chip_rect = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == Role::Button
                        && n.label().is_some_and(|l| l.starts_with("跨网"))
                })
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("relay status footer chip missing at {w}x{h}"));
            assert!(
                chip_rect.x0 >= 0.0 && chip_rect.x1 <= f64::from(w) + 1.0,
                "relay footer chip overflowed at {w}x{h}: {chip_rect:?}"
            );
            let pt = (
                f64::midpoint(chip_rect.x0, chip_rect.x1) as f32,
                f64::midpoint(chip_rect.y0, chip_rect.y1) as f32,
            );
            for down in [false, true, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(&mut surf, &mut app);
            }
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.frame(&mut surf, &mut app);
            assert_eq!(app.active_tab, NavTab::Settings);
            assert_eq!(app.settings_tab, SettingsTab::Relay);

            // 2. Settings -> Relay renders all 3 cards + probe capsules without horizontal overflow.
            ctx.frame(&mut surf, &mut app);
            for (_, node) in &ctx.accessibility().nodes {
                if node.role() == Role::Button
                    && let Some(r) = node.bounds()
                    && r.x1 > r.x0
                    && r.y1 > r.y0
                {
                    assert!(
                        r.x0 >= -1.0 && r.x1 <= f64::from(w) + 1.0,
                        "button {:?} overflowed horizontally on SettingsTab::Relay at {w}x{h}: {r:?}",
                        node.label()
                    );
                }
            }
            let relay_texts: Vec<String> = ctx
                .accessibility()
                .nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect();
            assert!(relay_texts.iter().any(|l| l == "工作空间中继节点"));
            assert!(relay_texts.iter().any(|l| l == "启用跨网连接"));
            assert!(relay_texts.iter().any(|l| l == "测试连通性"));
            assert!(relay_texts.iter().any(|l| l == "鉴权通过"));
            assert!(relay_texts.iter().any(|l| l.contains("TLS · 24")));
            assert!(relay_texts.iter().any(|l| l.contains("UDP · 38")));
            assert!(
                relay_texts
                    .iter()
                    .any(|l| l == "仅在需要时建立跨网连接（省流量）")
            );
            assert!(
                !relay_texts.iter().any(|l| l == "跨网时允许自动同步剪贴板"),
                "redundant WAN clipboard toggle must be unified into auto_sync_clipboard"
            );
            assert!(relay_texts.iter().any(|l| l == "回到局域网时自动切回直连"));

            // 3. Settings -> Diagnostics shows per-peer connection path & RTT alongside LAN diagnostics.
            app.settings_tab = SettingsTab::Diagnostics;
            ctx.frame(&mut surf, &mut app);
            ctx.frame(&mut surf, &mut app);
            let diag_texts: Vec<String> = ctx
                .accessibility()
                .nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect();
            assert!(diag_texts.iter().any(|l| l == "当前设备连接路径与延迟"));
            assert!(diag_texts.iter().any(|l| l == "Studio-Win"));
            assert!(diag_texts.iter().any(|l| l == "中继转发"));

            // 4. `open_remote_viewer` JSON event opens the viewer for a newly connected WAN peer.
            sink.send_event(UiPushEvent::Json(
                serde_json::json!({
                    "type": "open_remote_viewer",
                    "data": { "device_id": "Studio-Win" }
                })
                .to_string(),
            ))
            .unwrap();
            let _ = app.drain_backend_events_inner();
            assert!(app.open_viewer_requested);
            assert_eq!(app.viewer.target, Some(UiTarget::Peer("Studio-Win".into())));
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn unified_workspace_p1_to_p3_header_shortcuts_settings_and_transitions_work() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}

        let mut studio = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("Studio-Win"),
                "Studio-Win",
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "aa".repeat(32),
            350.0,
            0.0,
            true,
        );
        studio.can_demote_to_physical = true;
        let mut dormant_wan = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("Office-Mac"),
                "Office-Mac",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            ),
            "bb".repeat(32),
            -350.0,
            0.0,
            false,
        );
        dormant_wan.reachable = true;
        let snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("MacBook-Pro"),
                "MacBook Pro",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1728, 1117, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            )),
            active_focus: "Studio-Win".into(),
            personal_joined: true,
            personal_devices: vec![
                unbezel_runtime::personal::PersonalDevice {
                    name: "Studio-Win".into(),
                    fingerprint: "aa".repeat(32),
                    platform: Platform::Windows,
                    paused: false,
                },
                unbezel_runtime::personal::PersonalDevice {
                    name: "Office-Mac".into(),
                    fingerprint: "bb".repeat(32),
                    platform: Platform::MacOs,
                    paused: false,
                },
            ],
            connected_peers: vec![studio, dormant_wan],
            ..AppSnapshot::default()
        };
        app.apply_snapshot(snap);

        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surf = cpui::Offscreen::new(1180.0, 860.0, 1.0).unwrap();

        let click_btn = |ctx: &mut cpui::Context, surf: &mut cpui::Offscreen, app: &mut UnbezelApp, label: &str| {
            let r = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing button {label:?}"));
            let pt = (r.x0.midpoint(r.x1) as f32, r.y0.midpoint(r.y1) as f32);
            for down in [false, true, false, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(surf, app);
            }
        };

        // 1. Header shows 「工作空间」, 「同桌态」 pill, and 「拉入画面」 when physically controlling remote!
        app.active_tab = NavTab::Desk;
        ctx.frame(&mut surf, &mut app);
        ctx.frame(&mut surf, &mut app);

        click_btn(&mut ctx, &mut surf, &mut app, "同桌态");
        assert_eq!(app.snap.workspace_mode, WorkspaceModePref::Portable);
        assert!(matches!(
            cmds.try_recv(),
            Ok(UiCommand::SetWorkspaceMode {
                mode: unbezel_runtime::WorkspaceMode::Portable
            })
        ));

        click_btn(&mut ctx, &mut surf, &mut app, "拉入画面");
        assert!(matches!(
            cmds.try_recv(),
            Ok(UiCommand::PromotePhysicalToSlide { edge: None })
        ));

        // 2. Global shortcut events toggle Space Switcher (reclaiming remote focus when open)
        //    & pull/push remote screen cleanly.
        sink.send_event(UiPushEvent::ToggleSpaceSwitcher).unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.switcher.open && app.open_switcher_requested);
        assert!(matches!(
            cmds.try_recv(),
            Ok(UiCommand::FocusDevice { ref device_id }) if device_id == "MacBook-Pro"
        ));
        sink.send_event(UiPushEvent::ToggleSpaceSwitcher).unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(!app.switcher.open && app.close_switcher_requested);

        // 3. OnDemandDialFailed & WakeDisplayResult(awake=false) populate exact error transition copy.
        app.enter_remote_workspace("Office-Mac", Some("bb".repeat(32)), false);
        assert_eq!(
            app.slide_viewport(0).unwrap().viewer.transition_phase,
            RemoteTransitionPhase::ConnectingWorkspace
        );
        sink.send_event(UiPushEvent::OnDemandDialFailed {
            device_id: "Office-Mac".into(),
            fingerprint: "bb".repeat(32),
            error: "中继握手超时".into(),
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(matches!(
            app.slide_viewport(0).unwrap().viewer.transition_phase,
            RemoteTransitionPhase::Failed { ref detail, .. } if detail == "中继握手超时"
        ));

        app.begin_wake_remote_peer("Studio-Win", true);
        sink.send_event(UiPushEvent::WakeDisplayResult {
            device_id: "Studio-Win".into(),
            result: unbezel_proto::WakeDisplayResult {
                request_id: 1,
                awake: false,
                screen_locked: false,
                error: Some("no display".into()),
            },
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(matches!(
            app.slide_viewport(0).unwrap().viewer.transition_phase,
            RemoteTransitionPhase::Failed { ref detail, .. }
                if detail == "未能唤醒屏幕，请在设备端亮屏后重试"
        ));

        // 4. Settings tabs render all P1–P3 controls cleanly.
        let collect_texts = |ctx: &cpui::Context| -> Vec<String> {
            ctx.accessibility()
                .nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect()
        };

        app.active_tab = NavTab::Settings;
        app.settings_tab = SettingsTab::General;
        ctx.frame(&mut surf, &mut app);
        assert!(collect_texts(&ctx).iter().any(|t| t == "退出个人空间"));

        app.settings_tab = SettingsTab::Crossing;
        ctx.frame(&mut surf, &mut app);
        let crossing = collect_texts(&ctx);
        assert!(crossing.iter().any(|t| t == "默认工作模式"));
        assert!(crossing.iter().any(|t| t == "滑入时自动跟随声音"));

        app.settings_tab = SettingsTab::Access;
        ctx.frame(&mut surf, &mut app);
        let access = collect_texts(&ctx);
        assert!(access.iter().any(|t| t == "远控时开启隐私黑屏"));
        assert!(access.iter().any(|t| t == "断开远控后自动锁屏"));

        app.settings_tab = SettingsTab::Diagnostics;
        ctx.frame(&mut surf, &mut app);
        let diag = collect_texts(&ctx);
        assert!(diag.iter().any(|t| t == "Office-Mac"));
        assert!(diag.iter().any(|t| t == "跨网待机 · 按需接通"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn three_state_handoff_demote_privacy_lock_sync_and_switcher_focus_reclaim_work() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, PrivacyCurtainState,
        };

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}

        let mut studio = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("Studio-Win"),
                "工作室 Windows",
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "aa".repeat(32),
            350.0,
            0.0,
            true,
        );
        studio.can_demote_to_physical = true;
        let snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("MacBook-Pro"),
                "MacBook Pro",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1728, 1117, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            )),
            active_focus: "MacBook-Pro".into(),
            personal_joined: true,
            connected_peers: vec![studio],
            ..AppSnapshot::default()
        };
        app.apply_snapshot(snap);

        // 1. Standalone viewer -> `handoff_viewer_to_slide` emits `SyncSlideViewportTarget`.
        app.viewer.target = Some(UiTarget::Peer("Studio-Win".into()));
        app.viewer.active_stream_session_id = Some(404);
        app.viewer.stream_status = crate::remote_viewer::UspStreamStatus::Streaming;
        app.viewer_window_open = true;
        app.handoff_viewer_to_slide();
        let handoff_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(handoff_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SyncSlideViewportTarget {
                device_id,
                monitor_index: 0,
                edge: Some(Edge::Right),
            } if device_id == "Studio-Win"
        )));
        assert!(
            !handoff_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. }))
        );

        // 2. Incoming PrivacyCurtainChanged syncs both curtain_active AND remote_lock_on_disconnect.
        sink.send_event(UiPushEvent::PrivacyCurtainChanged {
            device_id: "Studio-Win".into(),
            is_local: false,
            state: PrivacyCurtainState {
                supported: true,
                curtain_active: true,
                lock_on_disconnect_armed: true,
                locally_dismissed: false,
                error: None,
            },
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(
            app.slide_viewport(0)
                .unwrap()
                .viewer
                .remote_privacy_curtain_active
        );
        assert!(
            app.slide_viewport(0)
                .unwrap()
                .viewer
                .remote_lock_on_disconnect
        );

        sink.send_event(UiPushEvent::PrivacyCurtainChanged {
            device_id: "Studio-Win".into(),
            is_local: false,
            state: PrivacyCurtainState {
                supported: true,
                curtain_active: true,
                lock_on_disconnect_armed: false,
                locally_dismissed: false,
                error: None,
            },
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(
            app.slide_viewport(0)
                .unwrap()
                .viewer
                .remote_privacy_curtain_active
        );
        assert!(
            !app.slide_viewport(0)
                .unwrap()
                .viewer
                .remote_lock_on_disconnect
        );

        // 3. Space Switcher pauses remote keyboard passthrough when opened from slide viewport.
        app.slide_viewport_mut(0).viewer.kb_passthrough_active = true;
        app.slide_viewport_mut(0).viewer.kb_passthrough_target =
            Some(UiTarget::Peer("Studio-Win".into()));
        app.toggle_space_switcher();
        let switcher_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(app.switcher.open);
        assert!(!app.slide_viewport(0).unwrap().viewer.kb_passthrough_active);
        assert!(switcher_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: Some(UiTarget::Peer(id)),
                keyboard_capture: false,
            } if id == "Studio-Win"
        )));
        app.toggle_space_switcher();

        // 4. Lossless demotion from Standalone Viewer back to physical display via HUD/toolbar
        //    preserves the remote lease without emitting SetRemoteWindowControl(None) / FocusLeave.
        app.handoff_slide_to_viewer(0);
        while cmds.try_recv().is_ok() {}
        app.viewer_window_open = true;
        app.viewer.kb_passthrough_active = true;
        app.viewer.kb_passthrough_target = Some(UiTarget::Peer("Studio-Win".into()));
        app.viewer.clear_local_control_tracking_without_focus_leave();
        app.send(UiCommand::DemoteTargetToPhysical {
            device_id: "Studio-Win".to_owned(),
        });
        if let Some(stop_cmd) = app.viewer.stop_stream() {
            app.send(stop_cmd);
        }
        app.viewer_window_open = false;
        app.close_viewer_requested = true;
        let demote_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(demote_cmds.iter().any(|c| matches!(
            c,
            UiCommand::DemoteTargetToPhysical { device_id } if device_id == "Studio-Win"
        )));
        assert!(
            demote_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { session_id: Some(404) }))
        );
        assert!(
            !demote_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl { target: None, .. }
            )),
            "standalone viewer demote must not send FocusLeave: {demote_cmds:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gpu_surface_switcher_thumbnail_refresh_runs_off_ui_thread() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread::ThreadId;
        use unbezel_runtime::{
            FrameSurface, HwResult, NativeSurfaceHandle, PixelFormat, StreamTelemetrySnapshot,
            UspStreamMode,
        };

        #[derive(Debug)]
        struct GuardedThumbSurface {
            ui_thread: ThreadId,
            ui_hits: AtomicUsize,
            bg_hits: AtomicUsize,
        }
        impl FrameSurface for GuardedThumbSurface {
            fn width(&self) -> u32 {
                3840
            }
            fn height(&self) -> u32 {
                2160
            }
            fn pixel_format(&self) -> PixelFormat {
                PixelFormat::Bgra8
            }
            fn native_handle(&self) -> NativeSurfaceHandle {
                NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
                if std::thread::current().id() == self.ui_thread {
                    self.ui_hits.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.bg_hits.fetch_add(1, Ordering::Relaxed);
                }
                dst.fill(0x7F);
                Ok(())
            }
            fn read_rgba_scaled_into(
                &self,
                dst_w: u32,
                dst_h: u32,
                dst: &mut [u8],
            ) -> HwResult<bool> {
                if std::thread::current().id() == self.ui_thread {
                    self.ui_hits.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.bg_hits.fetch_add(1, Ordering::Relaxed);
                }
                let len = (dst_w as usize) * (dst_h as usize) * 4;
                for px in dst[..len].as_chunks_mut::<4>().0 {
                    *px = [0x10, 0x80, 0xC0, 0x00];
                }
                Ok(true)
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let (sink, ev_rx) = UiEventSink::new();
        let (cmd_tx, _cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(cmd_tx, ev_rx, sink.clone());
        let peer = UiTarget::Peer("Mac-Thumb-Test".into());
        let _ = app.viewer.select_target(peer.clone());
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer
            .on_usp_started(request_id, 901, &peer, UspStreamMode::HybridAdaptive);

        let surf = Arc::new(GuardedThumbSurface {
            ui_thread: std::thread::current().id(),
            ui_hits: AtomicUsize::new(0),
            bg_hits: AtomicUsize::new(0),
        });
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(
            crate::backend::UspUiFrame {
                request_id,
                session_id: 901,
                target: peer,
                width: 3840,
                height: 2160,
                logical_width: 1920,
                logical_height: 1080,
                display_index: 0,
                logical_origin_x: 0.0,
                logical_origin_y: 0.0,
                rgba: Arc::from([]),
                gpu_surface: Some(surf.clone()),
                telemetry: StreamTelemetrySnapshot {
                    session_id: 901,
                    fps: 60.0,
                    gpu_zero_copy: true,
                    ..StreamTelemetrySnapshot::default()
                },
            },
        )))
        .unwrap();

        // First drain ingests GPU frame and enqueues background thumbnail with ZERO UI readback.
        let _ = app.drain_backend_events_inner();
        assert_eq!(
            surf.ui_hits.load(Ordering::Relaxed),
            0,
            "UI thread must never read GPU surface synchronously for switcher thumbnails"
        );

        // Subsequent UI ticks collect the finished thumbnail non-blockingly into `app.switcher`.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !app.switcher.thumbnails.contains_key("Mac-Thumb-Test") {
            std::thread::sleep(Duration::from_millis(5));
            let _ = app.drain_backend_events_inner();
        }
        let thumb = app
            .switcher
            .thumbnails
            .get("Mac-Thumb-Test")
            .expect("background thumbnail must land in Space Switcher");
        assert_eq!(thumb.size(), (384, 216));
        assert_eq!(surf.ui_hits.load(Ordering::Relaxed), 0);
        assert_eq!(surf.bg_hits.load(Ordering::Relaxed), 1);
        let _ = app.viewer.stop_stream();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn multi_monitor_concurrent_slide_viewports_routing_focus_audio_and_per_monitor_restore() {
        use std::sync::Arc;
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
        };
        use unbezel_runtime::{
            StreamTelemetrySnapshot, USP_PREWARM_REQUEST_ID, UspStreamMode,
        };

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}

        let make_dev = |id: &str, name: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                name,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let make_usp_frame = |target: UiTarget, req: u64, sid: u64| crate::backend::UspUiFrame {
            request_id: req,
            session_id: sid,
            target,
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0xAA; 4 * 4 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: sid,
                fps: 60.0,
                ..StreamTelemetrySnapshot::default()
            },
        };

        let mut peer_c = crate::state::test_hub_peer(
            make_dev("mac-c", "MacBook C", Platform::MacOs),
            "aa".repeat(32),
            1000.0,
            0.0,
            true,
        );
        peer_c.physical_capable = false;
        peer_c.can_demote_to_physical = false;
        let mut peer_d = crate::state::test_hub_peer(
            make_dev("linux-d", "Linux D", Platform::Linux),
            "bb".repeat(32),
            -500.0,
            0.0,
            true,
        );
        peer_d.physical_capable = false;
        peer_d.can_demote_to_physical = false;

        let mut snap = AppSnapshot {
            local_device: Some(make_dev("win-dual", "Windows Dual", Platform::Windows)),
            local_monitors: vec![
                MonitorRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                MonitorRect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
            slide_audio_follow: true,
            connected_peers: vec![peer_c, peer_d],
            ..AppSnapshot::default()
        };
        app.local_os_monitors = vec![
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            Rect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        app.apply_snapshot(snap.clone());
        while cmds.try_recv().is_ok() {}

        // 1. Enter MacBook C on Monitor 1 (`return_edge_occupied = true`).
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "mac-c".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 1,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 101,
            target: UiTarget::Peer("mac-c".into()),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        app.slide_viewport_mut(1).phase = SlidePhase::Active;
        app.slide_viewport_mut(1).anim_t = 1.0;
        assert!(app.slide_viewport(1).unwrap().return_edge_occupied);
        assert!(app.is_viewing_remote_peer("mac-c"));
        while cmds.try_recv().is_ok() {}

        // 2. While Monitor 1 displays MacBook C, pushing Monitor 0's Left outer edge toward
        //    Linux D MUST show edge glow & prewarm Monitor 0 without affecting Monitor 1!
        sink.send_event(UiPushEvent::EdgeApproach {
            device_id: "linux-d".into(),
            device_name: "Linux D".into(),
            edge: Edge::Left,
            progress: 0.6,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
            needs_connect: false,
            target_asleep: false,
            file_drag: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!((app.edge_glow.progress - 0.6).abs() < 0.001);
        assert_eq!(app.edge_glow.monitor_index, 0);
        assert_eq!(
            app.slide_viewport(1)
                .unwrap()
                .viewer
                .active_stream_session_id,
            Some(101)
        );

        // 3. Enter Linux D on Monitor 0 concurrently -> both viewports run & receive frames in same tick,
        //    and entering Monitor 0 mutes Monitor 1 under `slide_audio_follow`!
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "linux-d".into(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 202,
            target: UiTarget::Peer("linux-d".into()),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(make_usp_frame(
            UiTarget::Peer("mac-c".into()),
            USP_PREWARM_REQUEST_ID,
            101,
        ))))
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(make_usp_frame(
            UiTarget::Peer("linux-d".into()),
            USP_PREWARM_REQUEST_ID,
            202,
        ))))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        app.slide_viewport_mut(0).phase = SlidePhase::Active;
        app.slide_viewport_mut(0).anim_t = 1.0;

        let enter0_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(app.is_viewing_remote_peer("mac-c"));
        assert!(app.is_viewing_remote_peer("linux-d"));
        assert_eq!(app.active_remote_screen_ids().len(), 2);
        assert!(app.slide_viewport(0).unwrap().viewer.last_frame.is_some());
        assert!(app.slide_viewport(1).unwrap().viewer.last_frame.is_some());
        assert!(
            app.slide_viewport(1).unwrap().viewer.audio_muted,
            "entering Monitor 0 must mute Monitor 1 to avoid dual-machine audio mixing"
        );
        assert!(enter0_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetUspAudioMuted {
                session_id: Some(101),
                muted: true
            }
        )));

        // 4. Focusing Monitor 1 releases Monitor 0's keyboard passthrough first, mutes Monitor 0,
        //    and unmutes Monitor 1; unfocused Monitor 0 does NOT steal focus back.
        app.slide_viewport_mut(0).viewer.kb_passthrough_active = true;
        app.slide_viewport_mut(0).viewer.kb_passthrough_target =
            Some(UiTarget::Peer("linux-d".into()));
        assert!(app.prepare_slide_viewport_focus(1, true));
        assert_eq!(app.active_slide_focus_monitor, Some(1));
        assert!(!app.slide_viewport(0).unwrap().viewer.kb_passthrough_active);
        assert!(app.slide_viewport(0).unwrap().viewer.audio_muted);
        assert!(!app.slide_viewport(1).unwrap().viewer.audio_muted);
        let focus1_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(focus1_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetUspAudioMuted {
                session_id: Some(202),
                muted: true
            }
        )));
        assert!(focus1_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetUspAudioMuted {
                session_id: Some(101),
                muted: false
            }
        )));
        // Unfocused Monitor 0 must not emit SetRemoteWindowControl while Monitor 1 holds focus.
        assert!(!app.prepare_slide_viewport_focus(0, false));

        // Manual mute override on Monitor 0 is preserved when focus returns to Monitor 0.
        app.slide_viewport_mut(0).viewer.user_muted_override = true;
        assert!(app.prepare_slide_viewport_focus(0, true));
        assert!(app.slide_viewport(0).unwrap().viewer.audio_muted);
        assert!(app.slide_viewport(1).unwrap().viewer.audio_muted);
        while cmds.try_recv().is_ok() {}

        // Clicking native desktop causes focused Monitor 0 to pause KB passthrough without closing.
        assert!(app.prepare_slide_viewport_focus(0, false));
        assert_eq!(app.active_slide_focus_monitor, None);
        assert_eq!(app.slide_viewport(0).unwrap().phase, SlidePhase::Active);
        assert_eq!(app.slide_viewport(1).unwrap().phase, SlidePhase::Active);

        // 5. Crossing from Monitor 1 (B, showing C) back into Monitor 0 (A) emits
        //    `SlideReturnStripOffered` which opens the 3-second cobalt return strip on A's Right edge,
        //    and exiting Monitor 1 clears the strip while keeping Monitor 0 (Linux D) active!
        sink.send_event(UiPushEvent::SlideReturnStripOffered {
            device_id: "mac-c".into(),
            device_name: "MacBook C".into(),
            source_monitor_index: 1,
            exit_monitor_index: 0,
            exit_edge: Edge::Right,
            anchor_frac: 0.5,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.slide_return_strip.active);
        assert_eq!(app.slide_return_strip.source_monitor_index, 1);
        assert_eq!(app.slide_return_strip.exit_monitor_index, 0);
        assert_eq!(app.slide_return_strip.exit_edge, Edge::Right);

        sink.send_event(UiPushEvent::SlideFocusExited {
            device_id: "mac-c".into(),
            edge: Edge::Right,
            monitor_index: 1,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(!app.slide_return_strip.active);
        assert_eq!(app.slide_viewport(1).unwrap().phase, SlidePhase::SlidingOut);
        assert_eq!(app.slide_viewport(0).unwrap().phase, SlidePhase::Active);

        // 6. Disconnecting Monitor 1's peer slides out ONLY Monitor 1, leaving Monitor 0 untouched.
        app.slide_viewport_mut(1).phase = SlidePhase::Active;
        snap.connected_peers.retain(|p| p.device.id.as_str() != "mac-c");
        app.apply_snapshot(snap);
        assert_eq!(app.slide_viewport(1).unwrap().phase, SlidePhase::SlidingOut);
        assert_eq!(app.slide_viewport(0).unwrap().phase, SlidePhase::Active);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn same_peer_migration_across_monitors_and_handoff_viewer_to_slide_preserve_live_stream() {
        use std::sync::Arc;
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
        };
        use unbezel_runtime::{
            StreamTelemetrySnapshot, USP_PREWARM_REQUEST_ID, UspStreamMode,
        };

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        while cmds.try_recv().is_ok() {}

        let make_dev = |id: &str, name: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                name,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let peer_c = crate::state::test_hub_peer(
            make_dev("mac-c", "MacBook C", Platform::MacOs),
            "aa".repeat(32),
            1000.0,
            0.0,
            true,
        );
        let peer_d = crate::state::test_hub_peer(
            make_dev("linux-d", "Linux D", Platform::Linux),
            "bb".repeat(32),
            -500.0,
            0.0,
            true,
        );
        let snap = AppSnapshot {
            local_device: Some(make_dev("win-dual", "Windows Dual", Platform::Windows)),
            local_monitors: vec![
                MonitorRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                MonitorRect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
            slide_audio_follow: true,
            connected_peers: vec![peer_c, peer_d],
            ..AppSnapshot::default()
        };
        app.local_os_monitors = vec![
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            Rect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        app.apply_snapshot(snap);

        // 1. Mount Peer C on Monitor 1 with live stream session 42 + frame.
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "mac-c".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 1,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 42,
            target: UiTarget::Peer("mac-c".into()),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(
            crate::backend::UspUiFrame {
                request_id: USP_PREWARM_REQUEST_ID,
                session_id: 42,
                target: UiTarget::Peer("mac-c".into()),
                width: 4,
                height: 4,
                logical_width: 4,
                logical_height: 4,
                display_index: 0,
                logical_origin_x: 0.0,
                logical_origin_y: 0.0,
                rgba: Arc::from(vec![0xCC; 4 * 4 * 4]),
                gpu_surface: None,
                telemetry: StreamTelemetrySnapshot {
                    session_id: 42,
                    fps: 60.0,
                    ..StreamTelemetrySnapshot::default()
                },
            },
        )))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        app.slide_viewport_mut(1).phase = SlidePhase::Active;
        app.slide_viewport_mut(1).anim_t = 1.0;
        while cmds.try_recv().is_ok() {}

        // 2. Same-peer migration Monitor 1 -> Monitor 0:
        //    `SlideFocusExited(C, 1)` puts Monitor 1 into `SlidingOut` (still holding sid=42),
        //    immediately followed by `SlideFocusEntered(C, 0)`. Monitor 0 MUST adopt sid=42 and
        //    evict Monitor 1 cleanly WITHOUT ever emitting `StopUspStream(Some(42))`!
        sink.send_event(UiPushEvent::SlideFocusExited {
            device_id: "mac-c".into(),
            edge: Edge::Right,
            monitor_index: 1,
        })
        .unwrap();
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "mac-c".into(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        let migrate_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(
            !migrate_cmds.iter().any(|c| matches!(
                c,
                UiCommand::StopUspStream { .. } | UiCommand::StopUspStreamForPeer { .. }
            )),
            "same-peer migration must adopt sid=42 without stopping it: {migrate_cmds:?}"
        );
        assert!(!app.is_slide_viewport_visible_on(1));
        assert!(app.slide_viewport(1).is_none());
        let vp0 = app.slide_viewport(0).expect("monitor 0 must host mac-c");
        assert!(vp0.is_visible());
        assert_eq!(vp0.viewer.active_stream_session_id, Some(42));
        assert!(vp0.viewer.last_frame.is_some());

        // 3. `handoff_viewer_to_slide` onto Monitor 0 while Monitor 1 holds Linux D with active
        //    keyboard passthrough releases Monitor 1's KB focus FIRST and preserves C's stream.
        app.handoff_slide_to_viewer(0);
        while cmds.try_recv().is_ok() {}
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "linux-d".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 1,
            return_edge_occupied: true,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        app.slide_viewport_mut(1).viewer.kb_passthrough_active = true;
        app.slide_viewport_mut(1).viewer.kb_passthrough_target =
            Some(UiTarget::Peer("linux-d".into()));
        while cmds.try_recv().is_ok() {}

        app.handoff_viewer_to_slide();
        let handoff_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(!app.slide_viewport(1).unwrap().viewer.kb_passthrough_active);
        assert_eq!(app.active_slide_focus_monitor, Some(0));
        assert_eq!(
            app.slide_viewport(0)
                .unwrap()
                .viewer
                .active_stream_session_id,
            Some(42)
        );
        assert!(
            !handoff_cmds.iter().any(|c| matches!(
                c,
                UiCommand::StopUspStream { .. } | UiCommand::StopUspStreamForPeer { .. }
            )),
            "handoff_viewer_to_slide must preserve sid=42: {handoff_cmds:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn host_disconnect_slides_out_active_slide_viewport_clears_frame_and_releases_control() {
        use std::sync::Arc;
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};
        use unbezel_runtime::{
            StreamTelemetrySnapshot, USP_PREWARM_REQUEST_ID, UspStreamMode,
        };

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        let target = UiTarget::Peer("win-host".into());
        app.snap.connected_peers.push(crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("win-host"),
                "Windows Host",
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 27.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "cc".repeat(32),
            1000.0,
            0.0,
            true,
        ));

        // 1. Slide-in streaming session is active on Monitor 0 with a decoded frame and KB capture.
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "win-host".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamStarted {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: 99,
            target: target.clone(),
            width: 0,
            height: 0,
            mode: UspStreamMode::HybridAdaptive,
        })
        .unwrap();
        sink.send_event(UiPushEvent::UspStreamFrame(Box::new(
            crate::backend::UspUiFrame {
                request_id: USP_PREWARM_REQUEST_ID,
                session_id: 99,
                target: target.clone(),
                width: 4,
                height: 4,
                logical_width: 1920,
                logical_height: 1080,
                display_index: 0,
                logical_origin_x: 0.0,
                logical_origin_y: 0.0,
                rgba: Arc::from(vec![0xCC; 4 * 4 * 4]),
                gpu_surface: None,
                telemetry: StreamTelemetrySnapshot {
                    session_id: 99,
                    fps: 60.0,
                    ..StreamTelemetrySnapshot::default()
                },
            },
        )))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        {
            let vp = app.slide_viewport_mut(0);
            vp.phase = SlidePhase::Active;
            vp.anim_t = 1.0;
            vp.viewer.kb_passthrough_active = true;
            vp.viewer.kb_passthrough_target = Some(target.clone());
        }
        app.active_slide_focus_monitor = Some(0);
        while cmds.try_recv().is_ok() {}

        // 2. Host disconnects via UspStreamStopped (`stopped_by_host` formatted reason):
        //    slide viewport MUST immediately slide out, drop its frozen frame, clear focus, and
        //    release remote window control.
        sink.send_event(UiPushEvent::UspStreamStopped {
            request_id: USP_PREWARM_REQUEST_ID,
            session_id: Some(99),
            target: target.clone(),
            reason: Some("对方已主动断开远程控制".into()),
            is_error: true,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        let stop_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        let vp0 = app.slide_viewport(0).expect("slide viewport 0 present");
        assert_eq!(
            vp0.phase,
            SlidePhase::SlidingOut,
            "host disconnect must immediately begin sliding out the active slide viewport"
        );
        assert!(
            vp0.viewer.last_frame.is_none(),
            "host disconnect must immediately drop frozen slide frame"
        );
        assert!(!vp0.viewer.kb_passthrough_active);
        assert_eq!(app.active_slide_focus_monitor, None);
        assert!(
            stop_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl {
                    target: None,
                    keyboard_capture: false,
                }
            )),
            "host disconnect must emit SetRemoteWindowControl(None): {stop_cmds:?}"
        );

        // 3. `UiPushEvent::HostDisconnectedControl` also tears down standalone viewer frame & control
        //    even without a preceding UspStreamStopped (e.g. single-frame mode or ControlBusy first).
        let _ = app.viewer.select_target(target.clone());
        app.viewer.last_frame = Some(remote_viewer::DecodedRemoteFrame::from_bitmap(
            target.clone(),
            cpui::Bitmap::from_rgba(4, 4, vec![0x99; 4 * 4 * 4]).expect("valid rgba bitmap"),
            4,
            4,
            1920,
            1080,
            0,
            0.0,
            0.0,
            64,
            Instant::now(),
        ));
        app.viewer.kb_passthrough_active = true;
        app.viewer.kb_passthrough_target = Some(target.clone());
        while cmds.try_recv().is_ok() {}

        sink.send_event(UiPushEvent::HostDisconnectedControl {
            target,
            reason: "对方已主动断开远程控制".into(),
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();
        let busy_cmds: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(app.viewer.last_frame.is_none());
        assert!(!app.viewer.is_live_control_active());
        assert_eq!(
            app.viewer.last_error.as_deref(),
            Some("对方已主动断开远程控制")
        );
        assert!(
            busy_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl {
                    target: None,
                    keyboard_capture: false,
                }
            )),
            "HostDisconnectedControl must emit SetRemoteWindowControl(None): {busy_cmds:?}"
        );
    }

    #[test]
    fn edge_approach_burst_attempts_recorded_in_slide_enter_log() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let (sink, rx) = UiEventSink::new();
        let (tx, _cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        let local_display = DisplaySpec::from_diagonal_inches(1440, 900, 14.2, 2.0);
        app.snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("mac-local"),
            "MacBook",
            Platform::MacOs,
            DeviceRole::Control,
            local_display,
            DeviceCapabilities::desktop_full(),
        ));
        app.local_os_monitors = vec![Rect::new(0.0, 0.0, 1440.0, 900.0)];

        for &p in &[0.3_f32, 0.0, 0.4, 0.0, 0.5, 0.0] {
            sink.send_event(UiPushEvent::EdgeApproach {
                device_id: "win-peer".into(),
                device_name: "Win Peer".into(),
                edge: Edge::Right,
                progress: p,
                start_ratio: 0.0,
                end_ratio: 1.0,
                monitor_index: 0,
                needs_connect: false,
                target_asleep: false,
                file_drag: false,
            })
            .unwrap();
        }
        let _ = app.drain_backend_events_inner();
        app.edge_glow_reopens_in_burst = 2;
        sink.send_event(UiPushEvent::SlideFocusEntered {
            device_id: "win-peer".into(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            cursor_anchor_frac: None,
            needs_connect: false,
        })
        .unwrap();
        let _ = app.drain_backend_events_inner();

        let &(attempts, _burst_ms, glow_reopens) = app
            .pending_slide_edge_bursts
            .get(&0)
            .expect("cold slide enter must record pending_slide_edge_bursts");
        assert_eq!(attempts, 3);
        assert_eq!(glow_reopens, 2);
        assert_eq!(app.edge_glow_reopens_in_burst, 0);
    }

    #[test]
    fn ipc_open_and_close_remote_viewer_events_apply_stream_options_and_stop_cleanly() {
        use serde_json::json;
        use unbezel_runtime::UspStreamMode;

        let (sink, rx) = UiEventSink::new();
        let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());

        let open_msg = json!({
            "type": "open_remote_viewer",
            "data": {
                "device_id": "qianding",
                "is_local": false,
                "mode": "video",
                "max_width": 2560,
                "display_index": 1,
                "audio": false
            }
        });
        sink.send_event(UiPushEvent::Json(open_msg.to_string()))
            .unwrap();
        let _ = app.drain_backend_events_inner();

        assert!(app.open_viewer_requested);
        assert!(!app.close_viewer_requested);
        assert_eq!(app.viewer.stream_mode, UspStreamMode::UltraLowLatencyVideo);
        assert_eq!(
            app.viewer.resolution_preset,
            StreamResolutionPreset::Qhd2560
        );
        assert_eq!(app.viewer.display_index, 1);
        assert!(!app.viewer.audio_enabled);

        let emitted: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(emitted.iter().any(|c| matches!(
            c,
            UiCommand::StartUspStream {
                target: UiTarget::Peer(id),
                mode: UspStreamMode::UltraLowLatencyVideo,
                max_width: 2560,
                display_index: 1,
                enable_audio: false,
                ..
            } if id == "qianding"
        )));

        // Mark session active, then close via IPC event -> must stop stream and request close.
        app.viewer_window_open = true;
        app.open_viewer_requested = false;
        let close_msg = json!({
            "type": "close_remote_viewer",
            "data": { "device_id": "qianding" }
        });
        sink.send_event(UiPushEvent::Json(close_msg.to_string()))
            .unwrap();
        let _ = app.drain_backend_events_inner();

        assert!(!app.viewer_window_open);
        assert!(app.close_viewer_requested);
        let after_close: Vec<UiCommand> = std::iter::from_fn(|| cmds.try_recv().ok()).collect();
        assert!(after_close.iter().any(|c| matches!(
            c,
            UiCommand::StopUspStream { .. } | UiCommand::StopUspStreamForPeer { .. }
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cross_device_notify_settings_ui_and_hud_event_suppression_work() {
        use crate::backend::{NotifyHudDismissEvent, NotifyHudEvent};
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let (sink, rx) = UiEventSink::new();
        let (tx, _cmds) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink.clone());
        let local = DeviceInfo::new(
            DeviceId::new("MacBook"),
            "MacBook",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let phone = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("Pixel-9"),
                "Pixel-9",
                Platform::Android,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1080, 2400, 6.3, 2.0),
                DeviceCapabilities::desktop_full(),
            ),
            "FP-PIXEL",
            -100.0,
            0.0,
            true,
        );
        app.apply_snapshot(AppSnapshot {
            local_device: Some(local),
            active_focus: "MacBook".to_owned(),
            connected_peers: vec![phone],
            personal_joined: true,
            cross_device_notify_receive: true,
            cross_device_notify_send: false,
            cross_device_notify_sound: true,
            cross_device_notify_muted_apps: vec!["com.noisy.app".to_owned()],
            ..AppSnapshot::default()
        });

        // 1. Verify Settings -> General renders the 「跨设备通知提醒」 card, privacy copy,
        //    toggles, and muted-app controls cleanly at 1180x1100.
        app.active_tab = NavTab::Settings;
        app.settings_tab = SettingsTab::General;
        let mut theme = unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surf = cpui::Offscreen::new(1180.0, 1280.0, 1.0).unwrap();
        ctx.frame(&mut surf, &mut app);
        ctx.frame(&mut surf, &mut app);
        let texts: Vec<String> = ctx
            .accessibility()
            .nodes
            .iter()
            .flat_map(|(_, n)| [n.label(), n.value()])
            .flatten()
            .map(str::to_owned)
            .collect();
        for expected in [
            "跨设备通知提醒",
            "仅同步应用名称与未读提醒，不读取消息正文；仅在我的设备之间生效",
            "接收其他个人设备的通知提醒",
            "向其他个人设备发送本机应用提醒",
            "收到跨设备通知时播放轻微提示音",
            "已静音的应用（1 个）",
            "com.noisy.app",
            "清空静音列表",
            "取消静音",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "Settings -> General missing {expected:?}; got {texts:?}"
            );
        }

        // 2. Muted app notification is suppressed cleanly without requesting HUD open.
        sink.send_event(UiPushEvent::NotifyHud(Box::new(NotifyHudEvent {
            notification_id: "m1".to_owned(),
            peer_id: "Pixel-9".to_owned(),
            peer_name: "Pixel-9".to_owned(),
            peer_is_mobile: true,
            app_id: "com.noisy.app".to_owned(),
            app_name: "Noisy".to_owned(),
            summary: None,
            unread_count: Some(5),
        })))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.notify_hud.is_empty());
        assert!(!app.open_notify_hud_requested);

        // 3. Allowed notification opens HUD and populates card.
        sink.send_event(UiPushEvent::NotifyHud(Box::new(NotifyHudEvent {
            notification_id: "n1".to_owned(),
            peer_id: "Pixel-9".to_owned(),
            peer_name: "Pixel-9".to_owned(),
            peer_is_mobile: true,
            app_id: "com.tencent.mm".to_owned(),
            app_name: "微信".to_owned(),
            summary: None,
            unread_count: Some(2),
        })))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert_eq!(app.notify_hud.items.len(), 1);
        assert!(app.open_notify_hud_requested);

        // 4. Remote dismissal clears card and requests window close.
        app.open_notify_hud_requested = false;
        sink.send_event(UiPushEvent::NotifyHudDismiss(NotifyHudDismissEvent::ById {
            peer_id: "Pixel-9".to_owned(),
            notification_id: "n1".to_owned(),
        }))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.notify_hud.is_empty());
        assert!(app.close_notify_hud_requested);

        // 5. While actively viewing Pixel-9 in remote viewer window, notifications are suppressed.
        app.viewer_window_open = true;
        app.viewer.target = Some(UiTarget::Peer("Pixel-9".to_owned()));
        app.close_notify_hud_requested = false;
        sink.send_event(UiPushEvent::NotifyHud(Box::new(NotifyHudEvent {
            notification_id: "n2".to_owned(),
            peer_id: "Pixel-9".to_owned(),
            peer_name: "Pixel-9".to_owned(),
            peer_is_mobile: true,
            app_id: "com.tencent.mm".to_owned(),
            app_name: "微信".to_owned(),
            summary: None,
            unread_count: Some(3),
        })))
        .unwrap();
        let _ = app.drain_backend_events_inner();
        assert!(app.notify_hud.is_empty());
        assert!(!app.open_notify_hud_requested);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn diagnostics_tab_renders_traffic_summary_and_peer_traffic_within_bounds() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};
        use unbezel_runtime::{PeerUspTrafficStats, UspTrafficBucket, UspTrafficSummary};

        let mut theme = unbezel_theme();
        theme.motion = 0.0;

        for (w, h) in [(1180.0_f32, 780.0_f32), (920.0_f32, 620.0_f32)] {
            let (sink, rx) = UiEventSink::new();
            let (tx, mut cmds) = tokio_mpsc::unbounded_channel();
            let mut app = UnbezelApp::new(tx, rx, sink.clone());
            assert!(matches!(cmds.try_recv(), Ok(UiCommand::Init)));

            let mut win_peer = crate::state::test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new("qianding"),
                    "qianding",
                    Platform::Windows,
                    DeviceRole::Control,
                    DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                "a".repeat(64),
                344.0,
                0.0,
                true,
            );
            win_peer.generation = 1;
            win_peer.rtt_ms = 13.5;
            win_peer.remote_addr = "114.94.161.1:51555".into();
            win_peer.connection_path = unbezel_transport::ConnectionPath::DirectWan;
            let snap = AppSnapshot {
                local_device: Some(DeviceInfo::new(
                    DeviceId::new("MacBook-Pro"),
                    "MacBook Pro",
                    Platform::MacOs,
                    DeviceRole::Control,
                    DisplaySpec::from_diagonal_inches(1728, 1117, 16.0, 2.0),
                    DeviceCapabilities::desktop_full(),
                )),
                personal_joined: true,
                connected_peers: vec![win_peer],
                ..AppSnapshot::default()
            };
            app.apply_snapshot(snap);

            let mut offline_peers: Vec<PeerUspTrafficStats> = (1..=5)
                .map(|idx| PeerUspTrafficStats {
                    peer_id: format!("offline-laptop-{idx}"),
                    totals: UspTrafficBucket {
                        rx_bytes: 6_000_000,
                        tx_bytes: 2_000_000,
                        direct_bytes: 0,
                        relay_bytes: 8_000_000,
                        sessions: 1,
                    },
                })
                .collect();
            let mut peers = vec![PeerUspTrafficStats {
                peer_id: "qianding".to_owned(),
                totals: UspTrafficBucket {
                    rx_bytes: 150_000_000,
                    tx_bytes: 10_000_000,
                    direct_bytes: 160_000_000,
                    relay_bytes: 0,
                    sessions: 4,
                },
            }];
            peers.append(&mut offline_peers);
            let summary = RuntimeTrafficSnapshot {
                usp: UspTrafficSummary {
                    total: UspTrafficBucket {
                        rx_bytes: 180_000_000,
                        tx_bytes: 20_000_000,
                        direct_bytes: 160_000_000,
                        relay_bytes: 40_000_000,
                        sessions: 9,
                    },
                    peers,
                    overflow: UspTrafficBucket::default(),
                },
                bulk_bytes_rx: 53_890,
                bulk_bytes_tx: 5_908_590,
            };
            sink.send_event(UiPushEvent::Json(
                serde_json::json!({
                    "type": "traffic_summary",
                    "data": summary,
                })
                .to_string(),
            ))
            .unwrap();
            let _ = app.drain_backend_events_inner();
            assert_eq!(app.traffic_summary.usp.total.sessions, 9);
            assert_eq!(app.viewer.traffic_summary.usp.total.sessions, 9);

            app.active_tab = NavTab::Settings;
            app.settings_tab = SettingsTab::Diagnostics;
            let mut ctx = cpui::Context::new(theme);
            let mut surf = cpui::Offscreen::new(w, h, 1.0).unwrap();
            ctx.frame(&mut surf, &mut app);
            ctx.frame(&mut surf, &mut app);

            let nodes = ctx.accessibility().nodes;
            let labels: Vec<String> = nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect();
            assert!(
                labels.iter().any(|l| l == "本次运行流量统计"),
                "missing traffic card header at {w}x{h}: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l == "直连占比 80%"),
                "missing direct ratio badge at {w}x{h}: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l.starts_with("流量 ")),
                "missing inline peer traffic badge at {w}x{h}: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l.starts_with("总计 ")),
                "missing lifetime total line at {w}x{h}: {labels:?}"
            );
            assert!(
                labels
                    .iter()
                    .any(|l| l.starts_with("远控画面 ") && l.contains("文件/剪贴板")),
                "missing USP + bulk breakdown line at {w}x{h}: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l == "已断开设备累计流量（5 台）"),
                "missing expandable offline peer traffic section at {w}x{h}: {labels:?}"
            );

            // Expand the offline traffic collapsible and verify all 5 offline peers are shown.
            let toggle_rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some("已断开设备累计流量（5 台）"))
                .and_then(|(_, n)| n.bounds())
                .expect("offline traffic collapsible toggle bounds");
            let pt = (
                f64::midpoint(toggle_rect.x0, toggle_rect.x1) as f32,
                f64::midpoint(toggle_rect.y0, toggle_rect.y1) as f32,
            );
            for down in [false, true, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(&mut surf, &mut app);
            }
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.frame(&mut surf, &mut app);
            let expanded_labels: Vec<String> = ctx
                .accessibility()
                .nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect();
            for idx in 1..=5 {
                let name = format!("offline-laptop-{idx}");
                assert!(
                    expanded_labels.iter().any(|l| l == &name),
                    "expected expanded offline peer {name:?} at {w}x{h}: {expanded_labels:?}"
                );
            }

            for (_, node) in &nodes {
                for text in [node.label(), node.value()].into_iter().flatten() {
                    if (text == "本次运行流量统计"
                        || text == "直连占比 80%"
                        || text.starts_with("总计 ")
                        || text.starts_with("远控画面 "))
                        && let Some(rect) = node.bounds()
                    {
                        assert!(
                            rect.x0 >= 0.0 && rect.x1 <= f64::from(w) + 1.0,
                            "diagnostics traffic node {text:?} overflowed {w}x{h}: {rect:?}"
                        );
                    }
                }
            }
        }
    }
}
