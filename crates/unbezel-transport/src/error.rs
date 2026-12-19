use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("identity/TLS configuration failed: {0}")]
    Tls(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("QUIC stream write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("QUIC stream read error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
    #[error("QUIC datagram send error: {0}")]
    SendDatagram(#[from] quinn::SendDatagramError),
    #[error("wire codec error: {0}")]
    Wire(#[from] unbezel_proto::WireError),
    #[error("protocol handshake failed: {0}")]
    Handshake(String),
    #[error("{}", format_version_mismatch(peer_id, *local_version, *remote_version))]
    VersionMismatch {
        peer_id: String,
        local_version: u16,
        remote_version: u16,
    },
    #[error("mDNS discovery error: {0}")]
    Discovery(String),
    #[error("peer link is currently disconnected")]
    Disconnected,
}

fn format_version_mismatch(peer_id: &str, local_version: u16, remote_version: u16) -> String {
    if remote_version < local_version {
        format!(
            "版本不兼容：设备「{peer_id}」为旧版本（协议 v{remote_version}），本机为协议 v{local_version}，请先将「{peer_id}」升级到最新版 Unbezel"
        )
    } else {
        format!(
            "版本不兼容：设备「{peer_id}」为更新版本（协议 v{remote_version}），本机为协议 v{local_version}，请先升级本机 Unbezel"
        )
    }
}

impl TransportError {
    /// Returns `true` when this error represents loss of the underlying QUIC connection or
    /// endpoint shutdown, and `false` for per-stream framing/integrity/policy or local disk errors.
    pub fn is_connection_closed(&self) -> bool {
        matches!(
            self,
            Self::Disconnected
                | Self::Connection(_)
                | Self::Connect(quinn::ConnectError::EndpointStopping)
                | Self::Write(quinn::WriteError::ConnectionLost(_))
                | Self::ReadExact(quinn::ReadExactError::ReadError(
                    quinn::ReadError::ConnectionLost(_)
                ))
                | Self::SendDatagram(quinn::SendDatagramError::ConnectionLost(_))
        )
    }
}
