use super::*;
use unbezel_platform::MockPlatform;
use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};

struct Phone {
    client: MobileSpace,
    rx: mpsc::UnboundedReceiver<Value>,
    mock: MockPlatform,
    address: Value,
    fp: String,
    dir: tempfile::TempDir,
}

impl Phone {
    fn new(name: &str, platform: Platform) -> Self {
        Self::open(name, platform, tempfile::tempdir().unwrap())
    }

    fn open(name: &str, platform: Platform, dir: tempfile::TempDir) -> Self {
        let local = DeviceInfo::new(
            name.into(),
            name,
            platform,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 1920, 7., 1.),
            DeviceCapabilities::mobile_pocket(),
        );
        let (identity, space) = MobileSpace::load(&dir.path().join("identity.json"), name).unwrap();
        let fp = identity.fingerprint().full_hex();
        let code = identity.fingerprint().short_code();
        let (mock, bundle) = MockPlatform::create();
        let (services, _) = crate::split_platform_bundle(bundle).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let client = MobileSpace::start(
            local,
            identity,
            space,
            services,
            dir.path().to_owned(),
            move |v| {
                let _ = tx.send(v);
            },
        )
        .unwrap();
        let address = json!({"code":code,"addr":format!("127.0.0.1:{}",client.port)});
        Self {
            client,
            rx,
            mock,
            address,
            fp,
            dir,
        }
    }

    fn send(&self, command: &Value) {
        self.client.request(&command.to_string()).unwrap();
    }

    async fn wait(&mut self, event: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        timeout(Duration::from_secs(5), async {
            loop {
                let v = self.rx.recv().await.unwrap();
                if v["event"] == event && matches(&v) {
                    return v;
                }
                assert_ne!(v["event"], "error", "{v}");
                last = v;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing {event}, last {last}"))
    }

    async fn pair(&self, other: &mut Phone) {
        let mut req = other.address.clone();
        req["action"] = json!("pair");
        self.send(&req);
        let v = other.wait("roster", |v| v["pending"].is_object()).await;
        other.send(&json!({"action":"respond","accept":true,"token":v["pending"]["token"]}));
    }

    async fn online(&mut self, count: usize) {
        while self.rx.try_recv().is_ok() {}
        self.send(&json!({"action":"refresh"}));
        self.wait("roster", |v| {
            let members = v["members"].as_array().unwrap();
            members.len() == 3 && members.iter().filter(|m| m["route"].is_string()).count() == count
        })
        .await;
    }

    async fn route(&mut self, other: &Phone) -> String {
        self.send(&json!({"action":"refresh"}));
        let v = self
            .wait("roster", |v| {
                v["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["fingerprint"] == other.fp && m["route"].is_string())
            })
            .await;
        v["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["fingerprint"] == other.fp)
            .unwrap()["route"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[tokio::test]
async fn phones_independently_reconnect_without_the_first_member_and_pin_actions() {
    let mut a = Phone::new("first", Platform::Ios);
    let mut b = Phone::new("second", Platform::Android);
    let mut c = Phone::new("third", Platform::Ios);
    a.pair(&mut b).await;
    b.route(&a).await;
    c.pair(&mut a).await;
    c.route(&a).await;
    b.send(&json!({"action":"nearby","peers":[c.address]}));
    c.send(&json!({"action":"nearby","peers":[b.address]}));
    let old = b.route(&c).await;
    c.route(&b).await;
    a.send(&json!({"action":"leave"}));
    b.wait("roster", |v| v["members"].as_array().unwrap().len() == 1)
        .await;
    b.send(&json!({"action":"pause","fingerprint":c.fp,"paused":true}));
    b.wait("roster", |v| v["members"][0]["paused"] == true)
        .await;
    b.send(&json!({"action":"pause","fingerprint":c.fp,"paused":false}));
    let current = b.route(&c).await;
    assert_ne!(current, old);
    let path = b.dir.path().join("signed.txt");
    std::fs::write(&path, b"signed").unwrap();
    b.send(&json!({"action":"file","target":old,"path":path}));
    b.wait("error", |v| {
        v["message"].as_str().unwrap().contains("重新选择")
    })
    .await;
    b.send(&json!({"action":"file","target":current,"path":path}));
    assert_eq!(b.wait("sent", |_| true).await["ok"], true);
    let offer = c.wait("offer", |_| true).await;
    c.send(&json!({"action":"take","token":offer["token"]}));
    let received = c.wait("file", |_| true).await;
    assert_eq!(
        std::fs::read(received["path"].as_str().unwrap()).unwrap(),
        b"signed"
    );
    c.send(&json!({"action":"take","token":offer["token"]}));
    c.wait("error", |v| {
        v["message"].as_str().unwrap().contains("已接收")
    })
    .await;
    b.send(&json!({"action":"permission","allow":false}));
    c.send(&json!({"action":"permission","allow":false}));
    b.mock.set_local_clipboard("text/plain", b"hello".to_vec());
    b.send(&json!({"action":"publish"}));
    let clip = c.wait("roster", |v| v["clipboard"].is_string()).await;
    c.send(&json!({"action":"paste","token":clip["clipboard"]}));
    timeout(Duration::from_secs(3), async {
        while c.mock.get_clipboard_bytes("text/plain").as_deref() != Some(b"hello") {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(b.mock.remote_lazy_offers().is_empty());
}

fn discover(group: &[&Phone]) {
    for device in group {
        let peers: Vec<_> = group
            .iter()
            .filter(|p| p.fp != device.fp)
            .map(|p| &p.address)
            .collect();
        device.send(&json!({"action":"nearby", "peers":peers}));
    }
}

#[tokio::test]
async fn four_nodes_resume_in_two_networks_then_rejoin_without_replaying_clipboards() {
    let mut win = Phone::new("win", Platform::Windows);
    let mut pad = Phone::new("pad", Platform::Ios);
    let mut mac = Phone::new("mac", Platform::MacOs);
    let mut phone = Phone::new("phone", Platform::Android);
    mac.pair(&mut win).await;
    mac.route(&win).await;
    pad.pair(&mut win).await;
    pad.route(&win).await;
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    discover(&[&win, &pad, &mac, &phone]);
    for peer in [&mut win, &mut pad, &mut mac, &mut phone] {
        peer.online(3).await;
    }
    let previous = phone.route(&mac).await;

    // The two travelling processes restart with their original identities
    // and rosters. Neither has a discovery address for either home node.
    discover(&[&win, &pad]);
    let old_phone = phone.dir;
    let old_mac = mac.dir;
    drop((mac.client, phone.client));
    let mut mac = Phone::open("mac", Platform::MacOs, old_mac);
    let mut phone = Phone::open("phone", Platform::Android, old_phone);
    discover(&[&mac, &phone]);
    for peer in [&mut win, &mut pad, &mut mac, &mut phone] {
        peer.online(1).await;
    }
    assert_ne!(previous, phone.route(&mac).await);
    win.mock.set_local_clipboard("text/plain", b"home".to_vec());
    win.send(&json!({"action":"publish"}));
    phone
        .mock
        .set_local_clipboard("text/plain", b"away".to_vec());
    phone.send(&json!({"action":"publish"}));
    pad.wait("roster", |v| v["clipboard"].is_string()).await;
    mac.wait("roster", |v| v["clipboard"].is_string()).await;
    assert_eq!(pad.mock.remote_lazy_offers().len(), 1);
    assert_eq!(mac.mock.remote_lazy_offers().len(), 1);

    discover(&[&win, &pad, &mac, &phone]);
    for peer in [&mut win, &mut pad, &mut mac, &mut phone] {
        peer.online(3).await;
    }
    time::sleep(Duration::from_millis(500)).await;
    assert!(win.mock.remote_lazy_offers().is_empty());
    assert!(phone.mock.remote_lazy_offers().is_empty());
    assert_eq!(pad.mock.remote_lazy_offers().len(), 1);
    assert_eq!(mac.mock.remote_lazy_offers().len(), 1);
    mac.mock
        .set_local_clipboard("text/plain", b"together".to_vec());
    mac.send(&json!({"action":"publish"}));
    for peer in [&mut win, &mut pad, &mut phone] {
        peer.wait("roster", |v| {
            v["clipboard"]
                .as_str()
                .is_some_and(|s| s.starts_with(&mac.fp))
        })
        .await;
    }
}

#[tokio::test]
async fn refused_and_stale_confirmations_cannot_admit_an_untrusted_phone() {
    let mut phone = Phone::new("phone", Platform::Android);
    let mut pad = Phone::new("pad", Platform::Ios);
    let mut req = pad.address.clone();
    req["action"] = json!("pair");
    phone.send(&req);
    let pending = pad.wait("roster", |v| v["pending"].is_object()).await;
    let token = &pending["pending"]["token"];
    pad.send(&json!({"action":"respond","token":token,"accept":false}));
    pad.wait("roster", |v| v["pending"].is_null()).await;
    phone.wait("error", |_| true).await;
    phone.wait("roster", |v| v["pairing"] == false).await;
    phone.send(&req);
    let current = pad.wait("roster", |v| v["pending"].is_object()).await;
    assert_ne!(&current["pending"]["token"], token);
    pad.send(&json!({"action":"respond","token":token,"accept":true}));
    pad.wait("error", |v| v["message"].as_str().unwrap().contains("失效"))
        .await;
    assert!(!phone.client.has_history());
    assert!(!pad.client.has_history());
    pad.send(&json!({"action":"respond","token":current["pending"]["token"],"accept":true}));
    phone.route(&pad).await;
    pad.route(&phone).await;
}

impl Phone {
    fn table(&self, request: &Value) {
        self.send(&json!({"action":"table","request":request}));
    }

    async fn tea(&mut self, event: &str, pred: impl Fn(&Value) -> bool) -> Value {
        self.wait("table", |v| {
            let p = &v["payload"];
            if p["event"] == "message" {
                eprintln!("{p}");
            }
            p["event"] == event && pred(p)
        })
        .await["payload"]
            .clone()
    }

    async fn create(&mut self, name: &str) -> String {
        self.table(&json!({"action":"create","name":name}));
        self.tea("created", |_| true).await["circle"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn invite(&self, guest: &mut Phone, circle: &str, accept: bool) {
        self.table(&json!({"action":"invite","circle":circle,"addr":guest.address["addr"],"code":guest.address["code"]}));
        let request = guest.tea("invitation", |_| true).await;
        guest.table(&json!({"action":"respond","token":request["token"],"accept":accept}));
    }
}

#[tokio::test]
async fn table_guest_gets_only_one_table_and_the_original_on_request() {
    let mut a = Phone::new("Android", Platform::Android);
    let mut b = Phone::new("iPad", Platform::Ios);
    let hidden = a.create("private").await;
    a.table(&json!({"action":"post","circle":hidden,"text":"private"}));
    let circle = a.create("family").await;
    a.invite(&mut b, &circle, true).await;
    let joined = b.tea("catalog", |p| p["circles"][0][0] == circle).await;
    assert_eq!(joined["circles"].as_array().unwrap().len(), 1);
    assert_eq!(joined["cards"], json!([]));
    assert!(!a.client.has_history() && !b.client.has_history());
    let path = a.dir.path().join("original.bin");
    let data = vec![75u8; 512_000];
    std::fs::write(&path, &data).unwrap();
    a.table(&json!({"action":"post","circle":circle,"path":path}));
    let offered = b
        .tea("catalog", |p| {
            p["cards"][0]["name"] == "original.bin" && p["cards"][0]["online"] == true
        })
        .await;
    let key = &offered["cards"][0]["key"];
    assert!(!b.dir.path().join("original.bin").exists());
    std::fs::remove_file(path).unwrap();
    b.table(&json!({"action":"take","circle":hidden,"key":key}));
    b.tea("failed", |p| p["key"] == *key).await;
    b.table(&json!({"action":"take","circle":circle,"key":key}));
    let saved = b.tea("saved", |p| p["key"] == *key).await;
    let file = saved["paths"][0].as_str().unwrap();
    assert_eq!(std::fs::read(file).unwrap(), data);
    b.table(&json!({"action":"post","circle":circle,"text":"from iPad"}));
    a.tea("catalog", |p| {
        p["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["text"] == "from iPad")
    })
    .await;
    a.table(&json!({"action":"recall","circle":circle,"key":key}));
    b.tea("catalog", |p| {
        p["cards"].as_array().unwrap().len() == 1 && p["cards"][0]["text"] == "from iPad"
    })
    .await;
    let party = joined["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["mine"] == true)
        .unwrap();
    a.table(&json!({"action":"leave","circle":circle,"party":party["id"]}));
    b.tea("catalog", |p| p["circles"] == json!([])).await;
    assert_eq!(std::fs::read(file).unwrap(), data);
}

#[tokio::test]
async fn table_follows_personal_membership_and_survives_the_creator_going_offline() {
    let mut a = Phone::new("A", Platform::Android);
    let mut b = Phone::new("B", Platform::Ios);
    let mut c = Phone::new("C", Platform::Ios);
    let circle = a.create("family").await;
    a.invite(&mut b, &circle, true).await;
    b.tea("catalog", |p| p["circles"][0][0] == circle).await;
    b.pair(&mut c).await;
    b.route(&c).await;
    c.tea("catalog", |p| p["circles"][0][0] == circle).await;
    c.send(&json!({"action":"nearby","peers":[a.address]}));
    c.table(&json!({"action":"post","circle":circle,"text":"on C"}));
    a.tea("catalog", |p| {
        p["cards"][0]["text"] == "on C" && p["cards"][0]["online"] == true
    })
    .await;
    drop(a);
    b.table(&json!({"action":"post","circle":circle,"text":"on B"}));
    c.tea("catalog", |p| p["cards"].as_array().unwrap().len() == 2)
        .await;
    let dir = c.dir;
    drop(c.client);
    let mut restarted = Phone::open("C", Platform::Ios, dir);
    restarted
        .tea("catalog", |p| {
            p["cards"].as_array().unwrap().len() == 2
                && p["cards"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["text"] == "on B" && v["online"] == false)
        })
        .await;
}

#[tokio::test]
async fn table_rejects_a_declined_invite_and_does_not_replay_offline_content_after_removal() {
    let mut host = Phone::new("host", Platform::Ios);
    let mut guest = Phone::new("guest", Platform::Android);
    let circle = host.create("family").await;
    host.invite(&mut guest, &circle, false).await;
    host.tea("message", |p| p["message"] == "对方已拒绝邀请")
        .await;
    guest.table(&json!({"action":"refresh"}));
    guest.tea("catalog", |p| p["circles"] == json!([])).await;
    host.invite(&mut guest, &circle, true).await;
    let joined = guest.tea("catalog", |p| p["circles"][0][0] == circle).await;
    let guest_id = &joined["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["mine"] == true)
        .unwrap()["id"];
    guest.table(&json!({"action":"leave","circle":circle,"party":circle}));
    guest
        .tea("message", |p| p["message"] == "无效的茶几授权")
        .await;
    host.table(&json!({"action":"post","circle":circle,"text":"old"}));
    guest
        .tea("catalog", |p| p["cards"][0]["text"] == "old")
        .await;
    let dir = guest.dir;
    drop(guest.client);
    host.table(&json!({"action":"leave","circle":circle,"party":guest_id}));
    host.tea("catalog", |p| {
        p["members"].as_array().unwrap().len() == 1 && p["cards"][0]["text"] == "old"
    })
    .await;
    host.table(&json!({"action":"post","circle":circle,"text":"after removal"}));
    host.tea("catalog", |p| p["cards"].as_array().unwrap().len() == 2)
        .await;
    let mut guest = Phone::open("guest", Platform::Android, dir);
    guest
        .tea("catalog", |p| {
            p["cards"][0]["text"] == "old" && p["cards"][0]["online"] == false
        })
        .await;
    guest.send(&json!({"action":"nearby","peers":[host.address]}));
    guest.tea("catalog", |p| p["circles"] == json!([])).await;
    let bytes =
        std::fs::read_to_string(guest.dir.path().join("personal-tea-v1/catalog.json")).unwrap();
    assert!(!bytes.contains("after removal") && !bytes.contains("\"old\""));
}

#[tokio::test]
async fn table_original_is_verified_and_retries_do_not_overwrite_existing_files() {
    let mut a = Phone::new("source", Platform::Android);
    let mut b = Phone::new("guest", Platform::Ios);
    let circle = a.create("photos").await;
    a.invite(&mut b, &circle, true).await;
    b.tea("catalog", |p| p["circles"][0][0] == circle).await;
    let src = a.dir.path().join("photo.jpg");
    std::fs::write(&src, b"sample").unwrap();
    let post = json!({"action":"post","circle":circle,"path":src,"request_id":"only-once"});
    a.table(&post);
    let card = b
        .tea("catalog", |p| {
            p["cards"][0]["name"] == "photo.jpg" && p["cards"][0]["online"] == true
        })
        .await;
    let key = card["cards"][0]["key"].as_str().unwrap();
    a.tea("staged", |_| true).await;
    std::fs::remove_file(&src).unwrap();
    a.table(&post);
    a.tea("staged", |_| true).await;
    a.table(&json!({"action":"layout","circle":circle,"key":key,"position":[0.4, 1.2]}));
    b.tea("catalog", |p| {
        p["cards"].as_array().unwrap().len() == 1 && p["cards"][0]["revision"] == 1
    })
    .await;
    let original = a.dir.path().join("personal-tea-v1/originals").join(key);
    std::fs::write(&original, b"broken").unwrap();
    let take = json!({"action":"take","circle":circle,"key":key});
    b.table(&take);
    b.tea("failed", |p| p["message"] == "文件校验失败，请重试")
        .await;
    let existing = b.dir.path().join("photo.jpg");
    assert!(!existing.exists());
    std::fs::write(&existing, b"previous").unwrap();
    std::fs::write(&original, b"sample").unwrap();
    b.table(&take);
    let saved = b.tea("saved", |p| p["key"] == key).await;
    assert_eq!(std::fs::read(&existing).unwrap(), b"previous");
    assert_eq!(
        std::fs::read(saved["paths"][0].as_str().unwrap()).unwrap(),
        b"sample"
    );
    a.table(&json!({"action":"recall","circle":circle,"key":key}));
    b.tea("catalog", |p| p["cards"] == json!([])).await;
    assert!(!original.exists());
}

#[tokio::test]
async fn table_personal_departure_does_not_block_standalone_creation_or_expiry() {
    let mut a = Phone::new("first", Platform::Android);
    let mut b = Phone::new("second", Platform::Ios);
    a.pair(&mut b).await;
    b.route(&a).await;
    let old = a.create("together").await;
    b.tea("catalog", |p| p["circles"][0][0] == old).await;
    b.send(&json!({"action":"leave"}));
    b.tea("catalog", |p| p["circles"] == json!([])).await;
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    b.table(&json!({"action":"create","name":"temporary","expires":now+800}));
    b.tea("catalog", |p| p["circles"][0][1] == "temporary")
        .await;
    b.tea("catalog", |p| p["circles"] == json!([])).await;
    let id = b.create("standalone").await;
    b.table(&json!({"action":"post","circle":id,"text":"still useful"}));
    b.tea("catalog", |p| p["cards"][0]["text"] == "still useful")
        .await;
}

#[tokio::test]
async fn table_corruption_is_isolated_from_personal_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("personal-tea-v1/catalog.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{truncated").unwrap();
    let mut a = Phone::open("phone", Platform::Android, dir);
    let mut b = Phone::new("pad", Platform::Ios);
    a.tea("message", |p| {
        p["message"].as_str().unwrap().contains("原目录已保留")
    })
    .await;
    a.table(&json!({"action":"create","name":"new"}));
    a.tea("message", |p| {
        p["message"].as_str().unwrap().contains("原目录已保留")
    })
    .await;
    a.pair(&mut b).await;
    b.route(&a).await;
    assert_eq!(std::fs::read(path).unwrap(), b"{truncated");
}

#[tokio::test]
async fn mobile_reports_keep_offline_versions_and_require_local_installation() {
    let mut android = Phone::new("android", Platform::Android);
    let mut ios = Phone::new("ios", Platform::Ios);
    android.pair(&mut ios).await;
    ios.route(&android).await;
    android.route(&ios).await;
    let info = json!({"current":"1.0.0","available":"2.0.0","stage":"available",
        "channel":"beta","at_ms":now_ms(),"installable":true});
    android.send(&json!({"action":"report_update","info":info}));
    let view = ios.wait("roster", |v| v["updates"]["found"] == 1).await;
    assert_eq!(view["updates"]["ready"], 0);
    assert_eq!(view["updates"]["targets"], json!([]));
    assert!(
        view["updates"]["details"]
            .as_str()
            .unwrap()
            .contains("v1.0.0 → v2.0.0 · beta")
    );
    ios.send(&json!({"action":"pause","fingerprint":android.fp,"paused":true}));
    let paused = ios
        .wait("roster", |v| v["members"][0]["paused"] == true)
        .await;
    assert_eq!(paused["updates"]["found"], 1);
    ios.send(&json!({"action":"remove","fingerprint":android.fp}));
    ios.wait("roster", |v| {
        v["updates"]["found"] == 0 && v["members"] == json!([])
    })
    .await;
}

#[tokio::test]
async fn mobile_confirmation_is_bound_to_the_desktop_report_and_connection() {
    let mut phone = Phone::new("phone", Platform::Android);
    let dir = tempfile::tempdir().unwrap();
    let (identity, desktop) = MobileSpace::load(&dir.path().join("mac.json"), "Mac").unwrap();
    let code = identity.fingerprint().short_code();
    let local = DeviceInfo::new(
        "Mac".into(),
        "Mac",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.),
        DeviceCapabilities::desktop_full(),
    );
    let node = QuicNode::bind(
        "127.0.0.1:0".parse().unwrap(),
        local.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig {
            accept_personal_links: true,
            ..Default::default()
        },
    )
    .unwrap();
    phone.send(&json!({"action":"pair","code":code,"addr":node.local_addr().unwrap().to_string()}));
    let session = timeout(Duration::from_secs(5), node.accept())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    desktop.admit(&session, &local).await.unwrap();
    let (_mock, bundle) = MockPlatform::create();
    let (services, rx) = crate::split_platform_bundle(bundle).unwrap();
    let mut cfg = HubConfig::new(Edge::Right, dir.path().into());
    cfg.personal_space = Some(desktop.clone());
    let mut hub = DeskHubRuntime::spawn(local, services, rx, cfg).unwrap();
    hub.send(HubCommand::AddPeer {
        session,
        preferred_edge: None,
        origin_mm: None,
    })
    .unwrap();
    let mut info = UpdateInfo {
        current: "1.0.0".into(),
        available: Some("1.1.0".into()),
        channel: "beta".into(),
        installable: true,
        at_ms: now_ms(),
        stage: unbezel_proto::UpdateStage::Available,
    };
    desktop.publish_update(&info).unwrap();
    let plan = phone.wait("roster", |v| v["updates"]["ready"] == 1).await;
    let confirm = json!({"action":"install_updates","targets":plan["updates"]["targets"]});
    phone.send(&confirm);
    let request = timeout(Duration::from_secs(5), async {
        loop {
            if let HubNotification::PersonalUpdateRequest {
                fingerprint,
                request,
                ..
            } = hub.notifications.recv().await.unwrap()
            {
                assert_eq!(fingerprint, phone.fp);
                break request;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(request.channel, "beta");
    assert_eq!(request.target_version.as_deref(), Some("1.1.0"));
    assert!(request.manifest_url.is_none());
    assert!(desktop.accepts_update(&request, now_ms()));
    info.available = Some("1.2.0".into());
    desktop.publish_update(&info).unwrap();
    phone
        .wait("roster", |v| {
            v["updates"]["details"].as_str().unwrap().contains("1.2.0")
        })
        .await;
    assert!(!desktop.accepts_update(&request, now_ms()));
    phone.send(&confirm);
    phone
        .wait("error", |v| v["message"].as_str().unwrap().contains("跳过"))
        .await;
    let _ = hub.shutdown().await;
}

#[tokio::test]
async fn nearby_table_sleeps_and_wakes_for_download_publish_and_removal() {
    async fn parked(a: &Phone, b: &Phone) {
        timeout(Duration::from_secs(5), async {
            while !a.client.tables.parked(&b.fp) || !b.client.tables.parked(&a.fp) {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("both guests should release the idle transport");
    }
    let mut a = Phone::new("Android", Platform::Android);
    let mut b = Phone::new("iPad", Platform::Ios);
    a.send(&json!({"action":"nearby","peers":[b.address]}));
    b.send(&json!({"action":"nearby","peers":[a.address]}));
    let circle = a.create("family").await;
    let path = a.dir.path().join("source.bin");
    let data = vec![72; 512_000];
    std::fs::write(&path, &data).unwrap();
    a.table(&json!({"action":"post","circle":circle,"path":path}));
    a.tea("catalog", |p| p["cards"][0]["name"] == "source.bin").await;
    a.invite(&mut b, &circle, true).await;
    let joined = b.tea("catalog", |p| p["cards"][0]["online"] == true).await;
    let key = &joined["cards"][0]["key"];
    let party = joined["members"].as_array().unwrap().iter()
        .find(|m| m["mine"] == true).unwrap();
    parked(&a, &b).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(a.client.tables.parked(&b.fp) && b.client.tables.parked(&a.fp));
    b.table(&json!({"action":"take","circle":circle,"key":key}));
    let saved = b.tea("saved", |p| p["key"] == *key).await;
    assert_eq!(std::fs::read(saved["paths"][0].as_str().unwrap()).unwrap(), data);
    parked(&a, &b).await;
    while b.rx.try_recv().is_ok() {}
    b.send(&json!({"action":"nearby","peers":[]}));
    b.tea("catalog", |p| p["cards"][0]["online"] == false).await;
    assert!(!b.client.tables.parked(&a.fp));
    b.send(&json!({"action":"nearby","peers":[a.address]}));
    b.tea("catalog", |p| p["cards"][0]["online"] == true).await;
    parked(&a, &b).await;
    a.table(&json!({"action":"post","circle":circle,"text":"after sleep"}));
    b.tea("catalog", |p| p["cards"][0]["text"] == "after sleep").await;
    parked(&a, &b).await;
    a.table(&json!({"action":"leave","circle":circle,"party":party["id"]}));
    b.tea("catalog", |p| p["circles"] == json!([])).await;
}
