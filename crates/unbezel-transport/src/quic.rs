use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use quinn::{
    ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig,
    VarInt,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::pki_types::CertificateDer;
use tokio::sync::Mutex;
use unbezel_proto::{
    CapturedScreen, ControlMessage, DatagramFrame, DeviceInfo, PROTOCOL_VERSION, PayloadId,
};

use crate::{
    bulk::{
        ReceivedBulkPayload, SentBulkSummary, read_typed_bulk, write_clipboard_bulk,
        write_direct_file_bulk, write_screenshot_bulk, write_shelf_file_bulk,
    },
    error::TransportError,
    framing::{
        BulkStats, STREAM_TAG_CONTROL, decode_datagram_bytes, encode_datagram_bytes,
        read_bulk_stream, read_control_frame, write_bulk_stream, write_control_frame,
    },
    identity::{FingerprintVerifier, NodeIdentity, PeerFingerprint, TrustStore, ring_provider},
};

/// ALPN protocol identifier for `unbezel` QUIC connections.
pub const UNBEZEL_ALPN: &[u8] = b"unbezel/1";

/// Transport tuning parameters implementing `unbezel`'s 3-lane isolation.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    pub heartbeat_interval: Duration,
    pub idle_timeout: Duration,
    pub datagram_buffer_bytes: usize,
    pub control_stream_priority: i32,
    pub bulk_stream_priority: i32,
}

impl Default for QuicConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(250),
            idle_timeout: Duration::from_millis(6_000),
            datagram_buffer_bytes: 64 * 1024,
            control_stream_priority: 100,
            bulk_stream_priority: -100,
        }
    }
}

/// Bound QUIC endpoint capable of both accepting and initiating peer connections.
#[derive(Debug, Clone)]
pub struct QuicNode {
    endpoint: Endpoint,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    config: QuicConfig,
}

impl QuicNode {
    pub fn bind(
        bind_addr: SocketAddr,
        local_device: DeviceInfo,
        identity: NodeIdentity,
        trust: TrustStore,
        config: QuicConfig,
    ) -> Result<Self, TransportError> {
        let server_cfg = build_server_config(&identity, trust.clone(), &config)?;
        let client_cfg = build_client_config(&identity, trust, &config)?;

        let mut endpoint = Endpoint::server(server_cfg, bind_addr)?;
        endpoint.set_default_client_config(client_cfg);

        Ok(Self {
            endpoint,
            local_device,
            identity,
            config,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn local_device(&self) -> &DeviceInfo {
        &self.local_device
    }

    pub fn fingerprint(&self) -> PeerFingerprint {
        self.identity.fingerprint()
    }

    /// Accepts the next incoming peer connection and completes the symmetric `Hello` handshake.
    pub async fn accept(&self) -> Result<Option<PeerSession>, TransportError> {
        let Some(incoming) = self.endpoint.accept().await else {
            return Ok(None);
        };
        let connection = incoming.await?;
        let remote_fp = extract_peer_fingerprint(&connection)?;

        let (mut ctrl_tx, mut ctrl_rx) = connection.accept_bi().await?;
        let mut tag = [0u8; 1];
        ctrl_rx.read_exact(&mut tag).await?;
        if tag[0] != STREAM_TAG_CONTROL {
            return Err(TransportError::Handshake(format!(
                "expected control stream tag {STREAM_TAG_CONTROL:#x}, got {:#x}",
                tag[0]
            )));
        }
        let _ = ctrl_tx.set_priority(self.config.control_stream_priority);

        let peer_hello = read_control_frame(&mut ctrl_rx)
            .await?
            .ok_or_else(|| TransportError::Handshake("peer closed before Hello".to_owned()))?;
        let remote_device = validate_hello(peer_hello)?;

        write_control_frame(
            &mut ctrl_tx,
            &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                device: self.local_device.clone(),
            },
        )
        .await?;

        Ok(Some(PeerSession::new(
            connection,
            remote_device,
            remote_fp,
            ctrl_tx,
            ctrl_rx,
            self.config.clone(),
        )))
    }

    /// Initiates an outbound mutual-TLS QUIC connection and completes the `Hello` handshake.
    pub async fn connect(&self, addr: SocketAddr) -> Result<PeerSession, TransportError> {
        let connection = self.endpoint.connect(addr, "unbezel.local")?.await?;
        let remote_fp = extract_peer_fingerprint(&connection)?;

        let (mut ctrl_tx, mut ctrl_rx) = connection.open_bi().await?;
        let _ = ctrl_tx.set_priority(self.config.control_stream_priority);
        ctrl_tx.write_all(&[STREAM_TAG_CONTROL]).await?;

        write_control_frame(
            &mut ctrl_tx,
            &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                device: self.local_device.clone(),
            },
        )
        .await?;

        let peer_hello = read_control_frame(&mut ctrl_rx)
            .await?
            .ok_or_else(|| TransportError::Handshake("server closed before Hello".to_owned()))?;
        let remote_device = validate_hello(peer_hello)?;

        Ok(PeerSession::new(
            connection,
            remote_device,
            remote_fp,
            ctrl_tx,
            ctrl_rx,
            self.config.clone(),
        ))
    }

    /// Closes this endpoint and notifies all connected peers immediately.
    pub fn close(&self, reason: &str) {
        self.endpoint.close(VarInt::from_u32(0), reason.as_bytes());
    }

    /// Waits for all connections and the underlying UDP socket driver to finish shutting down.
    pub async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }
}

