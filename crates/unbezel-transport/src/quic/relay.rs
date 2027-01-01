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
    udp::{RecvMeta, Transmit, UdpSocketState},
};
use tokio::io::Interest;
use unbezel_relay_proto::{ControlPacket, MAX_PACKET, MTU, Ticket};

use super::{
    Arc, ConnectionPath, ControlCapabilities, ControlHandshakeV4, ControlMessage, Endpoint,
    EndpointConfig, HandshakeMode, HandshakeRole, InitialHandshakePayload, NegotiatedProtocol,
    Ordering, PROTOCOL_VERSION, PROTOCOL_VERSION_V4, PeerFingerprint, PeerSession, PersonalLink,
    QuicNode, RESUME, SocketAddr, TransportConfig, TransportError, TrustStore,
    UDP_SOCKET_BUFFER_TARGETS, build_interactive_client_config, build_server_config,
    extract_peer_fingerprint, is_v4_alpn, read_control_frame, read_v4_handshake_frame,
    validate_hello, write_control_frame, write_v4_handshake_frame,
};

/// Maximum QUIC datagrams Quinn may pack into a single `Transmit` for `RelaySocket::try_send`.
const MAX_RELAY_TRANSMIT_SEGMENTS: usize = 16;
/// Upper bound for completing the relayed 1-RTT QUIC handshake once both peers bind on UDP.
/// Kept separate from the steady-state `idle_timeout` (45 s) so stalled handshakes fail fast.
const RELAY_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug)]
struct RelaySocket {
    io: tokio::net::UdpSocket,
    udp: UdpSocketState,
    relay: SocketAddr,
    ticket: Ticket,
    seq: AtomicU64,
}

impl RelaySocket {
    fn new(socket: UdpSocket, relay: SocketAddr, ticket: Ticket) -> io::Result<Self> {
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
            relay,
            ticket,
            seq: AtomicU64::new(0),
        })
    }
}

impl AsyncUdpSocket for RelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable {
            socket: self,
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
            match self.io.try_send(wire) {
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
            ready!(self.io.poll_recv_ready(cx))?;
            match self.io.try_io(Interest::READABLE, || {
                self.udp
                    .recv((&self.io).into(), &mut bufs[..cap], &mut meta[..cap])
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
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        MAX_RELAY_TRANSMIT_SEGMENTS
    }

    fn max_receive_segments(&self) -> usize {
        self.udp.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.udp.may_fragment()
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
        let handshake_timeout = self.inner.config.idle_timeout.min(RELAY_HANDSHAKE_TIMEOUT);
        tokio::time::timeout(
            handshake_timeout,
            self.handshake_relay(socket, relay, ticket, expected),
        )
        .await
        .map_err(|_| TransportError::Handshake("relay QUIC handshake timed out".into()))?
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
        let circuit_id = ticket.circuit().id;
        let socket = RelaySocket::new(socket, relay, ticket)?;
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
        session.connection_path = ConnectionPath::Relay {
            udp_addr: relay,
            circuit_id,
        };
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
            let server_hs = ControlHandshakeV4::new(
                HandshakeRole::Server,
                HandshakeMode::PersonalResume,
                self.local_device().clone(),
                local_caps,
            );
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
            RelaySocket::new(client_std, relay_addr, Ticket::new(circuit, &secret)).unwrap(),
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
        let sock = RelaySocket::new(client_std, relay_addr, ticket).unwrap();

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
}
