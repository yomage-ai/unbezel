use std::{
    io::{self, IoSliceMut, PipeReader},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use quinn_udp::{RecvMeta, Transmit, UdpSocketState};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use unbezel_relay_proto::{HEADER, MAX_PACKET};

use super::{Config, Router, Stats};

/// Cascading OS UDP `SO_RCVBUF` / `SO_SNDBUF` targets (7 MiB down to 1 MiB).
const UDP_SOCKET_BUFFER_TARGETS: [usize; 5] = [
    7 << 20,
    6 << 20,
    4 << 20,
    2 << 20,
    1 << 20,
];

/// Maximum datagrams drained per batch when GRO or Windows requires 64 KiB buffers.
pub(crate) const RX_BATCH_GRO: usize = 32;

/// Maximum coalesced payload per GSO/`sendmsg_x` transmit (stays under IPv4/UDP 64 KiB cap).
const MAX_GSO_PAYLOAD_BYTES: usize = 60 * 1024;

/// Maximum items processed per bitmask-grouped TX chunk.
pub(crate) const TX_GROUP_CHUNK: usize = 64;

/// Idle poll slice when no wake pipe is attached (`run_blocking(&AtomicBool)` or Windows).
pub(crate) const IDLE_POLL_SLICE: Duration = Duration::from_millis(20);

/// Upper bound on any single `poll` timeout (matches `Config::ttl_secs` max of 3600 s).
#[cfg(unix)]
const MAX_POLL_TIMEOUT: Duration = Duration::from_secs(3600);

/// Sample dispatch latency on the first forwarded batch/packet and every 32nd thereafter.
const HISTOGRAM_SAMPLE_MASK: u64 = 31;

/// Monomorphized accounting hook shared between static [`Router`] and production [`DynamicRouter`].
pub(crate) trait SendRecorder {
    fn record_ok(&mut self, payload_len: usize);
    fn record_result(&mut self, budget_idx: usize, payload_len: usize, ok: bool);
}

impl SendRecorder for Router {
    #[inline]
    fn record_ok(&mut self, payload_len: usize) {
        self.record_send_ok(payload_len);
    }

    #[inline]
    fn record_result(&mut self, budget_idx: usize, payload_len: usize, ok: bool) {
        self.record_send_result(budget_idx, payload_len, ok);
    }
}

/// Compact zero-copy reference into the worker's RX buffer pool.
#[derive(Clone, Copy)]
pub(crate) struct PreparedPacket {
    pub(crate) dest: SocketAddr,
    pub(crate) buf_idx: u16,
    pub(crate) offset: u32,
    pub(crate) len: u16,
    pub(crate) budget_idx: u16,
}

#[derive(Debug)]
pub struct Worker {
    router: Router,
    socket: UdpSocket,
}

impl Worker {
    pub fn bind(config: Config) -> io::Result<Self> {
        let router = Router::new(config, Instant::now()).map_err(io::Error::other)?;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self { router, socket })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// One worker owns its table, receive buffers and counters. No task per packet.
    ///
    /// Runs the tight synchronous forwarding engine on a blocking OS thread and bridges
    /// the async `stop` signal via an instant wake pipe without Tokio overhead on the hot path.
    pub async fn run(self, stop: impl Future<Output = ()>) -> io::Result<Stats> {
        struct DropStop {
            flag: Arc<AtomicBool>,
            wake_tx: Option<io::PipeWriter>,
        }
        impl Drop for DropStop {
            fn drop(&mut self) {
                self.flag.store(true, Ordering::Release);
                self.wake_tx.take();
            }
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (wake_rx, wake_tx) = io::pipe()?;
        let mut guard = DropStop {
            flag: Arc::clone(&stop_flag),
            wake_tx: Some(wake_tx),
        };
        let worker_stop = Arc::clone(&stop_flag);
        let mut handle =
            tokio::task::spawn_blocking(move || self.run_loop(&worker_stop, Some(&wake_rx)));
        tokio::pin!(stop);
        tokio::select! {
            biased;
            res = &mut handle => res.map_err(io::Error::other)?,
            () = &mut stop => {
                guard.flag.store(true, Ordering::Release);
                guard.wake_tx.take();
                handle.await.map_err(io::Error::other)?
            }
        }
    }

    /// Tight synchronous single-core UDP forwarding loop with zero Tokio overhead.
    pub fn run_blocking(self, stop: &AtomicBool) -> io::Result<Stats> {
        self.run_loop(stop, None)
    }

    /// Tight synchronous single-core UDP forwarding loop with an optional wake pipe.
    ///
    /// On Unix, closing or writing to the paired `PipeWriter` wakes `poll` immediately
    /// while idle CPU stays at 0% across the entire configured TTL.
    pub fn run_blocking_with_wake(
        self,
        stop: &AtomicBool,
        wake: &PipeReader,
    ) -> io::Result<Stats> {
        self.run_loop(stop, Some(wake))
    }

    fn run_loop(mut self, stop: &AtomicBool, wake: Option<&PipeReader>) -> io::Result<Stats> {
        let udp = UdpSocketState::new((&self.socket).into())?;
        tune_socket_buffers(&udp, &self.socket);
        self.router.stats.socket_receive_bytes = udp.recv_buffer_size((&self.socket).into()).ok();
        self.router.stats.socket_send_bytes = udp.send_buffer_size((&self.socket).into()).ok();

        let gro_or_win = udp.gro_segments() > 1 || cfg!(windows);
        // An extra byte distinguishes oversized datagrams from valid full ones.
        // GRO can coalesce a complete train. Windows reports oversized UDP as an error.
        let capacity = if gro_or_win { 65536 } else { MAX_PACKET + 1 };
        let max_gso = udp.max_gso_segments().min(TX_GROUP_CHUNK);
        let use_quinn_rx = quinn_udp::BATCH_SIZE > 1 || gro_or_win;
        // Drain up to 64 MTU-sized datagrams per RX->auth->TX pass (2x `recvmsg_x` /
        // `recvmmsg`) to keep RX, MAC verification, and TX hot in instruction cache.
        let batch = if gro_or_win {
            RX_BATCH_GRO.min(quinn_udp::BATCH_SIZE.max(16))
        } else if use_quinn_rx {
            (quinn_udp::BATCH_SIZE * 2).min(TX_GROUP_CHUNK)
        } else {
            1
        };
        self.router.stats.receive_pool_bytes = batch * capacity;

        let mut histogram = [0_u64; 1025];
        let mut sampled = 0_u64;

        if use_quinn_rx {
            self.run_batched_loop(
                &udp,
                stop,
                wake,
                batch,
                capacity,
                max_gso,
                &mut histogram,
                &mut sampled,
            )?;
        } else {
            self.run_direct_loop(stop, wake, capacity, &mut histogram, &mut sampled)?;
        }

        let rank = (histogram.iter().sum::<u64>() * 99).div_ceil(100);
        if rank > 0 {
            let mut count = 0;
            self.router.stats.dispatch_p99_us = histogram
                .iter()
                .position(|n| {
                    count += n;
                    count >= rank
                })
                .map(|i| i as u64);
        }
        Ok(self.router.stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_batched_loop(
        &mut self,
        udp: &UdpSocketState,
        stop: &AtomicBool,
        wake: Option<&PipeReader>,
        batch: usize,
        capacity: usize,
        mut max_gso: usize,
        histogram: &mut [u64; 1025],
        sampled: &mut u64,
    ) -> io::Result<()> {
        let mut pool = vec![0_u8; batch * capacity];
        let mut buffers: Vec<_> = pool
            .chunks_exact_mut(capacity)
            .map(IoSliceMut::new)
            .collect();
        let mut meta = vec![RecvMeta::default(); batch];
        let mut scratch = BatchScratch::new(batch, max_gso);

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }

            match self.process_rx_batch(
                udp,
                &mut buffers,
                &mut meta,
                &mut max_gso,
                &mut scratch,
                histogram,
                sampled,
            )? {
                DrainOutcome::More => continue,
                DrainOutcome::Expired => break,
                DrainOutcome::Drained => {}
            }

            if stop.load(Ordering::Acquire) {
                break;
            }
            let now = Instant::now();
            if now >= self.router.expires() {
                break;
            }
            let remaining = self.router.expires().saturating_duration_since(now);
            if poll_readable(&self.socket, wake, remaining)? == PollOutcome::Stop {
                break;
            }
        }
        Ok(())
    }

    /// Fallback non-batched loop for platforms where `quinn_udp::BATCH_SIZE == 1`
    /// and GRO is unavailable. Keeps `self.socket` non-blocking and parks in `poll`.
    fn run_direct_loop(
        &mut self,
        stop: &AtomicBool,
        wake: Option<&PipeReader>,
        capacity: usize,
        histogram: &mut [u64; 1025],
        sampled: &mut u64,
    ) -> io::Result<()> {
        let mut buf = vec![0_u8; capacity];
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let first = loop {
                match self.socket.recv_from(&mut buf) {
                    Ok(pair) => break Some(pair),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break None,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                        ) => {}
                    Err(e) => return Err(e),
                }
            };
            let Some(mut received) = first else {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                if now >= self.router.expires() {
                    break;
                }
                let remaining = self.router.expires().saturating_duration_since(now);
                if poll_readable(&self.socket, wake, remaining)? == PollOutcome::Stop {
                    break;
                }
                continue;
            };

            let now = Instant::now();
            let now_ns = self.router.now_ns(now);
            if self.router.is_expired_ns(now_ns) {
                break;
            }
            let forwarded_before = self.router.stats.forwarded;
            let mut count = 0_usize;
            loop {
                let (len, src) = received;
                self.router
                    .forward_at(now_ns, src, &buf[..len], |dest, body| {
                        send_single(&self.socket, dest, body)
                    });
                count += 1;
                if count >= TX_GROUP_CHUNK {
                    break;
                }
                received = match self.socket.recv_from(&mut buf) {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                };
            }
            if self.router.stats.forwarded > forwarded_before {
                record_sample_latency(now, histogram, sampled);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn process_rx_batch(
        &mut self,
        udp: &UdpSocketState,
        buffers: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
        max_gso: &mut usize,
        scratch: &mut BatchScratch,
        histogram: &mut [u64; 1025],
        sampled: &mut u64,
    ) -> io::Result<DrainOutcome> {
        let mut total = 0;
        let step = quinn_udp::BATCH_SIZE.max(1);
        let mut hit_would_block = false;
        while total < buffers.len() {
            let end = (total + step).min(buffers.len());
            let requested = end - total;
            match udp.recv(
                (&self.socket).into(),
                &mut buffers[total..end],
                &mut meta[total..end],
            ) {
                Ok(n) => {
                    total += n;
                    if n < requested {
                        // Short read means the kernel RX queue was just drained.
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
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        if total == 0 {
            return Ok(DrainOutcome::Drained);
        }

        let now = Instant::now();
        let now_ns = self.router.now_ns(now);
        if self.router.is_expired_ns(now_ns) {
            return Ok(DrainOutcome::Expired);
        }

        // Stage 2 & 3: authenticate, replay-check, and rate-limit zero-copy, flushing
        // whenever `prepared` reaches `TX_GROUP_CHUNK` so large Linux GRO bursts never
        // grow or reallocate `scratch.prepared` on the hot path.
        let forwarded_before = self.router.stats.forwarded;
        scratch.prepared.clear();
        for (buf_idx, (buf, m)) in buffers[..total].iter().zip(&meta[..total]).enumerate() {
            if m.len == 0 || m.len > buf.len() || m.stride == 0 {
                self.router.stats.malformed += 1;
                continue;
            }
            let mut chunk_offset = 0_usize;
            for packet in buf[..m.len].chunks(m.stride) {
                if let Some(fwd) = self.router.prepare_forward_ns(now_ns, m.addr, packet) {
                    let offset = chunk_offset + HEADER;
                    let len = fwd.payload.len();
                    debug_assert_eq!(&buf[offset..offset + len], fwd.payload);
                    scratch.prepared.push(PreparedPacket {
                        dest: fwd.dest,
                        buf_idx: buf_idx as u16,
                        offset: offset as u32,
                        len: len as u16,
                        budget_idx: fwd.budget_idx as u16,
                    });
                    if scratch.prepared.len() == TX_GROUP_CHUNK {
                        flush_prepared_batch(
                            udp,
                            &self.socket,
                            buffers,
                            max_gso,
                            scratch,
                            &mut self.router,
                        );
                        scratch.prepared.clear();
                    }
                }
                chunk_offset += packet.len();
            }
        }

        if !scratch.prepared.is_empty() {
            flush_prepared_batch(
                udp,
                &self.socket,
                buffers,
                max_gso,
                scratch,
                &mut self.router,
            );
            scratch.prepared.clear();
        }
        if self.router.stats.forwarded > forwarded_before {
            record_sample_latency(now, histogram, sampled);
        }

        // If we filled the entire batch (`!hit_would_block`), the kernel RX queue still has
        // backlog so loop immediately without polling. On a short read, park in `poll`
        // directly (avoiding a wasted `WouldBlock` `recvmsg_x` + stack zeroing).
        if hit_would_block {
            Ok(DrainOutcome::Drained)
        } else {
            Ok(DrainOutcome::More)
        }
    }
}

/// Pre-allocated per-worker scratch buffers reused across all RX/TX batches (0 hot allocs).
pub(crate) struct BatchScratch {
    pub(crate) prepared: Vec<PreparedPacket>,
    tx_buf: Vec<u8>,
    run_indices: Vec<usize>,
    #[cfg(target_os = "linux")]
    singletons: Vec<usize>,
}

impl BatchScratch {
    pub(crate) fn new(batch: usize, max_gso: usize) -> Self {
        Self {
            prepared: Vec::with_capacity(batch.max(TX_GROUP_CHUNK)),
            tx_buf: if max_gso > 1 {
                Vec::with_capacity(MAX_GSO_PAYLOAD_BYTES)
            } else {
                Vec::new()
            },
            run_indices: Vec::with_capacity(TX_GROUP_CHUNK),
            #[cfg(target_os = "linux")]
            singletons: Vec::with_capacity(TX_GROUP_CHUNK),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    Drained,
    More,
    Expired,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollOutcome {
    Ready,
    #[cfg_attr(not(unix), allow(dead_code))]
    Stop,
}

fn poll_readable(
    socket: &UdpSocket,
    wake: Option<&PipeReader>,
    remaining: Duration,
) -> io::Result<PollOutcome> {
    #[cfg(unix)]
    if let Some(wake_reader) = wake {
        let timeout = remaining.min(MAX_POLL_TIMEOUT);
        let ts = Timespec::try_from(timeout).map_err(io::Error::other)?;
        let mut fds = [
            PollFd::new(socket, PollFlags::IN),
            PollFd::new(wake_reader, PollFlags::IN),
        ];
        return match poll(&mut fds, Some(&ts)) {
            Ok(_) if !fds[1].revents().is_empty() => Ok(PollOutcome::Stop),
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(PollOutcome::Ready),
            Err(err) => Err(io::Error::from(err)),
        };
    }

    #[cfg(not(unix))]
    let _ = wake;

    let timeout = remaining.min(IDLE_POLL_SLICE);
    let ts = Timespec::try_from(timeout).map_err(io::Error::other)?;
    let mut fds = [PollFd::new(socket, PollFlags::IN)];
    match poll(&mut fds, Some(&ts)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(PollOutcome::Ready),
        Err(err) => Err(io::Error::from(err)),
    }
}

#[inline]
pub(crate) fn record_sample_latency(
    started: Instant,
    histogram: &mut [u64; 1025],
    sampled: &mut u64,
) {
    let idx = *sampled;
    *sampled = idx.wrapping_add(1);
    if (idx & HISTOGRAM_SAMPLE_MASK) == 0 {
        let bucket = started.elapsed().as_nanos().div_ceil(1000).min(1024) as usize;
        histogram[bucket] += 1;
    }
}

pub(crate) fn compute_p99_us(histogram: &[u64; 1025]) -> Option<u64> {
    let rank = (histogram.iter().sum::<u64>() * 99).div_ceil(100);
    if rank == 0 {
        return None;
    }
    let mut count = 0;
    histogram
        .iter()
        .position(|n| {
            count += n;
            count >= rank
        })
        .map(|i| i as u64)
}

#[inline]
pub(crate) fn send_single(socket: &UdpSocket, dest: SocketAddr, body: &[u8]) -> bool {
    socket.send_to(body, dest).is_ok_and(|sent| sent == body.len())
}

#[inline]
fn item_payload<'a>(buffers: &'a [IoSliceMut<'_>], item: PreparedPacket) -> &'a [u8] {
    let start = item.offset as usize;
    let end = start + usize::from(item.len);
    &buffers[usize::from(item.buf_idx)][start..end]
}

pub(crate) fn flush_prepared_batch<R: SendRecorder>(
    udp: &UdpSocketState,
    socket: &UdpSocket,
    buffers: &[IoSliceMut<'_>],
    max_gso: &mut usize,
    scratch: &mut BatchScratch,
    router: &mut R,
) {
    for chunk in scratch.prepared.chunks(TX_GROUP_CHUNK) {
        if chunk.len() == 1 {
            let item = chunk[0];
            let payload = item_payload(buffers, item);
            let ok = send_single(socket, item.dest, payload);
            router.record_result(usize::from(item.budget_idx), payload.len(), ok);
            continue;
        }

        let mut remaining_mask = if chunk.len() == TX_GROUP_CHUNK {
            u64::MAX
        } else {
            (1_u64 << chunk.len()) - 1
        };
        #[cfg(target_os = "linux")]
        scratch.singletons.clear();

        while remaining_mask != 0 {
            let first = remaining_mask.trailing_zeros() as usize;
            let first_item = chunk[first];
            let dest = first_item.dest;
            let seg_size = usize::from(first_item.len);

            scratch.run_indices.clear();
            scratch.run_indices.push(first);
            remaining_mask &= !(1_u64 << first);

            let mut run_bytes = seg_size;
            #[cfg(target_os = "linux")]
            let mut more_for_dest = false;

            let gso_limit = *max_gso;
            if gso_limit > 1 {
                let mut scan = remaining_mask;
                while scan != 0 {
                    let j = scan.trailing_zeros() as usize;
                    scan &= scan - 1;
                    let item = chunk[j];
                    if item.dest != dest {
                        continue;
                    }
                    let item_len = usize::from(item.len);
                    if scratch.run_indices.len() < gso_limit
                        && item_len <= seg_size
                        && run_bytes + item_len <= MAX_GSO_PAYLOAD_BYTES
                    {
                        scratch.run_indices.push(j);
                        run_bytes += item_len;
                        remaining_mask &= !(1_u64 << j);
                        if item_len < seg_size {
                            // GSO requires every segment except possibly the last to equal `seg_size`.
                            #[cfg(target_os = "linux")]
                            {
                                more_for_dest = has_dest_remaining(chunk, remaining_mask, dest);
                            }
                            break;
                        }
                    } else {
                        // Preserve strict FIFO order within each destination.
                        #[cfg(target_os = "linux")]
                        {
                            more_for_dest = true;
                        }
                        break;
                    }
                }
            } else {
                #[cfg(target_os = "linux")]
                {
                    more_for_dest = has_dest_remaining(chunk, remaining_mask, dest);
                }
            }

            if scratch.run_indices.len() == 1 {
                #[cfg(target_os = "linux")]
                if !more_for_dest {
                    scratch.singletons.push(first);
                    continue;
                }
                let payload = item_payload(buffers, first_item);
                let ok = send_single(socket, dest, payload);
                router.record_result(usize::from(first_item.budget_idx), payload.len(), ok);
                continue;
            }

            send_coalesced_run(
                udp,
                socket,
                buffers,
                chunk,
                dest,
                seg_size,
                max_gso,
                &scratch.run_indices,
                &mut scratch.tx_buf,
                router,
            );
        }

        #[cfg(target_os = "linux")]
        if !scratch.singletons.is_empty() {
            flush_singletons_sendmmsg(socket, buffers, chunk, &scratch.singletons, router);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn send_coalesced_run<R: SendRecorder>(
    udp: &UdpSocketState,
    socket: &UdpSocket,
    buffers: &[IoSliceMut<'_>],
    chunk: &[PreparedPacket],
    dest: SocketAddr,
    seg_size: usize,
    max_gso: &mut usize,
    run_indices: &[usize],
    tx_buf: &mut Vec<u8>,
    router: &mut R,
) {
    tx_buf.clear();
    for &idx in run_indices {
        tx_buf.extend_from_slice(item_payload(buffers, chunk[idx]));
    }
    let transmit = Transmit {
        destination: dest,
        ecn: None,
        contents: tx_buf,
        segment_size: Some(seg_size),
        src_ip: None,
    };
    if udp.try_send(socket.into(), &transmit).is_ok() {
        for &idx in run_indices {
            router.record_ok(usize::from(chunk[idx].len));
        }
    } else {
        // On Linux, `quinn-udp` dynamically drops `max_gso_segments()` to 1 on
        // EIO/EINVAL for NICs lacking UDP GSO; refresh so we don't repeat failures.
        *max_gso = udp.max_gso_segments().min(TX_GROUP_CHUNK);
        // Fall back to individual sends so transient GSO / `sendmsg_x` errors degrade
        // cleanly with exact per-datagram send-error stats and allowance refunds.
        for &idx in run_indices {
            let item = chunk[idx];
            let payload = item_payload(buffers, item);
            let ok = send_single(socket, dest, payload);
            router.record_result(usize::from(item.budget_idx), payload.len(), ok);
        }
    }
}

#[cfg(target_os = "linux")]
#[inline]
fn has_dest_remaining(chunk: &[PreparedPacket], mut mask: u64, dest: SocketAddr) -> bool {
    while mask != 0 {
        let j = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        if chunk[j].dest == dest {
            return true;
        }
    }
    false
}

/// Zero-copy Linux `sendmmsg` flush for heterogeneous-destination singletons.
/// References the RX pool directly via `IoSlice` with zero payload copying or heap allocation.
#[cfg(target_os = "linux")]
fn flush_singletons_sendmmsg<R: SendRecorder>(
    socket: &UdpSocket,
    buffers: &[IoSliceMut<'_>],
    chunk: &[PreparedPacket],
    singletons: &[usize],
    router: &mut R,
) {
    use std::io::IoSlice;

    use rustix::net::{MMsgHdr, SendAncillaryBuffer, SendFlags, SocketAddrAny, sendmmsg};

    if singletons.len() == 1 {
        let item = chunk[singletons[0]];
        let payload = item_payload(buffers, item);
        let ok = send_single(socket, item.dest, payload);
        router.record_result(usize::from(item.budget_idx), payload.len(), ok);
        return;
    }

    let count = singletons.len();
    let addrs: [SocketAddrAny; TX_GROUP_CHUNK] = std::array::from_fn(|i| {
        let dest = if i < count {
            chunk[singletons[i]].dest
        } else {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
        };
        SocketAddrAny::from(dest)
    });
    let iovs: [[IoSlice<'_>; 1]; TX_GROUP_CHUNK] = std::array::from_fn(|i| {
        let slice = if i < count {
            item_payload(buffers, chunk[singletons[i]])
        } else {
            &[]
        };
        [IoSlice::new(slice)]
    });
    let mut ctrls: [SendAncillaryBuffer<'_, '_, '_>; TX_GROUP_CHUNK] =
        std::array::from_fn(|_| SendAncillaryBuffer::default());
    let mut i = 0_usize;
    let mut hdrs: [MMsgHdr<'_>; TX_GROUP_CHUNK] = ctrls.each_mut().map(|ctrl| {
        let idx = i;
        i += 1;
        MMsgHdr::new_with_addr(&addrs[idx], &iovs[idx], ctrl)
    });

    let sent = loop {
        match sendmmsg(socket, &mut hdrs[..count], SendFlags::empty()) {
            Ok(n) => break n,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => break 0,
        }
    };

    for (i, &idx) in singletons.iter().enumerate() {
        let item = chunk[idx];
        let expected_len = usize::from(item.len);
        let ok = i < sent && hdrs[i].bytes_sent() == expected_len;
        router.record_result(usize::from(item.budget_idx), expected_len, ok);
    }
}

pub(crate) fn tune_socket_buffers(udp: &UdpSocketState, socket: &UdpSocket) {
    for target in UDP_SOCKET_BUFFER_TARGETS {
        if udp.set_recv_buffer_size(socket.into(), target).is_ok() {
            break;
        }
    }
    for target in UDP_SOCKET_BUFFER_TARGETS {
        if udp.set_send_buffer_size(socket.into(), target).is_ok() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Binding, Grant};
    use unbezel_relay_proto::Ticket;

    #[test]
    fn grouped_tx_preserves_fifo_and_coalesces_interleaved_destinations() {
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let udp = UdpSocketState::new((&sender).into()).unwrap();
        let recv_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let recv_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let timeout = Some(Duration::from_secs(1));
        recv_a.set_read_timeout(timeout).unwrap();
        recv_b.set_read_timeout(timeout).unwrap();
        let (addr_a, addr_b) = (recv_a.local_addr().unwrap(), recv_b.local_addr().unwrap());

        let dummy_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dummy_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let grant = Grant {
            id: 1,
            generation: 1,
            peers: [
                Binding {
                    account: 1,
                    fingerprint: [1; 32],
                    addr: dummy_a.local_addr().unwrap(),
                    secret: [1; 32],
                },
                Binding {
                    account: 1,
                    fingerprint: [2; 32],
                    addr: dummy_b.local_addr().unwrap(),
                    secret: [2; 32],
                },
            ],
        };
        let mut router = Router::new(
            Config {
                ttl_secs: 30,
                packets_per_second: 10_000,
                bytes_per_second: 10_000_000,
                allowance_bytes: 1_000_000,
                grants: vec![grant],
            },
            Instant::now(),
        )
        .unwrap();

        // Interleaved packets across two destinations including shorter tail + larger follow-up
        // to prove per-destination FIFO is never violated.
        let payloads: [(SocketAddr, &[u8]); 6] = [
            (addr_a, b"pkt-0001"),
            (addr_b, b"peer-b-1"),
            (addr_a, b"pkt-0002"),
            (addr_a, b"tail"),
            (addr_b, b"peer-b-2"),
            (addr_a, b"longer-a!"),
        ];
        let mut pool = vec![0_u8; 6 * 64];
        let mut buffers: Vec<_> = pool
            .as_chunks_mut::<64>()
            .0
            .iter_mut()
            .map(|slot| IoSliceMut::new(slot))
            .collect();
        let mut max_gso = udp.max_gso_segments().clamp(1, TX_GROUP_CHUNK);
        let mut scratch = BatchScratch::new(6, max_gso);
        for (i, (dest, body)) in payloads.iter().enumerate() {
            buffers[i][..body.len()].copy_from_slice(body);
            scratch.prepared.push(PreparedPacket {
                dest: *dest,
                buf_idx: i as u16,
                offset: 0,
                len: body.len() as u16,
                budget_idx: 0,
            });
        }

        flush_prepared_batch(
            &udp,
            &sender,
            &buffers,
            &mut max_gso,
            &mut scratch,
            &mut router,
        );
        assert_eq!(router.stats().forwarded, 6);
        assert_eq!(router.stats().send_errors, 0);

        let mut buf = [0_u8; 64];
        let mut got_a = Vec::new();
        for _ in 0..4 {
            let n = recv_a.recv(&mut buf).unwrap();
            got_a.push(buf[..n].to_vec());
        }
        assert_eq!(
            got_a,
            vec![
                b"pkt-0001".to_vec(),
                b"pkt-0002".to_vec(),
                b"tail".to_vec(),
                b"longer-a!".to_vec(),
            ]
        );
        let mut got_b = Vec::new();
        for _ in 0..2 {
            let n = recv_b.recv(&mut buf).unwrap();
            got_b.push(buf[..n].to_vec());
        }
        assert_eq!(got_b, vec![b"peer-b-1".to_vec(), b"peer-b-2".to_vec()]);
    }

    #[test]
    fn worker_run_blocking_with_wake_stops_immediately() {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let secret_a = [1_u8; 32];
        let secret_b = [2_u8; 32];
        let grant = Grant {
            id: 1,
            generation: 1,
            peers: [
                Binding {
                    account: 1,
                    fingerprint: [1; 32],
                    addr: a.local_addr().unwrap(),
                    secret: secret_a,
                },
                Binding {
                    account: 1,
                    fingerprint: [2; 32],
                    addr: b.local_addr().unwrap(),
                    secret: secret_b,
                },
            ],
        };
        let ticket_a = Ticket::new(grant.circuit(), &secret_a);
        let worker = Worker::bind(Config {
            ttl_secs: 30,
            packets_per_second: 10_000,
            bytes_per_second: 10_000_000,
            allowance_bytes: 1_000_000,
            grants: vec![grant],
        })
        .unwrap();
        let relay_addr = worker.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let (wake_rx, wake_tx) = io::pipe().unwrap();
        let handle = std::thread::spawn(move || {
            worker
                .run_blocking_with_wake(&stop_worker, &wake_rx)
                .unwrap()
        });

        let mut wire = [0_u8; MAX_PACKET];
        let encoded = ticket_a.encode(0, b"hello-relay", &mut wire).unwrap();
        a.send_to(encoded, relay_addr).unwrap();
        let mut rx = [0_u8; 64];
        let n = b.recv(&mut rx).unwrap();
        assert_eq!(&rx[..n], b"hello-relay");

        let t0 = Instant::now();
        stop.store(true, Ordering::Release);
        drop(wake_tx);
        let stats = handle.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert_eq!(stats.forwarded, 1);
        assert_eq!(stats.bytes, 11);
        assert!(stats.dispatch_p99_us.is_some());
    }
}
