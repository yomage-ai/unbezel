use super::*;
use unbezel_platform::MockPlatform;
use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};

/// Upper limit for something that must happen. Generous, because a loaded CI runner can stall a
/// test for seconds. Passing tests never wait this long.
const PATIENCE: Duration = Duration::from_secs(30);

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

    fn new_desktop(name: &str, platform: Platform) -> Self {
        Self::open_with(
            name,
            platform,
            DeviceRole::Control,
            DeviceCapabilities::desktop_full(),
            tempfile::tempdir().unwrap(),
        )
    }

    fn open(name: &str, platform: Platform, dir: tempfile::TempDir) -> Self {
        Self::open_with(
            name,
            platform,
            DeviceRole::Pocket,
            DeviceCapabilities::mobile_pocket(),
            dir,
        )
    }

    fn open_with(
        name: &str,
        platform: Platform,
        role: DeviceRole,
        capabilities: DeviceCapabilities,
        dir: tempfile::TempDir,
    ) -> Self {
        let local = DeviceInfo::new(
            name.into(),
            name,
            platform,
            role,
            DisplaySpec::from_diagonal_inches(1080, 1920, 7., 1.),
            capabilities,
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
        let address = json!({"code":code,"addr":format!("127.0.0.1:{}",client.info()["port"])});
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
        timeout(PATIENCE, async {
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
    timeout(PATIENCE, async {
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
async fn ipad_recovers_a_closed_listener_before_the_next_foreground_event() {
    let mut pad = Phone::new("pad", Platform::Ios);
    let mut mac = Phone::new("mac", Platform::MacOs);
    mac.pair(&mut pad).await;
    mac.route(&pad).await;
    let old_port = pad.client.info()["port"].clone();
    pad.client.initial_node.stop_accepting();
    let port = pad.wait("listener", |_| true).await["port"].clone();
    assert_ne!(port, old_port);
    // Only the iPad rediscovers the Mac this time.
    pad.send(&json!({"action":"nearby","peers":[mac.address]}));
    pad.route(&mac).await;
    mac.route(&pad).await;
}

#[tokio::test]
async fn ipad_wake_renews_the_listener_and_rejoins_three_peers_without_pairing() {
    let mut pad = Phone::new("pad", Platform::Ios);
    let mut mac = Phone::new("mac", Platform::MacOs);
    let mut win = Phone::new("win", Platform::Windows);
    let mut phone = Phone::new("phone", Platform::Android);
    for peer in [&mut mac, &mut win, &mut phone] {
        peer.pair(&mut pad).await;
        peer.route(&pad).await;
    }
    discover(&[&pad, &mac, &win, &phone]);
    for peer in [&mut pad, &mut mac, &mut win, &mut phone] {
        peer.online(3).await;
    }
    let old_port = pad.client.info()["port"].clone();
    let route = pad.route(&mac).await;
    pad.send(&json!({"action":"wake","background_ms":500}));
    assert_eq!(pad.wait("listener", |_| true).await["port"], old_port);
    assert_eq!(pad.route(&mac).await, route);

    // Keep the iPad process and its member record alive across suspension.
    // Only the other devices can see the new Bonjour announcement.
    discover(&[&mac, &win, &phone]);
    pad.send(&json!({"action":"wake","background_ms":90_000}));
    let port = pad.wait("listener", |_| true).await["port"].clone();
    assert_ne!(port, old_port);
    assert_eq!(port, pad.client.info()["port"]);
    pad.address["addr"] = json!(format!("127.0.0.1:{port}"));
    pad.online(0).await;
    for peer in [&mut mac, &mut win, &mut phone] {
        peer.online(2).await;
        peer.send(&json!({"action":"nearby","peers":[pad.address]}));
        peer.online(3).await;
    }
    pad.online(3).await;
    assert_ne!(pad.route(&mac).await, route);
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
async fn staged_files_become_one_card_and_every_copy_is_released() {
    let mut a = Phone::new("picker", Platform::Android);
    let circle = a.create("photos").await;
    let paths: Vec<_> = ["one.jpg", "two.jpg"].map(|n| a.dir.path().join(n)).into();
    for path in &paths {
        std::fs::write(path, b"photo").unwrap();
    }
    a.table(&json!({"action":"post","circle":circle,"staged":paths,"request_id":"batch"}));
    let board = a
        .tea("catalog", |p| !p["cards"].as_array().unwrap().is_empty())
        .await;
    assert_eq!(board["cards"][0]["count"], 2);
    for path in &paths {
        a.tea("staged", |p| p["path"] == json!(path)).await;
    }
    let done = a.tea("posted", |p| p["request_id"] == "batch").await;
    assert_eq!(done["ok"], true);
    a.table(&json!({"action":"post","circle":"missing","staged":paths,"request_id":"lost"}));
    a.tea("staged", |_| true).await;
    let failed = a.tea("posted", |p| p["request_id"] == "lost").await;
    assert_eq!(failed["ok"], false);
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
    b.table(&json!({"action":"create","name":"temporary","expires":now+3_000}));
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
    let session = timeout(PATIENCE, node.accept())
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
    let request = timeout(PATIENCE, async {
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
        timeout(PATIENCE, async {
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
    a.tea("catalog", |p| p["cards"][0]["name"] == "source.bin")
        .await;
    a.invite(&mut b, &circle, true).await;
    let joined = b.tea("catalog", |p| p["cards"][0]["online"] == true).await;
    let key = &joined["cards"][0]["key"];
    let party = joined["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["mine"] == true)
        .unwrap();
    parked(&a, &b).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(a.client.tables.parked(&b.fp) && b.client.tables.parked(&a.fp));
    b.table(&json!({"action":"take","circle":circle,"key":key}));
    let saved = b.tea("saved", |p| p["key"] == *key).await;
    assert_eq!(
        std::fs::read(saved["paths"][0].as_str().unwrap()).unwrap(),
        data
    );
    parked(&a, &b).await;
    while b.rx.try_recv().is_ok() {}
    b.send(&json!({"action":"nearby","peers":[]}));
    b.tea("catalog", |p| p["cards"][0]["online"] == false).await;
    assert!(!b.client.tables.parked(&a.fp));
    b.send(&json!({"action":"nearby","peers":[a.address]}));
    b.tea("catalog", |p| p["cards"][0]["online"] == true).await;
    parked(&a, &b).await;
    a.table(&json!({"action":"post","circle":circle,"text":"after sleep"}));
    b.tea("catalog", |p| p["cards"][0]["text"] == "after sleep")
        .await;
    parked(&a, &b).await;
    a.table(&json!({"action":"leave","circle":circle,"party":party["id"]}));
    b.tea("catalog", |p| p["circles"] == json!([])).await;
}

#[tokio::test]
async fn seamless_clipboard_and_oneshot_otp_deliver_without_echo() {
    let mut mac = Phone::new("mac-dev", Platform::MacOs);
    let mut iphone = Phone::new("iphone-dev", Platform::Ios);
    let mut android = Phone::new("android-dev", Platform::Android);

    iphone.pair(&mut mac).await;
    iphone.route(&mac).await;
    android.pair(&mut mac).await;
    android.route(&mac).await;
    discover(&[&mac, &iphone, &android]);
    for peer in [&mut mac, &mut iphone, &mut android] {
        timeout(PATIENCE, async {
            loop {
                peer.send(&json!({"action":"refresh"}));
                let v = peer.wait("roster", |_| true).await;
                let online = v["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["route"].is_string())
                    .count();
                if online == 2 {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("all three devices online");
    }

    // 1. Seamless clipboard: Mac copies text -> Android & iPhone materialize automatically without manual paste.
    mac.mock
        .set_local_clipboard("text/plain", b"seamless-hello".to_vec());
    mac.send(&json!({"action":"publish"}));
    timeout(PATIENCE, async {
        while android.mock.get_clipboard_bytes("text/plain").as_deref() != Some(b"seamless-hello")
            || iphone.mock.get_clipboard_bytes("text/plain").as_deref() != Some(b"seamless-hello")
        {
            time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("both mobile devices auto-materialize Mac clipboard");
    time::sleep(Duration::from_millis(150)).await;
    assert!(
        mac.mock.remote_lazy_offers().is_empty(),
        "auto-materializing remote clipboard must not echo back"
    );

    // 2. Live 1-RTT OTP push from Android -> Mac immediately updates Mac clipboard.
    let sent = android
        .client
        .push_otp("839201".to_owned(), Some("招商银行".to_owned()))
        .await
        .unwrap();
    assert_eq!(sent, 2);
    let inline = mac
        .wait("clipboard_inline", |v| v["sensitive"] == true)
        .await;
    assert_eq!(inline["label"], "招商银行");
    assert_eq!(
        mac.mock.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"839201".as_slice())
    );

    // 3. Cold-start one-shot OTP push (simulating iOS Shortcuts waking a suspended iPhone).
    let iphone_dir = iphone.dir;
    drop(iphone.client);
    // Give Mac a moment to observe disconnect if needed; even if still tearing down, glare/replacement handles it.
    time::sleep(Duration::from_millis(120)).await;
    let iphone_device = DeviceInfo::new(
        "iphone-dev".into(),
        "iphone-dev",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );
    let delivered = push_otp_oneshot(
        &iphone_dir.path().join("identity.json"),
        iphone_device,
        "482910".to_owned(),
        Some("阿里云".to_owned()),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(
        delivered >= 1,
        "oneshot OTP must deliver using cached peer addresses"
    );
    timeout(PATIENCE, async {
        while mac.mock.get_clipboard_bytes("text/plain").as_deref() != Some(b"482910") {
            time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("Mac clipboard updated by cold-start iOS oneshot OTP");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn oneshot_otp_fails_closed_when_blocked_and_confirms_legacy_bulk_receipt() {
    let mut mac = Phone::new("mac-blocked", Platform::MacOs);
    let mut iphone = Phone::new("iphone-blocked", Platform::Ios);
    iphone.pair(&mut mac).await;
    iphone.route(&mac).await;

    // 1. Force a persistence failure during remove() so the live PersonalSpace enters blocked state
    //    even though the older on-disk roster still lists Mac as a member.
    let space = iphone.client.space();
    let roster_path = space.path().to_path_buf();
    // A directory in the roster's place makes the save fail on every platform.
    // A live background sync can recreate `roster_path` between `rename` and `create_dir`, so
    // retry the swap until the blocking directory is in place.
    let saved_roster = roster_path.with_extension("saved");
    loop {
        if roster_path.is_file() {
            unbezel_transport::storage::rename(&roster_path, &saved_roster).unwrap();
        }
        match std::fs::create_dir(&roster_path) {
            Ok(()) => break,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => panic!("failed to block {}: {err}", roster_path.display()),
        }
    }
    let remove_res = space.remove(&mac.fp);
    std::fs::remove_dir(&roster_path).unwrap();
    unbezel_transport::storage::rename(&saved_roster, &roster_path).unwrap();
    assert!(
        remove_res.is_err(),
        "remove must fail while the roster cannot be replaced"
    );
    assert!(
        space.is_blocked(),
        "failed roster persistence must block live space"
    );

    // Live push_otp_confirmed and shared-space oneshot must both fail closed (0 delivered).
    let live_report = iphone
        .client
        .push_otp_confirmed("112233".to_owned(), None)
        .await
        .unwrap();
    assert!(live_report.confirmed_fps.is_empty());

    let local = DeviceInfo::new(
        "iphone-blocked".into(),
        "iphone-blocked",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );
    let oneshot_report = push_otp_oneshot_with_space(
        iphone.client.identity(),
        space.clone(),
        local.clone(),
        "112233".to_owned(),
        None,
        Vec::new(),
        HashSet::new(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert!(
        oneshot_report.confirmed_fps.is_empty(),
        "blocked live space must never bypass revocation via on-disk roster"
    );
    time::sleep(Duration::from_millis(120)).await;
    assert!(mac.mock.get_clipboard_bytes("text/plain").is_none());

    // 2. Legacy one-shot responder: does NOT echo CLIPBOARD_INLINE_CAP_PROBE, requests the offer,
    //    and verifies send_clipboard_bulk_confirmed completes cleanly before socket close.
    let legacy_dir = tempfile::tempdir().unwrap();
    let (legacy_id, legacy_space) =
        MobileSpace::load(&legacy_dir.path().join("identity.json"), "legacy-mac").unwrap();
    let legacy_info = DeviceInfo::new(
        "legacy-mac".into(),
        "legacy-mac",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 14.0, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let (legacy_node, legacy_port) = listen(&legacy_info, &legacy_id).unwrap();

    let sender_dir = tempfile::tempdir().unwrap();
    let (sender_id, sender_space) =
        MobileSpace::load(&sender_dir.path().join("identity.json"), "ios-sender").unwrap();
    let sender_info = DeviceInfo::new(
        "ios-sender".into(),
        "ios-sender",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );
    let (sender_node, _) = listen(&sender_info, &sender_id).unwrap();
    let legacy_addr: SocketAddr = format!("127.0.0.1:{legacy_port}").parse().unwrap();

    // Pair legacy_space <-> sender_space once so PersonalLink::Resume is admitted.
    let (s_pair, l_pair) = tokio::join!(
        sender_node.connect_personal(legacy_addr, PersonalLink::Pair),
        legacy_node.accept()
    );
    let s_pair = s_pair.unwrap();
    let l_pair = l_pair.unwrap().unwrap();
    let (r1, r2) = tokio::join!(
        sender_space.admit(&s_pair, &sender_info),
        legacy_space.admit(&l_pair, &legacy_info)
    );
    r1.unwrap();
    r2.unwrap();
    s_pair.close("pair done");
    l_pair.close("pair done");
    sender_node.close("pair done");

    let legacy_code = legacy_id.fingerprint().short_code();
    let legacy_inbox = legacy_dir.path().to_path_buf();
    let legacy_task = tokio::spawn(async move {
        let sess = legacy_node.accept().await.unwrap().unwrap();
        legacy_space.admit(&sess, &legacy_info).await.unwrap();
        // Deliberately ignore CLIPBOARD_INLINE_CAP_PROBE to force legacy offer fallback.
        let offer = loop {
            match sess.recv_control().await.unwrap() {
                Some(ControlMessage::ClipboardOffer(offer)) => break offer,
                Some(ControlMessage::ClipboardInline(_)) => {
                    panic!("legacy peer must not receive ClipboardInline")
                }
                _ => {}
            }
        };
        sess.send_control(&ControlMessage::ClipboardFetchRequest {
            offer_id: offer.id,
            mime_type: "text/plain".to_owned(),
        })
        .await
        .unwrap();
        let bulk = sess
            .accept_typed_bulk(&legacy_inbox)
            .await
            .expect("confirmed clipboard bulk payload");
        match bulk {
            unbezel_transport::ReceivedBulkPayload::Clipboard { bytes, .. } => bytes,
            other => panic!("expected Clipboard bulk, got {other:?}"),
        }
    });

    let report = push_otp_oneshot_with_space(
        sender_id,
        sender_space,
        sender_info,
        "654321".to_owned(),
        Some("旧版Mac".to_owned()),
        vec![(legacy_code, legacy_addr)],
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(report.confirmed_fps.len(), 1);
    let received_bytes = timeout(PATIENCE, legacy_task).await.unwrap().unwrap();
    assert_eq!(received_bytes, b"654321");
}

#[tokio::test]
async fn relay_config_persists_atomically_redacts_secret_and_roundtrips_uri() {
    let mut phone = Phone::new("relay-phone", Platform::Ios);
    let pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let token = "secret-mobile-token-987654";
    let uri = format!("unbezel-relay://relay.example.com:44781?pin={pin}&token={token}&name=Home");

    phone.send(&json!({
        "action": "import_relay_uri",
        "uri": uri,
    }));

    let roster = phone
        .wait("roster", |v| {
            v["relay"]["control_addr"] == "relay.example.com:44781"
                && v["relay"]["has_token"] == true
                && v["relay"]["node_name"] == "Home"
        })
        .await;
    // Bearer token MUST NEVER appear in UI roster snapshots!
    assert!(!roster.to_string().contains(token));

    let cfg_path = phone.dir.path().join("relay-config.json");
    let secret_path = phone.dir.path().join("relay-secret.json");
    assert!(cfg_path.is_file());
    assert!(secret_path.is_file());
    let cfg_raw = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!cfg_raw.contains(token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secret_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "relay-secret.json must be mode 0600");
    }

    // Export URI sideband roundtrips the persisted profile.
    phone.send(&json!({ "action": "export_relay_uri" }));
    let exported = phone.wait("relay_uri", |v| v["uri"].is_string()).await;
    let exported_uri = exported["uri"].as_str().unwrap();
    assert!(exported_uri.starts_with("unbezel-relay://relay.example.com:44781?"));
    assert!(exported_uri.contains(pin));
    assert!(exported_uri.contains(token));
}

#[tokio::test]
async fn fast_remote_input_tracks_and_releases_held_keys_with_zero_stuck_keys() {
    let mut controller = Phone::new("tablet-ctrl", Platform::Android);
    let target_dir = tempfile::tempdir().unwrap();
    let target_local = DeviceInfo::new(
        "desktop-tgt".into(),
        "desktop-tgt",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 15.0, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let (target_id, target_space) =
        MobileSpace::load(&target_dir.path().join("identity.json"), "desktop-tgt").unwrap();
    let target_fp = target_id.fingerprint().full_hex();
    let target_code = target_id.fingerprint().short_code();
    let (target_mock, target_bundle) = MockPlatform::create();
    let (target_services, _) = crate::split_platform_bundle(target_bundle).unwrap();
    let (ttx, trx) = mpsc::unbounded_channel();
    let target_client = MobileSpace::start(
        target_local,
        target_id,
        target_space,
        target_services,
        target_dir.path().to_owned(),
        move |v| {
            let _ = ttx.send(v);
        },
    )
    .unwrap();
    let target_addr =
        json!({"code": target_code, "addr": format!("127.0.0.1:{}", target_client.info()["port"])});
    let mut target = Phone {
        client: target_client,
        rx: trx,
        mock: target_mock,
        address: target_addr,
        fp: target_fp,
        dir: target_dir,
    };

    controller.pair(&mut target).await;
    let route = controller.route(&target).await;

    // Hold modifier + key via direct hot-path (bypassing JSON).
    controller
        .client
        .send_remote_key(&route, KeyCode::MetaLeft, true)
        .unwrap();
    controller
        .client
        .send_remote_key(&route, KeyCode::KeyC, true)
        .unwrap();
    assert_eq!(controller.client.fast_input.held_key_count(), 2);

    // Releasing all input MUST drain every held key with zero stuck keys.
    controller.client.release_all_remote_input().unwrap();
    assert_eq!(controller.client.fast_input.held_key_count(), 0);

    // First key press after release_all must be delivered cleanly (SetRemoteWindowControl barrier
    // prevents PlatformEvent::Key from racing ahead of keyboard_capture activation).
    controller
        .client
        .send_remote_key(&route, KeyCode::KeyA, true)
        .unwrap();
    controller
        .client
        .send_remote_key(&route, KeyCode::KeyA, false)
        .unwrap();
    timeout(PATIENCE, async {
        loop {
            let received = target.mock.injected_actions();
            if received.iter().any(|a| {
                matches!(
                    a,
                    unbezel_platform::mock::InjectedAction::Key(
                        KeyCode::KeyA,
                        unbezel_proto::KeyState::Down
                    )
                )
            }) && received.iter().any(|a| {
                matches!(
                    a,
                    unbezel_platform::mock::InjectedAction::Key(
                        KeyCode::KeyA,
                        unbezel_proto::KeyState::Up
                    )
                )
            }) {
                break;
            }
            time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect(
        "first KeyDown/KeyUp after control activation must not be dropped by dual-channel race",
    );

    // Hotkey clears tracked held keys in FastInputController so sticky modifiers never desync.
    controller
        .client
        .send_remote_key(&route, KeyCode::ControlLeft, true)
        .unwrap();
    assert_eq!(controller.client.fast_input.held_key_count(), 1);
    controller
        .client
        .send_remote_hotkey(&route, vec![KeyCode::ControlLeft], KeyCode::KeyC)
        .unwrap();
    assert_eq!(controller.client.fast_input.held_key_count(), 0);
}

#[test]
fn mobile_punctuation_key_parsing_and_stream_mode_coercion() {
    assert_eq!(parse_key_code("Escape"), Some(KeyCode::Escape));
    assert_eq!(parse_key_code("Cmd"), Some(KeyCode::MetaLeft));
    assert_eq!(parse_key_code("Ctrl"), Some(KeyCode::ControlLeft));
    for name in [
        "Minus",
        "Equal",
        "BracketLeft",
        "BracketRight",
        "Backslash",
        "Semicolon",
        "Quote",
        "Comma",
        "Period",
        "Slash",
        "Grave",
    ] {
        let parsed =
            parse_key_code(name).unwrap_or_else(|| panic!("punctuation {name} must parse"));
        assert_eq!(key_code_to_canonical_name(parsed), name);
    }
    assert_eq!(mouse_button_from_code(1), MouseButton::Right);

    // Stream mode defaults to HybridAdaptive, maps "sharp"/"lossless" -> SharpDesktop, allows
    // HybridAdaptive and UltraLowLatencyVideo when a HW video decoder exists, and falls back to
    // SharpDesktop when no HW video decoder is available.
    assert_eq!(
        parse_stream_mode(None),
        crate::UspStreamMode::HybridAdaptive
    );
    assert_eq!(
        parse_stream_mode(Some("hybrid")),
        crate::UspStreamMode::HybridAdaptive
    );
    assert_eq!(
        parse_stream_mode(Some("video")),
        crate::UspStreamMode::UltraLowLatencyVideo
    );
    assert_eq!(
        parse_stream_mode(Some("sharp")),
        crate::UspStreamMode::SharpDesktop
    );
    assert_eq!(
        parse_stream_mode(Some("lossless")),
        crate::UspStreamMode::SharpDesktop
    );
    assert_eq!(
        coerce_mobile_stream_mode_for_caps(crate::UspStreamMode::HybridAdaptive, true),
        crate::UspStreamMode::HybridAdaptive
    );
    assert_eq!(
        coerce_mobile_stream_mode_for_caps(crate::UspStreamMode::UltraLowLatencyVideo, true),
        crate::UspStreamMode::UltraLowLatencyVideo
    );
    assert_eq!(
        coerce_mobile_stream_mode_for_caps(crate::UspStreamMode::HybridAdaptive, false),
        crate::UspStreamMode::SharpDesktop
    );
    assert_eq!(
        coerce_mobile_stream_mode_for_caps(crate::UspStreamMode::UltraLowLatencyVideo, false),
        crate::UspStreamMode::SharpDesktop
    );
    assert_eq!(
        mobile_audio_playback_supported(),
        cfg!(any(target_os = "ios", target_os = "android"))
            || unbezel_stream_hw::hardware_capabilities().low_latency_audio
    );
    // Default USP request negotiates audio when supported, while starting muted by default.
    let (default_req, default_muted) = build_usp_request(None, None, None, None, None);
    assert_eq!(default_req.enable_audio, mobile_audio_playback_supported());
    assert!(default_muted);
}

#[tokio::test]
async fn mobile_space_gpu_surface_lifecycle_vsync_and_token_relative_lock() {
    let mut phone = Phone::new("gpu-phone", Platform::Ios);
    let mut desktop = Phone::new_desktop("gpu-mac", Platform::MacOs);
    phone.pair(&mut desktop).await;
    let route = phone.route(&desktop).await;
    let token = phone
        .client
        .route_token_for(&route)
        .expect("online route must have token");

    assert!(!phone.client.is_video_surface_attached());
    phone
        .client
        .attach_video_surface(
            MobileNativeSurface::IosMetalLayer { layer_ptr: 0x1000 },
            1179,
            2556,
            3.0,
        )
        .expect("attach headless mobile GPU surface");
    assert!(phone.client.is_video_surface_attached());

    phone
        .client
        .resize_video_surface(2556, 1179, 3.0)
        .expect("resize mobile GPU surface");
    phone.client.set_viewport_transform(ViewportTransform {
        zoom: 2.0,
        pan_x: 0.25,
        pan_y: 0.75,
        magnifier_active: true,
        magnifier_x: 0.5,
        magnifier_y: 0.5,
        magnifier_zoom: 2.2,
    });
    let vblank_before = unbezel_stream_hw::monotonic_now_us();
    phone.client.report_vblank(4_000, 8_333);
    let vsync_sample = phone.client.gpu.vsync.bridge().predict_next_vblank_us();
    let vblank_after = unbezel_stream_hw::monotonic_now_us();
    assert!(vsync_sample.is_live);
    assert_eq!(vsync_sample.refresh_hz, 120);
    assert_eq!(vsync_sample.period_us, 8_333);
    assert!(
        vsync_sample.next_vblank_ts_us >= vblank_before
            && vsync_sample.next_vblank_ts_us <= vblank_after.saturating_add(8_333 * 2),
        "MobileSpace::report_vblank must align next_vblank_ts_us={} into monotonic_now_us() epoch [{vblank_before}, {}]",
        vsync_sample.next_vblank_ts_us,
        vblank_after.saturating_add(8_333 * 2),
    );
    assert_eq!(phone.client.android_external_oes_texture_id(), 0);
    phone
        .client
        .set_android_oes_transform_matrix(IDENTITY_MAT4_F32);

    // Token-addressed relative pointer lock & active input text forwarding.
    phone
        .client
        .set_remote_relative_pointer_lock_by_token(token, true)
        .expect("engage relative pointer lock by token");
    phone
        .client
        .send_remote_input_text_active("hello-gpu".to_owned())
        .expect("send lease-governed InputText on active controlled route");
    phone
        .client
        .set_remote_relative_pointer_lock_by_token(0, false)
        .expect("release relative pointer lock");

    // Synchronous detach enforces NoGpuSubmitAfterDetach before returning.
    phone.client.detach_video_surface_sync();
    assert!(!phone.client.is_video_surface_attached());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mobile_space_bidirectional_device_notifications_and_pause_isolation() {
    let mut phone = Phone::new("android-phone", Platform::Android);
    let mut desktop = Phone::new("mac-desktop", Platform::MacOs);

    phone.pair(&mut desktop).await;
    let _desktop_route = phone.route(&desktop).await;
    let phone_route = desktop.route(&phone).await;

    // Wait briefly for DEVICE_NOTIFY_CAP_PROBE exchange on the newly established QUIC link, then
    // verify Phone -> Desktop delivery via typed Rust API `MobileSpace::publish_device_notification`.
    let from_phone = unbezel_proto::DeviceNotification {
        notification_id: "android-wechat-1".to_owned(),
        app_id: "com.tencent.mm".to_owned(),
        app_name: "微信".to_owned(),
        unread_count: Some(4),
        summary: Some("4 条新消息".to_owned()),
        kind: unbezel_proto::NotificationKind::AppAlert,
        timestamp_ms: 1_765_000_000_100,
    };
    let received_on_desktop = timeout(PATIENCE, async {
        let mut tick = time::interval(Duration::from_millis(120));
        let mut seq = 0u32;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    seq += 1;
                    let mut n = from_phone.clone();
                    n.notification_id = format!("android-wechat-{seq}");
                    phone.client.publish_device_notification(n).unwrap();
                }
                v = desktop.rx.recv() => {
                    let v = v.unwrap();
                    if v["event"] == "device_notification"
                        && v["notification"]["app_id"] == "com.tencent.mm"
                    {
                        return v;
                    }
                }
            }
        }
    })
    .await
    .expect("desktop must receive notification from mobile PersonalSpace peer");
    assert_eq!(received_on_desktop["source"], "android-phone");
    assert_eq!(received_on_desktop["notification"]["app_name"], "微信");
    assert_eq!(received_on_desktop["notification"]["unread_count"], 4);

    // Verify Phone -> Desktop dismissal via typed Rust API.
    let dismiss =
        unbezel_proto::DeviceNotificationDismiss::by_app("com.tencent.mm", 1_765_000_000_200);
    phone.client.dismiss_device_notification(dismiss).unwrap();
    let dismissed_on_desktop = desktop
        .wait("device_notification_dismiss", |v| {
            v["dismiss"]["app_id"] == "com.tencent.mm"
        })
        .await;
    assert_eq!(dismissed_on_desktop["source"], "android-phone");

    // Verify Desktop -> Phone delivery via JSON Request (`publish_device_notification`).
    let from_desktop = unbezel_proto::DeviceNotification {
        notification_id: "mac-build-1".to_owned(),
        app_id: "cli.cargo-build".to_owned(),
        app_name: "Cargo Build".to_owned(),
        unread_count: Some(1),
        summary: Some("构建完成".to_owned()),
        kind: unbezel_proto::NotificationKind::TaskEvent,
        timestamp_ms: 1_765_000_000_300,
    };
    desktop.send(&json!({
        "action": "publish_device_notification",
        "target": phone_route,
        "notification": from_desktop,
    }));
    let received_on_phone = phone
        .wait("device_notification", |v| {
            v["notification"]["notification_id"] == "mac-build-1"
        })
        .await;
    assert_eq!(received_on_phone["source"], "mac-desktop");
    assert_eq!(received_on_phone["notification"]["app_name"], "Cargo Build");
    assert_eq!(received_on_phone["notification"]["summary"], "构建完成");

    // Verify Desktop -> Phone dismissal via JSON Request.
    desktop.send(&json!({
        "action": "dismiss_device_notification",
        "target": phone_route,
        "dismiss": {
            "notification_id": "mac-build-1",
            "app_id": "cli.cargo-build",
            "timestamp_ms": 1_765_000_000_400u64,
        },
    }));
    let dismissed_on_phone = phone
        .wait("device_notification_dismiss", |v| {
            v["dismiss"]["notification_id"] == "mac-build-1"
        })
        .await;
    assert_eq!(dismissed_on_phone["source"], "mac-desktop");

    // Verify pausing the peer in PersonalSpace stops further notification delivery.
    phone.send(&json!({"action": "pause", "fingerprint": desktop.fp, "paused": true}));
    phone
        .wait("roster", |v| {
            v["members"].as_array().unwrap().iter().any(|m| {
                m["fingerprint"] == desktop.fp && m["paused"] == true && m["route"].is_null()
            })
        })
        .await;
    while desktop.rx.try_recv().is_ok() {}
    phone
        .client
        .publish_device_notification(unbezel_proto::DeviceNotification {
            notification_id: "after-pause-1".to_owned(),
            app_id: "com.tencent.mm".to_owned(),
            app_name: "微信".to_owned(),
            unread_count: Some(9),
            summary: Some("paused".to_owned()),
            kind: unbezel_proto::NotificationKind::AppAlert,
            timestamp_ms: 1_765_000_000_500,
        })
        .unwrap();
    time::sleep(Duration::from_millis(200)).await;
    while let Ok(v) = desktop.rx.try_recv() {
        assert_ne!(
            v["event"], "device_notification",
            "paused PersonalSpace peer must never receive notifications: {v}"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mobile_space_remote_control_view_only_token_delta_foreground_probe_wol_and_away_notify() {
    let mut phone = Phone::new("phone-rc", Platform::Ios);
    let mut desktop = Phone::new_desktop("mac-rc", Platform::MacOs);

    // Advertise multi-monitor TLV + WoL MAC TLV from desktop BEFORE pairing.
    let expected_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    let monitors = vec![
        unbezel_proto::MonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
        unbezel_proto::MonitorRect {
            x: 2560,
            y: 0,
            width: 1920,
            height: 1080,
        },
    ];
    crate::advertise_local_v4_tlvs(
        &desktop.client.initial_node,
        &unbezel_proto::DisplaySpec {
            pixel_width: 2560,
            pixel_height: 1440,
            physical_width_mm: 597.0,
            physical_height_mm: 336.0,
            scale_factor: 2.0,
        },
        &monitors,
        &[expected_mac],
    );

    phone.pair(&mut desktop).await;
    let route = phone.route(&desktop).await;

    // 1. Verify roster snapshot carries full displays metadata, route_token, InputText, WoL MACs,
    //    and away_desktop_notifications defaults to false.
    phone.send(&json!({"action": "refresh"}));
    let roster = phone
        .wait("roster", |v| {
            v["members"].as_array().is_some_and(|arr| {
                arr.iter().any(|m| {
                    m["fingerprint"] == desktop.fp && m["route"].as_str() == Some(route.as_str())
                })
            })
        })
        .await;
    assert_eq!(roster["away_desktop_notifications"], false);
    let member = roster["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["fingerprint"] == desktop.fp)
        .unwrap();
    assert_eq!(member["supports_input_text"], true);
    assert_eq!(member["supports_wake_on_lan"], true);
    assert_eq!(member["monitor_count"], 2);
    assert_eq!(member["displays"].as_array().unwrap().len(), 2);
    assert_eq!(member["wol_mac_addrs"][0], "02:11:22:33:44:55");
    let token = member["route_token"]
        .as_u64()
        .expect("non-zero route_token");
    assert_eq!(phone.client.route_token_for(&route), Some(token));

    // 2. Verify SetViewOnly(true) immediately blocks mutations & releases held inputs,
    //    and SetViewOnly(false) restores UU-style token-addressed PointerDelta & InputText.
    phone.client.set_view_only(true);
    assert!(phone.client.is_view_only());
    assert!(
        phone
            .client
            .send_remote_pointer_delta_by_token(token, 15.0, -4.0)
            .is_err()
    );
    assert!(
        phone
            .client
            .send_remote_input_text(&route, "blocked".into())
            .is_err()
    );

    phone.client.set_view_only(false);
    assert!(!phone.client.is_view_only());
    phone
        .client
        .send_remote_pointer_delta_by_token(token, 18.0, -6.0)
        .expect("token delta succeeds when controllable");
    phone
        .client
        .send_remote_relative_mouse_button_by_token(token, MouseButton::Left, true)
        .expect("token relative button down succeeds");
    phone
        .client
        .send_remote_relative_mouse_button_by_token(token, MouseButton::Left, false)
        .expect("token relative button up succeeds");
    phone
        .client
        .send_remote_input_text(&route, "你好手机远控".into())
        .expect("lease-governed InputText succeeds");
    timeout(PATIENCE, async {
        while !desktop.mock.injected_actions().iter().any(|a| {
            matches!(
                a,
                unbezel_platform::mock::InjectedAction::TypeText(s) if s == "你好手机远控"
            )
        }) {
            time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("desktop must receive lease-governed InputText over QUIC");

    // 3. Verify SetAppForeground(false -> true) keeps the healthy connection alive via fast 1.5s
    //    control probe without tearing down the listening port.
    let old_port = phone.client.info()["port"].clone();
    phone.client.set_app_foreground(false).unwrap();
    phone.wait("roster", |v| v["app_foreground"] == false).await;
    phone.client.set_app_foreground(true).unwrap();
    phone.wait("roster", |v| v["app_foreground"] == true).await;
    assert_eq!(
        phone.client.info()["port"],
        old_port,
        "foreground fast probe on healthy link must preserve existing socket/port"
    );
    assert_eq!(phone.route(&desktop).await, route);

    // 4. Verify opt-in away desktop -> mobile notifications: disabled by default, metadata-only
    //    (summary stripped) when enabled.
    let phone_route = desktop.route(&phone).await;
    while phone.rx.try_recv().is_ok() {}
    desktop.send(&json!({
        "action": "publish_device_notification",
        "target": phone_route,
        "notification": {
            "notification_id": "away-1",
            "app_id": "com.apple.Terminal",
            "app_name": "Terminal",
            "summary": "secret body must be stripped",
            "kind": "task_event",
            "timestamp_ms": 1_765_000_000_900u64,
        },
    }));
    let _ = phone
        .wait("device_notification", |v| {
            v["notification"]["notification_id"] == "away-1"
        })
        .await;
    while let Ok(v) = phone.rx.try_recv() {
        assert_ne!(
            v["event"], "away_desktop_notification",
            "away_desktop_notification must be OFF by default"
        );
    }

    phone.send(&json!({"action": "set_away_desktop_notifications", "enabled": true}));
    let _ = phone
        .wait("roster", |v| v["away_desktop_notifications"] == true)
        .await;
    desktop.send(&json!({
        "action": "publish_device_notification",
        "target": phone_route,
        "notification": {
            "notification_id": "away-2",
            "app_id": "com.apple.Terminal",
            "app_name": "Terminal",
            "summary": "secret body must never leak",
            "kind": "task_event",
            "timestamp_ms": 1_765_000_001_000u64,
        },
    }));
    let away_ev = phone
        .wait("away_desktop_notification", |v| {
            v["notification_id"] == "away-2"
        })
        .await;
    assert_eq!(away_ev["app_name"], "Terminal");
    assert!(
        away_ev.get("summary").is_none(),
        "away_desktop_notification must strictly omit message summary/body: {away_ev}"
    );

    // 5. Verify WakeOnLan rejects foreign/unknown fingerprints cleanly.
    phone.send(&json!({
        "action": "wake_on_lan",
        "target_fingerprint": "00".repeat(32),
        "mac_address": "02:11:22:33:44:55",
    }));
    let err_ev = phone
        .wait("error", |v| {
            v["message"].as_str().unwrap_or("").contains("安全拒绝")
        })
        .await;
    assert!(err_ev["message"].as_str().unwrap().contains("个人空间"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn mobile_cross_relay_discovery_two_sided_pair_bootstrap_promotion_and_workspace_gossip() {
    let token_team = "mobile-workspace-relay-token-alpha";
    let token_other = "mobile-workspace-relay-token-stranger";
    let server = unbezel_relay::RelayServer::start(unbezel_relay::ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: unbezel_relay::DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, token_team.to_owned()), (2, token_other.to_owned())],
        tls: unbezel_relay::TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .expect("start in-process RelayServer");
    let control_addr = server.control_addr().to_string();
    let pin = server.tls_sha256_hex().to_owned();

    let mut phone_a = Phone::new("iphone-alice", Platform::Ios);
    let mut phone_b = Phone::new_desktop("mac-bob", Platform::MacOs);
    let mut stranger = Phone::new("pixel-stranger", Platform::Android);

    let enable_prejoin_relay = |dev: &Phone, tok: &str, name: &str| {
        dev.send(&json!({
            "action": "save_relay_config",
            "enabled": true,
            "mode": "custom",
            "control_addr": control_addr,
            "tls_sha256_pin": pin,
            "node_name": name,
            "bearer_token": tok,
            "clear_token": false,
            "on_demand_only": true,
            "auto_upgrade_lan": true,
            "enable_p2p": false,
        }));
    };
    enable_prejoin_relay(&phone_a, token_team, "Team Relay");
    enable_prejoin_relay(&phone_b, token_team, "Team Relay");
    enable_prejoin_relay(&stranger, token_other, "Other Relay");

    // 1. Wait for all 3 nodes to connect presence; verify `phone_a` and `phone_b` discover each
    //    other via `relay_discovered` (without any LAN `nearby`) and NEVER see `stranger`.
    let _ = stranger
        .wait("roster", |v| v["relay"]["state"] == "ready")
        .await;
    let b_code = phone_b.address["code"].as_str().unwrap().to_owned();
    let a_code = phone_a.address["code"].as_str().unwrap().to_owned();

    let a_disc = phone_a
        .wait("roster", |v| {
            v["relay"]["state"] == "ready"
                && v["relay_discovered"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|p| p["fingerprint"] == phone_b.fp))
        })
        .await;
    assert_eq!(a_disc["relay"]["workspace_synced"], false);
    assert_eq!(a_disc["relay"]["sync_clipboard_over_wan"], true);
    assert!(
        !a_disc["relay_discovered"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["fingerprint"] == stranger.fp),
        "cross-account stranger must never appear in relay_discovered"
    );
    let _ = phone_b
        .wait("roster", |v| {
            v["relay"]["state"] == "ready"
                && v["relay_discovered"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|p| p["fingerprint"] == phone_a.fp))
        })
        .await;

    // 2. Verify declining an inbound cross-relay `Pair` request rejects admission cleanly.
    phone_a.send(&json!({
        "action": "pair",
        "code": b_code,
        "relay_fingerprint": phone_b.fp,
    }));
    let pending_decline = phone_b.wait("roster", |v| v["pending"].is_object()).await;
    assert_eq!(pending_decline["pending"]["code"], a_code);
    assert_eq!(
        pending_decline["joined"], false,
        "inbound relay Pair MUST NOT auto-admit before user confirmation"
    );
    phone_b.send(&json!({
        "action": "respond",
        "token": pending_decline["pending"]["token"],
        "accept": false,
    }));
    let _ = phone_a.wait("error", |v| v["message"].is_string()).await;
    let _ = phone_a.wait("roster", |v| v["pairing"] == false).await;
    assert!(!phone_a.client.space.joined());
    assert!(!phone_b.client.space.joined());

    // 3. Perform full two-sided cross-relay `Pair` with approval -> verifies bootstrap promotion
    //    into `PersonalSpace` (`workspace_synced == true`) and live relayed session!
    phone_a.send(&json!({
        "action": "pair",
        "code": b_code,
        "relay_fingerprint": phone_b.fp,
    }));
    let pending_accept = phone_b.wait("roster", |v| v["pending"].is_object()).await;
    assert_eq!(pending_accept["pending"]["code"], a_code);
    phone_b.send(&json!({
        "action": "respond",
        "token": pending_accept["pending"]["token"],
        "accept": true,
    }));

    let joined_a = phone_a
        .wait("roster", |v| {
            v["joined"] == true
                && v["relay"]["workspace_synced"] == true
                && v["members"].as_array().is_some_and(|m| {
                    m.iter()
                        .any(|d| d["fingerprint"] == phone_b.fp && d["route"].is_string())
                })
        })
        .await;
    let joined_b = phone_b
        .wait("roster", |v| {
            v["joined"] == true
                && v["relay"]["workspace_synced"] == true
                && v["members"].as_array().is_some_and(|m| {
                    m.iter()
                        .any(|d| d["fingerprint"] == phone_a.fp && d["route"].is_string())
                })
        })
        .await;
    assert!(
        !joined_a["relay_discovered"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["fingerprint"] == phone_b.fp),
        "paired member must be removed from relay_discovered"
    );
    assert_eq!(
        joined_b["members"][0]["connection_path"], "relay",
        "cross-relay pair session must attach directly over relay"
    );

    // Plaintext bearer token must NEVER appear in `personal-space-v1.json`, while sibling
    // `workspace-relay-secret.json` persists with Unix mode `0600`.
    let roster_raw =
        std::fs::read_to_string(phone_a.dir.path().join("personal-space-v1.json")).unwrap();
    assert!(!roster_raw.contains(token_team));
    let ws_secret_path = phone_a.dir.path().join("workspace-relay-secret.json");
    assert!(ws_secret_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&ws_secret_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "workspace-relay-secret.json must enforce 0600");
    }

    // 4. Spawn a 3rd device `tablet_c` with ZERO manual relay config, pair it on LAN with
    //    `phone_b`, and verify `tablet_c` automatically inherits the workspace relay config &
    //    secret via `PersonalSpace` mTLS gossip and becomes reachable over the relay from `phone_a`!
    let mut tablet_c = Phone::new("ipad-carol", Platform::Ios);
    tablet_c.pair(&mut phone_b).await;

    let c_synced = tablet_c
        .wait("roster", |v| {
            v["joined"] == true
                && v["relay"]["workspace_synced"] == true
                && v["relay"]["enabled"] == true
                && v["relay"]["has_token"] == true
                && v["relay"]["state"] == "ready"
        })
        .await;
    assert_eq!(c_synced["relay"]["control_addr"], control_addr);
    assert_eq!(c_synced["relay"]["node_name"], "Team Relay");
    assert!(!c_synced.to_string().contains(token_team));

    // `phone_a` (never on LAN with `tablet_c`) sees `tablet_c` `wan_reachable` and connects on demand!
    let _ = phone_a
        .wait("roster", |v| {
            v["members"].as_array().is_some_and(|m| {
                m.iter()
                    .any(|d| d["fingerprint"] == tablet_c.fp && d["wan_reachable"] == true)
            })
        })
        .await;
    phone_a.send(&json!({
        "action": "connect_wan_peer",
        "fingerprint": tablet_c.fp,
        "open_stream": false,
    }));
    let a_connected_c = phone_a
        .wait("roster", |v| {
            v["members"].as_array().is_some_and(|m| {
                m.iter()
                    .any(|d| d["fingerprint"] == tablet_c.fp && d["route"].is_string())
            })
        })
        .await;
    let c_entry = a_connected_c["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["fingerprint"] == tablet_c.fp)
        .unwrap();
    assert_eq!(c_entry["connection_path"], "relay");

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn mobile_bootstrap_consumed_on_promotion_purged_on_leave_preserves_existing_workspace_and_resets_pairing_on_abort()
 {
    let pin_r1 = "11".repeat(32);
    let pin_r2 = "22".repeat(32);
    let tok_r1 = "workspace-a-authoritative-token-r1";
    let tok_r2 = "newcomer-bootstrap-draft-token-r2";

    // 1. [Major 4] Existing Workspace A (`host_a` + `peer_a2`) has `counter = 1` relay R1.
    //    Pick `newcomer_n` with `newcomer_n.fp > host_a.fp` so `newcomer_n` would win a `counter = 1`
    //    tie-break if bootstrap promotion raced ahead of `admit()`'s `RelaySync`!
    let mut host_a = Phone::new("ws-host-a", Platform::Ios);
    let mut peer_a2 = Phone::new("ws-peer-a2", Platform::Android);
    host_a.pair(&mut peer_a2).await;

    host_a.send(&json!({
        "action": "import_relay_uri",
        "uri": format!("unbezel-relay://r1-team.example.com:44781?pin={pin_r1}&token={tok_r1}&name=WorkspaceA"),
    }));
    let _ = host_a
        .wait("roster", |v| {
            v["relay"]["workspace_synced"] == true
                && v["relay"]["control_addr"] == "r1-team.example.com:44781"
                && v["relay"]["has_token"] == true
        })
        .await;
    assert!(
        !host_a.dir.path().join("relay-secret.json").exists(),
        "joined ImportRelayUri must store secret exclusively in PersonalSpace, not local bootstrap file"
    );

    let mut newcomer_n = loop {
        let cand = Phone::new("newcomer-n", Platform::Ios);
        if cand.fp > host_a.fp {
            break cand;
        }
    };
    // Configure pre-join local bootstrap relay R2 on `newcomer_n`.
    newcomer_n.send(&json!({
        "action": "import_relay_uri",
        "uri": format!("unbezel-relay://r2-draft.example.com:44781?pin={pin_r2}&token={tok_r2}&name=DraftR2"),
    }));
    let _ = newcomer_n
        .wait("roster", |v| {
            v["relay"]["control_addr"] == "r2-draft.example.com:44781"
                && v["relay"]["has_token"] == true
        })
        .await;
    assert!(newcomer_n.dir.path().join("relay-secret.json").is_file());

    // Pair `newcomer_n` into `host_a` -> `admit()` ingests R1 before post-admit bootstrap check,
    // preserving R1 and consuming/deleting `newcomer_n`'s unused local `relay-secret.json`!
    newcomer_n.pair(&mut host_a).await;
    let n_joined = newcomer_n
        .wait("roster", |v| {
            v["joined"] == true
                && v["relay"]["workspace_synced"] == true
                && v["relay"]["control_addr"] == "r1-team.example.com:44781"
                && v["relay"]["has_token"] == true
        })
        .await;
    assert_eq!(n_joined["relay"]["node_name"], "WorkspaceA");
    assert_eq!(
        host_a.client.space.workspace_relay().unwrap().control_addr,
        "r1-team.example.com:44781"
    );
    assert_eq!(
        newcomer_n.client.space.workspace_relay_secret().as_deref(),
        Some(tok_r1)
    );
    assert!(
        !newcomer_n.dir.path().join("relay-secret.json").exists(),
        "unused local bootstrap relay-secret.json must be purged once joined into workspace with R1"
    );

    // 2. [Blocker 2] Leave Workspace A on `newcomer_n`, then pair into a brand-new Workspace B
    //    (`fresh_b`, no relay) -> Workspace A's endpoint and token MUST NOT leak into Workspace B!
    newcomer_n.send(&json!({ "action": "leave" }));
    let n_left = newcomer_n
        .wait("roster", |v| {
            v["joined"] == false
                && v["relay"]["workspace_synced"] == false
                && v["relay"]["has_token"] == false
        })
        .await;
    assert_eq!(n_left["relay"]["control_addr"], "");
    assert_eq!(n_left["relay"]["enabled"], false);
    assert!(!newcomer_n.dir.path().join("relay-secret.json").exists());
    assert!(
        !newcomer_n
            .dir
            .path()
            .join("workspace-relay-secret.json")
            .exists()
    );

    let mut fresh_b = Phone::new("fresh-ws-b", Platform::Android);
    newcomer_n.pair(&mut fresh_b).await;
    let n_in_b = newcomer_n.wait("roster", |v| v["joined"] == true).await;
    let b_in_b = fresh_b.wait("roster", |v| v["joined"] == true).await;
    assert_eq!(n_in_b["relay"]["workspace_synced"], false);
    assert_eq!(n_in_b["relay"]["has_token"], false);
    assert_eq!(n_in_b["relay"]["control_addr"], "");
    assert_eq!(b_in_b["relay"]["workspace_synced"], false);
    assert_eq!(b_in_b["relay"]["has_token"], false);
    assert!(newcomer_n.client.space.workspace_relay().is_none());
    assert!(fresh_b.client.space.workspace_relay().is_none());
    assert!(fresh_b.client.space.workspace_relay_secret().is_none());

    // 3. [Major 6] Reconfiguring/disabling relay while an outbound cross-relay `Pair` is suspended
    //    waiting for user approval emits `PairFailed { aborted: true }`, resets `pairing = false`,
    //    and allows immediately starting a new `Pair`!
    let live_tok = "abort-pair-reset-live-token";
    let server = unbezel_relay::RelayServer::start(unbezel_relay::ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: unbezel_relay::DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, live_tok.to_owned())],
        tls: unbezel_relay::TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();
    let srv_addr = server.control_addr().to_string();
    let srv_pin = server.tls_sha256_hex().to_owned();

    let mut initiator = Phone::new("abort-init", Platform::Ios);
    let mut responder = Phone::new("abort-resp", Platform::Android);
    for dev in [&initiator, &responder] {
        dev.send(&json!({
            "action": "save_relay_config",
            "enabled": true,
            "mode": "custom",
            "control_addr": srv_addr,
            "tls_sha256_pin": srv_pin,
            "node_name": "AbortTest",
            "bearer_token": live_tok,
            "on_demand_only": true,
            "auto_upgrade_lan": true,
            "enable_p2p": false,
        }));
    }
    let _ = initiator
        .wait("roster", |v| {
            v["relay"]["state"] == "ready"
                && v["relay_discovered"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|p| p["fingerprint"] == responder.fp))
        })
        .await;
    let resp_code = responder.address["code"].as_str().unwrap().to_owned();

    // Start cross-relay `Pair`, wait until `initiator` is `pairing == true` and `responder` holds
    // the pending approval (leaving `initiator` suspended in `admit()`).
    initiator.send(&json!({
        "action": "pair",
        "code": resp_code,
        "relay_fingerprint": responder.fp,
    }));
    let _ = initiator.wait("roster", |v| v["pairing"] == true).await;
    let _ = responder.wait("roster", |v| v["pending"].is_object()).await;

    // Reconfigure/disable relay on `initiator` mid-pair -> must abort outbound pair and reset `pairing == false`!
    initiator.send(&json!({
        "action": "save_relay_config",
        "enabled": false,
        "mode": "custom",
        "control_addr": srv_addr,
        "tls_sha256_pin": srv_pin,
        "node_name": "AbortTest",
        "on_demand_only": true,
        "auto_upgrade_lan": true,
        "enable_p2p": false,
    }));
    let _ = initiator
        .wait("roster", |v| {
            v["pairing"] == false && v["relay"]["enabled"] == false
        })
        .await;

    // Verify `initiator` can immediately start and complete a fresh pair!
    let mut lan_peer = Phone::new("fresh-after-abort", Platform::MacOs);
    initiator.pair(&mut lan_peer).await;
    let _ = initiator.wait("roster", |v| v["joined"] == true).await;

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mobile_bare_leftover_token_is_never_promoted_and_local_pref_toggles_do_not_bump_workspace_relay()
 {
    use crate::wan_relay::{WanRelayConfig, WanRelaySecret, local_relay_to_workspace_input};

    // 1. Even if a disabled/empty config still has a surviving token in `WanRelaySecret`,
    //    `local_relay_to_workspace_input` MUST return `None` so it can never pollute a workspace!
    let empty_disabled_cfg = WanRelayConfig {
        enabled: false,
        ..WanRelayConfig::default()
    };
    let surviving_secret = WanRelaySecret::new("surviving-old-workspace-token").unwrap();
    assert!(
        local_relay_to_workspace_input(&empty_disabled_cfg, &surviving_secret).is_none(),
        "bare surviving token without valid control_addr and tls_sha256_pin must never be promoted"
    );

    // 2. Toggling mobile machine-local preferences (`on_demand_only` / `auto_upgrade_lan`) while
    //    joined must NOT bump `WorkspaceRelayRecord.counter` or re-sign workspace relay!
    let pin = "33".repeat(32);
    let mut phone_a = Phone::new("pref-a", Platform::Ios);
    let mut phone_b = Phone::new("pref-b", Platform::Android);
    phone_a.pair(&mut phone_b).await;

    phone_a.send(&json!({
        "action": "save_relay_config",
        "enabled": false,
        "mode": "custom",
        "control_addr": "198.51.100.77:44781",
        "tls_sha256_pin": pin,
        "node_name": "StableRelay",
        "bearer_token": "stable-workspace-token",
        "on_demand_only": true,
        "auto_upgrade_lan": true,
        "enable_p2p": true,
    }));
    let _ = phone_a
        .wait("roster", |v| {
            v["relay"]["workspace_synced"] == true
                && v["relay"]["control_addr"] == "198.51.100.77:44781"
        })
        .await;
    assert_eq!(phone_a.client.space.workspace_relay().unwrap().counter, 1);

    // Toggle `on_demand_only` -> `false` and `auto_upgrade_lan` -> `false` with `bearer_token: null`.
    phone_a.send(&json!({
        "action": "save_relay_config",
        "enabled": false,
        "mode": "custom",
        "control_addr": "198.51.100.77:44781",
        "tls_sha256_pin": pin,
        "node_name": "StableRelay",
        "on_demand_only": false,
        "auto_upgrade_lan": false,
        "enable_p2p": true,
    }));
    let _ = phone_a
        .wait("roster", |v| {
            v["relay"]["on_demand_only"] == false && v["relay"]["auto_upgrade_lan"] == false
        })
        .await;
    assert_eq!(
        phone_a.client.space.workspace_relay().unwrap().counter,
        1,
        "changing machine-local preferences must not bump WorkspaceRelayRecord counter"
    );
    assert_eq!(
        phone_a.client.space.workspace_relay_secret().as_deref(),
        Some("stable-workspace-token")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn desktop_clipboard_pull_supports_live_and_oneshot_png_with_incremental_dedup() {
    let mut phone = Phone::new("iphone-pull", Platform::Ios);
    let mut mac = Phone::new_desktop("mac-studio", Platform::MacOs);
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    mac.route(&phone).await;

    // 1. Seed a PNG screenshot on the desktop clipboard (Feishu/WeChat screenshot simulation).
    let png_v1 = unbezel_platform::capture::generate_synthetic_png(12, 8).expect("png v1");
    mac.mock.set_local_clipboard("image/png", png_v1.clone());

    // Live pull (simulating AppIntent while MobileSpace has a live connection).
    let live_first = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("live fetch first");
    let digest_v1 = match live_first.status {
        DesktopClipboardFetchStatus::Fetched {
            mime_type,
            bytes,
            digest,
            source_fp,
            ..
        } => {
            assert_eq!(mime_type, "image/png");
            assert_eq!(bytes, png_v1);
            assert_eq!(source_fp, mac.fp.to_ascii_lowercase());
            digest
        }
        other => panic!("expected Fetched PNG on live pull, got {other:?}"),
    };
    assert_eq!(live_first.remaining_eligible, 0);

    // 2. Repeating pull with the known digest returns `Unchanged` with zero image transfer.
    let mut known = HashMap::new();
    known.insert(mac.fp.to_ascii_lowercase(), digest_v1.clone());
    let live_unchanged = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            known.clone(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("live fetch unchanged");
    match live_unchanged.status {
        DesktopClipboardFetchStatus::Unchanged {
            mime_type, digest, ..
        } => {
            assert_eq!(mime_type, "image/png");
            assert_eq!(digest, digest_v1);
        }
        other => panic!("expected Unchanged on repeat pull, got {other:?}"),
    }

    // 3. Cold-start / background oneshot pull after desktop takes a NEW screenshot.
    let png_v2 = unbezel_platform::capture::generate_synthetic_png(20, 10).expect("png v2");
    assert_ne!(png_v1, png_v2);
    mac.mock.set_local_clipboard("image/png", png_v2.clone());

    let id_path = phone.dir.path().join("identity.json");
    let local_info = DeviceInfo::new(
        "iphone-pull".into(),
        "iphone-pull",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );
    let mac_addr: SocketAddr = mac.address["addr"].as_str().unwrap().parse().unwrap();
    let mac_code = mac.address["code"].as_str().unwrap().to_owned();

    // Drop the live mobile client so the oneshot runs as a true cold-start AppIntent!
    drop(phone.client);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let oneshot_fetched = fetch_desktop_clipboard_oneshot_detailed(
        &id_path,
        local_info.clone(),
        ClipboardPullPreference::Auto,
        known.clone(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        vec![(mac_code.clone(), mac_addr)],
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("oneshot fetch v2");
    let digest_v2 = match oneshot_fetched.status {
        DesktopClipboardFetchStatus::Fetched {
            mime_type,
            bytes,
            digest,
            source_fp,
            ..
        } => {
            assert_eq!(mime_type, "image/png");
            assert_eq!(bytes, png_v2);
            assert_ne!(digest, digest_v1);
            assert_eq!(source_fp, mac.fp.to_ascii_lowercase());
            digest
        }
        other => panic!("expected Fetched PNG on oneshot pull, got {other:?}"),
    };

    // 4. Subsequent oneshot pull using cached peer address (no extra_nearby) & updated digest -> Unchanged!
    known.insert(mac.fp.to_ascii_lowercase(), digest_v2.clone());
    let oneshot_unchanged = fetch_desktop_clipboard_oneshot_detailed(
        &id_path,
        local_info.clone(),
        ClipboardPullPreference::Auto,
        known,
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        Vec::new(),
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("oneshot fetch unchanged");
    assert!(matches!(
        oneshot_unchanged.status,
        DesktopClipboardFetchStatus::Unchanged { ref digest, .. } if digest == &digest_v2
    ));

    // 5. Preference `Text` skips PNG-only clipboard -> Empty; once text is copied, fetches text.
    let oneshot_text_only = fetch_desktop_clipboard_oneshot_detailed(
        &id_path,
        local_info.clone(),
        ClipboardPullPreference::Text,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        Vec::new(),
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("oneshot text-only on png clipboard");
    assert_eq!(oneshot_text_only.status, DesktopClipboardFetchStatus::Empty);

    mac.mock
        .set_local_clipboard("text/plain", b"hello from desktop".to_vec());
    let oneshot_text = fetch_desktop_clipboard_oneshot_detailed(
        &id_path,
        local_info,
        ClipboardPullPreference::Text,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        Vec::new(),
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("oneshot text fetch");
    match oneshot_text.status {
        DesktopClipboardFetchStatus::Fetched {
            mime_type, bytes, ..
        } => {
            assert_eq!(mime_type, "text/plain");
            assert_eq!(bytes, b"hello from desktop");
        }
        other => panic!("expected Fetched text, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_clipboard_pull_prefers_fresher_desktop_and_respects_target_filter() {
    let mut phone = Phone::new("iphone-multi", Platform::Ios);
    let mut mac_a = Phone::new_desktop("mac-office", Platform::MacOs);
    let mut win_b = Phone::new_desktop("win-studio", Platform::Windows);

    phone.pair(&mut mac_a).await;
    phone.route(&mac_a).await;
    mac_a.route(&phone).await;

    phone.pair(&mut win_b).await;
    phone.route(&win_b).await;
    win_b.route(&phone).await;

    // Older screenshot on mac_a, newer screenshot on win_b.
    let png_old = unbezel_platform::capture::generate_synthetic_png(8, 8).expect("old png");
    let png_new = unbezel_platform::capture::generate_synthetic_png(16, 12).expect("new png");
    mac_a.mock.set_local_clipboard("image/png", png_old.clone());
    // Trigger hub clipboard change tracking on mac_a, then wait before updating win_b.
    mac_a.send(&json!({"action":"publish"}));
    tokio::time::sleep(Duration::from_millis(120)).await;
    win_b.mock.set_local_clipboard("image/png", png_new.clone());
    win_b.send(&json!({"action":"publish"}));
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Auto target picks the fresher desktop (win_b).
    let freshest = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("freshest pull");
    match freshest.status {
        DesktopClipboardFetchStatus::Fetched {
            bytes, source_fp, ..
        } => {
            assert_eq!(source_fp, win_b.fp.to_ascii_lowercase());
            assert_eq!(bytes, png_new);
        }
        other => panic!("expected win_b fresher screenshot, got {other:?}"),
    }

    // Explicit target query selects mac_a even though win_b is fresher.
    let targeted = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Image,
            HashMap::new(),
            Some("mac-office".to_owned()),
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("targeted pull");
    match targeted.status {
        DesktopClipboardFetchStatus::Fetched {
            bytes, source_fp, ..
        } => {
            assert_eq!(source_fp, mac_a.fp.to_ascii_lowercase());
            assert_eq!(bytes, png_old);
        }
        other => panic!("expected mac_a targeted screenshot, got {other:?}"),
    }

    // Pausing mac_a excludes it from pulls even when explicitly targeted.
    phone.send(&json!({"action":"pause","fingerprint":mac_a.fp,"paused":true}));
    phone
        .wait("roster", |v| {
            v["members"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|m| m["fingerprint"] == mac_a.fp && m["paused"] == true)
            })
        })
        .await;
    let paused = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            Some("mac-office".to_owned()),
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(3),
        )
        .await
        .expect("paused peer pull");
    assert_eq!(paused.status, DesktopClipboardFetchStatus::Offline);
    assert_eq!(paused.remaining_eligible, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_clipboard_pull_ignores_mobile_peers_even_when_targeted() {
    let mut phone = Phone::new("iphone-a", Platform::Ios);
    let mut ipad = Phone::new("ipad-pro", Platform::Ios);
    phone.pair(&mut ipad).await;
    phone.route(&ipad).await;
    ipad.route(&phone).await;

    ipad.mock
        .set_local_clipboard("text/plain", b"mobile-only-secret".to_vec());

    let auto_res = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(3),
        )
        .await
        .expect("auto pull with only mobile peer");
    assert_eq!(auto_res.status, DesktopClipboardFetchStatus::Offline);
    assert_eq!(auto_res.remaining_eligible, 0);

    let targeted_res = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            Some("ipad-pro".to_owned()),
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(3),
        )
        .await
        .expect("targeted pull on mobile peer");
    assert_eq!(targeted_res.status, DesktopClipboardFetchStatus::Offline);
    assert_eq!(targeted_res.remaining_eligible, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oneshot_fallback_never_disconnects_healthy_live_session() {
    let mut phone = Phone::new("iphone-live-guard", Platform::Ios);
    let mut mac = Phone::new_desktop("mac-live-guard", Platform::MacOs);
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    mac.route(&phone).await;

    let mac_addr: SocketAddr = mac.address["addr"].as_str().unwrap().parse().unwrap();
    let mac_code = mac.address["code"].as_str().unwrap().to_owned();
    let local_info = DeviceInfo::new(
        "iphone-live-guard".into(),
        "iphone-live-guard",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    // Even when `exclude_fps` is empty (simulating a timed-out / non-responding live peer),
    // `fetch_desktop_clipboard_oneshot_with_live_guard` MUST refuse to dial `mac` over one-shot
    // so the healthy live session on `phone.client` stays completely intact.
    let fallback = fetch_desktop_clipboard_oneshot_with_live_guard(
        phone.client.identity(),
        phone.client.space(),
        local_info,
        ClipboardPullPreference::Auto,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        vec![(mac_code, mac_addr)],
        HashSet::new(),
        Some(phone.client.clone()),
        Duration::from_secs(3),
    )
    .await
    .expect("oneshot with live guard");
    assert!(
        fallback.live_fps.contains(&mac.fp.to_ascii_lowercase()),
        "live_guard must report healthy live desktop in live_fps"
    );
    assert!(
        fallback.responded_fps.is_empty(),
        "oneshot must not dial a peer that already has a live session"
    );
    assert_eq!(fallback.remaining_eligible, 0);

    // Verify the original live session is still healthy and immediately usable without reconnect.
    let png = unbezel_platform::capture::generate_synthetic_png(10, 10).expect("png");
    mac.mock.set_local_clipboard("image/png", png.clone());
    let live_after = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("live fetch after guarded fallback");
    assert!(matches!(
        live_after.status,
        DesktopClipboardFetchStatus::Fetched { ref bytes, .. } if bytes == &png
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_multi_desktop_pull_does_not_overwrite_with_older_desktop() {
    let mut phone = Phone::new("iphone-dedup", Platform::Ios);
    let mut mac_old = Phone::new_desktop("mac-old", Platform::MacOs);
    let mut win_new = Phone::new_desktop("win-new", Platform::Windows);

    phone.pair(&mut mac_old).await;
    phone.route(&mac_old).await;
    mac_old.route(&phone).await;

    phone.pair(&mut win_new).await;
    phone.route(&win_new).await;
    win_new.route(&phone).await;

    let png_old = unbezel_platform::capture::generate_synthetic_png(8, 8).expect("old");
    let png_new = unbezel_platform::capture::generate_synthetic_png(14, 10).expect("new");
    mac_old.mock.set_local_clipboard("image/png", png_old);
    mac_old.send(&json!({"action":"publish"}));
    tokio::time::sleep(Duration::from_millis(120)).await;
    win_new
        .mock
        .set_local_clipboard("image/png", png_new.clone());
    win_new.send(&json!({"action":"publish"}));
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Pull 1: selects fresher `win_new`, and caller persists only `win_new`'s digest (just like iOS).
    let pull1 = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("pull 1");
    let digest_win = match pull1.status {
        DesktopClipboardFetchStatus::Fetched {
            source_fp,
            bytes,
            digest,
            ..
        } => {
            assert_eq!(source_fp, win_new.fp.to_ascii_lowercase());
            assert_eq!(bytes, png_new);
            digest
        }
        other => panic!("expected win_new on pull 1, got {other:?}"),
    };

    // Pull 2: `win_new` replies `Unchanged` (fresher), `mac_old` replies `Fetched` (older).
    // Must return `Unchanged` from `win_new` and NOT overwrite phone clipboard with `mac_old`!
    let mut known = HashMap::new();
    known.insert(win_new.fp.to_ascii_lowercase(), digest_win);
    let pull2 = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            known.clone(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("pull 2");
    assert!(
        matches!(
            pull2.status,
            DesktopClipboardFetchStatus::Unchanged { ref source_fp, .. }
                if source_fp == &win_new.fp.to_ascii_lowercase()
        ),
        "expected Unchanged from fresher win_new, got {:?}",
        pull2.status
    );

    // Pull 3: user now takes a newer screenshot on `mac_old` -> `mac_old` wins cleanly.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let png_fresh = unbezel_platform::capture::generate_synthetic_png(24, 18).expect("fresh");
    mac_old
        .mock
        .set_local_clipboard("image/png", png_fresh.clone());
    mac_old.send(&json!({"action":"publish"}));
    tokio::time::sleep(Duration::from_millis(40)).await;

    let pull3 = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            known,
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("pull 3");
    assert!(
        matches!(
            pull3.status,
            DesktopClipboardFetchStatus::Fetched { ref source_fp, ref bytes, .. }
                if source_fp == &mac_old.fp.to_ascii_lowercase() && bytes == &png_fresh
        ),
        "expected fresher mac_old on pull 3, got {:?}",
        pull3.status
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn oneshot_large_png_survives_interleaved_heartbeats_and_ignores_shelf_files() {
    let dir = tempfile::tempdir().unwrap();
    let srv_id = NodeIdentity::generate("desktop-srv").unwrap();
    let cli_id = NodeIdentity::generate("ios-cli").unwrap();
    let srv_dev = DeviceInfo::new(
        "desktop-srv".into(),
        "desktop-srv",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let cli_dev = DeviceInfo::new(
        "ios-cli".into(),
        "ios-cli",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );
    let (srv_node, srv_port) = listen(&srv_dev, &srv_id).unwrap();
    let (cli_node, _) = listen(&cli_dev, &cli_id).unwrap();
    let srv_addr: SocketAddr = ([127, 0, 0, 1], srv_port).into();

    // Build a 3 MiB pseudo-random PNG-prefixed payload so it spans many QUIC frames and cannot be
    // compressed away to one packet.
    let mut big_png = Vec::with_capacity(3 * 1024 * 1024);
    big_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    while big_png.len() < 3 * 1024 * 1024 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        big_png.extend_from_slice(&state.to_le_bytes());
    }
    let expected_bytes = big_png.clone();
    let expected_digest = clipboard_pull::compute_clipboard_digest("image/png", &big_png);

    let shelf_src = dir.path().join("unsolicited-shelf.bin");
    std::fs::write(&shelf_src, b"must never be materialized by clipboard pull").unwrap();

    let server_task = tokio::spawn(async move {
        let srv_session = srv_node
            .accept()
            .await
            .expect("accept")
            .expect("accepted session");
        let msg = srv_session
            .recv_control()
            .await
            .expect("recv")
            .expect("req");
        let ControlMessage::TableSyncRequest { circle_id } = msg else {
            panic!("expected TableSyncRequest, got {msg:?}");
        };
        let req = ClipboardPullRequest::parse(&circle_id).expect("parse pull req");
        let offer_id = clipboard_pull::pull_payload_id(req.nonce);

        // Interleave an unsolicited ShelfFile bulk stream BEFORE the real clipboard payload,
        // plus continuous Heartbeats during the 3 MiB bulk stream transfer.
        let _ = srv_session
            .send_shelf_file_bulk(PayloadId(999), "evil.bin".to_owned(), &shelf_src)
            .await;

        let hb_session = srv_session.clone();
        let hb_task = tokio::spawn(async move {
            for i in 1..=12u64 {
                let _ = hb_session
                    .send_control(&ControlMessage::Heartbeat { sent_at_ms: i * 10 })
                    .await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let bulk_session = srv_session.clone();
        let bulk_task = tokio::spawn(async move {
            let _ = bulk_session
                .send_clipboard_bulk_confirmed(offer_id, "image/png".to_owned(), &big_png)
                .await;
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        let header = ClipboardPullHeader::Ok {
            nonce: req.nonce,
            digest: expected_digest,
            mime_type: "image/png".to_owned(),
            byte_len: (3 * 1024 * 1024) as u64,
            age_ms: Some(120),
        };
        srv_session
            .send_control(&ControlMessage::TableSyncRequest {
                circle_id: header.encode(),
            })
            .await
            .expect("send header");

        let _ = tokio::join!(hb_task, bulk_task);
        // Keep the server endpoint and session alive until the client finishes reading and closes
        // the session (instead of a fixed sleep that can race under loaded CI runners).
        let _ = tokio::time::timeout(Duration::from_secs(12), srv_session.closed()).await;
    });

    let cli_session = cli_node
        .connect_personal(srv_addr, PersonalLink::Resume)
        .await
        .expect("connect");
    let res = pull_clipboard_on_session(
        &cli_session,
        ClipboardPullPreference::Auto,
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        Instant::now() + Duration::from_secs(10),
    )
    .await
    .expect("large PNG pull must succeed despite interleaved heartbeats and shelf file");
    match res {
        ClipboardPullResult::Fetched {
            mime_type,
            bytes,
            age_ms,
            ..
        } => {
            assert_eq!(mime_type, "image/png");
            assert_eq!(bytes.len(), expected_bytes.len());
            assert_eq!(bytes, expected_bytes);
            assert_eq!(age_ms, Some(120));
        }
        other => panic!("expected Fetched 3 MiB PNG, got {other:?}"),
    }
    assert!(
        !dir.path().join("evil.bin").exists(),
        "unsolicited ShelfFile must never be written to disk"
    );

    cli_session.close("done");
    let _ = server_task.await;
}

struct RealDesktopNode {
    hub: DeskHubHandle,
    mock: MockPlatform,
    fp: String,
    code: String,
    addr: SocketAddr,
    _dir: tempfile::TempDir,
    _accept_task: tokio::task::JoinHandle<()>,
}

impl RealDesktopNode {
    fn open_from_dir(name: &str, platform: Platform, dir: tempfile::TempDir) -> Self {
        let (identity, space) = MobileSpace::load(&dir.path().join("identity.json"), name).unwrap();
        let fp = identity.fingerprint().full_hex();
        let code = identity.fingerprint().short_code();
        let local = DeviceInfo::new(
            name.into(),
            name,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let (mock, bundle) = MockPlatform::create();
        let (services, _) = crate::split_platform_bundle(bundle).unwrap();
        let inbox = dir.path().join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let mut config = HubConfig::new(Edge::Right, inbox);
        config.personal_space = Some(space.clone());
        config.poll_local_clipboard = true;
        config.file_clipboard = true;
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel();
        let hub = DeskHubRuntime::spawn(local.clone(), services, ev_rx, config).unwrap();
        let (node, port) = listen(&local, &identity).unwrap();
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();

        let hub_client = hub.client();
        let space_clone = space;
        let local_clone = local;
        let accept_task = tokio::spawn(async move {
            while let Ok(Some(session)) = node.accept().await {
                if let Ok(admitted) = admit(&local_clone, &space_clone, session).await {
                    let _ = hub_client.send(HubCommand::AddPeer {
                        session: admitted,
                        preferred_edge: Some(Edge::Left),
                        origin_mm: None,
                    });
                }
            }
        });

        Self {
            hub,
            mock,
            fp,
            code,
            addr,
            _dir: dir,
            _accept_task: accept_task,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_file_fallback_respects_file_clipboard_switch() {
    let mut phone = Phone::new("iphone-file-gate", Platform::Ios);
    let mut mac = Phone::new_desktop("mac-file-gate", Platform::MacOs);
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    mac.route(&phone).await;

    let img_dir = tempfile::tempdir().unwrap();
    let png_path = img_dir.path().join("finder-copy.png");
    let png_bytes = unbezel_platform::capture::generate_synthetic_png(12, 12).expect("png");
    std::fs::write(&png_path, &png_bytes).unwrap();
    mac.mock.copy_files(vec![png_path]);

    // By default `HubConfig::file_clipboard` is enabled -> single PNG file fallback works.
    let allowed = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("pull with file_clipboard enabled");
    assert!(matches!(
        allowed.status,
        DesktopClipboardFetchStatus::Fetched { ref bytes, ref mime_type, .. }
            if mime_type == "image/png" && bytes == &png_bytes
    ));

    // Disable file_clipboard on the desktop hub -> single PNG file fallback MUST be blocked!
    let (reply_tx, reply_rx) = oneshot::channel();
    mac.client
        .tx
        .send(ActorCmd::SnapshotLiveClipboardPeers { reply: reply_tx })
        .unwrap();
    let (mac_hub, _) = reply_rx.await.unwrap();
    mac_hub
        .send(HubCommand::SetFileClipboard { enabled: false })
        .expect("disable file_clipboard");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let blocked = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("pull with file_clipboard disabled");
    assert_eq!(
        blocked.status,
        DesktopClipboardFetchStatus::Empty,
        "disabling file_clipboard must block Finder/Explorer single-image file fallback"
    );

    // Inline screenshots MUST continue working even when file_clipboard is disabled.
    let inline_png = unbezel_platform::capture::generate_synthetic_png(18, 10).expect("inline");
    mac.mock
        .set_local_clipboard("image/png", inline_png.clone());
    let inline_res = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("inline screenshot pull with file_clipboard disabled");
    assert!(matches!(
        inline_res.status,
        DesktopClipboardFetchStatus::Fetched { ref bytes, .. } if bytes == &inline_png
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_multi_desktop_cold_start_tracks_freshness_without_publish() {
    // 1. Pair phone with two desktops using real signed PersonalSpace pairing.
    let mut phone = Phone::new("iphone-cold", Platform::Ios);
    let mut mac_a = Phone::new_desktop("mac-yesterday", Platform::MacOs);
    let mut win_b = Phone::new_desktop("win-today", Platform::Windows);
    phone.pair(&mut mac_a).await;
    phone.route(&mac_a).await;
    mac_a.route(&phone).await;
    phone.pair(&mut win_b).await;
    phone.route(&win_b).await;
    win_b.route(&phone).await;

    let phone_dir = phone.dir;
    let mac_dir = mac_a.dir;
    let win_dir = win_b.dir;
    drop(phone.client);
    drop(mac_a.client);
    drop(win_b.client);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 2. Reopen both desktops as real `DeskHubRuntime`s (`poll_local_clipboard = true`, 0 peers!).
    let desk_a = RealDesktopNode::open_from_dir("mac-yesterday", Platform::MacOs, mac_dir);
    let desk_b = RealDesktopNode::open_from_dir("win-today", Platform::Windows, win_dir);

    // Pre-populate desk_a before baseline (yesterday's screenshot) so desk_a has unknown age,
    // wait for baseline tick, then take a fresh screenshot ONLY on desk_b with 0 peers & 0 publish!
    let png_old = unbezel_platform::capture::generate_synthetic_png(8, 8).expect("old");
    let png_recent = unbezel_platform::capture::generate_synthetic_png(20, 14).expect("recent");
    desk_a.mock.set_local_clipboard("image/png", png_old);
    tokio::time::sleep(Duration::from_millis(450)).await;
    desk_b
        .mock
        .set_local_clipboard("image/png", png_recent.clone());
    tokio::time::sleep(Duration::from_millis(450)).await;

    let phone_id_path = phone_dir.path().join("identity.json");
    let local_info = DeviceInfo::new(
        "iphone-cold".into(),
        "iphone-cold",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    let first = fetch_desktop_clipboard_oneshot_detailed(
        &phone_id_path,
        local_info.clone(),
        ClipboardPullPreference::Auto,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        vec![
            (desk_a.code.clone(), desk_a.addr),
            (desk_b.code.clone(), desk_b.addr),
        ],
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("cold start multi-desktop pull");
    let digest_b = match first.status {
        DesktopClipboardFetchStatus::Fetched {
            source_fp,
            bytes,
            digest,
            age_ms,
            ..
        } => {
            assert_eq!(source_fp, desk_b.fp.to_ascii_lowercase());
            assert_eq!(bytes, png_recent);
            assert!(
                age_ms.is_some(),
                "disconnected poller must record real age_ms"
            );
            digest
        }
        other => panic!("expected fresher desk_b from disconnected poll, got {other:?}"),
    };

    // Repeating cold-start pull with desk_b's digest returns `Unchanged` from desk_b (not desk_a!).
    let mut known = HashMap::new();
    known.insert(desk_b.fp.to_ascii_lowercase(), digest_b);
    let second = fetch_desktop_clipboard_oneshot_detailed(
        &phone_id_path,
        local_info,
        ClipboardPullPreference::Auto,
        known,
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        Vec::new(),
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("second cold start pull");
    assert!(
        matches!(
            second.status,
            DesktopClipboardFetchStatus::Unchanged { ref source_fp, .. }
                if source_fp == &desk_b.fp.to_ascii_lowercase()
        ),
        "expected Unchanged from fresher desk_b, got {:?}",
        second.status
    );
    let _ = desk_a.hub.shutdown().await;
    let _ = desk_b.hub.shutdown().await;
}

#[test]
fn merge_desktop_clipboard_reports_normalizes_delayed_passes_and_treats_blocked_as_terminal() {
    let t0 = clipboard_monotonic_now_ms();
    let pass1_a = DesktopClipboardFetchReport {
        status: DesktopClipboardFetchStatus::Fetched {
            mime_type: "image/png".to_owned(),
            bytes: vec![1, 2, 3],
            digest: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            source_fp: "fp-a".to_owned(),
            source_name: "Mac-A".to_owned(),
            age_ms: Some(1_000),
            copied_at_ms: normalize_copied_at_ms(Some(1_000), t0),
        },
        responded_fps: vec!["fp-a".to_owned()],
        live_fps: vec!["fp-a".to_owned()],
        remaining_eligible: 1,
    };
    // Pass 2 finishes 2,000 ms later with raw age 2,500 ms -> copied at t0 - 500 (500 ms newer than A!).
    let pass2_b = DesktopClipboardFetchReport {
        status: DesktopClipboardFetchStatus::Unchanged {
            mime_type: "image/png".to_owned(),
            digest: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            byte_len: 1024,
            source_fp: "fp-b".to_owned(),
            source_name: "Win-B".to_owned(),
            age_ms: Some(2_500),
            copied_at_ms: normalize_copied_at_ms(Some(2_500), t0 + 2_000),
        },
        responded_fps: vec!["fp-b".to_owned()],
        live_fps: Vec::new(),
        remaining_eligible: 0,
    };
    let merged = merge_desktop_clipboard_reports(pass1_a.clone(), pass2_b);
    assert!(
        matches!(
            merged.status,
            DesktopClipboardFetchStatus::Unchanged { ref source_fp, .. } if source_fp == "fp-b"
        ),
        "normalized monotonic timeline must pick fresher delayed pass B (Unchanged) over older pass A, got {:?}",
        merged.status
    );

    // Blocked in pass 2 is terminal and MUST NOT deliver pass 1 content.
    let pass2_blocked = DesktopClipboardFetchReport {
        status: DesktopClipboardFetchStatus::Blocked,
        responded_fps: Vec::new(),
        live_fps: Vec::new(),
        remaining_eligible: 0,
    };
    let merged_blocked = merge_desktop_clipboard_reports(pass1_a, pass2_blocked);
    assert_eq!(merged_blocked.status, DesktopClipboardFetchStatus::Blocked);
    assert_eq!(merged_blocked.remaining_eligible, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oneshot_live_guard_fails_closed_when_actor_unavailable_and_coordinates_leases() {
    let mut phone = Phone::new("iphone-lease", Platform::Ios);
    let mut mac = Phone::new_desktop("mac-lease", Platform::MacOs);
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    mac.route(&phone).await;

    let mac_fp_lower = mac.fp.to_ascii_lowercase();
    let mac_addr: SocketAddr = mac.address["addr"].as_str().unwrap().parse().unwrap();
    let mac_code = mac.address["code"].as_str().unwrap().to_owned();
    let local_info = DeviceInfo::new(
        "iphone-lease".into(),
        "iphone-lease",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    // 1. Acquire a lease while `mac` has a live route -> `mac` must be classified `busy_or_live`.
    let lease_live = phone
        .client
        .acquire_oneshot_clipboard_lease(vec![mac_fp_lower.clone()])
        .await
        .expect("lease query succeeds");
    assert!(lease_live.acquired.is_empty());
    assert!(lease_live.busy_or_live.contains(&mac_fp_lower));
    drop(lease_live);

    // 2. If the `MobileSpace` actor is stopped/unreachable, `live_guard` MUST fail closed and
    //    dial ZERO peers (never assuming an empty live set).
    let (stopped_tx, stopped_rx) = mpsc::unbounded_channel();
    drop(stopped_rx);
    let mut dead_guard = phone.client.clone();
    dead_guard.tx = stopped_tx;
    let mac_png = unbezel_platform::capture::generate_synthetic_png(10, 10).expect("png");
    mac.mock.set_local_clipboard("image/png", mac_png);
    let fail_closed = fetch_desktop_clipboard_oneshot_with_live_guard(
        phone.client.identity(),
        phone.client.space(),
        local_info,
        ClipboardPullPreference::Auto,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        vec![(mac_code, mac_addr)],
        HashSet::new(),
        Some(dead_guard),
        Duration::from_secs(3),
    )
    .await
    .expect("fail-closed call returns report");
    assert!(
        fail_closed.responded_fps.is_empty(),
        "unreachable live_guard actor must fail closed and dial zero peers"
    );
    assert!(
        fail_closed.live_fps.contains(&mac_fp_lower),
        "unreachable live_guard must treat eligible peers as potentially live"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_live_route_is_probed_evicted_and_eligible_for_fallback() {
    let mut phone = Phone::new("iphone-stale", Platform::Ios);
    let mut mac = Phone::new_desktop("mac-stale", Platform::MacOs);
    phone.pair(&mut mac).await;
    phone.route(&mac).await;
    mac.route(&phone).await;

    // Simulate desktop terminating/restarting on a new port while mobile still holds a route.
    drop(mac.client);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let report = phone
        .client
        .fetch_desktop_clipboard(
            ClipboardPullPreference::Auto,
            HashMap::new(),
            None,
            MAX_CLIPBOARD_PULL_BYTES,
            Duration::from_secs(2),
        )
        .await
        .expect("live fetch against dead route");
    assert!(
        report.live_fps.is_empty(),
        "confirmed-dead live route must be evicted from live_fps, got {:?}",
        report.live_fps
    );
    assert_eq!(
        report.remaining_eligible, 1,
        "evicted stale route must remain eligible so cached/Bonjour fallback can recover it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnecting_desktop_preserves_disconnected_clipboard_timestamp() {
    // Pair phone + two desktops (`mac_a`, `win_b`), then reopen both as real `DeskHubRuntime`s
    // with `poll_local_clipboard = true`.
    let mut phone = Phone::new("iphone-reconn", Platform::Ios);
    let mut mac_a = Phone::new_desktop("mac-reconn-a", Platform::MacOs);
    let mut win_b = Phone::new_desktop("win-reconn-b", Platform::Windows);
    phone.pair(&mut mac_a).await;
    phone.route(&mac_a).await;
    mac_a.route(&phone).await;
    phone.pair(&mut win_b).await;
    phone.route(&win_b).await;
    win_b.route(&phone).await;

    let phone_dir = phone.dir;
    let mac_dir = mac_a.dir;
    let win_dir = win_b.dir;
    drop(phone.client);
    drop(mac_a.client);
    drop(win_b.client);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let desk_a = RealDesktopNode::open_from_dir("mac-reconn-a", Platform::MacOs, mac_dir);
    let desk_b = RealDesktopNode::open_from_dir("win-reconn-b", Platform::Windows, win_dir);
    let phone_id_path = phone_dir.path().join("identity.json");
    let local_info = DeviceInfo::new(
        "iphone-reconn".into(),
        "iphone-reconn",
        Platform::Ios,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    // 1. Wait for startup baseline, then serve an initial pull from desk_a (so desk_a has a
    //    previously observed meta_seq, then disconnects when oneshot closes).
    tokio::time::sleep(Duration::from_millis(400)).await;
    let png_a0 = unbezel_platform::capture::generate_synthetic_png(6, 6).expect("a0");
    desk_a.mock.set_local_clipboard("image/png", png_a0);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = fetch_desktop_clipboard_oneshot_detailed(
        &phone_id_path,
        local_info.clone(),
        ClipboardPullPreference::Auto,
        HashMap::new(),
        Some("mac-reconn-a".to_owned()),
        MAX_CLIPBOARD_PULL_BYTES,
        vec![(desk_a.code.clone(), desk_a.addr)],
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("initial pull on desk_a");

    // 2. While BOTH desktops are disconnected: desk_a copies FIRST (older), then desk_b copies LATER (newer).
    let png_a_older = unbezel_platform::capture::generate_synthetic_png(10, 8).expect("a_older");
    desk_a.mock.set_local_clipboard("image/png", png_a_older);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let png_b_newer = unbezel_platform::capture::generate_synthetic_png(18, 14).expect("b_newer");
    desk_b
        .mock
        .set_local_clipboard("image/png", png_b_newer.clone());
    tokio::time::sleep(Duration::from_millis(450)).await;

    // 3. Reconnect a live phone ONLY to desk_a so desk_a's connected poller observes its new
    //    metadata sequence AFTER desk_b's copy. Its OS-sequence timestamp must NOT reset!
    let (reconn_id, reconn_space) = MobileSpace::load(&phone_id_path, "iphone-reconn").unwrap();
    let (reconn_node, _) = listen(&local_info, &reconn_id).unwrap();
    let live_sess = reconn_node
        .connect_personal(desk_a.addr, PersonalLink::Resume)
        .await
        .expect("reconnect to desk_a");
    let live_sess = admit(&local_info, &reconn_space, live_sess)
        .await
        .expect("admit on desk_a");
    // Give desk_a's connected clipboard poller time to observe its new metadata sequence.
    tokio::time::sleep(Duration::from_millis(500)).await;
    live_sess.close("reconnect check done");
    reconn_node.close("done");
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 4. Pull from BOTH desktops: desk_b MUST still win because desk_a's copy was earlier and
    //    reconnecting desk_a did NOT reset its freshness timestamp!
    let res = fetch_desktop_clipboard_oneshot_detailed(
        &phone_id_path,
        local_info,
        ClipboardPullPreference::Auto,
        HashMap::new(),
        None,
        MAX_CLIPBOARD_PULL_BYTES,
        vec![
            (desk_a.code.clone(), desk_a.addr),
            (desk_b.code.clone(), desk_b.addr),
        ],
        HashSet::new(),
        Duration::from_secs(5),
    )
    .await
    .expect("pull after desk_a reconnect");
    assert!(
        matches!(
            res.status,
            DesktopClipboardFetchStatus::Fetched { ref source_fp, ref bytes, .. }
                if source_fp == &desk_b.fp.to_ascii_lowercase() && bytes == &png_b_newer
        ),
        "reconnecting desk_a must not reset its disconnected copy timestamp; expected desk_b, got {:?}",
        res.status
    );

    let _ = desk_a.hub.shutdown().await;
    let _ = desk_b.hub.shutdown().await;
}
