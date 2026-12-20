// Exercise the desktop adapter with the same listener and event envelope as the native apps.
use super::*;
use crate::state::AppSnapshot;
use std::{fs, time::Duration};
use tokio::time::timeout;
use unbezel_platform::MockPlatform;
use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::mobile_space::MobileSpace;
use unbezel_transport::{PeerSession, QuicConfig, QuicNode, TrustStore};

fn device(name: &str, platform: Platform) -> DeviceInfo {
    let mobile = matches!(platform, Platform::Android | Platform::Ios);
    DeviceInfo::new(
        name.into(),
        name,
        platform,
        if mobile {
            DeviceRole::Pocket
        } else {
            DeviceRole::Control
        },
        DisplaySpec::from_diagonal_inches(1080, 1920, 7., 1.),
        if mobile {
            DeviceCapabilities::mobile_pocket()
        } else {
            DeviceCapabilities::desktop_full()
        },
    )
}

struct Peers {
    tea: Tea,
    node: QuicNode,
    local: DeviceInfo,
    personal: PersonalSpace,
    desktop: mpsc::UnboundedReceiver<InternalEvent>,
    mobile: MobileSpace,
    phone: mpsc::UnboundedReceiver<Value>,
    phone_code: String,
    desktop_code: String,
    root: tempfile::TempDir,
    _mock: MockPlatform,
}

