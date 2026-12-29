//! Persistence golden compatibility tests for `PersonalSpace` on-disk schema (`v1` / `v0.3.0`).
//!
//! Ensures upgrading desktop/mobile builds can always reopen historical persisted rosters (including
//! minimal pre-v0.3.0 files omitting newer `#[serde(default)]` fields) while rejecting tampered,
//! wrong-owner, oversized, or unsupported-version files fail-closed.

use serde_json::json;
use unbezel_runtime::personal::PersonalSpace;
use unbezel_transport::NodeIdentity;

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
