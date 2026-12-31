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
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unbezel_proto::UnbezelLogEntry;
use unbezel_transport::{run_network_doctor, storage};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    crash::{CrashReport, load_recent_crash_reports},
    telemetry::{
        DiagnosticsSnapshot, TraceAnomalySnapshot, TraceAnomalySummary, TraceSample, TraceStatus,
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
        "tun_proxy": d.detected_tun_proxy,
        "udp_bind_ok": d.udp_bind_ok,
        "mdns_ok": d.mdns_daemon_ok,
        "notes": d.notes,
    })
}

/// Produces concise automated latency & networking triage hints from collected bundle data.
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
    }

    for stream in &input.local_diagnostics.usp_streams {
        inspect_stream_hints("本机", stream, &mut hints);
    }

    for peer in &input.peers {
        if let Some(ref raw) = peer.diagnostics_json
            && let Ok(snap) = serde_json::from_str::<DiagnosticsSnapshot>(raw)
        {
            for stream in &snap.usp_streams {
                inspect_stream_hints(&format!("对端({})", peer.peer_id), stream, &mut hints);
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
    hints: &mut Vec<String>,
) {
    if stream.transport == "QUIC" || stream.transport == "Relay" {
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
        hints.push(format!(
            "{side} 发送端启动编码器/镜像耗时 {}ms（MediaCodec {}ms，镜像显示 {}ms）",
            stream.startup.sender_encoder_setup_ms,
            stream.startup.daemon_codec_setup_ms,
            stream.startup.daemon_mirror_setup_ms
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
        hints.push(format!(
            "{side} USP 传输 RTT 偏高：{:.1}ms（p99 {:.1}ms）",
            (stream.latest_rtt_us as f64) / 1000.0,
            (stream.latest_rtt_p99_us as f64) / 1000.0
        ));
    }
    if stream.frames_dropped > 0 {
        hints.push(format!(
            "{side} USP 流累计丢弃不完整帧 {} 帧（FEC 恢复 {} 帧）",
            stream.frames_dropped, stream.fec_recovered
        ));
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

    let summary = json!({
        "schema_version": 1,
        "exported_at_ms": input.exported_at_ms,
        "local_device_id": input.local_diagnostics.local_device_id,
        "os": input.local_diagnostics.os,
        "app_version": input.local_diagnostics.app_version,
        "connected_peers": input.local_diagnostics.connected_peers,
        "net_doctor": input.net_doctor,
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
            "stop_reason": s.stop_reason,
        })).collect::<Vec<_>>(),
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
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "peer".to_owned()
    } else {
        cleaned
    }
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
}