impl Peers {
    fn new(computer: Platform, phone: Platform) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for sub in ["desk", "phone"] {
            fs::create_dir(dir.join(sub)).unwrap();
        }
        let local = device("desk", computer);
        let (identity, space) = MobileSpace::load(&dir.join("desk/key"), "desk").unwrap();
        let desktop_code = identity.fingerprint().short_code();
        let node = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            local.clone(),
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig {
                accept_personal_links: true,
                accept_table_links: true,
                ..Default::default()
            },
        )
        .unwrap();
        let (tx, desktop) = mpsc::unbounded_channel();
        let tea = Tea::open(space.clone(), &local, dir.join("desk/inbox"), tx);
        let (identity, phone_space) = MobileSpace::load(&dir.join("phone/key"), "phone").unwrap();
        let phone_code = identity.fingerprint().short_code();
        let (mock, bundle) = MockPlatform::create();
        let (services, _) = unbezel_runtime::split_platform_bundle(bundle).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let mobile = MobileSpace::start(
            device("phone", phone),
            identity,
            phone_space,
            services,
            dir.join("phone/inbox"),
            move |v| {
                if v["event"] == "table" {
                    let _ = tx.send(v["payload"].clone());
                }
            },
        )
        .unwrap();
        Self {
            tea,
            local,
            personal: space,
            node,
            desktop,
            mobile,
            phone: rx,
            phone_code,
            desktop_code,
            root,
            _mock: mock,
        }
    }

    async fn pair(&self) -> PeerSession {
        let request = json!({"action":"pair", "code":self.desktop_code,
            "addr":self.node.local_addr().unwrap().to_string()});
        self.mobile.request(&request.to_string()).unwrap();
        let session = timeout(Duration::from_secs(5), self.node.accept())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!session.table_only());
        self.personal.admit(&session, &self.local).await.unwrap();
        self.tea.engine.reconcile();
        self.tea.engine.attach(session.clone());
        session
    }

    fn send(&self, body: &Value) {
        self.mobile
            .request(&json!({"action":"table","request":body}).to_string())
            .unwrap();
    }

    async fn wait(&mut self, mobile: bool, event: &str, matches: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(6), async {
            loop {
                let ev = if mobile {
                    self.phone.recv().await.unwrap()
                } else {
                    let InternalEvent::Tea(v) = self.desktop.recv().await.unwrap() else {
                        continue;
                    };
                    if v["event"] == "catalog" {
                        self.tea.catalog(&v);
                    }
                    v
                };
                assert_ne!(ev["error"], true, "{ev}");
                if ev["event"] == event && matches(&ev) {
                    return ev;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for {event} (mobile={mobile})"))
    }

    fn snapshot(&self) -> AppSnapshot {
        let mut dto = json!({"circles":[],"shared_table_items":[],"table_item_positions":{},
            "pending_circle_invites":[],"pending_outbound_circle_invites":[]});
        self.tea.add_to(&mut dto);
        serde_json::from_value(dto).unwrap()
    }
}

#[tokio::test]
async fn finder_shake_opens_a_signed_table_without_legacy_circles() {
    use unbezel_platform::PlatformEvent;
    use unbezel_proto::{ButtonState, Edge, MouseButton};
    use unbezel_runtime::{DeskHubRuntime, DrawerPlacement, HubConfig, HubNotification};

    let mut p = Peers::new(Platform::MacOs, Platform::Ios);
    let mut prefs = crate::config::AppConfig {
        table_drawer_mode: crate::config::DrawerMode::Minimal,
        ..Default::default()
    };
    assert_eq!(p.tea.drawer_edge(&prefs), None);
    p.tea.request(json!({"action":"create","name":"共享茶几"}));
    let catalog = p.wait(false, "catalog", |ev| ev["circles"][0][0].is_string()).await;
    assert_eq!(p.tea.drawer_edge(&prefs), Some(Edge::Top));
    // On cold start the hub may be ready before the signed catalog arrives.
    p.tea.catalog(&json!({"circles":[]}));
    let (input, bundle) = MockPlatform::create();
    let (services, rx) = unbezel_runtime::split_platform_bundle(bundle).unwrap();
    let mut config = HubConfig::new(Edge::Right, p.root.path().join("desk/inbox"));
    config.table_drawer_edge = p.tea.drawer_edge(&prefs);
    assert_eq!(config.table_drawer_edge, None);
    assert!(config.circle_ids.is_empty());
    let mut hub = DeskHubRuntime::spawn(p.local.clone(), services, rx, config).unwrap();
    let client = hub.client();
    p.tea.update_catalog(&catalog, &prefs, Some(&client));
    client.list_peers().await.unwrap(); // Wait for the edge command before the pointer events.
    input.emit_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        state: ButtonState::Down,
    });
    input.begin_drag(true);
    for (step, x) in [500., 580., 420., 580., 420., 580.].into_iter().enumerate() {
        input.emit_event(PlatformEvent::PointerMove {
            x_px: x,
            y_px: 600.,
            dx_px: 0.,
            dy_px: 0.,
            now_ms: step as u64 * 90,
        });
    }
    input.emit_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        state: ButtonState::Up,
    });
    let placements = timeout(Duration::from_secs(2), async {
        let mut placements = vec![];
        let mut drawer = crate::table_drawer::TableDrawerState::default();
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::TableDrawerRequested { active, edge, placement } = note {
                assert_eq!(edge, Edge::Top);
                drawer.on_drag_signal(active, edge, placement);
                if !active {
                    assert!(drawer.auto_collapse_at.is_some());
                    break;
                }
                if placement.is_some() {
                    assert!(drawer.expanded);
                }
                placements.extend(placement);
            }
        }
        placements
    }).await.expect("shake should open the drawer and mouse-up should end the drag");
    assert_eq!(placements, [DrawerPlacement::Pointer((420., 600.))]);
    hub.shutdown().await.unwrap();

    prefs.table_drawer_mode = crate::config::DrawerMode::Off;
    assert_eq!(p.tea.drawer_edge(&prefs), None);
    prefs.table_drawer_mode = crate::config::DrawerMode::Smart;
    prefs.table_drawer_edge = "left".into();
    assert_eq!(p.tea.drawer_edge(&prefs), Some(Edge::Left));
    p.tea.catalog(&json!({"circles":[]}));
    assert_eq!(p.tea.drawer_edge(&prefs), None);
}

