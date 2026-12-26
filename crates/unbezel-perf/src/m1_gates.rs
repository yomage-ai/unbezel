//! M1 QUIC transport performance gates:
//! - Idle Datagram RTT p99 (`net.quic_datagram_rtt_p99`)
//! - Datagram RTT p99 under concurrent 8 MiB Bulk stream flood (`net.quic_datagram_under_bulk_p99`)
//! - Self-healing reconnect recovery time (`net.self_heal_reconnect_ms`)

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_proto::{
    DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
};
use unbezel_transport::{
    LinkEvent, ManagedPeerLink, NodeIdentity, PeerSession, QuicConfig, QuicNode, ReconnectPolicy,
    TrustStore,
};

use crate::budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget};

/// Runs M1 real loopback QUIC latency, 3-lane bulk isolation, and self-heal reconnect gates.
pub fn run_m1_transport_gates(budget: &M0Budget, enforce_in_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "net.m1_release_required".to_owned(),
            category: GateCategory::TransportM1,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce M1 QUIC transport gates"
                .to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for M1 perf gates");

    rt.block_on(async {
        let mut results = Vec::with_capacity(3);
        results.extend(measure_rtt_and_bulk_isolation(budget).await);
        results.push(measure_self_heal_reconnect(budget).await);
        results
    })
}

async fn measure_rtt_and_bulk_isolation(budget: &M0Budget) -> [GateCheckResult; 2] {
    let win_id = NodeIdentity::generate("perf-win").expect("win identity");
    let mac_id = NodeIdentity::generate("perf-mac").expect("mac identity");

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        perf_device("perf-win", Platform::Windows),
        win_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind win node");
    let win_addr = win_node.local_addr().expect("win local addr");

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        perf_device("perf-mac", Platform::MacOs),
        mac_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind mac node");

    let responder = tokio::spawn({
        let n = win_node.clone();
        async move {
            if let Ok(Some(session)) = n.accept().await {
                let _ = session.spawn_responder().await;
            }
        }
    });

    let mac_session = mac_node.connect(win_addr).await.expect("connect win");

    // 1. Clean Datagram RTT across 400 probes (after 20 warmup)
    let _ = run_ping_probes(&mac_session, 0, 20).await;
    let clean_rtts = run_ping_probes(&mac_session, 100, 400).await;
    let clean_p99 = percentile(&clean_rtts, 99);
    let clean_summary = format_us_summary(&clean_rtts);

    // 2. Datagram RTT under concurrent 8 MiB Lane-3 Bulk flood
    let bulk_task = tokio::spawn({
        let s = mac_session.clone();
        async move {
            s.send_bulk_stream(99, 8 * 1024 * 1024, 64 * 1024)
                .await
                .expect("bulk stream transfer")
        }
    });
    let busy_rtts = run_ping_probes(&mac_session, 1_000, 250).await;
    let bulk_stats = bulk_task.await.expect("bulk join");
    let busy_p99 = percentile(&busy_rtts, 99);
    let busy_summary = format!(
        "{} | bulk={:.0} MiB/s",
        format_us_summary(&busy_rtts),
        bulk_stats.mib_per_sec()
    );

    mac_session.close("done");
    win_node.close("done");
    mac_node.close("done");
    responder.abort();

    [
        eval_upper(
            "net.quic_datagram_rtt_p99",
            clean_p99,
            "us",
            budget.target_quic_datagram_rtt_p99_us,
            budget.max_quic_datagram_rtt_p99_us,
            clean_summary,
        ),
        eval_upper(
            "net.quic_datagram_under_bulk_p99",
            busy_p99,
            "us",
            budget.target_quic_under_bulk_p99_us,
            budget.max_quic_under_bulk_p99_us,
            busy_summary,
        ),
    ]
}

