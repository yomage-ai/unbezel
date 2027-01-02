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
    now: std::time::Instant,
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
        let mut remote = crate::state::test_hub_peer(
            device("Studio", Platform::Windows),
            "A123",
            local.display.physical_width_mm,
            0.,
            true,
        );
        remote.rtt_ms = 2.4;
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
            now: std::time::Instant::now(),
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

    fn frame(&mut self) {
        // Advance a deterministic 60 Hz frame clock so cpui's 500 ms double-click window never
        // flakes when software offscreen rasterization stalls on busy CI runners.
        self.now += std::time::Duration::from_millis(16);
        self.ctx.input.time = Some(self.now);
        self.ctx.frame(&mut self.surface, &mut self.app);
    }

    fn render(&mut self) {
        for _ in 0..3 {
            self.frame();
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
        self.frame();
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
    let target = (x + 70., y);
    // Keep the two presses separated by only a single release frame so busy CI runners never
    // exceed cpui's double-click interval across redundant idle frames.
    desk.pointer(target, false);
    desk.pointer(target, true);
    desk.pointer(target, false);
    assert!(desk.commands.try_recv().is_err());
    desk.pointer(target, true);
    desk.pointer(target, false);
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
fn dark_screen_keeps_its_place_and_double_click_triggers_remote_wake() {
    for (w, h) in [(920., 620.), (1180., 780.)] {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(w, h, 1.).unwrap();
        desk.render();
        desk.center("切换键鼠到 Studio");
        desk.app.snap.connected_peers[0].screen_off = true;
        desk.render();
        desk.center("对方屏幕已息屏，亮屏后即可滑入");
        let missing = |desk: &Desk, text: &str| {
            !desk.ctx.accessibility().nodes.iter().any(|(_, n)| {
                [n.label(), n.value()]
                    .into_iter()
                    .flatten()
                    .any(|t| t.contains(text))
            })
        };
        assert!(missing(&desk, "切换键鼠到 Studio"));
        assert!(missing(&desk, "鼠标暂时无法滑入"));
        assert!(!missing(&desk, "已息屏"));

        // Double-clicking an asleep screen dispatches P1 Remote Display Wake immediately
        // instead of blocking with a dead-end warning toast.
        // Keep the two presses separated by only a single release frame so busy CI runners never
        // exceed cpui's double-click interval across redundant idle frames.
        let (x, y) = desk.center(CANVAS);
        let target = (x + 70., y);
        desk.pointer(target, false);
        desk.pointer(target, true);
        desk.pointer(target, false);
        desk.pointer(target, true);
        desk.pointer(target, false);
        desk.render();
        let mut saw_wake = false;
        while let Ok(cmd) = desk.commands.try_recv() {
            if matches!(
                cmd,
                UiCommand::WakeRemoteDisplay { ref device_id, slide_in: true } if device_id == "Studio"
            ) {
                saw_wake = true;
            }
        }
        assert!(saw_wake, "double-clicking asleep screen must emit WakeRemoteDisplay");
        assert_eq!(
            desk.app
                .slide_viewport(0)
                .expect("monitor 0 slide viewport")
                .viewer
                .transition_phase,
            crate::remote_viewer::RemoteTransitionPhase::WakingDisplay
        );

        // It can still be arranged, and the normal way in returns when it wakes.
        desk.center("取消选中");
        desk.app.snap.connected_peers[0].screen_off = false;
        desk.render();
        desk.center("切换键鼠到 Studio");
    }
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
    for (w, h, long_name) in [(920., 620., false), (920., 620., true), (1180., 780., true)] {
        desk.surface = cpui::Offscreen::new(w, h, 1.).unwrap();
        if let Some(local) = desk.app.snap.local_device.as_mut() {
            local.id = DeviceId::new(if long_name {
                "工作室超长主控本机名称".repeat(8)
            } else {
                "Mac".into()
            });
        }
        desk.render();
        let button = desk.center("发现新版本 v1.2.0");
        assert!(
            button.0 > w * 0.5 && button.1 > h - 60.,
            "update button must stay bottom-right at {w}x{h} (long={long_name}): {button:?}"
        );
    }
    let button = desk.center("发现新版本 v1.2.0");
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
    desk.click(desk.center("工作空间"));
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
    desk.center("共 2 台，1 台可达");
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
    desk.center("共 2 台，2 台可达");
    // 「移除设备」 is tucked inside the row 「更多操作」 menu and requires explicit confirmation.
    desk.click(desk.center("更多操作"));
    desk.render();
    desk.click(desk.center("移除设备"));
    desk.render();
    assert!(desk.commands.try_recv().is_err());
    desk.click(desk.center("取消"));
    assert!(desk.commands.try_recv().is_err());
}

#[test]
fn quick_position_dock_moves_and_aligns_selected_screen() {
    let mut desk = Desk::new();
    // Give Studio a larger 27-inch physical display than MacBook so top/center/bottom alignments differ visibly.
    desk.app.snap.connected_peers[0].device.display =
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0);
    let local = desk.app.snap.local_device.as_ref().unwrap().display;
    let studio = desk.app.snap.connected_peers[0].device.display;
    desk.app.snap.connected_peers[0].origin_x_mm = local.physical_width_mm;
    desk.app.snap.connected_peers[0].origin_y_mm =
        local.physical_height_mm - studio.physical_height_mm;
    desk.render();

    // Select Studio -> quick position dock appears in the stage footer.
    let (x, y) = desk.center(CANVAS);
    desk.click((x + 80., y));
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Studio"));

    // Move above Mac (horizontally centered by default).
    desk.click(desk.center("上"));
    let top_center_x = (local.physical_width_mm - studio.physical_width_mm) * 0.5;
    let top_y = -studio.physical_height_mm;
    desk.assert_position(top_center_x, top_y);

    // Apply that snapshot position so the dock switches alignment buttons to horizontal (左对齐 / 居中 / 右对齐).
    desk.app.snap.connected_peers[0].origin_x_mm = top_center_x;
    desk.app.snap.connected_peers[0].origin_y_mm = top_y;
    desk.render();
    desk.click(desk.center("左对齐"));
    desk.assert_position(0., top_y);

    // Move to left side (bottom-aligned by default) and then switch to top-aligned.
    desk.click(desk.center("左"));
    let left_x = -studio.physical_width_mm;
    let bottom_y = local.physical_height_mm - studio.physical_height_mm;
    desk.assert_position(left_x, bottom_y);

    desk.app.snap.connected_peers[0].origin_x_mm = left_x;
    desk.app.snap.connected_peers[0].origin_y_mm = bottom_y;
    desk.render();
    desk.click(desk.center("顶对齐"));
    desk.assert_position(left_x, 0.);

    // Close quick position dock via explicit clear button.
    desk.click(desk.center("取消选中"));
    assert!(desk.app.selected_peer_id.is_none());
}

#[test]
fn seam_midpoint_click_switches_focus_between_touching_screens() {
    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    // Seam switch must be exposed as a real accessible button and not misfire on drag-release.
    let seam_btn = desk.center("切换键鼠到 Studio");

    // Press on local screen / empty canvas, move onto the seam button, and release -> must NOT switch focus.
    desk.pointer((x - 70., y), true);
    desk.pointer(seam_btn, true);
    desk.pointer(seam_btn, false);
    assert!(desk.commands.try_recv().is_err());

    desk.pointer((x - 240., y), true);
    desk.pointer(seam_btn, true);
    desk.pointer(seam_btn, false);
    assert!(desk.commands.try_recv().is_err());

    // Genuine click on the seam switch button transfers focus.
    desk.click(seam_btn);
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::FocusDevice { device_id }) if device_id == "Studio"
    ));
}

