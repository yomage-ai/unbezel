use super::*;
use crate::{
    NavTab, UiEventSink, UiTarget,
    state::{AppSnapshot, CircleInfo},
    tokio_mpsc, unbezel_theme,
};
use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceRole, DisplaySpec, Platform};

struct Desk {
    app: UnbezelApp,
    commands: tokio_mpsc::UnboundedReceiver<UiCommand>,
    ctx: cpui::Context,
    surface: cpui::Offscreen,
}

impl Desk {
    fn new() -> Self {
        let (sink, rx) = UiEventSink::new();
        let (tx, mut commands) = tokio_mpsc::unbounded_channel();
        let mut app = UnbezelApp::new(tx, rx, sink);
        assert!(matches!(commands.try_recv(), Ok(UiCommand::Init)));
        let device = |id, platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.),
                DeviceCapabilities::desktop_full(),
            )
        };
        let local = device("Mac", Platform::MacOs);
        let remote = HubPeerSnapshot {
            generation: 0,
            layout_conflict: false,
            device: device("Studio", Platform::Windows),
            fingerprint: "A123".into(),
            origin_x_mm: local.display.physical_width_mm,
            origin_y_mm: 0.,
            rtt_ms: 2.4,
            remote_addr: String::new(),
            connected: true,
        };
        app.active_tab = NavTab::Desk;
        app.apply_snapshot(AppSnapshot {
            local_device: Some(local),
            active_focus: "Mac".into(),
            personal_joined: true,
            personal_devices: vec![unbezel_runtime::personal::PersonalDevice {
                name: "Studio".into(),
                fingerprint: "A123".into(),
                platform: Platform::Windows,
                paused: false,
            }],
            connected_peers: vec![remote],
            ..Default::default()
        });
        app.snap.permissions.accessibility = true;
        app.snap.permissions.screen_recording = true;
        app.snap.permissions.platform_ready = true;
        let mut theme = unbezel_theme();
        theme.motion = 0.;
        Self {
            app,
            commands,
            ctx: cpui::Context::new(theme),
            surface: cpui::Offscreen::new(920., 620., 1.).unwrap(),
        }
    }

    fn assert_position(&mut self, x: f32, y: f32) {
        let UiCommand::UpdateDevicePosition {
            device_id,
            origin_x_mm,
            origin_y_mm,
            ..
        } = self.commands.try_recv().unwrap()
        else {
            panic!("expected a layout update")
        };
        assert_eq!(device_id, "Studio");
        assert!((origin_x_mm - x).abs() < 0.001);
        assert!((origin_y_mm - y).abs() < 0.001);
    }

    fn render(&mut self) {
        for _ in 0..3 {
            self.ctx.frame(&mut self.surface, &mut self.app);
        }
    }

    fn center(&self, label: &str) -> (f32, f32) {
        let screen = self.surface.snapshot();
        let b = self
            .ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .unwrap_or_else(|| panic!("missing {label}"));
        assert!(
            b.x0 >= 0.
                && b.y0 >= 0.
                && b.x1 <= f64::from(screen.width)
                && b.y1 <= f64::from(screen.height),
            "{label} clipped at {b:?}"
        );
        (b.x0.midpoint(b.x1) as f32, b.y0.midpoint(b.y1) as f32)
    }

    fn pointer(&mut self, pos: (f32, f32), down: bool) {
        let input = &mut self.ctx.input;
        input.pointer = Some(pos);
        input.pressed = down && !input.down;
        input.released = !down && input.down;
        input.down = down;
        self.ctx.frame(&mut self.surface, &mut self.app);
    }

    fn click(&mut self, pos: (f32, f32)) {
        for down in [false, true, false, false] {
            self.pointer(pos, down);
        }
    }
}

const CANVAS: &str = "屏幕排列，拖动调整位置，双击切换键鼠";

