use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use unbezel_perf::alloc_counter::{CountingAlloc, measure_allocations};
use unbezel_relay::{Binding, Config, Grant, MAX_GRANTS, Router};
use unbezel_relay_proto::{Circuit, MAX_PACKET, MTU, Ticket};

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
        |c| c.grants[1].id = 1,
        |c| c.ttl_secs = 0,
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
    let ticket = Ticket::new(binding.circuit(), &a.secret);
    let mut buf = [0; MAX_PACKET];
    let wire = ticket.encode(150, b"test", &mut buf).unwrap();
    for source in [foreign, b.addr] {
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
    let back = Ticket::new(binding.circuit(), &b.secret)
        .encode(0, b"reply", &mut buf)
        .unwrap();
    node.forward(now + Duration::from_secs(60), b.addr, back, |_, _| {
        panic!("expired")
    });
    assert_eq!(node.stats().denied, 7);
    assert_eq!(node.stats().malformed, 1);
    assert_eq!(node.stats().replayed, 4);
    assert_eq!(node.stats().forwarded, 5);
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
    eprintln!("router construction at {MAX_GRANTS} grants: {stats:?}");
    assert!(stats.alloc_bytes <= MAX_GRANTS * 2048, "{stats:?}");
}

#[test]
fn bounded_state_and_no_hot_path_allocations() {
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
    assert!(Router::route_bytes() <= 2048);
}
