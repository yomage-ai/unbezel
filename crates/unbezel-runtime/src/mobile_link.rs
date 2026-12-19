//! A mobile dial is one bounded attempt. Native discovery owns retry timing and
//! supplies the newest endpoint. Never retry a stale socket address in this loop.
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use unbezel_proto::DeviceInfo;
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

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
