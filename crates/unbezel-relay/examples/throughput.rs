//! Local UDP load and simultaneous round-trip probes from a second account.
//! Usage: cargo run -p unbezel-relay --release --example throughput -- 1200 100000 5 [senders]
#![forbid(unsafe_code)]

use std::{
    io::{self, IoSliceMut},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use quinn_udp::{RecvMeta, Transmit, UdpSocketState};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use socket2::SockRef;
use unbezel_relay::{Binding, Config, Grant, Router, Worker};
use unbezel_relay_proto::{MAX_PACKET, MTU, OVERHEAD, Ticket};

const BUFFER_TARGETS: [usize; 5] = [7 << 20, 6 << 20, 4 << 20, 2 << 20, 1 << 20];
const MAX_TARGET_PPS: u32 = 5_000_000;
const MAX_SENDERS: usize = 16;
const SINK_BATCH: usize = 64;

struct Pair {
    sockets: [UdpSocket; 2],
    tickets: [Ticket; 2],
}

impl Pair {
    fn fixture(grant_id: u64, account: u64, fp_seed: u8) -> (Self, Grant) {
        let sockets = std::array::from_fn(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let peers = std::array::from_fn(|i| {
            let mut secret = [0; 32];
            SystemRandom::new().fill(&mut secret).unwrap();
            let mut fingerprint = [fp_seed; 32];
            fingerprint[0] = fp_seed.wrapping_mul(2).wrapping_add(i as u8);
            fingerprint[1] = i as u8;
            Binding {
                account,
                fingerprint,
                addr: sockets[i].local_addr().unwrap(),
                secret,
            }
        });
        let grant = Grant {
            id: grant_id,
            generation: 1,
            peers,
        };
        let tickets = grant
            .peers
            .each_ref()
            .map(|p| Ticket::new(grant.circuit(), &p.secret));
        (Self { sockets, tickets }, grant)
    }

    fn connect(&self, relay: SocketAddr) -> io::Result<()> {
        for sock in &self.sockets {
            tune_socket(sock);
            sock.connect(relay)?;
            sock.set_read_timeout(Some(Duration::from_millis(20)))?;
        }
        Ok(())
    }

    fn round_trips(self, start: Instant, end: Instant) -> (u64, u64, Vec<u128>) {
        let mut wire = [0; MAX_PACKET];
        let mut response = [0; 16];
        let mut samples = Vec::new();
        let mut seq = 0_u64;
        let mut sent = 0;
        let mut due = start;
        while due < end {
            thread::sleep(due.saturating_duration_since(Instant::now()));
            let now = Instant::now();
            if now >= end {
                break;
            }
            due = (due + Duration::from_millis(1)).max(now);
            seq += 1;
            let data = seq.to_be_bytes();
            let mut ok = true;
            for i in 0..2 {
                let packet = self.tickets[i].encode(seq, &data, &mut wire).unwrap();
                if self.sockets[i].send(packet).is_err() {
                    ok = false;
                    break;
                }
                sent += 1;
                // Discard late responses from a timed-out probe. Otherwise one
                // delayed packet can shift every subsequent measurement.
                loop {
                    if self.sockets[1 - i].recv(&mut response).ok() != Some(data.len()) {
                        ok = false;
                        break;
                    }
                    if response[..8] == data {
                        break;
                    }
                }
                if !ok {
                    break;
                }
            }
            if ok {
                samples.push(now.elapsed().as_micros());
            }
        }
        samples.sort_unstable();
        (seq, sent, samples)
    }
}

fn tune_socket(sock: &UdpSocket) {
    let sock_ref = SockRef::from(sock);
    for target in BUFFER_TARGETS {
        if sock_ref.set_recv_buffer_size(target).is_ok() {
            break;
        }
    }
    for target in BUFFER_TARGETS {
        if sock_ref.set_send_buffer_size(target).is_ok() {
            break;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_time() -> Option<Duration> {
    use rustix::time::{ClockId, clock_gettime};
    clock_gettime(ClockId::ThreadCPUTime).try_into().ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu_time() -> Option<Duration> {
    None
}

fn is_transient_send_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) {
        return true;
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    if err.raw_os_error() == Some(55) {
        // ENOBUFS on BSD/macOS loopback under extreme burst load.
        return true;
    }
    #[cfg(target_os = "linux")]
    if err.raw_os_error() == Some(105) {
        // ENOBUFS on Linux.
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(10055) {
        // WSAENOBUFS on Windows.
        return true;
    }
    false
}

fn receive(rx: &UdpSocket, end: Instant, size: usize) -> io::Result<u64> {
    let deadline = end + Duration::from_millis(100);
    if let Ok(udp) = UdpSocketState::new(rx.into())
        && (quinn_udp::BATCH_SIZE > 1 || udp.gro_segments() > 1)
    {
        return receive_batched(rx, &udp, deadline, size);
    }
    receive_direct(rx, deadline, size)
}

fn receive_batched(
    rx: &UdpSocket,
    udp: &UdpSocketState,
    deadline: Instant,
    size: usize,
) -> io::Result<u64> {
    let capacity = if udp.gro_segments() > 1 || cfg!(windows) {
        65536
    } else {
        MAX_PACKET
    };
    let batch = if capacity == 65536 {
        quinn_udp::BATCH_SIZE.clamp(16, 32)
    } else {
        SINK_BATCH
    };
    let mut pool = vec![0_u8; batch * capacity];
    let mut buffers: Vec<_> = pool
        .chunks_exact_mut(capacity)
        .map(IoSliceMut::new)
        .collect();
    let mut meta = vec![RecvMeta::default(); batch];
    let step = quinn_udp::BATCH_SIZE.max(1);
    let mut got = 0_u64;

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let mut drained_any = false;
        loop {
            let mut total = 0;
            while total < buffers.len() {
                let end_idx = (total + step).min(buffers.len());
                let requested = end_idx - total;
                match udp.recv(
                    rx.into(),
                    &mut buffers[total..end_idx],
                    &mut meta[total..end_idx],
                ) {
                    Ok(n) => {
                        total += n;
                        if n < requested {
                            break;
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            if total == 0 {
                break;
            }
            drained_any = true;
            for (buf, m) in buffers[..total].iter().zip(&meta[..total]) {
                for pkt in buf[..m.len].chunks(m.stride.max(1)) {
                    assert_eq!(pkt.len(), size);
                    assert_eq!(pkt[0], 42);
                    got += 1;
                }
            }
            if total < buffers.len() {
                break;
            }
        }
        if !drained_any {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5));
            if wait.is_zero() {
                break;
            }
            let ts = Timespec::try_from(wait).map_err(io::Error::other)?;
            let mut fds = [PollFd::new(rx, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
    }
    Ok(got)
}

fn receive_direct(rx: &UdpSocket, deadline: Instant, size: usize) -> io::Result<u64> {
    rx.set_nonblocking(false)?;
    rx.set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut packet = [0; MAX_PACKET];
    let mut got = 0_u64;
    while Instant::now() < deadline {
        match rx.recv(&mut packet) {
            Ok(n) => {
                assert_eq!(n, size);
                assert_eq!(packet[0], 42);
                got += 1;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

fn send_load(
    tx: &UdpSocket,
    ticket: &Ticket,
    relay: SocketAddr,
    size: usize,
    target_pps: u32,
    start: Instant,
    end: Instant,
) -> io::Result<u64> {
    if target_pps == 0 {
        return Ok(0);
    }
    let data = &[42_u8; MTU][..size];
    let udp = (quinn_udp::BATCH_SIZE > 1)
        .then(|| UdpSocketState::new(tx.into()).ok())
        .flatten();
    let max_gso = udp.as_ref().map_or(1, UdpSocketState::max_gso_segments).min(32);
    // Pace in small bursts (~40 us spacing) so Instant::now() never bottlenecks high PPS.
    let burst = ((target_pps as usize) / 25_000).clamp(1, if max_gso > 1 { max_gso } else { 16 });
    let use_gso = max_gso > 1 && burst > 1;
    if !use_gso {
        // Connected UDP caches the kernel route in XNU/Linux/Windows for single-packet sends.
        tx.connect(relay)?;
    }
    let mut wire = [0_u8; MAX_PACKET];
    let seg_len = size + OVERHEAD;
    let mut gso_buf = if use_gso {
        vec![0_u8; burst * seg_len]
    } else {
        Vec::new()
    };

    let mut sent = 0_u64;
    let burst_ns = (1_000_000_000_u128 * (burst as u128)) / u128::from(target_pps);
    let interval = Duration::from_nanos(burst_ns.max(1) as u64);
    let mut due = start;
    thread::sleep(start.saturating_duration_since(Instant::now()));

    while due < end {
        let now = loop {
            let t = Instant::now();
            if t >= due {
                break t;
            }
            std::hint::spin_loop();
        };
        if now >= end {
            break;
        }
        if use_gso && let Some(ref udp_state) = udp {
            for i in 0..burst {
                let slot = &mut gso_buf[i * seg_len..(i + 1) * seg_len];
                ticket.encode_into(sent + i as u64, data, slot).unwrap();
            }
            let transmit = Transmit {
                destination: relay,
                ecn: None,
                contents: &gso_buf,
                segment_size: Some(seg_len),
                src_ip: None,
            };
            match udp_state.try_send(tx.into(), &transmit) {
                Ok(()) => sent += burst as u64,
                Err(e) if is_transient_send_error(&e) => {
                    thread::yield_now();
                }
                Err(e) => return Err(e),
            }
        } else {
            for _ in 0..burst {
                let packet = ticket.encode(sent, data, &mut wire).unwrap();
                match tx.send(packet) {
                    Ok(_) => sent += 1,
                    Err(e) if is_transient_send_error(&e) => {
                        thread::yield_now();
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        due += interval;
        if now.saturating_duration_since(due) > Duration::from_millis(1) {
            due = now;
        }
    }
    Ok(sent)
}

fn parse_args() -> io::Result<(u32, u32, u32, usize)> {
    let args = std::env::args()
        .skip(1)
        .map(|a| a.parse::<u32>().expect("integer arguments"))
        .collect::<Vec<_>>();
    let (size, pps, secs, senders) = match *args.as_slice() {
        [size, pps, secs] => (size, pps, secs, 1_usize),
        [size, pps, secs, senders] => (size, pps, secs, senders as usize),
        _ => {
            return Err(io::Error::other(
                "expected <bytes 1..1200> <load pps 0..5000000> <seconds 1..1800> [senders 1..16]",
            ));
        }
    };
    if !(1..=MTU).contains(&(size as usize))
        || pps > MAX_TARGET_PPS
        || !(1..=1800).contains(&secs)
        || !(1..=MAX_SENDERS).contains(&senders)
    {
        return Err(io::Error::other("invalid benchmark bounds"));
    }
    Ok((size, pps, secs, senders))
}

fn main() -> io::Result<()> {
    let (size, pps, secs, senders) = parse_args()?;

    let mut grants = Vec::with_capacity(senders + 1);
    let mut bulk_pairs = Vec::with_capacity(senders);
    for idx in 0..senders {
        let (pair, grant) = Pair::fixture((idx + 1) as u64, 1, (idx + 1) as u8);
        bulk_pairs.push(pair);
        grants.push(grant);
    }
    let (probe, control) = Pair::fixture(1000, 2, 200);
    grants.push(control);

    let packets_per_second = pps.saturating_add(100_000).max(1_100_000);
    let bytes_per_second = u64::from(pps)
        .saturating_mul(u64::from(size))
        .saturating_add(100_000_000)
        .clamp(1_500_000_000, u64::from(u32::MAX)) as u32;

    let worker = Worker::bind(Config {
        ttl_secs: secs + 30,
        packets_per_second,
        bytes_per_second,
        allowance_bytes: u64::MAX,
        grants,
    })?;
    let relay_addr = worker.local_addr()?;
    probe.connect(relay_addr)?;

    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let relay = thread::spawn(move || {
        let before = cpu_time();
        let stats = worker.run_blocking(&worker_stop).unwrap();
        (
            stats,
            cpu_time().zip(before).and_then(|(t, t0)| t.checked_sub(t0)),
        )
    });

    let start = Instant::now() + Duration::from_millis(100);
    let end = start + Duration::from_secs(secs.into());
    let rtts = thread::spawn(move || probe.round_trips(start, end));

    let mut sink_buffer_bytes = None;
    let mut sink_handles = Vec::with_capacity(senders);
    let mut sender_handles = Vec::with_capacity(senders);
    let base_pps = pps / senders as u32;
    let rem_pps = pps % senders as u32;

    for (idx, pair) in bulk_pairs.into_iter().enumerate() {
        let [tx, rx] = pair.sockets;
        let [tx_ticket, _] = pair.tickets;
        tune_socket(&tx);
        tune_socket(&rx);
        rx.connect(relay_addr)?;
        if sink_buffer_bytes.is_none() {
            sink_buffer_bytes = SockRef::from(&rx).recv_buffer_size().ok();
        }
        sink_handles.push(thread::spawn(move || receive(&rx, end, size as usize)));
        let this_pps = base_pps + u32::from((idx as u32) < rem_pps);
        sender_handles.push(thread::spawn(move || {
            send_load(&tx, &tx_ticket, relay_addr, size as usize, this_pps, start, end)
        }));
    }

    let mut sent = 0_u64;
    for h in sender_handles {
        sent += h.join().unwrap()?;
    }
    let mut delivered = 0_u64;
    for h in sink_handles {
        delivered += h.join().unwrap()?;
    }
    let (attempts, probe_sent, samples) = rtts.join().unwrap();
    stop.store(true, Ordering::Release);
    let (stats, cpu) = relay.join().unwrap();

    let p99 = samples.get((samples.len() * 99).div_ceil(100).saturating_sub(1));
    let worker_cpu_cores = cpu.map(|t| t.as_secs_f64() / f64::from(secs));
    let delivered_pps = delivered / u64::from(secs);
    let kpps_per_core = worker_cpu_cores
        .filter(|c| *c > 0.0)
        .map(|c| (delivered as f64 / f64::from(secs)) / c / 1000.0);

    println!(
        "{}",
        serde_json::json!({
            "payload": size,
            "target_pps": pps,
            "seconds": secs,
            "senders": senders,
            "sent": sent,
            "received": delivered,
            "delivered_pps": delivered_pps,
            "lost": sent.saturating_sub(delivered),
            "payload_mbps": delivered as f64 * f64::from(size) * 8.0 / 1e6 / f64::from(secs),
            "worker_cpu_cores": worker_cpu_cores,
            "kpps_per_core": kpps_per_core,
            "probe_attempts": attempts,
            "probe_received": samples.len(),
            "probe_p99_us": p99,
            "sink_buffer_bytes": sink_buffer_bytes,
            "probe_packets_sent": probe_sent,
            "unforwarded_including_probes": (sent + probe_sent).saturating_sub(stats.forwarded),
            "route_struct_bytes": Router::route_bytes(),
            "relay": stats
        })
    );
    Ok(())
}
