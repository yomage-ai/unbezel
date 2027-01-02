//! Regression and integration unit tests for the modular USP streaming layer.

use super::*;

#[test]
fn exporter_secret_is_deterministic_and_identity_bound() {
    let fp = [0xAA; 32];
    let usp_id = [0x11; 16];
    let nonce = [0x22; 32];

    let s1 = derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &nonce);
    let s2 = derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &nonce);
    assert_eq!(s1, s2);

    // Changing any identity, fingerprint, session_id, or nonce produces a distinct secret.
    assert_ne!(
        s1,
        derive_usp_exporter_secret("viewer2", "sender", &fp, 7, &usp_id, &nonce)
    );
    assert_ne!(
        s1,
        derive_usp_exporter_secret("viewer", "sender", &[0xBB; 32], 7, &usp_id, &nonce)
    );
    assert_ne!(
        s1,
        derive_usp_exporter_secret("viewer", "sender", &fp, 8, &usp_id, &nonce)
    );
    assert_ne!(
        s1,
        derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &[0x33; 32])
    );
}

#[test]
fn stream_dimensions_stay_even_and_preserve_aspect() {
    let retina = DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0);
    let (w, h, lw, lh) = compute_stream_dimensions(retina, 1600);
    assert_eq!(w % 2, 0);
    assert_eq!(h % 2, 0);
    assert_eq!(w, 1600);
    assert!((1030..=1044).contains(&h), "unexpected height {h}");
    assert_eq!(lw, 3024);
    assert_eq!(lh, 1964);
}

#[test]
fn incoming_accept_rejects_cipher_stream_id_and_dimension_mismatches() {
    let make_pending_mgr = || {
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let mut mgr = UspStreamManager::new(notify_tx);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let prep = mgr
            .start_remote_offer(RemoteOfferParams {
                viewer_id: DeviceId::new("viewer"),
                target_peer: DeviceId::new("sender"),
                target_display: DisplaySpec::from_diagonal_inches(1280, 720, 14.0, 1.0),
                target_monitors: Vec::new(),
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                remote_cert_fp: PeerFingerprint([0x55; 32]),
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 1,
                    mode: StreamMode::SharpDesktop,
                    max_width: 1280,
                    target_fps: 60,
                    display_index: 0,
                    enable_audio: false,
                },
                speculative_prewarm: false,
                reply: reply_tx,
            })
            .expect("prepare offer");
        let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
        assert_eq!(
            wire_offer.offer.capabilities.supported_ciphers,
            vec![unbezel_stream::CipherSuite::Aes128Gcm],
            "offer must restrict ciphers to the pre-bound 0-RTT UDP cipher suite"
        );
        (mgr, prep.session_id, wire_offer.offer)
    };

    let sender_id = DeviceId::new("sender");

    // 1. Cipher mismatch must fail immediately.
    let (mut mgr, sid, offer) = make_pending_mgr();
    let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_001);
    bad_accept.selected_cipher = unbezel_stream::CipherSuite::ChaCha20Poly1305;
    let bytes = encode_frame(&WireStreamAcceptPayload {
        accept: bad_accept,
        logical_width: 1280,
        logical_height: 720,
        hardware_accelerated: false,
    })
    .unwrap();
    let err = mgr
        .handle_incoming_accept(&sender_id, sid, 55_001, &bytes)
        .expect_err("cipher mismatch must be rejected");
    assert!(err.contains("selected_cipher"), "got: {err}");
    mgr.shutdown_all();

    // 2. Stream ID mismatch must fail immediately.
    let (mut mgr, sid, offer) = make_pending_mgr();
    let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_002);
    bad_accept.stream_id = 3;
    let bytes = encode_frame(&WireStreamAcceptPayload {
        accept: bad_accept,
        logical_width: 1280,
        logical_height: 720,
        hardware_accelerated: false,
    })
    .unwrap();
    let err = mgr
        .handle_incoming_accept(&sender_id, sid, 55_002, &bytes)
        .expect_err("stream_id mismatch must be rejected");
    assert!(err.contains("stream_id"), "got: {err}");
    mgr.shutdown_all();

    // 3. Oversized or odd dimensions must be rejected before allocating Compositor.
    for (w, h) in [(16_000u16, 16_000u16), (321u16, 180u16), (32u16, 32u16)] {
        let (mut mgr, sid, offer) = make_pending_mgr();
        let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_003);
        bad_accept.negotiated_width = w;
        bad_accept.negotiated_height = h;
        let bytes = encode_frame(&WireStreamAcceptPayload {
            accept: bad_accept,
            logical_width: 1280,
            logical_height: 720,
            hardware_accelerated: false,
        })
        .unwrap();
        let err = mgr
            .handle_incoming_accept(&sender_id, sid, 55_003, &bytes)
            .expect_err("out-of-bounds or odd dimensions must be rejected");
        assert!(err.contains("out of bounds"), "got: {err}");
        mgr.shutdown_all();
    }
}

#[test]
fn default_stream_request_and_hidpi_highres_dimensions_support_4k_ultrawide_and_retina() {
    let def = UspStreamRequest::default();
    assert_eq!(def.max_width, 3840);
    assert_eq!(def.target_fps, 60);

    // 1080p, 2K, 3440x1440 ultrawide, and 4K all negotiate natively at default max_width=3840.
    for (pw, ph) in [(1920u32, 1080u32), (2560, 1440), (3440, 1440), (3840, 2160)] {
        let disp = DisplaySpec::from_diagonal_inches(pw, ph, 27.0, 1.0);
        let (w, h, lw, lh) = compute_stream_dimensions(disp, def.max_width);
        assert_eq!((w, h, lw, lh), (pw, ph, pw, ph));
    }

    // macOS 14" Retina (1512x982 logical @ 2x) streams full native 3024x1964 backing pixels
    // while keeping logical_width/height = 1512x982 for exact OS pointer coordinate mapping.
    let mac14 = DisplaySpec::from_diagonal_inches(1512, 982, 14.2, 2.0);
    let (w, h, lw, lh) = compute_stream_dimensions(mac14, 3840);
    assert_eq!((w, h), (3024, 1964));
    assert_eq!((lw, lh), (1512, 982));

    // macOS 16" Retina (1728x1117 logical @ 2x = 3456x2234) hits 2160 height cap and scales
    // BOTH axes uniformly so aspect ratio stays exact (no vertical squishing).
    let mac16 = DisplaySpec::from_diagonal_inches(1728, 1117, 16.2, 2.0);
    let (w16, h16, lw16, lh16) = compute_stream_dimensions(mac16, 3840);
    assert_eq!((lw16, lh16), (1728, 1117));
    assert_eq!(h16, 2160);
    assert_eq!(w16 % 2, 0);
    let src_aspect = 1728.0_f64 / 1117.0_f64;
    let out_aspect = f64::from(w16) / f64::from(h16);
    assert!(
        (src_aspect - out_aspect).abs() < 0.005,
        "aspect distorted: src={src_aspect:.4}, out={out_aspect:.4} ({w16}x{h16})"
    );

    // Lower toolbar presets (1600, 2560) cleanly cap ultrawide & 4K displays.
    let ultrawide = DisplaySpec::from_diagonal_inches(3440, 1440, 34.0, 1.0);
    let (uw_2k_w, uw_2k_h, uw_lw, uw_lh) = compute_stream_dimensions(ultrawide, 2560);
    assert_eq!((uw_2k_w, uw_lw, uw_lh), (2560, 3440, 1440));
    assert_eq!(uw_2k_h % 2, 0);
    assert!((1068..=1074).contains(&uw_2k_h));
}

#[test]
fn parallel_single_pass_rgba_conversion_and_arc_pool_reuse() {
    // Verify exact BGRA -> opaque RGBA conversion for small (<720p), 720p, and 1080p frames.
    for (w, h) in [(17usize, 9usize), (1280, 720), (1920, 1080)] {
        let mut bgra = vec![0u8; w * h * 4];
        for (idx, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (idx & 0xFF) as u8; // B
            px[1] = ((idx >> 3) & 0xFF) as u8; // G
            px[2] = ((idx >> 6) & 0xFF) as u8; // R
            px[3] = (idx & 0x7F) as u8; // non-opaque A (must become 0xFF)
        }

        let rgba = convert_bgra_to_rgba_opaque_arc(&bgra);
        assert_eq!(rgba.len(), bgra.len());
        for (src, dst) in bgra.as_chunks::<4>().0.iter().zip(rgba.as_chunks::<4>().0) {
            assert_eq!(dst, &[src[2], src[1], src[0], 0xFF]);
        }

        // In-place parallel conversion must produce bit-identical opaque RGBA8.
        let mut inplace = bgra.clone();
        bgra_to_rgba_opaque_in_place(&mut inplace);
        assert_eq!(inplace.as_slice(), &*rgba);
    }

    // Verify `RgbaFramePool` reuses the exact same `Arc<[u8]>` allocation once dropped.
    let mut pool = RgbaFramePool::new();
    let f1 = pool
        .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
            dst.fill(0x11);
            Ok(())
        })
        .unwrap();
    let ptr1 = Arc::as_ptr(&f1);
    // While `f1` is still held, the pool allocates a distinct second slot instead of mutating f1.
    let f2 = pool
        .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
            dst.fill(0x22);
            Ok(())
        })
        .unwrap();
    assert_ne!(ptr1, Arc::as_ptr(&f2));
    assert!(f1.iter().all(|&b| b == 0x11));
    assert!(f2.iter().all(|&b| b == 0x22));

    // Dropping `f1` makes slot 1 uniquely owned again -> zero-allocation reuse!
    drop(f1);
    let f3 = pool
        .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
            dst.fill(0x33);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        ptr1,
        Arc::as_ptr(&f3),
        "pool must reclaim idle Arc<[u8]> slot with zero extra heap allocation"
    );
    assert!(f3.iter().all(|&b| b == 0x33));
    assert!(f2.iter().all(|&b| b == 0x22));
}

#[test]
#[allow(clippy::too_many_lines)]
fn udp_to_quic_datagram_fallback_negotiation_delivers_live_rgba_frames() {
    use unbezel_platform::MockPlatform;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    let sender_id = DeviceId::new("win-sender");
    let viewer_id = DeviceId::new("mac-viewer");
    let sender_fp = PeerFingerprint([0x77; 32]);
    let disp = DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0);

    // Helper: run a full offer -> sender lifecycle -> accept -> live RGBA8 frame reception
    // over an in-memory RFC 9221 QUIC datagram pair under the requested viewer/sender policies.
    let run_fallback_case = |viewer_policy: UdpBindPolicy, sender_policy: UdpBindPolicy| {
        let (viewer_ep, sender_ep) = InMemoryQuicDatagramPair::connected(256, 1200);
        let viewer_quic: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            viewer_ep,
            QuicDatagramConfig::default(),
            None,
        ));
        let sender_quic: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            sender_ep,
            QuicDatagramConfig::default(),
            None,
        ));

        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let mut viewer_mgr = UspStreamManager::new(notify_tx);
        let (reply_tx, mut reply_rx) = oneshot::channel();

        let prep = viewer_mgr
            .start_remote_offer_with_transport(
                RemoteOfferParams {
                    viewer_id: viewer_id.clone(),
                    target_peer: sender_id.clone(),
                    target_display: disp,
                    target_monitors: Vec::new(),
                    target_is_phone: false,
                    remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                    remote_cert_fp: sender_fp,
                    initial_rtt_us: 1_500,
                    request: UspStreamRequest {
                        request_id: 77,
                        mode: StreamMode::SharpDesktop,
                        max_width: 320,
                        target_fps: 30,
                        display_index: 0,
                        enable_audio: false,
                    },
                    speculative_prewarm: false,
                    reply: reply_tx,
                },
                viewer_policy,
                Some(viewer_quic),
            )
            .expect("prepare offer");

        let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
        if viewer_policy == UdpBindPolicy::QuicFallbackOnly {
            assert_eq!(prep.udp_port, 0);
            assert_eq!(
                wire_offer.offer.preferred_transport,
                TransportMode::QuicDatagramFallback
            );
        } else {
            assert!(prep.udp_port > 0);
            assert_eq!(wire_offer.offer.preferred_transport, TransportMode::RawUdp);
        }

        // Run sender lifecycle in background, capturing its ControlMessage::StreamAccept.
        let (_mock, bundle) = MockPlatform::create();
        let stop_sender = Arc::new(WorkerStop::default());
        let stop_sender_bg = Arc::clone(&stop_sender);
        let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
        let sender_params = SenderLifecycleParams {
            viewer_peer: viewer_id.clone(),
            viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            viewer_udp_port: prep.udp_port,
            session_id: prep.session_id,
            local_device_id: sender_id.clone(),
            local_display: disp,
            local_monitors: Vec::new(),
            capture_mode: UspCaptureMode::Synthetic,
            screen_capture: bundle.screen_capture,
            wan_relay_server: None,
            prebound_ubr3: None,
            peer_relayed: false,
            speculative_prewarm: false,
            pending_resize: Arc::new(OrderedMutex::new(
                None,
                LockRank::LEAF,
                "usp_stream::test::pending_resize",
            )),
            retiring_sender_exits: Vec::new(),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
        };
        let sender_thread = std::thread::spawn(move || {
            run_remote_sender_lifecycle(
                sender_params,
                &wire_offer,
                &stop_sender_bg,
                sender_policy,
                Some(sender_quic),
                move |msg| ctl_tx.send(msg).map_err(|e| e.to_string()),
            );
        });

        let accept_msg = ctl_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("sender must emit StreamAccept");
        let ControlMessage::StreamAccept {
            session_id: acc_sid,
            udp_port: sender_udp_port,
            accept_bytes,
        } = accept_msg
        else {
            panic!("expected StreamAccept, got {accept_msg:?}");
        };
        assert_eq!(acc_sid, prep.session_id);
        assert_eq!(
            sender_udp_port, 0,
            "QUIC fallback accept must use udp_port 0"
        );
        let wire_accept: WireStreamAcceptPayload = decode_frame(&accept_bytes).unwrap();
        assert!(wire_accept.accept.accepted);
        assert_eq!(
            wire_accept.accept.selected_transport,
            TransportMode::QuicDatagramFallback
        );
        assert_eq!(wire_accept.accept.receiver_udp_port, 0);

        // Viewer accepts the QUIC datagram fallback stream and receives live opaque RGBA8 frames!
        let started = viewer_mgr
            .handle_incoming_accept(&sender_id, acc_sid, sender_udp_port, &accept_bytes)
            .expect("viewer must accept QuicDatagramFallback cleanly");
        assert!(started);
        assert_eq!(reply_rx.try_recv().unwrap().unwrap(), prep.session_id);

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut got_frame = None;
        while Instant::now() < deadline && got_frame.is_none() {
            while let Ok(note) = notify_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = note
                    && frame.session_id == prep.session_id
                {
                    got_frame = Some(frame);
                    break;
                }
            }
            if got_frame.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let frame = got_frame.expect("must receive live RGBA8 frame over QuicDatagramFallback");
        assert_eq!(
            frame.rgba.len(),
            (frame.width as usize) * (frame.height as usize) * 4
        );
        assert!(Arc::ptr_eq(&frame.rgba, &frame.bgra));
        assert!(
            frame.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
            "all viewer pixels must be opaque RGBA8"
        );
        assert_eq!(frame.telemetry.transport_label(), "QUIC");
        assert!(frame.telemetry.quic_fallback);

        stop_sender.cancel();
        viewer_mgr.shutdown_all();
        let _ = sender_thread.join();
        assert_eq!(viewer_mgr.active_worker_count(), 0);
    };

    // Case 1: Viewer UDP bind unavailable -> viewer directly offers QuicDatagramFallback.
    run_fallback_case(UdpBindPolicy::QuicFallbackOnly, UdpBindPolicy::PreferRawUdp);
    // Case 2: Viewer offers RawUdp with bound socket, sender UDP bind fails -> sender
    // downgrades to QuicDatagramFallback, viewer closes unused UDP socket & switches cleanly.
    run_fallback_case(UdpBindPolicy::PreferRawUdp, UdpBindPolicy::QuicFallbackOnly);

    // Case 3: Pure resolver helper automatically falls back when raw UDP bind returns Err(_).
    let (ep_a, _ep_b) = InMemoryQuicDatagramPair::connected(32, 1180);
    let fallback_tx: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
        ep_a,
        QuicDatagramConfig::default(),
        None,
    ));
    let resolved = resolve_offer_transport(
        UdpBindPolicy::PreferRawUdp,
        || Err("simulated firewall EACCES".to_owned()),
        Some(fallback_tx),
    )
    .expect("raw UDP bind failure with attached QUIC fallback must fall back");
    assert!(resolved.udp.is_none());
    assert!(resolved.quic_fallback.is_some());
    assert_eq!(resolved.viewer_udp_port, 0);
    assert!(resolved.fell_back_from_udp);
    assert_eq!(resolved.initial_mtu, 1180);

    // Case 4: Guardrails — RawUdp accept with port 0 fails; QuicDatagramFallback without
    // attached QUIC transport returns explicit `quic_fallback_unavailable` error.
    let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
    let mut mgr = UspStreamManager::new(notify_tx);
    let (reply_tx, _reply_rx) = oneshot::channel();
    let prep = mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id,
            target_peer: sender_id.clone(),
            target_display: disp,
            target_monitors: Vec::new(),
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 1_000,
            request: UspStreamRequest {
                request_id: 88,
                mode: StreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply_tx,
        })
        .unwrap();
    let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
    let mut fallback_accept =
        negotiate_stream_accept(&wire_offer.offer, &local_usp_capabilities(), 0);
    fallback_accept.selected_transport = TransportMode::QuicDatagramFallback;
    let bytes = encode_frame(&WireStreamAcceptPayload {
        accept: fallback_accept,
        logical_width: 640,
        logical_height: 360,
        hardware_accelerated: false,
    })
    .unwrap();
    let err = mgr
        .handle_incoming_accept(&sender_id, prep.session_id, 0, &bytes)
        .expect_err("missing QUIC fallback transport must report explicit error");
    assert!(err.contains("quic_fallback_unavailable"), "got: {err}");
    mgr.shutdown_all();
}