#[test]
fn selection_is_independent_of_focus_and_file_routing() {
    let mut desk = Desk::new();
    desk.render();
    assert!(desk.app.selected_peer_id.is_none());
    let (x, y) = desk.center(CANVAS);
    let (_, row_y) = desk.center("发文件");
    desk.click((x - 235., row_y - 10.));
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Studio"));
    assert_eq!(desk.app.snap.active_focus, "Mac");
    desk.click((x - 70., y));
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Mac"));
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("发文件"));
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Mac"));
    assert_eq!(desk.app.active_tab, NavTab::Desk);
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::PickAndSendFiles {recipient})
        if recipient.id == "Studio" && recipient.fingerprint == "A123")
    );
}

#[test]
fn canvas_focus_and_emergency_return_are_explicit() {
    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.click((x + 70., y));
    assert!(desk.commands.try_recv().is_err());
    desk.click((x + 70., y));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::FocusDevice { device_id }) if device_id == "Studio")
    );
    desk.app.snap.active_focus = "Studio".into();
    desk.render();
    desk.click(desk.center("收回键鼠   Esc × 2"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::EmergencyEscape)
    ));
}

#[test]
fn detached_screen_can_return_to_a_fractional_edge() {
    let mut desk = Desk::new();
    let peer = &mut desk.app.snap.connected_peers[0];
    let edge = peer.origin_x_mm;
    peer.origin_x_mm += 76.;
    desk.render();
    desk.click(desk.center("贴到本机右侧"));
    desk.assert_position(edge, 0.);
}

#[test]
fn overlapping_screen_waits_for_confirmation_and_stale_drags_are_discarded() {
    for (w, h) in [(920., 620.), (1180., 780.)] {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(w, h, 1.).unwrap();
        let peer = &mut desk.app.snap.connected_peers[0];
        let width = peer.origin_x_mm;
        peer.layout_conflict = true;
        peer.origin_x_mm = width - 36.;
        desk.render();
        desk.center("Studio 位置重叠，鼠标暂时无法滑入");
        assert!(desk.commands.try_recv().is_err());
        desk.click(desk.center("贴到本机右侧"));
        desk.assert_position(width, 0.);
    }

    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.pointer((x + 70., y), true);
    desk.pointer((x + 110., y), true);
    let mut next = desk.app.snap.clone();
    next.connected_peers[0].generation += 1;
    desk.app.apply_snapshot(next);
    desk.pointer((x + 110., y), false);
    assert!(desk.commands.try_recv().is_err());
}

#[test]
fn expired_request_cannot_approve_the_next_peer() {
    let mut desk = Desk::new();
    let snap = &mut desk.app.snap;
    snap.pending_inbound.push(PendingInboundInfo {
        device_id: "工作室电脑".repeat(12),
        pending_id: "first".into(),
        ..Default::default()
    });
    desk.render();
    desk.click(desk.center("查看请求"));
    desk.render();
    assert_eq!(desk.app.inbound_review.as_ref().unwrap().id, "first");
    desk.app.snap.pending_inbound[0].pending_id = "second".into();
    desk.render();
    assert!(desk.app.inbound_review.is_none());
    assert!(desk.commands.try_recv().is_err());
}

#[test]
fn drag_only_starts_on_a_remote_screen_and_snaps_before_commit() {
    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    let remote = (x + 70., y);
    desk.pointer((x - 70., y), true);
    desk.pointer(remote, true);
    desk.pointer((x + 130., y), true);
    desk.pointer((x + 130., y), false);
    assert!(desk.commands.try_recv().is_err());

    // An overlapping placement is only previewed. Releasing it must leave the layout intact.
    desk.pointer(remote, true);
    desk.pointer((x, y), true);
    desk.pointer((x, y), false);
    assert!(desk.commands.try_recv().is_err());

    let width = desk.app.snap.connected_peers[0].origin_x_mm;
    desk.pointer(remote, true);
    desk.pointer((remote.0 + 35., y), true);
    desk.pointer((remote.0 + 6., y + 2.), true);
    assert!(desk.commands.try_recv().is_err());
    desk.pointer((remote.0 + 6., y + 2.), false);
    desk.assert_position(width, 0.);
}