#[test]
fn zoom_controls_adjust_and_reset_stage_scale() {
    let mut desk = Desk::new();
    desk.render();
    desk.center("100%");
    desk.click(desk.center("放大画布"));
    desk.render();
    desk.center("115%");
    desk.click(desk.center("115%"));
    desk.render();
    desk.center("100%");
    desk.click(desk.center("缩小画布"));
    desk.render();
    desk.center("85%");
}

#[test]
fn zoomed_stage_clips_file_drop_targets_to_canvas() {
    let mut desk = Desk::new();
    let width = desk.app.snap.local_device.as_ref().unwrap().display.physical_width_mm;
    let base = desk.app.snap.connected_peers[0].clone();
    // Arrange 4 horizontal screens (Left1, Mac, Studio, Right2) so 145% zoom overflows both canvas edges.
    let mut left1 = base.clone();
    left1.device.id = DeviceId::new("Left1");
    left1.fingerprint = "L111".into();
    left1.origin_x_mm = -width;
    let mut right2 = base;
    right2.device.id = DeviceId::new("Right2");
    right2.fingerprint = "R222".into();
    right2.origin_x_mm = width * 2.0;
    desk.app.snap.connected_peers.push(left1);
    desk.app.snap.connected_peers.push(right2);
    for (name, fp) in [("Left1", "L111"), ("Right2", "R222")] {
        desk.app
            .snap
            .personal_devices
            .push(unbezel_runtime::personal::PersonalDevice {
                name: name.into(),
                fingerprint: fp.into(),
                platform: Platform::Windows,
                paused: false,
            });
    }
    assert_eq!(desk.app.snap.screen_peers().count(), 3);
    desk.render();

    // Zoom to 145% (3 clicks of +15%).
    for _ in 0..3 {
        desk.click(desk.center("放大画布"));
        desk.render();
    }
    desk.center("145%");
    let canvas_bounds = desk
        .ctx
        .accessibility()
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some(CANVAS))
        .and_then(|(_, n)| n.bounds())
        .unwrap();
    let canvas_y = canvas_bounds.y0.midpoint(canvas_bounds.y1) as f32;
    let left_pad_x = (canvas_bounds.x0 as f32 * 0.5).max(4.0);
    let right_pad_x = (canvas_bounds.x1 as f32).midpoint(920.0).min(916.0);

    // Dropping on visually blank left/right page padding outside the canvas must ask to choose a recipient.
    for blank_pt in [(left_pad_x, canvas_y), (right_pad_x, canvas_y)] {
        desk.ctx.input.pointer = Some(blank_pt);
        desk.ctx.input.file_hover = true;
        desk.render();
        desk.ctx.input.file_hover = false;
        desk.ctx.input.dropped.push("overflow.txt".into());
        desk.render();
        assert!(
            desk.commands.try_recv().is_err(),
            "off-canvas blank padding {blank_pt:?} must not silently send files"
        );
        desk.center("选择接收设备");
        desk.click(desk.center("取消"));
        desk.render();
    }
}