#[test]
fn udp_fallback_peer_cache_promotes_only_when_quic_transport_attached() {
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    let sender_id = DeviceId::new("win-cache-peer");
    let viewer_id = DeviceId::new("mac-viewer");
    let sender_fp = PeerFingerprint([0x88; 32]);
    let disp = DisplaySpec::from_diagonal_inches(1280, 720, 14.0, 1.0);
    let make_params = || {
        let (reply_tx, _reply_rx) = oneshot::channel();
        RemoteOfferParams {
            viewer_id: viewer_id.clone(),
            target_peer: sender_id.clone(),
            target_display: disp,
            target_monitors: Vec::new(),
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 1_000,
            request: UspStreamRequest {
                request_id: 91,
                mode: StreamMode::SharpDesktop,
                max_width: 1280,
                target_fps: 60,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply_tx,
        }
    };

    let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
    let mut mgr = UspStreamManager::new(notify_tx);
    mgr.mark_peer_udp_unreachable(sender_id.clone(), Instant::now());

    // 1. `start_remote_offer` (no QUIC fallback transport attached) must NOT fail with
    //    `quic_fallback_unavailable`; it still attempts direct RawUdp cleanly.
    let raw_prep = mgr
        .start_remote_offer(make_params())
        .expect("start_remote_offer without QUIC transport must still attempt RawUdp");
    assert!(raw_prep.udp_port > 0);
    let raw_wire: WireStreamOfferPayload = decode_frame(&raw_prep.offer_bytes).unwrap();
    assert_eq!(raw_wire.offer.preferred_transport, TransportMode::RawUdp);

    // 2. `start_remote_offer_with_transport` WITH an attached QUIC fallback transport must
    //    honor the cached UDP-unreachable entry and promote PreferRawUdp -> QuicFallbackOnly.
    let (ep_a, _ep_b) = InMemoryQuicDatagramPair::connected(32, 1200);
    let quic_tx: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
        ep_a,
        QuicDatagramConfig::default(),
        None,
    ));
    let cached_prep = mgr
        .start_remote_offer_with_transport(
            make_params(),
            UdpBindPolicy::PreferRawUdp,
            Some(quic_tx),
        )
        .expect("cached unreachable peer with attached QUIC fallback must promote to QUIC");
    assert_eq!(cached_prep.udp_port, 0);
    let cached_wire: WireStreamOfferPayload = decode_frame(&cached_prep.offer_bytes).unwrap();
    assert_eq!(
        cached_wire.offer.preferred_transport,
        TransportMode::QuicDatagramFallback
    );

    // 3. Disconnecting the peer clears the cache so reconnecting retries RawUdp first.
    mgr.stop_all_for_peer(&sender_id, "reconnect");
    let (ep_c, _ep_d) = InMemoryQuicDatagramPair::connected(32, 1200);
    let quic_tx2: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
        ep_c,
        QuicDatagramConfig::default(),
        None,
    ));
    let fresh_prep = mgr
        .start_remote_offer_with_transport(
            make_params(),
            UdpBindPolicy::PreferRawUdp,
            Some(quic_tx2),
        )
        .expect("after disconnect cache clear, PreferRawUdp retries RawUdp first");
    assert!(fresh_prep.udp_port > 0);
    let fresh_wire: WireStreamOfferPayload = decode_frame(&fresh_prep.offer_bytes).unwrap();
    assert_eq!(fresh_wire.offer.preferred_transport, TransportMode::RawUdp);

    mgr.shutdown_all();
}

#[test]
fn multi_display_selection_maps_secondary_monitor_and_clamps_out_of_range() {
    let primary = DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0);
    let monitors = vec![
        MonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
        MonitorRect {
            x: 2560,
            y: 180,
            width: 1920,
            height: 1080,
        },
    ];

    let (idx, spec, ox, oy) = resolve_display_selection(primary, &monitors, 1);
    assert_eq!(idx, 1);
    assert_eq!((spec.pixel_width, spec.pixel_height), (1920, 1080));
    assert!((ox - 2560.0).abs() < 1e-3 && (oy - 180.0).abs() < 1e-3);

    let (idx_fb, spec_fb, ox_fb, oy_fb) = resolve_display_selection(primary, &monitors, 99);
    assert_eq!(idx_fb, 0);
    assert_eq!((spec_fb.pixel_width, spec_fb.pixel_height), (2560, 1440));
    assert!((ox_fb).abs() < 1e-3 && (oy_fb).abs() < 1e-3);

    let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
    let mut mgr = UspStreamManager::new(notify_tx);
    let (reply_tx, _reply_rx) = oneshot::channel();
    let prep = mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id: DeviceId::new("mac-v"),
            target_peer: DeviceId::new("win-s"),
            target_display: primary,
            target_monitors: monitors,
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_477)),
            remote_cert_fp: PeerFingerprint([0x33; 32]),
            initial_rtt_us: 1_000,
            request: UspStreamRequest {
                request_id: 7,
                mode: StreamMode::HybridAdaptive,
                max_width: 3840,
                target_fps: 60,
                display_index: 1,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply_tx,
        })
        .unwrap();
    let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
    assert_eq!(wire_offer.offer.stream_id, 1);
    mgr.shutdown_all();
}

#[test]
#[allow(clippy::too_many_lines)]
fn wan_encrypted_relay_handshake_streams_end_to_end_and_reports_relay_telemetry() {
    use unbezel_stream_transport::{RelayServerConfig, UdpRelayServer};

    let mut relay_server = UdpRelayServer::bind(RelayServerConfig {
        bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        max_sessions: 16,
        session_ttl: Duration::from_secs(30),
    })
    .expect("bind test WAN relay");

    let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
    let (sender_tx, _sender_rx) = mpsc::unbounded_channel();
    let mut viewer_mgr = UspStreamManager::new(viewer_tx);
    let mut sender_mgr = UspStreamManager::new(sender_tx);
    viewer_mgr.set_use_null_audio_sink(true);
    sender_mgr.set_use_null_audio_sink(true);
    viewer_mgr.set_wan_config(None, Some(relay_server.local_addr()));
    sender_mgr.set_wan_config(None, Some(relay_server.local_addr()));

    let viewer_id = DeviceId::new("wan-viewer");
    let sender_id = DeviceId::new("wan-sender");
    let sender_fp = PeerFingerprint([0x5Au8; 32]);
    let display = DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0);

    let (reply_tx, _reply_rx) = oneshot::channel();
    let prep = viewer_mgr
        .start_remote_offer_with_transport(
            RemoteOfferParams {
                viewer_id: viewer_id.clone(),
                target_peer: sender_id.clone(),
                target_display: display,
                target_monitors: Vec::new(),
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_477)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 12_000,
                request: UspStreamRequest {
                    request_id: 99,
                    mode: StreamMode::SharpDesktop,
                    max_width: 640,
                    target_fps: 30,
                    display_index: 0,
                    enable_audio: false,
                },
                speculative_prewarm: false,
                reply: reply_tx,
            },
            UdpBindPolicy::EncryptedRelayOnly,
            None,
        )
        .expect("viewer relay offer");
    assert_eq!(prep.udp_port, 0);

    let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
    let (_mock, bundle) = unbezel_platform::MockPlatform::create();
    let stop_sender = Arc::new(WorkerStop::default());
    let stop_sender_bg = Arc::clone(&stop_sender);
    let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
    let sender_params = SenderLifecycleParams {
        viewer_peer: viewer_id,
        viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        viewer_udp_port: prep.udp_port,
        session_id: prep.session_id,
        local_device_id: sender_id.clone(),
        local_display: display,
        local_monitors: Vec::new(),
        capture_mode: UspCaptureMode::Synthetic,
        screen_capture: bundle.screen_capture,
        wan_relay_server: Some(relay_server.local_addr()),
        prebound_ubr3: None,
        peer_relayed: true,
        speculative_prewarm: false,
        pending_resize: Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "usp_stream::test::pending_resize",
        )),
        retiring_sender_exits: Vec::new(),
        diag: Arc::new(UspDiagnosticsRegistry::new()),
        log_store: None,
    };
    let sender_thread = std::thread::spawn(move || {
        run_remote_sender_lifecycle(
            sender_params,
            &wire_offer,
            &stop_sender_bg,
            UdpBindPolicy::EncryptedRelayOnly,
            None,
            move |msg| ctl_tx.send(msg).map_err(|e| e.to_string()),
        );
    });

    let accept_msg = ctl_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("sender must emit StreamAccept for WAN relay");
    let ControlMessage::StreamAccept {
        session_id,
        udp_port,
        accept_bytes,
    } = accept_msg
    else {
        panic!("expected StreamAccept, got {accept_msg:?}");
    };
    assert_eq!(udp_port, 0);
    assert!(
        viewer_mgr
            .handle_incoming_accept(&sender_id, session_id, udp_port, &accept_bytes)
            .expect("viewer must accept WAN relay stream")
    );

    let mut got_relay_frame = false;
    let frame_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < frame_deadline {
        while let Ok(ev) = viewer_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev {
                assert!(frame.telemetry.relay_active);
                assert!(!frame.telemetry.quic_fallback);
                assert_eq!(frame.telemetry.transport_label(), "Relay");
                got_relay_frame = true;
                break;
            }
        }
        if got_relay_frame {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        got_relay_frame,
        "expected decoded USP frame over zero-trust encrypted WAN relay"
    );
    assert!(relay_server.stats().packets_forwarded > 0);

    stop_sender.cancel();
    viewer_mgr.shutdown_all();
    let _ = sender_thread.join();
    relay_server.shutdown();
}

#[test]
fn production_sender_config_and_transient_error_classification() {
    let mut cfg = SenderConfig::new(3440, 1440, 60, StreamMode::HybridAdaptive);
    configure_production_sender(&mut cfg);
    assert_eq!(cfg.pool_capacity, PRODUCTION_UDP_POOL_CAPACITY);
    assert_eq!(
        cfg.hybrid.classifier.settle_delay_frames,
        PRODUCTION_SETTLE_DELAY_FRAMES
    );
    assert_eq!(
        cfg.hybrid.classifier.max_settle_tiles_per_frame,
        PRODUCTION_MAX_SETTLE_TILES_PER_FRAME
    );
    assert_eq!(
        cfg.hybrid.classifier.max_settle_bytes_per_frame,
        PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME
    );
    assert!(cfg.hybrid.classifier.defer_settle_during_motion);
    assert_eq!(
        cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles,
        PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES
    );

    let mut wan_cfg = SenderConfig::new(2560, 1654, 60, StreamMode::HybridAdaptive);
    configure_production_sender(&mut wan_cfg);
    configure_wan_relay_sender(&mut wan_cfg, 12_000, None);
    assert_eq!(
        wan_cfg.hybrid.classifier.max_settle_bytes_per_frame,
        WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME
    );
    assert_eq!(
        wan_cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles,
        PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES
    );

    // Transient backpressure / codec hiccups must NOT immediately kill an active session.
    assert!(!is_fatal_stream_error(&StreamError::Transport(
        TransportError::PoolExhausted
    )));
    assert!(!is_fatal_stream_error(&StreamError::Transport(
        TransportError::QueueFull
    )));
    assert!(!is_fatal_stream_error(&StreamError::FrameTooLarge {
        bytes: 200_000,
        max_bytes: 180_000,
    }));
    assert!(!is_fatal_stream_error(&StreamError::Hw(HwError::Codec(
        "awaiting parameter sets".into()
    ))));

    // Terminal lifecycle / permission / closed transport errors remain fatal.
    assert!(is_fatal_stream_error(&StreamError::Shutdown));
    assert!(is_fatal_stream_error(&StreamError::Transport(
        TransportError::Closed
    )));
    assert!(is_fatal_stream_error(&StreamError::Hw(
        HwError::PermissionDenied("screen recording revoked".into())
    )));
}

#[test]
fn compute_external_encoded_dimensions_preserves_android_aspect_and_16_alignment() {
    let portrait = DisplaySpec {
        pixel_width: 1080,
        pixel_height: 2400,
        physical_width_mm: 70.0,
        physical_height_mm: 155.0,
        scale_factor: 3.0,
    };
    let (w, h, lw, lh) = compute_external_encoded_dimensions(portrait, 3840);
    assert_eq!((w, h, lw, lh), (864, 1920, 1080, 2400));
    assert_eq!(w % 16, 0);
    assert_eq!(h % 16, 0);

    let (w_small, h_small, _, _) = compute_external_encoded_dimensions(portrait, 1600);
    assert_eq!((w_small, h_small), (720, 1600));

    let landscape = DisplaySpec {
        pixel_width: 2400,
        pixel_height: 1080,
        physical_width_mm: 155.0,
        physical_height_mm: 70.0,
        scale_factor: 3.0,
    };
    let (rw, rh, rlw, rlh) = compute_external_encoded_dimensions(landscape, 3840);
    assert_eq!((rw, rh, rlw, rlh), (1920, 864, 2400, 1080));
}

#[test]
#[allow(clippy::too_many_lines)]
fn external_encoded_h264_stream_delivers_live_usp_frames_end_to_end() {
    use unbezel_platform::{EncodedVideoFrame, PlatformError};

    #[derive(Debug)]
    struct MockExternalHandle {
        idr: Vec<u8>,
        sent: usize,
        keyframe_reqs: Arc<AtomicUsize>,
    }
    impl EncodedVideoStreamHandle for MockExternalHandle {
        fn negotiated_codec(&self) -> EncodedVideoCodec {
            EncodedVideoCodec::H264
        }
        fn negotiated_dimensions(&self) -> (u32, u32) {
            (256, 512)
        }
        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<EncodedVideoFrame>, PlatformError> {
            if self.sent >= 6 {
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
                return Ok(None);
            }
            self.sent += 1;
            std::thread::sleep(Duration::from_millis(5));
            Ok(Some(EncodedVideoFrame {
                codec: EncodedVideoCodec::H264,
                width: 256,
                height: 512,
                pts_us: (self.sent as u64) * 16_666,
                is_keyframe: true,
                annex_b: self.idr.clone(),
            }))
        }
        fn request_keyframe(&self) {
            self.keyframe_reqs.fetch_add(1, Ordering::Relaxed);
        }
        fn set_bitrate(&self, _bitrate_bps: u32) {}
        fn stop(&mut self) {}
    }

    #[derive(Debug)]
    struct MockExternalCapture {
        idr: Vec<u8>,
        keyframe_reqs: Arc<AtomicUsize>,
    }
    impl ScreenCapture for MockExternalCapture {
        fn capture_screen(
            &self,
            _req: &ScreenCaptureRequest,
        ) -> Result<unbezel_proto::CapturedScreen, PlatformError> {
            Err(PlatformError::Unsupported("unused".into()))
        }
        fn supports_encoded_video_stream(&self) -> bool {
            true
        }
        fn start_encoded_video_stream(
            &self,
            _config: EncodedVideoStreamConfig,
        ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
            Ok(Box::new(MockExternalHandle {
                idr: self.idr.clone(),
                sent: 0,
                keyframe_reqs: Arc::clone(&self.keyframe_reqs),
            }))
        }
    }

    // Generate real valid Annex-B H.264 IDR payloads via host HW encoder when both encoder
    // and decoder are available (skips gracefully on headless VMs without HW/MF codecs).
    let enc_cfg = EncodeConfig::low_latency(256, 512, 60, VideoCodec::H264);
    let Ok(mut hw_enc) = unbezel_stream_hw::create_hardware_encoder(enc_cfg) else {
        return;
    };
    let dec_probe_cfg = DecodeConfig::low_latency(256, 512, VideoCodec::H264);
    if create_hardware_decoder(dec_probe_cfg).is_err() {
        return;
    }
    let mut bgra = vec![0u8; 256 * 512 * 4];
    for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (i % 251) as u8;
        px[1] = ((i / 256) % 251) as u8;
        px[2] = 0x90;
        px[3] = 0xFF;
    }
    let surface: Arc<dyn unbezel_stream_hw::FrameSurface> =
        Arc::new(CpuFrameSurface::from_bgra(256, 512, bgra).unwrap());
    let mut idr_bytes = Vec::new();
    for frame_id in 1..=4u64 {
        let cap = CapturedFrame {
            frame_id,
            capture_ts_us: frame_id * 16_666,
            width: 256,
            height: 512,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: Arc::clone(&surface),
            is_idle: false,
        };
        hw_enc.force_keyframe();
        let Ok(slices) = hw_enc.encode_frame(&cap) else {
            return;
        };
        let bytes: Vec<u8> = slices.into_iter().flat_map(|s| s.payload).collect();
        if !bytes.is_empty() {
            idr_bytes = bytes;
            break;
        }
    }
    if idr_bytes.is_empty() {
        return;
    }

    let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
    let mut viewer_mgr = UspStreamManager::new(viewer_tx);
    let (reply_tx, _reply_rx) = oneshot::channel();
    let android_display = DisplaySpec {
        pixel_width: 1080,
        pixel_height: 2400,
        physical_width_mm: 70.0,
        physical_height_mm: 155.0,
        scale_factor: 3.0,
    };
    let sender_fp = PeerFingerprint([0x7Au8; 32]);
    let prepared = viewer_mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id: DeviceId::new("mac-host"),
            target_peer: DeviceId::new("android-phone"),
            target_display: android_display,
            target_monitors: Vec::new(),
            target_is_phone: true,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 50000)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 1_200,
            request: UspStreamRequest {
                request_id: 42,
                mode: StreamMode::HybridAdaptive,
                max_width: 1920,
                target_fps: 60,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply_tx,
        })
        .unwrap();

    let payload: WireStreamOfferPayload = decode_frame(&prepared.offer_bytes).unwrap();
    let stop_sender = Arc::new(WorkerStop::default());
    let stop_sender_clone = Arc::clone(&stop_sender);
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    let capture: Arc<dyn ScreenCapture> = Arc::new(MockExternalCapture {
        idr: idr_bytes,
        keyframe_reqs: Arc::new(AtomicUsize::new(0)),
    });

    let sender_thread = std::thread::spawn(move || {
        run_remote_sender_lifecycle(
            SenderLifecycleParams {
                viewer_peer: DeviceId::new("mac-host"),
                viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                viewer_udp_port: prepared.udp_port,
                session_id: prepared.session_id,
                local_device_id: DeviceId::new("android-phone"),
                local_display: android_display,
                local_monitors: Vec::new(),
                capture_mode: UspCaptureMode::Native,
                screen_capture: capture,
                wan_relay_server: None,
                prebound_ubr3: None,
                peer_relayed: false,
                speculative_prewarm: false,
                pending_resize: Arc::new(OrderedMutex::new(
                    None,
                    LockRank::LEAF,
                    "usp_stream::test::pending_resize",
                )),
                retiring_sender_exits: Vec::new(),
                diag: Arc::new(UspDiagnosticsRegistry::new()),
                log_store: None,
            },
            &payload,
            &stop_sender_clone,
            UdpBindPolicy::PreferRawUdp,
            None,
            move |msg| ctrl_tx.send(msg).map_err(|e| e.to_string()),
        );
    });

    let accept_msg = ctrl_rx
        .blocking_recv()
        .expect("sender must emit StreamAccept");
    let (sid, sender_udp_port, accept_bytes) = match accept_msg {
        ControlMessage::StreamAccept {
            session_id,
            udp_port,
            accept_bytes,
        } => (session_id, udp_port, accept_bytes),
        other => panic!("expected StreamAccept, got {other:?}"),
    };
    assert!(
        viewer_mgr
            .handle_incoming_accept(
                &DeviceId::new("android-phone"),
                sid,
                sender_udp_port,
                &accept_bytes,
            )
            .unwrap()
    );

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut decoded_frame = None;
    while Instant::now() < deadline && decoded_frame.is_none() {
        while let Ok(ev) = viewer_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev {
                decoded_frame = Some(frame);
                break;
            }
        }
        if decoded_frame.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let frame = decoded_frame.expect("viewer must receive real decoded H.264 USP frame");
    assert_eq!(frame.width, 256);
    assert_eq!(frame.height, 512);
    assert_eq!(frame.logical_width, 1080);
    assert_eq!(frame.logical_height, 2400);

    stop_sender.cancel();
    viewer_mgr.shutdown_all();
    let _ = sender_thread.join();
}