/// Active authenticated QUIC session with isolated Datagram, High-Priority Control, and Bulk lanes.
#[derive(Debug, Clone)]
pub struct PeerSession {
    connection: Connection,
    remote_device: DeviceInfo,
    remote_fingerprint: PeerFingerprint,
    control_tx: Arc<Mutex<SendStream>>,
    control_rx: Arc<Mutex<RecvStream>>,
    config: QuicConfig,
}

impl PeerSession {
    fn new(
        connection: Connection,
        remote_device: DeviceInfo,
        remote_fingerprint: PeerFingerprint,
        control_tx: SendStream,
        control_rx: RecvStream,
        config: QuicConfig,
    ) -> Self {
        Self {
            connection,
            remote_device,
            remote_fingerprint,
            control_tx: Arc::new(Mutex::new(control_tx)),
            control_rx: Arc::new(Mutex::new(control_rx)),
            config,
        }
    }

    pub fn remote_device(&self) -> &DeviceInfo {
        &self.remote_device
    }

    pub fn remote_fingerprint(&self) -> PeerFingerprint {
        self.remote_fingerprint
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Lane 1: Sends an unreliable, zero-HOL-blocking QUIC datagram.
    pub fn send_datagram(&self, frame: &DatagramFrame) -> Result<(), TransportError> {
        let bytes = encode_datagram_bytes(frame)?;
        self.connection.send_datagram(bytes)?;
        Ok(())
    }

    /// Lane 1: Receives the next unreliable QUIC datagram.
    pub async fn recv_datagram(&self) -> Result<DatagramFrame, TransportError> {
        let raw = self.connection.read_datagram().await?;
        decode_datagram_bytes(&raw)
    }

    /// Lane 2: Sends a high-priority reliable control message.
    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), TransportError> {
        let mut guard = self.control_tx.lock().await;
        write_control_frame(&mut guard, msg).await
    }

    /// Lane 2: Receives the next high-priority reliable control message.
    pub async fn recv_control(&self) -> Result<Option<ControlMessage>, TransportError> {
        let mut guard = self.control_rx.lock().await;
        read_control_frame(&mut guard).await
    }