#[test]
fn stage_zoom_overlay_blocks_file_drops_to_screen_behind_it() {
    // Dropping over overlaid zoom controls when a remote screen is physically behind them
    // must require recipient selection, while an adjacent uncovered pixel of that same screen DOES send.
    let mut upper_desk = Desk::new();
    let local_spec = upper_desk.app.snap.local_device.as_ref().unwrap().display;
    let base_peer = upper_desk.app.snap.connected_peers[0].clone();
    let mut left_wide = base_peer.clone();
    left_wide.device.id = DeviceId::new("LeftWide");
    left_wide.fingerprint = "LW11".into();
    left_wide.device.display.physical_width_mm = 600.0;
    left_wide.device.display.physical_height_mm = local_spec.physical_height_mm;
    left_wide.origin_x_mm = -600.0;
    left_wide.origin_y_mm = 0.0;
    let mut top_right = base_peer;
    top_right.device.id = DeviceId::new("TopRight");
    top_right.fingerprint = "TR77".into();
    // Wide & tall display at upper-right so at 145% zoom its visible rect sits directly behind the zoom pill.
    top_right.device.display.physical_width_mm = 900.0;
    top_right.device.display.physical_height_mm = 380.0;
    top_right.origin_x_mm = local_spec.physical_width_mm;
    top_right.origin_y_mm = local_spec.physical_height_mm - 380.0;
    upper_desk.app.snap.connected_peers = vec![left_wide, top_right];
    upper_desk.app.snap.personal_devices = vec![
        unbezel_runtime::personal::PersonalDevice {
            name: "LeftWide".into(),
            fingerprint: "LW11".into(),
            platform: Platform::Windows,
            paused: false,
        },
        unbezel_runtime::personal::PersonalDevice {
            name: "TopRight".into(),
            fingerprint: "TR77".into(),
            platform: Platform::Windows,
            paused: false,
        },
    ];
    upper_desk.render();
    for _ in 0..3 {
        upper_desk.click(upper_desk.center("放大画布"));
        upper_desk.render();
    }
    let zoom_pt = upper_desk.center("145%");
    // Drop on the zoom pill covering TopRight -> must NOT silently send; opens recipient dialog.
    upper_desk.ctx.input.pointer = Some(zoom_pt);
    upper_desk.ctx.input.file_hover = true;
    upper_desk.render();
    upper_desk.ctx.input.file_hover = false;
    upper_desk.ctx.input.dropped.push("overlay.txt".into());
    upper_desk.render();
    assert!(upper_desk.commands.try_recv().is_err());
    upper_desk.center("选择接收设备");
    upper_desk.click(upper_desk.center("取消"));
    upper_desk.render();

    // Positive control: adjacent uncovered pixel right below the zoom pill IS part of TopRight and DOES send.
    let uncovered_pt = (zoom_pt.0, zoom_pt.1 + 42.0);
    upper_desk.ctx.input.pointer = Some(uncovered_pt);
    upper_desk.ctx.input.file_hover = true;
    upper_desk.render();
    upper_desk.ctx.input.file_hover = false;
    upper_desk.ctx.input.dropped.push("uncovered.txt".into());
    upper_desk.render();
    assert!(
        matches!(upper_desk.commands.try_recv(), Ok(UiCommand::SendFiles { recipient, .. }) if recipient.id == "TopRight"),
        "uncovered area of TopRight directly below zoom pill should receive dropped file"
    );
}

#[test]
fn open_popups_and_removal_dialogs_block_file_drops_to_underlying_devices() {
    // 1. Visibility dropdown menu opened from bottom footer blocks drops onto devices underneath.
    let mut desk = Desk::new();
    desk.render();
    let row_pt = desk.center("发文件");
    desk.click(desk.center("暂不接收新连接"));
    desk.render();
    desk.center("仅允许已配对设备");
    desk.ctx.input.pointer = Some(row_pt);
    desk.ctx.input.file_hover = true;
    desk.render();
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("secret.txt".into());
    desk.render();
    assert!(
        desk.commands.try_recv().is_err(),
        "open visibility menu must block file drops to devices behind it"
    );

    // 2. Device "更多操作" dropdown menu blocks drops.
    let mut desk = Desk::new();
    desk.render();
    let row_pt = desk.center("发文件");
    desk.click(desk.center("更多操作"));
    desk.render();
    desk.center("暂停连接");
    desk.ctx.input.pointer = Some(row_pt);
    desk.ctx.input.file_hover = true;
    desk.render();
    desk.ctx.input.file_hover = false;
    desk.ctx.input.dropped.push("secret.txt".into());
    desk.render();
    assert!(
        desk.commands.try_recv().is_err(),
        "open device menu must block file drops"
    );

    // 3. "移除设备" confirmation dialog (via row 更多操作) blocks file drops.
    {
        let mut desk = Desk::new();
        desk.render();
        let row_pt = desk.center("发文件");
        desk.click(desk.center("更多操作"));
        desk.render();
        desk.click(desk.center("移除设备"));
        desk.render();
        desk.ctx.input.pointer = Some(row_pt);
        desk.ctx.input.file_hover = true;
        desk.render();
        desk.ctx.input.file_hover = false;
        desk.ctx.input.dropped.push("secret.txt".into());
        desk.render();
        assert!(
            desk.commands.try_recv().is_err(),
            "移除设备 confirmation dialog must block file drops"
        );
    }
    // 4. "退出个人空间" confirmation dialog (in Settings -> General) blocks file drops.
    {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(1180., 1160., 1.).unwrap();
        desk.app.active_tab = NavTab::Settings;
        desk.app.settings_tab = crate::SettingsTab::General;
        desk.render();
        desk.click(desk.center("退出个人空间"));
        desk.render();
        desk.ctx.input.pointer = Some((460.0, 310.0));
        desk.ctx.input.file_hover = true;
        desk.render();
        desk.ctx.input.file_hover = false;
        desk.ctx.input.dropped.push("secret.txt".into());
        desk.render();
        assert!(
            desk.commands.try_recv().is_err(),
            "退出个人空间 confirmation dialog must block file drops"
        );
    }
}

