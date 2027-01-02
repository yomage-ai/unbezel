//! A single pinned, 1-RTT personal Resume connection over a pre-authorized
//! circuit. It has no LAN addresses, migration, companion ports or pairing.
use std::{
    io::{self, IoSliceMut},
    net::{Ipv4Addr, Ipv6Addr, UdpSocket},
    pin::Pin,
    sync::{Mutex as StdMutex, RwLock as StdRwLock, atomic::AtomicU64},
    task::{Context, Poll, Waker},
    time::Duration,
};

use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit, UdpSocketState},
};
use tokio::io::Interest;
use unbezel_relay_proto::{ControlPacket, MAX_PACKET, MTU, Ticket};

use super::{
    Arc, ConnectionPath, ControlCapabilities, ControlHandshakeV4, ControlMessage, Endpoint,
    EndpointConfig, HandshakeMode, HandshakeRole, InitialHandshakePayload, NegotiatedProtocol,
    Ordering, PROTOCOL_VERSION, PROTOCOL_VERSION_V4, PeerFingerprint, PeerSession, PersonalLink,
    QuicNode, RESUME, SocketAddr, TransportConfig, TransportError, TrustStore,
    UDP_SOCKET_BUFFER_TARGETS, attach_local_capability_tlvs, build_interactive_client_config,
    build_server_config, extract_peer_fingerprint, is_v4_alpn, read_control_frame,
    read_v4_handshake_frame,
    relay_client::{RelayPathStatus, validate_relay_path_from_seq},
    validate_hello, write_control_frame, write_v4_handshake_frame,
};

/// Maximum QUIC datagrams Quinn may pack into a single `Transmit` for `RelaySocket::try_send`.
const MAX_RELAY_TRANSMIT_SEGMENTS: usize = 16;
/// Upper bound for completing the relayed 1-RTT QUIC handshake once both peers bind on UDP.
/// Kept separate from the steady-state `idle_timeout` (45 s) so stalled handshakes fail fast.
const RELAY_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug)]
struct BoundRelayUdp {
    io: tokio::net::UdpSocket,
    udp: UdpSocketState,
}

impl BoundRelayUdp {
    fn new(socket: UdpSocket, relay: SocketAddr) -> io::Result<Self> {
        socket.connect(relay)?;
        socket.set_nonblocking(true)?;
        let udp = UdpSocketState::new((&socket).into())?;
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if udp.set_recv_buffer_size((&socket).into(), target).is_ok() {
                break;
            }
        }
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if udp.set_send_buffer_size((&socket).into(), target).is_ok() {
                break;
            }
        }
        Ok(Self {
            io: tokio::net::UdpSocket::from_std(socket)?,
            udp,
        })
    }
}

#[derive(Debug)]
pub(super) struct RelaySocket {
    inner: StdRwLock<Arc<BoundRelayUdp>>,
    epoch: AtomicU64,
    recv_waker: StdMutex<Option<Waker>>,
    write_waker: StdMutex<Option<Waker>>,
    relay: SocketAddr,
    ticket: Ticket,
    side: u8,
    seq: AtomicU64,
    control_seq: AtomicU64,
}

impl RelaySocket {
    fn new(
        socket: UdpSocket,
        relay: SocketAddr,
        ticket: Ticket,
        side: u8,
        initial_control_seq: u64,
    ) -> io::Result<Self> {
        let bound = Arc::new(BoundRelayUdp::new(socket, relay)?);
        Ok(Self {
            inner: StdRwLock::new(bound),
            epoch: AtomicU64::new(0),
            recv_waker: StdMutex::new(None),
            write_waker: StdMutex::new(None),
            relay,
            ticket,
            side,
            seq: AtomicU64::new(0),
            control_seq: AtomicU64::new(initial_control_seq.max(1)),
        })
    }