    /// Lane 3: Opens a low-priority bulk unidirectional stream and transmits `total_bytes`.
    pub async fn send_bulk_stream(
        &self,
        payload_id: u64,
        total_bytes: u64,
        chunk_size: usize,
    ) -> Result<BulkStats, TransportError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_bulk_stream(&mut send, payload_id, total_bytes, chunk_size).await
    }

    /// Lane 3: Accepts and drains the next incoming synthetic benchmark bulk stream.
    pub async fn accept_bulk_stream(&self) -> Result<BulkStats, TransportError> {
        let mut recv = self.connection.accept_uni().await?;
        read_bulk_stream(&mut recv).await
    }

    /// Lane 3 (M3): Streams on-demand clipboard bytes with BLAKE3 integrity verification.
    pub async fn send_clipboard_bulk(
        &self,
        offer_id: PayloadId,
        mime_type: String,
        bytes: &[u8],
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_clipboard_bulk(&mut send, offer_id, mime_type, bytes).await
    }

    /// Lane 3 (M3): Streams a local file from disk with BLAKE3 integrity verification.
    pub async fn send_shelf_file_bulk(
        &self,
        payload_id: PayloadId,
        relative_path: String,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_shelf_file_bulk(&mut send, payload_id, relative_path, source_path).await
    }

    /// Lane 3 (Agent): Streams a captured screen image with BLAKE3 integrity verification.
    pub async fn send_screenshot_bulk(
        &self,
        capture: &CapturedScreen,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_screenshot_bulk(&mut send, capture).await
    }

    /// Lane 3 (P1): Streams a file for bidirectional authorized path push or pull with BLAKE3 verification.
    pub async fn send_direct_file_bulk(
        &self,
        request_id: u64,
        target_path: String,
        overwrite: bool,
        is_pull_reply: bool,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_direct_file_bulk(
            &mut send,
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
            source_path,
        )
        .await
    }

    /// Lane 3 (M3): Accepts the next incoming typed clipboard or shelf-file bulk stream.
    pub async fn accept_typed_bulk(
        &self,
        inbox_dir: &Path,
    ) -> Result<ReceivedBulkPayload, TransportError> {
        let mut recv = self.connection.accept_uni().await?;
        read_typed_bulk(&mut recv, inbox_dir).await
    }

    pub fn close(&self, reason: &str) {
        self.connection
            .close(VarInt::from_u32(0), reason.as_bytes());
    }

    /// Runs a standard M1 responder loop: echoes Datagram `Ping -> Pong`, answers
    /// `ControlMessage::Heartbeat -> HeartbeatAck`, and drains concurrent Bulk streams.
    pub fn spawn_responder(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let dgram_session = self.clone();
            let dgram_task = tokio::spawn(async move {
                while let Ok(frame) = dgram_session.recv_datagram().await {
                    if let DatagramFrame::Ping { seq, sent_at_us } = frame {
                        let _ = dgram_session
                            .send_datagram(&DatagramFrame::Pong { seq, sent_at_us });
                    }
                }
            });

            let bulk_session = self.clone();
            let bulk_task = tokio::spawn(async move {
                while bulk_session.accept_bulk_stream().await.is_ok() {}
            });

            let ctrl_session = self;
            while let Ok(Some(msg)) = ctrl_session.recv_control().await {
                if let ControlMessage::Heartbeat { sent_at_ms } = msg {
                    let _ = ctrl_session
                        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                        .await;
                }
            }

            dgram_task.abort();
            bulk_task.abort();
        })
    }
}

fn validate_hello(msg: ControlMessage) -> Result<DeviceInfo, TransportError> {
    match msg {
        ControlMessage::Hello {
            protocol_version,
            device,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(TransportError::Handshake(format!(
                    "protocol version mismatch: local={PROTOCOL_VERSION}, remote={protocol_version}"
                )));
            }
            Ok(device)
        }
        other => Err(TransportError::Handshake(format!(
            "expected Hello as first control frame, got {other:?}"
        ))),
    }
}

fn extract_peer_fingerprint(conn: &Connection) -> Result<PeerFingerprint, TransportError> {
    let identity = conn.peer_identity().ok_or_else(|| {
        TransportError::Handshake("peer presented no TLS certificate identity".to_owned())
    })?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::Handshake("unexpected peer identity type".to_owned()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| TransportError::Handshake("empty peer certificate chain".to_owned()))?;
    Ok(PeerFingerprint::from_cert_der(leaf.as_ref()))
}

fn build_transport_config(cfg: &QuicConfig) -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = cfg
        .idle_timeout
        .try_into()
        .map_err(|e| TransportError::Tls(format!("invalid idle timeout: {e}")))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(cfg.heartbeat_interval));
    transport.datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes));
    transport.datagram_send_buffer_size(cfg.datagram_buffer_bytes);
    Ok(Arc::new(transport))
}

fn build_server_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ServerConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust));
    let mut tls = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_ALPN.to_vec()];

    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic server tls error: {e}")))?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_cfg.transport_config(build_transport_config(cfg)?);
    Ok(server_cfg)
}

fn build_client_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ClientConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust));
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_ALPN.to_vec()];

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic client tls error: {e}")))?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(build_transport_config(cfg)?);
    Ok(client_cfg)
}