#[test]
fn canvas_menu_remains_open_when_pointer_moves_into_it() {
    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.pointer((x + 70., y), false);
    desk.render();
    let more = desk.center("更多操作");
    assert!(more.1 < y);
    desk.click(more);
    desk.render();
    desk.click(desk.center("移至本机左侧"));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::PlacePeerRelative { device_id, edge, .. }) if device_id == "Studio" && edge == "left")
    );
}

#[test]
fn ignores_legacy_discovery_and_rechecks_the_selected_identity() {
    let mut desk = Desk::new();
    let snap = &mut desk.app.snap;
    snap.connected_peers.clear();
    snap.discovered_peers
        .push(crate::state::DiscoveredPeerInfo {
            id: "影像工作室".repeat(20),
            owner_label: "管理员".repeat(20),
            addr: "192.168.1.20:54467".into(),
            fingerprint: "AABB-CCDD-EEFF-0011".into(),
            platform: "Windows".into(),
            protocol_version: snap.protocol_version,
            ..Default::default()
        });
    desk.render();
    assert!(
        !desk
            .ctx
            .accessibility()
            .nodes
            .iter()
            .any(|(_, n)| n.label() == Some("加入我的设备"))
    );
    desk.app.snap.discovered_peers[0].supports_tables = true;
    desk.render();
    desk.click(desk.center("加入我的设备"));
    desk.render();
    desk.app.snap.discovered_peers[0].fingerprint = "FFFF-EEEE-AAAA".into();
    desk.click(desk.center("确认加入"));
    assert!(desk.commands.try_recv().is_err());
}

#[test]
fn file_drag_previews_and_uses_the_same_target_without_changing_selection() {
    let mut desk = Desk::new();
    desk.app.selected_peer_id = Some("Mac".into());
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.ctx.input.pointer = Some((x + 70., y));
    desk.ctx.input.file_hover = true;
    desk.render();
    desk.center("接收文件");
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("example.txt".into());
    desk.render();
    let UiCommand::SendFiles { recipient, .. } = desk.commands.try_recv().unwrap() else {
        panic!("expected a file transfer")
    };
    assert_eq!(recipient.id, "Studio");
    assert_eq!(recipient.fingerprint, "A123");
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Mac"));
}

#[test]
fn sidebar_update_exposes_manual_check_and_waits_for_confirmation() {
    use unbezel_proto::UpdateStage;
    use unbezel_runtime::personal::updates::{UpdateInfo, Updates};

    let mut desk = Desk::new();
    desk.app.snap.connected_peers.clear();
    desk.app.snap.app_version = "1.0.0".into();
    desk.app.snap.local_update.current_version = "1.0.0".into();
    desk.app.snap.local_update.self_update_supported = true;
    desk.app.snap.local_update.updated_at_ms = 1;
    let refresh = |desk: &mut Desk| {
        let local = UpdateInfo::desktop(&desk.app.snap.local_update, "stable");
        let mut updates = Updates::default();
        updates.add(
            "mac",
            "",
            1,
            "Mac",
            Platform::MacOs,
            true,
            false,
            Some(0),
            Some(&local),
            1,
        );
        desk.app.snap.updates = updates;
        desk.render();
    };

    desk.app.snap.local_update.stage = UpdateStage::Checking;
    refresh(&mut desk);
    desk.center("v1.0.0");
    desk.center("检查中…");

    for stage in [UpdateStage::UpToDate, UpdateStage::Failed] {
        desk.app.snap.local_update.stage = stage;
        refresh(&mut desk);
        desk.center("v1.0.0");
        let check_btn = desk.center("检查更新");
        desk.click(check_btn);
        assert!(matches!(
            desk.commands.try_recv().ok(),
            Some(UiCommand::CheckForUpdates {
                manual: true,
                include_peers: true,
            })
        ));
    }

    desk.app.snap.local_update.stage = UpdateStage::Available;
    desk.app.snap.local_update.available_version = Some("1.1.0".into());
    desk.app.snap.skipped_update_version = Some("1.1.0".into());
    refresh(&mut desk);
    desk.center("v1.0.0");
    desk.center("检查更新");
    assert!(desk.app.snap.sidebar_update().is_none());

    desk.app.snap.local_update.available_version = Some("1.2.0".into());
    refresh(&mut desk);
    let button = desk.center("发现新版本 v1.2.0");
    assert!(button.0 < 210. && button.1 > 550.);
    desk.click(button);
    desk.render();
    let confirm = desk.center("立即更新并重启");
    assert!(desk.commands.try_recv().is_err());
    desk.click(confirm);
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::InstallUpdates(targets))
        if targets.len() == 1 && targets[0].fingerprint == "mac" && targets[0].version == "1.2.0")
    );
}

