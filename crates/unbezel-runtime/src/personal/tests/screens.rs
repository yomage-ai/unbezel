use super::*;
use crate::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubPeerSnapshot,
    personal::layout::{Layout, Point, Screen},
    split_platform_bundle,
};
use PersonalLink::{Pair, Resume};
use unbezel_core::screens_can_cross;
use unbezel_platform::MockPlatform;
use unbezel_proto::{ControlMessage, DeviceId, Edge};

fn screen(p: &Peer) -> Screen {
    Screen {
        id: p.space.local_screen(),
        size: (100., 80.),
        sideways: false,
    }
}

fn read_layout(space: &PersonalSpace) -> Layout {
    space.state.borrow().layout.clone()
}

async fn wait_layout(space: &PersonalSpace, expected: &Layout) {
    let mut updates = space.state.subscribe();
    timeout(PATIENCE, async {
        while read_layout(space) != *expected {
            updates.changed().await.unwrap();
        }
    })
    .await
    .expect("screen positions did not converge");
}

// Both hubs may sign an initial automatic placement. The winning record
// for the untouched screen can arrive after the first manual move.
async fn settled_layout(a: &PersonalSpace, b: &PersonalSpace, min_clock: u64) -> Layout {
    timeout(PATIENCE, async {
        loop {
            let layout = read_layout(a);
            if layout.clock >= min_clock && layout == read_layout(b) {
                return layout;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("live desks did not agree on their latest positions")
}

fn place(space: &PersonalSpace, screens: &[Screen], target: &Screen, xy: Point) {
    space
        .place_screens(screens.to_vec(), Some((target.id.clone(), xy)))
        .unwrap();
}

fn merge(space: &PersonalSpace, other: &Layout) -> Result<()> {
    space.commit(|s| s.apply_positions(other.positions.values().cloned().collect()))
}

#[tokio::test]
async fn two_networks_edit_different_screens_then_rejoin_without_losing_either_move() {
    let win = Peer::new("windows", Platform::Windows);
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("phone", Platform::Android);
    let pad = Peer::new("tablet", Platform::Ios);
    let (bridge, _) = mac.connect(&win, Pair).await.unwrap();
    let _away = phone.connect(&mac, Pair).await.unwrap();
    win.wait(2).await;
    let _home = win.connect(&pad, Pair).await.unwrap();
    phone.wait(3).await;
    let screens = [screen(&win), screen(&mac), screen(&phone), screen(&pad)];
    mac.space.place_screens(screens.to_vec(), None).unwrap();
    let initial = read_layout(&mac.space);
    wait_layout(&pad.space, &initial).await;
    wait_layout(&phone.space, &initial).await;
    bridge.close("split");
    let away = [screen(&mac), screen(&phone)];
    let home = [screen(&win), screen(&pad)];
    place(&mac.space, &away, &screen(&phone), (0., -260.));
    place(&win.space, &home, &screen(&pad), (320., 0.));
    wait_layout(&phone.space, &read_layout(&mac.space)).await;
    wait_layout(&pad.space, &read_layout(&win.space)).await;
    assert_ne!(read_layout(&phone.space), read_layout(&pad.space));
    let _bridge = mac.connect(&win, Resume).await.unwrap();
    let merged = read_layout(&mac.space);
    for peer in [&win, &mac, &phone, &pad] {
        wait_layout(&peer.space, &merged).await;
        assert_eq!(read_layout(&peer.reload()), merged);
        let view = peer.space.project(&screens);
        let xy = |p: &Peer| view[&screen(p).id].origin;
        assert_eq!(xy(peer), (0., 0.));
        assert_eq!(xy(&phone).1 - xy(&mac).1, -260.);
        assert_eq!(xy(&pad).0 - xy(&win).0, 320.);
    }
}

#[tokio::test]
async fn same_screen_tie_is_deterministic_and_manual_beats_newer_auto() {
    let a = Peer::new("a", Platform::Windows);
    let b = Peer::new("b", Platform::MacOs);
    let c = Peer::new("c", Platform::Android);
    let _ab = a.connect(&b, Pair).await.unwrap();
    let _bc = b.connect(&c, Pair).await.unwrap();
    a.wait(2).await;
    let all = [screen(&a), screen(&b), screen(&c)];
    let old = a.reload();
    a.space.place_screens(all.to_vec(), None).unwrap();
    wait_layout(&b.space, &read_layout(&a.space)).await;
    let left = a.reload();
    let right = b.reload();
    place(&left, &all, &screen(&c), (0., -600.));
    place(&right, &all, &screen(&c), (0., 600.));
    let (first, second) = (read_layout(&left), read_layout(&right));
    let winner = if left.owner > right.owner {
        &first
    } else {
        &second
    };
    merge(&left, &second).unwrap();
    merge(&right, &first).unwrap();
    assert_eq!(&read_layout(&left), winner);
    assert_eq!(&read_layout(&right), winner);
    // A newcomer with a higher logical clock can only propose automatic
    // positions for screens it hasn't seen.
    old.commit(|s| {
        s.layout.clock = 50;
        Ok(())
    })
    .unwrap();
    old.place_screens(all.to_vec(), None).unwrap();
    let view = read_layout(&left).positions[&screen(&c).id].clone();
    merge(&left, &read_layout(&old)).unwrap();
    assert_eq!(read_layout(&left).positions[&screen(&c).id], view);
    let max = read_layout(&old).clock;
    place(&left, &all, &screen(&c), (320., 0.));
    assert_eq!(read_layout(&left).clock, max + 1);
    let revision = left.layout_revision();
    merge(&left, &read_layout(&left)).unwrap();
    assert_eq!(left.layout_revision(), revision);
}

#[tokio::test]
async fn conflict_keeps_both_records_and_stops_only_the_loser_until_confirmed() {
    let a = Peer::new("a", Platform::Windows);
    let b = Peer::new("b", Platform::MacOs);
    let c = Peer::new("c", Platform::Android);
    let _ab = a.connect(&b, Pair).await.unwrap();
    let _bc = b.connect(&c, Pair).await.unwrap();
    a.wait(2).await;
    let (a_id, b_id, c_id) = (screen(&a), screen(&b), screen(&c));
    let all = [a_id.clone(), b_id.clone(), c_id.clone()];
    let space = a.reload();
    space.place_screens(all.to_vec(), None).unwrap();
    place(&space, &all, &b_id, (0., -240.));
    let without_b = [a_id.clone(), c_id.clone()];
    place(&space, &without_b, &c_id, (0., -240.));
    let before = read_layout(&space);
    let merged = space.project(&all);
    assert!(merged[&b_id.id].blocked);
    assert!(!merged[&c_id.id].blocked);
    assert_eq!(merged[&b_id.id].origin, merged[&c_id.id].origin);
    assert!(!space.project(&[a_id.clone(), b_id.clone()])[&b_id.id].blocked);
    assert_eq!(before, read_layout(&space));
    assert!(
        space
            .place_screens(all.to_vec(), Some((b_id.id.clone(), (1., -240.))))
            .is_err()
    );
    assert_eq!(before, read_layout(&space));
    place(&space, &all, &b_id, (100., 0.));
    assert!(space.project(&all).values().all(|p| !p.blocked));
}

#[tokio::test]
async fn position_signatures_admission_and_display_ids_are_independent() {
    let a = Peer::new("a", Platform::Windows);
    let b = Peer::new("b", Platform::MacOs);
    let _ab = a.connect(&b, Pair).await.unwrap();
    let mut second = screen(&b);
    second.id.display = 1;
    let screens = [screen(&a), screen(&b), second.clone()];
    let space = a.reload();
    space.place_screens(screens.to_vec(), None).unwrap();
    let first = space.project(&screens)[&screen(&b).id].origin;
    place(&space, &screens, &second, (-500., 0.));
    assert_eq!(space.project(&screens)[&screen(&b).id].origin, first);
    let layout = read_layout(&space);
    let mut forged = serde_json::to_value(&layout.positions[&second.id]).unwrap();
    forged["body"]["counter"] = serde_json::json!(333);
    let bad = serde_json::from_value(forged).unwrap();
    assert!(space.commit(|s| s.apply_positions(vec![bad])).is_err());
    assert_eq!(read_layout(&space), layout);
    space.remove(&b.space.owner).unwrap();
    merge(&space, &layout).unwrap();
    assert!(!read_layout(&space).positions.contains_key(&second.id));
    assert!(read_layout(&space).positions.contains_key(&screen(&a).id));
    space.leave().unwrap();
    assert!(read_layout(&space).positions.is_empty());
}

fn hub(peer: &Peer) -> (MockPlatform, DeskHubHandle) {
    let (mock, bundle) = MockPlatform::create();
    let (services, rx) = split_platform_bundle(bundle).unwrap();
    let mut cfg = HubConfig::new(Edge::Right, peer.dir.path().to_owned());
    cfg.personal_space = Some(peer.space.clone());
    cfg.heartbeat_interval = Duration::from_millis(20);
    (
        mock,
        DeskHubRuntime::spawn(peer.info.clone(), services, rx, cfg).unwrap(),
    )
}

async fn visible(
    hub: &DeskHubHandle,
    matches: impl Fn(&HubPeerSnapshot) -> bool,
) -> HubPeerSnapshot {
    timeout(PATIENCE, async {
        loop {
            let peers = hub.client().list_peers().await.unwrap();
            if let Some(p) = peers.into_iter().find(|p| !p.layout_conflict && matches(p)) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

fn add(hub: &DeskHubHandle, session: PeerSession) {
    hub.send(HubCommand::AddPeer {
        session,
        preferred_edge: None,
        origin_mm: Some((9100., 9100.)),
    })
    .unwrap();
}

#[tokio::test]
async fn live_desks_use_opposite_frames_and_reject_stale_drag_commands() {
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let (_a, desktop) = hub(&mac);
    let (_b, mobile) = hub(&phone);
    let (a, b) = mac.connect(&phone, Pair).await.unwrap();
    add(&desktop, a);
    add(&mobile, b);
    let initial = visible(&desktop, |_| true).await;
    assert!(initial.origin_x_mm.abs() < 500.);
    let id = phone.info.id.clone();
    let send = |generation, x, y| {
        desktop
            .send(HubCommand::IfCurrent {
                device: id.clone(),
                generation,
                command: Box::new(HubCommand::UpdateDevicePosition {
                    device_id: id.clone(),
                    origin_x_mm: x,
                    origin_y_mm: y,
                }),
            })
            .unwrap();
    };
    let h = phone.info.display.physical_height_mm;
    send(initial.generation, 0., -h);
    let above = visible(&mobile, |p| (p.origin_y_mm - h).abs() < 0.01).await;
    assert_eq!(above.origin_x_mm, 0.);
    let w = mac.info.display.physical_width_mm;
    send(initial.generation + 1, 610., 0.);
    send(initial.generation, w, 0.);
    visible(&mobile, |p| (p.origin_x_mm + w).abs() < 0.01).await;
    visible(&desktop, |p| (p.origin_x_mm - w).abs() < 0.01).await;
    let settled = settled_layout(&mac.space, &phone.space, 4).await;
    assert_eq!(settled.clock, 4);
    assert_eq!(read_layout(&phone.reload()), settled);
}

#[tokio::test]
async fn resizing_a_screen_blocks_both_directions_until_a_new_position_is_confirmed() {
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let (_a, desktop) = hub(&mac);
    let (_b, mobile) = hub(&phone);
    let (a, b) = mac.connect(&phone, Pair).await.unwrap();
    add(&desktop, a);
    add(&mobile, b);
    visible(&desktop, |_| true).await;
    let mut display = mac.info.display;
    let place_right = || {
        desktop
            .send(HubCommand::PlacePeerRelative {
                device_id: phone.info.id.clone(),
                edge: Edge::Right,
                alignment: unbezel_core::Alignment::Center,
            })
            .unwrap();
    };
    place_right();
    // The automatic position may already be on the right. Wait for the edit.
    let before = settled_layout(&mac.space, &phone.space, 3).await;
    display.physical_width_mm += 50.;
    desktop.client().update_local_display(display).unwrap();
    for hub in [&desktop, &mobile] {
        timeout(PATIENCE, async {
            while !hub.client().list_peers().await.unwrap()[0].layout_conflict {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("overlapping screens still allow crossing");
    }
    assert_eq!(read_layout(&mac.space), before);
    assert_eq!(read_layout(&phone.space), before);
    place_right();
    let width = display.physical_width_mm;
    visible(&desktop, |p| (p.origin_x_mm - width).abs() < 0.01).await;
    visible(&mobile, |p| (p.origin_x_mm + width).abs() < 0.01).await;
}

#[tokio::test]
async fn offline_rejoin_cannot_reuse_a_removed_screen_or_its_old_edits() {
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new("win", Platform::Windows);
    let (link, _) = mac.connect(&win, Pair).await.unwrap();
    let screens = [screen(&mac), screen(&win)];
    win.space.place_screens(screens.to_vec(), None).unwrap();
    place(&win.space, &screens, &screen(&mac), (200., 0.));
    let old = read_layout(&win.space);
    wait_layout(&mac.space, &old).await;
    link.close("offline");
    let saved = mac.space.project(&screens)[&screen(&mac).id].origin;
    mac.space.remove(&win.space.owner).unwrap();
    assert!(win.connect(&mac, Resume).await.is_err());
    let _back = win.connect(&mac, Pair).await.unwrap();
    merge(&mac.space, &old).unwrap();
    let after = mac.space.project(&screens);
    assert_eq!(after.len(), 1);
    assert_eq!(after[&screen(&mac).id].origin, saved);
    assert!(!after.contains_key(&screen(&win).id));
    mac.space.place_screens(screens.to_vec(), None).unwrap();
    let updated = read_layout(&mac.space);
    merge(&mac.space, &old).unwrap();
    assert_eq!(updated, read_layout(&mac.space));
    wait_layout(&win.space, &updated).await;
}

#[tokio::test]
async fn failed_screen_save_preserves_the_last_position_and_personal_sessions() {
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new("win", Platform::Windows);
    let _pair = mac.connect(&win, Pair).await.unwrap();
    let screens = [screen(&mac), screen(&win)];
    mac.space.place_screens(screens.to_vec(), None).unwrap();
    let initial = read_layout(&mac.space);
    wait_layout(&win.space, &initial).await;
    let path = &mac.space.path;
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
    assert!(
        mac.space
            .place_screens(screens.to_vec(), Some((screen(&win).id, (400., 0.))))
            .is_err()
    );
    assert_eq!(read_layout(&mac.space), initial);
    assert!(mac.space.allows(&win.space.owner));
    std::fs::remove_dir(path).unwrap();
    place(&mac.space, &screens, &screen(&win), (400., 0.));
    wait_layout(&win.space, &read_layout(&mac.space)).await;
    assert_eq!(read_layout(&mac.reload()), read_layout(&win.space));
}

fn sized(p: &Peer, size: Point) -> Screen {
    Screen { size, ..screen(p) }
}

fn turned(s: &Screen) -> Screen {
    Screen {
        size: (s.size.1, s.size.0),
        sideways: !s.sideways,
        ..s.clone()
    }
}

#[tokio::test]
async fn turning_a_phone_keeps_its_edge_and_never_rewrites_the_layout() {
    let pc = Peer::new("pc", Platform::Windows);
    let phone = Peer::new("phone", Platform::Android);
    let _link = pc.connect(&phone, Pair).await.unwrap();
    let space = pc.reload();
    let desk = sized(&pc, (500., 300.));
    let upright = sized(&phone, (70., 150.));
    let sideways = turned(&upright);
    let (before, after) = (
        [desk.clone(), upright.clone()],
        [desk.clone(), sideways.clone()],
    );
    space.place_screens(before.to_vec(), None).unwrap();
    // Stored upright origin, and where the turned screen belongs.
    for (xy, expected) in [
        ((500., 50.), (500., 90.)),
        ((-70., 50.), (-150., 90.)),
        ((200., 300.), (160., 300.)),
        ((200., -150.), (160., -70.)),
        // Held by its tip only, so it slides until it still touches.
        ((500., 290.), (500., 295.)),
    ] {
        place(&space, &before, &upright, xy);
        let layout = read_layout(&space);
        let shown = space.project(&after)[&sideways.id];
        assert_eq!((shown.origin, shown.blocked), (expected, false));
        assert!(screens_can_cross(
            (0., 0.),
            desk.size,
            shown.origin,
            sideways.size
        ));
        assert_eq!(read_layout(&space), layout);
        assert_eq!(space.project(&before)[&upright.id].origin, xy);

        // Seen from the phone, both directions agree on the same seam.
        let from_phone = layout_view(&space, &sideways, &after);
        assert_eq!(from_phone[&desk.id].origin, (-expected.0, -expected.1));
    }
    // Moved while sideways: it stays where it was dropped and still touches upright.
    for xy in [(500., 20.), (-150., 200.), (300., 300.), (-60., -70.)] {
        place(&space, &after, &sideways, xy);
        assert_eq!(space.project(&after)[&sideways.id].origin, xy);
        let back = space.project(&before)[&upright.id].origin;
        assert!(screens_can_cross((0., 0.), desk.size, back, upright.size));
    }
    // Detached screens have no edge to keep.
    place(&space, &before, &upright, (900., 900.));
    assert_eq!(space.project(&after)[&sideways.id].origin, (900., 900.));
}

fn layout_view(
    space: &PersonalSpace,
    local: &Screen,
    screens: &[Screen],
) -> crate::personal::layout::Projection {
    read_layout(space).project(&local.id, screens)
}

#[tokio::test]
async fn turning_a_phone_never_disables_another_screen() {
    let pc = Peer::new("pc", Platform::Windows);
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("phone", Platform::Android);
    let _a = pc.connect(&mac, Pair).await.unwrap();
    let _b = pc.connect(&phone, Pair).await.unwrap();
    pc.wait(2).await;
    let space = pc.reload();
    let (desk, side) = (sized(&pc, (500., 300.)), sized(&mac, (300., 200.)));
    let upright = sized(&phone, (70., 150.));
    let all = [desk.clone(), side.clone(), upright.clone()];
    // Place the computers first. Auto-placement is ordered by random identity
    // and can otherwise put the phone in the side monitor's destination.
    space.place_screens(all[..2].to_vec(), None).unwrap();
    place(&space, &all[..2], &side, (570., 0.));
    // The phone holds the newest record and fits exactly between the two.
    place(&space, &all, &upright, (500., 0.));
    let view = space.project(&[desk, side.clone(), turned(&upright)]);
    assert!(view[&upright.id].blocked);
    assert!(!view[&side.id].blocked);
    assert!(space.project(&all).values().all(|p| !p.blocked));
}

/// Sizes arrive from peers. A sliver must not break the arithmetic.
#[tokio::test]
async fn a_sliver_of_a_screen_can_be_turned() {
    let pc = Peer::new("pc", Platform::Windows);
    let phone = Peer::new("phone", Platform::Android);
    let _link = pc.connect(&phone, Pair).await.unwrap();
    let space = pc.reload();
    let desk = sized(&pc, (0.02, 0.02));
    let upright = sized(&phone, (0.02, 0.03));
    let all = [desk.clone(), upright.clone()];
    space.place_screens(all.to_vec(), None).unwrap();
    assert_eq!(space.project(&[desk, turned(&upright)]).len(), 2);
}

fn landscape(peer: &Peer) -> unbezel_proto::DisplaySpec {
    let d = peer.info.display;
    unbezel_proto::DisplaySpec {
        pixel_width: d.pixel_height,
        pixel_height: d.pixel_width,
        physical_width_mm: d.physical_height_mm,
        physical_height_mm: d.physical_width_mm,
        ..d
    }
}

#[tokio::test]
async fn a_turned_phone_reaches_the_desktop_live_and_after_reconnecting() {
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let (_a, desktop) = hub(&mac);
    let (_b, mobile) = hub(&phone);
    let (a, b) = mac.connect(&phone, Pair).await.unwrap();
    add(&desktop, a);
    add(&mobile, b);
    visible(&desktop, |_| true).await;
    desktop
        .send(HubCommand::PlacePeerRelative {
            device_id: phone.info.id.clone(),
            edge: Edge::Left,
            alignment: unbezel_core::Alignment::Center,
        })
        .unwrap();
    let narrow = phone.info.display.physical_width_mm;
    visible(&desktop, |p| (p.origin_x_mm + narrow).abs() < 0.01).await;
    visible(&mobile, |p| (p.origin_x_mm - narrow).abs() < 0.01).await;

    let wide = landscape(&phone);
    mobile.client().update_local_display(wide).unwrap();
    let width = wide.physical_width_mm;
    let is_wide =
        |p: &HubPeerSnapshot| p.device.display == wide && (p.origin_x_mm + width).abs() < 0.01;
    let live = visible(&desktop, is_wide).await;
    visible(&mobile, |p| (p.origin_x_mm - width).abs() < 0.01).await;

    // The new handshake still announces the size the endpoint was opened with.
    let (a, b) = mac.connect(&phone, Resume).await.unwrap();
    assert_eq!(a.remote_device().display, phone.info.display);
    add(&desktop, a);
    add(&mobile, b);
    let again = visible(&desktop, |p| p.generation != live.generation && is_wide(p)).await;
    assert_eq!(again.origin_y_mm, live.origin_y_mm);
}

#[tokio::test]
async fn a_dark_phone_returns_the_pointer_and_refuses_it_until_it_wakes() {
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let (_a, desktop) = hub(&mac);
    let (_b, mobile) = hub(&phone);
    let (a, b) = mac.connect(&phone, Pair).await.unwrap();
    add(&desktop, a);
    add(&mobile, b);
    visible(&desktop, |_| true).await;
    let focus = || {
        desktop
            .send(HubCommand::FocusDevice {
                target: phone.info.id.clone(),
            })
            .unwrap();
    };
    let focused = async |on: &DeviceId| {
        timeout(PATIENCE, async {
            while desktop
                .client()
                .local_state()
                .await
                .unwrap()
                .focus
                .active_device
                != *on
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pointer is on the wrong screen");
    };
    focus();
    focused(&phone.info.id).await;
    mobile.client().set_screen_active(false).unwrap();
    let dark = visible(&desktop, |p| p.screen_off).await;
    focused(&mac.info.id).await;
    focus();
    // Commands run in order, so this state already includes the refused request.
    let state = desktop.client().local_state().await.unwrap();
    assert_eq!(state.focus.active_device, mac.info.id);

    // A new connection learns about it again.
    let (a, b) = mac.connect(&phone, Resume).await.unwrap();
    add(&desktop, a);
    add(&mobile, b);
    visible(&desktop, |p| {
        p.generation != dark.generation && p.screen_off
    })
    .await;

    mobile.client().set_screen_active(true).unwrap();
    visible(&desktop, |p| !p.screen_off).await;
    focus();
    focused(&phone.info.id).await;
}

#[tokio::test]
async fn screen_state_is_only_sent_to_peers_that_understand_it() {
    let mac = Peer::new_legacy_v3("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let (_b, mobile) = hub(&phone);
    // A desktop released before screen states existed: it never sends the probe.
    let (old, b) = mac.connect(&phone, Pair).await.unwrap();
    add(&mobile, b);
    visible(&mobile, |_| true).await;
    mobile.client().set_screen_active(false).unwrap();
    // Control messages keep their order, so this one closes the window to look at.
    mobile
        .client()
        .update_local_display(landscape(&phone))
        .unwrap();
    let next = async |wanted: fn(&ControlMessage) -> bool| {
        timeout(PATIENCE, async {
            let mut skipped_state = false;
            loop {
                let msg = old.recv_control().await.unwrap().expect("still connected");
                if wanted(&msg) {
                    return skipped_state;
                }
                skipped_state |= matches!(msg, ControlMessage::ScreenActive(_));
            }
        })
        .await
        .unwrap()
    };
    assert!(!next(|m| matches!(m, ControlMessage::DisplayMetricsUpdated(_))).await);
    old.send_control(&ControlMessage::TableSyncRequest {
        circle_id: "__unbezel_cap_screen_v1__".into(),
    })
    .await
    .unwrap();
    next(|m| *m == ControlMessage::ScreenActive(false)).await;
}

#[tokio::test]
async fn monitor_arrangement_syncs_without_resize_and_survives_reconnect() {
    use unbezel_platform::DesktopGeometry;
    use unbezel_proto::MonitorRect;
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new("pc", Platform::Windows);
    let (_a, desktop) = hub(&mac);
    let (_b, other) = hub(&win);
    let mut monitors = vec![
        MonitorRect {
            x: 540,
            y: 0,
            width: 540,
            height: 1920,
        },
        MonitorRect {
            x: 0,
            y: 0,
            width: 540,
            height: 1080,
        },
    ];
    let update = |panels: &[MonitorRect]| {
        desktop
            .send(HubCommand::UpdateDesktop(DesktopGeometry {
                display: mac.info.display,
                monitors: panels.to_vec(),
            }))
            .unwrap();
    };
    update(&monitors);
    let (a, b) = mac.connect(&win, Pair).await.unwrap();
    add(&desktop, a);
    add(&other, b);
    let initial = visible(&other, |p| p.monitors == monitors).await;
    monitors[1].y = 840;
    update(&monitors);
    let changed = visible(&other, |p| p.monitors == monitors).await;
    assert_eq!(changed.generation, initial.generation);
    assert_eq!(changed.device.display, mac.info.display);
    let (a, b) = mac.connect(&win, Resume).await.unwrap();
    add(&desktop, a);
    add(&other, b);
    visible(&other, |p| {
        p.generation != initial.generation && p.monitors == monitors
    })
    .await;
    update(&[]);
    visible(&other, |p| p.monitors.is_empty()).await;
}

#[tokio::test]
async fn monitor_details_wait_for_the_remote_capability() {
    use unbezel_platform::DesktopGeometry;
    use unbezel_platform::InputInjector;
    use unbezel_proto::MonitorRect;
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new_legacy_v3("pc", Platform::Windows);
    let (mock, desktop) = hub(&mac);
    let (a, old) = mac.connect(&win, Pair).await.unwrap();
    add(&desktop, a);
    visible(&desktop, |_| true).await;
    let monitors = vec![
        MonitorRect {
            x: 540,
            y: 0,
            width: 540,
            height: 1920,
        },
        MonitorRect {
            x: 0,
            y: 0,
            width: 540,
            height: 1080,
        },
    ];
    desktop
        .send(HubCommand::UpdateDesktop(DesktopGeometry {
            display: mac.info.display,
            monitors: monitors.clone(),
        }))
        .unwrap();
    timeout(PATIENCE, async {
        loop {
            match old.recv_control().await.unwrap().unwrap() {
                ControlMessage::DesktopMonitors(..) => panic!("unknown message sent to old peer"),
                ControlMessage::DisplayMetricsUpdated(_) => break,
                _ => {}
            }
        }
        old.send_control(&ControlMessage::TableSyncRequest {
            circle_id: "__unbezel_cap_monitors_v1__".into(),
        })
        .await
        .unwrap();
        loop {
            if let ControlMessage::DesktopMonitors(display, panels) =
                old.recv_control().await.unwrap().unwrap()
            {
                assert_eq!(display, mac.info.display);
                assert_eq!(panels, monitors);
                break;
            }
        }
    })
    .await
    .unwrap();

    // The left-hand panel occupies negative native points on macOS.
    old.send_control(&ControlMessage::FocusEnter {
        target: mac.info.id.clone(),
        entry_x_px: 100.,
        entry_y_px: 40.,
        generation: 1,
    })
    .await
    .unwrap();
    eventually(|| mock.cursor_position() == (-440., 40.)).await;
}
