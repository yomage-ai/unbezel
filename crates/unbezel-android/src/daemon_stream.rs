//! Zero-JNI binary client streaming hardware-encoded Annex-B H.264/HEVC video directly from
//! Android's built-in `UnbezelShellDaemon` over its authenticated abstract Unix domain socket.
//!
//! # Wire Protocol (identical on Kotlin `DaemonVideoStreamer` and Rust `DaemonVideoStream`)
//! 1. Client writes one UTF-8 JSON line:
//!    `{"token":"...","op":"stream_video","codec":"h264"|"hevc","width":W,"height":H,"fps":FPS,"bitrate_bps":B}\n`
//! 2. Daemon replies with one UTF-8 JSON line:
//!    `{"ok":true,"codec":"h264"|"hevc","width":AW,"height":AH}\n`
//!    (or `{"ok":false,"error":"..."}\n` on failure)
//! 3. Socket immediately enters full-duplex binary streaming:
//!    - **Daemon -> Rust**: 24-byte LE header + `payload_len` bytes Annex-B NALUs
//!      `[0..4] payload_len: u32 LE`
//!      `[4..8] flags: u32 LE` (`bit 0 = KEYFRAME`, `bit 2 = ORIENTATION_CHANGED`)
//!      `[8..12] width: u32 LE`
//!      `[12..16] height: u32 LE`
//!      `[16..24] pts_us: u64 LE`
//!    - **Rust -> Daemon**:
//!      - `0x01` (1 byte): request immediate IDR keyframe (with SPS/PPS prepended)
//!      - `0x02` + `bitrate_bps: u32 LE` (5 bytes): dynamically update `MediaCodec` bitrate
//!      - `0xFF` (1 byte): clean stream teardown

#![cfg_attr(
    not(any(target_os = "android", target_os = "linux", test)),
    allow(dead_code)
)]

use std::{
    fmt,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use unbezel_platform::{
    EncodedVideoCodec, EncodedVideoFrame, EncodedVideoStreamConfig, EncodedVideoStreamHandle,
    EncodedVideoStreamInfo, PlatformError,
};

/// Binary frame header size in bytes (`len + flags + width + height + pts_us`).
pub(crate) const FRAME_HEADER_LEN: usize = 24;
/// Maximum accepted single encoded access-unit size (4 MiB sanity guard).
const MAX_FRAME_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Maximum handshake JSON reply line length (16 KiB).
const MAX_HANDSHAKE_LINE_BYTES: usize = 16 * 1024;
/// Deadline to finish reading an already-started binary frame header/payload.
const MID_FRAME_READ_DEADLINE: Duration = Duration::from_secs(2);

pub(crate) const FLAG_KEYFRAME: u32 = 1 << 0;
pub(crate) const FLAG_ORIENTATION_CHANGED: u32 = 1 << 2;

pub(crate) const CMD_REQUEST_KEYFRAME: u8 = 0x01;
pub(crate) const CMD_SET_BITRATE: u8 = 0x02;
pub(crate) const CMD_STOP: u8 = 0xFF;

/// Abstracts setting read timeout on the underlying socket so unit tests can run over `TcpStream`
/// on macOS/Windows while Android production runs over abstract `UnixStream`.
pub(crate) trait TimeoutStream {
    fn set_stream_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

#[cfg(unix)]
impl TimeoutStream for std::os::unix::net::UnixStream {
    fn set_stream_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }
}

impl TimeoutStream for std::net::TcpStream {
    fn set_stream_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }
}

/// Active daemon-backed pre-encoded H.264/HEVC video stream handle.
pub(crate) struct DaemonVideoStream<R: Read + TimeoutStream + Send, W: Write + Send> {
    reader: BufReader<R>,
    writer: Arc<Mutex<W>>,
    codec: EncodedVideoCodec,
    width: u32,
    height: u32,
    info: EncodedVideoStreamInfo,
    stopped: AtomicBool,
}

