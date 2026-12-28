use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};
use unbezel_perf::alloc_counter::{CountingAlloc, measure_allocations};
use unbezel_relay::{Binding, Config, Grant, MAX_GRANTS, Router};
use unbezel_relay_proto::{Circuit, MAX_PACKET, MTU, OVERHEAD, Ticket};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn grant(id: u8, account: u64) -> Grant {
    Grant {
        id: id.into(),
        generation: 3,
        peers: [2 * id, 2 * id + 1].map(|n| Binding {
            account,
            fingerprint: [n; 32],
            secret: [n + 1; 32],
            addr: (Ipv4Addr::LOCALHOST, 30000 + u16::from(n)).into(),
        }),
    }
}

fn config() -> Config {
    Config {
        ttl_secs: 60,
        packets_per_second: 10_000,
        bytes_per_second: 100_000_000,
        allowance_bytes: 1_000_000_000,
        grants: vec![grant(1, 1), grant(2, 2), grant(3, 1)],
    }
}

#[test]
fn rejects_cross_account_or_ambiguous_bootstrap() {
    for edit in [
        (|c: &mut Config| c.grants[0].peers[1].account = 2) as fn(&mut Config),
        |c| c.grants[1].peers[0].fingerprint = c.grants[0].peers[0].fingerprint,
        |c| c.grants[1].peers[1].addr = c.grants[0].peers[1].addr,
        |c| c.grants[1].peers[1].secret = c.grants[0].peers[1].secret,
        |c| c.grants[1].peers[1].addr = "0.0.0.0:1234".parse().unwrap(),
        |c| c.grants[1].peers[1].addr = (Ipv6Addr::LOCALHOST, 30099).into(),
        |c| c.grants[1].peers[1].secret = [0; 32],
        |c| c.grants[1].generation = 0,
        |c| c.grants[1].id = 1,
        |c| c.ttl_secs = 0,
        |c| c.grants.clear(),
    ] {
        let mut cfg = config();
        edit(&mut cfg);
        assert!(Router::new(cfg, Instant::now()).is_err());
    }
}

#[test]
fn data_cannot_install_redirect_replay_or_extend_a_channel() {
    let now = Instant::now();
    let mut node = Router::new(config(), now).unwrap();
    let binding = grant(1, 1);
    let [a, b] = &binding.peers;
    let foreign = grant(2, 2).peers[0].addr;
    let ipv6_same_port: SocketAddr = (Ipv6Addr::LOCALHOST, a.addr.port()).into();
    let ticket = Ticket::new(binding.circuit(), &a.secret);
    let mut buf = [0; MAX_PACKET];
    let wire = ticket.encode(150, b"test", &mut buf).unwrap();
    for source in [foreign, b.addr, ipv6_same_port] {
        node.forward(now, source, wire, |_, _| panic!("unexpected delivery"));
    }
    let mut invalid = [0; MAX_PACKET];
    for circuit in [
        Circuit {
            id: 1,
            generation: 2,
        },
        Circuit {
            id: 2,
            generation: 3,
        },
        Circuit {
            id: 99,
            generation: 3,
        },
    ] {
        let wire = Ticket::new(circuit, &a.secret)
            .encode(200, &[1], &mut invalid)
            .unwrap();
        node.forward(now, a.addr, wire, |_, _| panic!("invalid circuit"));
    }
    let wrong = Ticket::new(binding.circuit(), &b.secret)
        .encode(u64::MAX, &[1], &mut invalid)
        .unwrap();
    node.forward(now, a.addr, wrong, |_, _| panic!("wrong key"));
    node.forward(now, a.addr, &[], |_, _| panic!("malformed"));
    for seq in [150, 149, 23, 149, 22, 150, 300, 151, u64::MAX] {
        let wire = ticket.encode(seq, b"test", &mut buf).unwrap();
        node.forward(now, a.addr, wire, |dest, body| {
            assert_eq!(dest, b.addr);
            assert_eq!(body, b"test");
            true
        });
    }
    // Verify u64::MAX replay window boundaries: duplicate u64::MAX and u64::MAX - 128 rejected,
    // while u64::MAX - 127 is accepted once and then rejected on replay.
    for (seq, expect_fwd) in [
        (u64::MAX, false),
        (u64::MAX - 128, false),
        (u64::MAX - 127, true),
        (u64::MAX - 127, false),
    ] {
        let wire = ticket.encode(seq, b"edge", &mut buf).unwrap();
        let mut saw = false;
        node.forward(now, a.addr, wire, |_, body| {
            assert_eq!(body, b"edge");
            saw = true;
            true
        });
        assert_eq!(saw, expect_fwd);
    }
    let back = Ticket::new(binding.circuit(), &b.secret)
        .encode(0, b"reply", &mut buf)
        .unwrap();
    node.forward(now + Duration::from_secs(60), b.addr, back, |_, _| {
        panic!("expired")
    });
    assert_eq!(node.stats().denied, 8);
    assert_eq!(node.stats().malformed, 1);
    assert_eq!(node.stats().replayed, 7);
    assert_eq!(node.stats().forwarded, 6);
}

