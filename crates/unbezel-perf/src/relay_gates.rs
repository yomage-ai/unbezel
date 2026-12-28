//! Relay deterministic wire/memory/zero-allocation gates and release CPU/loopback
//! throughput + multi-tenant probe isolation gates.
//!
//! - **Deterministic Relay Gates** (always enforced in `cargo test -p unbezel-perf` & `unbezel-perf`):
//!   - `relay.wire_overhead_bytes`: relay framing + MAC tag overhead (`MAX_PACKET - MTU`)
//!   - `relay.route_struct_bytes`: per-circuit route struct footprint (`Router::route_bytes()`)
//!   - `relay.zero_alloc_hot_path`: strict `0 allocs` across steady-state forward, replay drop,
//!     rate-limit drop, send-error refund, denied, and malformed paths
//!   - `relay.full_table_bytes_per_grant`: 4096-grant (`MAX_GRANTS`) table construction heap
//!     allocation bytes per grant (including validation indices & table slack)
//! - **Release Relay Performance & Isolation Gates** (enforced in `--release` via `cargo perf-gate`):
//!   - `relay.router_forward_1200b_mpps`: single-core `Router::forward` CPU throughput across a
//!     1024-circuit routing table with pre-encoded 1200 B packets (zero generator overhead)
//!   - `relay.router_forward_64b_mpps`: single-core `Router::forward` CPU throughput across a
//!     1024-circuit routing table with pre-encoded 64 B packets
//!   - `relay.worker_loopback_1200b_kpps`: live single-core `Worker` UDP loopback 1200 B bulk
//!     forwarding throughput with real auth + replay + budget and concurrent 1 kHz probe
//!   - `relay.worker_probe_p99_us`: independent-account 1 kHz round-trip probe RTT p99 under
//!     concurrent 1200 B bulk load

use std::{
    hint::black_box,
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use unbezel_relay::{Binding, Config, Grant, MAX_GRANTS, Router, Worker};
use unbezel_relay_proto::{Circuit, HEADER, MAX_PACKET, MTU, OVERHEAD, Packet, TAG, Ticket};

use crate::{
    alloc_counter::measure_allocations,
    budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget},
};

/// Runs deterministic relay wire-overhead, struct-size, zero-allocation hot-path,
/// and full-table construction memory gates.
///
/// Safe and exact in both debug and release builds. Requires `CountingAlloc`
/// installed as `#[global_allocator]` in the caller binary or test harness.
pub fn run_relay_deterministic_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    vec![
        check_relay_wire_overhead_bytes(budget),
        check_relay_route_struct_bytes(budget),
        check_relay_zero_alloc_hot_path(budget),
        check_relay_full_table_bytes_per_grant(budget),
    ]
}

/// Runs release-mode single-core `Router::forward` throughput and live `Worker`
/// UDP loopback + concurrent multi-tenant probe isolation gates.
pub fn run_relay_release_gates(budget: &M0Budget, enforce_in_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "relay.release_required".to_owned(),
            category: GateCategory::Relay,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce relay performance gates"
                .to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let fwd_1200 = measure_router_forward_mpps(
        "relay.router_forward_1200b_mpps",
        MTU,
        budget.target_relay_router_forward_1200b_mpps,
        budget.min_relay_router_forward_1200b_mpps,
    );
    let fwd_64 = measure_router_forward_mpps(
        "relay.router_forward_64b_mpps",
        64,
        budget.target_relay_router_forward_64b_mpps,
        budget.min_relay_router_forward_64b_mpps,
    );
    let [worker_kpps, probe_p99] = measure_worker_loopback_and_probe(budget);

    vec![fwd_1200, fwd_64, worker_kpps, probe_p99]
}

// ---------------------------------------------------------------------------
// Deterministic Gate 1: relay.wire_overhead_bytes
// ---------------------------------------------------------------------------

