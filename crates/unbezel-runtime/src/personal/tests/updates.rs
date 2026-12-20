use super::super::updates::{Report, UpdateInfo, Updates};
use super::*;
use unbezel_proto::UpdateStage;

const NOW: u64 = 2_000_000_000_000;

fn available(channel: &str, next: &str) -> UpdateInfo {
    UpdateInfo {
        current: "1.0.0".into(),
        channel: channel.into(),
        available: Some(next.into()),
        stage: UpdateStage::Available,
        installable: true,
        at_ms: NOW,
    }
}

async fn wait_report(peer: &Peer, source: &Peer, seq: u64) -> Report {
    let mut updates = peer.space.state.subscribe();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(report) = updates.borrow_and_update().reports.get(&source.space.owner)
                && report.sequence() == seq
            {
                return report.clone();
            }
            updates.changed().await.unwrap();
        }
    })
    .await
    .expect("report did not arrive")
}

#[tokio::test]
async fn reports_cross_a_bridge_preserve_offline_results_and_expire_together() {
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new("win", Platform::Windows);
    let phone = Peer::new("phone", Platform::Android);
    let pad = Peer::new("pad", Platform::Ios);
    let _mw = mac.connect(&win, PersonalLink::Pair).await.unwrap();
    let _wp = win.connect(&phone, PersonalLink::Pair).await.unwrap();
    let _pt = phone.connect(&pad, PersonalLink::Pair).await.unwrap();
    mac.wait(3).await;
    let a = available("stable", "1.1.0");
    let b = available("beta", "4.0.0-beta.2");
    let c = available("stable", "2.0.0");
    let d = UpdateInfo {
        stage: UpdateStage::UpToDate,
        available: None,
        ..a.clone()
    };
    for (peer, info) in [(&mac, &a), (&win, &b), (&phone, &c), (&pad, &d)] {
        peer.space.publish_update(info).unwrap();
        peer.space.publish_update(info).unwrap();
    }
    for p in [&mac, &pad] {
        for source in [&mac, &win, &phone, &pad] {
            wait_report(p, source, 1).await;
        }
    }
    let home = mac.space.updates("mac", Platform::MacOs, &a, NOW, |fp| {
        (fp == win.space.owner).then_some(1)
    });
    let away = pad.space.updates("pad", Platform::Ios, &d, NOW, |fp| {
        (fp == phone.space.owner).then_some(1)
    });
    assert_eq!(home.summary(), "3 台有更新，当前可更新 2 台");
    assert_eq!(away.found, home.found);
    assert_eq!(away.ready, 0);
    assert_eq!(away.devices.len(), 4);
    assert!(away.devices[0].available.is_none());
    assert_eq!(home.targets()[1].channel, "beta");
    assert_eq!(home.targets()[1].version, "4.0.0-beta.2");
    let saved = mac.reload();
    let offline = saved.updates("mac", Platform::MacOs, &a, NOW, |_| None);
    assert_eq!((offline.found, offline.ready), (3, 1));
    let stale = saved.updates("mac", Platform::MacOs, &a, NOW + 86_400_000, |_| Some(1));
    assert_eq!((stale.found, stale.ready), (0, 0));
    assert!(
        stale
            .devices
            .iter()
            .all(|row| row.stage == UpdateStage::Idle && row.current.is_some())
    );
}

#[tokio::test]
async fn confirmation_cannot_expand_or_target_a_new_session_version_or_admission() {
    let mac = Peer::new("mac", Platform::MacOs);
    let win = Peer::new("win", Platform::Windows);
    let other = Peer::new("other", Platform::Windows);
    let (link, _) = mac.connect(&win, PersonalLink::Pair).await.unwrap();
    let _second = mac.connect(&other, PersonalLink::Pair).await.unwrap();
    let a = available("stable", "1.1.0");
    win.space.publish_update(&a).unwrap();
    let first = wait_report(&mac, &win, 1).await;
    let view = |generation| {
        mac.space
            .updates("mac", Platform::MacOs, &a, NOW, |_| Some(generation))
    };
    let original = view(3);
    assert!(
        original
            .devices
            .iter()
            .any(|r| r.current.is_none() && r.stage == UpdateStage::Idle)
    );
    let selected = vec![original.targets()[1].clone()];
    let req = selected[0].request();
    assert!(win.space.accepts_update(&req, NOW));
    assert!(!win.space.accepts_update(&req, NOW + 86_400_000));
    other.space.publish_update(&a).unwrap();
    wait_report(&mac, &other, 1).await;
    assert_eq!(view(3).ready, 3);
    assert_eq!(view(3).confirmed(&selected).count(), 1);
    assert_eq!(view(4).confirmed(&selected).count(), 0);
    mac.space.set_paused(&win.space.owner, true).unwrap();
    assert_eq!(view(3).confirmed(&selected).count(), 0);
    mac.space.set_paused(&win.space.owner, false).unwrap();
    link.close("paused");
    let (back, _) = mac.connect(&win, PersonalLink::Resume).await.unwrap();
    win.space
        .publish_update(&available("beta", "1.2.0"))
        .unwrap();
    wait_report(&mac, &win, 2).await;
    assert!(!win.space.accepts_update(&req, NOW));
    assert_eq!(view(3).confirmed(&selected).count(), 0);
    mac.space
        .commit(|s| s.apply_reports(vec![first.clone()]))
        .unwrap();
    assert_eq!(
        mac.space.state.borrow().reports[&win.space.owner].sequence(),
        2
    );
    let mut altered = serde_json::to_value(&first).unwrap();
    altered["body"]["sequence"] = serde_json::json!(9);
    let forged = serde_json::from_value(altered).unwrap();
    assert!(mac.space.commit(|s| s.apply_reports(vec![forged])).is_err());
    back.close("remove");
    mac.space.remove(&win.space.owner).unwrap();
    assert!(
        !mac.space
            .state
            .borrow()
            .reports
            .contains_key(&win.space.owner)
    );
    let _paired = mac.connect(&win, PersonalLink::Pair).await.unwrap();
    mac.space.commit(|s| s.apply_reports(vec![first])).unwrap();
    assert!(
        !mac.space
            .state
            .borrow()
            .reports
            .contains_key(&win.space.owner)
    );
    win.space.publish_update(&a).unwrap();
    wait_report(&mac, &win, 1).await;
    assert_eq!(view(3).confirmed(&selected).count(), 0);
}

#[test]
fn no_duplicate_or_inferred_updates_and_no_install_on_mobile() {
    let mut view = Updates::default();
    let mut info = available("stable", "1.1.0");
    for fp in ["iphone", "iphone"] {
        view.add(
            fp,
            "a",
            1,
            "同名设备",
            Platform::Ios,
            false,
            false,
            Some(2),
            Some(&info),
            NOW,
        );
    }
    info.current = "2.0.0".into();
    view.add(
        "win",
        "b",
        1,
        "同名设备",
        Platform::Windows,
        false,
        false,
        Some(3),
        Some(&info),
        NOW,
    );
    info.at_ms += 600_000;
    info.current = "1.0.0".into();
    view.add(
        "future",
        "c",
        1,
        "future",
        Platform::Windows,
        false,
        false,
        Some(3),
        Some(&info),
        NOW,
    );
    assert_eq!(view.devices.len(), 3);
    assert_eq!((view.found, view.ready), (1, 0));
}