#[test]
fn portrait_phone_stream_dimensions_respect_long_edge_cap_and_decoder_prediction() {
    let android_display = DisplaySpec {
        pixel_width: 1080,
        pixel_height: 2400,
        physical_width_mm: 70.0,
        physical_height_mm: 155.0,
        scale_factor: 3.0,
    };
    let (w, h, lw, lh) =
        compute_stream_dimensions(android_display, PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE);
    assert_eq!((lw, lh), (1080, 2400));
    assert_eq!(h, 1280, "portrait long-edge cap must clamp height to 1280");
    assert_eq!(w, 576);

    let pred =
        predict_receiver_decoder_key(StreamMode::HybridAdaptive, android_display, w, h, true)
            .expect("phone peer must predict H264 decoder key");
    let (ext_w, ext_h, _, _) = compute_external_encoded_dimensions(android_display, w.max(h));
    assert_eq!(pred.codec, CodecMode::H264);
    assert_eq!(pred.mode, StreamMode::UltraLowLatencyVideo);
    assert_eq!((pred.width, pred.height), (ext_w, ext_h));
    assert_eq!((ext_w, ext_h), (576, 1280));
}

#[test]
fn filter_supported_video_codecs_drops_missing_hevc_and_keeps_h264_and_lossless() {
    let base = vec![
        CodecMode::Hevc,
        CodecMode::H264,
        CodecMode::YCoCgRLossless,
        CodecMode::BlitOps,
    ];
    // Simulates a Windows host without Microsoft HEVC Video Extensions installed.
    let filtered = filter_supported_video_codecs(base, |vc| vc == VideoCodec::H264);
    assert_eq!(
        filtered,
        vec![
            CodecMode::H264,
            CodecMode::YCoCgRLossless,
            CodecMode::BlitOps
        ]
    );
    // Sender encoder candidate selection must NEVER promote HEVC when viewer only offered H.264.
    assert_eq!(
        select_encoder_candidates(CodecMode::H264, &filtered),
        vec![VideoCodec::H264]
    );
}

#[test]
fn wan_relay_sender_config_caps_bitrate_and_scales_control_interval() {
    let mut cfg = SenderConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
    configure_wan_relay_sender(&mut cfg, 600_000, None);
    assert_eq!(cfg.cc.profile, LinkProfile::WanRelay);
    assert_eq!(cfg.cc.initial_bitrate_bps, WAN_RELAY_INITIAL_BITRATE_BPS);
    assert_eq!(cfg.cc.min_bitrate_bps, WAN_RELAY_MIN_BITRATE_BPS);
    assert_eq!(cfg.cc.max_bitrate_bps, WAN_RELAY_MAX_BITRATE_BPS);
    assert_eq!(cfg.cc.control_interval_us, 300_000);
    assert_eq!(cfg.cc.loss_tracker.reorder_window, WAN_RELAY_REORDER_WINDOW);
    assert_eq!(
        cfg.hybrid.classifier.max_settle_tiles_per_frame,
        WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME
    );

    // Offered bitrate from viewer is honored within the WAN relay envelope.
    let mut cfg_offered = SenderConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
    configure_wan_relay_sender(&mut cfg_offered, 120_000, Some(6_500));
    assert_eq!(cfg_offered.cc.initial_bitrate_bps, 6_500_000);
    assert_eq!(cfg_offered.cc.control_interval_us, 150_000);

    let mut rx_cfg = ReceiverConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
    configure_wan_relay_receiver(&mut rx_cfg);
    assert_eq!(rx_cfg.cc.profile, LinkProfile::WanRelay);
    assert_eq!(
        rx_cfg.cc.loss_tracker.reorder_window,
        WAN_RELAY_REORDER_WINDOW
    );
}

#[test]
fn session_ids_from_separate_managers_use_distinct_high_prefixes() {
    let (tx1, _rx1) = mpsc::unbounded_channel();
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let mut mgr1 = UspStreamManager::new(tx1);
    let mut mgr2 = UspStreamManager::new(tx2);
    let s1 = mgr1.alloc_session_id();
    let s2 = mgr2.alloc_session_id();
    assert_ne!(s1, 0);
    assert_ne!(s2, 0);
    assert_ne!(s1, s2, "independent peers must not collide on session_id=1");
    assert_eq!(mgr1.alloc_session_id(), s1 + 1);
}

