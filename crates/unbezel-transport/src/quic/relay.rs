//! A single pinned, 1-RTT personal Resume connection over a pre-authorized
//! circuit. It has no LAN addresses, migration, companion ports or pairing.
use std::{
    io::{self, IoSliceMut},
    net::UdpSocket,
    pin::Pin,
    sync::atomic::AtomicU64,
    task::{Context, Poll, ready},
};

use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use tokio::io::ReadBuf;
use unbezel_relay_proto::{MAX_PACKET, MTU, Ticket};

use super::{
    Arc, ControlMessage, Endpoint, EndpointConfig, InitialHandshakePayload, Ordering,
    PROTOCOL_VERSION, PeerFingerprint, PeerSession, PersonalLink, QuicNode, RESUME, SocketAddr,
    TransportConfig, TransportError, TrustStore, build_interactive_client_config,
    build_server_config, extract_peer_fingerprint, read_control_frame, validate_hello,
    write_control_frame,
};

#[derive(Debug)]
struct RelaySocket {
    io: tokio::net::UdpSocket,
    relay: SocketAddr,
    ticket: Ticket,
    seq: AtomicU64,
}

impl AsyncUdpSocket for RelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable {
            socket: self,
            waiter: None,
        })
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        if tx.destination != self.relay || tx.segment_size.is_some() {
            return Err(io::Error::other(
                "invalid relay destination or segmentation",
            ));
        }
        let mut buf = [0; MAX_PACKET];
        let seq = self
            .seq
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| io::Error::other("exhausted relay ticket"))?;
        let wire = self
            .ticket
            .encode(seq, tx.contents, &mut buf)
            .ok_or_else(|| io::Error::other("invalid relay payload size"))?;
        self.io.try_send(wire).map(|_| ())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        // UDP connect pins the source to this relay. Quinn checks the device ciphertext.
        let mut buf = ReadBuf::new(&mut bufs[0]);
        ready!(self.io.poll_recv(cx, &mut buf))?;
        let len = buf.filled().len();
        meta[0] = RecvMeta {
            addr: self.relay,
            len,
            stride: len,
            ..RecvMeta::default()
        };
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }
}

struct Writable {
    socket: Arc<RelaySocket>,
    waiter: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl std::fmt::Debug for Writable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writable").finish_non_exhaustive()
    }
}

impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let wait = this.waiter.get_or_insert_with(|| {
            let socket = this.socket.clone();
            Box::pin(async move { socket.io.writable().await })
        });
        let result = ready!(wait.as_mut().poll(cx));
        this.waiter = None;
        Poll::Ready(result)
    }
}

impl QuicNode {
    /// Both sides call this with their own reserved socket and one-use direction
    /// ticket. As on LAN, the runtime must call `PersonalSpace::admit` before use.
    pub async fn resume_via_relay(
        &self,
        socket: UdpSocket,
        relay: SocketAddr,
        ticket: Ticket,
        expected: PeerFingerprint,
    ) -> Result<PeerSession, TransportError> {
        if expected == self.fingerprint() || !self.inner.trust.is_pinned(expected) {
            return Err(TransportError::Handshake(
                "relay requires a trusted peer".into(),
            ));
        }
        if !self.inner.config.accept_personal_links {
            return Err(TransportError::Handshake("personal links disabled".into()));
        }
        tokio::time::timeout(
            self.inner.config.idle_timeout,
            self.handshake_relay(socket, relay, ticket, expected),
        )
        .await
        .map_err(|_| TransportError::Handshake("relay handshake timed out".into()))?
    }

    async fn handshake_relay(
        &self,
        socket: UdpSocket,
        relay: SocketAddr,
        ticket: Ticket,
        expected: PeerFingerprint,
    ) -> Result<PeerSession, TransportError> {
        let outbound = self.fingerprint().0 < expected.0;
        let pins = TrustStore::pinned_only();
        pins.trust_code(&expected.full_hex());
        let mut cfg = self.inner.config.clone();
        cfg.accept_table_links = false;
        let mut transport = TransportConfig::default();
        transport
            .initial_mtu(MTU as u16)
            .mtu_discovery_config(None)
            .keep_alive_interval(Some(cfg.heartbeat_interval))
            .max_idle_timeout(Some(
                cfg.idle_timeout
                    .try_into()
                    .map_err(|_| TransportError::Handshake("invalid idle timeout".into()))?,
            ))
            .datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes))
            .datagram_send_buffer_size(cfg.datagram_buffer_bytes);
        let transport = Arc::new(transport);
        let server = if outbound {
            None
        } else {
            let mut server = build_server_config(&self.inner.identity, pins.clone(), &cfg, true)?;
            server.migration(false).transport_config(transport.clone());
            Some(server)
        };
        let mut ec = EndpointConfig::default();
        ec.max_udp_payload_size(MTU as u16)
            .map_err(|e| TransportError::Tls(e.to_string()))?;
        socket.connect(relay)?;
        socket.set_nonblocking(true)?;
        let socket = RelaySocket {
            io: tokio::net::UdpSocket::from_std(socket)?,
            relay,
            ticket,
            seq: AtomicU64::new(0),
        };
        let ep = Endpoint::new_with_abstract_socket(
            ec,
            server,
            Arc::new(socket),
            Arc::new(quinn::TokioRuntime),
        )?;
        let mut session = if outbound {
            let mut client =
                build_interactive_client_config(&self.inner.identity, pins, &cfg, false)?;
            client.transport_config(transport);
            let connecting = ep.connect_with(client, relay, "unbezel.local")?;
            self.connect_full_1rtt(
                connecting,
                None,
                InitialHandshakePayload::Personal(PersonalLink::Resume),
            )
            .await?
        } else {
            self.accept_relay(&ep, expected, cfg).await?
        };
        if session.remote_fingerprint() != expected || !self.inner.trust.is_pinned(expected) {
            session.close("relay identity changed");
            return Err(TransportError::Handshake(
                "relay peer identity changed".into(),
            ));
        }
        session.via_relay = true;
        Ok(session)
    }

    async fn accept_relay(
        &self,
        ep: &Endpoint,
        expected: PeerFingerprint,
        cfg: super::QuicConfig,
    ) -> Result<PeerSession, TransportError> {
        let incoming = ep.accept().await.ok_or(TransportError::Disconnected)?;
        let connection = incoming.await?;
        ep.set_server_config(None);
        let fp = extract_peer_fingerprint(&connection)?;
        if fp != expected || !self.inner.trust.is_pinned(fp) {
            return Err(TransportError::Handshake(
                "relay peer identity changed".into(),
            ));
        }
        let (mut tx, mut rx) = connection.accept_bi().await?;
        let _ = tx.set_priority(cfg.control_stream_priority);
        let mut tag = [0];
        rx.read_exact(&mut tag).await?;
        if tag != [RESUME] {
            return Err(TransportError::Handshake(
                "only personal resume is allowed".into(),
            ));
        }
        let peer = validate_hello(
            read_control_frame(&mut rx)
                .await?
                .ok_or(TransportError::Disconnected)?,
        )?;
        write_control_frame(
            &mut tx,
            &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                device: self.local_device().clone(),
            },
        )
        .await?;
        let mut session = PeerSession::new(
            connection, None, peer, fp, tx, rx, cfg, false, false, None, None,
        );
        session.personal_link = Some(PersonalLink::Resume);
        Ok(session)
    }
}