#[test]
fn quick_dock_refuses_move_that_would_disconnect_chained_screen() {
    let mut desk = Desk::new();
    let width = desk.app.snap.local_device.as_ref().unwrap().display.physical_width_mm;
    let mut outer = desk.app.snap.connected_peers[0].clone();
    outer.device.id = DeviceId::new("Outer");
    outer.fingerprint = "O333".into();
    outer.origin_x_mm = width * 2.0;
    desk.app.snap.connected_peers.push(outer);
    desk.app
        .snap
        .personal_devices
        .push(unbezel_runtime::personal::PersonalDevice {
            name: "Outer".into(),
            fingerprint: "O333".into(),
            platform: Platform::Windows,
            paused: false,
        });
    desk.app.selected_peer_id = Some("Studio".into());
    desk.render();

    // Moving middle screen Studio to Left would orphan Outer -> must not emit position update.
    desk.click(desk.center("左"));
    assert!(
        desk.commands.try_recv().is_err(),
        "quick dock must not silently disconnect chained outer screen"
    );
}

#[test]
fn selected_detached_screen_takes_priority_over_unselected_conflict() {
    let mut desk = Desk::new();
    desk.app.snap.connected_peers[0].layout_conflict = true;
    desk.app.snap.connected_peers[0].origin_x_mm -= 40.0;
    let mut detached = desk.app.snap.connected_peers[0].clone();
    detached.device.id = DeviceId::new("Detached");
    detached.fingerprint = "D888".into();
    detached.layout_conflict = false;
    detached.origin_x_mm = 1600.0;
    desk.app.snap.connected_peers.push(detached);
    desk.app
        .snap
        .personal_devices
        .push(unbezel_runtime::personal::PersonalDevice {
            name: "Detached".into(),
            fingerprint: "D888".into(),
            platform: Platform::Windows,
            paused: false,
        });
    desk.app.selected_peer_id = Some("Detached".into());
    desk.render();
    desk.center("Detached 未贴合，鼠标暂时无法滑入");
}

#[test]
fn quick_position_dock_discards_stale_click_across_reconnect() {
    let mut desk = Desk::new();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.click((x + 70., y));
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Studio"));
    let top_btn = desk.center("上");

    // Hold direction button, reconnect Studio under the same ID with a new generation, then release.
    desk.pointer(top_btn, true);
    let mut next = desk.app.snap.clone();
    next.connected_peers[0].generation += 1;
    desk.app.apply_snapshot(next);
    desk.pointer(top_btn, false);
    assert!(
        desk.commands.try_recv().is_err(),
        "reconnection during button press must cancel stale quick-position click"
    );
}

#[test]
fn unrelated_detached_screen_preserves_selected_screen_quick_dock() {
    let mut desk = Desk::new();
    let mut detached = desk.app.snap.connected_peers[0].clone();
    detached.device.id = DeviceId::new("Detached");
    detached.fingerprint = "D999".into();
    detached.origin_x_mm = 1600.0;
    desk.app.snap.connected_peers.push(detached);
    desk.app
        .snap
        .personal_devices
        .push(unbezel_runtime::personal::PersonalDevice {
            name: "Detached".into(),
            fingerprint: "D999".into(),
            platform: Platform::Windows,
            paused: false,
        });
    assert_eq!(desk.app.snap.screen_peers().count(), 2);
    desk.render();

    // Select the reachable Studio peer directly -> quick dock stays available while Detached recovery also surfaces.
    desk.app.selected_peer_id = Some("Studio".into());
    desk.render();
    desk.center("Detached 未贴合，鼠标暂时无法滑入");
    desk.center("左");
    desk.center("右");
    desk.center("上");
    desk.center("下");
    desk.click(desk.center("上"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::UpdateDevicePosition { device_id, .. }) if device_id == "Studio"
    ));
}

#[test]
fn emergency_reclaim_stays_visible_during_external_file_drag() {
    let mut desk = Desk::new();
    desk.app.snap.active_focus = "Studio".into();
    desk.render();
    let (x, y) = desk.center(CANVAS);
    desk.ctx.input.pointer = Some((x + 70., y));
    desk.ctx.input.file_hover = true;
    desk.render();
    let reclaim = desk.center("收回键鼠   Esc × 2");
    // Reclaim must remain clickable right while external file hover is active.
    desk.click(reclaim);
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::EmergencyEscape)
    ));
}

#[test]
fn workspace_capsule_stays_centered_across_header_states() {
    let mut desk = Desk::new();
    desk.surface = cpui::Offscreen::new(1180., 780., 1.).unwrap();
    let capsule_center = |desk: &Desk| {
        let a = desk
            .ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("工作空间"))
            .and_then(|(_, n)| n.bounds())
            .unwrap();
        let b = desk
            .ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("共享茶几"))
            .and_then(|(_, n)| n.bounds())
            .unwrap();
        (a.x0.midpoint(b.x1)) as f32
    };

    desk.render();
    let base_cx = capsule_center(&desk);
    assert!((base_cx - 590.0).abs() <= 4.0, "base_cx={base_cx}");

    // Remote focus active adds reclaim button on the right -> capsule center must not shift.
    desk.app.snap.active_focus = "Studio".into();
    desk.render();
    let focus_cx = capsule_center(&desk);
    assert!(
        (focus_cx - base_cx).abs() <= 1.0,
        "capsule shifted with remote focus: base={base_cx}, focus={focus_cx}"
    );

    // Terminal tab adds back button on the left -> capsule center must not shift.
    desk.app.active_tab = NavTab::Terminal;
    desk.render();
    let term_cx = capsule_center(&desk);
    assert!(
        (term_cx - base_cx).abs() <= 1.0,
        "capsule shifted on terminal tab: base={base_cx}, term={term_cx}"
    );

    // Narrow 920x620 with remote focus active keeps every header control unclipped.
    desk.app.active_tab = NavTab::Desk;
    desk.surface = cpui::Offscreen::new(920., 620., 1.).unwrap();
    desk.render();
    desk.center("工作空间");
    desk.center("共享茶几");
    desk.center("拉入画面");
    desk.center("收回键鼠   Esc × 2");
    desk.center("同桌态");
    desk.center("传输记录");
    desk.center("设置");
}