#[test]
fn budgets_are_shared_only_within_an_account() {
    let now = Instant::now();
    let mut cfg = config();
    cfg.packets_per_second = 2;
    cfg.bytes_per_second = 1200;
    cfg.allowance_bytes = 1800;
    let mut node = Router::new(cfg, now).unwrap();
    let mut buf = [0; MAX_PACKET];
    let mut send = |id, slot: usize, millis, len, ok| {
        let grant = grant(id, if id == 2 { 2 } else { 1 });
        let p = &grant.peers[slot];
        let wire = Ticket::new(grant.circuit(), &p.secret)
            .encode(millis, &[0; MTU][..len], &mut buf)
            .unwrap();
        node.forward(now + Duration::from_millis(millis), p.addr, wire, |_, _| ok);
    };
    send(1, 0, 0, 1100, true);
    send(3, 0, 1, 200, true); // shared bandwidth
    send(1, 1, 2, 50, false); // failed send refunds allowance
    send(3, 1, 3, 1, true); // shared packet rate
    send(2, 0, 4, 1200, true); // other account unaffected
    send(3, 0, 1000, 700, true);
    send(1, 1, 2000, 1, true); // exhausted
    assert_eq!(node.stats().bytes, 3000);
    assert_eq!(node.stats().forwarded, 3);
    assert_eq!(node.stats().limited, 3);
    assert_eq!(node.stats().send_errors, 1);
}

fn sparse_grants(ids: &[u64]) -> Vec<Grant> {
    ids.iter()
        .enumerate()
        .map(|(i, &id)| {
            let mut g = grant((i + 1) as u8, (i as u64) + 1);
            g.id = id;
            g
        })
        .collect()
}