#[test]
fn sidebar_update_only_tracks_local_device() {
    use unbezel_proto::UpdateStage;
    use unbezel_runtime::personal::updates::{UpdateInfo, Updates};

    // Peer updates or peer installation must not hijack the sidebar footer when local is up to date.
    let mut desk = Desk::new();
    desk.app.snap.connected_peers.clear();
    desk.app.snap.app_version = "1.2.0".into();
    desk.app.snap.local_update.current_version = "1.2.0".into();
    desk.app.snap.local_update.stage = UpdateStage::UpToDate;
    desk.app.snap.local_update.self_update_supported = true;
    desk.app.snap.local_update.updated_at_ms = 1;
    let local = UpdateInfo::desktop(&desk.app.snap.local_update, "stable");
    let peer_available = UpdateInfo {
        current: "1.0.0".into(),
        channel: "stable".into(),
        available: Some("1.2.0".into()),
        stage: UpdateStage::Available,
        installable: true,
        at_ms: 1,
    };
    let peer_downloading = UpdateInfo {
        stage: UpdateStage::Downloading,
        ..peer_available.clone()
    };
    let mut updates = Updates::default();
    updates.add("mac", "", 1, "Mac", Platform::MacOs, true, false, Some(0), Some(&local), 1);
    updates.add("win1", "a", 1, "Win1", Platform::Windows, false, false, Some(2), Some(&peer_available), 1);
    updates.add("win2", "b", 1, "Win2", Platform::Windows, false, false, Some(3), Some(&peer_downloading), 1);
    desk.app.snap.updates = updates;
    desk.render();
    assert!(desk.app.snap.sidebar_update().is_none());
    desk.center("v1.2.0");
    desk.center("检查更新");

    // When both local and peers have updates, the sidebar still shows the local version label.
    desk.app.snap.local_update.stage = UpdateStage::Available;
    desk.app.snap.local_update.available_version = Some("1.3.0".into());
    let local = UpdateInfo::desktop(&desk.app.snap.local_update, "stable");
    let mut updates = Updates::default();
    updates.add("mac", "", 1, "Mac", Platform::MacOs, true, false, Some(0), Some(&local), 1);
    updates.add("win1", "a", 1, "Win1", Platform::Windows, false, false, Some(2), Some(&peer_available), 1);
    desk.app.snap.updates = updates;
    desk.render();
    assert_eq!(desk.app.snap.sidebar_update(), Some("1.3.0"));
    desk.center("发现新版本 v1.3.0");

    // When local is installing, the sidebar shows local installation progress.
    desk.app.snap.local_update.stage = UpdateStage::Downloading;
    desk.app.snap.local_update.downloaded_bytes = 512;
    desk.app.snap.local_update.total_bytes = 1024;
    desk.render();
    desk.center("更新中 · 下载中 50%");
}

