//! Persistence golden compatibility tests for `PersonalSpace` on-disk schema (`v1` / `v0.3.0`).
//!
//! Ensures upgrading desktop/mobile builds can always reopen historical persisted rosters (including
//! minimal pre-v0.3.0 files omitting newer `#[serde(default)]` fields) while rejecting tampered,
//! wrong-owner, oversized, or unsupported-version files fail-closed.

use serde_json::{Value, json};
use tokio::time::timeout;
use unbezel_proto::{DeviceCapabilities, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::personal::{PersonalSpace, WorkspaceRelayInput, relay_token_blake3};
use unbezel_transport::{NodeIdentity, PersonalLink, QuicConfig, QuicNode, TrustStore};

#[test]
#[allow(clippy::too_many_lines)]
fn personal_space_opens_minimal_legacy_v1_and_v0_3_0_storage_and_rejects_tampered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let identity = NodeIdentity::generate("golden-mac").expect("identity");
    let owner = identity.fingerprint().full_hex();

    // 1. Pre-v0.3.0 minimal v1 JSON omitting optional #[serde(default)] fields
    //    (`reports`, `positions`, `layout_clock`, `portal_slots`).
    let legacy_path = dir.path().join("legacy-v1.json");
    let legacy_doc = json!({
        "version": 1,
        "owner": owner,
        "records": {},
        "paused": {},
        "receipts": {}
    });
    std::fs::write(
        &legacy_path,
        serde_json::to_vec_pretty(&legacy_doc).expect("serialize legacy"),
    )
    .expect("write legacy");
    let opened = PersonalSpace::open(legacy_path, identity.clone()).expect("open legacy v1");
    assert!(!opened.joined());
    assert!(!opened.is_blocked());
    assert!(opened.devices().is_empty());

    // 2. Full v0.3.0 JSON including unknown extra fields (forward-compatible tolerance)
    let full_path = dir.path().join("v030-full.json");
    let full_doc = json!({
        "version": 1,
        "owner": owner,
        "reports": [],
        "positions": [],
        "layout_clock": 42,
        "portal_slots": [],
        "records": {},
        "paused": {},
        "receipts": {},
        "future_reserved_field": { "enabled": true }
    });
    std::fs::write(
        &full_path,
        serde_json::to_vec_pretty(&full_doc).expect("serialize v030"),
    )
    .expect("write v030");
    let opened_v030 = PersonalSpace::open(full_path, identity.clone()).expect("open v0.3.0");
    assert!(!opened_v030.joined());
    assert!(opened_v030.workspace_relay().is_none());
    assert!(opened_v030.workspace_relay_secret().is_none());
    assert!(opened_v030.workspace_relay_endpoint().is_none());

    // 3. Wrong schema version must fail closed.
    let bad_ver_path = dir.path().join("bad-version.json");
    std::fs::write(
        &bad_ver_path,
        serde_json::to_vec(&json!({
            "version": 99,
            "owner": owner,
            "records": {},
            "paused": {},
            "receipts": {}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        PersonalSpace::open(bad_ver_path, identity.clone()).is_err(),
        "unsupported storage version must fail closed"
    );

    // 4. Mismatched owner identity must fail closed.
    let wrong_owner_path = dir.path().join("wrong-owner.json");
    std::fs::write(
        &wrong_owner_path,
        serde_json::to_vec(&json!({
            "version": 1,
            "owner": "0".repeat(64),
            "records": {},
            "paused": {},
            "receipts": {}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        PersonalSpace::open(wrong_owner_path, identity.clone()).is_err(),
        "mismatched owner fingerprint must fail closed"
    );

    // 5. Unknown revocation receipt without matching removal record must fail closed.
    let bad_receipt_path = dir.path().join("forged-receipt.json");
    std::fs::write(
        &bad_receipt_path,
        serde_json::to_vec(&json!({
            "version": 1,
            "owner": owner,
            "records": {},
            "paused": {},
            "receipts": {
                "forged-removal-id": {
                    owner: {
                        "admission": "fake-admission",
                        "signature": "AAAA"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        PersonalSpace::open(bad_receipt_path, identity.clone()).is_err(),
        "forged revocation receipt must fail closed"
    );

    // 6. Oversized storage file (> 2 MiB ceiling) must fail closed before JSON parsing.
    let huge_path = dir.path().join("oversized.json");
    std::fs::write(&huge_path, vec![b' '; 2 * 1024 * 1024 + 16]).unwrap();
    assert!(
        PersonalSpace::open(huge_path, identity).is_err(),
        "oversized storage file must fail closed"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn personal_space_workspace_relay_persists_zero_plaintext_0600_secret_and_rejects_tampering()
{
    let dir = tempfile::tempdir().expect("tempdir");
    let mac_dir = dir.path().join("mac");
    let win_dir = dir.path().join("win");
    std::fs::create_dir_all(&mac_dir).unwrap();
    std::fs::create_dir_all(&win_dir).unwrap();

    let id_mac = NodeIdentity::generate("golden-relay-mac").unwrap();
    let id_win = NodeIdentity::generate("golden-relay-win").unwrap();
    let info_mac = DeviceInfo::new(
        "golden-relay-mac".into(),
        "Golden Mac",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 14.0, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let info_win = DeviceInfo::new(
        "golden-relay-win".into(),
        "Golden Win",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    );

    let mac_roster_path = mac_dir.join("personal-space-v1.json");
    let win_roster_path = win_dir.join("personal-space-v1.json");
    let space_mac = PersonalSpace::open(mac_roster_path.clone(), id_mac.clone()).unwrap();
    let space_win = PersonalSpace::open(win_roster_path.clone(), id_win.clone()).unwrap();

    let node_mac = QuicNode::bind(
        "127.0.0.1:0".parse().unwrap(),
        info_mac.clone(),
        id_mac.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )
    .unwrap();
    let node_win = QuicNode::bind(
        "127.0.0.1:0".parse().unwrap(),
        info_win.clone(),
        id_win.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )
    .unwrap();

    let (sa, sb) = tokio::join!(
        node_mac.connect_personal(node_win.local_addr().unwrap(), PersonalLink::Pair),
        node_win.accept()
    );
    let (sa, sb) = (sa.unwrap(), sb.unwrap().unwrap());
    timeout(std::time::Duration::from_secs(10), async {
        tokio::try_join!(
            space_mac.admit(&sa, &info_mac),
            space_win.admit(&sb, &info_win)
        )
    })
    .await
    .expect("pair timeout")
    .expect("pair admit");
    sa.close("done pairing");
    sb.close("done pairing");

    // Before configuring workspace relay, v1 JSON omits `workspace_relay` entirely.
    let pre_relay_json: Value =
        serde_json::from_slice(&std::fs::read(&mac_roster_path).unwrap()).unwrap();
    assert_eq!(pre_relay_json["version"], 1);
    assert!(pre_relay_json.get("workspace_relay").is_none());

    let raw_secret = "golden-super-secret-bearer-token-2027";
    let pin = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    space_mac
        .set_workspace_relay(WorkspaceRelayInput {
            enabled: true,
            mode: "custom".to_owned(),
            control_addr: "relay.example.com:44781".to_owned(),
            tls_sha256_pin: pin.to_owned(),
            node_name: "Golden Relay".to_owned(),
            enable_p2p: true,
            bearer_token: Some(raw_secret.to_owned()),
            clear_token: false,
        })
        .expect("set_workspace_relay");

    // 1. Verify `personal-space-v1.json` stays version 1 and contains ZERO plaintext bearer_token.
    let roster_raw = std::fs::read_to_string(&mac_roster_path).unwrap();
    assert!(
        !roster_raw.contains(raw_secret),
        "plaintext bearer_token must NEVER appear in personal-space-v1.json"
    );
    let roster_doc: Value = serde_json::from_str(&roster_raw).unwrap();
    assert_eq!(roster_doc["version"], 1);
    assert_eq!(
        roster_doc["workspace_relay"]["body"]["token_blake3"].as_str(),
        Some(relay_token_blake3(raw_secret).as_str())
    );
    assert!(
        roster_doc["workspace_relay"]["body"]
            .get("bearer_token")
            .is_none()
    );

    // 2. Verify sibling `workspace-relay-secret.json` exists with Unix 0600 permissions and digest.
    let secret_path = mac_dir.join("workspace-relay-secret.json");
    assert!(secret_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secret_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "workspace-relay-secret.json must enforce 0600 permissions, got {mode:o}"
        );
    }
    let secret_doc: Value = serde_json::from_slice(&std::fs::read(&secret_path).unwrap()).unwrap();
    assert_eq!(secret_doc["bearer_token"].as_str(), Some(raw_secret));
    assert_eq!(
        secret_doc["token_blake3"].as_str(),
        Some(relay_token_blake3(raw_secret).as_str())
    );

    // 3. Reopening restores both signed record and verified secret cleanly.
    let reopened = PersonalSpace::open(mac_roster_path.clone(), id_mac.clone()).unwrap();
    let view = reopened.workspace_relay().expect("workspace_relay view");
    assert!(view.enabled);
    assert_eq!(view.mode, "custom");
    assert_eq!(view.control_addr, "relay.example.com:44781");
    assert_eq!(view.tls_sha256_pin, pin);
    assert_eq!(view.node_name, "Golden Relay");
    assert!(view.enable_p2p);
    assert!(view.has_token);
    assert_eq!(view.counter, 1);
    assert_eq!(
        reopened.workspace_relay_secret().as_deref(),
        Some(raw_secret)
    );
    let ep = reopened
        .workspace_relay_endpoint()
        .expect("validated endpoint");
    assert_eq!(ep.control_addr, "relay.example.com:44781");
    assert_eq!(ep.tls_sha256_pin, pin);
    assert_eq!(ep.bearer_token, raw_secret);

    // 4. Tampering signed record body in `personal-space-v1.json` must fail closed on open.
    let tampered_rec_dir = dir.path().join("tampered_rec");
    std::fs::create_dir_all(&tampered_rec_dir).unwrap();
    let mut bad_roster = roster_doc.clone();
    bad_roster["workspace_relay"]["body"]["control_addr"] = json!("evil.example.com:44781");
    let tampered_rec_path = tampered_rec_dir.join("personal-space-v1.json");
    std::fs::write(&tampered_rec_path, serde_json::to_vec(&bad_roster).unwrap()).unwrap();
    assert!(
        PersonalSpace::open(tampered_rec_path, id_mac.clone()).is_err(),
        "tampered workspace_relay body without matching Ed25519 signature must fail closed"
    );

    // 5. Tampering `workspace-relay-secret.json` so `blake3(token) != token_blake3` must fail closed.
    let tampered_sec_dir = dir.path().join("tampered_sec");
    std::fs::create_dir_all(&tampered_sec_dir).unwrap();
    let tampered_sec_roster = tampered_sec_dir.join("personal-space-v1.json");
    std::fs::write(&tampered_sec_roster, &roster_raw).unwrap();
    std::fs::write(
        tampered_sec_dir.join("workspace-relay-secret.json"),
        serde_json::to_vec(&json!({
            "bearer_token": "substituted-wrong-token",
            "token_blake3": relay_token_blake3(raw_secret),
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        PersonalSpace::open(tampered_sec_roster, id_mac.clone()).is_err(),
        "tampered workspace-relay-secret.json failing blake3 check must fail closed"
    );

    // 6. Record signed by a non-member / stale admission must fail closed on open.
    let outsider = NodeIdentity::generate("outsider").unwrap();
    let mut outsider_roster = roster_doc;
    outsider_roster["workspace_relay"]["body"]["writer"] = json!(outsider.fingerprint().full_hex());
    let outsider_dir = dir.path().join("outsider_rec");
    std::fs::create_dir_all(&outsider_dir).unwrap();
    let outsider_path = outsider_dir.join("personal-space-v1.json");
    std::fs::write(
        &outsider_path,
        serde_json::to_vec(&outsider_roster).unwrap(),
    )
    .unwrap();
    assert!(
        PersonalSpace::open(outsider_path, id_mac).is_err(),
        "workspace_relay authored by non-member must fail closed"
    );
}