#[test]
fn mid_stream_reconfigure_sender_resolution_idle_dpi_refreshes_last_pixels() {
    use unbezel_stream::{HybridFrameView, HybridPixelFormat};
    use unbezel_stream_transport::InMemoryQuicDatagramPair;

    let (client, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
    let wire = |end| {
        Arc::new(QuicDatagramFallback::new(
            end,
            QuicDatagramConfig::default(),
            None,
        ))
    };
    let mode = StreamMode::SharpDesktop;
    let mut sender = UspSender::with_transport(
        SenderConfig::new(64, 64, 60, mode),
        wire(client),
        None,
        None,
    )
    .unwrap();
    let mut cfg = ReceiverConfig::new(64, 64, 60, mode);
    cfg.max_symbol_bytes = 1500;
    cfg.reassembler_slots = 8;
    let receiver = UspReceiver::with_transport(cfg, wire(peer), None).unwrap();
    let stop = Arc::new(WorkerStop::default());
    let (notify_tx, mut events) = mpsc::unbounded_channel();
    let worker = spawn_receiver_worker(ReceiverWorkerArgs {
        request_id: 1,
        session_id: 1,
        target: None,
        mode,
        codec_label: "desktop".to_owned(),
        chroma: ChromaFormat::Yuv420,
        transport_kind: TransportKind::QuicDatagram,
        logical_width: 64,
        logical_height: 64,
        display_index: 0,
        logical_origin_x: 0.0,
        logical_origin_y: 0.0,
        target_fps: 60,
        audio_enabled: false,
        audio_muted: Arc::new(AtomicBool::new(false)),
        audio_sink: None,
        receiver,
        rtt_us: Arc::new(AtomicU64::new(0)),
        offer_started_at: Instant::now(),
        accept_received_at: Instant::now(),
        offer_to_accept_ms: 0,
        receiver_decoder_setup_ms: 0,
        decoder_cache_slot: None,
        presentation_reader: None,
        target_px_override: Some(Arc::new(AtomicU64::new(0))),
        first_frame_received: Arc::new(AtomicBool::new(false)),
        finished: Arc::new(AtomicBool::new(false)),
        diag: Arc::new(UspDiagnosticsRegistry::new()),
        log_store: None,
        stop: Arc::clone(&stop),
        active_workers: Arc::new(AtomicUsize::new(0)),
        notify_tx,
    })
    .unwrap();
    let mut next = || {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            while let Ok(ev) = events.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev {
                    return Some(frame);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    };
    let pixels = vec![123; 64 * 64 * 4];
    let view = HybridFrameView::new(&pixels, 64, 64, HybridPixelFormat::Bgra8).unwrap();
    sender.send_desktop_frame(view, &[], 42).unwrap();
    let first = next();
    // The only packet after the last image is a scale announcement.
    sender.reconfigure_resolution(64, 64, Some(1.25)).unwrap();
    let second = next();
    stop.cancel();
    worker.join().unwrap();
    let first = first.expect("no initial image");
    let second = second.expect("no DPI update while idle");
    assert_eq!((first.logical_width, first.logical_height), (64, 64));
    assert_eq!((second.logical_width, second.logical_height), (51, 51));
    assert_eq!(first.frame_id, second.frame_id);
    assert!(Arc::ptr_eq(&first.rgba, &second.rgba));
}

#[test]
#[allow(clippy::too_many_lines)]
fn mid_stream_reconfigure_sender_resolution_updates_viewer_dimensions_live() {
    let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
    let mut viewer_mgr = UspStreamManager::new(viewer_tx);
    let (reply_tx, _reply_rx) = oneshot::channel();
    let initial_display = DisplaySpec {
        pixel_width: 640,
        pixel_height: 360,
        physical_width_mm: 300.0,
        physical_height_mm: 170.0,
        scale_factor: 1.0,
    };
    let sender_fp = PeerFingerprint([0x5Cu8; 32]);
    let prepared = viewer_mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id: DeviceId::new("mac-viewer"),
            target_peer: DeviceId::new("win-sender"),
            target_display: initial_display,
            target_monitors: Vec::new(),
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 50123)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 1_000,
            request: UspStreamRequest {
                request_id: 99,
                mode: StreamMode::HybridAdaptive,
                max_width: 1920,
                target_fps: 60,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply_tx,
        })
        .unwrap();

    let payload: WireStreamOfferPayload = decode_frame(&prepared.offer_bytes).unwrap();
    let stop_sender = Arc::new(WorkerStop::default());
    let stop_sender_clone = Arc::clone(&stop_sender);
    let pending_resize: PendingSenderResize = Arc::new(OrderedMutex::new(
        None,
        LockRank::LEAF,
        "UspStreamManager::pending_resize",
    ));
    let pending_resize_for_sender = Arc::clone(&pending_resize);
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    let (_mock, bundle) = unbezel_platform::MockPlatform::create();
    let capture = bundle.screen_capture;

    let sender_thread = std::thread::spawn(move || {
        run_remote_sender_lifecycle(
            SenderLifecycleParams {
                viewer_peer: DeviceId::new("mac-viewer"),
                viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                viewer_udp_port: prepared.udp_port,
                session_id: prepared.session_id,
                local_device_id: DeviceId::new("win-sender"),
                local_display: initial_display,
                local_monitors: Vec::new(),
                capture_mode: UspCaptureMode::Synthetic,
                screen_capture: capture,
                wan_relay_server: None,
                prebound_ubr3: None,
                peer_relayed: false,
                speculative_prewarm: false,
                pending_resize: pending_resize_for_sender,
                retiring_sender_exits: Vec::new(),
                diag: Arc::new(UspDiagnosticsRegistry::new()),
                log_store: None,
            },
            &payload,
            &stop_sender_clone,
            UdpBindPolicy::PreferRawUdp,
            None,
            move |msg| ctrl_tx.send(msg).map_err(|e| e.to_string()),
        );
    });

    let accept_msg = ctrl_rx
        .blocking_recv()
        .expect("sender must emit StreamAccept");
    let (sid, sender_udp_port, accept_bytes) = match accept_msg {
        ControlMessage::StreamAccept {
            session_id,
            udp_port,
            accept_bytes,
        } => (session_id, udp_port, accept_bytes),
        other => panic!("expected StreamAccept, got {other:?}"),
    };
    assert!(
        viewer_mgr
            .handle_incoming_accept(
                &DeviceId::new("win-sender"),
                sid,
                sender_udp_port,
                &accept_bytes,
            )
            .unwrap()
    );

    // Wait for an initial 640x360 decoded frame.
    // Drain all queued notifications (including high-rate synthetic cursor updates) on every
    // poll so the unbounded channel never builds a backlog faster than a single pop per sleep.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_initial = false;
    while Instant::now() < deadline && !saw_initial {
        while let Ok(ev) = viewer_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev
                && frame.width == 640
                && frame.height == 360
            {
                saw_initial = true;
                break;
            }
        }
        if !saw_initial {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        saw_initial,
        "must decode initial 640x360 frame before resize"
    );

    // A DPI-only change must reach the viewer before any pixel resize.
    *pending_resize.lock().unwrap() = Some((640, 360, Some(2.0)));
    let dpi_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_dpi = false;
    while !saw_dpi {
        while let Ok(ev) = viewer_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev
                && (frame.width, frame.height) == (640, 360)
                && (frame.logical_width, frame.logical_height) == (320, 180)
            {
                saw_dpi = true;
                break;
            }
        }
        if saw_dpi {
            break;
        }
        assert!(
            Instant::now() < dpi_deadline,
            "viewer missed DPI-only update"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Trigger live mid-stream resolution + DPI reconfiguration to 800x450 @ 2.0x.
    *pending_resize.lock().unwrap() = Some((800, 450, Some(2.0)));

    let resize_deadline = Instant::now() + Duration::from_secs(5);
    let mut resized_frame = None;
    while Instant::now() < resize_deadline && resized_frame.is_none() {
        while let Ok(ev) = viewer_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev
                && frame.width == 800
                && frame.height == 450
            {
                resized_frame = Some(frame);
                break;
            }
        }
        if resized_frame.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let frame = resized_frame.expect("viewer must receive live resized 800x450 frame");
    assert_eq!(frame.width, 800);
    assert_eq!(frame.height, 450);
    assert_eq!(frame.logical_width, 400);
    assert_eq!(frame.logical_height, 225);

    stop_sender.cancel();
    viewer_mgr.shutdown_all();
    let _ = sender_thread.join();
}

#[test]
fn mobile_usp_negotiation_gracefully_uses_sharp_desktop_without_hw_video_codecs() {
    let mut mobile_caps = StreamCapabilities::desktop_default();
    mobile_caps.supported_codecs = vec![CodecMode::YCoCgRLossless, CodecMode::BlitOps];
    mobile_caps.supported_modes = vec![StreamMode::SharpDesktop, StreamMode::HybridAdaptive];
    mobile_caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
    mobile_caps.supported_bit_depths = vec![BitDepth::Bit8];
    mobile_caps.supports_ltr_recovery = false;

    // Viewer-side offer builder coerces video modes to SharpDesktop when no HW decoder exists.
    assert_eq!(
        resolve_viewer_offer_mode(StreamMode::HybridAdaptive, &mobile_caps),
        StreamMode::SharpDesktop
    );
    assert_eq!(
        resolve_viewer_offer_mode(StreamMode::UltraLowLatencyVideo, &mobile_caps),
        StreamMode::SharpDesktop
    );
    assert_eq!(
        resolve_viewer_offer_mode(StreamMode::SharpDesktop, &mobile_caps),
        StreamMode::SharpDesktop
    );
    // Desktop capabilities with HW video codecs preserve requested video mode.
    let desktop_caps = StreamCapabilities::desktop_default();
    assert_eq!(
        resolve_viewer_offer_mode(StreamMode::HybridAdaptive, &desktop_caps),
        StreamMode::HybridAdaptive
    );
    assert_eq!(
        resolve_viewer_offer_mode(StreamMode::UltraLowLatencyVideo, &desktop_caps),
        StreamMode::UltraLowLatencyVideo
    );

    let creds = SessionCredentials::new([0x33u8; 32], [0x44u8; 16], 0).unwrap();
    let sender_caps = StreamCapabilities::desktop_default();

    // 1. SharpDesktop offer from mobile negotiates directly with YCoCgRLossless.
    let sharp_cfg = SenderConfig::new(1280, 720, 60, StreamMode::SharpDesktop);
    let mut sharp_offer = build_stream_offer(&sharp_cfg, &creds, 54_001, None).unwrap();
    sharp_offer.capabilities = mobile_caps.clone();
    let accept_sharp = negotiate_sender_stream_accept(&sharp_offer, &sender_caps, 54_002);
    assert!(accept_sharp.accepted, "SharpDesktop must accept cleanly");
    assert_eq!(accept_sharp.selected_mode, StreamMode::SharpDesktop);
    assert_eq!(accept_sharp.selected_video_codec, CodecMode::YCoCgRLossless);

    // 2. Legacy/mobile HybridAdaptive offer with zero HW video codecs falls back to SharpDesktop.
    let hybrid_cfg = SenderConfig::new(1280, 720, 60, StreamMode::HybridAdaptive);
    let mut hybrid_offer = build_stream_offer(&hybrid_cfg, &creds, 54_003, None).unwrap();
    hybrid_offer.capabilities = mobile_caps.clone();
    let accept_hybrid = negotiate_sender_stream_accept(&hybrid_offer, &sender_caps, 54_004);
    assert!(
        accept_hybrid.accepted,
        "HybridAdaptive offer without HW codecs must gracefully negotiate SharpDesktop, got {:?}",
        accept_hybrid.reject_reason
    );
    assert_eq!(accept_hybrid.selected_mode, StreamMode::SharpDesktop);
    assert_eq!(
        accept_hybrid.selected_video_codec,
        CodecMode::YCoCgRLossless
    );

    // 3. UltraLowLatencyVideo offer with zero HW video codecs also falls back to SharpDesktop
    // when the peer supports SharpDesktop / YCoCgRLossless.
    let video_cfg = SenderConfig::new(1280, 720, 60, StreamMode::UltraLowLatencyVideo);
    let mut video_offer = build_stream_offer(&video_cfg, &creds, 54_005, None).unwrap();
    video_offer.capabilities = mobile_caps;
    let accept_video = negotiate_sender_stream_accept(&video_offer, &sender_caps, 54_006);
    assert!(accept_video.accepted);
    assert_eq!(accept_video.selected_mode, StreamMode::SharpDesktop);
    assert_eq!(accept_video.selected_video_codec, CodecMode::YCoCgRLossless);

    // 4. Peer advertising neither common HW video codecs nor SharpDesktop/YCoCgRLossless
    // is still rejected with NoCommonCodec.
    let mut incompatible_caps = StreamCapabilities::desktop_default();
    incompatible_caps.supported_codecs = vec![CodecMode::Av1];
    incompatible_caps.supported_modes = vec![StreamMode::UltraLowLatencyVideo];
    let mut desktop_h264_only = StreamCapabilities::desktop_default();
    desktop_h264_only.supported_codecs = vec![CodecMode::H264, CodecMode::YCoCgRLossless];
    let mut incompat_offer = build_stream_offer(&video_cfg, &creds, 54_007, None).unwrap();
    incompat_offer.capabilities = incompatible_caps;
    let rejected = negotiate_sender_stream_accept(&incompat_offer, &desktop_h264_only, 54_008);
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reject_reason,
        Some(StreamRejectReason::NoCommonCodec)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn usp_p0_p1_bitrate_pacer_slices_and_444_negotiation_invariants() {
    // 1. Recommended LAN initial bitrate scales cleanly with pixel rate & chroma.
    let br_1080p_420 = recommended_lan_initial_bitrate_bps(1920, 1080, 60, ChromaFormat::Yuv420);
    let br_1080p_444 = recommended_lan_initial_bitrate_bps(1920, 1080, 60, ChromaFormat::Yuv444);
    let br_4k_420 = recommended_lan_initial_bitrate_bps(3840, 2160, 60, ChromaFormat::Yuv420);
    assert!(br_1080p_420 >= 12_000_000);
    assert!(br_1080p_444 > br_1080p_420);
    assert!(br_4k_420 > br_1080p_420);

    // 2. Production LAN keeps direct wire-speed TX (avoids self-inflicted OWD vs 500 us LAN
    //    CC budget), while WAN relay enables burst-smoothing pacer + raised 32 Mbps ceiling
    //    and starts low-RTT (<40 ms) P2P WAN links at 12 Mbps.
    let mut scfg = SenderConfig::new(1920, 1080, 60, StreamMode::HybridAdaptive);
    configure_production_sender(&mut scfg);
    assert!(!scfg.enable_pacer);
    assert_eq!(scfg.preferred_slices_per_frame, 1);
    let mut wan_cfg = scfg;
    configure_wan_relay_sender(&mut wan_cfg, 25_000, None);
    assert!(wan_cfg.enable_pacer);
    assert_eq!(
        wan_cfg.cc.initial_bitrate_bps,
        WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS
    );
    assert_eq!(wan_cfg.cc.max_bitrate_bps, WAN_RELAY_MAX_BITRATE_BPS);

    // 3. Even when BOTH peers advertise `[Yuv444, Yuv420]`, negotiating H.264 must clamp
    //    chroma strictly to `Yuv420` (reserving 4:4:4 for HEVC / AV1).
    let creds = SessionCredentials::new([0x55u8; 32], [0x66u8; 16], 0).unwrap();
    let mut offer = build_stream_offer(&scfg, &creds, 55_001, None).unwrap();
    offer.capabilities.supported_codecs = vec![CodecMode::Hevc, CodecMode::H264];
    offer.capabilities.supported_chroma_formats = vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
    let mut h264_both_444_caps = StreamCapabilities::desktop_default();
    h264_both_444_caps.supported_codecs = vec![CodecMode::H264];
    h264_both_444_caps.supported_chroma_formats = vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
    let accept = negotiate_sender_stream_accept(&offer, &h264_both_444_caps, 55_002);
    assert!(accept.accepted);
    assert_eq!(accept.selected_video_codec, CodecMode::H264);
    assert_eq!(
        accept.selected_chroma,
        ChromaFormat::Yuv420,
        "H.264 negotiation must clamp to Yuv420 even when both peers advertise Yuv444"
    );
    // WAN / QUIC fallback sessions must also clamp HEVC chroma to Yuv420 so frames stay
    // compact and Metal CAS sharpening stays enabled while SettleRefine sharpens static text.
    let mut quic_offer = offer.clone();
    quic_offer.sender_udp_port = 0;
    let mut hevc_both_444_caps = StreamCapabilities::desktop_default();
    hevc_both_444_caps.supported_codecs = vec![CodecMode::Hevc];
    hevc_both_444_caps.supported_chroma_formats = vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
    let quic_accept = negotiate_sender_stream_accept(&quic_offer, &hevc_both_444_caps, 0);
    assert!(quic_accept.accepted);
    assert_eq!(
        quic_accept.selected_transport,
        TransportMode::QuicDatagramFallback
    );
    assert_eq!(
        quic_accept.selected_chroma,
        ChromaFormat::Yuv420,
        "WAN/QUIC sessions must clamp HEVC chroma to Yuv420 even when both peers advertise 4:4:4"
    );
    // Late UDP bind failure -> fallback with both peers advertising HEVC 4:4:4 must still
    // clamp chroma to Yuv420, switch to WanRelay CC, and tune pacer to WAN initial rate!
    let mut udp_offer = offer.clone();
    udp_offer.initial_bitrate_kbps = 12_000;
    let mut late_accept = negotiate_sender_stream_accept(&udp_offer, &hevc_both_444_caps, 55_002);
    assert_eq!(late_accept.selected_transport, TransportMode::RawUdp);
    assert_eq!(late_accept.selected_chroma, ChromaFormat::Yuv444);
    let mut late_cfg = SenderConfig::new(2560, 1440, 60, StreamMode::HybridAdaptive);
    configure_production_sender(&mut late_cfg);
    let fallback_pacer = MicrosecondPacer::new(10_000_000, WAN_RELAY_PACER_BURST_US);
    let effective_bps = apply_resolved_sender_transport_policy(
        &mut late_accept,
        &mut late_cfg,
        true,
        2560,
        1440,
        60,
        udp_offer.initial_bitrate_kbps,
        Some(&fallback_pacer),
    );
    assert_eq!(late_accept.selected_chroma, ChromaFormat::Yuv420);
    assert_eq!(late_cfg.cc.profile, LinkProfile::WanRelay);
    assert_eq!(effective_bps, 12_000_000);
    assert_eq!(fallback_pacer.target_bps(), 15_000_000);
    assert_eq!(offer.preferred_slices_per_frame, 1);

    // Idle desktop GPU->CPU transition (with invalidated compositor_rgba_dims = (0, 0)) must
    // lazily repopulate the lossless scratch and support multiple successive CPU target sizes.
    let comp_bgra = vec![0x88u8; 640 * 360 * 4];
    let dummy_surf: Arc<dyn unbezel_stream_hw::FrameSurface> =
        Arc::new(CpuFrameSurface::from_bgra(640, 360, comp_bgra.clone()).unwrap());
    let mut idle_px = PresentedPixels {
        revision: 0,
        frame_id: 1,
        width: 640,
        height: 360,
        rgba_width: 0,
        rgba_height: 0,
        rgba: Arc::from([]),
        gpu_surface: Some(dummy_surf),
        from_desktop_compositor: true,
    };
    let mut comp_rgba_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
    let mut comp_rgba_dims = (0u32, 0u32);
    let mut pool = RgbaFramePool::new();
    let mut vid_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
    let mut scaler = RgbaScaleScratch::new();
    let mut gpu_zero_copy = true;
    let mut gpu_cas_active = true;
    assert!(refresh_idle_presented_pixels(
        &mut idle_px,
        Some(UspViewerPresentation::CpuScaled {
            width: 480,
            height: 270,
        }),
        Some((480, 270)),
        Some(&comp_bgra),
        &mut comp_rgba_scratch,
        &mut comp_rgba_dims,
        &mut pool,
        &mut vid_scratch,
        &mut scaler,
        &mut gpu_zero_copy,
        &mut gpu_cas_active,
    ));
    assert!(idle_px.gpu_surface.is_none());
    assert!(!gpu_zero_copy);
    assert!(!gpu_cas_active);
    assert_eq!((idle_px.rgba_width, idle_px.rgba_height), (480, 270));
    assert_eq!(comp_rgba_dims, (640, 360));
    // Second successive CPU window resize while still idle must rescale cleanly!
    assert!(refresh_idle_presented_pixels(
        &mut idle_px,
        Some(UspViewerPresentation::CpuScaled {
            width: 320,
            height: 180,
        }),
        Some((320, 180)),
        Some(&comp_bgra),
        &mut comp_rgba_scratch,
        &mut comp_rgba_dims,
        &mut pool,
        &mut vid_scratch,
        &mut scaler,
        &mut gpu_zero_copy,
        &mut gpu_cas_active,
    ));
    assert!(!gpu_zero_copy);
    assert!(!gpu_cas_active);
    assert_eq!((idle_px.rgba_width, idle_px.rgba_height), (320, 180));

    // 4. Local capability advertisement only puts Yuv444 ahead of Yuv420 when HEVC HW 4:4:4 is ready.
    let caps = local_usp_capabilities();
    let has_hevc = caps.supported_codecs.contains(&CodecMode::Hevc);
    if has_hevc && unbezel_stream_hw::has_hardware_hevc_444_encoder() {
        assert_eq!(
            caps.supported_chroma_formats.first().copied(),
            Some(ChromaFormat::Yuv444)
        );
    } else {
        assert_eq!(
            caps.supported_chroma_formats.first().copied(),
            Some(ChromaFormat::Yuv420)
        );
    }

    // 5. Coalescing early captures preserves damage rectangles and drops stale move rects.
    let s1 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![0u8; 64 * 64 * 4]).unwrap());
    let s2 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![1u8; 64 * 64 * 4]).unwrap());
    let r1 = unbezel_stream_hw::DirtyRect::new(0, 0, 16, 16);
    let r2 = unbezel_stream_hw::DirtyRect::new(32, 32, 16, 16);
    let f1 = CapturedFrame {
        frame_id: 1,
        capture_ts_us: 1_000,
        width: 64,
        height: 64,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: vec![r1],
        move_rects: Vec::new(),
        surface: s1,
        is_idle: false,
    };
    let f2 = CapturedFrame {
        frame_id: 2,
        capture_ts_us: 9_000,
        width: 64,
        height: 64,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: vec![r2],
        move_rects: Vec::new(),
        surface: s2,
        is_idle: false,
    };
    let merged = merge_coalesced_frame(f1, f2);
    assert_eq!(merged.frame_id, 2);
    assert!(merged.dirty_rects.contains(&r1));
    assert!(merged.dirty_rects.contains(&r2));
    assert!(!merged.is_idle);

    // Coalescing a real frame update with a subsequent idle DXGI pointer frame (empty
    // `dirty_rects`, `is_idle = true`) must NOT drop the earlier change as idle.
    let s3 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![2u8; 64 * 64 * 4]).unwrap());
    let pointer_idle = CapturedFrame {
        frame_id: 3,
        capture_ts_us: 14_000,
        width: 64,
        height: 64,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: Vec::new(),
        move_rects: Vec::new(),
        surface: s3,
        is_idle: true,
    };
    let merged_ptr = merge_coalesced_frame(merged, pointer_idle);
    assert!(
        !merged_ptr.is_idle,
        "coalescing non-idle update with idle DXGI pointer frame must stay non-idle"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn viewer_scaler_handles_passthrough_upscale_downscale_odd_edges_and_clamping() {
    let mut scratch = RgbaScaleScratch::default();

    // 1. 1:1 passthrough copies RGB verbatim and guarantees opaque alpha (0xFF).
    let src_1to1 = vec![10, 20, 30, 0, 40, 50, 60, 128, 70, 80, 90, 255, 1, 2, 3, 7];
    let mut dst_1to1 = vec![0u8; src_1to1.len()];
    scratch.scale_rgba_opaque_into(&src_1to1, 2, 2, &mut dst_1to1, 2, 2);
    assert_eq!(
        dst_1to1,
        vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255
        ]
    );

    // 2. Solid color stays bit-exact across exact 2:1 box, >2x pyramid+bilinear, odd dims,
    //    asymmetric ratios, 1x1 corners, and upscales.
    let solid_px = [0x37u8, 0x9Au8, 0xE2u8, 0x00u8];
    for (sw, sh, dw, dh) in [
        (64u32, 36u32, 32u32, 18u32), // exact 2:1 box
        (256, 144, 64, 36),           // 4:1 box pyramid
        (384, 216, 111, 63),          // >3x box + bilinear
        (3, 3, 1, 1),                 // odd 3x3 -> 1x1
        (7, 5, 3, 2),                 // odd -> odd/even
        (101, 57, 33, 19),            // odd >2x downscale
        (33, 19, 101, 57),            // odd upscale
        (200, 40, 50, 40),            // horizontal-only >2x downscale
        (40, 200, 40, 50),            // vertical-only >2x downscale
        (1, 1, 17, 13),               // 1x1 upscale
        (17, 13, 1, 1),               // -> 1x1 downscale
    ] {
        let src: Vec<u8> = solid_px
            .iter()
            .copied()
            .cycle()
            .take((sw * sh * 4) as usize)
            .collect();
        let mut dst = vec![0u8; (dw * dh * 4) as usize];
        scratch.scale_rgba_opaque_into(&src, sw, sh, &mut dst, dw, dh);
        for px in dst.as_chunks::<4>().0 {
            assert_eq!(
                *px,
                [0x37, 0x9A, 0xE2, 0xFF],
                "solid color drift at {sw}x{sh} -> {dw}x{dh}: got {px:?}"
            );
        }
    }

    // 3. Upscaling a 2-pixel horizontal ramp [0, 255] -> 6 pixels uses smooth bilinear
    //    interpolation (intermediate grey values, NOT jagged nearest-neighbor repeats).
    let ramp_src = vec![0, 0, 0, 255, 255, 255, 255, 255];
    let mut ramp_dst = vec![0u8; 6 * 4];
    scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut ramp_dst, 6, 1);
    let reds: Vec<u8> = ramp_dst.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
    assert_eq!(reds[0], 0);
    assert_eq!(reds[5], 255);
    assert!(
        reds.windows(2).all(|w| w[0] <= w[1]),
        "upscaled ramp must be monotonic: {reds:?}"
    );
    assert!(
        reds.iter().any(|&v| v > 20 && v < 235),
        "upscaling must interpolate smoothly (not nearest-neighbor): {reds:?}"
    );

    // 4. Heavy >2x downscale averages high-frequency 1px checkerboard smoothly (~128)
    //    instead of aliasing to all-0 or all-255.
    let mut checker = vec![0u8; 128 * 128 * 4];
    for y in 0..128usize {
        for x in 0..128usize {
            let v = if ((x + y) & 1) == 0 { 0u8 } else { 255u8 };
            let off = (y * 128 + x) * 4;
            checker[off..off + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    let mut down = vec![0u8; 30 * 30 * 4];
    scratch.scale_rgba_opaque_into(&checker, 128, 128, &mut down, 30, 30);
    for px in down.as_chunks::<4>().0 {
        assert!(
            (118..=138).contains(&px[0]) && px[3] == 0xFF,
            "4.2x checkerboard downscale must anti-alias near 128, got {px:?}"
        );
    }

    // 5. Degenerate zero or undersized buffers are safe no-ops without panicking.
    let mut tiny = vec![0xAAu8; 4];
    scratch.scale_rgba_opaque_into(&[], 0, 10, &mut tiny, 1, 1);
    scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut [], 6, 1);
    scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut tiny, 6, 1);
    assert_eq!(tiny, vec![0xAAu8; 4]);

    // 6. Multithreaded large-frame path (>= PARALLEL_SCALE_MIN_PIXELS) produces exact results.
    let big_w = 1280u32;
    let big_h = 720u32;
    let mut big_src = vec![0u8; (big_w * big_h * 4) as usize];
    for y in 0..big_h as usize {
        let g = ((y * 255) / (big_h as usize - 1)) as u8;
        for x in 0..big_w as usize {
            let r = ((x * 255) / (big_w as usize - 1)) as u8;
            let off = (y * big_w as usize + x) * 4;
            big_src[off..off + 4].copy_from_slice(&[r, g, 96, 255]);
        }
    }
    let mut big_dst = vec![0u8; 800 * 450 * 4];
    scratch.scale_rgba_opaque_into(&big_src, big_w, big_h, &mut big_dst, 800, 450);
    assert_eq!(big_dst[0..4], [0, 0, 96, 255]);
    let last_off = (800 * 450 - 1) * 4;
    assert_eq!(big_dst[last_off..last_off + 4], [255, 255, 96, 255]);
    let mid_off = (225 * 800 + 400) * 4;
    assert!((120..=135).contains(&big_dst[mid_off]));
    assert!((120..=135).contains(&big_dst[mid_off + 1]));
    assert_eq!(big_dst[mid_off + 2], 96);
    assert_eq!(big_dst[mid_off + 3], 255);
}

#[test]
fn viewer_target_px_packing_clamping_and_aspect_resolution() {
    assert_eq!(pack_viewer_target_px(None), 0);
    assert_eq!(unpack_viewer_target_px(0), None);
    assert_eq!(pack_viewer_target_px(Some((0, 1080))), 0);
    assert_eq!(pack_viewer_target_px(Some((1920, 0))), 0);

    // Normal round-trip.
    let packed = pack_viewer_target_px(Some((1680, 945)));
    assert_eq!(unpack_viewer_target_px(packed), Some((1680, 945)));

    // Lower clamp to MIN_VIEWER_TARGET_DIM.
    assert_eq!(
        unpack_viewer_target_px(pack_viewer_target_px(Some((4, 8)))),
        Some((MIN_VIEWER_TARGET_DIM, MIN_VIEWER_TARGET_DIM))
    );

    // Upper clamp + pixel budget enforcement.
    let clamped = unpack_viewer_target_px(pack_viewer_target_px(Some((20_000, 20_000))))
        .expect("clamped target");
    assert!(clamped.0 <= MAX_VIEWER_TARGET_DIM && clamped.1 <= MAX_VIEWER_TARGET_DIM);
    assert!(u64::from(clamped.0) * u64::from(clamped.1) <= MAX_VIEWER_TARGET_PIXELS);

    // Exact 1:1 source match -> None (passthrough).
    assert_eq!(
        resolve_viewer_scale_target(3840, 2160, Some((3840, 2160))),
        None
    );
    // Aspect-matched downscale & upscale preserve exact target dims (including +/- 2 px rounding).
    assert_eq!(
        resolve_viewer_scale_target(3840, 2160, Some((1680, 946))),
        Some((1680, 946))
    );
    assert_eq!(
        resolve_viewer_scale_target(1920, 1080, Some((2560, 1440))),
        Some((2560, 1440))
    );
    // Stale landscape target against a portrait phone source fits cleanly without stretching.
    let fitted = resolve_viewer_scale_target(1080, 2400, Some((1104, 621))).expect("portrait fit");
    assert_eq!(fitted, (279, 621));
}