#[test]
fn sparse_64bit_circuit_ids_and_batch_api_preserve_invariants() {
    let now = Instant::now();
    let sparse_ids = [
        0_u64,
        1_u64 << 63,
        0xDEAD_BEEF_CAFE_BABE,
        u64::MAX - 1,
        u64::MAX,
    ];
    // Duplicate sparse ID must be rejected in hashed table mode too.
    let mut dup_grants = sparse_grants(&sparse_ids);
    dup_grants[4].id = dup_grants[1].id;
    assert!(
        Router::new(
            Config {
                ttl_secs: 60,
                packets_per_second: 1000,
                bytes_per_second: 10_000_000,
                allowance_bytes: 10_000_000,
                grants: dup_grants,
            },
            now,
        )
        .is_err()
    );

    let grants = sparse_grants(&sparse_ids);

    let tickets: Vec<(SocketAddr, SocketAddr, Ticket)> = grants
        .iter()
        .map(|g| {
            (
                g.peers[0].addr,
                g.peers[1].addr,
                Ticket::new(g.circuit(), &g.peers[0].secret),
            )
        })
        .collect();
    let mut router = Router::new(
        Config {
            ttl_secs: 60,
            packets_per_second: 10,
            bytes_per_second: 100_000,
            allowance_bytes: 200,
            grants,
        },
        now,
    )
    .unwrap();

    let now_ns = router.now_ns(now);
    assert!(!router.is_expired_ns(now_ns));
    assert!(router.is_expired_ns(router.now_ns(now + Duration::from_secs(60))));

    let mut bufs = [[0_u8; MAX_PACKET]; 5];
    for (i, (src, dst, ticket)) in tickets.iter().enumerate() {
        let wire = ticket.encode(0, &[i as u8; 100], &mut bufs[i]).unwrap();
        let fwd = router
            .prepare_forward_ns(now_ns, *src, wire)
            .expect("valid sparse circuit");
        assert_eq!(fwd.dest, *dst);
        assert_eq!(fwd.payload, &[i as u8; 100]);
        // Simulate send failure on index 0 to verify allowance refund in batch API.
        router.record_send_result(fwd.budget_idx, fwd.payload.len(), i != 0);
    }
    // Account 0 had allowance 200, failed first 100B (refunded -> 200), so two more 100B succeed.
    for seq in 1..=2_u64 {
        let wire = tickets[0]
            .2
            .encode(seq, &[9; 100], &mut bufs[0])
            .unwrap();
        let fwd = router
            .prepare_forward_ns(now_ns, tickets[0].0, wire)
            .expect("refunded allowance");
        router.record_send_ok(fwd.payload.len());
    }
    // Now account 0 allowance is exhausted.
    let wire = tickets[0].2.encode(3, &[9; 1], &mut bufs[0]).unwrap();
    assert!(router.prepare_forward_ns(now_ns, tickets[0].0, wire).is_none());
    // Unknown sparse ID denied.
    let ghost = Ticket::new(
        Circuit {
            id: 0x1234_5678_9ABC_DEF0,
            generation: 3,
        },
        &[99; 32],
    );
    let wire = ghost.encode(1, b"ghost", &mut bufs[0]).unwrap();
    assert!(router.prepare_forward_ns(now_ns, tickets[0].0, wire).is_none());
    assert_eq!(router.stats().forwarded, 6);
    assert_eq!(router.stats().send_errors, 1);
    assert_eq!(router.stats().limited, 1);
    assert_eq!(router.stats().denied, 1);
}

#[test]
fn upper_bit_colliding_circuit_ids_forward_without_degradation() {
    let now = Instant::now();
    let n = 256_usize;
    let grants: Vec<Grant> = (0..n as u64)
        .map(|k| Grant {
            id: (k << 45) | 1,
            generation: 1,
            peers: [2 * k + 1, 2 * k + 2].map(|idx| {
                let mut fp = [0_u8; 32];
                fp[..8].copy_from_slice(&idx.to_be_bytes());
                let mut secret = fp;
                secret[31] = 1;
                Binding {
                    account: k + 1,
                    fingerprint: fp,
                    secret,
                    addr: (Ipv4Addr::LOCALHOST, 25000 + idx as u16).into(),
                }
            }),
        })
        .collect();
    let tickets: Vec<(SocketAddr, SocketAddr, Ticket)> = grants
        .iter()
        .map(|g| {
            (
                g.peers[0].addr,
                g.peers[1].addr,
                Ticket::new(g.circuit(), &g.peers[0].secret),
            )
        })
        .collect();
    let mut router = Router::new(
        Config {
            ttl_secs: 60,
            packets_per_second: 10_000,
            bytes_per_second: 100_000_000,
            allowance_bytes: 1_000_000_000,
            grants,
        },
        now,
    )
    .unwrap();
    let mut buf = [0_u8; MAX_PACKET];
    let ((), allocs) = measure_allocations(|| {
        for (i, (src, dst, ticket)) in tickets.iter().enumerate() {
            let wire = ticket.encode(1, &(i as u64).to_be_bytes(), &mut buf).unwrap();
            let mut hit = false;
            router.forward(now, *src, wire, |dest, body| {
                assert_eq!(dest, *dst);
                assert_eq!(body, &(i as u64).to_be_bytes());
                hit = true;
                true
            });
            assert!(hit);
        }
    });
    assert_eq!(allocs.alloc_count, 0);
    assert_eq!(router.stats().forwarded, n as u64);
}