#[tokio::test]
async fn desktop_folder_is_one_card_with_verified_files_and_a_stable_drag_copy() {
    let mut p = Peers::new(Platform::MacOs, Platform::Android);
    p.tea.request(json!({"action":"create","name":"旅行"}));
    let created = p.wait(false, "created", |_| true).await;
    let id = created["circle"].as_str().unwrap();
    p.tea.engine.command(
        json!({"action":"invite","circle":id,"code":p.phone_code,
        "addr":format!("127.0.0.1:{}",p.mobile.info()["port"])}),
        Some(p.node.clone()),
    );
    let request = p.wait(true, "invitation", |_| true).await;
    p.send(&json!({"action":"respond","token":request["token"],"accept":true}));
    p.wait(true, "catalog", |e| e["circles"][0][0] == id).await;
    let folder = p.root.path().join("旅行");
    fs::create_dir_all(folder.join("day1")).unwrap();
    fs::write(folder.join("day1/路线.txt"), "山海").unwrap();
    fs::write(folder.join("empty"), []).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(p.root.path().join("desk/key"), folder.join("private")).unwrap();
    p.tea.publish_files(
        id,
        vec![folder.clone()],
        Some("行程".into()),
        Some([0.5, 1.25]),
    );
    let catalog = p
        .wait(true, "catalog", |e| e["cards"][0]["name"] == "旅行")
        .await;
    fs::remove_dir_all(folder).unwrap();
    let row = &catalog["cards"][0];
    assert_eq!(row["count"], 2);
    assert_eq!(row["note"], "行程");
    assert_eq!(row["position"], json!([0.5, 1.25]));
    let key = row["key"].as_str().unwrap();
    p.wait(false, "catalog", |e| e["cards"][0]["key"] == key)
        .await;
    let snap = p.snapshot();
    assert!(snap.circles[0].manages());
    assert_eq!(snap.circles[0].parties.len(), 1);
    let item = &snap.shared_table_items[0];
    assert_eq!(item.slot, Some(0));
    assert_eq!(item.files.len(), 2);
    assert_eq!(
        snap.table_item_positions.values().next(),
        Some(&[0.5, 1.25])
    );
    assert_eq!(
        p.tea.card(
            &item.circle_id,
            &item.source,
            item.id,
            Some(item.created_at_ms)
        ),
        Some(key)
    );
    assert!(p.tea.card("other", &item.source, item.id, None).is_none());
    assert!(
        p.tea
            .card(&item.circle_id, "other", item.id, None)
            .is_none()
    );
    assert!(
        p.tea
            .card(
                &item.circle_id,
                &item.source,
                item.id,
                Some(item.created_at_ms + 1)
            )
            .is_none()
    );
    let drag = p
        .tea
        .engine
        .stage_drop(id.into(), key.into())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(drag.path().join("旅行/day1/路线.txt")).unwrap(),
        "山海"
    );
    assert!(!drag.path().join("旅行/private").exists());
    p.send(&json!({"action":"take","circle":id,"key":key}));
    let saved = p.wait(true, "saved", |e| e["key"] == key).await;
    let paths = saved["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 2);
    assert_ne!(saved["hashes"][0], saved["hashes"][1]);
    for path in paths {
        let path = std::path::Path::new(path.as_str().unwrap());
        if path.ends_with("旅行/empty") {
            assert_eq!(fs::metadata(path).unwrap().len(), 0);
        } else {
            assert!(path.ends_with("旅行/day1/路线.txt"));
            assert_eq!(fs::read_to_string(path).unwrap(), "山海");
        }
    }
    assert_eq!(p.mobile.info()["history"], false);
}

