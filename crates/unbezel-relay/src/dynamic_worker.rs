//! Production Share-Nothing UDP forwarding worker driven by [`DynamicRouter`].
//!
//! Each worker runs on a dedicated OS thread with zero Tokio overhead, owns its
//! UDP socket, RX pool, TX scratch, and routing table exclusively, and drains
//! control-plane commands (`InstallGrant`, `RevokeCircuit`, `RevokeAccount`,
//! `Snapshot`) at batch boundaries via a race-free wake pipe.

use std::{
    io::{self, IoSliceMut, PipeReader, PipeWriter, Write},
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use quinn_udp::{RecvMeta, UdpSocketState};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use unbezel_relay_proto::{
    CONTROL_PACKET, ControlPacket, HEADER, MAX_PACKET, STUN_MAX_RESPONSE_LEN,
    is_stun_binding_request,
};

use crate::{
    SECOND,
    dynamic::{DynamicConfig, DynamicGrant, DynamicRouter, DynamicStats},
    worker::{
        BatchScratch, PreparedPacket, RX_BATCH_GRO, SendRecorder, TX_GROUP_CHUNK,
        compute_p99_us, flush_prepared_batch, record_sample_latency, send_single,
        tune_socket_buffers,
    },
};

/// Bounded control-plane command queue depth per worker shard.
const CMD_QUEUE_CAPACITY: usize = 1024;
/// Interval between incremental expiry + cookie-rotation maintenance ticks.
const MAINTENANCE_INTERVAL_NS: u64 = SECOND;
/// Maximum circuit slots scanned per maintenance tick (bounded O(1) cost).
const GC_SCAN_SLOTS: usize = 256;

impl SendRecorder for DynamicRouter {
    #[inline]
    fn record_ok(&mut self, payload_len: usize) {
        self.record_send_ok(payload_len);
    }

    #[inline]
    fn record_result(&mut self, budget_idx: usize, payload_len: usize, ok: bool) {
        self.record_send_result(budget_idx, payload_len, ok);
    }
}

/// Control-plane commands processed synchronously by the owning worker thread.
#[derive(Debug)]
pub enum WorkerCmd {
    InstallGrant {
        grant: Box<DynamicGrant>,
        reply: mpsc::SyncSender<Result<(), &'static str>>,
    },
    RevokeCircuit {
        circuit_id: u64,
        reply: mpsc::SyncSender<bool>,
    },
    RevokeAccount {
        account_id: u64,
        reply: mpsc::SyncSender<u64>,
    },
    IsCircuitReusable {
        circuit_id: u64,
        side: usize,
        reply: mpsc::SyncSender<bool>,
    },
    RenewCircuit {
        circuit_id: u64,
        ttl_secs: u32,
        reply: mpsc::SyncSender<Option<u32>>,
    },
    Snapshot {
        reply: mpsc::SyncSender<DynamicStats>,
    },
}

/// Thread-safe handle held by the control plane to manage one Share-Nothing worker shard.
#[derive(Debug)]
pub struct WorkerHandle {
    shard_id: usize,
    local_addr: SocketAddr,
    cmd_tx: SyncSender<WorkerCmd>,
    stop: Arc<AtomicBool>,
    wake_pending: Arc<AtomicBool>,
    wake_tx: Mutex<Option<PipeWriter>>,
    thread: Mutex<Option<JoinHandle<io::Result<DynamicStats>>>>,
}

impl WorkerHandle {
    #[inline]
    pub const fn shard_id(&self) -> usize {
        self.shard_id
    }

    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel)
            && let Ok(mut guard) = self.wake_tx.lock()
            && let Some(writer) = guard.as_mut()
        {
            let _ = writer.write_all(&[1]);
        }
    }

    fn send_cmd(&self, cmd: WorkerCmd) -> Result<(), &'static str> {
        if self.stop.load(Ordering::Acquire) {
            return Err("worker shutting down");
        }
        self.cmd_tx
            .try_send(cmd)
            .map_err(|_| "worker command queue full or disconnected")?;
        self.wake();
        Ok(())
    }

    pub fn install_grant(&self, grant: DynamicGrant) -> Result<(), &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::InstallGrant {
            grant: Box::new(grant),
            reply: tx,
        })?;
        rx.recv().map_err(|_| "worker stopped before reply")?
    }

    pub fn revoke_circuit(&self, circuit_id: u64) -> Result<bool, &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::RevokeCircuit {
            circuit_id,
            reply: tx,
        })?;
        rx.recv().map_err(|_| "worker stopped before reply")
    }

    pub fn revoke_account(&self, account_id: u64) -> Result<u64, &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::RevokeAccount {
            account_id,
            reply: tx,
        })?;
        rx.recv().map_err(|_| "worker stopped before reply")
    }

    pub fn is_circuit_reusable(&self, circuit_id: u64, side: usize) -> Result<bool, &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::IsCircuitReusable {
            circuit_id,
            side,
            reply: tx,
        })?;
        rx.recv().map_err(|_| "worker stopped before reply")
    }

    pub fn renew_circuit(
        &self,
        circuit_id: u64,
        ttl_secs: u32,
    ) -> Result<Option<u32>, &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::RenewCircuit {
            circuit_id,
            ttl_secs,
            reply: tx,
        })?;
        rx.recv().map_err(|_| "worker stopped before reply")
    }

    pub fn snapshot(&self) -> Result<DynamicStats, &'static str> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_cmd(WorkerCmd::Snapshot { reply: tx })?;
        rx.recv().map_err(|_| "worker stopped before reply")
    }

    /// Gracefully stops the worker thread and returns its final statistics.
    pub fn shutdown(&self) -> io::Result<DynamicStats> {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.wake_tx.lock() {
            // Closing the write end triggers POLLHUP immediately on Unix.
            guard.take();
        }
        let handle = self
            .thread
            .lock()
            .map_err(|_| io::Error::other("worker handle poisoned"))?
            .take();
        match handle {
            Some(h) => h.join().map_err(|_| io::Error::other("worker panicked"))?,
            None => Ok(DynamicStats::default()),
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Builder/entry point for spawning a production Share-Nothing dynamic UDP worker.
#[derive(Debug)]
pub struct DynamicWorker;

impl DynamicWorker {
    pub fn spawn(
        shard_id: usize,
        bind_addr: SocketAddr,
        config: DynamicConfig,
    ) -> io::Result<WorkerHandle> {
        let router = DynamicRouter::new(config, Instant::now()).map_err(io::Error::other)?;
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;

        let (cmd_tx, cmd_rx) = mpsc::sync_channel(CMD_QUEUE_CAPACITY);
        let (wake_rx, wake_tx) = io::pipe()?;
        let stop = Arc::new(AtomicBool::new(false));
        let wake_pending = Arc::new(AtomicBool::new(false));

        let stop_bg = Arc::clone(&stop);
        let wake_pending_bg = Arc::clone(&wake_pending);
        let thread = thread::Builder::new()
            .name(format!("unbezel-relay-{shard_id}"))
            .spawn(move || {
                run_dynamic_worker(
                    router,
                    &socket,
                    &cmd_rx,
                    wake_rx,
                    &stop_bg,
                    &wake_pending_bg,
                )
            })?;

        Ok(WorkerHandle {
            shard_id,
            local_addr,
            cmd_tx,
            stop,
            wake_pending,
            wake_tx: Mutex::new(Some(wake_tx)),
            thread: Mutex::new(Some(thread)),
        })
    }
}

fn run_dynamic_worker(
    mut router: DynamicRouter,
    socket: &UdpSocket,
    cmd_rx: &Receiver<WorkerCmd>,
    mut wake_rx: PipeReader,
    stop: &AtomicBool,
    wake_pending: &AtomicBool,
) -> io::Result<DynamicStats> {
    let udp = UdpSocketState::new(socket.into())?;
    tune_socket_buffers(&udp, socket);
    router.stats.socket_receive_bytes = udp.recv_buffer_size(socket.into()).ok();
    router.stats.socket_send_bytes = udp.send_buffer_size(socket.into()).ok();

    let gro_or_win = udp.gro_segments() > 1 || cfg!(windows);
    let capacity = if gro_or_win { 65536 } else { MAX_PACKET + 1 };
    let mut max_gso = udp.max_gso_segments().min(TX_GROUP_CHUNK);
    let use_quinn_rx = quinn_udp::BATCH_SIZE > 1 || gro_or_win;
    let batch = if gro_or_win {
        RX_BATCH_GRO.min(quinn_udp::BATCH_SIZE.max(16))
    } else if use_quinn_rx {
        (quinn_udp::BATCH_SIZE * 2).min(TX_GROUP_CHUNK)
    } else {
        1
    };
    router.stats.receive_pool_bytes = batch * capacity;

    let mut histogram = [0_u64; 1025];
    let mut sampled = 0_u64;
    let mut last_maintenance_ns = 0_u64;
    let mut control_reply = [0_u8; CONTROL_PACKET];
    let mut stun_reply = [0_u8; STUN_MAX_RESPONSE_LEN];

    let mut pool = vec![0_u8; batch * capacity];
    let mut buffers: Vec<_> = pool
        .chunks_exact_mut(capacity)
        .map(IoSliceMut::new)
        .collect();
    let mut meta = vec![RecvMeta::default(); batch];
    let mut scratch = BatchScratch::new(batch, max_gso);

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }

        let now = Instant::now();
        let now_ns = router.now_ns(now);
        drain_commands(&mut router, cmd_rx, now_ns, &histogram);

        if now_ns.saturating_sub(last_maintenance_ns) >= MAINTENANCE_INTERVAL_NS {
            router.expire_stale(now_ns, GC_SCAN_SLOTS);
            router.maybe_rotate_cookie_key(now_ns);
            last_maintenance_ns = now_ns;
        }

        let more = if use_quinn_rx {
            process_dynamic_batched(
                &udp,
                socket,
                &mut buffers,
                &mut meta,
                &mut max_gso,
                &mut scratch,
                &mut router,
                &mut control_reply,
                &mut stun_reply,
                &mut histogram,
                &mut sampled,
            )?
        } else {
            process_dynamic_direct(
                socket,
                &mut buffers[0],
                &mut router,
                &mut control_reply,
                &mut stun_reply,
                &mut histogram,
                &mut sampled,
            )?
        };

        if more {
            continue;
        }

        if stop.load(Ordering::Acquire) {
            break;
        }
        // Drain any command that raced while we were processing packets before sleeping.
        let idle_ns = router.now_ns(Instant::now());
        drain_commands(&mut router, cmd_rx, idle_ns, &histogram);

        if wait_socket_or_cmd(socket, &mut wake_rx, wake_pending, stop)? {
            break;
        }
    }

    router.stats.dispatch_p99_us = compute_p99_us(&histogram);
    Ok(router.stats)
}