#[test]
#[allow(clippy::too_many_lines)]
fn read_surface_rgba_for_viewer_prefers_hardware_scaled_readback_and_falls_back_cleanly() {
    #[derive(Debug)]
    struct MockScaledSurface {
        width: u32,
        height: u32,
        hw_scale_supported: bool,
        scaled_calls: AtomicUsize,
        full_calls: AtomicUsize,
    }

    impl unbezel_stream_hw::FrameSurface for MockScaledSurface {
        fn width(&self) -> u32 {
            self.width
        }
        fn height(&self) -> u32 {
            self.height
        }
        fn pixel_format(&self) -> PixelFormat {
            PixelFormat::Bgra8
        }
        fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
            unbezel_stream_hw::NativeSurfaceHandle::CpuBuffer
        }
        fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            self.full_calls.fetch_add(1, Ordering::Relaxed);
            for px in dst.as_chunks_mut::<4>().0 {
                *px = [0x33, 0x22, 0x11, 0x00];
            }
            Ok(())
        }
        fn read_rgba_scaled_into(&self, dst_w: u32, dst_h: u32, dst: &mut [u8]) -> HwResult<bool> {
            self.scaled_calls.fetch_add(1, Ordering::Relaxed);
            if !self.hw_scale_supported {
                return Ok(false);
            }
            let len = (dst_w as usize) * (dst_h as usize) * 4;
            for px in dst[..len].as_chunks_mut::<4>().0 {
                // Deliberately return alpha=0 to verify viewer path forces opaque 0xFF.
                *px = [0x44, 0x55, 0x66, 0x00];
            }
            Ok(true)
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let mut pool = RgbaFramePool::new();
    let mut src_scratch = Arc::new(Vec::new());
    let mut scale_scratch = RgbaScaleScratch::default();

    // 1. Hardware scaled readback succeeds -> zero full-res readback, opaque RGBA output.
    let hw_surf = MockScaledSurface {
        width: 128,
        height: 72,
        hw_scale_supported: true,
        scaled_calls: AtomicUsize::new(0),
        full_calls: AtomicUsize::new(0),
    };
    let (buf, rw, rh) = read_surface_rgba_for_viewer(
        &hw_surf,
        128,
        72,
        Some((64, 36)),
        None,
        None,
        &mut pool,
        &mut src_scratch,
        &mut scale_scratch,
    );
    let buf = buf.expect("hw scaled buffer");
    assert_eq!((rw, rh), (64, 36));
    assert_eq!(buf.len(), 64 * 36 * 4);
    assert_eq!(&buf[..4], &[0x44, 0x55, 0x66, 0xFF]);
    assert_eq!(hw_surf.scaled_calls.load(Ordering::Relaxed), 1);
    assert_eq!(hw_surf.full_calls.load(Ordering::Relaxed), 0);

    // 2. Active hybrid ROI mask composites sharp source tiles before CPU scaling.
    let sharp_overlay = vec![0xEEu8; 128 * 72 * 4];
    let mask = vec![0u8; 2 * 2]; // all sharp tiles
    let (roi_buf, rw, rh) = read_surface_rgba_for_viewer(
        &hw_surf,
        128,
        72,
        Some((64, 36)),
        Some(&sharp_overlay),
        Some((&mask, 2, 2, 64)),
        &mut pool,
        &mut src_scratch,
        &mut scale_scratch,
    );
    let roi_buf = roi_buf.expect("roi composited scaled buffer");
    assert_eq!((rw, rh), (64, 36));
    assert_eq!(&roi_buf[..4], &[0xEE, 0xEE, 0xEE, 0xFF]);
    assert_eq!(hw_surf.full_calls.load(Ordering::Relaxed), 1);

    // 3. Hardware scaled readback unsupported (Ok(false)) -> clean fallback to CPU scaler.
    let sw_surf = MockScaledSurface {
        width: 128,
        height: 72,
        hw_scale_supported: false,
        scaled_calls: AtomicUsize::new(0),
        full_calls: AtomicUsize::new(0),
    };
    let (fb_buf, rw, rh) = read_surface_rgba_for_viewer(
        &sw_surf,
        128,
        72,
        Some((64, 36)),
        None,
        None,
        &mut pool,
        &mut src_scratch,
        &mut scale_scratch,
    );
    let fb_buf = fb_buf.expect("cpu fallback scaled buffer");
    assert_eq!((rw, rh), (64, 36));
    assert_eq!(fb_buf.len(), 64 * 36 * 4);
    // BGRA [0x33, 0x22, 0x11] -> RGBA [0x11, 0x22, 0x33, 0xFF]
    assert_eq!(&fb_buf[..4], &[0x11, 0x22, 0x33, 0xFF]);
    assert_eq!(sw_surf.scaled_calls.load(Ordering::Relaxed), 1);
    assert_eq!(sw_surf.full_calls.load(Ordering::Relaxed), 1);
}

#[test]
#[allow(clippy::too_many_lines)]
fn receiver_worker_pre_scales_desktop_frames_and_resizes_live_while_preserving_source_dims() {
    use unbezel_stream::{HybridFrameView, HybridPixelFormat, MediaDatagramTransport};
    use unbezel_stream_transport::{
        QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback, TransportError,
    };

    #[derive(Debug)]
    struct LoopWire {
        tx: std::sync::mpsc::Sender<Bytes>,
        rx: OrderedMutex<std::sync::mpsc::Receiver<Bytes>>,
    }
    impl QuicDatagramBackend for LoopWire {
        fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
            self.tx.send(data).map_err(|_| TransportError::Closed)
        }
        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
            match rx.try_recv() {
                Ok(data) => Ok(Some(data)),
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(TransportError::Closed),
            }
        }
        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
            match rx.recv_timeout(timeout) {
                Ok(data) => Ok(Some(data)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(TransportError::Closed),
            }
        }
        fn max_datagram_size(&self) -> usize {
            1500
        }
        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
        }
        fn close(&self) {}
    }

    let (a_tx, b_rx) = std::sync::mpsc::channel();
    let (b_tx, a_rx) = std::sync::mpsc::channel();
    let client = LoopWire {
        tx: a_tx,
        rx: OrderedMutex::new(a_rx, LockRank::LEAF, "scale_test::a_rx"),
    };
    let peer = LoopWire {
        tx: b_tx,
        rx: OrderedMutex::new(b_rx, LockRank::LEAF, "scale_test::b_rx"),
    };
    let wire = |end: LoopWire| -> Arc<dyn MediaDatagramTransport> {
        Arc::new(QuicDatagramFallback::new(
            end,
            QuicDatagramConfig::default(),
            None,
        ))
    };

    let mode = StreamMode::SharpDesktop;
    let mut sender = UspSender::with_transport(
        SenderConfig::new(128, 72, 60, mode),
        wire(client),
        None,
        None,
    )
    .unwrap();
    let mut cfg = ReceiverConfig::new(128, 72, 60, mode);
    cfg.max_symbol_bytes = 1500;
    cfg.reassembler_slots = 8;
    let receiver = UspReceiver::with_transport(cfg, wire(peer), None).unwrap();

    let target_px = Arc::new(AtomicU64::new(pack_viewer_target_px(Some((64, 36)))));
    let stop = Arc::new(WorkerStop::default());
    let (notify_tx, mut events) = mpsc::unbounded_channel();
    let worker = spawn_receiver_worker(ReceiverWorkerArgs {
        request_id: 7,
        session_id: 7,
        target: None,
        mode,
        codec_label: "desktop".to_owned(),
        chroma: ChromaFormat::Yuv420,
        transport_kind: TransportKind::QuicDatagram,
        logical_width: 128,
        logical_height: 72,
        display_index: 0,
        logical_origin_x: 0.0,
        logical_origin_y: 0.0,
        target_fps: 60,
        audio_enabled: false,
        audio_muted: Arc::new(AtomicBool::new(false)),
        audio_sink: None,
        receiver,
        rtt_us: Arc::new(AtomicU64::new(0)),
        offer_started_at: Instant::now(),
        accept_received_at: Instant::now(),
        offer_to_accept_ms: 0,
        receiver_decoder_setup_ms: 0,
        decoder_cache_slot: None,
        presentation_reader: None,
        target_px_override: Some(Arc::clone(&target_px)),
        first_frame_received: Arc::new(AtomicBool::new(false)),
        finished: Arc::new(AtomicBool::new(false)),
        diag: Arc::new(UspDiagnosticsRegistry::new()),
        log_store: None,
        stop: Arc::clone(&stop),
        active_workers: Arc::new(AtomicUsize::new(0)),
        notify_tx,
    })
    .unwrap();

    let mut next_frame = || {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            while let Ok(ev) = events.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev {
                    return Some(frame);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    };

    // Solid BGRA [0x90, 0x50, 0x20, 0xFF] -> RGBA [0x20, 0x50, 0x90, 0xFF].
    let mut pixels = vec![0u8; 128 * 72 * 4];
    for px in pixels.as_chunks_mut::<4>().0 {
        *px = [0x90, 0x50, 0x20, 0xFF];
    }
    let view = HybridFrameView::new(&pixels, 128, 72, HybridPixelFormat::Bgra8).unwrap();
    sender.send_desktop_frame(view, &[], 101).unwrap();

    // 1. Initial frame is pre-scaled to 64x36 while preserving source 128x72 dimensions.
    let first = next_frame().expect("scaled initial desktop frame");
    assert_eq!((first.width, first.height), (128, 72));
    assert_eq!((first.logical_width, first.logical_height), (128, 72));
    assert_eq!((first.rgba_width, first.rgba_height), (64, 36));
    assert_eq!(
        (
            first.telemetry.presented_width,
            first.telemetry.presented_height
        ),
        (64, 36)
    );
    assert_eq!(first.rgba.len(), 64 * 36 * 4);
    assert_eq!(&first.rgba[..4], &[0x20, 0x50, 0x90, 0xFF]);

    // 2. Resizing the viewer target while static/idle re-scales from lossless compositor to 192x108.
    target_px.store(pack_viewer_target_px(Some((192, 108))), Ordering::Release);
    let resized = next_frame().expect("idle-resized desktop frame");
    assert_eq!((resized.width, resized.height), (128, 72));
    assert_eq!((resized.rgba_width, resized.rgba_height), (192, 108));
    assert_eq!(resized.rgba.len(), 192 * 108 * 4);
    assert_eq!(&resized.rgba[..4], &[0x20, 0x50, 0x90, 0xFF]);

    stop.cancel();
    worker.join().unwrap();
}

#[test]
fn merge_coalesced_frame_preserves_dxgi_move_destinations_and_full_damage() {
    use unbezel_stream_hw::{DirtyRect, MoveRect};

    let make_frame = |frame_id: u64,
                      w: u32,
                      h: u32,
                      dirty: Vec<DirtyRect>,
                      moves: Vec<MoveRect>,
                      is_idle: bool| {
        CapturedFrame {
            frame_id,
            capture_ts_us: frame_id * 1_000,
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: dirty,
            move_rects: moves,
            surface: Arc::new(
                CpuFrameSurface::from_bgra(w, h, vec![0u8; (w * h * 4) as usize]).unwrap(),
            ),
            is_idle,
        }
    };

    // 1. Distinct dirty rects and DXGI move rects on both frames: all move destinations
    //    must be folded into `dirty_rects` before clearing `move_rects`.
    let r1 = DirtyRect::new(0, 0, 16, 16);
    let m1 = MoveRect {
        src_x: 0,
        src_y: 16,
        dst_x: 0,
        dst_y: 32,
        width: 32,
        height: 16,
    };
    let r2 = DirtyRect::new(48, 0, 16, 16);
    let m2 = MoveRect {
        src_x: 16,
        src_y: 16,
        dst_x: 16,
        dst_y: 48,
        width: 32,
        height: 16,
    };
    let m_empty = MoveRect {
        src_x: 0,
        src_y: 0,
        dst_x: 0,
        dst_y: 0,
        width: 0,
        height: 16,
    };
    let f1 = make_frame(1, 64, 64, vec![r1], vec![m1, m_empty], false);
    let f2 = make_frame(2, 64, 64, vec![r2], vec![m2], false);
    let merged = merge_coalesced_frame(f1, f2);
    assert!(merged.move_rects.is_empty());
    assert!(!merged.is_idle);
    assert!(merged.dirty_rects.contains(&r1));
    assert!(merged.dirty_rects.contains(&r2));
    assert!(merged.dirty_rects.contains(&DirtyRect::new(0, 32, 32, 16)));
    assert!(merged.dirty_rects.contains(&DirtyRect::new(16, 48, 32, 16)));
    assert_eq!(merged.dirty_rects.len(), 4);

    // 2. Pure DXGI scroll (empty dirty_rects, non-empty move_rects) coalesced with an idle
    //    DXGI pointer frame must keep non-idle status and preserve the moved destination rect.
    let scroll_only = make_frame(
        3,
        64,
        64,
        Vec::new(),
        vec![MoveRect {
            src_x: 0,
            src_y: 0,
            dst_x: 0,
            dst_y: 16,
            width: 64,
            height: 48,
        }],
        false,
    );
    let idle_ptr = make_frame(4, 64, 64, Vec::new(), Vec::new(), true);
    let merged_scroll = merge_coalesced_frame(scroll_only, idle_ptr);
    assert!(!merged_scroll.is_idle);
    assert!(merged_scroll.move_rects.is_empty());
    assert_eq!(
        merged_scroll.dirty_rects,
        vec![DirtyRect::new(0, 16, 64, 48)]
    );

    // 3. Non-idle full-frame damage (empty dirty_rects AND empty move_rects) on either frame
    //    must stay full-frame damage (empty dirty_rects, empty move_rects, non-idle).
    let full_prev = make_frame(5, 64, 64, Vec::new(), Vec::new(), false);
    let partial_newer = make_frame(6, 64, 64, vec![r2], vec![m2], false);
    let m_full_a = merge_coalesced_frame(full_prev, partial_newer);
    assert!(!m_full_a.is_idle);
    assert!(m_full_a.dirty_rects.is_empty());
    assert!(m_full_a.move_rects.is_empty());

    let partial_prev = make_frame(7, 64, 64, vec![r1], vec![m1], false);
    let full_newer = make_frame(8, 64, 64, Vec::new(), Vec::new(), false);
    let m_full_b = merge_coalesced_frame(partial_prev, full_newer);
    assert!(!m_full_b.is_idle);
    assert!(m_full_b.dirty_rects.is_empty());
    assert!(m_full_b.move_rects.is_empty());

    // 4. Dimension change resets to non-idle full-frame damage.
    let resized = merge_coalesced_frame(
        make_frame(9, 64, 64, vec![r1], Vec::new(), false),
        make_frame(10, 128, 64, vec![r2], vec![m2], true),
    );
    assert!(!resized.is_idle);
    assert!(resized.dirty_rects.is_empty());
    assert!(resized.move_rects.is_empty());
}