    fn current_slot(&self) -> Arc<BoundRelayUdp> {
        Arc::clone(
            &self
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Opens a fresh local UDP socket on the active OS network interface, completes a 1-RTT `UBRC`
    /// return-routability rebind against the relay circuit, and atomically swaps the active socket
    /// underneath the live QUIC connection without repeating TLS/PersonalSpace handshakes.
    pub(super) async fn rebind_udp(
        &self,
        timeout: Duration,
    ) -> Result<RelayPathStatus, TransportError> {
        let bind_addr = match self.relay {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let fresh_std = UdpSocket::bind(bind_addr)?;
        let status = validate_relay_path_from_seq(
            &fresh_std,
            self.relay,
            &self.ticket,
            self.side,
            &self.control_seq,
            timeout,
            false,
        )
        .await?;
        let next_bound = Arc::new(BoundRelayUdp::new(fresh_std, self.relay)?);
        {
            let mut guard = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = next_bound;
        }
        self.epoch.fetch_add(1, Ordering::Release);
        if let Some(w) = self
            .recv_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            w.wake();
        }
        if let Some(w) = self
            .write_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            w.wake();
        }
        Ok(status)
    }
}

impl AsyncUdpSocket for RelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        let epoch = self.epoch.load(Ordering::Acquire);
        Box::pin(Writable {
            socket: self,
            waiter_epoch: epoch,
            waiter: None,
        })
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        if tx.destination != self.relay {
            return Err(io::Error::other("invalid relay destination"));
        }
        let seg = tx.segment_size.unwrap_or(tx.contents.len());
        if tx.contents.is_empty() || seg == 0 || seg > MTU {
            return Err(io::Error::other("invalid relay payload size"));
        }
        let slot = self.current_slot();
        let mut buf = [0_u8; MAX_PACKET];
        let mut sent = 0_usize;
        for chunk in tx.contents.chunks(seg) {
            let seq = self
                .seq
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| io::Error::other("exhausted relay ticket"))?;
            let wire = self
                .ticket
                .encode_into(seq, chunk, &mut buf)
                .ok_or_else(|| io::Error::other("invalid relay payload size"))?;
            match slot.io.try_send(wire) {
                Ok(_) => sent += 1,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Only report WouldBlock if nothing left the socket yet; otherwise let
                    // QUIC recover any dropped tail without duplicating already-sent packets.
                    return if sent == 0 { Err(e) } else { Ok(()) };
                }
                // Match `quinn-udp::UdpSocketState::send`: UDP send errors (notably Linux
                // `ECONNREFUSED` from ICMP Port Unreachable on a connected socket when the
                // relay stops) are non-fatal; QUIC loss detection and idle timeout handle them.
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let cap = bufs.len().min(meta.len());
        if cap == 0 {
            return Poll::Ready(Ok(0));
        }
        loop {
            let cur_epoch = self.epoch.load(Ordering::Acquire);
            let slot = self.current_slot();
            {
                let mut w = self
                    .recv_waker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *w = Some(cx.waker().clone());
            }
            match slot.io.poll_recv_ready(cx) {
                Poll::Pending => {
                    if self.epoch.load(Ordering::Acquire) != cur_epoch {
                        continue;
                    }
                    return Poll::Pending;
                }
                Poll::Ready(Err(e)) => {
                    if self.epoch.load(Ordering::Acquire) != cur_epoch {
                        continue;
                    }
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(Ok(())) => {}
            }
            match slot.io.try_io(Interest::READABLE, || {
                slot.udp
                    .recv((&slot.io).into(), &mut bufs[..cap], &mut meta[..cap])
            }) {
                Ok(n) => {
                    // UDP connect pins the source to this relay. Filter out any late
                    // cryptographically authenticated `UBRC` control frames (2^-128 false-positive
                    // probability) before handing opaque device ciphertext to Quinn.
                    let mut out = 0_usize;
                    for i in 0..n {
                        let len = meta[i].len;
                        let stride = meta[i].stride;
                        if stride == len
                            && len <= bufs[i].len()
                            && ControlPacket::is_control(&bufs[i][..len])
                            && ControlPacket::parse(&bufs[i][..len])
                                .and_then(|p| p.verify(&self.ticket, p.side()))
                                .is_some()
                        {
                            continue;
                        }
                        if out != i {
                            let (left, right) = bufs.split_at_mut(i);
                            left[out][..len].copy_from_slice(&right[0][..len]);
                            meta[out] = meta[i];
                        }
                        meta[out].addr = self.relay;
                        out += 1;
                    }
                    if out > 0 {
                        return Poll::Ready(Ok(out));
                    }
                }
                // Ignore transient errors on connected UDP sockets (Linux delivers ICMP Port
                // Unreachable as `ConnectionRefused`; Windows delivers `ConnectionReset`) so
                // Quinn's EndpointDriver keeps running until idle timeout closes the session.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => {
                    if self.epoch.load(Ordering::Acquire) != cur_epoch {
                        continue;
                    }
                    return Poll::Ready(Err(e));
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.current_slot().io.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        MAX_RELAY_TRANSMIT_SEGMENTS
    }

    fn max_receive_segments(&self) -> usize {
        self.current_slot().udp.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.current_slot().udp.may_fragment()
    }
}

struct Writable {
    socket: Arc<RelaySocket>,
    waiter_epoch: u64,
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
        loop {
            let cur_epoch = this.socket.epoch.load(Ordering::Acquire);
            if this.waiter_epoch != cur_epoch {
                this.waiter = None;
                this.waiter_epoch = cur_epoch;
            }
            {
                let mut w = this
                    .socket
                    .write_waker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *w = Some(cx.waker().clone());
            }
            let wait = this.waiter.get_or_insert_with(|| {
                let slot = this.socket.current_slot();
                Box::pin(async move { slot.io.writable().await })
            });
            match wait.as_mut().poll(cx) {
                Poll::Pending => {
                    if this.socket.epoch.load(Ordering::Acquire) != cur_epoch {
                        this.waiter = None;
                        continue;
                    }
                    return Poll::Pending;
                }
                Poll::Ready(result) => {
                    this.waiter = None;
                    if result.is_err() && this.socket.epoch.load(Ordering::Acquire) != cur_epoch {
                        continue;
                    }
                    return Poll::Ready(result);
                }
            }
        }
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
        let side = u8::from(self.fingerprint().0 >= expected.0);
        self.resume_via_relay_with_rebind(socket, relay, ticket, side, 10_000, expected)
            .await
    }

    pub(super) async fn resume_via_relay_with_rebind(
        &self,
        socket: UdpSocket,
        relay: SocketAddr,
        ticket: Ticket,
        side: u8,
        initial_control_seq: u64,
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
        let handshake_timeout = self.inner.config.idle_timeout.min(RELAY_HANDSHAKE_TIMEOUT);
        tokio::time::timeout(
            handshake_timeout,
            self.handshake_relay(socket, relay, ticket, side, initial_control_seq, expected),
        )
        .await
        .map_err(|_| TransportError::Handshake("relay QUIC handshake timed out".into()))?
    }

    async fn handshake_relay(
        &self,
        socket: UdpSocket,
        relay: SocketAddr,
        ticket: Ticket,
        side: u8,
        initial_control_seq: u64,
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
        let circuit_id = ticket.circuit().id;
        let relay_socket = Arc::new(RelaySocket::new(
            socket,
            relay,
            ticket,
            side,
            initial_control_seq,
        )?);
        let async_sock: Arc<dyn AsyncUdpSocket> = relay_socket.clone();
        let ep = Endpoint::new_with_abstract_socket(
            ec,
            server,
            async_sock,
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
        session.connection_path = ConnectionPath::Relay {
            udp_addr: relay,
            circuit_id,
        };
        session.set_relay_socket(relay_socket);
        Ok(session)
    }

    pub(super) async fn accept_relay(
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
        let (peer, protocol) = if is_v4_alpn(&connection) {
            let client_hs = read_v4_handshake_frame(&mut rx, true)
                .await?
                .ok_or(TransportError::Disconnected)?;
            if client_hs.role != HandshakeRole::Client {
                return Err(TransportError::Handshake(
                    "expected Client role in relay v4 handshake".into(),
                ));
            }
            if client_hs.protocol_version != PROTOCOL_VERSION_V4 {
                let reply = ControlHandshakeV4::new(
                    HandshakeRole::Server,
                    HandshakeMode::Standard,
                    self.local_device().clone(),
                    ControlCapabilities::NONE,
                );
                let _ = write_v4_handshake_frame(&mut tx, false, &reply).await;
                let _ = tx.finish();
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(250), tx.stopped()).await;
                return Err(TransportError::VersionMismatch {
                    peer_id: client_hs.device.id.as_str().to_owned(),
                    local_version: PROTOCOL_VERSION_V4,
                    remote_version: client_hs.protocol_version,
                });
            }
            if client_hs.mode != HandshakeMode::PersonalResume
                || client_hs.bulk_pair_token.is_some()
            {
                return Err(TransportError::Handshake(
                    "only personal resume is allowed".into(),
                ));
            }
            let local_caps = cfg.effective_capabilities_for(
                self.local_device().platform,
                HandshakeMode::PersonalResume,
            );
            let mut server_hs = ControlHandshakeV4::new(
                HandshakeRole::Server,
                HandshakeMode::PersonalResume,
                self.local_device().clone(),
                local_caps,
            );
            attach_local_capability_tlvs(&mut server_hs, &self.local_capability_tlvs());
            write_v4_handshake_frame(&mut tx, false, &server_hs).await?;
            (
                client_hs.device,
                NegotiatedProtocol::v4(local_caps, client_hs.capabilities, client_hs.tlvs),
            )
        } else {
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
            (peer, NegotiatedProtocol::legacy_v3())
        };
        let mut session = PeerSession::new(
            connection, None, peer, fp, tx, rx, cfg, false, false, None, None, protocol,
        );
        session.personal_link = Some(PersonalLink::Resume);
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use unbezel_relay_proto::{Circuit, Packet};

    use super::*;

    #[tokio::test]
    async fn relay_socket_splits_gso_transmits_and_validates_inputs() {
        let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay_addr = relay.local_addr().unwrap();
        relay
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let client_std = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let circuit = Circuit {
            id: 77,
            generation: 3,
        };
        let secret = [0xAB; 32];
        let verify_ticket = Ticket::new(circuit, &secret);
        let sock = Arc::new(
            RelaySocket::new(client_std, relay_addr, Ticket::new(circuit, &secret), 0, 1).unwrap(),
        );
        let mut poller = Arc::clone(&sock).create_io_poller();
        std::future::poll_fn(|cx| poller.as_mut().poll_writable(cx))
            .await
            .unwrap();

        // Reject invalid destination, empty body, zero segment, and oversized segment.
        let wrong_dest = SocketAddr::from((Ipv4Addr::LOCALHOST, relay_addr.port().wrapping_add(1)));
        assert!(
            sock.try_send(&Transmit {
                destination: wrong_dest,
                ecn: None,
                contents: b"hi",
                segment_size: None,
                src_ip: None,
            })
            .is_err()
        );
        assert!(
            sock.try_send(&Transmit {
                destination: relay_addr,
                ecn: None,
                contents: b"",
                segment_size: None,
                src_ip: None,
            })
            .is_err()
        );
        assert!(
            sock.try_send(&Transmit {
                destination: relay_addr,
                ecn: None,
                contents: b"abcd",
                segment_size: Some(0),
                src_ip: None,
            })
            .is_err()
        );
        let oversized = vec![0x55; MTU + 1];
        assert!(
            sock.try_send(&Transmit {
                destination: relay_addr,
                ecn: None,
                contents: &oversized,
                segment_size: Some(MTU + 1),
                src_ip: None,
            })
            .is_err()
        );

        // Multi-segment GSO transmit: two full 12-byte segments + one trailing 5-byte segment.
        let mut combined = Vec::new();
        combined.extend_from_slice(b"segment-0001");
        combined.extend_from_slice(b"segment-0002");
        combined.extend_from_slice(b"tail!");
        sock.try_send(&Transmit {
            destination: relay_addr,
            ecn: None,
            contents: &combined,
            segment_size: Some(12),
            src_ip: None,
        })
        .unwrap();

        let expected: [&[u8]; 3] = [b"segment-0001", b"segment-0002", b"tail!"];
        let mut wire = [0_u8; MAX_PACKET];
        for (expected_seq, expected_body) in expected.iter().enumerate() {
            let n = relay.recv(&mut wire).unwrap();
            let parsed = Packet::parse(&wire[..n]).unwrap();
            assert_eq!(parsed.circuit(), circuit);
            let (seq, body) = parsed.verify(&verify_ticket).unwrap();
            assert_eq!(seq, expected_seq as u64);
            assert_eq!(body, *expected_body);
        }
    }

    #[tokio::test]
    async fn relay_socket_poll_recv_delivers_batched_datagrams() {
        let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let client_std = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client_addr = client_std.local_addr().unwrap();
        let ticket = Ticket::new(
            Circuit {
                id: 9,
                generation: 1,
            },
            &[0xCD; 32],
        );
        let sock = RelaySocket::new(client_std, relay_addr, ticket, 0, 1).unwrap();

        let sent = [b"pkt-zero", b"pkt-one!", b"pkt-two!"];
        for payload in sent {
            relay.send_to(payload, client_addr).unwrap();
        }

        let mut received = Vec::new();
        let mut pool = vec![0_u8; 8 * MAX_PACKET];
        while received.len() < sent.len() {
            let mut bufs: Vec<_> = pool
                .as_chunks_mut::<MAX_PACKET>()
                .0
                .iter_mut()
                .map(|slot| IoSliceMut::new(slot))
                .collect();
            let mut meta = [RecvMeta::default(); 8];
            let n = std::future::poll_fn(|cx| sock.poll_recv(cx, &mut bufs, &mut meta))
                .await
                .unwrap();
            assert!(n >= 1);
            for (buf, m) in bufs[..n].iter().zip(&meta[..n]) {
                assert_eq!(m.addr, relay_addr);
                for seg in buf[..m.len].chunks(m.stride.max(1)) {
                    received.push(seg.to_vec());
                }
            }
        }
        assert_eq!(received.len(), sent.len());
        for (got, want) in received.iter().zip(sent) {
            assert_eq!(got.as_slice(), want);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn relay_socket_rebind_udp_completes_ubrc_handshake_and_switches_port() {
        use unbezel_relay_proto::{
            CONTROL_FLAG_PEER_BOUND, CONTROL_PACKET, ControlFrame, ControlOp, TAG,
        };

        let relay = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let circuit = Circuit {
            id: 505,
            generation: 2,
        };
        let secret = [0x5A; 32];
        let ticket = Ticket::new(circuit, &secret);
        let server_ticket = Ticket::new(circuit, &secret);

        let initial_std = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let initial_addr = initial_std.local_addr().unwrap();
        let sock = Arc::new(RelaySocket::new(initial_std, relay_addr, ticket, 0, 100).unwrap());

        // Spawn a mock UBRC server that validates strictly increasing seq, issues challenge + ack,
        // and echoes a data datagram back to the newly rebound source port.
        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut reply = [0u8; CONTROL_PACKET];
            let challenge_cookie = [0x33; TAG];
            let mut last_seq = 0_u64;
            let mut bound_addr: Option<SocketAddr> = None;

            for _ in 0..8 {
                let (n, from) =
                    tokio::time::timeout(Duration::from_secs(3), relay.recv_from(&mut buf))
                        .await
                        .unwrap()
                        .unwrap();
                if ControlPacket::is_control(&buf[..n]) {
                    let frame = ControlPacket::parse(&buf[..n])
                        .and_then(|p| p.verify(&server_ticket, 0))
                        .expect("valid UBRC frame");
                    assert!(
                        frame.seq > last_seq,
                        "rebind UBRC seq must be strictly increasing ({} <= {last_seq})",
                        frame.seq
                    );
                    last_seq = frame.seq;
                    match frame.op {
                        ControlOp::BindRequest => {
                            let resp = ControlFrame {
                                op: ControlOp::BindChallenge,
                                side: 0,
                                flags: CONTROL_FLAG_PEER_BOUND,
                                circuit,
                                seq: frame.seq,
                                token: challenge_cookie,
                            }
                            .encode(&server_ticket, &mut reply)
                            .unwrap();
                            relay.send_to(resp, from).await.unwrap();
                        }
                        ControlOp::BindConfirm => {
                            assert_eq!(frame.token, challenge_cookie);
                            bound_addr = Some(from);
                            let resp = ControlFrame {
                                op: ControlOp::BindAck,
                                side: 0,
                                flags: CONTROL_FLAG_PEER_BOUND,
                                circuit,
                                seq: frame.seq,
                                token: [0; TAG],
                            }
                            .encode(&server_ticket, &mut reply)
                            .unwrap();
                            relay.send_to(resp, from).await.unwrap();
                            // Deliver a post-rebind datagram to the new socket address.
                            relay.send_to(b"after-rebind!", from).await.unwrap();
                            break;
                        }
                        _ => {}
                    }
                }
            }
            bound_addr.expect("rebound source addr")
        });

        // Park a receiver future on the OLD socket BEFORE calling rebind_udp(), verifying that
        // rebind wakes the parked poll_recv and receives traffic from the NEW socket.
        let recv_sock = Arc::clone(&sock);
        let recv_task = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET];
            let mut meta = [RecvMeta::default(); 1];
            let n = std::future::poll_fn(|cx| {
                let mut slices = [IoSliceMut::new(&mut buf)];
                recv_sock.poll_recv(cx, &mut slices, &mut meta)
            })
            .await
            .unwrap();
            assert_eq!(n, 1);
            buf[..meta[0].len].to_vec()
        });
        tokio::task::yield_now().await;

        let status = sock.rebind_udp(Duration::from_secs(3)).await.unwrap();
        assert!(status.peer_bound);
        let new_addr = sock.local_addr().unwrap();
        assert_ne!(
            new_addr, initial_addr,
            "rebind must switch to a fresh local UDP socket"
        );

        let server_saw_addr = server_task.await.unwrap();
        assert_eq!(server_saw_addr, new_addr);
        let payload = tokio::time::timeout(Duration::from_secs(2), recv_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, b"after-rebind!");
    }
}