fn check_relay_wire_overhead_bytes(budget: &M0Budget) -> GateCheckResult {
    let circuit = Circuit {
        id: 0x0123_4567_89AB_CDEF,
        generation: 7,
    };
    let secret = deterministic_secret(1, 0);
    let wrong_secret = deterministic_secret(1, 1);
    let ticket = Ticket::new(circuit, &secret);
    let wrong_ticket = Ticket::new(circuit, &wrong_secret);

    let payload_mtu = [0x5Au8; MTU];
    let payload_small = [0x3Cu8; 64];
    let mut buf_mtu = [0u8; MAX_PACKET];
    let mut buf_small = [0u8; MAX_PACKET];

    let overhead = MAX_PACKET.saturating_sub(MTU);
    let mut ok = overhead == OVERHEAD
        && OVERHEAD == HEADER + TAG
        && ticket.encode(0, &[], &mut buf_mtu).is_none()
        && ticket.encode(0, &[0u8; MTU + 1], &mut buf_mtu).is_none()
        && ticket
            .encode_into(0, &payload_small, &mut [0u8; OVERHEAD + 63])
            .is_none();

    let wire_mtu_len = if let Some(wire) = ticket.encode(42, &payload_mtu, &mut buf_mtu) {
        let len = wire.len();
        ok &= len == MAX_PACKET && len - MTU == overhead;
        if let Some((hdr, tag)) = ticket.encode_into_parts(42, &payload_mtu) {
            ok &= wire[..HEADER] == hdr && wire[len - TAG..] == tag;
        } else {
            ok = false;
        }
        let mut into_buf = [0u8; MAX_PACKET];
        if let Some(wire_into) = ticket.encode_into(42, &payload_mtu, &mut into_buf) {
            ok &= wire_into == wire;
        } else {
            ok = false;
        }
        ok &= Packet::parse(wire)
            .filter(|p| p.circuit() == circuit)
            .and_then(|p| p.verify(&ticket))
            == Some((42, &payload_mtu[..]));
        ok &= Packet::parse(wire)
            .and_then(|p| p.verify(&wrong_ticket))
            .is_none();
        let mut tampered_tag = buf_mtu;
        tampered_tag[len - 1] ^= 0x01;
        ok &= Packet::parse(&tampered_tag[..len])
            .and_then(|p| p.verify(&ticket))
            .is_none();
        let mut tampered_hdr = buf_mtu;
        tampered_hdr[4] ^= 0x01;
        ok &= Packet::parse(&tampered_hdr[..len])
            .and_then(|p| p.verify(&ticket))
            .is_none();
        len
    } else {
        ok = false;
        0
    };

    let wire_small_len = if let Some(wire) = ticket.encode(43, &payload_small, &mut buf_small) {
        let len = wire.len();
        ok &= len == 64 + overhead;
        ok &= Packet::parse(wire)
            .filter(|p| p.circuit() == circuit)
            .and_then(|p| p.verify(&ticket))
            == Some((43, &payload_small[..]));
        len
    } else {
        ok = false;
        0
    };

    let measured = if ok { overhead as u64 } else { u64::MAX };

    eval_upper_u64(
        "relay.wire_overhead_bytes",
        GateCategory::WireSize,
        measured,
        "B",
        budget.target_relay_wire_overhead_bytes as u64,
        budget.max_relay_wire_overhead_bytes as u64,
        format!(
            "MAX_PACKET={MAX_PACKET}B MTU={MTU}B overhead={overhead}B ({HEADER}B hdr + {TAG}B tag, 1200B_wire={wire_mtu_len}B, 64B_wire={wire_small_len}B, roundtrip_ok={ok})"
        ),
    )
}

// ---------------------------------------------------------------------------
// Deterministic Gate 2: relay.route_struct_bytes
// ---------------------------------------------------------------------------

fn check_relay_route_struct_bytes(budget: &M0Budget) -> GateCheckResult {
    let raw_bytes = Router::route_bytes() as u64;
    let route_bytes = if raw_bytes > 0 { raw_bytes } else { u64::MAX };
    eval_upper_u64(
        "relay.route_struct_bytes",
        GateCategory::WireSize,
        route_bytes,
        "B",
        budget.target_relay_route_struct_bytes as u64,
        budget.max_relay_route_struct_bytes as u64,
        format!("Router::route_bytes()={raw_bytes}B per bidirectional circuit"),
    )
}