#[test]
fn full_route_table_respects_memory_budget_including_validation() {
    // Count even the temporary uniqueness indices and spare hash table capacity.
    // The incoming bootstrap, kernel buffers and worker pool are separate.
    let now = Instant::now();
    let mut cfg = config();
    cfg.grants = (1..=MAX_GRANTS as u64)
        .map(|id| Grant {
            id,
            generation: 1,
            peers: [2 * id, 2 * id + 1].map(|index| {
                let mut fingerprint = [0; 32];
                fingerprint[..8].copy_from_slice(&index.to_be_bytes());
                let mut secret = fingerprint;
                secret[31] = 1;
                Binding {
                    account: id,
                    fingerprint,
                    secret,
                    addr: (Ipv4Addr::LOCALHOST, 30000 + index as u16).into(),
                }
            }),
        })
        .collect();
    let (_router, stats) = measure_allocations(|| Router::new(cfg, now).unwrap());
    eprintln!(
        "router construction at {MAX_GRANTS} grants: {stats:?} ({:.1} B/grant, route={} B, overhead={} B)",
        stats.alloc_bytes as f64 / MAX_GRANTS as f64,
        Router::route_bytes(),
        OVERHEAD,
    );
    assert!(stats.alloc_bytes <= MAX_GRANTS * 1024, "{stats:?}");
}

#[test]
fn bounded_state_and_no_hot_path_allocations() {
    // Positive canary: verify CountingAlloc genuinely captures heap allocations.
    let (_canary, canary_stats) = measure_allocations(|| Vec::<u8>::with_capacity(64));
    assert!(canary_stats.alloc_count >= 1);

    let now = Instant::now();
    let mut cfg = config();
    cfg.packets_per_second = 256;
    let mut node = Router::new(cfg, now).unwrap();
    let g = grant(1, 1);
    let sender = &g.peers[0];
    let ticket = Ticket::new(g.circuit(), &sender.secret);
    let mut buf = [0; MAX_PACKET];
    let ((), stats) = measure_allocations(|| {
        for seq in 0..512 {
            let wire = ticket.encode(seq, &[42; MTU], &mut buf).unwrap();
            node.forward(now, sender.addr, wire, |_, _| true);
            node.forward(now, sender.addr, wire, |_, _| panic!("duplicate"));
            node.forward(now, sender.addr, &wire[..16], |_, _| panic!("short"));
        }
    });
    assert_eq!(stats.alloc_count, 0);
    assert_eq!(node.stats().forwarded, 256);
    assert_eq!(node.stats().limited, 256);
    assert!(Router::route_bytes() <= 512);
    const {
        assert!(OVERHEAD <= 40);
    }
}

