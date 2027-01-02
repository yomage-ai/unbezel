//! Exercise the actual remote sender without touching the OS screen or network.
use super::*;
use unbezel_platform::PlatformError;

fn payload(mode: StreamMode) -> WireStreamOfferPayload {
    let creds = SessionCredentials::new([0x33; 32], [0x44; 16], 0).unwrap();
    let cfg = SenderConfig::new(640, 360, 30, mode);
    let mut offer = build_stream_offer(&cfg, &creds, 0, None).unwrap();
    offer.capabilities.supports_hardware_cursor = false;
    WireStreamOfferPayload {
        offer,
        session_nonce: [0x55; 32],
        sender_cert_fp: [0x77; 32],
    }
}

pub(crate) fn offer_bytes() -> Vec<u8> {
    encode_frame(&payload(StreamMode::SharpDesktop)).unwrap()
}

#[derive(Debug, Default)]
struct Probe {
    stop: Arc<WorkerStop>,
    starts: AtomicUsize,
    packets: AtomicUsize,
    closed: AtomicBool,
}

impl ScreenCapture for Probe {
    fn capture_screen(
        &self,
        _: &ScreenCaptureRequest,
    ) -> Result<unbezel_proto::CapturedScreen, PlatformError> {
        unreachable!()
    }
    fn supports_encoded_video_stream(&self) -> bool {
        self.stop.cancel();
        true
    }
    fn start_encoded_video_stream(
        &self,
        _: EncodedVideoStreamConfig,
    ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
        self.starts.fetch_add(1, Ordering::Relaxed);
        Err(PlatformError::Unsupported("probe".into()))
    }
}

#[derive(Debug)]
struct Link(Arc<Probe>);

impl QuicDatagramBackend for Link {
    fn send_datagram(&self, _: Bytes) -> Result<(), TransportError> {
        self.0.packets.fetch_add(1, Ordering::Relaxed);
        // Signal cancellation inside the first enqueue. The hub waits for this call to return.
        self.0.stop.flag.store(true, Ordering::Release);
        Ok(())
    }
    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
        Ok(None)
    }
    fn recv_datagram_timeout(&self, _: Duration) -> Result<Option<Bytes>, TransportError> {
        Ok(None)
    }
    fn max_datagram_size(&self) -> usize {
        1200
    }
    fn peer_addr(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, 7901).into()
    }
    fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

fn sender(capture_mode: UspCaptureMode, mode: StreamMode) -> Arc<Probe> {
    let probe = Arc::new(Probe::default());
    let transport = QuicDatagramFallback::new(
        Link(probe.clone()),
        QuicDatagramConfig {
            pool_capacity: 32,
            pool_buf_size: 1500,
        },
        None,
    );
    run_remote_sender_lifecycle(
        SenderLifecycleParams {
            viewer_peer: DeviceId::new("viewer"),
            viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            viewer_udp_port: 0,
            session_id: 7,
            local_device_id: DeviceId::new("host"),
            local_display: DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0),
            local_monitors: vec![],
            capture_mode,
            screen_capture: probe.clone(),
            wan_relay_server: None,
            prebound_ubr3: None,
            peer_relayed: false,
            speculative_prewarm: false,
            pending_resize: Arc::new(OrderedMutex::new(
                None,
                LockRank::LEAF,
                "usp_stream::revocation::pending_resize",
            )),
            retiring_sender_exits: Vec::new(),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
        },
        &payload(mode),
        &probe.stop,
        UdpBindPolicy::QuicFallbackOnly,
        Some(Arc::new(transport)),
        |_| Ok(()),
    );
    assert!(probe.stop.stopped());
    assert!(probe.closed.load(Ordering::Acquire));
    probe
}

#[test]
fn revoke_during_platform_probe_prevents_capture_start() {
    let probe = sender(UspCaptureMode::Native, StreamMode::UltraLowLatencyVideo);
    assert_eq!(probe.starts.load(Ordering::Relaxed), 0);
}

#[test]
fn revoke_after_first_packet_blocks_the_rest_of_the_frame() {
    let probe = sender(UspCaptureMode::Synthetic, StreamMode::SharpDesktop);
    assert_eq!(probe.packets.load(Ordering::Relaxed), 1);
}

// Replay one shortest prefix + edge on a real transport, with a controlled
// worker exit. The two-hub integration test exercises actual thread scheduling.
pub(crate) fn worker_path([path, closed, submitted, exited]: [u64; 4]) {
    use unbezel_stream_transport::InMemoryQuicDatagramPair;
    let (tx, rx) = InMemoryQuicDatagramPair::connected(8, 1200);
    let stop = Arc::new(WorkerStop::default());
    let transport = stop.guard_transport(Arc::new(QuicDatagramFallback::new(
        tx,
        QuicDatagramConfig {
            pool_capacity: 8,
            pool_buf_size: 1500,
        },
        None,
    )));
    let (control_tx, control_rx) = std::sync::mpsc::channel();
    let control = stop.guard_control(move |msg| control_tx.send(msg).map_err(|e| e.to_string()));
    let count = Arc::new(AtomicUsize::new(1));
    let finished = Arc::new(AtomicBool::new(false));
    let mut guards = Some((
        WorkerCountGuard::new(count.clone()),
        FinishFlagGuard(finished.clone()),
    ));
    let mut sent = false;
    for op in path.to_string().bytes() {
        sent = match op {
            b'1' => stop.admit_capture().is_ok(),
            b'2' => {
                let result = control(ControlMessage::StreamAccept {
                    session_id: 7,
                    udp_port: 0,
                    accept_bytes: vec![],
                });
                let queued = matches!(
                    control_rx.try_recv(),
                    Ok(ControlMessage::StreamAccept { .. })
                );
                assert_eq!(result.is_ok(), queued, "{path}");
                queued
            }
            b'3' => {
                let mut pkt = transport.pool().try_acquire().unwrap();
                pkt.set_len(24);
                pkt.as_mut_slice()[0] = unbezel_stream_proto::USP_VERSION << 4;
                let result = transport.send_packet(pkt);
                let received = rx.try_recv_datagram().unwrap().is_some();
                assert_eq!(result.is_ok(), received, "{path}");
                received
            }
            b'4' => {
                stop.cancel();
                false
            }
            b'5' => {
                // A newly granted stream owns an independent signal.
                assert!(WorkerStop::default().admit_capture().is_ok());
                false
            }
            b'6' => {
                transport.shutdown();
                drop(guards.take().unwrap());
                false
            }
            _ => unreachable!(),
        };
    }
    assert_eq!(u64::from(stop.stopped()), closed, "{path}");
    assert_eq!(u64::from(sent), submitted, "{path}");
    assert_eq!(
        u64::from(finished.load(Ordering::Acquire)),
        exited,
        "{path}"
    );
    assert_eq!(count.load(Ordering::Acquire), 1 - exited as usize, "{path}");
}

#[test]
fn cancellation_waits_for_an_admitted_enqueue_and_rejects_the_next() {
    let stop = WorkerStop::default();
    std::thread::scope(|scope| {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        stop.submit(|| {
            let signal = &stop;
            scope.spawn(move || {
                signal.cancel();
                done_tx.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while !stop.stopped() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert!(done_rx.try_recv().is_err());
        })
        .unwrap();
        done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(stop.submit(|| panic!("late Accept")).is_none());
    });
}