// ---------------------------------------------------------------------------
// Deterministic Gate 3: relay.zero_alloc_hot_path
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn check_relay_zero_alloc_hot_path(budget: &M0Budget) -> GateCheckResult {
    const GRANTS: usize = 16;
    const FWD_LIMIT: u32 = 256;

    let now = Instant::now();
    let grants: Vec<Grant> = (0..GRANTS)
        .map(|i| build_synthetic_grant(i, (i % 4) as u64 + 1, 10_000 + (i as u16) * 2))
        .collect();
    let tickets_a: Vec<Ticket> = grants
        .iter()
        .map(|g| Ticket::new(g.circuit(), &g.peers[0].secret))
        .collect();
    let tickets_b: Vec<Ticket> = grants
        .iter()
        .map(|g| Ticket::new(g.circuit(), &g.peers[1].secret))
        .collect();
    let addrs_a: Vec<SocketAddr> = grants.iter().map(|g| g.peers[0].addr).collect();
    let addrs_b: Vec<SocketAddr> = grants.iter().map(|g| g.peers[1].addr).collect();

    // Pre-build denied/wrong-circuit/wrong-key tickets outside the measured window.
    let unknown_circuit_ticket = Ticket::new(
        Circuit {
            id: 0xDEAD_BEEF_CAFE_0001,
            generation: 1,
        },
        &grants[0].peers[0].secret,
    );
    let wrong_gen_ticket = Ticket::new(
        Circuit {
            id: grants[0].id,
            generation: grants[0].generation + 1,
        },
        &grants[0].peers[0].secret,
    );
    let wrong_key_ticket = Ticket::new(grants[0].circuit(), &grants[0].peers[1].secret);

    let cfg = Config {
        ttl_secs: 60,
        packets_per_second: FWD_LIMIT,
        bytes_per_second: 100_000_000,
        allowance_bytes: 1_000_000_000,
        grants,
    };
    let mut router = Router::new(cfg, now).expect("build zero-alloc audit router");

    let payload = [0xA5u8; MTU];
    let mut wire_buf = [0u8; MAX_PACKET];
    let mut bad_buf = [0u8; MAX_PACKET];
    let short_malformed = [0u8; 16];
    let bad_magic = [0xFFu8; MAX_PACKET];

    let (ok, stats) = measure_allocations(|| {
        let mut ok = true;

        // 1. Steady-state forward (until rate-limited) + replay drops + malformed drops.
        // Account 1 owns grants 0, 4, 8, 12 (4 grants sharing 256 pps budget).
        for seq in 0..320u64 {
            let idx = ((seq as usize) % 4) * 4;
            let ticket = if seq.is_multiple_of(2) {
                &tickets_a[idx]
            } else {
                &tickets_b[idx]
            };
            let src = if seq.is_multiple_of(2) {
                addrs_a[idx]
            } else {
                addrs_b[idx]
            };
            let expected_dst = if seq.is_multiple_of(2) {
                addrs_b[idx]
            } else {
                addrs_a[idx]
            };
            let wire = ticket
                .encode(seq + 1, &payload, &mut wire_buf)
                .expect("encode steady packet");

            // Valid forward (first 256 succeed; remaining 64 hit rate-limit drop).
            router.forward(now, src, wire, |dst, body| {
                ok &= dst == expected_dst && body.len() == payload.len();
                black_box(body[0]);
                true
            });

            // Immediate replay drop on the same packet (always rejected after auth).
            router.forward(now, src, wire, |_, _| {
                ok = false;
                true
            });

            // Malformed drop (short buffer and invalid magic).
            router.forward(now, src, &short_malformed, |_, _| {
                ok = false;
                true
            });
            router.forward(now, src, &bad_magic, |_, _| {
                ok = false;
                true
            });
        }

        // 2. Send-error path on an independent account (grant 1, account 2) to cover allowance refund.
        for seq in 1..=8u64 {
            let wire = tickets_a[1]
                .encode(seq, &payload[..64], &mut wire_buf)
                .expect("encode send_err packet");
            router.forward(now, addrs_a[1], wire, |dst, body| {
                black_box((dst, body.len()));
                false
            });
        }

        // 3. Denied paths: wrong source, unknown circuit, wrong generation, wrong key, expired TTL.
        let valid_wire = tickets_a[2]
            .encode(1, &payload[..64], &mut wire_buf)
            .expect("encode valid for wrong src");
        router.forward(now, addrs_b[2], valid_wire, |_, _| {
            ok = false;
            true
        });
        router.forward(now, addrs_a[3], valid_wire, |_, _| {
            ok = false;
            true
        });

        let unk_wire = unknown_circuit_ticket
            .encode(1, &payload[..64], &mut bad_buf)
            .expect("encode unknown circuit");
        router.forward(now, addrs_a[0], unk_wire, |_, _| {
            ok = false;
            true
        });

        let wgen_wire = wrong_gen_ticket
            .encode(2, &payload[..64], &mut bad_buf)
            .expect("encode wrong gen");
        router.forward(now, addrs_a[0], wgen_wire, |_, _| {
            ok = false;
            true
        });

        let wkey_wire = wrong_key_ticket
            .encode(3, &payload[..64], &mut bad_buf)
            .expect("encode wrong key");
        router.forward(now, addrs_a[0], wkey_wire, |_, _| {
            ok = false;
            true
        });

        let expired_now = now + Duration::from_secs(60);
        router.forward(expired_now, addrs_a[2], valid_wire, |_, _| {
            ok = false;
            true
        });

        // 4. Wave-2 zero-copy batch API: `now_ns` + `is_expired_ns` + `prepare_forward_ns`
        // + `record_send_ok` / `record_send_err`, plus `encode_into` / `encode_into_parts`.
        let batch_now_ns = router.now_ns(now);
        ok &= !router.is_expired_ns(batch_now_ns);
        ok &= router.is_expired_ns(router.now_ns(expired_now));
        for seq in 10..26u64 {
            let wire = tickets_a[2]
                .encode_into(seq, &payload[..128], &mut wire_buf)
                .expect("encode_into batch packet");
            let parts = tickets_a[2]
                .encode_into_parts(seq, &payload[..128])
                .expect("encode_into_parts batch packet");
            ok &= wire[..HEADER] == parts.0 && wire[wire.len() - TAG..] == parts.1;
            if let Some(fwd) = router.prepare_forward_ns(batch_now_ns, addrs_a[2], wire) {
                ok &= fwd.dest == addrs_b[2] && fwd.payload.len() == 128;
                black_box(fwd.payload[0]);
                if seq < 22 {
                    router.record_send_ok(fwd.payload.len());
                } else {
                    router.record_send_err(fwd.budget_idx, fwd.payload.len());
                }
            } else {
                ok = false;
            }
            // Replay of the batch-prepared packet must be rejected cleanly with 0 allocs.
            ok &= router
                .prepare_forward_ns(batch_now_ns, addrs_a[2], wire)
                .is_none();
        }

        ok
    });

    let rs = router.stats();
    let paths_covered = ok
        && rs.forwarded == u64::from(FWD_LIMIT) + 12
        && rs.replayed == 320 + 16
        && rs.limited == 64
        && rs.send_errors == 8 + 4
        && rs.denied == 6
        && rs.malformed == 640;

    let measured = if paths_covered {
        stats.alloc_count as u64
    } else {
        u64::MAX
    };

    eval_upper_u64(
        "relay.zero_alloc_hot_path",
        GateCategory::ZeroAlloc,
        measured,
        "allocs",
        0,
        budget.max_relay_hot_path_allocs as u64,
        format!(
            "forward+batch fwd={} replay={} limit={} send_err={} deny={} malform={} ({} B, ok={paths_covered})",
            rs.forwarded,
            rs.replayed,
            rs.limited,
            rs.send_errors,
            rs.denied,
            rs.malformed,
            stats.alloc_bytes,
        ),
    )
}