#[test]
fn dynamic_router_hot_path_and_control_zero_allocations() {
    use std::net::SocketAddr;
    use unbezel_relay::{DynamicConfig, DynamicGrant, DynamicPeer, DynamicRouter};
    use unbezel_relay_proto::{CONTROL_PACKET, ControlFrame, ControlOp, ControlPacket, TAG};

    let now = Instant::now();
    let mut router = DynamicRouter::new(DynamicConfig::default(), now).unwrap();
    let g = DynamicGrant {
        id: 1001,
        generation: 1,
        account: 7,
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
    let ticket_a = Ticket::new(g.circuit(), &g.peers[0].secret);
    let ticket_b = Ticket::new(g.circuit(), &g.peers[1].secret);
    router.install_grant(&g, 0).unwrap();

    let addr_a: SocketAddr = "203.0.113.1:50001".parse().unwrap();
    let addr_b: SocketAddr = "[2001:db8::2]:50002".parse().unwrap();
    let mut req_buf = [0_u8; CONTROL_PACKET];
    let mut reply_buf = [0_u8; CONTROL_PACKET];
    let mut wire = [0_u8; MAX_PACKET];

    let ((), stats) = measure_allocations(|| {
        // Complete full 1-RTT return-routability bind for both IPv4 & IPv6 with 0 allocs.
        for (src, ticket, side) in [(addr_a, &ticket_a, 0_u8), (addr_b, &ticket_b, 1_u8)] {
            let req = ControlFrame {
                op: ControlOp::BindRequest,
                side,
                flags: 0,
                circuit: ticket.circuit(),
                seq: 1,
                token: [0x55; TAG],
            }
            .encode(ticket, &mut req_buf)
            .unwrap();
            assert_eq!(
                router.handle_control(10, src, req, &mut reply_buf),
                Some(CONTROL_PACKET)
            );
            let chal = ControlPacket::parse(&reply_buf)
                .unwrap()
                .verify(ticket, side)
                .unwrap();
            let conf = ControlFrame {
                op: ControlOp::BindConfirm,
                side,
                flags: 0,
                circuit: ticket.circuit(),
                seq: 2,
                token: chal.token,
            }
            .encode(ticket, &mut req_buf)
            .unwrap();
            assert_eq!(
                router.handle_control(20, src, conf, &mut reply_buf),
                Some(CONTROL_PACKET)
            );
        }

        // Steady-state data forwarding + replay drop + malformed drop with 0 allocs.
        for seq in 1..=256_u64 {
            let pkt = ticket_a.encode(seq, &[7; MTU], &mut wire).unwrap();
            let fwd = router.prepare_forward_ns(30 + seq, addr_a, pkt).unwrap();
            assert_eq!(fwd.dest, addr_b);
            let len = fwd.payload.len();
            router.record_send_ok(len);
            assert!(router.prepare_forward_ns(30 + seq, addr_a, pkt).is_none());
            assert!(router.prepare_forward_ns(30 + seq, addr_a, b"bad").is_none());
        }
    });
    assert_eq!(stats.alloc_count, 0, "dynamic hot path allocated: {stats:?}");
    assert_eq!(router.stats().bindings_completed, 2);
    assert_eq!(router.stats().forwarded, 256);
    assert_eq!(router.stats().replayed, 256);
    assert_eq!(router.stats().malformed, 256);
}

fn build_bench_grants(n_grants: usize, sparse: bool) -> Vec<Grant> {
    (1..=n_grants as u64)
        .map(|idx_id| {
            let id = if sparse {
                idx_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A_1234_5678
            } else {
                idx_id
            };
            Grant {
                id,
                generation: 1,
                peers: [2 * idx_id, 2 * idx_id + 1].map(|idx| {
                    let mut fp = [0_u8; 32];
                    fp[..8].copy_from_slice(&idx.to_be_bytes());
                    let mut secret = fp;
                    secret[31] = 1;
                    Binding {
                        account: idx_id,
                        fingerprint: fp,
                        secret,
                        addr: (Ipv4Addr::LOCALHOST, 20000 + idx as u16).into(),
                    }
                }),
            }
        })
        .collect()
}

fn run_router_bench(label: &str, sparse: bool, payload_len: usize) {
    use std::hint::black_box;

    let n_grants = 1024_usize;
    let now = Instant::now();
    let grants = build_bench_grants(n_grants, sparse);
    let tickets: Vec<(SocketAddr, Ticket)> = grants
        .iter()
        .map(|g| (g.peers[0].addr, Ticket::new(g.circuit(), &g.peers[0].secret)))
        .collect();
    let mut router = Router::new(
        Config {
            ttl_secs: 3600,
            packets_per_second: u32::MAX,
            bytes_per_second: u32::MAX,
            allowance_bytes: u64::MAX,
            grants,
        },
        now,
    )
    .unwrap();

    let rounds = if payload_len == 64 { 128_usize } else { 64_usize };
    let total = n_grants * rounds;
    let wire_len = payload_len + OVERHEAD;
    let payload = vec![0x42_u8; payload_len];
    let mut buf = [0_u8; MAX_PACKET];
    let mut addrs: Vec<SocketAddr> = Vec::with_capacity(total);
    let mut slab: Vec<u8> = vec![0_u8; total * wire_len];
    let mut fill_slab = |seq_base: usize, addrs: &mut Vec<SocketAddr>, slab: &mut [u8]| {
        addrs.clear();
        for r in 0..rounds {
            for g_idx in 0..n_grants {
                let ci = (g_idx * 397) % n_grants;
                let (c_addr, c_ticket) = &tickets[ci];
                let idx = r * n_grants + g_idx;
                let wire = c_ticket
                    .encode((seq_base + r + 1) as u64, &payload, &mut buf)
                    .unwrap();
                slab[idx * wire_len..(idx + 1) * wire_len].copy_from_slice(wire);
                addrs.push(*c_addr);
            }
        }
    };

    fill_slab(0, &mut addrs, &mut slab);
    let t0 = Instant::now();
    let mut delivered = 0_u64;
    for (addr, wire) in addrs.iter().zip(slab.chunks_exact(wire_len)) {
        router.forward(now, *addr, black_box(wire), |dest, body| {
            black_box(dest);
            black_box(body);
            delivered += 1;
            true
        });
    }
    let dt = t0.elapsed();
    assert_eq!(delivered, total as u64);
    let ns = dt.as_nanos() as f64 / total as f64;
    let mpps = total as f64 / dt.as_secs_f64() / 1e6;
    let gbps = (total as f64 * payload_len as f64 * 8.0) / dt.as_secs_f64() / 1e9;
    eprintln!(
        "[{label:14} {payload_len:4}B] Router::forward:    {ns:6.1} ns/pkt  ({mpps:5.2} Mpps, {gbps:6.2} Gbps)"
    );

    fill_slab(rounds, &mut addrs, &mut slab);
    let now_ns = router.now_ns(now);
    let t0 = Instant::now();
    let mut delivered2 = 0_u64;
    for (addr, wire) in addrs.iter().zip(slab.chunks_exact(wire_len)) {
        router.forward_at(now_ns, *addr, black_box(wire), |dest, body| {
            black_box(dest);
            black_box(body);
            delivered2 += 1;
            true
        });
    }
    let dt = t0.elapsed();
    assert_eq!(delivered2, total as u64);
    let ns = dt.as_nanos() as f64 / total as f64;
    let mpps = total as f64 / dt.as_secs_f64() / 1e6;
    let gbps = (total as f64 * payload_len as f64 * 8.0) / dt.as_secs_f64() / 1e9;
    eprintln!(
        "[{label:14} {payload_len:4}B] Router::forward_at: {ns:6.1} ns/pkt  ({mpps:5.2} Mpps, {gbps:6.2} Gbps)"
    );
}

#[test]
#[ignore = "manual release throughput microbenchmark"]
fn bench_router_throughput_1024_grants() {
    eprintln!(
        "=== AFTER Router::forward & forward_at (1024 grants, route={} B, overhead={} B) ===",
        Router::route_bytes(),
        OVERHEAD
    );
    for (label, sparse) in [("dense-ids", false), ("sparse-64b-ids", true)] {
        for payload_len in [64_usize, 1200_usize] {
            run_router_bench(label, sparse, payload_len);
        }
    }
}
