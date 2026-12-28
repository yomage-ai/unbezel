//! Local UDP load and simultaneous round-trip probes from a second account.
//! Usage: cargo run -p unbezel-relay --release --example throughput -- 1200 100000 5
#![forbid(unsafe_code)]

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};

use ring::rand::{SecureRandom, SystemRandom};
use socket2::SockRef;
use unbezel_relay::{Binding, Config, Grant, Router, Worker};
use unbezel_relay_proto::{MAX_PACKET, MTU, Ticket};

struct Pair {
    sockets: [UdpSocket; 2],
    tickets: [Ticket; 2],
}

impl Pair {
    fn fixture(id: u8) -> (Self, Grant) {
        let sockets = std::array::from_fn(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let peers = std::array::from_fn(|i| {
            let mut secret = [0; 32];
            SystemRandom::new().fill(&mut secret).unwrap();
            Binding {
                account: id.into(),
                fingerprint: [id * 2 + i as u8; 32],
                addr: sockets[i].local_addr().unwrap(),
                secret,
            }
        });
        let grant = Grant {
            id: id.into(),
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_time() -> Option<Duration> {
    use rustix::time::{ClockId, clock_gettime};
    clock_gettime(ClockId::ThreadCPUTime).try_into().ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu_time() -> Option<Duration> {
    None
}

fn receive(rx: &UdpSocket, end: Instant, size: usize) -> io::Result<u64> {
    let mut got = 0;
    let mut packet = [0; MAX_PACKET];
    while Instant::now() < end + Duration::from_millis(100) {
        match rx.recv(&mut packet) {
            Ok(n) => {
                assert_eq!(n, size);
                assert_eq!(packet[0], 42);
                got += 1;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

fn main() -> io::Result<()> {
    let args = std::env::args()
        .skip(1)
        .map(|a| a.parse::<u32>().expect("integer arguments"))
        .collect::<Vec<_>>();
    let &[size, pps, secs] = args.as_slice() else {
        return Err(io::Error::other(
            "expected <bytes 1..1200> <load pps 0..1000000> <seconds 1..1800>",
        ));
    };
    if !(1..=MTU).contains(&(size as usize)) || pps > 1_000_000 || !(1..=1800).contains(&secs) {
        return Err(io::Error::other("invalid benchmark bounds"));
    }
    let (load, bulk) = Pair::fixture(1);
    let (probe, control) = Pair::fixture(2);
    let worker = Worker::bind(Config {
        ttl_secs: secs + 30,
        packets_per_second: 1_100_000,
        bytes_per_second: 1_500_000_000,
        allowance_bytes: u64::MAX,
        grants: vec![bulk, control],
    })?;
    load.connect(worker.local_addr()?)?;
    probe.connect(worker.local_addr()?)?;
    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let relay = thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let before = cpu_time();
        let stats = rt
            .block_on(worker.run(async {
                let _ = stop_rx.await;
            }))
            .unwrap();
        (
            stats,
            cpu_time().zip(before).and_then(|(t, t0)| t.checked_sub(t0)),
        )
    });
    let start = Instant::now() + Duration::from_millis(100);
    let end = start + Duration::from_secs(secs.into());
    let rtts = thread::spawn(move || probe.round_trips(start, end));
    let [tx, rx] = load.sockets;
    // Let the sink absorb a short deschedule without changing the relay's limits.
    let _ = SockRef::from(&rx).set_recv_buffer_size(4 << 20);
    let sink_buffer_bytes = SockRef::from(&rx).recv_buffer_size().ok();
    let sink = thread::spawn(move || receive(&rx, end, size as usize));
    let mut wire = [0; MAX_PACKET];
    let data = &[42; MTU][..size as usize];
    let mut sent = 0;
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(pps.max(1)));
    let mut due = start;
    thread::sleep(start.saturating_duration_since(Instant::now()));
    while pps != 0 && due < end {
        // Only the synthetic traffic generator spins. Limit catch-up after a deschedule.
        while Instant::now() < due {
            std::hint::spin_loop();
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        let packet = load.tickets[0].encode(sent, data, &mut wire).unwrap();
        tx.send(packet)?;
        sent += 1;
        due += interval;
        if now.saturating_duration_since(due) > Duration::from_millis(1) {
            due = now;
        }
    }
    let delivered = sink.join().unwrap()?;
    let (attempts, probe_sent, samples) = rtts.join().unwrap();
    let _ = stop.send(());
    let (stats, cpu) = relay.join().unwrap();
    let p99 = samples.get((samples.len() * 99).div_ceil(100).saturating_sub(1));
    println!(
        "{}",
        serde_json::json!({
            "payload":size,"target_pps":pps,"seconds":secs,"sent":sent,"received":delivered,
            "delivered_pps":delivered / u64::from(secs),"lost":sent.saturating_sub(delivered),
            "payload_mbps":delivered as f64 * f64::from(size) * 8.0 / 1e6 / f64::from(secs),
            "worker_cpu_cores":cpu.map(|t|t.as_secs_f64()/f64::from(secs)),
            "probe_attempts":attempts,"probe_received":samples.len(),"probe_p99_us":p99,
            "sink_buffer_bytes":sink_buffer_bytes,"probe_packets_sent":probe_sent,
            "unforwarded_including_probes":(sent + probe_sent).saturating_sub(stats.forwarded),
            "route_struct_bytes":Router::route_bytes(),"relay":stats
        })
    );
    Ok(())
}
