//! Shared mobile runtime helpers used by both `unbezel-ios` and `unbezel-android`.
//!
//! A mobile dial is one bounded attempt. Native discovery owns retry timing and
//! supplies the newest endpoint. Never retry a stale socket address in this loop.
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use base64::Engine as _;
use serde_json::{Value, json};
use unbezel_proto::{
    AgentAction, AgentActionResponse, AgentKeyboardAction, AgentPointerAction, CapturedScreen,
    DeviceInfo, ImageFormat, MouseButton, ScreenCaptureRequest,
};
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

use crate::LiveControlClient;

#[derive(Debug)]
pub enum DialError {
    IdentityChanged,
    Offline(String),
}

impl DialError {
    pub fn message(&self) -> &str {
        match self {
            Self::IdentityChanged => "设备身份已变化，请核对配对码后重新配对",
            Self::Offline(reason) => reason,
        }
    }
}

/// Discovery provides a short code for an explicit first pairing. Subsequent
/// connections pin the complete certificate fingerprint from that handshake.
pub async fn dial(
    local: DeviceInfo,
    identity: NodeIdentity,
    addr: SocketAddr,
    expected_id: &str,
    expected_fp: &str,
) -> Result<(QuicNode, PeerSession), DialError> {
    let trust = if expected_fp.is_empty() {
        TrustStore::allow_pairing_tofu()
    } else {
        let trust = TrustStore::pinned_only();
        trust.trust_code(expected_fp);
        trust
    };
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        local,
        identity,
        trust,
        QuicConfig::default(),
    )
    .map_err(|e| DialError::Offline(e.to_string()))?;
    let session = tokio::time::timeout(Duration::from_secs(6), node.connect(addr))
        .await
        .map_err(|_| DialError::Offline("连接超时".into()))?
        .map_err(|e| {
            let reason = e.to_string();
            if reason.contains("untrusted peer certificate fingerprint") {
                DialError::IdentityChanged
            } else {
                DialError::Offline(reason)
            }
        })?;
    let fp = session.remote_fingerprint();
    if (!expected_id.is_empty() && expected_id != session.remote_device().id.as_str())
        || (!expected_fp.is_empty()
            && !expected_fp.eq_ignore_ascii_case(&fp.full_hex())
            && !expected_fp.eq_ignore_ascii_case(&fp.short_code()))
    {
        session.close("unexpected peer identity");
        return Err(DialError::IdentityChanged);
    }
    Ok((node, session))
}

/// Detects the primary local LAN IPv4 address for mobile info & diagnostics.
#[must_use]
pub fn detect_lan_ip() -> Option<String> {
    unbezel_transport::discovery::detect_local_lan_ipv4().map(|v| v.to_string())
}

/// Constructs a remote pointer move action shared by iOS and Android viewers.
#[must_use]
pub fn pointer_move_action(x_px: f32, y_px: f32) -> AgentAction {
    AgentAction::Pointer(AgentPointerAction::Move { x_px, y_px })
}

/// Constructs a remote pointer click action (`0=Left, 1=Right, 2=Middle`).
#[must_use]
pub fn pointer_click_action(x_px: f32, y_px: f32, button: u8, count: u8) -> AgentAction {
    let btn = match button {
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        _ => MouseButton::Left,
    };
    AgentAction::Pointer(AgentPointerAction::Click {
        x_px,
        y_px,
        button: btn,
        count: count.max(1),
    })
}

/// Constructs a remote pointer scroll action shared by iOS and Android viewers.
#[must_use]
pub fn pointer_scroll_action(dx: f32, dy: f32) -> AgentAction {
    AgentAction::Pointer(AgentPointerAction::Scroll {
        x_px: None,
        y_px: None,
        dx,
        dy,
    })
}

/// Constructs a remote keyboard text input action shared by iOS and Android viewers.
#[must_use]
pub fn keyboard_type_text_action(text: String) -> AgentAction {
    AgentAction::Keyboard(AgentKeyboardAction::TypeText { text })
}

/// Captures a PNG screenshot from the connected desktop peer and encodes the unified
/// mobile `remote_screenshot` JSON event consumed by both iOS and Android.
pub async fn request_remote_screenshot_event(
    peer: Option<LiveControlClient>,
    request_id: u64,
    max_width: u32,
) -> Value {
    let Some(peer) = peer else {
        return json!({
            "type": "remote_screenshot",
            "request_id": request_id,
            "ok": false,
            "error": "尚未连接电脑设备",
        });
    };
    let cap_width = if max_width == 0 { 1280 } else { max_width };
    let req = ScreenCaptureRequest {
        request_id,
        region: None,
        max_width: Some(cap_width),
        format: ImageFormat::Png,
    };
    screenshot_event(peer.capture_remote_screen(req).await, request_id)
}

pub(crate) fn screenshot_event(result: Result<CapturedScreen, String>, request_id: u64) -> Value {
    match result {
        Ok(shot) => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&shot.bytes);
            json!({
                "type": "remote_screenshot",
                "request_id": request_id,
                "ok": true,
                "width": shot.width,
                "height": shot.height,
                "logical_width": shot.logical_width,
                "logical_height": shot.logical_height,
                "scale_factor": shot.scale_factor,
                "png_base64": b64,
                "error": Value::Null,
            })
        }
        Err(e) => json!({
            "type": "remote_screenshot",
            "request_id": request_id,
            "ok": false,
            "error": if e.contains("user_denied") {
                "对方未开启画面访问，请在对方设备的设置中开启。"
            } else { &e },
        }),
    }
}

/// Dispatches a remote pointer/keyboard [`AgentAction`] to the connected desktop peer
/// and encodes the unified mobile `remote_action_result` JSON event.
pub async fn exec_remote_action_event(
    peer: Option<LiveControlClient>,
    action: AgentAction,
) -> Value {
    let Some(peer) = peer else {
        return json!({
            "type": "remote_action_result",
            "ok": false,
            "error": "尚未连接电脑设备",
        });
    };
    action_event(peer.exec_remote_action(action).await)
}

pub(crate) fn action_event(result: Result<AgentActionResponse, String>) -> Value {
    match result {
        Ok(resp) => json!({
            "type": "remote_action_result",
            "ok": resp.ok,
            "error": resp.error,
        }),
        Err(e) => json!({
            "type": "remote_action_result",
            "ok": false,
            "error": e,
        }),
    }
}

pub(crate) fn png64(w: u32, h: u32, rgba: &[u8]) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    if !(1..=192).contains(&w) || !(1..=192).contains(&h) || rgba.len() != (w * h * 4) as usize {
        return None;
    }
    let mut data = vec![];
    let mut enc = png::Encoder::new(&mut data, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header().ok()?.write_image_data(rgba).ok()?;
    Some(STANDARD.encode(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offline_remote_screenshot_and_action_return_unified_json_events() {
        let shot = request_remote_screenshot_event(None, 7, 1280).await;
        assert_eq!(shot["type"], "remote_screenshot");
        assert_eq!(shot["request_id"], 7);
        assert_eq!(shot["ok"], false);
        assert!(shot["error"].as_str().is_some_and(|s| !s.is_empty()));

        let res = exec_remote_action_event(None, pointer_click_action(10.0, 20.0, 1, 0)).await;
        assert_eq!(res["type"], "remote_action_result");
        assert_eq!(res["ok"], false);
        assert!(res["error"].as_str().is_some_and(|s| !s.is_empty()));
    }
}