#[test]
fn monitor_panels_share_one_device_and_leave_the_gap_empty() {
    use unbezel_proto::MonitorRect;
    for (width, height) in [(920., 620.), (1180., 780.)] {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(width, height, 1.).unwrap();
        desk.app.snap.connected_peers[0].monitors = vec![
            MonitorRect { x: 0, y: 0, width: 960, height: 1080 },
            MonitorRect { x: 960, y: 0, width: 960, height: 540 },
        ];
        desk.render();
        let (x, y) = desk.center(CANVAS);
        let scale = ((height * 0.44_f32).clamp(264., 440.) - 116.) / 1.4;
        let right = x + scale * (1920. / 1080.) * 0.75;
        let panel = (right, y - 6. - scale * 0.25);
        let gap = (right, y - 6. + scale * 0.22);
        desk.click(panel);
        assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Studio"));
        desk.click(gap);
        assert!(desk.app.selected_peer_id.is_none());
        assert!(desk.commands.try_recv().is_err());
        desk.ctx.input.pointer = Some(panel);
        desk.ctx.input.file_hover = true;
        desk.render();
        desk.ctx.input.file_hover = false;
        desk.ctx.input.dropped.push("second.txt".into());
        desk.render();
        assert!(matches!(desk.commands.try_recv(), Ok(UiCommand::SendFiles {recipient,..}) if recipient.id == "Studio"));

        desk.ctx.input.pointer = Some(gap);
        desk.ctx.input.file_hover = true;
        desk.render();
        desk.ctx.input.file_hover = false;
        desk.ctx.input.dropped.push("gap.txt".into());
        desk.render();
        assert!(desk.commands.try_recv().is_err());
        desk.click(desk.center("取消"));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn offline_member_wan_states_support_one_click_viewer_retry_and_pause_isolation() {
    use crate::state::WanPeerState;

    let mut desk = Desk::new();
    desk.surface = cpui::Offscreen::new(1180., 860., 1.).unwrap();
    desk.app.snap.connected_peers.clear();
    desk.app.snap.discovered_peers.clear();
    desk.app.snap.personal_devices = vec![
        unbezel_runtime::personal::PersonalDevice {
            name: "HomePC".into(),
            fingerprint: "1111111111111111111111111111111111111111111111111111111111111111".into(),
            platform: Platform::Windows,
            paused: false,
        },
        unbezel_runtime::personal::PersonalDevice {
            name: "OfficeMac".into(),
            fingerprint: "2222222222222222222222222222222222222222222222222222222222222222".into(),
            platform: Platform::MacOs,
            paused: false,
        },
        unbezel_runtime::personal::PersonalDevice {
            name: "StudioBox".into(),
            fingerprint: "3333333333333333333333333333333333333333333333333333333333333333".into(),
            platform: Platform::Linux,
            paused: false,
        },
        unbezel_runtime::personal::PersonalDevice {
            name: "PausedTab".into(),
            fingerprint: "4444444444444444444444444444444444444444444444444444444444444444".into(),
            platform: Platform::Android,
            paused: true,
        },
    ];
    desk.app.snap.wan_peers.insert(
        "1111111111111111111111111111111111111111111111111111111111111111".into(),
        WanPeerState {
            status: "reachable".into(),
            detail: None,
        },
    );
    desk.app.snap.wan_peers.insert(
        "2222222222222222222222222222222222222222222222222222222222222222".into(),
        WanPeerState {
            status: "connecting".into(),
            detail: None,
        },
    );
    desk.app.snap.wan_peers.insert(
        "3333333333333333333333333333333333333333333333333333333333333333".into(),
        WanPeerState {
            status: "failed".into(),
            detail: Some("UDP 路径验证超时".into()),
        },
    );
    // Even if a paused fingerprint were present, UI MUST enforce paused isolation.
    desk.app.snap.wan_peers.insert(
        "4444444444444444444444444444444444444444444444444444444444444444".into(),
        WanPeerState {
            status: "reachable".into(),
            detail: None,
        },
    );
    // Sync reachable WAN peers directly into HubPeerSnapshot (as backend::sync_reachable_peers_to_hub does)
    // so they appear cleanly in the 2D Workspace canvas and unified reachable device list!
    let mut wan_home = crate::state::test_hub_peer(
        DeviceInfo::new(
            DeviceId::new("HomePC"),
            "HomePC",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        ),
        "1111111111111111111111111111111111111111111111111111111111111111",
        344.0,
        0.0,
        false,
    );
    wan_home.reachable = true;
    wan_home.physical_capable = false;
    wan_home.can_demote_to_physical = false;
    desk.app.snap.connected_peers.push(wan_home);
    desk.render();

    // P1 De-cluttered rows & unified reachability:
    // - No manual 「连接」 button, no verbose 「跨网中继在线，按需建立安全会话」 subtitle,
    //   no inline 「可跨网连接」 / 「中继」 / 「P2P」 network badges!
    // - Reachable WAN peer shows unified 「进入画面」 action and never appears in 「附近设备」.
    // - Failed offline peer keeps compact 「重试」 + failure detail; paused member stays isolated.
    let texts: Vec<String> = desk
        .ctx
        .accessibility()
        .nodes
        .iter()
        .flat_map(|(_, n)| [n.label(), n.value()])
        .flatten()
        .map(str::to_owned)
        .collect();
    assert!(texts.iter().any(|l| l == "进入画面"), "texts={texts:?}");
    assert!(
        !texts.iter().any(|l| l == "连接"),
        "manual WAN 「连接」 button must be removed: {texts:?}"
    );
    assert!(
        !texts.iter().any(|l| l == "可跨网连接" || l.contains("跨网中继在线，按需建立安全会话")),
        "verbose WAN badges/subtitles must be removed from main rows: {texts:?}"
    );
    assert!(texts.iter().any(|l| l == "跨网连接失败"), "texts={texts:?}");
    assert!(
        texts.iter().any(|l| l.contains("UDP 路径验证超时")),
        "failure reason missing: {texts:?}"
    );
    assert!(texts.iter().any(|l| l == "已暂停"), "texts={texts:?}");
    assert!(
        !texts.iter().any(|l| l == "手机小窗"),
        "paused Android member must never show WAN connect/viewer button: {texts:?}"
    );
    assert!(
        AppSnapshot::peer_path_tooltip(&desk.app.snap.connected_peers[0])
            .contains("跨网待机 · 按需接通")
    );

    // 1-click 「进入画面」 on dormant WAN peer immediately enters ConnectingWorkspace transition
    // and emits EnterRemoteWorkspace without requiring manual 「连接」!
    desk.click(desk.center("进入画面"));
    assert_eq!(
        desk.app.viewer.transition_phase,
        crate::remote_viewer::RemoteTransitionPhase::ConnectingWorkspace
    );
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::EnterRemoteWorkspace {
            ref device_id,
            fingerprint: Some(ref fp),
            as_window: true,
        }) if device_id == "HomePC" && fp == "1111111111111111111111111111111111111111111111111111111111111111"
    ));

    // 「重试」 on failed offline member sends EnterRemoteWorkspace cleanly.
    desk.click(desk.center("重试"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::EnterRemoteWorkspace {
            ref device_id,
            fingerprint: Some(ref fp),
            as_window: false,
        }) if device_id == "StudioBox" && fp == "3333333333333333333333333333333333333333333333333333333333333333"
    ));

    // Once connected via Relay, main row stays de-cluttered (no inline 「中继」/「P2P」 badge);
    // path + RTT is surfaced via peer_path_tooltip & Settings -> Diagnostics, and WAN defaults to SlideScreen.
    desk.app.snap.connected_peers[0].connected = true;
    desk.app.snap.connected_peers[0].rtt_ms = 42.0;
    desk.app.snap.connected_peers[0].remote_addr = "168.107.59.157:44780".into();
    desk.app.snap.connected_peers[0].connection_path = unbezel_transport::ConnectionPath::Relay {
        udp_addr: "168.107.59.157:44780".parse().unwrap(),
        circuit_id: 7,
    };
    desk.render();
    let conn_texts: Vec<String> = desk
        .ctx
        .accessibility()
        .nodes
        .iter()
        .flat_map(|(_, n)| [n.label(), n.value()])
        .flatten()
        .map(str::to_owned)
        .collect();
    assert!(
        !conn_texts.iter().any(|l| l == "中继" || l == "P2P"),
        "main row must not show inline 中继/P2P network badges: {conn_texts:?}"
    );
    assert!(desk.app.snap.is_slide_screen("HomePC"));
    assert!(
        AppSnapshot::peer_path_tooltip(&desk.app.snap.connected_peers[0])
            .contains("中继转发 · 42 ms")
    );

    // After seamless P2P NAT hole-punching upgrade to DirectWan, tooltip reflects P2P Direct + RTT
    // while retaining SlideScreen default and clean main row.
    desk.app.snap.connected_peers[0].connection_path = unbezel_transport::ConnectionPath::DirectWan;
    desk.app.snap.connected_peers[0].rtt_ms = 18.0;
    desk.render();
    assert!(
        AppSnapshot::peer_path_tooltip(&desk.app.snap.connected_peers[0])
            .contains("P2P 直连 · 18 ms")
    );
    assert!(desk.app.snap.is_slide_screen("HomePC"));
}

