//! Privacy-safe dual-side network & streaming latency diagnostic bundle exporter (`.zip`).
//!
//! Combines local and connected peer [`DiagnosticsSnapshot`]s (including USP stream startup timing,
//! encoder metadata, 60s rolling history, QUIC RTT, and input counters), bounded `UnbezelLogStore`
//! logs, `NetDoctor` interface/proxy checks, and optional high-frequency latency trace records into
//! a single atomic `.zip` archive via `unbezel_transport::storage::write_atomic`.
//!
//! Privacy invariant: bundles contain strictly Unbezel operational/timing metadata and allowlisted
//! internal logs — NEVER user keystrokes, typed text, clipboard contents, passwords, OTPs, or pixels.

use std::{
    io::{Cursor, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unbezel_proto::UnbezelLogEntry;
use unbezel_transport::{PortMapProtocol, TransportPathKind, run_network_doctor, storage};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    crash::{CrashReport, load_recent_crash_reports},
    telemetry::{
        DiagnosticsSnapshot, P2pAttemptOutcome, P2pDiagnosticsSummary, TraceAnomalySnapshot,
        TraceAnomalySummary, TraceSample, TraceStatus,
    },
};

/// Connected (or queried) remote peer diagnostics payload included in an exported bundle.
#[derive(Debug, Clone, Default)]
pub struct PeerBundleSection {
    pub peer_id: String,
    pub diagnostics_json: Option<String>,
    pub logs: Vec<UnbezelLogEntry>,
    pub error: Option<String>,
}

/// Complete input passed to [`build_diagnostic_zip_bytes`] / [`write_diagnostic_bundle`].
#[derive(Debug, Clone)]
pub struct DiagnosticBundleInput {
    pub exported_at_ms: u64,
    pub local_diagnostics: DiagnosticsSnapshot,
    pub local_logs: Vec<UnbezelLogEntry>,
    pub net_doctor: Option<Value>,
    pub peers: Vec<PeerBundleSection>,
    pub trace_status: TraceStatus,
    pub trace_samples: Vec<TraceSample>,
    pub trace_anomalies: Vec<TraceAnomalySnapshot>,
}

/// Summary returned after atomically writing a diagnostic `.zip` bundle to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticBundleReport {
    pub path: String,
    pub bytes: u64,
    pub local_log_count: usize,
    pub peer_count: usize,
    pub trace_sample_count: usize,
    #[serde(default)]
    pub anomaly_count: usize,
    pub hints: Vec<String>,
}

/// Returns current epoch timestamp in milliseconds.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Generates a readable UTC filename such as `unbezel-diag-20261228-043512Z.zip`.
pub fn default_diag_bundle_filename() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (year, month, day, hour, min, sec) = epoch_secs_to_utc(secs);
    format!("unbezel-diag-{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}Z.zip")
}

/// Default directory under Unbezel's isolated data directory for exported diagnostic archives.
pub fn default_diag_export_dir() -> PathBuf {
    storage::data_dir().join("diagnostics")
}

/// Runs `unbezel_transport::run_network_doctor()` and returns a serializable JSON report.
pub fn collect_net_doctor_json() -> Value {
    let d = run_network_doctor();
    json!({
        "primary_ip": d.local_lan_ipv4.map(|ip| ip.to_string()),
        "all_ips": d.all_lan_ipv4s.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "preferred_global_ipv6": d.preferred_global_ipv6.map(|ip| ip.to_string()),
        "all_ipv6s": d.all_candidate_ipv6s.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "ipv6_global_ready": d.preferred_global_ipv6.is_some(),
        "default_gateway_ipv4": d.default_gateway_ipv4.map(|ip| ip.to_string()),
        "tun_proxy": d.detected_tun_proxy,
        "udp_bind_ok": d.udp_bind_ok,
        "udp_v6_bind_ok": d.udp_v6_bind_ok,
        "mdns_ok": d.mdns_daemon_ok,
        "notes": d.notes,
    })
}

/// Produces concise automated latency & networking triage hints from collected bundle data.
#[allow(clippy::too_many_lines)]
pub fn analyze_bundle_hints(input: &DiagnosticBundleInput) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(ref nd) = input.net_doctor {
        if nd.get("tun_proxy").and_then(Value::as_bool).unwrap_or(false) {
            hints.push(
                "检测到代理虚拟网卡（TUN/VPN），可能拦截或绕行局域网 UDP 直连并增加抖动"
                    .to_owned(),
            );
        }
        if !nd
            .get("udp_bind_ok")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            hints.push("本机 UDP 套接字绑定失败，USP 实时串流将被迫回退".to_owned());
        }
        if !nd
            .get("udp_v6_bind_ok")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            hints.push("本机 IPv6 UDP 套接字绑定失败，跨网 P2P 将无法尝试 IPv6 直连".to_owned());
        }
    }

    inspect_p2p_hints("本机", &input.local_diagnostics.p2p, &mut hints);

    for stream in &input.local_diagnostics.usp_streams {
        inspect_stream_hints(
            "本机",
            stream,
            &input.local_diagnostics.peer_rtt,
            &mut hints,
        );
    }

    for peer in &input.peers {
        if let Some(ref raw) = peer.diagnostics_json
            && let Ok(snap) = serde_json::from_str::<DiagnosticsSnapshot>(raw)
        {
            inspect_p2p_hints(&format!("对端({})", peer.peer_id), &snap.p2p, &mut hints);
            for stream in &snap.usp_streams {
                inspect_stream_hints(
                    &format!("对端({})", peer.peer_id),
                    stream,
                    &snap.peer_rtt,
                    &mut hints,
                );
            }
            if !snap.trace_anomalies.is_empty() {
                let reasons: Vec<&str> = snap
                    .trace_anomalies
                    .iter()
                    .map(|a| a.reason.as_str())
                    .collect();
                hints.push(format!(
                    "对端({}) 黑匣子曾锁定 {} 份卡顿现场（{}），详见 peers/{}_diagnostics.json",
                    peer.peer_id,
                    snap.trace_anomalies.len(),
                    reasons.join("、"),
                    sanitize_filename_component(&peer.peer_id)
                ));
            }
        }
    }

    if !input.trace_anomalies.is_empty() {
        let reasons: Vec<String> = input
            .trace_anomalies
            .iter()
            .map(|a| {
                let tag = if a.manual { "手动" } else { "自动" };
                format!("{}({tag})", a.reason)
            })
            .collect();
        hints.push(format!(
            "本机黑匣子已锁定 {} 份卡顿现场（{}），详见 trace_anomalies/",
            input.trace_anomalies.len(),
            reasons.join("、")
        ));
    }

    if input.local_diagnostics.counters.pointer_rx_max_gap_ms >= 40 {
        hints.push(format!(
            "输入指针接收曾出现 {} ms 最大间隔（建议检查 Wi-Fi 省电或链路抖动）",
            input.local_diagnostics.counters.pointer_rx_max_gap_ms
        ));
    }

    if input.local_diagnostics.counters.ui_stall_events > 0 {
        hints.push(format!(
            "桌面端 UI 主线程检测到 {} 次卡顿（最长 {} ms）",
            input.local_diagnostics.counters.ui_stall_events,
            input.local_diagnostics.counters.ui_max_stall_ms
        ));
    }
    if input.local_diagnostics.counters.hook_stall_events > 0 {
        hints.push(format!(
            "系统输入钩子回调检测到 {} 次超时停滞（最长 {} ms，可能导致系统卸载钩子）",
            input.local_diagnostics.counters.hook_stall_events,
            input.local_diagnostics.counters.hook_max_stall_ms
        ));
    }
    if input.local_diagnostics.counters.edge_glow_reopens > 0 {
        hints.push(format!(
            "边缘预热蓝条窗口发生 {} 次异常重建（疑似 monitor_bounds 失配乒乓闪烁），请查看 local_logs.jsonl 中 subsystem=edge 记录",
            input.local_diagnostics.counters.edge_glow_reopens
        ));
    }
    if input.local_diagnostics.counters.edge_approach_resets >= 3 {
        hints.push(format!(
            "边缘跨屏预热过程中发生 {} 次中断重置（共发起 {} 次），请结合 local_logs.jsonl / trace_frames.jsonl 中 subsystem=edge 的 reason 定位具体抖动原因",
            input.local_diagnostics.counters.edge_approach_resets,
            input.local_diagnostics.counters.edge_approach_starts
        ));
    }

    if hints.is_empty() {
        hints.push("未检测到明显配置异常；如仍体感卡顿请结合 trace_frames.jsonl 分析各段耗时".to_owned());
    }
    hints
}