// ---------------------------------------------------------------------------
// Deterministic Gate 4: relay.full_table_bytes_per_grant
// ---------------------------------------------------------------------------

fn check_relay_full_table_bytes_per_grant(budget: &M0Budget) -> GateCheckResult {
    let now = Instant::now();
    let grants: Vec<Grant> = (0..MAX_GRANTS)
        .map(|i| build_synthetic_grant(i, (i as u64) + 1, 20_000 + (i as u16) * 2))
        .collect();
    let cfg = Config {
        ttl_secs: 60,
        packets_per_second: 100_000,
        bytes_per_second: 100_000_000,
        allowance_bytes: 1_000_000_000,
        grants,
    };

    let (router, stats) = measure_allocations(|| {
        Router::new(cfg, now).expect("build full MAX_GRANTS router table")
    });
    black_box(router.stats().forwarded);

    let exact_b_per_grant = stats.alloc_bytes as f64 / MAX_GRANTS as f64;
    let measured = if stats.alloc_bytes > 0 {
        (stats.alloc_bytes as u64).div_ceil(MAX_GRANTS as u64)
    } else {
        u64::MAX
    };

    eval_upper_u64(
        "relay.full_table_bytes_per_grant",
        GateCategory::WireSize,
        measured,
        "B/g",
        budget.target_relay_full_table_bytes_per_grant as u64,
        budget.max_relay_full_table_bytes_per_grant as u64,
        format!(
            "{MAX_GRANTS} grants: {} B total ({exact_b_per_grant:.1} B/grant, {} allocs, route={}B)",
            stats.alloc_bytes,
            stats.alloc_count,
            Router::route_bytes(),
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gates 5 & 6: relay.router_forward_{1200b,64b}_mpps
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn measure_router_forward_mpps(
    name: &str,
    payload_len: usize,
    target_mpps: f64,
    min_mpps: f64,
) -> GateCheckResult {
    const TABLE_GRANTS: usize = 1024;
    const ROUNDS: usize = 3;
    let packets_per_round: usize = if payload_len <= 256 { 131_072 } else { 65_536 };

    // Build 1024 realistic grants (256 accounts × 4 grants each) with non-sequential 64-bit IDs.
    let template_grants: Vec<Grant> = (0..TABLE_GRANTS)
        .map(|i| build_synthetic_grant(i, (i / 4) as u64 + 1, 20_000 + (i as u16) * 2))
        .collect();

    let tickets_a: Vec<Ticket> = template_grants
        .iter()
        .map(|g| Ticket::new(g.circuit(), &g.peers[0].secret))
        .collect();
    let tickets_b: Vec<Ticket> = template_grants
        .iter()
        .map(|g| Ticket::new(g.circuit(), &g.peers[1].secret))
        .collect();
    let addrs_a: Vec<SocketAddr> = template_grants.iter().map(|g| g.peers[0].addr).collect();
    let addrs_b: Vec<SocketAddr> = template_grants.iter().map(|g| g.peers[1].addr).collect();

    // Pre-encode `packets_per_round` valid packets with strictly increasing per-direction seqs,
    // interleaved across all 1024 circuits in a strided order (gcd(257, 1024) == 1) so every
    // packet hits a different route entry rather than staying in L1 on a single circuit.
    let wire_len = payload_len + (MAX_PACKET - MTU);
    let mut flat_wires = vec![0u8; packets_per_round * wire_len];
    let mut sources = Vec::with_capacity(packets_per_round);
    let mut seq_counters = vec![[1u64; 2]; TABLE_GRANTS];
    let mut payload = vec![0u8; payload_len];
    for (idx, b) in payload.iter_mut().enumerate() {
        *b = ((idx * 31 + 17) & 0xFF) as u8;
    }
    let mut enc_buf = [0u8; MAX_PACKET];

    for pkt_i in 0..packets_per_round {
        let grant_idx = (pkt_i.wrapping_mul(257) + 13) & (TABLE_GRANTS - 1);
        let dir = (pkt_i >> 10) & 1;
        let seq = seq_counters[grant_idx][dir];
        seq_counters[grant_idx][dir] = seq + 1;
        let ticket = if dir == 0 {
            &tickets_a[grant_idx]
        } else {
            &tickets_b[grant_idx]
        };
        let src = if dir == 0 {
            addrs_a[grant_idx]
        } else {
            addrs_b[grant_idx]
        };
        let wire = ticket
            .encode(seq, &payload, &mut enc_buf)
            .expect("pre-encode relay packet");
        debug_assert_eq!(wire.len(), wire_len);
        let off = pkt_i * wire_len;
        flat_wires[off..off + wire_len].copy_from_slice(wire);
        sources.push(src);
    }

    let make_router = |now: Instant| -> Router {
        let grants = template_grants
            .iter()
            .map(|g| Grant {
                id: g.id,
                generation: g.generation,
                peers: [
                    Binding {
                        account: g.peers[0].account,
                        fingerprint: g.peers[0].fingerprint,
                        addr: g.peers[0].addr,
                        secret: g.peers[0].secret,
                    },
                    Binding {
                        account: g.peers[1].account,
                        fingerprint: g.peers[1].fingerprint,
                        addr: g.peers[1].addr,
                        secret: g.peers[1].secret,
                    },
                ],
            })
            .collect();
        Router::new(
            Config {
                ttl_secs: 600,
                packets_per_second: 100_000_000,
                bytes_per_second: 2_000_000_000,
                allowance_bytes: u64::MAX,
                grants,
            },
            now,
        )
        .expect("build benchmark router")
    };

    // Warmup round (untimed) to warm caches and CPU frequency.
    {
        let now = Instant::now();
        let mut router = make_router(now);
        let now_ns = router.now_ns(now);
        for (pkt_i, &src) in sources.iter().enumerate() {
            let off = pkt_i * wire_len;
            let wire = &flat_wires[off..off + wire_len];
            router.forward_at(now_ns, src, wire, |dst, body| {
                black_box((dst, body.len()));
                true
            });
        }
        assert_eq!(router.stats().forwarded, packets_per_round as u64);
    }

    let mut round_mpps = Vec::with_capacity(ROUNDS);
    let mut round_ns = Vec::with_capacity(ROUNDS);
    let mut all_ok = true;

    for _ in 0..ROUNDS {
        let now = Instant::now();
        let mut router = make_router(now);
        let mut batch_now = now;
        let mut batch_now_ns = router.now_ns(batch_now);
        let mut checksum = 0usize;

        let t0 = Instant::now();
        for (pkt_i, &src) in sources.iter().enumerate() {
            if pkt_i.is_multiple_of(64) {
                batch_now += Duration::from_micros(10);
                batch_now_ns = router.now_ns(batch_now);
            }
            let off = pkt_i * wire_len;
            let wire = black_box(&flat_wires[off..off + wire_len]);
            router.forward_at(batch_now_ns, src, wire, |dst, body| {
                checksum = checksum
                    .wrapping_add(usize::from(dst.port()) + usize::from(body[0]) + body.len());
                true
            });
        }
        let secs = t0.elapsed().as_secs_f64().max(1e-9);
        black_box(checksum);

        let rs = router.stats();
        let round_valid = rs.forwarded == packets_per_round as u64
            && rs.bytes == (packets_per_round * payload_len) as u64
            && rs.denied == 0
            && rs.replayed == 0
            && rs.limited == 0
            && rs.malformed == 0;
        all_ok &= round_valid;

        round_mpps.push((packets_per_round as f64) / secs / 1e6);
        round_ns.push((secs * 1e9) / (packets_per_round as f64));
    }

    round_mpps.sort_by(f64::total_cmp);
    round_ns.sort_by(f64::total_cmp);
    let median_mpps = if all_ok { round_mpps[ROUNDS / 2] } else { 0.0 };
    let median_ns = round_ns[ROUNDS / 2];
    let payload_gbps = median_mpps * (payload_len as f64) * 8.0 / 1_000.0;

    eval_lower_f64(
        name,
        GateCategory::Relay,
        median_mpps,
        "Mpps",
        target_mpps,
        min_mpps,
        format!(
            "{TABLE_GRANTS} circuits, {payload_len}B payload (wire={wire_len}B), {median_ns:.0} ns/pkt, {payload_gbps:.2} Gbps payload (median of {ROUNDS}x{packets_per_round} pkts, ok={all_ok})"
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gates 7 & 8: relay.worker_loopback_1200b_kpps & relay.worker_probe_p99_us
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn measure_worker_loopback_and_probe(budget: &M0Budget) -> [GateCheckResult; 2] {
    const BULK_STREAMS: usize = 2;
    const PAYLOAD_LEN: usize = MTU;
    const MAX_IN_FLIGHT_PER_STREAM: u64 = 24;
    const WARMUP: Duration = Duration::from_millis(200);
    const MEASURE_WINDOW: Duration = Duration::from_millis(1_800);

    // Account 1: 2 bulk 1200B circuits (shared account budget, 2 sender+sink threads so the
    // harness cannot self-bottleneck even when single-core Worker exceeds 200-400 kpps).
    // Account 2: 1 independent 1 kHz round-trip probe circuit.
    let mut bulk_pairs = Vec::with_capacity(BULK_STREAMS);
    let mut grants = Vec::with_capacity(BULK_STREAMS + 1);

    for stream_idx in 0..BULK_STREAMS {
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind bulk tx");
        let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind bulk rx");
        rx.set_read_timeout(Some(Duration::from_millis(20)))
            .expect("bulk rx timeout");
        let secret_tx = deterministic_secret(100 + stream_idx as u64, 0);
        let secret_rx = deterministic_secret(100 + stream_idx as u64, 1);
        let grant = Grant {
            id: (stream_idx as u64) + 1,
            generation: 1,
            peers: [
                Binding {
                    account: 1,
                    fingerprint: deterministic_fingerprint(100 + stream_idx as u64, 0),
                    addr: tx.local_addr().expect("bulk tx addr"),
                    secret: secret_tx,
                },
                Binding {
                    account: 1,
                    fingerprint: deterministic_fingerprint(100 + stream_idx as u64, 1),
                    addr: rx.local_addr().expect("bulk rx addr"),
                    secret: secret_rx,
                },
            ],
        };
        let ticket_tx = Ticket::new(grant.circuit(), &secret_tx);
        grants.push(grant);
        bulk_pairs.push((tx, rx, ticket_tx));
    }

    let probe_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind probe a");
    let probe_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind probe b");
    probe_a
        .set_read_timeout(Some(Duration::from_millis(25)))
        .expect("probe a timeout");
    probe_b
        .set_read_timeout(Some(Duration::from_millis(25)))
        .expect("probe b timeout");
    let probe_secret_a = deterministic_secret(200, 0);
    let probe_secret_b = deterministic_secret(200, 1);
    let probe_grant = Grant {
        id: 99,
        generation: 1,
        peers: [
            Binding {
                account: 2,
                fingerprint: deterministic_fingerprint(200, 0),
                addr: probe_a.local_addr().expect("probe a addr"),
                secret: probe_secret_a,
            },
            Binding {
                account: 2,
                fingerprint: deterministic_fingerprint(200, 1),
                addr: probe_b.local_addr().expect("probe b addr"),
                secret: probe_secret_b,
            },
        ],
    };
    let probe_tickets = [
        Ticket::new(probe_grant.circuit(), &probe_secret_a),
        Ticket::new(probe_grant.circuit(), &probe_secret_b),
    ];
    grants.push(probe_grant);

    let worker = Worker::bind(Config {
        ttl_secs: 30,
        packets_per_second: 5_000_000,
        bytes_per_second: u32::MAX,
        allowance_bytes: u64::MAX,
        grants,
    })
    .expect("bind relay worker");
    let relay_addr = worker.local_addr().expect("worker local addr");

    for (tx, rx, _) in &bulk_pairs {
        tx.connect(relay_addr).expect("connect bulk tx");
        rx.connect(relay_addr).expect("connect bulk rx");
    }
    probe_a.connect(relay_addr).expect("connect probe a");
    probe_b.connect(relay_addr).expect("connect probe b");

    let worker_stop = Arc::new(AtomicBool::new(false));
    let (wake_rx, wake_tx) = io::pipe().expect("worker wake pipe");
    let worker_stop_flag = Arc::clone(&worker_stop);
    let worker_handle = thread::spawn(move || {
        worker
            .run_blocking_with_wake(&worker_stop_flag, &wake_rx)
            .expect("worker run_blocking_with_wake")
    });

    let measuring = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let measured_rx_total = Arc::new(AtomicU64::new(0));
    let measured_tx_total = Arc::new(AtomicU64::new(0));
    let rx_corrupt = Arc::new(AtomicU64::new(0));

    let mut sink_handles = Vec::with_capacity(BULK_STREAMS);
    let mut tx_handles = Vec::with_capacity(BULK_STREAMS);

    for (stream_idx, (tx, rx, ticket)) in bulk_pairs.into_iter().enumerate() {
        let acked = Arc::new(AtomicU64::new(0));
        let tag_byte = 0x40u8 + (stream_idx as u8);

        let sink_acked = Arc::clone(&acked);
        let sink_measuring = Arc::clone(&measuring);
        let sink_done = Arc::clone(&done);
        let sink_rx_total = Arc::clone(&measured_rx_total);
        let sink_corrupt = Arc::clone(&rx_corrupt);

        sink_handles.push(thread::spawn(move || {
            let mut pkt = [0u8; MAX_PACKET];
            let mut drain_until: Option<Instant> = None;
            loop {
                match rx.recv(&mut pkt) {
                    Ok(n) => {
                        if n != PAYLOAD_LEN || pkt[0] != tag_byte {
                            sink_corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        sink_acked.fetch_add(1, Ordering::Release);
                        if sink_measuring.load(Ordering::Relaxed) {
                            sink_rx_total.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if let Some(deadline) = drain_until {
                            if Instant::now() >= deadline {
                                break;
                            }
                        } else if sink_done.load(Ordering::Acquire) {
                            drain_until = Some(Instant::now() + Duration::from_millis(40));
                        }
                    }
                    Err(_) => break,
                }
            }
        }));

        let tx_measuring = Arc::clone(&measuring);
        let tx_done = Arc::clone(&done);
        let tx_total = Arc::clone(&measured_tx_total);

        tx_handles.push(thread::spawn(move || {
            let payload = [tag_byte; PAYLOAD_LEN];
            let mut wire_buf = [0u8; MAX_PACKET];
            let mut sent = 0u64;
            let mut seq = 1u64;

            while !tx_done.load(Ordering::Acquire) {
                if sent.saturating_sub(acked.load(Ordering::Acquire)) >= MAX_IN_FLIGHT_PER_STREAM {
                    let wait_start = Instant::now();
                    let mut spins = 0u32;
                    while sent.saturating_sub(acked.load(Ordering::Acquire))
                        >= MAX_IN_FLIGHT_PER_STREAM
                    {
                        if tx_done.load(Ordering::Acquire) {
                            break;
                        }
                        if wait_start.elapsed() >= Duration::from_millis(5) {
                            // Recover cleanly if loopback ever drops an in-flight datagram.
                            acked.fetch_add(1, Ordering::AcqRel);
                            break;
                        }
                        spins += 1;
                        if spins.is_multiple_of(64) {
                            thread::yield_now();
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                    if tx_done.load(Ordering::Acquire) {
                        break;
                    }
                }

                let wire = ticket
                    .encode_into(seq, &payload, &mut wire_buf)
                    .expect("encode bulk packet");
                seq += 1;
                if tx.send(wire).is_ok() {
                    sent += 1;
                    if tx_measuring.load(Ordering::Relaxed) {
                        tx_total.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    let probe_measuring = Arc::clone(&measuring);
    let probe_done = Arc::clone(&done);
    let probe_handle = thread::spawn(move || {
        let sockets = [probe_a, probe_b];
        let mut wire_buf = [0u8; MAX_PACKET];
        let mut resp = [0u8; 32];
        let mut rtt_samples_us = Vec::with_capacity(2_048);
        let mut attempts = 0u64;
        let mut seq = 0u64;

        while !probe_measuring.load(Ordering::Acquire) && !probe_done.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }

        let mut next_due = Instant::now();
        while probe_measuring.load(Ordering::Acquire) && !probe_done.load(Ordering::Acquire) {
            let now = Instant::now();
            if next_due > now {
                thread::sleep(next_due - now);
            }
            if !probe_measuring.load(Ordering::Acquire) {
                break;
            }
            let t0 = Instant::now();
            next_due = (next_due + Duration::from_millis(1)).max(t0);
            seq += 1;
            attempts += 1;
            let data = seq.to_be_bytes();
            let mut ok = true;

            for i in 0..2 {
                let wire = probe_tickets[i]
                    .encode_into(seq, &data, &mut wire_buf)
                    .expect("encode probe");
                if sockets[i].send(wire).is_err() {
                    ok = false;
                    break;
                }
                loop {
                    if sockets[1 - i].recv(&mut resp).ok() != Some(data.len()) {
                        ok = false;
                        break;
                    }
                    if resp[..8] == data {
                        break;
                    }
                }
                if !ok {
                    break;
                }
            }

            if ok {
                rtt_samples_us.push(t0.elapsed().as_micros() as u64);
            }
        }

        rtt_samples_us.sort_unstable();
        (attempts, rtt_samples_us)
    });

    // Warmup burst, then exact steady-state measurement window.
    thread::sleep(WARMUP);
    let measure_t0 = Instant::now();
    measuring.store(true, Ordering::Release);
    thread::sleep(MEASURE_WINDOW);
    measuring.store(false, Ordering::Release);
    let measured_secs = measure_t0.elapsed().as_secs_f64().max(1e-9);
    done.store(true, Ordering::Release);

    for h in tx_handles {
        h.join().expect("join bulk sender");
    }
    let (probe_attempts, probe_rtts_us) = probe_handle.join().expect("join probe thread");
    for h in sink_handles {
        h.join().expect("join bulk sink");
    }
    worker_stop.store(true, Ordering::Release);
    drop(wake_tx);
    let stats = worker_handle.join().expect("join worker");

    let rx_pkts = measured_rx_total.load(Ordering::Relaxed);
    let tx_pkts = measured_tx_total.load(Ordering::Relaxed);
    let corrupt = rx_corrupt.load(Ordering::Relaxed);

    let delivered_kpps = if corrupt == 0
        && rx_pkts > 0
        && stats.denied == 0
        && stats.limited == 0
        && stats.malformed == 0
        && stats.replayed == 0
    {
        (rx_pkts as f64) / measured_secs / 1_000.0
    } else {
        0.0
    };
    let payload_mbps = (rx_pkts as f64) * (PAYLOAD_LEN as f64) * 8.0 / measured_secs / 1e6;
    let dispatch_p99 = stats.dispatch_p99_us.unwrap_or(0);

    let probe_ok_count = probe_rtts_us.len() as u64;
    let probe_valid =
        probe_ok_count >= 500 && probe_ok_count.saturating_mul(100) >= probe_attempts * 95;
    let probe_p50 = percentile_u64(&probe_rtts_us, 50);
    let probe_p95 = percentile_u64(&probe_rtts_us, 95);
    let probe_p99 = if probe_valid {
        percentile_u64(&probe_rtts_us, 99)
    } else {
        u64::MAX
    };
    let probe_max = probe_rtts_us.last().copied().unwrap_or(0);

    let tput_gate = eval_lower_f64(
        "relay.worker_loopback_1200b_kpps",
        GateCategory::Relay,
        delivered_kpps,
        "kpps",
        budget.target_relay_worker_loopback_1200b_kpps,
        budget.min_relay_worker_loopback_1200b_kpps,
        format!(
            "{payload_mbps:.1} Mbps payload ({rx_pkts}/{tx_pkts} pkts in {measured_secs:.2}s, dispatch_p99={dispatch_p99}us, fwd={} send_err={} corrupt={corrupt})",
            stats.forwarded, stats.send_errors,
        ),
    );

    let probe_gate = eval_upper_u64(
        "relay.worker_probe_p99_us",
        GateCategory::Relay,
        probe_p99,
        "us",
        budget.target_relay_worker_probe_p99_us,
        budget.max_relay_worker_probe_p99_us,
        format!(
            "p50={probe_p50}us p95={probe_p95}us p99={probe_p99}us max={probe_max}us ({probe_ok_count}/{probe_attempts} 1kHz probes @ {delivered_kpps:.1} kpps bulk, dispatch_p99={dispatch_p99}us)"
        ),
    );

    [tput_gate, probe_gate]
}

// ---------------------------------------------------------------------------
// Deterministic synthetic fixture & evaluation helpers
// ---------------------------------------------------------------------------

fn build_synthetic_grant(index: usize, account: u64, base_port: u16) -> Grant {
    let id = splitmix64((index as u64) + 1).max(1);
    Grant {
        id,
        generation: 1,
        peers: [
            Binding {
                account,
                fingerprint: deterministic_fingerprint(index as u64, 0),
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, base_port)),
                secret: deterministic_secret(index as u64, 0),
            },
            Binding {
                account,
                fingerprint: deterministic_fingerprint(index as u64, 1),
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, base_port + 1)),
                secret: deterministic_secret(index as u64, 1),
            },
        ],
    }
}

fn deterministic_secret(seed: u64, side: u8) -> [u8; 32] {
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&seed.to_le_bytes());
    input[8] = side;
    input[9..].copy_from_slice(b"rly-sec");
    let mut out = *blake3::hash(&input).as_bytes();
    out[0] |= 1; // guaranteed non-zero
    out
}

fn deterministic_fingerprint(seed: u64, side: u8) -> [u8; 32] {
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&seed.to_le_bytes());
    input[8] = side;
    input[9..].copy_from_slice(b"rly-fpt");
    *blake3::hash(&input).as_bytes()
}

const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn percentile_u64(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

fn eval_upper_u64(
    name: &str,
    category: GateCategory,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured <= target {
        GateStatus::PassTarget
    } else if measured <= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_lower_f64(
    name: &str,
    category: GateCategory,
    measured: f64,
    unit: &str,
    target: f64,
    hard_gate: f64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let safe_measured = if measured.is_finite() { measured } else { 0.0 };
    let status = if !measured.is_finite() {
        GateStatus::Fail
    } else if measured >= target {
        GateStatus::PassTarget
    } else if measured >= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Float(safe_measured),
        unit: unit.to_owned(),
        target: GateValue::Float(target),
        hard_gate: GateValue::Float(hard_gate),
        lower_is_better: false,
        detail: detail.into(),
        status,
    }
}