#[test]
fn update_dialog_separates_discovery_from_the_confirmed_devices() {
    use unbezel_proto::UpdateStage;
    use unbezel_runtime::personal::updates::UpdateInfo;

    for (w, h) in [(920., 620.), (1180., 780.)] {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(w, h, 1.).unwrap();
        let mut update = UpdateInfo {
            current: "1.0.0".into(),
            channel: "stable".into(),
            available: Some("1.1.0".into()),
            stage: UpdateStage::Available,
            installable: true,
            at_ms: 1,
        };
        let view = &mut desk.app.snap.updates;
        view.add(
            "mac",
            "",
            1,
            "本机",
            Platform::MacOs,
            true,
            false,
            Some(0),
            Some(&update),
            1,
        );
        update.channel = "beta".into();
        update.available = Some("1.5.0-beta.1".into());
        view.add(
            "win",
            "admitted",
            2,
            "Windows",
            Platform::Windows,
            false,
            false,
            Some(19),
            Some(&update),
            1,
        );
        view.add(
            "other",
            "rev",
            3,
            "离线设备",
            Platform::Windows,
            false,
            false,
            None,
            Some(&update),
            1,
        );
        view.add(
            "phone",
            "rev",
            4,
            "手机",
            Platform::Ios,
            false,
            false,
            Some(20),
            None,
            1,
        );
        desk.app.open_update_dialog = true;
        desk.render();
        desk.center("3 台有更新，当前可更新 2 台");
        assert!(desk.commands.try_recv().is_err());
        desk.click(desk.center("更新 2 台设备"));
        assert!(
            matches!(desk.commands.try_recv(), Ok(UiCommand::InstallUpdates(targets))
            if targets.len() == 2 && targets[0].fingerprint == "mac" && targets[1].fingerprint == "win"
                && targets[1].channel == "beta" && targets[1].generation == 19)
        );
    }
}

#[test]
fn no_implicit_recipient_on_other_pages_or_empty_table() {
    let mut desk = Desk::new();
    for tab in [
        NavTab::Table,
        NavTab::Settings,
        NavTab::Share,
        NavTab::Terminal,
    ] {
        desk.app.active_tab = tab;
        desk.render();
        desk.ctx.input.dropped.push("private.txt".into());
        desk.render();
        assert!(desk.commands.try_recv().is_err());
    }
}

#[test]
fn drop_on_phone_pins_its_identity_and_drop_on_blank_requires_choice() {
    let mut desk = Desk::new();
    let mut phone = desk.app.snap.connected_peers[0].clone();
    phone.device.role = DeviceRole::Pocket;
    phone.device.id = DeviceId::new("Phone");
    phone.fingerprint = "B456".into();
    desk.app.snap.connected_peers.push(phone);
    desk.app
        .snap
        .personal_devices
        .push(unbezel_runtime::personal::PersonalDevice {
            name: "Phone".into(),
            fingerprint: "B456".into(),
            platform: Platform::Android,
            paused: false,
        });
    desk.surface = cpui::Offscreen::new(920., 620., 1.).unwrap();
    desk.render();
    let pos = desk.center("Phone");
    desk.ctx.input.pointer = Some(pos);
    desk.ctx.input.file_hover = true;
    desk.render();
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("photo.jpg".into());
    desk.render();
    assert!(
        matches!(desk.commands.try_recv(),Ok(UiCommand::SendFiles {recipient,..})
        if recipient.id=="Phone" && recipient.fingerprint=="B456")
    );
    desk.ctx.input.pointer = Some((400., 26.));
    desk.ctx.input.dropped.push("photo.jpg".into());
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("取消"));
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.ctx.input.dropped.push("picked.txt".into());
    desk.render();
    desk.click(desk.center("发送"));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::SendFiles {ref recipient,ref paths})
        if recipient.id == "Studio" && paths == &["picked.txt"])
    );
}