fn inspect_stream_hints(
    side: &str,
    stream: &crate::telemetry::UspStreamDiagnostics,
    peer_rtts: &[crate::telemetry::PeerRttStats],
    hints: &mut Vec<String>,
) {
    let direct_wan_p2p_quic =
        stream.transport == "QUIC" && is_direct_wan_p2p_peer(&stream.peer_id, peer_rtts);
    if stream.transport == "Relay" || (stream.transport == "QUIC" && !direct_wan_p2p_quic) {
        hints.push(format!(
            "{side} USP 流(sid={}) 当前走 {} 回退通道而非直连 UDP，会增加尾延迟",
            stream.session_id, stream.transport
        ));
    }
    if stream.low_latency_active == Some(false) {
        hints.push(format!(
            "{side} 编码器({}) 未启用低延迟参数（low_latency=false），硬件编码可能存在多帧缓冲",
            stream.encoder_name.as_deref().unwrap_or("unknown")
        ));
    }
    if stream.startup.offer_to_first_frame_ms >= 250 {
        hints.push(format!(
            "{side} 串流冷启动首帧较慢：总计 {}ms（Offer->Accept {}ms，解码器初始化 {}ms，Accept->首帧 {}ms）",
            stream.startup.offer_to_first_frame_ms,
            stream.startup.offer_to_accept_ms,
            stream.startup.receiver_decoder_setup_ms,
            stream.startup.accept_to_first_frame_ms
        ));
    } else if stream.startup.receiver_decoder_setup_ms >= 80 {
        hints.push(format!(
            "{side} 接收端解码器冷初始化较慢：{}ms（未命中缓存或并行预建）",
            stream.startup.receiver_decoder_setup_ms
        ));
    }
    if stream.startup.sender_encoder_setup_ms >= 150 {
        if stream.startup.daemon_codec_setup_ms > 0 || stream.startup.daemon_mirror_setup_ms > 0 {
            hints.push(format!(
                "{side} 发送端启动编码器/镜像耗时 {}ms（MediaCodec {}ms，镜像显示 {}ms）",
                stream.startup.sender_encoder_setup_ms,
                stream.startup.daemon_codec_setup_ms,
                stream.startup.daemon_mirror_setup_ms
            ));
        } else {
            hints.push(format!(
                "{side} 发送端启动编码器/采集耗时 {}ms",
                stream.startup.sender_encoder_setup_ms
            ));
        }
    }
    // External encoders (Android) report the wait for the next frame here, not encoding time.
    let slowest_encode_us = stream
        .history_1s
        .iter()
        .map(|second| second.encode_wait_us)
        .chain([stream.latest_encode_wait_us])
        .max()
        .unwrap_or(0);
    if stream.role == "sender" && stream.encoder_name.is_none() && slowest_encode_us >= 33_000 {
        hints.push(format!(
            "{side} 发送端编码最慢时平均每帧 {:.1}ms（>= 33ms），画面帧率被它限制；运行游戏时多为显卡被占满，可限制游戏帧率或降低游戏画质",
            (slowest_encode_us as f64) / 1000.0
        ));
    }
    if stream.latest_decode_us >= 12_000 {
        hints.push(format!(
            "{side} 视频解码单帧耗时 {:.1}ms（>= 12ms）",
            (stream.latest_decode_us as f64) / 1000.0
        ));
    }
    if stream.latest_frame_prep_us >= 8_000 {
        hints.push(format!(
            "{side} 接收端画面格式转换/上屏准备耗时 {:.1}ms（>= 8ms）",
            (stream.latest_frame_prep_us as f64) / 1000.0
        ));
    }
    if stream.latest_rtt_us >= 20_000 {
        if stream.latest_rtt_p99_us > 0 {
            hints.push(format!(
                "{side} USP 传输 RTT 偏高：{:.1}ms（p99 {:.1}ms）",
                (stream.latest_rtt_us as f64) / 1000.0,
                (stream.latest_rtt_p99_us as f64) / 1000.0
            ));
        } else {
            hints.push(format!(
                "{side} USP 传输 RTT 偏高：{:.1}ms",
                (stream.latest_rtt_us as f64) / 1000.0
            ));
        }
    }
    if stream.frames_dropped > 0 {
        hints.push(format!(
            "{side} USP 流累计丢弃不完整帧 {} 帧（FEC 恢复 {} 帧）",
            stream.frames_dropped, stream.fec_recovered
        ));
    }
}