fn drain_commands(
    router: &mut DynamicRouter,
    cmd_rx: &Receiver<WorkerCmd>,
    now_ns: u64,
    histogram: &[u64; 1025],
) {
    loop {
        match cmd_rx.try_recv() {
            Ok(WorkerCmd::InstallGrant { grant, reply }) => {
                let _ = reply.send(router.install_grant(&grant, now_ns));
            }
            Ok(WorkerCmd::RevokeCircuit { circuit_id, reply }) => {
                let _ = reply.send(router.revoke_circuit(circuit_id));
            }
            Ok(WorkerCmd::RevokeAccount { account_id, reply }) => {
                let _ = reply.send(router.revoke_account(account_id));
            }
            Ok(WorkerCmd::IsCircuitReusable {
                circuit_id,
                side,
                reply,
            }) => {
                let _ = reply.send(router.is_circuit_reusable(now_ns, circuit_id, side));
            }
            Ok(WorkerCmd::RenewCircuit {
                circuit_id,
                ttl_secs,
                reply,
            }) => {
                let _ = reply.send(router.renew_circuit(now_ns, circuit_id, ttl_secs));
            }
            Ok(WorkerCmd::Snapshot { reply }) => {
                let mut snap = router.stats.clone();
                snap.dispatch_p99_us = compute_p99_us(histogram);
                let _ = reply.send(snap);
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
}

/// Parks in `poll` with 0% idle CPU until UDP data arrives, a command wakes the pipe,
/// shutdown closes the pipe, or the 1s maintenance timer fires. Returns `true` on stop.
fn wait_socket_or_cmd(
    socket: &UdpSocket,
    wake_rx: &mut PipeReader,
    wake_pending: &AtomicBool,
    stop: &AtomicBool,
) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::{io::Read, time::Duration};
        let timeout = Duration::from_secs(1);
        let ts = Timespec::try_from(timeout).map_err(io::Error::other)?;
        let mut fds = [
            PollFd::new(socket, PollFlags::IN),
            PollFd::new(&*wake_rx, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&ts)) {
            Ok(_) => {
                let revents = fds[1].revents();
                if revents.contains(PollFlags::IN) {
                    let mut byte = [0_u8; 1];
                    let _ = wake_rx.read(&mut byte);
                    wake_pending.store(false, Ordering::Release);
                }
                Ok(revents.contains(PollFlags::HUP) || stop.load(Ordering::Acquire))
            }
            Err(rustix::io::Errno::INTR) => Ok(stop.load(Ordering::Acquire)),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    #[cfg(not(unix))]
    {
        let _ = (wake_rx, wake_pending);
        let ts = Timespec::try_from(crate::worker::IDLE_POLL_SLICE).map_err(io::Error::other)?;
        let mut fds = [PollFd::new(socket, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(stop.load(Ordering::Acquire)),
            Err(err) => Err(io::Error::from(err)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_dynamic_batched(
    udp: &UdpSocketState,
    socket: &UdpSocket,
    buffers: &mut [IoSliceMut<'_>],
    meta: &mut [RecvMeta],
    max_gso: &mut usize,
    scratch: &mut BatchScratch,
    router: &mut DynamicRouter,
    control_reply: &mut [u8; CONTROL_PACKET],
    stun_reply: &mut [u8; STUN_MAX_RESPONSE_LEN],
    histogram: &mut [u64; 1025],
    sampled: &mut u64,
) -> io::Result<bool> {
    let mut filled = 0_usize;
    let mut hit_would_block = false;
    while filled < buffers.len() {
        let end = (filled + quinn_udp::BATCH_SIZE).min(buffers.len());
        match udp.recv(socket.into(), &mut buffers[filled..end], &mut meta[filled..end]) {
            Ok(0) => {
                hit_would_block = true;
                break;
            }
            Ok(n) => {
                filled += n;
                if n < end - filled + n {
                    // Short `recvmsg_x`/`recvmmsg` means kernel queue is empty.
                    hit_would_block = true;
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                hit_would_block = true;
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(e) => return Err(e),
        }
    }
    if filled == 0 {
        return Ok(false);
    }

    let now = Instant::now();
    let now_ns = router.now_ns(now);
    let forwarded_before = router.stats.forwarded;
    scratch.prepared.clear();

    for (buf_idx, (buf, m)) in buffers[..filled].iter().zip(&meta[..filled]).enumerate() {
        if m.len == 0 || m.len > buf.len() || m.stride == 0 {
            router.stats.malformed += 1;
            continue;
        }
        let mut offset = 0_usize;
        while offset < m.len {
            let pkt_end = (offset + m.stride).min(m.len);
            let packet = &buf[offset..pkt_end];
            if ControlPacket::is_control(packet) {
                if let Some(reply_len) =
                    router.handle_control(now_ns, m.addr, packet, control_reply)
                {
                    let _ = send_single(socket, m.addr, &control_reply[..reply_len]);
                }
            } else if is_stun_binding_request(packet) {
                if let Some(reply_len) = router.handle_stun(now_ns, m.addr, packet, stun_reply) {
                    let _ = send_single(socket, m.addr, &stun_reply[..reply_len]);
                }
            } else if let Some(fwd) = router.prepare_forward_ns(now_ns, m.addr, packet) {
                scratch.prepared.push(PreparedPacket {
                    dest: fwd.dest,
                    buf_idx: buf_idx as u16,
                    offset: (offset + HEADER) as u32,
                    len: fwd.payload.len() as u16,
                    budget_idx: fwd.budget_idx as u16,
                });
                if scratch.prepared.len() == TX_GROUP_CHUNK {
                    flush_prepared_batch(udp, socket, buffers, max_gso, scratch, router);
                    scratch.prepared.clear();
                }
            }
            offset = pkt_end;
        }
    }

    if !scratch.prepared.is_empty() {
        flush_prepared_batch(udp, socket, buffers, max_gso, scratch, router);
    }
    if router.stats.forwarded != forwarded_before {
        record_sample_latency(now, histogram, sampled);
    }
    Ok(!hit_would_block)
}

fn process_dynamic_direct(
    socket: &UdpSocket,
    buf: &mut [u8],
    router: &mut DynamicRouter,
    control_reply: &mut [u8; CONTROL_PACKET],
    stun_reply: &mut [u8; STUN_MAX_RESPONSE_LEN],
    histogram: &mut [u64; 1025],
    sampled: &mut u64,
) -> io::Result<bool> {
    let first = loop {
        match socket.recv_from(buf) {
            Ok(pair) => break Some(pair),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break None,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(e) => return Err(e),
        }
    };
    let Some(mut received) = first else {
        return Ok(false);
    };

    let now = Instant::now();
    let now_ns = router.now_ns(now);
    let forwarded_before = router.stats.forwarded;
    let mut count = 0_usize;
    loop {
        let (len, src) = received;
        let packet = &buf[..len];
        if ControlPacket::is_control(packet) {
            if let Some(reply_len) = router.handle_control(now_ns, src, packet, control_reply) {
                let _ = send_single(socket, src, &control_reply[..reply_len]);
            }
        } else if is_stun_binding_request(packet) {
            if let Some(reply_len) = router.handle_stun(now_ns, src, packet, stun_reply) {
                let _ = send_single(socket, src, &stun_reply[..reply_len]);
            }
        } else if let Some(fwd) = router.prepare_forward_ns(now_ns, src, packet) {
            let ok = send_single(socket, fwd.dest, fwd.payload);
            router.record_send_result(fwd.budget_idx, fwd.payload.len(), ok);
        }
        count += 1;
        if count >= TX_GROUP_CHUNK {
            if router.stats.forwarded != forwarded_before {
                record_sample_latency(now, histogram, sampled);
            }
            return Ok(true);
        }
        received = match socket.recv_from(buf) {
            Ok(pair) => pair,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
    }
    if router.stats.forwarded != forwarded_before {
        record_sample_latency(now, histogram, sampled);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, time::Duration};

    use unbezel_relay_proto::{ControlOp, TAG, Ticket};

    use super::*;
    use crate::dynamic::DynamicPeer;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dynamic_worker_validates_both_peers_forwards_and_revokes_live() {
        let handle = DynamicWorker::spawn(
            0,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            DynamicConfig::default(),
        )
        .unwrap();
        let relay_addr = handle.local_addr();

        let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let timeout = Some(Duration::from_secs(2));
        sock_a.set_read_timeout(timeout).unwrap();
        sock_b.set_read_timeout(timeout).unwrap();

        let grant = DynamicGrant {
            id: 777,
            generation: 1,
            account: 42,
            ttl_secs: 60,
            peers: [
                DynamicPeer {
                    fingerprint: [1; 32],
                    secret: [0x11; 32],
                    prebound: None,
                },
                DynamicPeer {
                    fingerprint: [2; 32],
                    secret: [0x22; 32],
                    prebound: None,
                },
            ],
            quota: None,
        };
        let ticket_a = Ticket::new(grant.circuit(), &grant.peers[0].secret);
        let ticket_b = Ticket::new(grant.circuit(), &grant.peers[1].secret);
        handle.install_grant(grant).unwrap();

        // Both peers complete 1-RTT UBRC return-routability bind over real UDP sockets.
        for (sock, ticket, side) in [(&sock_a, &ticket_a, 0_u8), (&sock_b, &ticket_b, 1_u8)] {
            let mut req_buf = [0_u8; CONTROL_PACKET];
            let req = unbezel_relay_proto::ControlFrame {
                op: ControlOp::BindRequest,
                side,
                flags: 0,
                circuit: ticket.circuit(),
                seq: 1,
                token: [0xAA; TAG],
            }
            .encode(ticket, &mut req_buf)
            .unwrap();
            sock.send_to(req, relay_addr).unwrap();

            let mut chal_buf = [0_u8; CONTROL_PACKET];
            let (n, from) = sock.recv_from(&mut chal_buf).unwrap();
            assert_eq!(n, CONTROL_PACKET);
            assert_eq!(from, relay_addr);
            let chal = ControlPacket::parse(&chal_buf)
                .unwrap()
                .verify(ticket, side)
                .unwrap();
            assert_eq!(chal.op, ControlOp::BindChallenge);

            let mut conf_buf = [0_u8; CONTROL_PACKET];
            let conf = unbezel_relay_proto::ControlFrame {
                op: ControlOp::BindConfirm,
                side,
                flags: 0,
                circuit: ticket.circuit(),
                seq: 2,
                token: chal.token,
            }
            .encode(ticket, &mut conf_buf)
            .unwrap();
            sock.send_to(conf, relay_addr).unwrap();

            let mut ack_buf = [0_u8; CONTROL_PACKET];
            let (n, _) = sock.recv_from(&mut ack_buf).unwrap();
            assert_eq!(n, CONTROL_PACKET);
            let ack = ControlPacket::parse(&ack_buf)
                .unwrap()
                .verify(ticket, side)
                .unwrap();
            assert_eq!(ack.op, ControlOp::BindAck);
            if side == 1 {
                assert!(ack.peer_bound());
            }
        }

        // Bidirectional UBR3 data forwarding works!
        let mut wire = [0_u8; MAX_PACKET];
        let pkt_ab = ticket_a.encode(1, b"ping-from-a", &mut wire).unwrap();
        sock_a.send_to(pkt_ab, relay_addr).unwrap();
        let mut rx = [0_u8; 64];
        let n = sock_b.recv(&mut rx).unwrap();
        assert_eq!(&rx[..n], b"ping-from-a");

        let pkt_ba = ticket_b.encode(1, b"pong-from-b", &mut wire).unwrap();
        sock_b.send_to(pkt_ba, relay_addr).unwrap();
        let n = sock_a.recv(&mut rx).unwrap();
        assert_eq!(&rx[..n], b"pong-from-b");

        // Live online revocation stops forwarding immediately!
        assert!(handle.revoke_circuit(777).unwrap());
        let pkt_revoked = ticket_a.encode(2, b"after-revoke", &mut wire).unwrap();
        sock_a.send_to(pkt_revoked, relay_addr).unwrap();
        sock_b
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        assert!(sock_b.recv(&mut rx).is_err());

        let stats = handle.shutdown().unwrap();
        assert_eq!(stats.forwarded, 2);
        assert_eq!(stats.bindings_completed, 2);
        assert_eq!(stats.circuits_revoked, 1);
        assert!(stats.denied >= 1);
    }

    #[test]
    fn dynamic_worker_answers_rfc5389_stun_on_shared_udp_port() {
        let handle = DynamicWorker::spawn(
            0,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            DynamicConfig::default(),
        )
        .unwrap();
        let relay_addr = handle.local_addr();

        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let client_addr = client.local_addr().unwrap();

        let tx_id = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
        let req = unbezel_relay_proto::encode_stun_binding_request(tx_id);
        client.send_to(&req, relay_addr).unwrap();

        let mut rx = [0_u8; 64];
        let (n, from) = client.recv_from(&mut rx).unwrap();
        assert_eq!(from, relay_addr);
        let mapped = unbezel_relay_proto::decode_stun_binding_response(&rx[..n], tx_id).unwrap();
        assert_eq!(mapped, client_addr);

        let stats = handle.shutdown().unwrap();
        assert_eq!(stats.stun_requests, 1);
        assert_eq!(stats.malformed, 0);
    }
}