#[test]
#[allow(clippy::too_many_lines)]
fn decode_backpressure_skip_preserves_disjoint_dirty_edits_and_recovers_on_static_idle() {
    use unbezel_stream::MediaDatagramTransport;
    use unbezel_stream_hw::DirtyRect;
    use unbezel_stream_proto::{
        FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags, HEADER_LEN, PacketFlags, PacketHeader,
        PacketType, encode_feedback_ack_into, encode_header_into,
    };
    use unbezel_stream_transport::{
        QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback, TransportError,
    };

    #[derive(Debug)]
    struct LoopWire {
        tx: std::sync::mpsc::Sender<Bytes>,
        rx: OrderedMutex<std::sync::mpsc::Receiver<Bytes>>,
    }
    impl QuicDatagramBackend for LoopWire {
        fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
            self.tx.send(data).map_err(|_| TransportError::Closed)
        }
        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
            match rx.try_recv() {
                Ok(data) => Ok(Some(data)),
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(TransportError::Closed),
            }
        }
        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
            match rx.recv_timeout(timeout) {
                Ok(data) => Ok(Some(data)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(TransportError::Closed),
            }
        }
        fn max_datagram_size(&self) -> usize {
            1500
        }
        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
        }
        fn close(&self) {}
    }

    fn paint_rect(buf: &mut [u8], width: u32, rect: DirtyRect, bgra: [u8; 4]) {
        for y in rect.y..(rect.y + rect.height) {
            for x in rect.x..(rect.x + rect.width) {
                let off = ((y * width + x) as usize) * 4;
                buf[off..off + 4].copy_from_slice(&bgra);
            }
        }
    }

    fn send_backpressure_acks(tx: &std::sync::mpsc::Sender<Bytes>) {
        // Two `FeedbackAck` datagrams with `decode_queue_depth = 6` raise `UspCc`'s
        // `recommended_fps_divisor` from 1 -> 2 so every odd capture is skipped.
        for seq in 1u16..=2 {
            let ack = FeedbackAck {
                highest_packet_seq: seq,
                decode_queue_depth: 6,
                flags: FeedbackFlags::NONE,
                echo_capture_ts_us: u32::from(seq) * 1_000,
                sack_bitmap: u64::MAX,
                owd_gradient_us: 0,
                ltr_frame_id: 0,
                ltr_slot_id: 0xFF,
                recv_rate_kbps: 20_000,
            };
            let mut pkt = vec![0u8; HEADER_LEN + FEEDBACK_ACK_LEN];
            let hdr = PacketHeader::new(
                PacketType::FeedbackAck,
                PacketFlags::EMPTY,
                0,
                0,
                0,
                CodecMode::RawControl,
                seq,
                u32::from(seq),
                0,
                1,
                0,
                u32::from(seq) * 1_000,
            );
            encode_header_into(&hdr, &mut pkt[..HEADER_LEN]).unwrap();
            encode_feedback_ack_into(&ack, &mut pkt[HEADER_LEN..]).unwrap();
            tx.send(Bytes::from(pkt)).unwrap();
        }
    }

    #[derive(Debug)]
    struct ScriptedCapture {
        frames: std::collections::VecDeque<CapturedFrame>,
        idle_timeouts_before_stop: usize,
        stop: Arc<AtomicBool>,
    }
    impl VideoCaptureSource for ScriptedCapture {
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
            if let Some(frame) = self.frames.pop_front() {
                return Ok(frame);
            }
            if self.idle_timeouts_before_stop > 0 {
                self.idle_timeouts_before_stop -= 1;
                return Err(HwError::Timeout("static idle".into()));
            }
            self.stop.store(true, Ordering::Relaxed);
            Err(HwError::Timeout("done".into()))
        }
    }

    const W: u32 = 128;
    const H: u32 = 64;
    let bg = [0x20u8, 0x20, 0x20, 0xFF];
    let r0 = DirtyRect::new(0, 32, 16, 16);
    let r1 = DirtyRect::new(0, 0, 32, 32);
    let r2 = DirtyRect::new(64, 0, 32, 32);
    let r0_color = [0xCCu8, 0x88, 0x11, 0xFF];
    let r1_color = [0x00u8, 0x00, 0xEE, 0xFF];
    let r2_color = [0x00u8, 0xDD, 0x00, 0xFF];

    let run_case = |include_second_edit: bool, idle_timeouts: usize| -> (Vec<u8>, u64, u32) {
        let (a_tx, b_rx) = std::sync::mpsc::channel();
        let (b_tx, a_rx) = std::sync::mpsc::channel();
        send_backpressure_acks(&b_tx);

        let wire = |tx, rx, name| -> Arc<dyn MediaDatagramTransport> {
            Arc::new(QuicDatagramFallback::new(
                LoopWire {
                    tx,
                    rx: OrderedMutex::new(rx, LockRank::LEAF, name),
                },
                QuicDatagramConfig::default(),
                None,
            ))
        };
        // Keep `sender_wire` alive past `run_sender_loop` so both channel endpoints stay open
        // while `receiver.poll_frame` drains buffered frames and emits feedback ACKs.
        let sender_wire = wire(a_tx, a_rx, "bp_test::a_rx");
        let mut scfg = SenderConfig::new(W, H, 240, StreamMode::SharpDesktop);
        scfg.max_fec_parity_m = 0;
        let mut sender =
            UspSender::with_transport(scfg, Arc::clone(&sender_wire), None, None).unwrap();
        let ack_count = sender.poll_feedback().expect("poll backpressure ACKs");
        assert_eq!(
            ack_count, 2,
            "sender must ingest both backpressure FeedbackAcks"
        );
        assert_eq!(
            sender.recommended_fps_divisor(),
            2,
            "decode_queue_depth=6 must activate fps divisor = 2"
        );
        let mut rcfg = ReceiverConfig::new(W, H, 240, StreamMode::SharpDesktop);
        rcfg.max_symbol_bytes = 1500;
        rcfg.reassembler_slots = 16;
        let mut receiver =
            UspReceiver::with_transport(rcfg, wire(b_tx, b_rx, "bp_test::b_rx"), None).unwrap();

        // F1: initial keyframe (always sent; clears `pending_hybrid_keyframe`).
        // F2: first post-keyframe delta (`decode_skip_counter == 0` -> sent, counter -> 1).
        // F3: edit R1 (`decode_skip_counter == 1`, divisor == 2 -> SKIPPED!).
        // F4 (optional): disjoint edit R2 (`dirty_rects = [R2]` ONLY, counter == 2 -> sent).
        let mut base = bg.repeat((W * H) as usize);
        let f1 = CapturedFrame {
            frame_id: 1,
            capture_ts_us: 1_000,
            width: W,
            height: H,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
            is_idle: false,
        };
        paint_rect(&mut base, W, r0, r0_color);
        let f2 = CapturedFrame {
            frame_id: 2,
            capture_ts_us: 2_000,
            width: W,
            height: H,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: vec![r0],
            move_rects: Vec::new(),
            surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
            is_idle: false,
        };
        paint_rect(&mut base, W, r1, r1_color);
        let f3 = CapturedFrame {
            frame_id: 3,
            capture_ts_us: 3_000,
            width: W,
            height: H,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: vec![r1],
            move_rects: Vec::new(),
            surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
            is_idle: false,
        };
        let mut queue = std::collections::VecDeque::from([f1, f2, f3]);
        if include_second_edit {
            paint_rect(&mut base, W, r2, r2_color);
            let f4 = CapturedFrame {
                frame_id: 4,
                capture_ts_us: 4_000,
                width: W,
                height: H,
                pixel_format: PixelFormat::Bgra8,
                // Disjoint dirty rect reporting ONLY R2 (simulating DXGI after R1 was skipped).
                dirty_rects: vec![r2],
                move_rects: Vec::new(),
                surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base).unwrap()),
                is_idle: false,
            };
            queue.push_back(f4);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let capture = ScriptedCapture {
            frames: queue,
            idle_timeouts_before_stop: idle_timeouts,
            stop: Arc::clone(&stop),
        };
        run_sender_loop(
            W,
            H,
            0,
            240,
            Box::new(capture),
            None,
            None,
            sender,
            &stop,
            None,
            None,
            Some(&|err| panic!("unexpected sender error: {err}")),
        );

        let mut last_capture_ts_us = 0u32;
        while let Ok(Some(frame)) = receiver.poll_frame(Duration::from_millis(20)) {
            if let ReceivedFrame::Desktop { capture_ts_us, .. } = frame {
                last_capture_ts_us = capture_ts_us;
            }
        }
        let completed = receiver.stats().frames_completed;
        let fb = receiver
            .compositor()
            .expect("compositor")
            .framebuffer()
            .to_vec();
        (fb, completed, last_capture_ts_us)
    };

    let px_at = |fb: &[u8], x: u32, y: u32| -> [u8; 4] {
        let off = ((y * W + x) as usize) * 4;
        [fb[off], fb[off + 1], fb[off + 2], fb[off + 3]]
    };

    // Control: verify F3 (edit R1) is genuinely skipped under decode backpressure before idle retry.
    let (fb_skipped_only, count_skipped_only, last_ts_skipped) = run_case(false, 0);
    assert_eq!(
        count_skipped_only, 2,
        "F3 must genuinely be skipped under decode backpressure (only F1 + F2 sent)"
    );
    assert_eq!(last_ts_skipped, 2_000);
    assert_eq!(px_at(&fb_skipped_only, 8, 8), bg);

    // Case 1: Two disjoint edits (F3=R1 skipped under decode backpressure, F4=R2 submitted next
    // with dirty_rects=[R2] only) -> only 3 frames transmitted (F1 + F2 + F4), yet BOTH R1 and
    // R2 arrive intact on the receiver!
    let (fb_disjoint, count_disjoint, last_ts_disjoint) = run_case(true, 0);
    assert_eq!(
        count_disjoint, 3,
        "F3 must be skipped while F4 carries both R1 and R2 (expected F1 + F2 + F4)"
    );
    assert_eq!(last_ts_disjoint, 4_000, "final delivered frame must be F4");
    assert_eq!(px_at(&fb_disjoint, 4, 36), r0_color);
    assert_eq!(
        px_at(&fb_disjoint, 8, 8),
        r1_color,
        "skipped dirty region R1 must NOT be lost when followed by disjoint edit R2"
    );
    assert_eq!(
        px_at(&fb_disjoint, 72, 8),
        r2_color,
        "second disjoint edit R2 must arrive intact"
    );
    assert_eq!(px_at(&fb_disjoint, 96, 48), bg);

    // Case 2: Skipped non-idle edit F3 (R1) followed by static idle timeouts -> deferred
    // recovery transmits cached F3 on timeout so R1 never stays permanently stale!
    let (fb_idle, count_idle, last_ts_idle) = run_case(false, 2);
    assert_eq!(
        count_idle, 3,
        "static idle timeout must recover skipped edit F3 (F1 + F2 + recovered F3)"
    );
    assert_eq!(last_ts_idle, 3_000, "recovered frame must be skipped F3");
    assert_eq!(px_at(&fb_idle, 4, 36), r0_color);
    assert_eq!(
        px_at(&fb_idle, 8, 8),
        r1_color,
        "skipped edit R1 must recover cleanly on subsequent static idle"
    );
    assert_eq!(px_at(&fb_idle, 96, 48), bg);
}

#[test]
fn viewer_presentation_mode_overrides_gpu_preference_for_cpu_fallback_and_portrait() {
    assert_eq!(pack_viewer_presentation(None), 0);
    assert_eq!(unpack_viewer_presentation(0), None);

    let gpu_packed = pack_viewer_presentation(Some(UspViewerPresentation::NativeGpuLayer));
    assert_eq!(
        unpack_viewer_presentation(gpu_packed),
        Some(UspViewerPresentation::NativeGpuLayer)
    );
    assert_eq!(unpack_viewer_target_px(gpu_packed), None);

    let cpu_packed = pack_viewer_presentation(Some(UspViewerPresentation::CpuScaled {
        width: 540,
        height: 1200,
    }));
    assert_eq!(
        unpack_viewer_presentation(cpu_packed),
        Some(UspViewerPresentation::CpuScaled {
            width: 540,
            height: 1200,
        })
    );
    assert_eq!(unpack_viewer_target_px(cpu_packed), Some((540, 1200)));

    // Explicit CpuScaled overrides macOS `default_prefer_gpu = true` so portrait phone cards
    // and unavailable/failed CALayers scale off the UI thread instead of sending `gpu_surface`.
    assert_eq!(
        resolve_receiver_presentation(
            Some(UspViewerPresentation::CpuScaled {
                width: 540,
                height: 1200,
            }),
            true,
            1080,
            2400,
        ),
        (false, Some((540, 1200)))
    );
    // Even at 1:1 source size, explicit CpuScaled still disables `gpu_surface`.
    assert_eq!(
        resolve_receiver_presentation(
            Some(UspViewerPresentation::CpuScaled {
                width: 1080,
                height: 2400,
            }),
            true,
            1080,
            2400,
        ),
        (false, None)
    );
    // Explicit NativeGpuLayer preserves zero-copy GPU surface when host supports it.
    assert_eq!(
        resolve_receiver_presentation(
            Some(UspViewerPresentation::NativeGpuLayer),
            true,
            3840,
            2160,
        ),
        (true, None)
    );
    assert_eq!(
        resolve_receiver_presentation(
            Some(UspViewerPresentation::NativeGpuLayer),
            false,
            3840,
            2160,
        ),
        (false, None)
    );
    // Unset (`None`) defers to host default without forcing CPU scaling.
    assert_eq!(
        resolve_receiver_presentation(None, true, 3840, 2160),
        (true, None)
    );
    assert_eq!(
        resolve_receiver_presentation(None, false, 3840, 2160),
        (false, None)
    );
}

#[test]
fn viewer_presentation_owner_prevents_stale_session_clear_from_wiping_active_viewer() {
    let owner_a = allocate_usp_viewer_presentation_owner();
    let owner_b = allocate_usp_viewer_presentation_owner();
    assert_ne!(owner_a, 0);
    assert_ne!(owner_b, 0);
    assert_ne!(owner_a, owner_b);

    let pres_a = UspViewerPresentation::CpuScaled {
        width: 800,
        height: 450,
    };
    let pres_b = UspViewerPresentation::CpuScaled {
        width: 1280,
        height: 720,
    };

    set_usp_viewer_presentation_for_owner(owner_a, pres_a);
    assert_eq!(usp_viewer_presentation(), Some(pres_a));
    assert_eq!(usp_viewer_target_px(), Some((800, 450)));

    // Session B takes ownership before session A's delayed stop arrives.
    set_usp_viewer_presentation_for_owner(owner_b, pres_b);
    assert_eq!(usp_viewer_presentation(), Some(pres_b));

    // Stale clear from owner A (and zero owner) must be no-ops!
    clear_usp_viewer_presentation_for_owner(owner_a);
    clear_usp_viewer_presentation_for_owner(0);
    assert_eq!(
        usp_viewer_presentation(),
        Some(pres_b),
        "stale clear from prior session must never wipe active viewer's presentation"
    );
    assert_eq!(usp_viewer_target_px(), Some((1280, 720)));

    // Clearing active owner B resets cleanly.
    clear_usp_viewer_presentation_for_owner(owner_b);
    assert_eq!(usp_viewer_presentation(), None);
    assert_eq!(usp_viewer_target_px(), None);
}

#[test]
fn rgba_scale_scratch_persistent_pool_reuses_workers_across_repeated_4k_frames() {
    const SRC_W: u32 = 3840;
    const SRC_H: u32 = 2160;
    const PIXELS: usize = (SRC_W as usize) * (SRC_H as usize);
    const ITERS: usize = 6;

    // Synthetic 4K BGRA gradient (fast deterministic fill).
    let mut bgra = vec![0u8; PIXELS * 4];
    for y in 0..SRC_H as usize {
        let g = ((y * 255) / (SRC_H as usize - 1)) as u8;
        let row = &mut bgra[y * (SRC_W as usize) * 4..(y + 1) * (SRC_W as usize) * 4];
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let r = ((x * 255) / (SRC_W as usize - 1)) as u8;
            *px = [0x40, g, r, 0x00];
        }
    }

    let mut rgba_arc = Arc::new(vec![0u8; PIXELS * 4]);
    let mut scratch = RgbaScaleScratch::new();
    assert_eq!(scratch.worker_spawn_count(), 0);

    let mut dst_win = vec![0u8; 1120 * 630 * 4];
    let mut dst_1080 = vec![0u8; 1920 * 1080 * 4];

    // Warmup: convert BGRA->RGBA and scale both exact 2:1 (4K->1080p) and >2x box+bilinear
    // (4K->1120x630), initializing the persistent worker pool once.
    for _ in 0..2 {
        bgra_to_rgba_opaque_into(&bgra, Arc::make_mut(&mut rgba_arc).as_mut_slice());
        scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_win, 1120, 630);
        scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_1080, 1920, 1080);
    }
    let spawned_after_warmup = scratch.worker_spawn_count();
    let fingerprint_after_warmup = scratch.scratch_buffer_fingerprint();
    let rgba_ptr_after_warmup = rgba_arc.as_ptr();
    let avail_cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if avail_cores > 1 {
        assert!(
            (1..=MAX_SCALE_WORKERS).contains(&spawned_after_warmup),
            "expected 1..={MAX_SCALE_WORKERS} persistent pool workers on {avail_cores}-core host, got {spawned_after_warmup}"
        );
    }

    // Steady-state repeated 4K conversions: zero new threads created and zero buffer
    // reallocations across all frames (task/range arrays live on the stack).
    let t0 = Instant::now();
    for _ in 0..ITERS {
        bgra_to_rgba_opaque_into(&bgra, Arc::make_mut(&mut rgba_arc).as_mut_slice());
        scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_win, 1120, 630);
        scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_1080, 1920, 1080);
        assert_eq!(Arc::strong_count(&rgba_arc), 1);
        assert_eq!(rgba_arc.as_ptr(), rgba_ptr_after_warmup);
    }
    let elapsed = t0.elapsed();
    assert_eq!(
        scratch.worker_spawn_count(),
        spawned_after_warmup,
        "steady-state 4K scaling must reuse persistent workers with zero per-frame thread creation"
    );
    assert_eq!(
        scratch.scratch_buffer_fingerprint(),
        fingerprint_after_warmup,
        "steady-state 4K box+bilinear passes must reuse all scratch & worker buffers with zero reallocations"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "repeated 4K conversion/scaling unexpectedly slow: {elapsed:?}"
    );

    // Verify bit-exact equivalence against single-threaded reference for both target sizes.
    let mut single = RgbaScaleScratch::single_threaded();
    let mut ref_win = vec![0u8; dst_win.len()];
    let mut ref_1080 = vec![0u8; dst_1080.len()];
    single.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut ref_win, 1120, 630);
    single.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut ref_1080, 1920, 1080);
    assert_eq!(
        dst_win, ref_win,
        "persistent pool 4K->1120x630 must match single-threaded ref"
    );
    assert_eq!(
        dst_1080, ref_1080,
        "persistent pool 4K->1080p must match single-threaded ref"
    );
    assert_eq!(&dst_win[..4], &[0, 0, 0x40, 0xFF]);
    let win_last = dst_win.len() - 4;
    assert_eq!(&dst_win[win_last..], &[255, 255, 0x40, 0xFF]);
}

#[test]
fn rx_frame_stall_ignores_normal_video_to_settle_debounce_but_catches_real_stalls() {
    // Intentional `Video -> Desktop/SettleRefine` debounce gap (~120-220 ms) must not fire.
    assert!(!should_trigger_rx_frame_stall(120_388, 12, false, true));
    assert!(!should_trigger_rx_frame_stall(220_000, 12, false, true));
    // Severe >= 300 ms delay even on a settle transition still fires.
    assert!(should_trigger_rx_frame_stall(320_000, 12, false, true));
    // Active video-to-video or desktop-to-desktop stalls >= 120 ms still fire.
    assert!(should_trigger_rx_frame_stall(125_000, 5, false, false));
    assert!(should_trigger_rx_frame_stall(140_000, 5, true, true));
    // Idle wakes >= 2s or insufficient active warmup frames never fire.
    assert!(!should_trigger_rx_frame_stall(2_100_000, 20, false, false));
    assert!(!should_trigger_rx_frame_stall(150_000, 4, false, false));
}

#[test]
fn sender_rtt_p99_falls_back_to_rolling_window_when_transport_histogram_empty() {
    let mut window = VecDeque::new();
    assert_eq!(
        resolve_sender_rtt_p99_us(15_400, 11_000, &mut window),
        15_400
    );
    assert!(window.is_empty());

    for rtt in [10_000, 11_000, 12_000, 21_500, 10_500] {
        let _ = resolve_sender_rtt_p99_us(0, rtt, &mut window);
    }
    assert_eq!(resolve_sender_rtt_p99_us(0, 11_200, &mut window), 21_500);
}