fn inspect_p2p_hints(side: &str, p2p: &P2pDiagnosticsSummary, hints: &mut Vec<String>) {
    if p2p.failed == 0 || p2p.succeeded > 0 {
        return;
    }
    let last_fail = p2p
        .recent_attempts
        .iter()
        .rev()
        .find(|a| a.outcome == P2pAttemptOutcome::Failed);
    let nat_label = last_fail
        .map(|a| a.local_nat_behavior.label_zh())
        .or_else(|| {
            p2p.latest_nat_profile
                .as_ref()
                .map(|n| n.ipv4_behavior.label_zh())
        })
        .unwrap_or_else(|| "未知".to_owned());
    let has_v6 = last_fail
        .map(|a| a.local_ipv6_available)
        .or_else(|| p2p.latest_nat_profile.as_ref().map(|n| n.ipv6_available))
        .unwrap_or(false);
    let port_map = last_fail
        .and_then(|a| a.local_port_map_protocol)
        .or_else(|| {
            p2p.latest_nat_profile
                .as_ref()
                .and_then(|n| n.port_map_protocol)
        })
        .map_or("无", PortMapProtocol::label);
    let reason = last_fail
        .and_then(|a| a.detail.as_deref())
        .unwrap_or("未知原因");
    hints.push(format!(
        "{side} 跨网 P2P 直连尚未打通（失败 {} 次，NAT={nat_label}，IPv6={}，端口映射={port_map}，最近原因：{reason}）",
        p2p.failed,
        if has_v6 { "可用" } else { "不可用" },
    ));

    if let Some(fail) = last_fail {
        if fail.local_ipv6_available
            && fail.remote_v6_candidates == 0
            && fail.remote_v4_candidates > 0
        {
            hints.push(format!(
                "{side} 具备公网 IPv6，但对端未上报 IPv6 候选（对端网络可能未开启 IPv6）"
            ));
        }
        if fail.local_nat_behavior.is_symmetric()
            && fail.local_port_map_protocol.is_none()
            && !fail.local_ipv6_available
        {
            hints.push(format!(
                "{side} 处于对称 NAT 且无公网 IPv6/网关端口映射（PCP/NAT-PMP/UPnP），建议在路由器开启 IPv6 或 UPnP"
            ));
        }
        if fail.local_nat_behavior.is_symmetric()
            && !fail.peer_supports_symmetric_v2
            && (fail.remote_v4_candidates > 0 || fail.remote_v6_candidates > 0)
        {
            hints.push(format!(
                "{side} 处于对称 NAT，但对端未协商 WAN_P2P_SYMMETRIC_V2 能力，建议升级对端版本"
            ));
        }
        if fail.local_nat_behavior.is_symmetric()
            && fail.peer_supports_symmetric_v2
            && !fail.has_verified_peer_ipv4
            && fail.remote_v4_candidates > 0
        {
            hints.push(format!(
                "{side} 处于对称 NAT，但中继节点未返回对端观测 IP（peer_observed_ip），Phase-2 穿透未启用，建议升级中继服务端"
            ));
        }
    }
}

/// Returns `true` when `peer_id` is connected directly over a public WAN IPv4/IPv6 peer-to-peer
/// path, where USP intentionally rides RFC 9221 unreliable QUIC datagrams over the punched P2P
/// socket (zero relay hops) rather than being a degraded LAN fallback.
fn is_direct_wan_p2p_peer(peer_id: &str, peer_rtts: &[crate::telemetry::PeerRttStats]) -> bool {
    peer_rtts.iter().any(|entry| {
        if entry.peer_id != peer_id {
            return false;
        }
        match entry.path_kind {
            Some(TransportPathKind::DirectWanIpv6 | TransportPathKind::DirectWanIpv4) => true,
            Some(TransportPathKind::DirectLan | TransportPathKind::Relay) => false,
            None => entry
                .remote_addr
                .parse::<SocketAddr>()
                .is_ok_and(|addr| is_public_wan_ip(addr.ip())),
        }
    })
}

fn is_public_wan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !(a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT
                && !(a == 198 && (b == 18 || b == 19)) // RFC 2544 / proxy TUN
        }
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
        }
    }
}

/// Builds the complete diagnostic archive in memory as a deflated `.zip` byte vector,
/// automatically attaching up to 5 recent redacted crash reports from `default_crash_dir()`.
pub fn build_diagnostic_zip_bytes(input: &DiagnosticBundleInput) -> Result<Vec<u8>, String> {
    let crashes = load_recent_crash_reports(5);
    build_diagnostic_zip_bytes_with_crashes(input, &crashes)
}