async fn rebind_perf_node(addr: SocketAddr, id: NodeIdentity) -> QuicNode {
    for _ in 0..40 {
        if let Ok(node) = QuicNode::bind(
            addr,
            perf_device("heal-win", Platform::Windows),
            id.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ) {
            return node;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("failed to rebind perf node on {addr}");
}

async fn wait_link_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<LinkEvent>,
    limit: Duration,
    mut pred: impl FnMut(&LinkEvent) -> bool,
) {
    timeout(limit, async {
        while let Some(ev) = events.recv().await {
            if pred(&ev) {
                return;
            }
        }
        panic!("managed peer event stream ended unexpectedly");
    })
    .await
    .expect("timed out waiting for peer link event");
}

async fn measure_self_heal_reconnect(budget: &M0Budget) -> GateCheckResult {
    let win_id = NodeIdentity::generate("heal-win").expect("win id");
    let mac_id = NodeIdentity::generate("heal-mac").expect("mac id");

    let win_node_1 = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        perf_device("heal-win", Platform::Windows),
        win_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind win 1");
    let win_addr = win_node_1.local_addr().expect("addr");

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        perf_device("heal-mac", Platform::MacOs),
        mac_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind mac");

    let r1 = tokio::spawn({
        let n = win_node_1.clone();
        async move {
            let accepted = n.accept().await;
            drop(n);
            if let Ok(Some(s)) = accepted {
                let _ = s.spawn_responder().await;
            }
        }
    });

    let (link, mut events) =
        ManagedPeerLink::spawn(mac_node.clone(), win_addr, ReconnectPolicy::default());

    wait_link_event(&mut events, Duration::from_secs(2), |ev| {
        matches!(ev, LinkEvent::Connected { .. })
    })
    .await;

    // Simulate abrupt disconnect and wait until supervisor notices.
    win_node_1.close("simulated drop");
    let _ = timeout(Duration::from_millis(500), win_node_1.wait_idle()).await;
    let _ = timeout(Duration::from_millis(500), r1).await;
    drop(win_node_1);
    wait_link_event(&mut events, Duration::from_secs(2), |ev| {
        matches!(ev, LinkEvent::Disconnected { .. })
    })
    .await;

    let win_node_2 = rebind_perf_node(win_addr, win_id).await;
    let recovery_start = Instant::now();
    let r2 = tokio::spawn({
        let n = win_node_2.clone();
        async move {
            if let Ok(Some(s)) = n.accept().await {
                let _ = s.spawn_responder().await;
            }
        }
    });

    wait_link_event(&mut events, Duration::from_secs(3), |ev| {
        matches!(ev, LinkEvent::Connected { .. })
    })
    .await;

    link.send_datagram(&DatagramFrame::Ping {
        seq: 77,
        sent_at_us: 1,
    })
    .await
    .expect("ping after heal");

    wait_link_event(&mut events, Duration::from_secs(1), |ev| {
        matches!(ev, LinkEvent::Datagram(DatagramFrame::Pong { seq: 77, .. }))
    })
    .await;

    let recovery_ms = recovery_start.elapsed().as_millis() as u64;

    link.shutdown().await;
    win_node_2.close("done");
    mac_node.close("done");
    r2.abort();

    eval_upper(
        "net.self_heal_reconnect_ms",
        recovery_ms,
        "ms",
        budget.target_self_heal_reconnect_ms,
        budget.max_self_heal_reconnect_ms,
        "peer drop -> rebind -> QUIC reconnect + first Pong",
    )
}

async fn run_ping_probes(session: &PeerSession, start_seq: u32, count: u32) -> Vec<u64> {
    let origin = Instant::now();
    let mut samples = Vec::with_capacity(count as usize);

    for offset in 0..count {
        let seq = start_seq + offset;
        let sent_us = origin.elapsed().as_micros() as u32;
        session
            .send_datagram(&DatagramFrame::Ping {
                seq,
                sent_at_us: sent_us,
            })
            .expect("send ping");

        let rtt_us = timeout(Duration::from_millis(500), async {
            loop {
                if let Ok(DatagramFrame::Pong {
                    seq: r_seq,
                    sent_at_us,
                }) = session.recv_datagram().await
                    && r_seq == seq
                {
                    let now_us = origin.elapsed().as_micros() as u32;
                    return u64::from(now_us.wrapping_sub(sent_at_us));
                }
            }
        })
        .await
        .expect("pong timeout");

        samples.push(rtt_us);
    }
    samples.sort_unstable();
    samples
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) * pct) / 100]
}

fn format_us_summary(sorted: &[u64]) -> String {
    format!(
        "p50={}us p95={}us p99={}us max={}us",
        percentile(sorted, 50),
        percentile(sorted, 95),
        percentile(sorted, 99),
        *sorted.last().unwrap_or(&0)
    )
}

fn eval_upper(
    name: &str,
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
        category: GateCategory::TransportM1,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn perf_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        id,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    )
}