#[test]
fn opaque_guaranteed_scaled_surface_skips_redundant_alpha_scan() {
    #[derive(Debug)]
    struct OpaqueMockSurface;
    impl unbezel_stream_hw::FrameSurface for OpaqueMockSurface {
        fn width(&self) -> u32 {
            64
        }
        fn height(&self) -> u32 {
            36
        }
        fn pixel_format(&self) -> PixelFormat {
            PixelFormat::Bgra8
        }
        fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
            unbezel_stream_hw::NativeSurfaceHandle::CpuBuffer
        }
        fn read_bgra_into(&self, _dst: &mut [u8]) -> HwResult<()> {
            panic!("full-res readback must not run when scaled readback succeeds");
        }
        fn read_rgba_scaled_into(&self, dst_w: u32, dst_h: u32, dst: &mut [u8]) -> HwResult<bool> {
            let len = (dst_w as usize) * (dst_h as usize) * 4;
            for px in dst[..len].as_chunks_mut::<4>().0 {
                // Use sentinel alpha 0xFE to verify `force_rgba_opaque_in_place` was skipped.
                *px = [0x11, 0x22, 0x33, 0xFE];
            }
            Ok(true)
        }
        fn read_rgba_scaled_guarantees_opaque(&self) -> bool {
            true
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let mut pool = RgbaFramePool::new();
    let mut src_scratch = Arc::new(Vec::new());
    let mut scale_scratch = RgbaScaleScratch::default();
    let (buf, rw, rh) = read_surface_rgba_for_viewer(
        &OpaqueMockSurface,
        64,
        36,
        Some((32, 18)),
        None,
        None,
        &mut pool,
        &mut src_scratch,
        &mut scale_scratch,
    );
    assert_eq!((rw, rh), (32, 18));
    assert_eq!(&buf.unwrap()[..4], &[0x11, 0x22, 0x33, 0xFE]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn paced_quic_sender_transport_tx_bytes_matches_wire_and_excludes_shutdown_drops() {
    use unbezel_stream::{HybridFrameView, HybridPixelFormat, SenderConfig};
    use unbezel_stream_transport::QuicDatagramBackend;

    #[derive(Debug)]
    struct RecordingQuicBackend {
        sent_wire_bytes: Arc<AtomicU64>,
        sent_packets: Arc<AtomicU64>,
        closed: Arc<AtomicBool>,
    }

    impl QuicDatagramBackend for RecordingQuicBackend {
        fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            self.sent_wire_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            self.sent_packets.fetch_add(1, Ordering::Release);
            Ok(())
        }

        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            Ok(None)
        }

        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            Ok(None)
        }

        fn max_datagram_size(&self) -> usize {
            1_200
        }

        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 44_780))
        }

        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
    }

    let make_sender = |pace_bps: u64, burst_us: u64| {
        let sent_wire_bytes = Arc::new(AtomicU64::new(0));
        let sent_packets = Arc::new(AtomicU64::new(0));
        let backend = RecordingQuicBackend {
            sent_wire_bytes: Arc::clone(&sent_wire_bytes),
            sent_packets: Arc::clone(&sent_packets),
            closed: Arc::new(AtomicBool::new(false)),
        };
        let pacer = Arc::new(MicrosecondPacer::new(pace_bps, burst_us));
        let tx_cfg = QuicPacedTxConfig::with_microsecond_pacer(128, Arc::clone(&pacer), 0);
        let transport: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new_paced(
            backend,
            QuicDatagramConfig {
                pool_capacity: 128,
                pool_buf_size: 1_400,
            },
            None,
            tx_cfg,
        ));
        let cfg = SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop);
        let sender = UspSender::with_transport(cfg, transport, Some(pacer), None)
            .expect("create paced QUIC UspSender");
        (sender, sent_wire_bytes, sent_packets)
    };

    // 1. Successful unencrypted-inner QUIC transmission: `transport.tx_bytes` matches exact
    // wire datagrams sent, whereas `wire_bytes_sent` overcounts by 16B AEAD tag per packet.
    let (mut fast_sender, fast_wire, fast_pkts) = make_sender(100_000_000, 4_000);
    let bgra = vec![0x7Fu8; 64 * 64 * 4];
    let view = HybridFrameView::new(&bgra, 64, 64, HybridPixelFormat::Bgra8).unwrap();
    let rep = fast_sender
        .send_desktop_frame(view, &[], 100_000)
        .expect("send frame");
    let expected_pkts = u64::try_from(rep.packets_sent).expect("packet count fits in u64");
    assert!(expected_pkts > 0);
    let wait_start = Instant::now();
    while (fast_sender.transport().tx_queue_len() > 0
        || fast_pkts.load(Ordering::Acquire) < expected_pkts)
        && wait_start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    fast_sender.shutdown();
    let fast_stats = fast_sender.stats();
    let actual_fast_wire = fast_wire.load(Ordering::Acquire);
    assert!(actual_fast_wire > 0 && fast_pkts.load(Ordering::Acquire) == expected_pkts);
    assert_eq!(
        fast_stats.transport.tx_bytes, actual_fast_wire,
        "transport.tx_bytes must match actual QUIC datagram bytes transmitted"
    );
    assert!(
        fast_stats.wire_bytes_sent > fast_stats.transport.tx_bytes,
        "packetizer wire_bytes_sent includes 16B AEAD overhead absent on inner-plaintext QUIC"
    );

    // 2. Slow paced QUIC with queued packets discarded on shutdown: discarded queue items must
    // NEVER inflate post-shutdown `transport.tx_bytes`.
    let (mut slow_sender, slow_wire, _) = make_sender(8_000, 0);
    let mut frame = vec![0u8; 64 * 64 * 4];
    for i in 0..8u8 {
        for (idx, chunk) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            chunk[0] = ((idx as u8).wrapping_mul(37)).wrapping_add(i.wrapping_mul(29));
            chunk[1] = ((idx as u8).wrapping_mul(73)).wrapping_add(i.wrapping_mul(13));
            chunk[2] = ((idx as u8).wrapping_mul(19)).wrapping_add(i.wrapping_mul(53));
            chunk[3] = 0xFF;
        }
        let view = HybridFrameView::new(&frame, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        let _ = slow_sender.send_desktop_frame(view, &[], 200_000 + u32::from(i) * 33_333);
    }
    assert!(
        slow_sender.transport().tx_queue_len() > 0,
        "slow pacer must leave queued packets pending before shutdown"
    );
    slow_sender.shutdown();
    let slow_stats = slow_sender.stats();
    let actual_slow_wire = slow_wire.load(Ordering::Relaxed);
    assert_eq!(
        slow_stats.transport.tx_bytes, actual_slow_wire,
        "post-shutdown transport.tx_bytes must exclude queued packets discarded on shutdown"
    );
    assert!(
        slow_stats.transport.tx_bytes < slow_stats.wire_bytes_sent,
        "discarded queued packets must not inflate transport.tx_bytes"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn sender_loops_commit_final_traffic_and_preserve_error_reason_on_fatal_failure() {
    use unbezel_platform::{EncodedVideoFrame, PlatformError};
    use unbezel_stream::SenderConfig;
    use unbezel_stream_transport::QuicDatagramBackend;

    #[derive(Debug)]
    struct CountingQuicBackend {
        sent_wire_bytes: Arc<AtomicU64>,
        closed: Arc<AtomicBool>,
    }
    impl QuicDatagramBackend for CountingQuicBackend {
        fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            self.sent_wire_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            Ok(None)
        }
        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            std::thread::sleep(timeout.min(Duration::from_millis(2)));
            Ok(None)
        }
        fn max_datagram_size(&self) -> usize {
            1_200
        }
        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 44_781))
        }
        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
    }

    #[derive(Debug)]
    struct OneFrameThenFailCapture {
        emitted: bool,
    }
    impl VideoCaptureSource for OneFrameThenFailCapture {
        fn start(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn stop(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
            if !self.emitted {
                self.emitted = true;
                return Ok(CapturedFrame {
                    frame_id: 1,
                    capture_ts_us: monotonic_now_us(),
                    width: 64,
                    height: 64,
                    pixel_format: PixelFormat::Bgra8,
                    dirty_rects: Vec::new(),
                    move_rects: Vec::new(),
                    surface: Arc::new(CpuFrameSurface::from_bgra(
                        64,
                        64,
                        vec![0x5Au8; 64 * 64 * 4],
                    )?),
                    is_idle: false,
                });
            }
            Err(HwError::PermissionDenied("screen recording revoked".into()))
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    #[derive(Debug)]
    struct OneIdrThenRotateHandle {
        emitted: bool,
    }
    impl EncodedVideoStreamHandle for OneIdrThenRotateHandle {
        fn negotiated_codec(&self) -> EncodedVideoCodec {
            EncodedVideoCodec::H264
        }
        fn negotiated_dimensions(&self) -> (u32, u32) {
            (64, 64)
        }
        fn next_frame(
            &mut self,
            _timeout: Duration,
        ) -> Result<Option<EncodedVideoFrame>, PlatformError> {
            if !self.emitted {
                self.emitted = true;
                return Ok(Some(EncodedVideoFrame {
                    codec: EncodedVideoCodec::H264,
                    width: 64,
                    height: 64,
                    pts_us: 16_666,
                    is_keyframe: true,
                    annex_b: vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
                }));
            }
            Ok(Some(EncodedVideoFrame {
                codec: EncodedVideoCodec::H264,
                width: 128,
                height: 64,
                pts_us: 33_332,
                is_keyframe: true,
                annex_b: vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
            }))
        }
        fn request_keyframe(&self) {}
        fn set_bitrate(&self, _bitrate_bps: u32) {}
        fn stop(&mut self) {}
    }

    let make_direct_sender = || {
        let sent_wire_bytes = Arc::new(AtomicU64::new(0));
        let backend = CountingQuicBackend {
            sent_wire_bytes: Arc::clone(&sent_wire_bytes),
            closed: Arc::new(AtomicBool::new(false)),
        };
        let transport: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            backend,
            QuicDatagramConfig {
                pool_capacity: 64,
                pool_buf_size: 1_400,
            },
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop);
        let sender =
            UspSender::with_transport(cfg, transport, None, None).expect("create UspSender");
        (sender, sent_wire_bytes)
    };

    // 1. Standard `run_sender_loop`: emit 1 frame then hit fatal PermissionDenied before
    //    any 1-second sample fires. Final wire bytes MUST reach lifetime & per-peer totals
    //    AND the error reason MUST be preserved on the stopped diagnostics record.
    let diag = UspDiagnosticsRegistry::new();
    diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: "viewer-std".to_owned(),
        session_id: 501,
        transport: "QUIC".to_owned(),
        ..UspStreamDiagnostics::default()
    });
    let (sender_std, wire_std) = make_direct_sender();
    let stop_std = AtomicBool::new(false);
    let cb_called = Arc::new(AtomicBool::new(false));
    let cb_called_clone = Arc::clone(&cb_called);
    let reason_std = run_sender_loop(
        64,
        64,
        MAX_STREAM_WIDTH,
        30,
        Box::new(OneFrameThenFailCapture { emitted: false }),
        None,
        None,
        sender_std,
        &stop_std,
        None,
        Some((&diag, 501, "viewer-std", None)),
        Some(&move |_| {
            cb_called_clone.store(true, Ordering::Release);
        }),
    );
    diag.mark_stream_stopped("sender", 501, reason_std.clone());

    assert!(cb_called.load(Ordering::Acquire));
    assert!(
        reason_std
            .as_deref()
            .is_some_and(|r| r.contains("missing_os_permission")),
        "unexpected std stop reason: {reason_std:?}"
    );
    let expected_std_wire = wire_std.load(Ordering::Relaxed);
    assert!(
        expected_std_wire > 0,
        "first frame must have emitted wire bytes"
    );
    let streams_after_std = diag.snapshot_streams();
    let rec_std = streams_after_std
        .iter()
        .find(|s| s.session_id == 501)
        .expect("std sender record");
    assert!(!rec_std.active);
    assert_eq!(rec_std.stop_reason, reason_std);
    assert_eq!(rec_std.tx_bytes, expected_std_wire);

    // 2. External encoded `run_external_encoded_sender_loop`: emit 1 IDR frame then trigger
    //    orientation change before any 1-second sample fires.
    diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: "viewer-ext".to_owned(),
        session_id: 502,
        transport: "Relay".to_owned(),
        relayed: true,
        ..UspStreamDiagnostics::default()
    });
    let (sender_ext, wire_ext) = make_direct_sender();
    let stop_ext = AtomicBool::new(false);
    let ext_cb_called = Arc::new(AtomicBool::new(false));
    let ext_cb_clone = Arc::clone(&ext_cb_called);
    let reason_ext = run_external_encoded_sender_loop(
        502,
        "viewer-ext",
        64,
        64,
        Box::new(OneIdrThenRotateHandle { emitted: false }),
        sender_ext,
        &stop_ext,
        Instant::now(),
        &diag,
        None,
        &move |_| {
            ext_cb_clone.store(true, Ordering::Release);
        },
    );
    diag.mark_stream_stopped("sender", 502, reason_ext.clone());

    assert!(ext_cb_called.load(Ordering::Acquire));
    assert_eq!(reason_ext.as_deref(), Some("orientation_changed"));
    let expected_ext_wire = wire_ext.load(Ordering::Relaxed);
    assert!(
        expected_ext_wire > 0,
        "external IDR frame must have emitted wire bytes"
    );

    let streams = diag.snapshot_streams();
    let rec_ext = streams
        .iter()
        .find(|s| s.session_id == 502)
        .expect("external sender record");
    assert!(!rec_ext.active);
    assert_eq!(rec_ext.stop_reason.as_deref(), Some("orientation_changed"));
    assert_eq!(rec_ext.tx_bytes, expected_ext_wire);

    let traffic = diag.snapshot_traffic();
    assert_eq!(
        traffic.total.tx_bytes,
        expected_std_wire + expected_ext_wire
    );
    assert_eq!(traffic.total.direct_bytes, expected_std_wire);
    assert_eq!(traffic.total.relay_bytes, expected_ext_wire);
    let std_peer = traffic
        .peers
        .iter()
        .find(|p| p.peer_id == "viewer-std")
        .expect("viewer-std bucket");
    assert_eq!(std_peer.totals.tx_bytes, expected_std_wire);
    let ext_peer = traffic
        .peers
        .iter()
        .find(|p| p.peer_id == "viewer-ext")
        .expect("viewer-ext bucket");
    assert_eq!(ext_peer.totals.tx_bytes, expected_ext_wire);
}

#[test]
fn first_frame_wake_recovery_respects_bounded_schedule() {
    const TEST_SCHEDULE: [Duration; 3] = [
        Duration::from_millis(250),
        Duration::from_millis(750),
        Duration::from_millis(1_500),
    ];
    let t0 = Instant::now();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let seen_cb = Arc::clone(&seen);
    let mut rec = FirstFrameWakeRecovery::new_with_schedule(t0, &TEST_SCHEDULE, move |att, _| {
        seen_cb.lock().unwrap().push(att);
    });
    assert!(!rec.maybe_trigger(t0 + Duration::from_millis(249)));
    assert!(rec.maybe_trigger(t0 + Duration::from_millis(250)));
    assert!(!rec.maybe_trigger(t0 + Duration::from_millis(749)));
    assert!(rec.maybe_trigger(t0 + Duration::from_millis(750)));
    assert!(rec.maybe_trigger(t0 + Duration::from_millis(1_500)));
    assert!(!rec.maybe_trigger(t0 + Duration::from_secs(10)));
    assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn first_frame_wake_recovery_nudges_stalled_capture_and_stops_after_first_frame() {
    use unbezel_stream::SenderConfig;
    use unbezel_stream_transport::QuicDatagramBackend;

    const FAST_SCHEDULE: [Duration; 3] = [
        Duration::from_millis(15),
        Duration::from_millis(40),
        Duration::from_millis(80),
    ];

    #[derive(Debug)]
    struct SinkQuicBackend {
        wire_bytes: Arc<AtomicU64>,
    }
    impl QuicDatagramBackend for SinkQuicBackend {
        fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
            self.wire_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            Ok(None)
        }
        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            std::thread::sleep(timeout.min(Duration::from_millis(1)));
            Ok(None)
        }
        fn max_datagram_size(&self) -> usize {
            1_200
        }
        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 44_781))
        }
        fn close(&self) {}
    }

    #[derive(Debug)]
    struct SleepingDxgiMock {
        woken: Arc<AtomicBool>,
        emitted_first: bool,
        pre_wake_timeouts: usize,
        post_first_timeouts: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
    }
    impl VideoCaptureSource for SleepingDxgiMock {
        fn start(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn stop(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
            if !self.woken.load(Ordering::Acquire) {
                std::thread::sleep(timeout.min(Duration::from_millis(4)));
                self.pre_wake_timeouts = self.pre_wake_timeouts.saturating_add(1);
                // Hard upper bound so a regression in wake recovery fails cleanly instead of hanging.
                if self.pre_wake_timeouts >= 250 {
                    self.stop.store(true, Ordering::Release);
                }
                return Err(HwError::Timeout(
                    "IDXGIOutputDuplication::AcquireNextFrame: WAIT_TIMEOUT".to_owned(),
                ));
            }
            if !self.emitted_first {
                self.emitted_first = true;
                let bgra = vec![0x77u8; 64 * 64 * 4];
                let surface = Arc::new(CpuFrameSurface::from_bgra(64, 64, bgra)?);
                return Ok(CapturedFrame {
                    frame_id: 0,
                    capture_ts_us: 1000,
                    width: 64,
                    height: 64,
                    pixel_format: PixelFormat::Bgra8,
                    dirty_rects: Vec::new(),
                    move_rects: Vec::new(),
                    surface,
                    is_idle: false,
                });
            }
            std::thread::sleep(timeout.min(Duration::from_millis(4)));
            if self.post_first_timeouts.fetch_add(1, Ordering::AcqRel) >= 12 {
                self.stop.store(true, Ordering::Release);
            }
            Err(HwError::Timeout("static desktop".to_owned()))
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    let wire_bytes = Arc::new(AtomicU64::new(0));
    let woken = Arc::new(AtomicBool::new(false));
    let wake_calls = Arc::new(AtomicUsize::new(0));
    let post_first_timeouts = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let transport: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
        SinkQuicBackend {
            wire_bytes: Arc::clone(&wire_bytes),
        },
        QuicDatagramConfig {
            pool_capacity: 64,
            pool_buf_size: 1_400,
        },
        None,
    ));
    let sender = UspSender::with_transport(
        SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop),
        transport,
        None,
        None,
    )
    .expect("create sender");

    let woken_cb = Arc::clone(&woken);
    let wake_calls_cb = Arc::clone(&wake_calls);
    let wake = FirstFrameWakeRecovery::new_with_schedule(
        Instant::now(),
        &FAST_SCHEDULE,
        move |_attempt, _elapsed| {
            wake_calls_cb.fetch_add(1, Ordering::AcqRel);
            woken_cb.store(true, Ordering::Release);
        },
    );

    let capture = Box::new(SleepingDxgiMock {
        woken: Arc::clone(&woken),
        emitted_first: false,
        pre_wake_timeouts: 0,
        post_first_timeouts: Arc::clone(&post_first_timeouts),
        stop: Arc::clone(&stop),
    });

    let reason = SenderPipeline::new(
        64, 64, 64, 30, capture, None, None, sender, &stop, None, None, None,
    )
    .with_first_frame_wake(wake)
    .run();

    assert!(reason.is_none(), "expected clean stop, got {reason:?}");
    assert_eq!(
        wake_calls.load(Ordering::Acquire),
        1,
        "must wake stalled DXGI capture once and never re-nudge during subsequent static timeouts"
    );
    assert!(
        wire_bytes.load(Ordering::Acquire) > 0,
        "first frame must be transmitted immediately after wake nudge"
    );
    assert!(
        post_first_timeouts.load(Ordering::Acquire) >= 12,
        "test must exercise steady-state static timeouts after frame 0"
    );
}