#[test]
fn changing_recipient_during_drag_never_reroutes_files() {
    let mut desk = Desk::new();
    desk.render();
    desk.ctx.input.pointer = Some(desk.center("发文件"));
    desk.ctx.input.file_hover = true;
    desk.render();
    desk.app.snap.connected_peers[0].fingerprint = "B456".into();
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("private.txt".into());
    desk.render();
    assert!(desk.commands.try_recv().is_err());

    desk.app.active_tab = NavTab::Table;
    desk.app.snap.circles = ["tea:family", "tea:team"]
        .map(|id| CircleInfo {
            circle_id: id.into(),
            name: id.into(),
            ..Default::default()
        })
        .to_vec();
    desk.app.select_table("tea:family");
    desk.ctx.input.file_hover = true;
    desk.render();
    let mut next = desk.app.snap.clone();
    next.circles.remove(0);
    desk.app.apply_snapshot(next);
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("family.txt".into());
    desk.render();
    while let Ok(cmd) = desk.commands.try_recv() {
        assert!(matches!(cmd, UiCommand::SyncTable(_)), "unexpected {cmd:?}");
    }
    desk.ctx.input.dropped.push("team.txt".into());
    desk.render();
    assert!(
        matches!(desk.commands.try_recv(),Ok(UiCommand::PublishTableFiles{circle_id,..}) if circle_id=="tea:team")
    );
}

#[test]
fn table_invitation_does_not_grant_input_or_change_device_mode() {
    let mut desk = Desk::new();
    desk.app
        .snap
        .pending_circle_invites
        .push(crate::state::PendingCircleInviteInfo {
            pending_invite_id: "inv".into(),
            circle_name: "工作资料".repeat(30),
            inviter_device_id: "Studio".into(),
            inviter_owner: "工作室".repeat(40),
            inviter_fingerprint: "AA11-BB22-CC33".into(),
            ..Default::default()
        });
    desk.render();
    desk.center("核对配对码  AA11-BB22-CC33");
    desk.click(desk.center("加入茶几"));
    assert!(
        matches!(desk.commands.try_recv(),Ok(UiCommand::RespondCircleInvite{
        pending_invite_id,accept:true
    }) if pending_invite_id=="inv")
    );
}

#[test]
fn permission_changes_are_explicit_and_secondary_pages_have_a_way_back() {
    let mut desk = Desk::new();
    desk.render();
    desk.app.active_tab = NavTab::Settings;
    desk.app.settings_tab = crate::SettingsTab::Access;
    desk.render();
    assert_eq!(desk.app.settings_tab, crate::SettingsTab::Access);
    desk.click(desk.center("查看画面与截屏"));
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("保存授权"));
    assert!(
        matches!(desk.commands.try_recv(),Ok(UiCommand::SetPermissionPolicy{policy}) if policy.screenshot)
    );
    desk.click(desk.center("终端与 SSH 主机"));
    desk.render();
    assert_eq!(desk.app.active_tab, NavTab::Terminal);
    desk.click(desk.center("设备"));
    assert_eq!(desk.app.active_tab, NavTab::Desk);
    desk.click(desk.center("传输记录"));
    assert_eq!(desk.app.active_tab, NavTab::Share);
}

#[test]
fn losing_the_selected_peer_stops_live_view_and_clears_outgoing_drafts() {
    let mut desk = Desk::new();
    let app = &mut desk.app;
    app.viewer.select_target(UiTarget::Peer("Studio".into()));
    app.viewer.refresh_rate = crate::LiveRefreshRate::Fps5;
    app.viewer.type_input = "private".into();
    app.exec_target_choice = "Studio".into();
    app.exec_cmd_input = "hostname".into();
    app.clip_target_choice = Some(UiTarget::Peer("Studio".into()));
    app.clip_text_input = "private".into();
    let mut next = app.snap.clone();
    next.connected_peers[0].device.id = DeviceId::new("Other");
    app.apply_snapshot(next);
    app.handle_json_event(r#"{"type":"clipboard_read","data":{"target":{"kind":"peer","device_id":"Studio"},"text":"stale"}}"#);
    assert!(app.viewer.target.is_none() && app.viewer.type_input.is_empty());
    assert_eq!(app.viewer.refresh_rate, crate::LiveRefreshRate::Manual);
    assert!(app.clip_target_choice.is_none() && app.clip_text_input.is_empty());
    assert!(app.exec_target_choice.is_empty() && app.exec_cmd_input.is_empty());
}

#[test]
fn table_actions_stay_with_the_current_table() {
    let mut desk = Desk::new();
    desk.app.active_tab = NavTab::Table;
    desk.app.snap.circles.push(CircleInfo {
        circle_id: "tea:family".into(),
        party: Some("family".into()),
        name: "我家".into(),
        ..Default::default()
    });
    desk.app.select_table("tea:family");
    desk.render();
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::SyncTable(_))
    ));
    desk.click(desk.center("更多操作"));
    desk.render();
    desk.click(desk.center("添加备注"));
    desk.render();
    assert!(desk.app.show_table_note);
    desk.app.table_note_input = "private".into();
    desk.click(desk.center("放文件"));
    assert!(
        matches!(desk.commands.try_recv(),Ok(UiCommand::PickTableFiles { circle_id, note, pick_folder:false }) if circle_id=="tea:family" && note.as_deref()==Some("private"))
    );
    desk.app.select_table("work");
    assert!(desk.app.table_note().is_none() && !desk.app.show_table_note);
}