/// Builds the complete diagnostic archive in memory, embedding the supplied `crashes` under
/// `crashes/` (used by deterministic tests and callers supplying explicit crash fixtures).
#[allow(clippy::too_many_lines)]
pub fn build_diagnostic_zip_bytes_with_crashes(
    input: &DiagnosticBundleInput,
    crashes: &[CrashReport],
) -> Result<Vec<u8>, String> {
    let hints = analyze_bundle_hints(input);
    let peer_summaries: Vec<Value> = input
        .peers
        .iter()
        .map(|p| {
            json!({
                "peer_id": p.peer_id,
                "has_diagnostics": p.diagnostics_json.is_some(),
                "log_count": p.logs.len(),
                "error": p.error,
            })
        })
        .collect();

    let anomaly_summaries: Vec<TraceAnomalySummary> = input
        .trace_anomalies
        .iter()
        .map(TraceAnomalySnapshot::to_summary)
        .collect();

    let peer_paths: Vec<Value> = input
        .local_diagnostics
        .peer_rtt
        .iter()
        .map(|p| {
            json!({
                "peer_id": p.peer_id,
                "path_kind": p.path_kind,
                "remote_addr": p.remote_addr,
                "is_outbound": p.is_outbound,
                "rtt_ms": p.rtt_ms,
                "min_rtt_ms": p.min_rtt_ms,
                "max_rtt_ms": p.max_rtt_ms,
                "supports_symmetric_v2": p.supports_symmetric_v2,
                "relay_peer_observed_ip": p.relay_peer_observed_ip,
                "port_map_protocol": p.port_map_protocol,
            })
        })
        .collect();

    let peer_p2p_diagnostics: Vec<Value> = input
        .peers
        .iter()
        .filter_map(|p| {
            let raw = p.diagnostics_json.as_deref()?;
            let snap = serde_json::from_str::<DiagnosticsSnapshot>(raw).ok()?;
            if snap.p2p.is_empty() {
                return None;
            }
            Some(json!({
                "peer_id": p.peer_id,
                "total_attempts": snap.p2p.total_attempts,
                "succeeded": snap.p2p.succeeded,
                "failed": snap.p2p.failed,
                "rejected": snap.p2p.rejected,
                "expired": snap.p2p.expired,
                "deferred": snap.p2p.deferred,
                "by_strategy": snap.p2p.by_strategy,
                "latest_nat_profile": snap.p2p.latest_nat_profile,
                "last_attempt": snap.p2p.recent_attempts.last(),
            }))
        })
        .collect();

    let summary = json!({
        "schema_version": 1,
        "exported_at_ms": input.exported_at_ms,
        "local_device_id": input.local_diagnostics.local_device_id,
        "os": input.local_diagnostics.os,
        "app_version": input.local_diagnostics.app_version,
        "connected_peers": input.local_diagnostics.connected_peers,
        "net_doctor": input.net_doctor,
        "peer_paths": peer_paths,
        "p2p_diagnostics": input.local_diagnostics.p2p,
        "peer_p2p_diagnostics": peer_p2p_diagnostics,
        "usp_streams_count": input.local_diagnostics.usp_streams.len(),
        "local_usp_streams": input.local_diagnostics.usp_streams.iter().map(|s| json!({
            "role": s.role,
            "peer_id": s.peer_id,
            "session_id": s.session_id,
            "active": s.active,
            "transport": s.transport,
            "codec": s.codec,
            "encoder_name": s.encoder_name,
            "mirror_backend": s.mirror_backend,
            "low_latency_active": s.low_latency_active,
            "resolution": format!("{}x{}", s.width, s.height),
            "startup": s.startup,
            "latest_fps": s.latest_fps,
            "latest_bitrate_kbps": s.latest_bitrate_kbps,
            "latest_rtt_us": s.latest_rtt_us,
            "latest_rtt_p99_us": s.latest_rtt_p99_us,
            "latest_decode_us": s.latest_decode_us,
            "latest_frame_prep_us": s.latest_frame_prep_us,
            "latest_frame_interval_us": s.latest_frame_interval_us,
            "frames_dropped": s.frames_dropped,
            "fec_recovered": s.fec_recovered,
            "rx_bytes": s.rx_bytes,
            "tx_bytes": s.tx_bytes,
            "relayed": s.relayed,
            "loopback": s.loopback,
            "stop_reason": s.stop_reason,
        })).collect::<Vec<_>>(),
        "usp_traffic": {
            "total": input.local_diagnostics.usp_traffic.total,
            "direct_ratio_pct": input.local_diagnostics.usp_traffic.total.direct_ratio_pct(),
            "peers": input.local_diagnostics.usp_traffic.peers,
            "overflow": input.local_diagnostics.usp_traffic.overflow,
        },
        "bulk_traffic": {
            "rx_bytes": input.local_diagnostics.counters.bulk_bytes_rx,
            "tx_bytes": input.local_diagnostics.counters.bulk_bytes_tx,
        },
        "peers": peer_summaries,
        "trace_status": input.trace_status,
        "trace_sample_count": input.trace_samples.len(),
        "trace_anomaly_count": input.trace_anomalies.len(),
        "trace_anomalies": anomaly_summaries,
        "edge_diagnostics": {
            "edge_approach_starts": input.local_diagnostics.counters.edge_approach_starts,
            "edge_approach_resets": input.local_diagnostics.counters.edge_approach_resets,
            "edge_glow_reopens": input.local_diagnostics.counters.edge_glow_reopens,
        },
        "recent_crashes_count": crashes.len(),
        "hints": hints,
    });

    let mut cursor = Cursor::new(Vec::with_capacity(16 * 1024));
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        write_zip_json(&mut zip, opts, "summary.json", &summary)?;
        write_zip_json(
            &mut zip,
            opts,
            "local_diagnostics.json",
            &input.local_diagnostics,
        )?;
        write_zip_jsonl(&mut zip, opts, "local_logs.jsonl", &input.local_logs)?;

        for peer in &input.peers {
            let safe_id = sanitize_filename_component(&peer.peer_id);
            if let Some(ref raw_json) = peer.diagnostics_json {
                let pretty = serde_json::from_str::<Value>(raw_json)
                    .and_then(|v| serde_json::to_string_pretty(&v))
                    .unwrap_or_else(|_| raw_json.clone());
                write_zip_bytes(
                    &mut zip,
                    opts,
                    &format!("peers/{safe_id}_diagnostics.json"),
                    pretty.as_bytes(),
                )?;
            } else if let Some(ref err) = peer.error {
                write_zip_json(
                    &mut zip,
                    opts,
                    &format!("peers/{safe_id}_error.json"),
                    &json!({ "peer_id": peer.peer_id, "error": err }),
                )?;
            }
            if !peer.logs.is_empty() {
                write_zip_jsonl(
                    &mut zip,
                    opts,
                    &format!("peers/{safe_id}_logs.jsonl"),
                    &peer.logs,
                )?;
            }
        }

        if !input.trace_samples.is_empty() {
            write_zip_jsonl(&mut zip, opts, "trace_frames.jsonl", &input.trace_samples)?;
        }

        if !input.trace_anomalies.is_empty() {
            let mut index_entries = Vec::with_capacity(input.trace_anomalies.len());
            for anomaly in &input.trace_anomalies {
                let safe_reason = sanitize_filename_component(&anomaly.reason);
                let file_name =
                    format!("trace_anomalies/anomaly_{}_{safe_reason}.jsonl", anomaly.id);
                write_zip_jsonl(&mut zip, opts, &file_name, &anomaly.samples)?;
                index_entries.push(json!({
                    "id": anomaly.id,
                    "triggered_at_ms": anomaly.triggered_at_ms,
                    "finalized_at_ms": anomaly.finalized_at_ms,
                    "reason": anomaly.reason,
                    "summary": anomaly.summary,
                    "manual": anomaly.manual,
                    "sample_count": anomaly.samples.len(),
                    "file": file_name,
                }));
            }
            write_zip_json(&mut zip, opts, "trace_anomalies/index.json", &index_entries)?;
        }

        for (idx, crash) in crashes.iter().enumerate() {
            write_zip_json(
                &mut zip,
                opts,
                &format!("crashes/crash_{idx}_{}.json", crash.ts_ms),
                crash,
            )?;
        }

        zip.finish()
            .map_err(|e| format!("finalize diagnostic zip failed: {e}"))?;
    }
    Ok(cursor.into_inner())
}

/// Atomically writes a diagnostic `.zip` bundle to `path` using `storage::write_atomic`.
pub fn write_diagnostic_bundle(
    path: &Path,
    input: &DiagnosticBundleInput,
) -> Result<DiagnosticBundleReport, String> {
    let hints = analyze_bundle_hints(input);
    let zip_bytes = build_diagnostic_zip_bytes(input)?;
    storage::write_atomic(path, &zip_bytes)
        .map_err(|e| format!("write diagnostic bundle `{}` failed: {e}", path.display()))?;
    Ok(DiagnosticBundleReport {
        path: path.display().to_string(),
        bytes: zip_bytes.len() as u64,
        local_log_count: input.local_logs.len(),
        peer_count: input.peers.len(),
        trace_sample_count: input.trace_samples.len(),
        anomaly_count: input.trace_anomalies.len(),
        hints,
    })
}

fn write_zip_json<W: Write + std::io::Seek, T: Serialize>(
    zip: &mut ZipWriter<W>,
    opts: SimpleFileOptions,
    name: &str,
    value: &T,
) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|e| format!("serialize {name} failed: {e}"))?;
    write_zip_bytes(zip, opts, name, &bytes)
}

fn write_zip_jsonl<W: Write + std::io::Seek, T: Serialize>(
    zip: &mut ZipWriter<W>,
    opts: SimpleFileOptions,
    name: &str,
    items: &[T],
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(items.len().saturating_mul(96));
    for item in items {
        serde_json::to_writer(&mut buf, item)
            .map_err(|e| format!("serialize {name} line failed: {e}"))?;
        buf.push(b'\n');
    }
    write_zip_bytes(zip, opts, name, &buf)
}

fn write_zip_bytes<W: Write + std::io::Seek>(
    zip: &mut ZipWriter<W>,
    opts: SimpleFileOptions,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    zip.start_file(name, opts)
        .map_err(|e| format!("zip start_file {name} failed: {e}"))?;
    zip.write_all(bytes)
        .map_err(|e| format!("zip write {name} failed: {e}"))
}