#[test]
fn offline_personal_device_keeps_stable_list_order_and_canvas_dock_selection() {
    for (w, h) in [(920., 620.), (1180., 780.)] {
        let mut desk = Desk::new();
        desk.surface = cpui::Offscreen::new(w, h, 1.).unwrap();
        let dev = |id: &str| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let lw = desk
            .app
            .snap
            .local_device
            .as_ref()
            .unwrap()
            .display
            .physical_width_mm;
        let offline_alpha =
            crate::state::test_hub_peer(dev("AlphaPC"), "fp-alpha", -lw, 0.0, false);
        let online_beta = crate::state::test_hub_peer(dev("BetaPC"), "fp-beta", lw, 0.0, true);
        let paused_gamma = unbezel_runtime::personal::PersonalDevice {
            name: "GammaPaused".into(),
            fingerprint: "fp-gamma".into(),
            platform: Platform::Windows,
            paused: true,
        };
        desk.app.apply_snapshot(AppSnapshot {
            local_device: desk.app.snap.local_device.clone(),
            active_focus: "Mac".into(),
            personal_joined: true,
            personal_devices: vec![
                unbezel_runtime::personal::PersonalDevice {
                    name: "AlphaPC".into(),
                    fingerprint: "fp-alpha".into(),
                    platform: Platform::Windows,
                    paused: false,
                },
                unbezel_runtime::personal::PersonalDevice {
                    name: "BetaPC".into(),
                    fingerprint: "fp-beta".into(),
                    platform: Platform::Windows,
                    paused: false,
                },
                paused_gamma,
            ],
            connected_peers: vec![offline_alpha, online_beta],
            ..Default::default()
        });
        desk.render();

        // Stable list order: AlphaPC (offline) stays ABOVE BetaPC (online) rather than jumping
        // to the bottom; GammaPaused remains at the tail.
        let (_, alpha_y) = desk.center("AlphaPC");
        let (_, beta_y) = desk.center("BetaPC");
        assert!(
            alpha_y < beta_y,
            "non-paused offline device must stay in stable order above later online device ({w}x{h}): alpha={alpha_y}, beta={beta_y}"
        );
        // Offline device must NOT trigger an amber detached warning banner.
        let has_detached_warn = desk.ctx.accessibility().nodes.iter().any(|(_, n)| {
            [n.label(), n.value()]
                .into_iter()
                .flatten()
                .any(|t| t.contains("未贴合"))
        });
        assert!(
            !has_detached_warn,
            "offline placeholder must not show 未贴合 warning"
        );

        // Clicking the offline row selects it on the 2D canvas and opens the offline quick dock.
        desk.click(desk.center("AlphaPC"));
        desk.render();
        assert_eq!(desk.app.selected_peer_id.as_deref(), Some("AlphaPC"));
        desk.center("离线 · 上线后自动同步");
        desk.center("取消选中");

        // Quick-docking the selected offline screen to the Top emits UpdateDevicePosition with generation 0.
        desk.click(desk.center("上"));
        let mut saw_move = false;
        while let Ok(cmd) = desk.commands.try_recv() {
            if matches!(
                cmd,
                UiCommand::UpdateDevicePosition {
                    ref device_id,
                    generation: 0,
                    ..
                } if device_id == "AlphaPC"
            ) {
                saw_move = true;
            }
        }
        assert!(
            saw_move,
            "quick-docking offline screen must emit UpdateDevicePosition(gen=0)"
        );
    }
}

