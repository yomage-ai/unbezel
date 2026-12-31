//! Capture #2 is the final update. The compositor returns only timeouts afterwards.
use std::sync::Mutex;

use super::*;
use unbezel_stream_proto::{PacketFlags, decode_header};
use unbezel_stream_transport::{PacketBuf, PacketPool, ReceivedPacket, TelemetrySnapshot};

#[derive(Debug)]
struct StaticDesktop {
    tick: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl VideoCaptureSource for StaticDesktop {
    fn start(&mut self) -> HwResult<()> {
        Ok(())
    }
    fn stop(&mut self) -> HwResult<()> {
        Ok(())
    }
    fn is_running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }
    fn next_frame(&mut self, _: Duration) -> HwResult<CapturedFrame> {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
        if tick >= 3 {
            self.stop.store(tick > 3, Ordering::Relaxed);
            return Err(HwError::Timeout("static desktop".into()));
        }
        let pixels = [100 * tick as u8, 2, 3, 255].repeat(64 * 64);
        Ok(CapturedFrame {
            frame_id: tick as u64,
            capture_ts_us: tick as u64,
            width: 64,
            height: 64,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: vec![],
            move_rects: vec![],
            surface: Arc::new(CpuFrameSurface::from_bgra(64, 64, pixels)?),
            is_idle: false,
        })
    }
}

#[derive(Debug)]
struct InterruptedLink {
    tick: Arc<AtomicUsize>,
    fail: bool,
    pool: PacketPool,
    packets: Mutex<Vec<(usize, u32, bool)>>,
}

impl MediaDatagramTransport for InterruptedLink {
    fn kind(&self) -> TransportKind {
        TransportKind::EncryptedRelay
    }
    fn pool(&self) -> &PacketPool {
        &self.pool
    }
    fn max_datagram_payload(&self) -> usize {
        1400
    }
    fn active_mtu(&self) -> usize {
        1452
    }
    fn tx_queue_len(&self) -> usize {
        if !self.fail && self.tick.load(Ordering::Relaxed) == 2 {
            250
        } else {
            0
        }
    }
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        let tick = self.tick.load(Ordering::Relaxed);
        if self.fail && tick == 2 {
            return Err(TransportError::QuicDatagram("interrupted".into()));
        }
        let header = decode_header(packet.as_slice()).unwrap();
        self.packets.lock().unwrap().push((
            tick,
            header.capture_ts_us,
            header.flags.contains(PacketFlags::KEYFRAME),
        ));
        Ok(())
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        Ok(None)
    }
    fn recv_packet_timeout(&self, _: Duration) -> Result<Option<ReceivedPacket>, TransportError> {
        Ok(None)
    }
    fn try_recv_batch(
        &self,
        _: &mut Vec<ReceivedPacket>,
        _: usize,
    ) -> Result<usize, TransportError> {
        Ok(0)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        TelemetrySnapshot::default()
    }
    fn shutdown(&self) {}
}

fn static_after_interruption(fail: bool) {
    let stop = Arc::new(AtomicBool::new(false));
    let capture = StaticDesktop {
        tick: Arc::default(),
        stop: stop.clone(),
    };
    let link = Arc::new(InterruptedLink {
        tick: capture.tick.clone(),
        fail,
        pool: PacketPool::new(8, 1500),
        packets: Mutex::default(),
    });
    let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.max_fec_parity_m = 0;
    let sender = UspSender::with_transport(cfg, link.clone(), None, None).unwrap();
    run_sender_loop(
        64,
        64,
        0,
        240,
        Box::new(capture),
        None,
        None,
        sender,
        &stop,
        None,
        None,
        Some(&|err| panic!("{err}")),
    );
    assert_eq!(*link.packets.lock().unwrap(), [(1, 1, true), (3, 2, fail)]);
}

#[test]
fn timeout_retries_a_deferred_update() {
    static_after_interruption(false);
}

#[test]
fn timeout_replays_the_failed_capture_as_a_keyframe() {
    static_after_interruption(true);
}

// The first request gets only an old queued P-frame. No IDR is produced
// until the sender requests one again after the cooldown.
#[derive(Debug)]
struct DelayedIdr {
    tick: Arc<AtomicUsize>,
    requests: AtomicUsize,
    sent_idr: bool,
    stop: Arc<AtomicBool>,
}

impl EncodedVideoStreamHandle for DelayedIdr {
    fn negotiated_codec(&self) -> EncodedVideoCodec {
        EncodedVideoCodec::H264
    }
    fn negotiated_dimensions(&self) -> (u32, u32) {
        (64, 64)
    }
    fn next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<unbezel_platform::EncodedVideoFrame>, unbezel_platform::PlatformError> {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
        let requests = self.requests.load(Ordering::Relaxed);
        if tick == 1 {
            assert_eq!(requests, 1);
        } else if requests < 2 {
            assert!(tick < 20, "keyframe request was never retried");
            std::thread::sleep(timeout);
            return Ok(None);
        } else if self.sent_idr {
            assert_eq!(requests, 2, "unexpected request after IDR");
            self.stop.store(true, Ordering::Relaxed);
            return Ok(None);
        } else {
            self.sent_idr = true;
        }
        Ok(Some(unbezel_platform::EncodedVideoFrame {
            codec: EncodedVideoCodec::H264,
            width: 64,
            height: 64,
            pts_us: tick as u64,
            is_keyframe: tick > 1,
            annex_b: vec![0, 0, 0, 1, if tick > 1 { 0x65 } else { 0x41 }, 1],
        }))
    }
    fn request_keyframe(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }
    fn set_bitrate(&self, _: u32) {}
    fn stop(&mut self) {}
}

#[test]
fn external_encoder_gets_another_request_until_idr_arrives() {
    let stop = Arc::new(AtomicBool::new(false));
    let handle = DelayedIdr {
        tick: Arc::default(),
        requests: AtomicUsize::new(0),
        sent_idr: false,
        stop: stop.clone(),
    };
    let link = Arc::new(InterruptedLink {
        tick: handle.tick.clone(),
        fail: false,
        pool: PacketPool::new(8, 1500),
        packets: Mutex::default(),
    });
    let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
    cfg.external_video_encoder = true;
    cfg.max_fec_parity_m = 0;
    let sender = UspSender::with_transport(cfg, link.clone(), None, None).unwrap();
    run_external_encoded_sender_loop(
        1,
        "test",
        64,
        64,
        Box::new(handle),
        sender,
        &stop,
        Instant::now(),
        &UspDiagnosticsRegistry::new(),
        None,
        &|err| panic!("{err}"),
    );
    let sent = link.packets.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0 > 1 && sent[0].2);
}