#[test]
fn table_drop_during_leave_confirmation_does_not_publish() {
    let mut desk = Desk::new();
    desk.app.active_tab = NavTab::Table;
    desk.app.snap.circles.push(CircleInfo {
        circle_id: "home".into(),
        name: "我家".into(),
        ..Default::default()
    });
    desk.app.select_table("home");
    desk.app.show_table_members = true;
    desk.render();
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::SyncTable(_))
    ));
    desk.click(desk.center("退出"));
    desk.render();
    desk.ctx.input.dropped.push("private.txt".into());
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("取消"));
    desk.render();
    desk.ctx.input.dropped.push("public.txt".into());
    desk.render();
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::PublishTableFiles { ref paths, .. }) if paths == &["public.txt"])
    );
}

#[test]
fn personal_pair_is_explicit_for_both_devices() {
    let mut desk = Desk::new();
    desk.app.snap.connected_peers.clear();
    let snap = &mut desk.app.snap;
    snap.discovered_peers
        .push(crate::state::DiscoveredPeerInfo {
            id: "个人设备".repeat(25),
            protocol_version: snap.protocol_version,
            addr: "192.168.1.20:54467".into(),
            fingerprint: "AABB-CCDD-EEFF".into(),
            platform: "Windows".into(),
            supports_tables: true,
            ..Default::default()
        });
    desk.render();
    desk.click(desk.center("加入我的设备"));
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("确认加入"));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::JoinPersonal { code, .. }) if code == "AABB-CCDD-EEFF")
    );

    let mut desk = Desk::new();
    desk.app.snap.pending_inbound.push(PendingInboundInfo {
        device_id: "工作室".repeat(20),
        pending_id: "signed".into(),
        ..Default::default()
    });
    desk.render();
    desk.click(desk.center("查看请求"));
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("加入我的设备"));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::ApprovePendingInbound {
            pending_id
        }) if pending_id == "signed")
    );
}

#[test]
fn roster_counts_local_and_skips_unrelated_peers_and_resumes_by_identity() {
    let mut desk = Desk::new();
    let snap = &mut desk.app.snap;
    snap.personal_devices.clear();
    let fp = "ab".repeat(32);
    snap.personal_devices
        .push(unbezel_runtime::personal::PersonalDevice {
            fingerprint: fp.clone(),
            name: "同名离线设备".repeat(20),
            platform: Platform::Android,
            paused: true,
        });
    desk.render();
    desk.center("共 2 台，1 台在线");
    desk.center("已暂停");
    desk.click(desk.center("恢复连接"));
    assert!(
        matches!(desk.commands.try_recv(), Ok(UiCommand::PausePersonal {
        fingerprint, paused: false
    }) if fingerprint == fp)
    );
    desk.app.snap.personal_devices[0].paused = false;
    desk.app.snap.connected_peers[0].fingerprint = fp;
    desk.surface = cpui::Offscreen::new(1180., 780., 1.).unwrap();
    desk.render();
    desk.center("共 2 台，2 台在线");
    desk.click(desk.center("移除设备"));
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("取消"));
    assert!(desk.commands.try_recv().is_err());
}