#[tokio::test]
async fn phone_can_invite_desktop_and_withdraw_a_dragged_original() {
    let mut p = Peers::new(Platform::Windows, Platform::Ios);
    p.send(&json!({"action":"create","name":"共享"}));
    let created = p.wait(true, "created", |_| true).await;
    let id = created["circle"].as_str().unwrap();
    p.send(&json!({"action":"invite","circle":id,"code":p.desktop_code,
        "addr":p.node.local_addr().unwrap().to_string()}));
    let session = timeout(Duration::from_secs(5), p.node.accept())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(session.table_only() && session.personal_link().is_none());
    p.tea.engine.accept(session.clone(), true);
    let invitation = p.wait(false, "invitation", |_| true).await;
    p.tea
        .request(json!({"action":"respond","accept":true,"token":invitation["token"]}));
    p.wait(false, "catalog", |e| e["circles"][0][0] == id).await;
    assert!(!p.snapshot().circles[0].can_invite());
    let path = p.root.path().join("photo.bin");
    let data = vec![123; 300_000];
    fs::write(&path, &data).unwrap();
    p.send(&json!({"action":"post","circle":id,"path":path}));
    let catalog = p
        .wait(false, "catalog", |e| e["cards"][0]["online"] == true)
        .await;
    let key = catalog["cards"][0]["key"].as_str().unwrap();
    assert!(
        p.tea
            .engine
            .stage_drop("other".into(), key.into())
            .await
            .is_err()
    );
    session.close("source temporarily offline");
    p.wait(false, "catalog", |e| e["cards"][0]["online"] == false)
        .await;
    assert!(
        p.tea
            .engine
            .stage_drop(id.into(), key.into())
            .await
            .is_err()
    );
    let addr = format!("127.0.0.1:{}", p.mobile.info()["port"])
        .parse()
        .unwrap();
    for _ in 0..2 {
        p.tea.engine.tick(
            Some(&p.node),
            std::iter::once((p.phone_code.as_str(), addr)),
        );
        tokio::time::sleep(Duration::from_millis(950)).await;
    }
    p.wait(false, "catalog", |e| e["cards"][0]["online"] == true)
        .await;
    let drag = p
        .tea
        .engine
        .stage_drop(id.into(), key.into())
        .await
        .unwrap();
    assert_eq!(fs::read(drag.path().join("photo.bin")).unwrap(), data);
    assert!(!p.root.path().join("desk/inbox").exists());
    p.tea
        .request(json!({"action":"post","circle":id,"text":"桌面回复"}));
    let both = p
        .wait(true, "catalog", |e| {
            e["cards"].as_array().unwrap().len() == 2
        })
        .await;
    let reply = both["cards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["text"] == "桌面回复")
        .unwrap();
    p.send(&json!({"action":"recall","circle":id,"key":key}));
    p.wait(false, "catalog", |e| {
        e["cards"][0]["text"] == "桌面回复" && e["cards"].as_array().unwrap().len() == 1
    })
    .await;
    assert_eq!(
        p.snapshot().shared_table_items[0].slot,
        Some(reply["slot"].as_u64().unwrap() as u32)
    );
    assert!(
        p.tea
            .engine
            .stage_drop(id.into(), key.into())
            .await
            .is_err()
    );
    assert_eq!(fs::read(drag.path().join("photo.bin")).unwrap(), data);
    assert_eq!(p.mobile.info()["history"], false);
}

#[tokio::test]
async fn two_personal_pairs_share_one_table_without_the_original_phone() {
    let mut host = Peers::new(Platform::MacOs, Platform::Android);
    let mut guest = Peers::new(Platform::Windows, Platform::Ios);
    let owner_link = host.pair().await;
    let _guest_link = guest.pair().await;
    host.send(&json!({"action":"create","name":"出游"}));
    let circle = host.wait(true, "created", |_| true).await["circle"].clone();
    host.send(&json!({"action":"post","circle":circle,"text":"周六"}));
    host.wait(false, "catalog", |e| {
        e["cards"][0]["text"] == "周六" && e["cards"][0]["online"] == true
    })
    .await;
    assert!(host.snapshot().circles[0].manages());
    owner_link.close("the initial phone leaves this network");
    host.wait(false, "catalog", |e| e["cards"][0]["online"] == false)
        .await;
    host.tea.request(json!({"action":"create","name":"私人"}));
    host.wait(false, "created", |_| true).await;
    host.tea.engine.command(
        json!({"action":"invite","circle":circle,"code":guest.phone_code,
        "addr":format!("127.0.0.1:{}",guest.mobile.info()["port"])}),
        Some(host.node.clone()),
    );
    let invitation = guest.wait(true, "invitation", |_| true).await;
    guest.send(&json!({"action":"respond","accept":true,"token":invitation["token"]}));
    guest
        .wait(false, "catalog", |e| e["cards"][0]["text"] == "周六")
        .await;
    let snapshot = guest.snapshot();
    assert_eq!(snapshot.circles.len(), 1);
    assert!(!snapshot.circles[0].can_invite());
    // Both parties have a working table connection. The guest's published
    // release must be absent from the owner's personal inventory.
    let now = unbezel_runtime::personal::updates::now_ms();
    let mut report = unbezel_runtime::personal::updates::UpdateInfo {
        current: "1.0.0".into(),
        available: Some("2.0.0".into()),
        channel: "stable".into(),
        stage: unbezel_proto::UpdateStage::Available,
        installable: true,
        at_ms: now,
    };
    guest.personal.publish_update(&report).unwrap();
    report.available = None;
    report.stage = unbezel_proto::UpdateStage::UpToDate;
    let updates = host.personal.updates("Mac", Platform::MacOs, &report, now, |_| Some(1));
    assert_eq!(updates.devices.len(), 2);
    assert_eq!((updates.found, updates.ready), (0, 0));
    assert!(!snapshot.shared_table_items[0].source_online);
    guest
        .tea
        .request(json!({"action":"post","circle":circle,"text":"已收到"}));
    host.wait(false, "catalog", |e| {
        e["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["text"] == "已收到")
    })
    .await;
    let snapshot = host.snapshot();
    let board = snapshot.circles.iter().find(|s| s.name == "出游").unwrap();
    assert_eq!(board.parties.len(), 1);
    assert!(!host.personal.has_code(&guest.phone_code));
    assert!(!guest.personal.has_code(&host.desktop_code));
    host.tea
        .request(json!({"action":"leave","circle":circle,"party":board.parties[0].id}));
    guest
        .wait(false, "catalog", |e| e["circles"] == json!([]))
        .await;
    assert!(guest.personal.has_code(&guest.phone_code));
}