#[test]
fn duplicate_name_offline_row_selects_collision_safe_spatial_id() {
    let mut desk = Desk::new();
    let fp1 = "1111111111111111111111111111111111111111111111111111111111111111";
    let fp2 = "2222222222222222222222222222222222222222222222222222222222222222";
    let mut peer1 = crate::state::test_hub_peer(
        DeviceInfo::new(
            DeviceId::new("Studio (1111)"),
            "Studio",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        ),
        fp1,
        344.0,
        0.0,
        false,
    );
    peer1.admission = Some("adm-1".into());
    let mut peer2 = crate::state::test_hub_peer(
        DeviceInfo::new(
            DeviceId::new("Studio (2222)"),
            "Studio",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        ),
        fp2,
        -597.0,
        0.0,
        false,
    );
    peer2.admission = Some("adm-2".into());
    desk.app.apply_snapshot(AppSnapshot {
        local_device: desk.app.snap.local_device.clone(),
        active_focus: "Mac".into(),
        personal_joined: true,
        personal_devices: vec![
            unbezel_runtime::personal::PersonalDevice {
                fingerprint: fp1.into(),
                name: "Studio".into(),
                platform: Platform::MacOs,
                paused: false,
            },
            unbezel_runtime::personal::PersonalDevice {
                fingerprint: fp2.into(),
                name: "Studio".into(),
                platform: Platform::Windows,
                paused: false,
            },
        ],
        connected_peers: vec![peer1, peer2],
        ..Default::default()
    });
    desk.render();

    // Clicking the first "Studio" row must select its collision-safe spatial ID `Studio (1111)`.
    desk.click(desk.center("Studio"));
    desk.render();
    assert_eq!(desk.app.selected_peer_id.as_deref(), Some("Studio (1111)"));
}

#[test]
fn same_relay_discovered_peer_renders_subtle_label_and_pairs_via_confirmation_modal() {
    let mut desk = Desk::new();
    desk.app.snap.connected_peers.clear();
    let fp_hex = "ab".repeat(32);
    let short_code = unbezel_transport::PeerFingerprint::from_hex(&fp_hex)
        .unwrap()
        .short_code();
    let relay_peer = crate::state::DiscoveredPeerInfo {
        id: "Cloud-Workstation".into(),
        name: "Cloud Workstation".into(),
        platform: "windows".into(),
        fingerprint: short_code.clone(),
        addr: String::new(),
        addrs: Vec::new(),
        protocol_version: desk.app.snap.protocol_version,
        supports_tables: false,
        app_version: "0.4.0".into(),
        owner_label: String::new(),
        relay_fingerprint: Some(fp_hex.clone()),
    };
    let table = crate::state::CircleInfo {
        party: Some("host".into()),
        circle_id: "tea:host".into(),
        name: "设计桌".into(),
        ..Default::default()
    };
    assert!(
        !desk.app.snap.can_invite_to_table(&table, &relay_peer),
        "relay-only discovery entry must not appear in LAN shared-table invitations"
    );

    desk.app.snap.discovered_peers = vec![relay_peer];
    desk.render();

    // Renders subtle `同中继可发现` label alongside the standard `加入我的设备` CTA.
    desk.center("Cloud-Workstation");
    desk.center("同中继可发现");
    desk.click(desk.center("加入我的设备"));
    desk.render();
    desk.center("核对设备配对码");
    desk.center("Windows · 同中继可发现");

    // Mutating `relay_fingerprint` while modal is open must fail closed without emitting JoinPersonal.
    desk.app.snap.discovered_peers[0].relay_fingerprint = Some("cd".repeat(32));
    desk.click(desk.center("确认加入"));
    assert!(desk.commands.try_recv().is_err());

    // Restoring consistent identity emits JoinPersonal with empty LAN addr + pinned relay_fingerprint.
    desk.app.snap.discovered_peers[0].relay_fingerprint = Some(fp_hex.clone());
    desk.render();
    desk.click(desk.center("加入我的设备"));
    desk.render();
    desk.click(desk.center("确认加入"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::JoinPersonal {
            ref addr,
            ref code,
            relay_fingerprint: Some(ref rfp),
        }) if addr.is_empty() && code == &short_code && rfp == &fp_hex
    ));
}