impl<R: Read + TimeoutStream + Send, W: Write + Send> fmt::Debug for DaemonVideoStream<R, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonVideoStream")
            .field("codec", &self.codec)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stopped", &self.stopped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<R: Read + TimeoutStream + Send, W: Write + Send> DaemonVideoStream<R, W> {
    /// Performs the authenticated JSON handshake on an already-connected bidirectional stream
    /// split into `(reader, writer)` and transitions it into raw binary frame mode.
    pub(crate) fn handshake(
        reader: R,
        mut writer: W,
        token: &str,
        config: EncodedVideoStreamConfig,
    ) -> Result<Self, PlatformError> {
        reader
            .set_stream_read_timeout(Some(Duration::from_secs(6)))
            .map_err(|e| PlatformError::Os(format!("set daemon handshake timeout failed: {e}")))?;

        let codec_str = match config.codec {
            EncodedVideoCodec::H264 => "h264",
            EncodedVideoCodec::Hevc => "hevc",
        };
        let req = json!({
            "token": token,
            "op": "stream_video",
            "codec": codec_str,
            "width": config.width,
            "height": config.height,
            "fps": config.fps,
            "bitrate_bps": config.bitrate_bps,
        });
        let mut line = req.to_string();
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|e| PlatformError::Os(format!("write daemon stream handshake failed: {e}")))?;

        let mut buf_reader = BufReader::with_capacity(64 * 1024, reader);
        let reply_line = read_bounded_line(&mut buf_reader, MAX_HANDSHAKE_LINE_BYTES)
            .map_err(|e| PlatformError::Os(format!("read daemon stream handshake failed: {e}")))?;
        let resp: Value = serde_json::from_str(reply_line.trim())
            .map_err(|e| PlatformError::Os(format!("invalid daemon stream handshake json: {e}")))?;

        if !resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("daemon rejected stream_video request");
            return Err(PlatformError::Os(err.to_owned()));
        }

        let negotiated_codec = match resp.get("codec").and_then(Value::as_str).unwrap_or("h264") {
            "hevc" | "h265" => EncodedVideoCodec::Hevc,
            _ => EncodedVideoCodec::H264,
        };
        let width = resp
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&w| w >= 64)
            .unwrap_or(config.width);
        let height = resp
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&h| h >= 64)
            .unwrap_or(config.height);
        let info = EncodedVideoStreamInfo {
            encoder_name: resp
                .get("encoder_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            mirror_backend: resp
                .get("mirror_backend")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            low_latency_active: resp
                .get("low_latency")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            codec_setup_ms: resp
                .get("codec_setup_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            mirror_setup_ms: resp
                .get("mirror_setup_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };

        Ok(Self {
            reader: buf_reader,
            writer: Arc::new(Mutex::new(writer)),
            codec: negotiated_codec,
            width,
            height,
            info,
            stopped: AtomicBool::new(false),
        })
    }

    fn send_cmd(&self, bytes: &[u8]) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(bytes);
            let _ = w.flush();
        }
    }

    fn read_exact_until(&mut self, mut dst: &mut [u8], deadline: Instant) -> io::Result<()> {
        while !dst.is_empty() {
            if self.stopped.load(Ordering::Acquire) {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "stream stopped"));
            }
            match self.reader.read(dst) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "daemon video stream closed",
                    ));
                }
                Ok(n) => {
                    dst = &mut dst[n..];
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "daemon video frame truncated (read timeout mid-frame)",
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl<R: Read + TimeoutStream + Send, W: Write + Send> EncodedVideoStreamHandle
    for DaemonVideoStream<R, W>
{
    fn negotiated_codec(&self) -> EncodedVideoCodec {
        self.codec
    }

    fn negotiated_dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn stream_info(&self) -> Option<EncodedVideoStreamInfo> {
        Some(self.info.clone())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<EncodedVideoFrame>, PlatformError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(PlatformError::Os("daemon video stream stopped".to_owned()));
        }
        let poll_timeout = timeout.max(Duration::from_millis(1));
        self.reader
            .get_ref()
            .set_stream_read_timeout(Some(poll_timeout))
            .map_err(|e| PlatformError::Os(format!("set read timeout failed: {e}")))?;

        let mut hdr = [0u8; FRAME_HEADER_LEN];
        // Read byte 0 with `poll_timeout`: a clean timeout before byte 0 preserves exact framing.
        loop {
            match self.reader.read(&mut hdr[..1]) {
                Ok(0) => {
                    return Err(PlatformError::Os("daemon video stream closed".to_owned()));
                }
                Ok(1) => break,
                Ok(_) => unreachable!(),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(None);
                }
                Err(e) => {
                    return Err(PlatformError::Os(format!(
                        "daemon video header read error: {e}"
                    )));
                }
            }
        }

        // Once byte 0 arrived, finish the header + payload atomically before returning.
        let deadline = Instant::now() + MID_FRAME_READ_DEADLINE;
        self.read_exact_until(&mut hdr[1..], deadline)
            .map_err(|e| PlatformError::Os(format!("daemon video header read failed: {e}")))?;

        let payload_len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let flags = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let width = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let height = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        let pts_us = u64::from_le_bytes([
            hdr[16], hdr[17], hdr[18], hdr[19], hdr[20], hdr[21], hdr[22], hdr[23],
        ]);

        if payload_len > MAX_FRAME_PAYLOAD_BYTES {
            return Err(PlatformError::Os(format!(
                "daemon video payload exceeds limit: {payload_len} bytes"
            )));
        }

        let mut annex_b = vec![0u8; payload_len];
        if payload_len > 0 {
            self.read_exact_until(&mut annex_b, deadline)
                .map_err(|e| PlatformError::Os(format!("daemon video payload read failed: {e}")))?;
        }

        if (flags & FLAG_ORIENTATION_CHANGED) != 0 && (width != self.width || height != self.height)
        {
            return Err(PlatformError::Os("orientation_changed".to_owned()));
        }

        Ok(Some(EncodedVideoFrame {
            codec: self.codec,
            width: if width >= 64 { width } else { self.width },
            height: if height >= 64 { height } else { self.height },
            pts_us,
            is_keyframe: (flags & FLAG_KEYFRAME) != 0,
            annex_b,
        }))
    }

    fn request_keyframe(&self) {
        if !self.stopped.load(Ordering::Acquire) {
            self.send_cmd(&[CMD_REQUEST_KEYFRAME]);
        }
    }

    fn set_bitrate(&self, bitrate_bps: u32) {
        if !self.stopped.load(Ordering::Acquire) {
            let mut cmd = [0u8; 5];
            cmd[0] = CMD_SET_BITRATE;
            cmd[1..5].copy_from_slice(&bitrate_bps.to_le_bytes());
            self.send_cmd(&cmd);
        }
    }

    fn stop(&mut self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.send_cmd(&[CMD_STOP]);
        }
    }
}