fn sanitize_filename_component(raw: &str) -> String {
    let has_non_ascii = !raw.is_ascii();
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if has_non_ascii {
        // Append a deterministic 32-bit FNV-1a digest whenever non-ASCII characters are stripped so
        // distinct CJK/Unicode peer names of identical length (e.g. `"小丁"` vs `"小米"`) never
        // collide on `"__"` inside the exported ZIP archive.
        let hash = fnv1a_32(raw.as_bytes());
        let ascii_prefix: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(32)
            .collect();
        if ascii_prefix.is_empty() {
            format!("peer_{hash:08x}")
        } else {
            format!("{ascii_prefix}_{hash:08x}")
        }
    } else if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "peer".to_owned()
    } else {
        cleaned
    }
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Howard Hinnant's civil-from-days algorithm converting Unix epoch seconds to UTC `(Y, M, D, h, m, s)`.
fn epoch_secs_to_utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400).cast_signed();
    let rem = secs % 86_400;
    let hour = (rem / 3_600) as u32;
    let min = ((rem % 3_600) / 60) as u32;
    let sec = (rem % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if m <= 2 {
        y += 1;
    }
    (y, m, d, hour, min, sec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{TraceEventKind, UspStartupTiming, UspStreamDiagnostics};

    #[test]
    #[allow(clippy::too_many_lines)]
    fn diagnostic_bundle_writes_valid_zip_with_local_peer_trace_and_hints() {
        let mut local_diag = DiagnosticsSnapshot::idle("mac-studio", 1);
        local_diag.usp_streams.push(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "android-pixel".to_owned(),
            session_id: 9,
            active: true,
            transport: "QUIC".to_owned(),
            codec: "H264".to_owned(),
            width: 864,
            height: 1920,
            startup: UspStartupTiming {
                offer_to_accept_ms: 190,
                accept_to_first_frame_ms: 120,
                offer_to_first_frame_ms: 310,
                ..UspStartupTiming::default()
            },
            latest_fps: 42.0,
            latest_rtt_us: 25_000,
            latest_decode_us: 14_000,
            frames_dropped: 2,
            ..UspStreamDiagnostics::default()
        });

        let mut peer_diag = DiagnosticsSnapshot::idle("android-pixel", 1);
        peer_diag.usp_streams.push(UspStreamDiagnostics {
            role: "sender".to_owned(),
            peer_id: "mac-studio".to_owned(),
            session_id: 9,
            active: true,
            transport: "QUIC".to_owned(),
            codec: "H264".to_owned(),
            encoder_name: Some("c2.qti.avc.encoder".to_owned()),
            mirror_backend: Some("display_manager".to_owned()),
            low_latency_active: Some(false),
            startup: UspStartupTiming {
                sender_encoder_setup_ms: 185,
                daemon_codec_setup_ms: 120,
                daemon_mirror_setup_ms: 55,
                ..UspStartupTiming::default()
            },
            ..UspStreamDiagnostics::default()
        });

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_000_000,
            local_diagnostics: local_diag,
            local_logs: vec![UnbezelLogEntry {
                ts_ms: 1_700_000_000_001,
                level: "info".to_owned(),
                subsystem: "usp".to_owned(),
                message: "rx first frame total=310ms".to_owned(),
            }],
            net_doctor: Some(json!({
                "tun_proxy": true,
                "udp_bind_ok": true,
                "mdns_ok": true,
            })),
            peers: vec![PeerBundleSection {
                peer_id: "android/pixel:1".to_owned(),
                diagnostics_json: Some(serde_json::to_string(&peer_diag).unwrap()),
                logs: vec![UnbezelLogEntry {
                    ts_ms: 1_700_000_000_002,
                    level: "warn".to_owned(),
                    subsystem: "android".to_owned(),
                    message: "enhanced input spike".to_owned(),
                }],
                error: None,
            }],
            trace_status: TraceStatus {
                active: false,
                sample_count: 1,
                capacity: 2400,
                ..TraceStatus::default()
            },
            trace_samples: vec![TraceSample {
                ts_ms: 1_700_000_000_003,
                kind: TraceEventKind::VideoRx,
                session_id: 9,
                frame_id: 1,
                stage1_us: 14_000,
                stage2_us: 500,
                interval_us: 23_800,
                rtt_us: 25_000,
                ..TraceSample::default()
            }],
            trace_anomalies: Vec::new(),
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let out_path = tmp.path().join("diag-test.zip");
        let report = write_diagnostic_bundle(&out_path, &input).expect("write bundle");
        assert!(report.bytes > 100);
        assert_eq!(report.local_log_count, 1);
        assert_eq!(report.peer_count, 1);
        assert_eq!(report.trace_sample_count, 1);
        assert!(report.hints.iter().any(|h| h.contains("代理虚拟网卡")));
        assert!(report.hints.iter().any(|h| h.contains("low_latency=false")));
        assert!(report.hints.iter().any(|h| h.contains("冷启动首帧较慢")));

        let file = std::fs::File::open(&out_path).expect("open zip");
        let mut archive = zip::ZipArchive::new(file).expect("read zip");
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert!(names.contains(&"summary.json".to_owned()));
        assert!(names.contains(&"local_diagnostics.json".to_owned()));
        assert!(names.contains(&"local_logs.jsonl".to_owned()));
        assert!(names.contains(&"peers/android_pixel_1_diagnostics.json".to_owned()));
        assert!(names.contains(&"peers/android_pixel_1_logs.jsonl".to_owned()));
        assert!(names.contains(&"trace_frames.jsonl".to_owned()));

        let crash_fixture = crate::crash::build_crash_report(
            "unbezel-app",
            "main",
            Some("src/main.rs:1:1".to_owned()),
            "panic with Bearer secret-tok",
            "bt",
            Vec::new(),
        );
        let zip_with_crash =
            build_diagnostic_zip_bytes_with_crashes(&input, &[crash_fixture]).expect("zip crash");
        let mut crash_archive =
            zip::ZipArchive::new(Cursor::new(zip_with_crash)).expect("open crash zip");
        let crash_names: Vec<String> = (0..crash_archive.len())
            .map(|i| {
                crash_archive
                    .by_index(i)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned()
            })
            .collect();
        assert!(
            crash_names
                .iter()
                .any(|n| n.starts_with("crashes/crash_0_"))
        );
    }

    #[test]
    fn diagnostic_bundle_emits_edge_flicker_and_glow_reopen_hints_and_summary() {
        let mut local_diag = DiagnosticsSnapshot::idle("mac-edge", 1);
        local_diag.counters.edge_approach_starts = 5;
        local_diag.counters.edge_approach_resets = 4;
        local_diag.counters.edge_glow_reopens = 3;

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_100_000,
            local_diagnostics: local_diag,
            local_logs: Vec::new(),
            net_doctor: None,
            peers: Vec::new(),
            trace_status: TraceStatus::default(),
            trace_samples: Vec::new(),
            trace_anomalies: Vec::new(),
        };

        let hints = analyze_bundle_hints(&input);
        assert!(
            hints.iter().any(|h| h.contains("边缘预热蓝条窗口发生 3 次异常重建")),
            "expected glow reopen hint: {hints:?}"
        );
        assert!(
            hints.iter().any(|h| h.contains("边缘跨屏预热过程中发生 4 次中断重置")),
            "expected edge reset burst hint: {hints:?}"
        );

        let bytes = build_diagnostic_zip_bytes_with_crashes(&input, &[]).expect("zip bytes");
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("open zip");
        let mut summary_raw = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("summary.json").expect("summary.json"),
            &mut summary_raw,
        )
        .expect("read summary");
        let summary: Value = serde_json::from_str(&summary_raw).expect("parse summary");
        assert_eq!(summary["edge_diagnostics"]["edge_approach_starts"], 5);
        assert_eq!(summary["edge_diagnostics"]["edge_approach_resets"], 4);
        assert_eq!(summary["edge_diagnostics"]["edge_glow_reopens"], 3);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn diagnostic_bundle_exports_trace_anomalies_index_jsonl_and_dual_side_hints() {
        use crate::telemetry::{TraceAnomalySnapshot, TraceAnomalySummary};

        let local_diag = DiagnosticsSnapshot::idle("mac-local", 1);
        let mut peer_diag = DiagnosticsSnapshot::idle("win-remote", 1);
        peer_diag.trace_anomalies.push(TraceAnomalySummary {
            id: 3,
            triggered_at_ms: 1_700_000_200_000,
            finalized_at_ms: 1_700_000_205_000,
            reason: "tx_congestion_drop".to_owned(),
            summary: "cc dropped >50%".to_owned(),
            manual: false,
            sample_count: 88,
        });

        let sample = TraceSample {
            ts_ms: 1_700_000_200_100,
            kind: TraceEventKind::VideoRx,
            session_id: 5,
            peer_id: Some("win-remote".to_owned()),
            frame_id: 42,
            stage1_us: 4_500,
            stage2_us: 800,
            interval_us: 185_000,
            rtt_us: 14_000,
            ..TraceSample::default()
        };

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_210_000,
            local_diagnostics: local_diag,
            local_logs: Vec::new(),
            net_doctor: None,
            peers: vec![PeerBundleSection {
                peer_id: "win-remote".to_owned(),
                diagnostics_json: Some(serde_json::to_string(&peer_diag).unwrap()),
                logs: Vec::new(),
                error: None,
            }],
            trace_status: TraceStatus {
                always_on: true,
                anomaly_count: 2,
                sample_count: 1,
                ..TraceStatus::default()
            },
            trace_samples: vec![sample.clone()],
            trace_anomalies: vec![
                TraceAnomalySnapshot {
                    id: 1,
                    triggered_at_ms: 1_700_000_200_100,
                    finalized_at_ms: 1_700_000_205_100,
                    reason: "rx_frame_stall".to_owned(),
                    summary: "gap=185ms".to_owned(),
                    manual: false,
                    sample_count: 1,
                    samples: vec![sample.clone()],
                },
                TraceAnomalySnapshot {
                    id: 2,
                    triggered_at_ms: 1_700_000_208_000,
                    finalized_at_ms: 1_700_000_210_000,
                    reason: "scroll/jank:test".to_owned(),
                    summary: "manual mark".to_owned(),
                    manual: true,
                    sample_count: 1,
                    samples: vec![sample],
                },
            ],
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let out_path = tmp.path().join("diag-anomalies.zip");
        let report = write_diagnostic_bundle(&out_path, &input).expect("write bundle");
        assert_eq!(report.anomaly_count, 2);
        assert!(
            report
                .hints
                .iter()
                .any(|h| h.contains("本机黑匣子已锁定 2 份卡顿现场")
                    && h.contains("rx_frame_stall(自动)")),
            "expected local anomaly hint: {:?}",
            report.hints
        );
        assert!(
            report
                .hints
                .iter()
                .any(|h| h.contains("对端(win-remote) 黑匣子曾锁定 1 份卡顿现场")
                    && h.contains("tx_congestion_drop")),
            "expected remote peer anomaly hint: {:?}",
            report.hints
        );

        let file = std::fs::File::open(&out_path).expect("open zip");
        let mut archive = zip::ZipArchive::new(file).expect("read zip");
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert!(names.contains(&"trace_anomalies/index.json".to_owned()));
        assert!(names.contains(&"trace_anomalies/anomaly_1_rx_frame_stall.jsonl".to_owned()));
        assert!(names.contains(&"trace_anomalies/anomaly_2_scroll_jank_test.jsonl".to_owned()));

        let mut summary_raw = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("summary.json").expect("summary.json"),
            &mut summary_raw,
        )
        .expect("read summary");
        let summary: Value = serde_json::from_str(&summary_raw).expect("parse summary");
        assert_eq!(summary["trace_anomaly_count"], 2);
        assert_eq!(summary["trace_anomalies"].as_array().unwrap().len(), 2);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn non_ascii_peer_names_do_not_collide_and_wan_p2p_quic_and_desktop_hints_are_accurate() {
        use crate::telemetry::PeerRttStats;

        let mut local_diag = DiagnosticsSnapshot::idle("qianding", 1);
        local_diag.peer_rtt.push(PeerRttStats {
            peer_id: "小丁".to_owned(),
            remote_addr: "218.80.67.166:57036".to_owned(),
            is_outbound: true,
            rtt_ms: 11.1,
            min_rtt_ms: 9.6,
            max_rtt_ms: 20.0,
            samples: 100,
            ..PeerRttStats::default()
        });
        local_diag.peer_rtt.push(PeerRttStats {
            peer_id: "小米".to_owned(),
            remote_addr: "192.168.1.42:54466".to_owned(),
            is_outbound: true,
            rtt_ms: 4.2,
            min_rtt_ms: 3.1,
            max_rtt_ms: 8.0,
            samples: 50,
            ..PeerRttStats::default()
        });
        // DirectWan P2P QUIC stream -> should NOT trigger degraded fallback hint.
        local_diag.usp_streams.push(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "小丁".to_owned(),
            session_id: 101,
            active: true,
            transport: "QUIC".to_owned(),
            codec: "H264".to_owned(),
            width: 2560,
            height: 1654,
            ..UspStreamDiagnostics::default()
        });
        // LAN private IP QUIC fallback -> SHOULD still warn.
        local_diag.usp_streams.push(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "小米".to_owned(),
            session_id: 102,
            active: true,
            transport: "QUIC".to_owned(),
            codec: "H264".to_owned(),
            width: 1920,
            height: 1080,
            ..UspStreamDiagnostics::default()
        });

        // Desktop macOS sender with 380 ms cold start & rtt_p99_us == 0 (legacy/QUIC).
        let mut peer_a_diag = DiagnosticsSnapshot::idle("小丁", 1);
        peer_a_diag.peer_rtt.push(PeerRttStats {
            peer_id: "qianding".to_owned(),
            remote_addr: "114.94.161.9:56293".to_owned(),
            is_outbound: false,
            rtt_ms: 12.0,
            min_rtt_ms: 10.0,
            max_rtt_ms: 21.0,
            samples: 80,
            ..PeerRttStats::default()
        });
        peer_a_diag.usp_streams.push(UspStreamDiagnostics {
            role: "sender".to_owned(),
            peer_id: "qianding".to_owned(),
            session_id: 101,
            transport: "QUIC".to_owned(),
            codec: "H264".to_owned(),
            latest_rtt_us: 21_200,
            latest_rtt_p99_us: 0,
            startup: UspStartupTiming {
                sender_encoder_setup_ms: 380,
                daemon_codec_setup_ms: 0,
                daemon_mirror_setup_ms: 0,
                ..UspStartupTiming::default()
            },
            ..UspStreamDiagnostics::default()
        });
        let peer_b_diag = DiagnosticsSnapshot::idle("小米", 1);

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_300_000,
            local_diagnostics: local_diag,
            local_logs: Vec::new(),
            net_doctor: None,
            peers: vec![
                PeerBundleSection {
                    peer_id: "小丁".to_owned(),
                    diagnostics_json: Some(serde_json::to_string(&peer_a_diag).unwrap()),
                    logs: vec![UnbezelLogEntry {
                        ts_ms: 1,
                        level: "info".to_owned(),
                        subsystem: "usp".to_owned(),
                        message: "peer a".to_owned(),
                    }],
                    error: None,
                },
                PeerBundleSection {
                    peer_id: "小米".to_owned(),
                    diagnostics_json: Some(serde_json::to_string(&peer_b_diag).unwrap()),
                    logs: vec![UnbezelLogEntry {
                        ts_ms: 2,
                        level: "info".to_owned(),
                        subsystem: "usp".to_owned(),
                        message: "peer b".to_owned(),
                    }],
                    error: None,
                },
            ],
            trace_status: TraceStatus::default(),
            trace_samples: Vec::new(),
            trace_anomalies: Vec::new(),
        };

        let hints = analyze_bundle_hints(&input);
        assert!(
            !hints
                .iter()
                .any(|h| h.contains("sid=101") && h.contains("QUIC 回退")),
            "direct WAN P2P QUIC stream must not emit degraded fallback hint: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| h.contains("sid=102") && h.contains("QUIC 回退")),
            "LAN QUIC fallback stream must still warn: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| h.contains("启动编码器/采集耗时 380ms"))
                && !hints.iter().any(|h| h.contains("MediaCodec 0ms")),
            "desktop sender cold start must not use Android MediaCodec wording: {hints:?}"
        );
        assert!(
            hints.iter().any(|h| h.contains("RTT 偏高：21.2ms"))
                && !hints.iter().any(|h| h.contains("p99 0.0ms")),
            "zero rtt_p99_us must not render misleading p99 0.0ms: {hints:?}"
        );

        let zip_bytes = build_diagnostic_zip_bytes_with_crashes(&input, &[]).expect("zip bytes");
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).expect("open zip");
        let peer_diag_files: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .filter(|n| n.starts_with("peers/") && n.ends_with("_diagnostics.json"))
            .collect();
        assert_eq!(
            peer_diag_files.len(),
            2,
            "two distinct CJK peers of equal length must produce distinct ZIP entries: {peer_diag_files:?}"
        );
        assert_ne!(peer_diag_files[0], peer_diag_files[1]);
    }

    #[test]
    fn slow_sender_encoding_is_reported_even_after_it_recovered() {
        let mut stream = UspStreamDiagnostics {
            role: "sender".to_owned(),
            transport: "UDP".to_owned(),
            latest_encode_wait_us: 9_000,
            history_1s: [8_000, 370_000, 9_000]
                .map(|encode_wait_us| crate::telemetry::UspSecondSample {
                    encode_wait_us,
                    ..Default::default()
                })
                .to_vec(),
            ..UspStreamDiagnostics::default()
        };
        let hints = |stream: &UspStreamDiagnostics| {
            let mut hints = Vec::new();
            inspect_stream_hints("对端", stream, &[], &mut hints);
            hints
        };
        assert!(
            hints(&stream)
                .iter()
                .any(|h| h.contains("发送端编码最慢时平均每帧 370.0ms"))
        );

        // An external encoder reports how long it waited for a frame: an idle screen, not load.
        stream.encoder_name = Some("c2.qti.avc.encoder".to_owned());
        assert!(hints(&stream).is_empty());
    }

    #[test]
    fn diagnostic_bundle_summary_includes_usp_and_bulk_traffic_totals() {
        use std::io::Read as _;
        use crate::telemetry::{PeerUspTrafficStats, UspTrafficBucket, UspTrafficSummary};

        let mut local_diag = DiagnosticsSnapshot::idle("mac-local", 1);
        local_diag.counters.bulk_bytes_rx = 53_890;
        local_diag.counters.bulk_bytes_tx = 5_908_590;
        local_diag.usp_streams.push(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "qianding".to_owned(),
            session_id: 77,
            active: true,
            transport: "QUIC".to_owned(),
            rx_bytes: 18_400_000,
            tx_bytes: 320_000,
            relayed: false,
            ..UspStreamDiagnostics::default()
        });
        local_diag.usp_traffic = UspTrafficSummary {
            total: UspTrafficBucket {
                rx_bytes: 180_000_000,
                tx_bytes: 20_000_000,
                direct_bytes: 160_000_000,
                relay_bytes: 40_000_000,
                sessions: 5,
            },
            peers: vec![PeerUspTrafficStats {
                peer_id: "qianding".to_owned(),
                totals: UspTrafficBucket {
                    rx_bytes: 180_000_000,
                    tx_bytes: 20_000_000,
                    direct_bytes: 160_000_000,
                    relay_bytes: 40_000_000,
                    sessions: 5,
                },
            }],
            ..UspTrafficSummary::default()
        };

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_000_000,
            local_diagnostics: local_diag,
            local_logs: Vec::new(),
            net_doctor: None,
            peers: Vec::new(),
            trace_status: TraceStatus::default(),
            trace_samples: Vec::new(),
            trace_anomalies: Vec::new(),
        };
        let zip_bytes = build_diagnostic_zip_bytes_with_crashes(&input, &[]).expect("zip");
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).expect("open zip");
        let mut summary_raw = String::new();
        archive
            .by_name("summary.json")
            .expect("summary.json")
            .read_to_string(&mut summary_raw)
            .expect("read summary");
        let summary: Value = serde_json::from_str(&summary_raw).expect("parse summary");
        assert_eq!(summary["local_usp_streams"][0]["rx_bytes"], 18_400_000);
        assert_eq!(summary["local_usp_streams"][0]["tx_bytes"], 320_000);
        assert_eq!(summary["local_usp_streams"][0]["relayed"], false);
        assert_eq!(summary["usp_traffic"]["total"]["direct_bytes"], 160_000_000);
        assert_eq!(summary["usp_traffic"]["total"]["relay_bytes"], 40_000_000);
        assert!((summary["usp_traffic"]["direct_ratio_pct"].as_f64().unwrap() - 80.0).abs() < 0.01);
        assert_eq!(summary["bulk_traffic"]["tx_bytes"], 5_908_590);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn diagnostic_bundle_records_dual_side_p2p_ipv6_nat_summary_and_triage_hints() {
        use crate::telemetry::{
            NatProfileSnapshot, P2pAttemptOutcome, P2pAttemptRecord, P2pDiagnosticsSummary,
            PeerRttStats,
        };
        use std::io::Read as _;
        use unbezel_transport::{CandidateOrigin, NatMappingBehavior, PortMapProtocol};

        let mut local_diag = DiagnosticsSnapshot::idle("mac-home", 1);
        local_diag.peer_rtt.push(PeerRttStats {
            peer_id: "win-office".to_owned(),
            remote_addr: "203.0.113.10:44782".to_owned(),
            is_outbound: true,
            rtt_ms: 28.5,
            min_rtt_ms: 25.0,
            max_rtt_ms: 42.0,
            samples: 12,
            path_kind: Some(TransportPathKind::Relay),
            supports_symmetric_v2: true,
            relay_peer_observed_ip: Some("198.51.100.7".to_owned()),
            port_map_protocol: None,
        });
        local_diag.p2p = P2pDiagnosticsSummary {
            total_attempts: 2,
            succeeded: 0,
            failed: 2,
            latest_nat_profile: Some(NatProfileSnapshot {
                observed_at_ms: 1_700_000_500_000,
                ipv4_behavior: NatMappingBehavior::EndpointIndependent,
                ipv6_available: true,
                port_mapped: true,
                port_map_protocol: Some(PortMapProtocol::UpnpIgd),
                bypassed_tun: false,
                primary_stun_rtt_ms: Some(14),
            }),
            recent_attempts: vec![P2pAttemptRecord {
                ts_ms: 1_700_000_500_000,
                peer_id: "win-office".to_owned(),
                role: "initiator".to_owned(),
                attempt_id: 2,
                outcome: P2pAttemptOutcome::Failed,
                duration_ms: 4_012,
                local_nat_behavior: NatMappingBehavior::EndpointIndependent,
                local_ipv6_available: true,
                local_port_map_protocol: Some(PortMapProtocol::UpnpIgd),
                primary_stun_rtt_ms: Some(14),
                local_v6_candidates: 2,
                local_v4_candidates: 2,
                remote_v6_candidates: 0,
                remote_v4_candidates: 2,
                local_candidate_origins: vec![
                    CandidateOrigin::HostIpv6,
                    CandidateOrigin::PortMappedIpv4,
                ],
                peer_supports_symmetric_v2: true,
                has_verified_peer_ipv4: true,
                has_symmetric_v2_secret: true,
                symmetric_v2_eligible: false,
                detail: Some("dual-stack P2P UDP hole-punching timed out".to_owned()),
                ..P2pAttemptRecord::default()
            }],
            ..P2pDiagnosticsSummary::default()
        };

        let mut peer_diag = DiagnosticsSnapshot::idle("win-office", 1);
        peer_diag.p2p = P2pDiagnosticsSummary {
            total_attempts: 2,
            succeeded: 0,
            failed: 2,
            latest_nat_profile: Some(NatProfileSnapshot {
                observed_at_ms: 1_700_000_500_100,
                ipv4_behavior: NatMappingBehavior::RandomSymmetric,
                ipv6_available: false,
                port_mapped: false,
                port_map_protocol: None,
                bypassed_tun: true,
                primary_stun_rtt_ms: Some(22),
            }),
            recent_attempts: vec![P2pAttemptRecord {
                ts_ms: 1_700_000_500_100,
                peer_id: "mac-home".to_owned(),
                role: "responder".to_owned(),
                attempt_id: 2,
                outcome: P2pAttemptOutcome::Failed,
                duration_ms: 4_050,
                local_nat_behavior: NatMappingBehavior::RandomSymmetric,
                local_ipv6_available: false,
                local_bypassed_tun: true,
                local_v6_candidates: 0,
                local_v4_candidates: 2,
                remote_v6_candidates: 2,
                remote_v4_candidates: 2,
                peer_supports_symmetric_v2: true,
                has_verified_peer_ipv4: false,
                has_symmetric_v2_secret: true,
                symmetric_v2_eligible: false,
                detail: Some("P2P UDP hole-punching timed out".to_owned()),
                ..P2pAttemptRecord::default()
            }],
            ..P2pDiagnosticsSummary::default()
        };

        let input = DiagnosticBundleInput {
            exported_at_ms: 1_700_000_510_000,
            local_diagnostics: local_diag,
            local_logs: Vec::new(),
            net_doctor: Some(json!({
                "primary_ip": "192.168.1.20",
                "all_ips": ["192.168.1.20"],
                "preferred_global_ipv6": "2409:8a00::1234",
                "all_ipv6s": ["2409:8a00::1234"],
                "ipv6_global_ready": true,
                "default_gateway_ipv4": "192.168.1.1",
                "tun_proxy": false,
                "udp_bind_ok": true,
                "udp_v6_bind_ok": false,
                "mdns_ok": true,
                "notes": [],
            })),
            peers: vec![PeerBundleSection {
                peer_id: "win-office".to_owned(),
                diagnostics_json: Some(serde_json::to_string(&peer_diag).unwrap()),
                logs: Vec::new(),
                error: None,
            }],
            trace_status: TraceStatus::default(),
            trace_samples: Vec::new(),
            trace_anomalies: Vec::new(),
        };

        let hints = analyze_bundle_hints(&input);
        assert!(
            hints.iter().any(|h| h.contains("IPv6 UDP 套接字绑定失败")),
            "expected IPv6 UDP bind hint: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| h.contains("本机 具备公网 IPv6，但对端未上报 IPv6 候选")),
            "expected asymmetric IPv6 availability hint: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| h.contains("对端(win-office) 处于对称 NAT 且无公网 IPv6/网关端口映射")),
            "expected remote symmetric NAT hint: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| h.contains("对端(win-office) 处于对称 NAT，但中继节点未返回对端观测 IP")),
            "expected missing peer_observed_ip hint: {hints:?}"
        );

        let zip_bytes = build_diagnostic_zip_bytes_with_crashes(&input, &[]).expect("zip");
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).expect("open zip");
        let mut summary_raw = String::new();
        archive
            .by_name("summary.json")
            .expect("summary.json")
            .read_to_string(&mut summary_raw)
            .expect("read summary");
        let summary: Value = serde_json::from_str(&summary_raw).expect("parse summary");
        assert_eq!(summary["net_doctor"]["ipv6_global_ready"], true);
        assert_eq!(summary["net_doctor"]["default_gateway_ipv4"], "192.168.1.1");
        assert_eq!(summary["peer_paths"][0]["path_kind"], "relay");
        assert_eq!(summary["peer_paths"][0]["supports_symmetric_v2"], true);
        assert_eq!(
            summary["peer_paths"][0]["relay_peer_observed_ip"],
            "198.51.100.7"
        );
        assert_eq!(summary["p2p_diagnostics"]["failed"], 2);
        assert_eq!(
            summary["p2p_diagnostics"]["latest_nat_profile"]["port_map_protocol"],
            "upnp_igd"
        );
        assert_eq!(summary["peer_p2p_diagnostics"][0]["peer_id"], "win-office");
        assert_eq!(
            summary["peer_p2p_diagnostics"][0]["latest_nat_profile"]["ipv4_behavior"]["kind"],
            "random_symmetric"
        );
        assert_eq!(
            summary["peer_p2p_diagnostics"][0]["last_attempt"]["has_verified_peer_ipv4"],
            false
        );

        // Also verify live collect_net_doctor_json includes the new IPv6 & gateway keys.
        let live_nd = collect_net_doctor_json();
        assert!(live_nd.get("ipv6_global_ready").is_some());
        assert!(live_nd.get("all_ipv6s").is_some());
        assert!(live_nd.get("udp_v6_bind_ok").is_some());
        assert!(live_nd.get("default_gateway_ipv4").is_some());
    }
}
