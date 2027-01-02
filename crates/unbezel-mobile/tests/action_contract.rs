//! Bidirectional mobile write-side contract tests (`Swift` / `Kotlin` -> Rust `MobileAction`).
//!
//! Complements `mobile_ui_snapshot_contract.json` (Rust -> Swift/Kotlin) by verifying:
//! 1. Every `MobileAction` enum variant in Rust is covered by `mobile_action_contract.json` and
//!    deserializes cleanly without drift.
//! 2. Every action string literal dispatched by iOS (`UnbezelStore.swift`) and Android
//!    (`MobileUiModels.kt`) exists in `MobileAction` and the shared contract fixture.

use std::{collections::BTreeSet, fs, path::PathBuf};

use serde_json::Value;
use unbezel_mobile::MobileAction;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn to_snake_case(pascal: &str) -> String {
    let mut out = String::with_capacity(pascal.len() + 4);
    for (idx, ch) in pascal.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn extract_mobile_action_variants(projection_src: &str) -> BTreeSet<String> {
    let start = projection_src
        .find("pub enum MobileAction {")
        .expect("pub enum MobileAction must exist");
    let body_start = start + "pub enum MobileAction {".len();
    let mut depth = 1usize;
    let mut body_end = None;
    for (off, b) in projection_src.as_bytes()[body_start..].iter().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    body_end = Some(body_start + off);
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &projection_src[body_start..body_end.expect("closing brace for MobileAction")];

    let mut variants = BTreeSet::new();
    let mut brace_depth = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if brace_depth == 0
            && !trimmed.is_empty()
            && !trimmed.starts_with("//")
            && !trimmed.starts_with('#')
            && trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
        {
            let ident: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                variants.insert(to_snake_case(&ident));
            }
        }
        for b in trimmed.bytes() {
            match b {
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    variants
}

fn extract_quoted_call_first_arg(src: &str, call_prefix: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut pos = 0usize;
    while let Some(rel) = src[pos..].find(call_prefix) {
        let start = pos + rel + call_prefix.len();
        if let Some(end_rel) = src[start..].find('"') {
            let arg = &src[start..start + end_rel];
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                found.insert(arg.to_owned());
            }
            pos = start + end_rel + 1;
        } else {
            break;
        }
    }
    found
}

#[test]
fn mobile_action_contract_covers_all_rust_variants_and_matches_ios_and_android_callers() {
    let root = workspace_root();
    let fixture_path =
        root.join("crates/unbezel-mobile/tests/fixtures/mobile_action_contract.json");
    let raw = fs::read_to_string(&fixture_path).expect("read mobile_action_contract.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse mobile_action_contract.json");
    let actions = doc["actions"]
        .as_array()
        .expect("mobile_action_contract.json must have `actions` array");

    let mut fixture_names = BTreeSet::new();
    for entry in actions {
        let name = entry["action"]
            .as_str()
            .expect("each action entry must have string `action` tag")
            .to_owned();
        let parsed: MobileAction = serde_json::from_value(entry.clone())
            .unwrap_or_else(|e| panic!("MobileAction failed to deserialize `{name}`: {e}"));
        let _ = format!("{parsed:?}");
        assert!(
            fixture_names.insert(name.clone()),
            "duplicate action `{name}` in mobile_action_contract.json"
        );
    }

    let projection_src = fs::read_to_string(root.join("crates/unbezel-mobile/src/projection.rs"))
        .expect("read projection.rs");
    let rust_variants = extract_mobile_action_variants(&projection_src);
    assert!(
        rust_variants.len() >= 50,
        "sanity check: expected >= 50 MobileAction variants, found {}",
        rust_variants.len()
    );

    let missing_in_fixture: Vec<_> = rust_variants.difference(&fixture_names).collect();
    assert!(
        missing_in_fixture.is_empty(),
        "MobileAction variants missing from mobile_action_contract.json: {missing_in_fixture:?}"
    );
    let extra_in_fixture: Vec<_> = fixture_names.difference(&rust_variants).collect();
    assert!(
        extra_in_fixture.is_empty(),
        "Stale actions in mobile_action_contract.json not found in MobileAction: {extra_in_fixture:?}"
    );

    // Cross-check Swift (`UnbezelStore.swift`) and Kotlin (`MobileUiModels.kt`) dispatched actions.
    let swift_src = fs::read_to_string(root.join("ios/UnbezelIOS/UnbezelStore.swift"))
        .expect("read UnbezelStore.swift");
    let swift_actions = extract_quoted_call_first_arg(&swift_src, "dispatchAction(\"");
    assert!(
        swift_actions.len() >= 20,
        "sanity check: expected >= 20 Swift dispatchAction literals, found {}",
        swift_actions.len()
    );
    let unknown_swift: Vec<_> = swift_actions.difference(&rust_variants).collect();
    assert!(
        unknown_swift.is_empty(),
        "iOS UnbezelStore.swift dispatches unknown MobileAction names: {unknown_swift:?}"
    );

    let kotlin_src = fs::read_to_string(
        root.join("android/app/src/main/java/com/yomage/unbezel/MobileUiModels.kt"),
    )
    .expect("read MobileUiModels.kt");
    let kotlin_actions = extract_quoted_call_first_arg(&kotlin_src, "dispatch(\"");
    assert!(
        kotlin_actions.len() >= 20,
        "sanity check: expected >= 20 Kotlin dispatch literals, found {}",
        kotlin_actions.len()
    );
    let unknown_kotlin: Vec<_> = kotlin_actions.difference(&rust_variants).collect();
    assert!(
        unknown_kotlin.is_empty(),
        "Android MobileUiModels.kt dispatches unknown MobileAction names: {unknown_kotlin:?}"
    );
}

#[test]
fn cross_relay_pair_and_unified_relay_clipboard_default_preserve_mobile_abi_contract() {
    use serde_json::json;
    use unbezel_mobile::{MobileUiConfig, MobileUiStore};

    // Omitting `sync_clipboard_over_wan` in `save_relay_config` defaults to `true` (unified
    // personal clipboard), while explicit `false` remains honored for backward compatibility.
    let omitted: MobileAction = serde_json::from_value(json!({
        "action": "save_relay_config",
        "enabled": true,
        "mode": "custom",
        "control_addr": "relay.example.com:44781",
        "tls_sha256_pin": "aa".repeat(32),
        "node_name": "Workspace",
    }))
    .expect("deserialize save_relay_config without sync_clipboard_over_wan");
    let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF-CODE".into());
    let fwd_default = store
        .prepare_action(omitted)
        .forward_request
        .expect("forward save_relay_config");
    assert_eq!(fwd_default["sync_clipboard_over_wan"], true);

    // Same-relay `NearbyPeerUi` renders with `addr: ""` and dispatches existing `pair_peer` action
    // from Swift/Kotlin without requiring any new FFI symbol or MobileAction variant.
    let relay_fp = "ab".repeat(32);
    store.apply_runtime_event(&json!({
        "type": "personal",
        "event": "roster",
        "joined": false,
        "members": [],
        "relay_discovered": [{
            "fingerprint": relay_fp,
            "short_code": "1234-5678-9ABC",
            "device_id": "remote-mac",
            "name": "Remote Mac",
            "platform": "macOS",
            "protocol_version": 4,
            "app_version": "0.3.19",
            "supports_tables": true
        }]
    }));
    let snap = store.snapshot();
    assert_eq!(snap.nearby_peers.len(), 1);
    let peer = &snap.nearby_peers[0];
    assert_eq!(peer.addr, "");

    let pair_action: MobileAction = serde_json::from_value(json!({
        "action": "pair_peer",
        "id": peer.id,
        "code": peer.fingerprint,
        "addr": peer.addr,
    }))
    .expect("deserialize pair_peer with empty addr");
    let fwd_pair = store
        .prepare_action(pair_action)
        .forward_request
        .expect("forward cross-relay pair");
    assert_eq!(fwd_pair["action"], "pair");
    assert_eq!(fwd_pair["code"], "1234-5678-9ABC");
    assert_eq!(fwd_pair["relay_fingerprint"], relay_fp);
}