impl<R: Read + TimeoutStream + Send, W: Write + Send> Drop for DaemonVideoStream<R, W> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<String> {
    let mut bytes = Vec::with_capacity(128);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF waiting for daemon handshake line",
                ));
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if bytes.len() + take > max_bytes {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "daemon handshake line exceeds limit",
                ));
            }
            bytes.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let avail_len = available.len();
        if bytes.len() + avail_len > max_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "daemon handshake line exceeds limit",
            ));
        }
        bytes.extend_from_slice(available);
        reader.consume(avail_len);
    }
    String::from_utf8(bytes)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("invalid utf8: {e}")))
}

fn parse_loopback_tcp_endpoint(endpoint: &str) -> Option<std::net::SocketAddr> {
    let trimmed = endpoint.trim();
    let host_port = trimmed
        .strip_prefix("tcp://")
        .or_else(|| trimmed.strip_prefix("TCP://"))
        .unwrap_or(trimmed);
    let addr: std::net::SocketAddr = host_port.parse().ok()?;
    if addr.ip().is_loopback() && addr.port() > 0 {
        Some(addr)
    } else {
        None
    }
}

/// Connects directly to Android `UnbezelShellDaemon` with zero JNI overhead per video frame.
///
/// Prefers loopback TCP (`tcp://127.0.0.1:<port>`, which works under strict Android `SELinux`
/// `untrusted_app` -> `shell` isolation) and retains abstract Unix domain socket fallback on
/// Android/Linux for legacy endpoints.
pub(crate) fn connect_abstract_daemon_stream(
    socket_name: &str,
    token: &str,
    config: EncodedVideoStreamConfig,
) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
    if let Some(addr) = parse_loopback_tcp_endpoint(socket_name) {
        let stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3))
            .map_err(|e| PlatformError::Os(format!("connect enhanced daemon {addr} failed: {e}")))?;
        let _ = stream.set_nodelay(true);
        let writer = stream
            .try_clone()
            .map_err(|e| PlatformError::Os(format!("clone daemon stream socket failed: {e}")))?;
        let handle = DaemonVideoStream::handshake(stream, writer, token, config)?;
        return Ok(Box::new(handle));
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        #[cfg(target_os = "android")]
        use std::os::android::net::SocketAddrExt;
        #[cfg(target_os = "linux")]
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixStream};

        let addr = SocketAddr::from_abstract_name(socket_name.as_bytes())
            .map_err(|e| PlatformError::Os(format!("invalid abstract socket name: {e}")))?;
        let stream = UnixStream::connect_addr(&addr)
            .map_err(|e| PlatformError::Os(format!("connect enhanced daemon socket failed: {e}")))?;
        let writer = stream
            .try_clone()
            .map_err(|e| PlatformError::Os(format!("clone daemon stream socket failed: {e}")))?;
        let handle = DaemonVideoStream::handshake(stream, writer, token, config)?;
        Ok(Box::new(handle))
    }

    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        Err(PlatformError::Unsupported(format!(
            "unsupported daemon endpoint `{socket_name}` on this platform"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::*;

    fn write_frame_packet(
        w: &mut impl Write,
        flags: u32,
        width: u32,
        height: u32,
        pts_us: u64,
        payload: &[u8],
    ) {
        let mut hdr = [0u8; FRAME_HEADER_LEN];
        hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[4..8].copy_from_slice(&flags.to_le_bytes());
        hdr[8..12].copy_from_slice(&width.to_le_bytes());
        hdr[12..16].copy_from_slice(&height.to_le_bytes());
        hdr[16..24].copy_from_slice(&pts_us.to_le_bytes());
        w.write_all(&hdr).unwrap();
        w.write_all(payload).unwrap();
        w.flush().unwrap();
    }

    #[test]
    fn daemon_video_stream_handshake_split_frames_and_control_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let req: Value = serde_json::from_str(req_line.trim()).unwrap();
            assert_eq!(req["token"], "secret-token-123456");
            assert_eq!(req["op"], "stream_video");
            assert_eq!(req["codec"], "h264");
            assert_eq!(req["width"], 864);
            assert_eq!(req["height"], 1920);

            let ack = r#"{"ok":true,"codec":"h264","width":864,"height":1920,"encoder_name":"c2.qti.avc.encoder","mirror_backend":"display_manager","low_latency":true,"codec_setup_ms":18,"mirror_setup_ms":11}"#;
            sock.write_all(format!("{ack}\n").as_bytes()).unwrap();
            sock.flush().unwrap();

            // Wait 60 ms before first frame so client experiences a clean idle timeout first.
            thread::sleep(Duration::from_millis(60));

            // Frame 1: split across two writes to verify atomic reassembly without desync!
            let idr = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x00, 0x00, 0x01, 0x65, 0xAA];
            let mut hdr = [0u8; FRAME_HEADER_LEN];
            hdr[0..4].copy_from_slice(&(idr.len() as u32).to_le_bytes());
            hdr[4..8].copy_from_slice(&FLAG_KEYFRAME.to_le_bytes());
            hdr[8..12].copy_from_slice(&864u32.to_le_bytes());
            hdr[12..16].copy_from_slice(&1920u32.to_le_bytes());
            hdr[16..24].copy_from_slice(&123_456u64.to_le_bytes());
            sock.write_all(&hdr[..7]).unwrap();
            sock.flush().unwrap();
            thread::sleep(Duration::from_millis(25));
            sock.write_all(&hdr[7..]).unwrap();
            sock.write_all(&idr[..5]).unwrap();
            sock.flush().unwrap();
            thread::sleep(Duration::from_millis(15));
            sock.write_all(&idr[5..]).unwrap();
            sock.flush().unwrap();

            // Frame 2: P-frame.
            let pframe = [0x00, 0x00, 0x00, 0x01, 0x41, 0xBB, 0xCC];
            write_frame_packet(&mut sock, 0, 864, 1920, 140_122, &pframe);

            // Read control commands sent by client: KEYFRAME (1B), BITRATE (5B), STOP (1B).
            let mut cmds = [0u8; 7];
            reader.read_exact(&mut cmds).unwrap();
            assert_eq!(cmds[0], CMD_REQUEST_KEYFRAME);
            assert_eq!(cmds[1], CMD_SET_BITRATE);
            assert_eq!(
                u32::from_le_bytes([cmds[2], cmds[3], cmds[4], cmds[5]]),
                4_500_000
            );
            assert_eq!(cmds[6], CMD_STOP);
        });

        let stream = TcpStream::connect(addr).unwrap();
        let writer = stream.try_clone().unwrap();
        let mut handle = DaemonVideoStream::handshake(
            stream,
            writer,
            "secret-token-123456",
            EncodedVideoStreamConfig {
                codec: EncodedVideoCodec::H264,
                width: 864,
                height: 1920,
                fps: 60,
                bitrate_bps: 6_000_000,
            },
        )
        .unwrap();
        let info = handle.stream_info().expect("stream_info populated");
        assert_eq!(info.encoder_name, "c2.qti.avc.encoder");
        assert_eq!(info.mirror_backend, "display_manager");
        assert!(info.low_latency_active);
        assert_eq!(info.codec_setup_ms, 18);
        assert_eq!(info.mirror_setup_ms, 11);

        assert_eq!(handle.negotiated_codec(), EncodedVideoCodec::H264);
        assert_eq!(handle.negotiated_dimensions(), (864, 1920));

        // First poll times out cleanly without losing frame boundary.
        assert!(handle.next_frame(Duration::from_millis(15)).unwrap().is_none());

        // Receive split IDR frame cleanly.
        let f1 = loop {
            if let Some(f) = handle.next_frame(Duration::from_millis(20)).unwrap() {
                break f;
            }
        };
        assert!(f1.is_keyframe);
        assert_eq!(f1.width, 864);
        assert_eq!(f1.height, 1920);
        assert_eq!(f1.pts_us, 123_456);
        assert_eq!(
            f1.annex_b,
            vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]
        );

        // Receive P-frame cleanly.
        let f2 = handle
            .next_frame(Duration::from_millis(200))
            .unwrap()
            .expect("expected P-frame");
        assert!(!f2.is_keyframe);
        assert_eq!(f2.pts_us, 140_122);
        assert_eq!(f2.annex_b, vec![0x00, 0x00, 0x00, 0x01, 0x41, 0xBB, 0xCC]);

        // Exercise control channel.
        handle.request_keyframe();
        handle.set_bitrate(4_500_000);
        handle.stop();
        server.join().unwrap();
    }

    #[test]
    fn daemon_video_stream_reports_orientation_change_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            sock.write_all(b"{\"ok\":true,\"codec\":\"h264\",\"width\":720,\"height\":1600}\n")
                .unwrap();
            sock.flush().unwrap();
            write_frame_packet(&mut sock, FLAG_ORIENTATION_CHANGED, 1600, 720, 999, &[]);
        });

        let stream = TcpStream::connect(addr).unwrap();
        let writer = stream.try_clone().unwrap();
        let mut handle = DaemonVideoStream::handshake(
            stream,
            writer,
            "tok-1234567890abcdef",
            EncodedVideoStreamConfig {
                codec: EncodedVideoCodec::H264,
                width: 720,
                height: 1600,
                fps: 60,
                bitrate_bps: 4_000_000,
            },
        )
        .unwrap();

        let err = handle
            .next_frame(Duration::from_millis(200))
            .expect_err("orientation change must return orientation_changed");
        assert!(err.to_string().contains("orientation_changed"), "got {err}");
        server.join().unwrap();
    }
}