#[test]
fn wire_stream_offer_prewarm_flag_is_backward_compatible_with_legacy_decoders() {
    let offer_cfg = SenderConfig::new(1280, 720, 60, StreamMode::HybridAdaptive);
    let creds = SessionCredentials::new([0x33; 32], [0x44; 16], 0).expect("creds");
    let offer = unbezel_stream::build_stream_offer(&offer_cfg, &creds, 40_000, None).unwrap();
    let payload = WireStreamOfferPayload {
        offer,
        session_nonce: [0xAA; 32],
        sender_cert_fp: [0xBB; 32],
    };

    // Deliberate (non-prewarm) offer is byte-for-byte identical to legacy `encode_frame`.
    let legacy_bytes = encode_frame(&payload).unwrap();
    let normal_bytes = encode_wire_stream_offer(&payload, false).unwrap();
    assert_eq!(normal_bytes, legacy_bytes);
    let (decoded_legacy, legacy_prewarm) = decode_wire_stream_offer(&legacy_bytes).unwrap();
    assert!(!legacy_prewarm);
    assert_eq!(decoded_legacy.session_nonce, payload.session_nonce);
    assert!(!offer_bytes_is_speculative_prewarm(&legacy_bytes));

    // Speculative prewarm offer carries the trailing extension AND remains decodable by legacy
    // `decode_frame::<WireStreamOfferPayload>` (`v0.3.17` peers ignore trailing bytes).
    let prewarm_bytes = encode_wire_stream_offer(&payload, true).unwrap();
    assert_eq!(prewarm_bytes.len(), legacy_bytes.len() + 5);
    let legacy_decoded: WireStreamOfferPayload = decode_frame(&prewarm_bytes).unwrap();
    assert_eq!(legacy_decoded.session_nonce, payload.session_nonce);
    assert_eq!(legacy_decoded.sender_cert_fp, payload.sender_cert_fp);

    let (decoded_prewarm, is_prewarm) = decode_wire_stream_offer(&prewarm_bytes).unwrap();
    assert!(is_prewarm);
    assert_eq!(decoded_prewarm.session_nonce, payload.session_nonce);
    assert!(offer_bytes_is_speculative_prewarm(&prewarm_bytes));
}

#[test]
#[allow(clippy::too_many_lines)]
fn first_frame_wake_recovery_survives_initial_normalization_error() {
    use unbezel_stream_hw::{CpuFrameSurface, FrameSurface, NativeSurfaceHandle};
    use unbezel_stream_transport::{
        QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback, TransportError,
    };

    static FAST_SCHEDULE: [Duration; 2] = [Duration::from_millis(15), Duration::from_millis(45)];

    #[derive(Debug)]
    struct SinkQuicBackend {
        wire_bytes: Arc<AtomicU64>,
    }
    impl QuicDatagramBackend for SinkQuicBackend {
        fn send_datagram(&self, payload: Bytes) -> Result<(), TransportError> {
            self.wire_bytes
                .fetch_add(payload.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
            Ok(None)
        }
        fn recv_datagram_timeout(
            &self,
            timeout: Duration,
        ) -> Result<Option<Bytes>, TransportError> {
            std::thread::sleep(timeout.min(Duration::from_millis(1)));
            Ok(None)
        }
        fn max_datagram_size(&self) -> usize {
            1_200
        }
        fn peer_addr(&self) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 44_782))
        }
        fn close(&self) {}
    }

    #[derive(Debug)]
    struct FailingReadbackSurface;
    impl FrameSurface for FailingReadbackSurface {
        fn width(&self) -> u32 {
            128
        }
        fn height(&self) -> u32 {
            128
        }
        fn pixel_format(&self) -> PixelFormat {
            PixelFormat::Bgra8
        }
        fn native_handle(&self) -> NativeSurfaceHandle {
            NativeSurfaceHandle::CpuBuffer
        }
        fn read_bgra(&self) -> HwResult<Vec<u8>> {
            Err(HwError::Capture(
                "transient D3D11 staging map failed".to_owned(),
            ))
        }
        fn read_bgra_into(&self, _dst: &mut [u8]) -> HwResult<()> {
            Err(HwError::Capture(
                "transient D3D11 staging map failed".to_owned(),
            ))
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct TransientNormFailMock {
        emitted_bad_frame: bool,
        woken: Arc<AtomicBool>,
        emitted_good_frame: bool,
        pre_wake_timeouts: usize,
        stop: Arc<AtomicBool>,
    }
    impl VideoCaptureSource for TransientNormFailMock {
        fn start(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn stop(&mut self) -> HwResult<()> {
            Ok(())
        }
        fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
            if !self.emitted_bad_frame {
                self.emitted_bad_frame = true;
                // Larger than target 64x64 so `normalize_captured_frame` invokes `read_bgra()`
                // and fails transiently BEFORE a usable frame 0 is established.
                return Ok(CapturedFrame {
                    frame_id: 0,
                    capture_ts_us: 100,
                    width: 128,
                    height: 128,
                    pixel_format: PixelFormat::Bgra8,
                    dirty_rects: Vec::new(),
                    move_rects: Vec::new(),
                    surface: Arc::new(FailingReadbackSurface),
                    is_idle: false,
                });
            }
            if !self.woken.load(Ordering::Acquire) {
                std::thread::sleep(timeout.min(Duration::from_millis(4)));
                self.pre_wake_timeouts = self.pre_wake_timeouts.saturating_add(1);
                if self.pre_wake_timeouts >= 250 {
                    self.stop.store(true, Ordering::Release);
                }
                return Err(HwError::Timeout("stalled after failed frame 0".to_owned()));
            }
            if !self.emitted_good_frame {
                self.emitted_good_frame = true;
                let surface = Arc::new(CpuFrameSurface::from_bgra(
                    64,
                    64,
                    vec![0x55u8; 64 * 64 * 4],
                )?);
                return Ok(CapturedFrame {
                    frame_id: 1,
                    capture_ts_us: 2000,
                    width: 64,
                    height: 64,
                    pixel_format: PixelFormat::Bgra8,
                    dirty_rects: Vec::new(),
                    move_rects: Vec::new(),
                    surface,
                    is_idle: false,
                });
            }
            self.stop.store(true, Ordering::Release);
            Err(HwError::Timeout("done".to_owned()))
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    let wire_bytes = Arc::new(AtomicU64::new(0));
    let woken = Arc::new(AtomicBool::new(false));
    let wake_calls = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
        SinkQuicBackend {
            wire_bytes: Arc::clone(&wire_bytes),
        },
        QuicDatagramConfig {
            pool_capacity: 64,
            pool_buf_size: 1_400,
        },
        None,
    ));
    let sender = UspSender::with_transport(
        SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop),
        transport,
        None,
        None,
    )
    .expect("create sender");
    let woken_cb = Arc::clone(&woken);
    let wake_calls_cb = Arc::clone(&wake_calls);
    let wake = FirstFrameWakeRecovery::new_with_schedule(
        Instant::now(),
        &FAST_SCHEDULE,
        move |_attempt, _elapsed| {
            wake_calls_cb.fetch_add(1, Ordering::AcqRel);
            woken_cb.store(true, Ordering::Release);
        },
    );
    let capture = Box::new(TransientNormFailMock {
        emitted_bad_frame: false,
        woken: Arc::clone(&woken),
        emitted_good_frame: false,
        pre_wake_timeouts: 0,
        stop: Arc::clone(&stop),
    });

    let reason = SenderPipeline::new(
        64, 64, 64, 30, capture, None, None, sender, &stop, None, None, None,
    )
    .with_first_frame_wake(wake)
    .run();

    assert!(reason.is_none(), "expected clean stop, got {reason:?}");
    assert_eq!(
        wake_calls.load(Ordering::Acquire),
        1,
        "wake recovery must stay armed after a failed frame-0 normalization and fire on subsequent timeouts"
    );
    assert!(wire_bytes.load(Ordering::Acquire) > 0);
}

#[test]
#[allow(clippy::too_many_lines)]
fn rapid_prewarm_stop_and_deliberate_offer_waits_for_retiring_capture_drop() {
    use unbezel_platform::PlatformError;
    use unbezel_proto::{CapturedScreen, ScreenCaptureRequest};

    #[derive(Debug)]
    struct ExclusiveOutputState {
        active_duplications: AtomicUsize,
        overlap_failures: AtomicUsize,
        first_session_acquired: AtomicBool,
        png_bytes: Vec<u8>,
    }

    #[derive(Debug)]
    struct SessionExclusiveCapture {
        state: Arc<ExclusiveOutputState>,
        acquired: AtomicBool,
        delay_on_start_ms: u64,
    }

    impl Drop for SessionExclusiveCapture {
        fn drop(&mut self) {
            if self.acquired.swap(false, Ordering::AcqRel) {
                self.state
                    .active_duplications
                    .fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    impl unbezel_platform::ScreenCapture for SessionExclusiveCapture {
        fn capture_screen(
            &self,
            req: &ScreenCaptureRequest,
        ) -> Result<CapturedScreen, PlatformError> {
            if !self.acquired.swap(true, Ordering::AcqRel) {
                let prev = self
                    .state
                    .active_duplications
                    .fetch_add(1, Ordering::AcqRel);
                if prev != 0 {
                    self.acquired.store(false, Ordering::Release);
                    self.state
                        .active_duplications
                        .fetch_sub(1, Ordering::AcqRel);
                    self.state.overlap_failures.fetch_add(1, Ordering::AcqRel);
                    return Err(PlatformError::Os(
                        "IDXGIOutput1::DuplicateOutput failed: 参数错误。 (0x80070057)".to_owned(),
                    ));
                }
                self.state
                    .first_session_acquired
                    .store(true, Ordering::Release);
                if self.delay_on_start_ms > 0 {
                    std::thread::sleep(Duration::from_millis(self.delay_on_start_ms));
                }
            }
            Ok(CapturedScreen {
                request_id: req.request_id,
                width: 64,
                height: 64,
                logical_width: 64,
                logical_height: 64,
                scale_factor: 1.0,
                mime_type: "image/png".to_owned(),
                bytes: self.state.png_bytes.clone(),
            })
        }
    }

    // Encode a tiny valid 64x64 RGBA PNG once for `PlatformScreenCaptureBridge`.
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 64, 64);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&vec![0x80u8; 64 * 64 * 4]).unwrap();
    }
    let exclusive_state = Arc::new(ExclusiveOutputState {
        active_duplications: AtomicUsize::new(0),
        overlap_failures: AtomicUsize::new(0),
        first_session_acquired: AtomicBool::new(false),
        png_bytes,
    });

    let (viewer_notify_tx, mut viewer_notify_rx) = mpsc::unbounded_channel();
    let (sender_notify_tx, _sender_notify_rx) = mpsc::unbounded_channel();
    let mut viewer_mgr = UspStreamManager::new(viewer_notify_tx);
    viewer_mgr.set_use_null_audio_sink(true);
    let mut sender_mgr = UspStreamManager::new(sender_notify_tx);
    sender_mgr.set_use_null_audio_sink(true);

    let viewer_id = DeviceId::new("mac-slide-viewer");
    let sender_id = DeviceId::new("win-dxgi-host");
    let sender_fp = unbezel_transport::PeerFingerprint([0x42u8; 32]);
    let sender_fp_hex = sender_fp.full_hex();
    let disp = DisplaySpec::from_diagonal_inches(640, 360, 24.0, 1.0);

    // 1. Viewer sends speculative edge-approach prewarm (`speculative_prewarm = true`).
    let (reply1_tx, _reply1_rx) = tokio::sync::oneshot::channel();
    let offer1 = viewer_mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id: viewer_id.clone(),
            target_peer: sender_id.clone(),
            target_display: disp,
            target_monitors: Vec::new(),
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 9000)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 12_000,
            request: UspStreamRequest {
                request_id: 101,
                mode: StreamMode::SharpDesktop,
                max_width: 640,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: true,
            reply: reply1_tx,
        })
        .expect("build prewarm offer");

    let (ctl1_tx, mut ctl1_rx) = crate::control_writer::PeerControlTx::for_test_channel();
    sender_mgr.handle_incoming_offer(super::types::IncomingOfferParams {
        viewer_peer: viewer_id.clone(),
        viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        viewer_udp_port: offer1.udp_port,
        session_id: offer1.session_id,
        offer_bytes: offer1.offer_bytes,
        local_device_id: sender_id.clone(),
        local_display: disp,
        local_monitors: Vec::new(),
        local_fingerprint: sender_fp_hex.clone(),
        capture_mode: UspCaptureMode::PlatformScreenCapture,
        screen_capture: Arc::new(SessionExclusiveCapture {
            state: Arc::clone(&exclusive_state),
            acquired: AtomicBool::new(false),
            delay_on_start_ms: 80,
        }),
        control: ctl1_tx,
    });

    // Wait until the prewarm sender thread acquires the exclusive output duplication and enters its
    // 80ms startup window (mirroring NVENC init holding `IDXGIOutputDuplication` on Windows).
    let acquire_deadline = Instant::now() + Duration::from_secs(2);
    while !exclusive_state
        .first_session_acquired
        .load(Ordering::Acquire)
    {
        assert!(
            Instant::now() < acquire_deadline,
            "prewarm sender must acquire capture"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // 2. Viewer immediately slides across the edge before frame 0 arrives: cancels the prewarm via
    //    `StreamStop(offer1.session_id)` and dispatches deliberate `StreamOffer(offer2)`.
    let (reply2_tx, _reply2_rx) = tokio::sync::oneshot::channel();
    let offer2 = viewer_mgr
        .start_remote_offer(RemoteOfferParams {
            viewer_id: viewer_id.clone(),
            target_peer: sender_id.clone(),
            target_display: disp,
            target_monitors: Vec::new(),
            target_is_phone: false,
            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 9000)),
            remote_cert_fp: sender_fp,
            initial_rtt_us: 12_000,
            request: UspStreamRequest {
                request_id: 102,
                mode: StreamMode::SharpDesktop,
                max_width: 640,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
            speculative_prewarm: false,
            reply: reply2_tx,
        })
        .expect("build deliberate replacement offer");

    sender_mgr.handle_incoming_stop(
        &viewer_id,
        offer1.session_id,
        Some("replaced by new stream".to_owned()),
    );
    let (ctl2_tx, mut ctl2_rx) = crate::control_writer::PeerControlTx::for_test_channel();
    sender_mgr.handle_incoming_offer(super::types::IncomingOfferParams {
        viewer_peer: viewer_id.clone(),
        viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        viewer_udp_port: offer2.udp_port,
        session_id: offer2.session_id,
        offer_bytes: offer2.offer_bytes,
        local_device_id: sender_id.clone(),
        local_display: disp,
        local_monitors: Vec::new(),
        local_fingerprint: sender_fp_hex,
        capture_mode: UspCaptureMode::PlatformScreenCapture,
        screen_capture: Arc::new(SessionExclusiveCapture {
            state: Arc::clone(&exclusive_state),
            acquired: AtomicBool::new(false),
            delay_on_start_ms: 0,
        }),
        control: ctl2_tx,
    });

    // Deliberate session MUST wait for the retiring prewarm sender to release capture and emit
    // `StreamAccept` with zero `0x80070057` overlap errors.
    let accept_deadline = Instant::now() + Duration::from_secs(3);
    let mut accepted = None;
    while Instant::now() < accept_deadline && accepted.is_none() {
        if let Some(msg) = ctl2_rx.try_recv() {
            match msg {
                ControlMessage::StreamAccept {
                    session_id,
                    udp_port,
                    accept_bytes,
                } => {
                    accepted = Some((session_id, udp_port, accept_bytes));
                }
                other => panic!("expected StreamAccept for deliberate session, got {other:?}"),
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let (acc_sid, sender_udp_port, accept_bytes) =
        accepted.expect("deliberate session must emit StreamAccept after retiring prewarm exits");
    assert_eq!(acc_sid, offer2.session_id);
    assert_eq!(
        exclusive_state.overlap_failures.load(Ordering::Acquire),
        0,
        "incoming sender must never overlap capture ownership with a retiring prewarm sender"
    );
    // Cancelled prewarm must not emit a late `StreamAccept` after `handle_incoming_stop`.
    while let Some(msg) = ctl1_rx.try_recv() {
        assert!(
            !matches!(msg, ControlMessage::StreamAccept { .. }),
            "cancelled prewarm must not emit StreamAccept: {msg:?}"
        );
    }

    assert!(
        viewer_mgr
            .handle_incoming_accept(&sender_id, acc_sid, sender_udp_port, &accept_bytes)
            .unwrap()
    );
    let frame_deadline = Instant::now() + Duration::from_secs(3);
    let mut got_frame = false;
    while Instant::now() < frame_deadline && !got_frame {
        while let Ok(ev) = viewer_notify_rx.try_recv() {
            if let HubNotification::UspStreamFrame(frame) = ev
                && frame.session_id == offer2.session_id
            {
                got_frame = true;
                break;
            }
        }
        if !got_frame {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        got_frame,
        "deliberate replacement session must deliver frames"
    );

    viewer_mgr.shutdown_all();
    sender_mgr.shutdown_all();
    assert_eq!(
        exclusive_state.active_duplications.load(Ordering::Acquire),
        0
    );
}