#[test]
fn wan_desktop_peer_allows_manual_physical_crossing_toggle_in_desk_mode() {
    let mut desk = Desk::new();
    desk.surface = cpui::Offscreen::new(1180., 820., 1.).unwrap();
    let fp_hex = "11".repeat(32);
    let mut wan_peer = crate::state::test_hub_peer(
        DeviceInfo::new(
            DeviceId::new("DeskHotspotWin"),
            "DeskHotspotWin",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        ),
        fp_hex.clone(),
        344.0,
        0.0,
        true,
    );
    wan_peer.generation = 2;
    wan_peer.physical_capable = true;
    // Even if an incoming snapshot had `can_demote_to_physical = true`, `AppSnapshot` must gate
    // `can_demote_to_physical` on explicit `physical_screen_peers` for WAN peers!
    wan_peer.can_demote_to_physical = true;
    wan_peer.crossing_mode = unbezel_runtime::CrossingMode::SlideScreen;
    wan_peer.configured_crossing_mode = unbezel_runtime::CrossingMode::SlideScreen;
    wan_peer.connection_path = unbezel_transport::ConnectionPath::Relay {
        udp_addr: "168.107.59.157:44780".parse().unwrap(),
        circuit_id: 21,
    };

    desk.app.apply_snapshot(AppSnapshot {
        local_device: desk.app.snap.local_device.clone(),
        active_focus: "Mac".into(),
        personal_joined: true,
        personal_devices: vec![unbezel_runtime::personal::PersonalDevice {
            name: "DeskHotspotWin".into(),
            fingerprint: fp_hex.clone(),
            platform: Platform::Windows,
            paused: false,
        }],
        connected_peers: vec![wan_peer],
        ..Default::default()
    });
    desk.render();

    // Unconfigured WAN desktop peer safely defaults to SlideScreen and NEVER exposes 放回原屏.
    assert!(desk.app.snap.is_slide_screen("DeskHotspotWin"));
    assert!(!desk.app.snap.can_demote_to_physical("DeskHotspotWin"));

    // Select the WAN desktop peer and click 「实体邻屏」 in the quick position dock.
    desk.app.selected_peer_id = Some("DeskHotspotWin".into());
    desk.render();
    while desk.commands.try_recv().is_ok() {}
    desk.click(desk.center("实体邻屏"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::SetPeerSlideMode {
            ref device_id,
            enabled: false,
        }) if device_id == "DeskHotspotWin"
    ));

    // Once `physical_screen_peers` records the override, Desk mode treats it as Physical
    // and allows toggling back to 「滑入本屏」.
    desk.app.snap.physical_screen_peers = vec![fp_hex];
    desk.app.snap.connected_peers[0].crossing_mode = unbezel_runtime::CrossingMode::Physical;
    desk.app.snap.connected_peers[0].configured_crossing_mode =
        unbezel_runtime::CrossingMode::Physical;
    assert!(!desk.app.snap.is_slide_screen("DeskHotspotWin"));
    assert!(desk.app.snap.can_demote_to_physical("DeskHotspotWin"));

    desk.render();
    while desk.commands.try_recv().is_ok() {}
    desk.click(desk.center("滑入本屏"));
    assert!(matches!(
        desk.commands.try_recv(),
        Ok(UiCommand::SetPeerSlideMode {
            ref device_id,
            enabled: true,
        }) if device_id == "DeskHotspotWin"
    ));
}

#[test]
fn relay_settings_workspace_sync_badge_and_remove_dialog_token_rotation_reminder() {
    let mut desk = Desk::new();
    desk.surface = cpui::Offscreen::new(1180., 860., 1.).unwrap();

    // 1. Pre-join state shows `未加入空间 · 配对后自动同步`.
    desk.app.snap.personal_joined = false;
    desk.app.snap.relay.workspace_synced = false;
    desk.app.active_tab = crate::NavTab::Settings;
    desk.app.settings_tab = crate::SettingsTab::Relay;
    desk.render();
    desk.center("工作空间中继节点");
    desk.center("未加入空间 · 配对后自动同步");

    // 2. Joined + synced state shows `已同步至工作空间` and remove-device dialog includes
    //    the self-hosted Bearer Token rotation reminder.
    desk.app.snap.personal_joined = true;
    desk.app.snap.relay.enabled = true;
    desk.app.snap.relay.has_token = true;
    desk.app.snap.relay.workspace_synced = true;
    desk.render();
    desk.center("已同步至工作空间");

    desk.app.pending_remove_personal = Some(("aa".repeat(32), "Lost-Laptop".into()));
    desk.app.open_remove_personal_dialog = true;
    desk.render();
    desk.render();
    let texts: Vec<String> = desk
        .ctx
        .accessibility()
        .nodes
        .iter()
        .flat_map(|(_, n)| [n.label(), n.value()])
        .flatten()
        .map(str::to_owned)
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("Bearer Token")),
        "remove dialog must remind user to rotate self-hosted relay Bearer Token: {texts:?}"
    );
}
