//! Production USP v1 [`UspSender`] composing hybrid 4:4:4 desktop coding, hardware video
//! encoding, Cauchy RS FEC packetization, 0-RTT AEAD UDP transport, `UspCc`, `LtrController`,
//! and `VsyncPll`.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use unbezel_stream_core::{
    DecoderFeedback, EncodeDirective, LtrController, UspCc, VsyncPll, VsyncPllSnapshot,
    frame_id_wrapping_add,
};
use unbezel_stream_hw::{
    CapturedFrame, CpuFrameSurface, HardwareVideoEncoder, PixelFormat as HwPixelFormat,
    monotonic_now_us,
};
use unbezel_stream_hybrid::{
    FramePlan, HybridEncoder,
    scroll::MoveRect as HybridMoveRect,
    tile::{FrameView as HybridFrameView, PixelFormat as HybridPixelFormat},
};
use unbezel_stream_proto::{
    CONTROL_SYNC_LEN, CodecMode, ControlSync, FeedbackAck, FeedbackFlags, HEADER_LEN, PacketFlags,
    PacketHeader, PacketType, StreamMode, decode_control_sync, decode_feedback_ack, decode_header,
    encode_control_sync_into, frame_id_wrapping_sub,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MediaDatagramTransport, MicrosecondPacer, MtuConfig, NoopPacer, PacerHook,
    ReceivedPacket, SessionRole, UdpMediaTransport, UdpTransportConfig,
};

use crate::error::{StreamError, StreamResult};
use crate::packetizer::{
    FramePacketizer, encode_hybrid_blits, encode_hybrid_tiles, send_usp_packet,
    split_encoded_tiles_into_batches,
};
use crate::session::{
    SendFrameReport, SenderConfig, SenderStats, SessionCredentials, video_codec_to_wire,
};

/// Unified USP v1 media sender supporting `HybridAdaptive`, `UltraLowLatencyVideo`, and
/// `SharpDesktop` modes over encrypted UDP or QUIC datagrams.
pub struct UspSender {
    config: SenderConfig,
    transport: Arc<dyn MediaDatagramTransport>,
    udp: Option<Arc<UdpMediaTransport>>,
    local_addr: Option<SocketAddr>,
    pacer: Option<Arc<MicrosecondPacer>>,
    hybrid: Option<HybridEncoder>,
    video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    packetizer: FramePacketizer,
    cc: UspCc,
    ltr: LtrController,
    vsync_pll: VsyncPll,

    // Wire counters & feedback state:
    next_frame_id: u32,
    next_packet_seq: u16,
    pending_hybrid_keyframe: bool,
    last_sack_high: Option<u16>,
    last_encoder_bitrate_bps: u64,
    last_fec_parity_m: u8,
    shutdown_called: bool,

    // Reusable buffers (avoid steady-state heap churn):
    blit_payload_buf: Vec<u8>,
    tile_payload_buf: Vec<u8>,
    bgra_scratch: Vec<u8>,
    rx_batch: Vec<ReceivedPacket>,

    // Telemetry counters:
    frames_submitted: u64,
    idle_frames: u64,
    hybrid_frames_sent: u64,
    video_frames_sent: u64,
    packets_sent: u64,
    fec_parity_packets_sent: u64,
    payload_bytes_sent: u64,
    wire_bytes_sent: u64,
    feedback_acks_received: u64,
    control_syncs_received: u64,
}

impl fmt::Debug for UspSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UspSender")
            .field("mode", &self.config.mode)
            .field("width", &self.config.width)
            .field("height", &self.config.height)
            .field("stream_id", &self.config.stream_id)
            .field("local_addr", &self.local_addr)
            .field("next_frame_id", &self.next_frame_id)
            .field("target_bitrate_bps", &self.cc.target_bitrate_bps())
            .finish_non_exhaustive()
    }
}

impl UspSender {
    /// Performs 0-RTT HKDF-SHA256 key derivation from `creds`, binds a tuned raw UDP socket at
    /// `bind_addr` targeting `peer_addr`, and builds a ready-to-stream [`UspSender`].
    pub fn bind_udp(
        config: SenderConfig,
        creds: &SessionCredentials,
        bind_addr: SocketAddr,
        peer_addr: SocketAddr,
        video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        let cipher = creds.derive_cipher(SessionRole::Initiator)?;
        let (pacer_opt, pacer_hook): (Option<Arc<MicrosecondPacer>>, Arc<dyn PacerHook>) =
            if config.enable_pacer {
                let initial_pace = (config.cc.initial_bitrate_bps * 115) / 100;
                let p = Arc::new(MicrosecondPacer::new(initial_pace, 250));
                let hook: Arc<dyn PacerHook> = Arc::clone(&p) as Arc<dyn PacerHook>;
                (Some(p), hook)
            } else {
                (None, Arc::new(NoopPacer))
            };

        let mut udp_cfg = UdpTransportConfig::new(bind_addr, peer_addr);
        udp_cfg.poll_mode = config.poll_mode;
        udp_cfg.pool_capacity = config.pool_capacity;
        udp_cfg.pool_buf_size = config.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
        udp_cfg.pacer = pacer_hook;
        udp_cfg.mtu = MtuConfig {
            initial_mtu: config.initial_mtu,
            ..MtuConfig::default()
        };

        let udp = Arc::new(UdpMediaTransport::bind(udp_cfg, cipher)?);
        let local_addr = udp.local_addr();
        let transport: Arc<dyn MediaDatagramTransport> =
            Arc::clone(&udp) as Arc<dyn MediaDatagramTransport>;
        let mut sender = Self::with_transport(config, transport, pacer_opt, video_encoder)?;
        sender.udp = Some(udp);
        sender.local_addr = Some(local_addr);
        Ok(sender)
    }

    /// Constructs a [`UspSender`] over any pre-bound [`MediaDatagramTransport`] (raw UDP,
    /// QUIC datagram fallback, or [`crate::ChaosTransport`]).
    pub fn with_transport(
        config: SenderConfig,
        transport: Arc<dyn MediaDatagramTransport>,
        pacer: Option<Arc<MicrosecondPacer>>,
        video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        if config.mode == StreamMode::UltraLowLatencyVideo && video_encoder.is_none() {
            return Err(StreamError::MissingVideoEncoder);
        }

        let max_sym_bytes = transport
            .max_datagram_payload()
            .max(config.initial_mtu)
            .min(LAN_JUMBO_MTU_BYTES);
        let packetizer = FramePacketizer::new(
            config.max_fec_data_k,
            config.max_fec_parity_m,
            max_sym_bytes,
        )?;
        let max_single_tile_area =
            ((packetizer.max_frame_payload_bytes(transport.as_ref()).saturating_sub(64)) / 4)
                .max(1024) as u64;

        let hybrid = match config.mode {
            StreamMode::UltraLowLatencyVideo => None,
            StreamMode::SharpDesktop => {
                let mut hcfg = config.hybrid;
                hcfg.enable_video_routing = false;
                hcfg.max_tile_merge_area = hcfg.max_tile_merge_area.min(max_single_tile_area);
                Some(HybridEncoder::new(
                    config.width,
                    config.height,
                    config.hybrid_pixel_format,
                    hcfg,
                )?)
            }
            StreamMode::HybridAdaptive => {
                let mut hcfg = config.hybrid;
                if video_encoder.is_none() {
                    // Never drop MotionVideo pixels when no HW video encoder is attached.
                    hcfg.enable_video_routing = false;
                }
                hcfg.max_tile_merge_area = hcfg.max_tile_merge_area.min(max_single_tile_area);
                Some(HybridEncoder::new(
                    config.width,
                    config.height,
                    config.hybrid_pixel_format,
                    hcfg,
                )?)
            }
        };

        let mut cc_cfg = config.cc;
        cc_cfg.loss_tracker.reorder_window = cc_cfg.loss_tracker.reorder_window.min(12);
        let cc = UspCc::new(cc_cfg);
        let initial_bitrate = cc.target_bitrate_bps();

        Ok(Self {
            config,
            transport,
            udp: None,
            local_addr: None,
            pacer,
            hybrid,
            video_encoder,
            packetizer,
            cc,
            ltr: LtrController::new(config.ltr),
            vsync_pll: VsyncPll::new(config.vsync_pll),
            next_frame_id: 0,
            next_packet_seq: 0,
            pending_hybrid_keyframe: true,
            last_sack_high: None,
            last_encoder_bitrate_bps: initial_bitrate,
            last_fec_parity_m: config.min_fec_parity_m,
            shutdown_called: false,
            blit_payload_buf: Vec::with_capacity(512),
            tile_payload_buf: Vec::with_capacity(65_536),
            bgra_scratch: Vec::new(),
            rx_batch: Vec::with_capacity(64),
            frames_submitted: 0,
            idle_frames: 0,
            hybrid_frames_sent: 0,
            video_frames_sent: 0,
            packets_sent: 0,
            fec_parity_packets_sent: 0,
            payload_bytes_sent: 0,
            wire_bytes_sent: 0,
            feedback_acks_received: 0,
            control_syncs_received: 0,
        })
    }

    /// Returns the bound UDP socket address when created via [`Self::bind_udp`].
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Updates the remote peer UDP socket address after receiving `StreamAccept` (RFC §6).
    pub fn set_peer_addr(&self, addr: SocketAddr) {
        if let Some(udp) = self.udp.as_ref() {
            udp.set_peer_addr(addr);
        }
    }

    /// Returns a reference to the underlying datagram transport.
    #[inline]
    pub fn transport(&self) -> &Arc<dyn MediaDatagramTransport> {
        &self.transport
    }

    /// Returns a read-only reference to the sender's `UspCc` controller.
    #[inline]
    pub const fn cc(&self) -> &UspCc {
        &self.cc
    }

    /// Returns a read-only reference to the sender's `LtrController`.
    #[inline]
    pub const fn ltr(&self) -> &LtrController {
        &self.ltr
    }

    /// Returns the latest `VSync` PLL snapshot driving capture timing.
    #[inline]
    pub fn vsync_snapshot(&self) -> VsyncPllSnapshot {
        self.vsync_pll.snapshot()
    }

    /// Returns a debug summary of the attached hardware video encoder (if any), useful for
    /// verifying GPU zero-copy pipeline status in benchmarks and diagnostics.
    pub fn video_encoder_debug(&self) -> Option<String> {
        self.video_encoder.as_ref().map(|e| format!("{e:?}"))
    }

    /// Forces the next encoded video frame to emit an IDR keyframe and resets the hybrid
    /// reference frame if in hybrid/desktop mode.
    pub fn request_keyframe(&mut self) {
        if let Some(enc) = self.video_encoder.as_mut() {
            enc.force_keyframe();
        }
        if let Some(hybrid) = self.hybrid.as_mut() {
            hybrid.reset();
        }
        self.pending_hybrid_keyframe = true;
    }

    /// Drains all inbound `FeedbackAck` and `ControlSync` packets from the receiver, updating
    /// `UspCc` (bitrate + adaptive Cauchy FEC), `LtrController`, `VsyncPll`, and `MicrosecondPacer`.
    pub fn poll_feedback(&mut self) -> StreamResult<usize> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        self.rx_batch.clear();
        let n = self.transport.try_recv_batch(&mut self.rx_batch, 64)?;
        let now_us = monotonic_now_us();

        // Take packets out of `self.rx_batch` via `drain(..)` so we can call `&mut self` helpers.
        let mut drained = Vec::new();
        std::mem::swap(&mut drained, &mut self.rx_batch);
        let mut processed = 0usize;

        for pkt in drained.drain(..) {
            let bytes = pkt.buf.as_slice();
            let Ok(hdr) = decode_header(bytes) else {
                continue;
            };
            let payload = &bytes[HEADER_LEN..];
            match hdr.packet_type {
                PacketType::FeedbackAck => {
                    if let Ok(ack) = decode_feedback_ack(payload) {
                        self.handle_feedback_ack(ack, now_us);
                        self.feedback_acks_received += 1;
                        processed += 1;
                    }
                }
                PacketType::ControlSync => {
                    if let Ok(ctrl) = decode_control_sync(payload) {
                        self.handle_control_sync(ctrl, now_us)?;
                        self.control_syncs_received += 1;
                        processed += 1;
                    }
                }
                _ => {}
            }
        }
        std::mem::swap(&mut drained, &mut self.rx_batch);
        let _ = n;
        Ok(processed)
    }

    /// Encodes and transmits a packed BGRA8/RGBA8 desktop frame using the active `StreamMode`.
    ///
    /// - Static unchanged frames emit **0 bytes** on the wire (`report.is_idle == true`).
    /// - `SharpDesktop` emits pure 4:4:4 lossless `BlitOp` + `DamageTile` USP packets.
    /// - `HybridAdaptive` routes static/text/UI/scroll to 4:4:4 lossless and sustained motion
    ///   regions to the attached `HardwareVideoEncoder`.
    /// - `UltraLowLatencyVideo` wraps `frame` into a `CapturedFrame` and encodes via HW video.
    pub fn send_desktop_frame(
        &mut self,
        frame: HybridFrameView<'_>,
        move_hints: &[HybridMoveRect],
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        self.send_desktop_frame_inner(frame, move_hints, capture_ts_us, None)
    }

    fn send_desktop_frame_inner(
        &mut self,
        frame: HybridFrameView<'_>,
        move_hints: &[HybridMoveRect],
        capture_ts_us: u32,
        captured_gpu: Option<&CapturedFrame>,
    ) -> StreamResult<SendFrameReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let _ = self.poll_feedback();
        self.frames_submitted += 1;

        if self.config.mode == StreamMode::UltraLowLatencyVideo {
            return match captured_gpu {
                Some(c) => self.send_video_captured_frame(c),
                None => self.send_view_as_video(frame, capture_ts_us),
            };
        }

        let start = Instant::now();
        let Some(hybrid) = self.hybrid.as_mut() else {
            return Err(StreamError::InvalidConfig("hybrid encoder not initialized"));
        };
        let plan = hybrid.encode_frame(frame, move_hints)?;
        let encode_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);

        match plan {
            FramePlan::Idle => {
                self.idle_frames += 1;
                Ok(SendFrameReport {
                    is_idle: true,
                    encode_us,
                    ..SendFrameReport::default()
                })
            }
            FramePlan::Update(update) => {
                let blit_count = update.blits().len();
                let damage_tile_count = update.damage_tile_count();
                let has_video_regions = !update.video_regions().is_empty();

                encode_hybrid_blits(update.blits(), &mut self.blit_payload_buf)?;
                encode_hybrid_tiles(update, &mut self.tile_payload_buf)?;

                let max_block_bytes = self
                    .packetizer
                    .max_frame_payload_bytes(self.transport.as_ref());

                // AutoHybrid oversized-delta fallback: when a large full-screen redraw / high-motion
                // burst exceeds a single lossless FEC block and a hardware video encoder is attached,
                // seamlessly fall back to the hardware video track (zero-copy GPU when captured).
                // If an ultra-high-resolution video keyframe itself exceeds the single-block FEC cap,
                // gracefully fall back to multi-block chunked lossless tiles instead of erroring.
                if self.config.mode == StreamMode::HybridAdaptive
                    && self.video_encoder.is_some()
                    && self.tile_payload_buf.len() > max_block_bytes
                {
                    let video_res = match captured_gpu {
                        Some(c) => self.send_video_captured_frame(c),
                        None => self.send_view_as_video(frame, capture_ts_us),
                    };
                    match video_res {
                        Ok(mut video_rep) => {
                            self.pending_hybrid_keyframe = false;
                            video_rep.encode_us = video_rep.encode_us.saturating_add(encode_us);
                            return Ok(video_rep);
                        }
                        Err(StreamError::FrameTooLarge { .. }) => {
                            // Fall through to chunked lossless tile transmission below.
                        }
                        Err(err) => return Err(err),
                    }
                }

                let mut report = SendFrameReport {
                    blit_count,
                    damage_tile_count,
                    encode_us,
                    ..SendFrameReport::default()
                };
                self.transmit_staged_hybrid_buffers(capture_ts_us, &mut report)?;

                if has_video_regions && self.video_encoder.is_some() {
                    let video_rep = match captured_gpu {
                        Some(c) => self.send_video_captured_frame(c)?,
                        None => self.send_view_as_video(frame, capture_ts_us)?,
                    };
                    report.frame_id = video_rep.frame_id.or(report.frame_id);
                    report.packets_sent += video_rep.packets_sent;
                    report.parity_packets_sent += video_rep.parity_packets_sent;
                    report.payload_bytes += video_rep.payload_bytes;
                    report.wire_bytes += video_rep.wire_bytes;
                    report.is_keyframe |= video_rep.is_keyframe;
                }
                Ok(report)
            }
        }
    }

    fn transmit_staged_hybrid_buffers(
        &mut self,
        capture_ts_us: u32,
        report: &mut SendFrameReport,
    ) -> StreamResult<()> {
        let has_blits = !self.blit_payload_buf.is_empty();
        let has_tiles = !self.tile_payload_buf.is_empty();

        if has_blits {
            let fid = self.alloc_frame_id();
            let flags = if has_tiles {
                PacketFlags::EMPTY
            } else {
                PacketFlags::END_OF_FRAME
            };
            let parity_m = self.select_parity_m(self.blit_payload_buf.len());
            let summary = self.packetizer.packetize_and_send(
                self.transport.as_ref(),
                self.config.stream_id,
                PacketType::BlitOp,
                CodecMode::BlitOps,
                flags,
                fid,
                capture_ts_us,
                &mut self.next_packet_seq,
                &[&self.blit_payload_buf],
                parity_m,
            )?;
            self.record_tx_summary(report, fid, summary);
        }

        if has_tiles {
            let max_block_bytes = self
                .packetizer
                .max_frame_payload_bytes(self.transport.as_ref());
            let batches =
                split_encoded_tiles_into_batches(&self.tile_payload_buf, max_block_bytes)?;
            let batch_count = batches.len();
            let is_kf = self.pending_hybrid_keyframe;
            if is_kf {
                self.pending_hybrid_keyframe = false;
                report.is_keyframe = true;
            }
            for (idx, (start, end)) in batches.into_iter().enumerate() {
                let fid = self.alloc_frame_id();
                let batch_len = end - start;
                let parity_m = self.select_parity_m(batch_len);
                let mut tile_flags = PacketFlags::EMPTY;
                if idx == 0 && is_kf {
                    tile_flags |= PacketFlags::KEYFRAME;
                }
                if idx + 1 == batch_count {
                    tile_flags |= PacketFlags::END_OF_FRAME;
                }
                let summary = self.packetizer.packetize_and_send(
                    self.transport.as_ref(),
                    self.config.stream_id,
                    PacketType::DamageTile,
                    CodecMode::YCoCgRLossless,
                    tile_flags,
                    fid,
                    capture_ts_us,
                    &mut self.next_packet_seq,
                    &[&self.tile_payload_buf[start..end]],
                    parity_m,
                )?;
                self.record_tx_summary(report, fid, summary);
            }
        }

        if has_blits || has_tiles {
            self.hybrid_frames_sent += 1;
        }
        Ok(())
    }

    fn send_view_as_video(
        &mut self,
        frame: HybridFrameView<'_>,
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        let needed = (frame.width as usize) * (frame.height as usize) * 4;
        if self.bgra_scratch.len() != needed {
            self.bgra_scratch.resize(needed, 0);
        }
        copy_view_to_bgra(frame, &mut self.bgra_scratch);
        let surface = Arc::new(CpuFrameSurface::from_bgra(
            frame.width,
            frame.height,
            self.bgra_scratch.clone(),
        )?);
        let captured = CapturedFrame {
            frame_id: u64::from(self.next_frame_id),
            capture_ts_us: u64::from(capture_ts_us),
            width: frame.width,
            height: frame.height,
            pixel_format: HwPixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        };
        self.send_video_captured_frame(&captured)
    }

    /// Encodes and transmits a zero-copy GPU/CPU [`CapturedFrame`] (e.g. macOS `IOSurface` NV12
    /// into `MacVideoToolboxEncoder` or DXGI surface into `WinMfVideoEncoder`).
    pub fn send_captured_frame(&mut self, frame: &CapturedFrame) -> StreamResult<SendFrameReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let _ = self.poll_feedback();
        self.frames_submitted += 1;

        // Never skip the initial keyframe even if OS desktop duplication reports `is_idle` on the
        // first static grab; once synced, idle frames emit zero wire bytes.
        let needs_initial_frame =
            self.hybrid_frames_sent == 0 && self.video_frames_sent == 0;
        if frame.is_idle && !self.pending_hybrid_keyframe && !needs_initial_frame {
            self.idle_frames += 1;
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }

        match self.config.mode {
            StreamMode::UltraLowLatencyVideo => self.send_video_captured_frame(frame),
            StreamMode::SharpDesktop | StreamMode::HybridAdaptive => {
                let needed = (frame.width as usize) * (frame.height as usize) * 4;
                if self.bgra_scratch.len() != needed {
                    self.bgra_scratch.resize(needed, 0);
                }
                frame.surface.read_bgra_into(&mut self.bgra_scratch)?;
                let mut hints = Vec::with_capacity(frame.move_rects.len());
                for m in &frame.move_rects {
                    hints.push(HybridMoveRect::new(
                        m.src_x, m.src_y, m.dst_x, m.dst_y, m.width, m.height,
                    ));
                }
                let bgra_copy = std::mem::take(&mut self.bgra_scratch);
                let view = HybridFrameView::new(
                    &bgra_copy,
                    frame.width,
                    frame.height,
                    HybridPixelFormat::Bgra8,
                )
                .map_err(unbezel_stream_hybrid::HybridError::Tile)?;
                let res = self.send_desktop_frame_inner(
                    view,
                    &hints,
                    frame.capture_ts_us as u32,
                    Some(frame),
                );
                self.bgra_scratch = bgra_copy;
                // Avoid double-counting frames_submitted.
                self.frames_submitted = self.frames_submitted.saturating_sub(1);
                res
            }
        }
    }

    fn send_video_captured_frame(
        &mut self,
        frame: &CapturedFrame,
    ) -> StreamResult<SendFrameReport> {
        let now_us = monotonic_now_us();
        let fid = self.alloc_frame_id();
        let directive = self.ltr.on_encode_frame(fid, now_us, false);

        // Apply bitrate updates from `UspCc` when delta exceeds 5%.
        let target_bps = self.cc.target_bitrate_bps().clamp(200_000, 150_000_000);
        let diff = target_bps.abs_diff(self.last_encoder_bitrate_bps);
        let should_update_bitrate = diff * 20 >= self.last_encoder_bitrate_bps.max(1);

        let Some(encoder) = self.video_encoder.as_mut() else {
            return Err(StreamError::MissingVideoEncoder);
        };
        if should_update_bitrate {
            let clamped_u32 = u32::try_from(target_bps).unwrap_or(u32::MAX);
            let _ = encoder.set_bitrate(clamped_u32);
            self.last_encoder_bitrate_bps = target_bps;
        }

        let mut extra_flags = PacketFlags::END_OF_FRAME;
        match directive {
            EncodeDirective::ForceIdr { mark_as_ltr_slot } => {
                encoder.force_keyframe();
                if mark_as_ltr_slot.is_some() {
                    extra_flags |= PacketFlags::LTR_CANDIDATE;
                }
            }
            EncodeDirective::RecoverFromLtr {
                mark_as_ltr_slot, ..
            } => {
                // Hardware encoders without explicit LTR DPB slot bindings recover cleanly via IDR.
                encoder.force_keyframe();
                extra_flags |= PacketFlags::RETRANSMIT_HINT;
                if mark_as_ltr_slot.is_some() {
                    extra_flags |= PacketFlags::LTR_CANDIDATE;
                }
            }
            EncodeDirective::NormalPFrame { mark_as_ltr_slot } => {
                if mark_as_ltr_slot.is_some() {
                    extra_flags |= PacketFlags::LTR_CANDIDATE;
                }
            }
        }

        let start = Instant::now();
        let slices = encoder.encode_frame(frame)?;
        let encode_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        if slices.is_empty() {
            return Ok(SendFrameReport {
                frame_id: Some(fid),
                encode_us,
                ..SendFrameReport::default()
            });
        }

        let is_keyframe = slices.iter().any(|s| s.is_keyframe);
        let is_ltr = slices.iter().any(|s| s.is_ltr);
        if is_keyframe {
            extra_flags |= PacketFlags::KEYFRAME | PacketFlags::LTR_CANDIDATE;
        } else if is_ltr {
            extra_flags |= PacketFlags::LTR_CANDIDATE;
        }

        let codec_mode = video_codec_to_wire(slices[0].codec);
        let total_slice_bytes: usize = slices.iter().map(|s| s.payload.len()).sum();
        let parity_m = self.select_parity_m(total_slice_bytes);

        let slice_refs: Vec<&[u8]> = slices.iter().map(|s| s.payload.as_slice()).collect();
        let summary = self.packetizer.packetize_and_send(
            self.transport.as_ref(),
            self.config.stream_id,
            PacketType::VideoSlice,
            codec_mode,
            extra_flags,
            fid,
            frame.capture_ts_us as u32,
            &mut self.next_packet_seq,
            &slice_refs,
            parity_m,
        )?;

        let mut report = SendFrameReport {
            is_keyframe,
            encode_us,
            ..SendFrameReport::default()
        };
        self.record_tx_summary(&mut report, fid, summary);
        self.video_frames_sent += 1;
        Ok(report)
    }

    /// Returns a live telemetry snapshot of sender congestion control, FEC, LTR, PLL, and transport.
    pub fn stats(&self) -> SenderStats {
        let ltr_stats = self.ltr.stats();
        SenderStats {
            frames_submitted: self.frames_submitted,
            idle_frames: self.idle_frames,
            hybrid_frames_sent: self.hybrid_frames_sent,
            video_frames_sent: self.video_frames_sent,
            packets_sent: self.packets_sent,
            fec_parity_packets_sent: self.fec_parity_packets_sent,
            payload_bytes_sent: self.payload_bytes_sent,
            wire_bytes_sent: self.wire_bytes_sent,
            feedback_acks_received: self.feedback_acks_received,
            control_syncs_received: self.control_syncs_received,
            target_bitrate_bps: self.cc.target_bitrate_bps(),
            last_fec_parity_m: self.last_fec_parity_m,
            ltr_recoveries: ltr_stats.ltr_recoveries,
            idr_fallbacks: ltr_stats.idr_fallbacks,
            vsync_capture_interval_us: self.vsync_pll.snapshot().capture_interval_us,
            cc: self.cc.snapshot(),
            transport: self.transport.telemetry(),
        }
    }

    /// Cleanly shuts down the underlying UDP/QUIC transport and hardware video encoder.
    pub fn shutdown(&mut self) {
        if self.shutdown_called {
            return;
        }
        self.shutdown_called = true;
        if let Some(enc) = self.video_encoder.as_mut() {
            let _ = enc.flush();
        }
        self.transport.shutdown();
    }

    fn alloc_frame_id(&mut self) -> u32 {
        let fid = self.next_frame_id;
        self.next_frame_id = frame_id_wrapping_add(self.next_frame_id, 1);
        fid
    }

    fn select_parity_m(&mut self, payload_bytes: usize) -> u8 {
        let mtu_chunk = self
            .transport
            .max_datagram_payload()
            .saturating_sub(unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN)
            .max(64);
        let est_k = payload_bytes
            .max(1)
            .div_ceil(mtu_chunk)
            .clamp(1, self.config.max_fec_data_k) as u8;
        let rec = self.cc.recommend_fec(est_k);
        let parity_m = rec
            .parity_m
            .max(self.config.min_fec_parity_m)
            .min(self.config.max_fec_parity_m as u8);
        self.last_fec_parity_m = parity_m;
        parity_m
    }

    fn record_tx_summary(
        &mut self,
        report: &mut SendFrameReport,
        frame_id: u32,
        summary: crate::packetizer::PacketizeSummary,
    ) {
        let pkts = usize::from(summary.data_k) + usize::from(summary.parity_m);
        report.frame_id = Some(frame_id);
        report.packets_sent += pkts;
        report.parity_packets_sent += usize::from(summary.parity_m);
        report.payload_bytes += summary.payload_bytes;
        report.wire_bytes += summary.wire_bytes;

        self.packets_sent += pkts as u64;
        self.fec_parity_packets_sent += u64::from(summary.parity_m);
        self.payload_bytes_sent += summary.payload_bytes as u64;
        self.wire_bytes_sent += summary.wire_bytes as u64;
    }

    fn handle_feedback_ack(&mut self, ack: FeedbackAck, now_us: u64) {
        // 1. Feed exact SACK bitmap sequence observations into the sender's Gilbert-Elliott tracker.
        {
            let high = ack.highest_packet_seq;
            let jump = self
                .last_sack_high
                .map(|prev| unbezel_stream_core::seq_diff(high, prev));

            // Ignore ancient out-of-order FeedbackAcks entirely so we never rewind `last_sack_high`
            // or corrupt sequence-window state.
            if jump.is_none_or(|d| d >= -64) {
                let tracker = self.cc.loss_tracker_mut();
                if let Some(d) = jump
                    && d > 64
                    && let Some(prev) = self.last_sack_high
                {
                    let unseen_end = high.wrapping_sub(64);
                    let mut seq = prev.wrapping_add(1);
                    let steps = (d - 64).min(256);
                    for _ in 0..steps {
                        tracker.on_packet_seq(seq);
                        if seq == unseen_end {
                            break;
                        }
                        seq = seq.wrapping_add(1);
                    }
                }
                for back in (1u16..=64).rev() {
                    if ((ack.sack_bitmap >> (back - 1)) & 1) != 0 {
                        tracker.on_packet_seq(high.wrapping_sub(back));
                    }
                }
                tracker.on_packet_seq(high);

                if jump.is_none_or(|d| d > 0) {
                    self.last_sack_high = Some(high);
                }

                // If receiver explicitly signaled FEC recovery or unrecoverable loss before the
                // reorder window finalized a gap, record an immediate loss event so adaptive FEC
                // ramps immediately.
                let explicit_loss = ack.flags.contains(FeedbackFlags::FEC_RECOVERED)
                    || ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY);
                if explicit_loss && tracker.estimated_loss_rate() < 0.01 {
                    tracker.observe_finalized(true);
                }
            }
        }

        // 2. Drive UspCc delay-gradient & rate controller WITHOUT clobbering the SACK-driven
        //    Gilbert-Elliott tracker's `clean_streak` / Markov / EWMA decay state.
        let queue_delay_us = f64::from(ack.owd_gradient_us.max(0));
        let delay_gradient = if ack.flags.contains(FeedbackFlags::CONGESTION_WARNING) {
            0.12
        } else {
            0.0
        };
        let delivery_rate_bps = u64::from(ack.recv_rate_kbps).saturating_mul(1_000);
        self.cc
            .on_rate_feedback(now_us, queue_delay_us, delay_gradient, delivery_rate_bps);

        if let Some(pacer) = self.pacer.as_ref() {
            let paced = (self.cc.target_bitrate_bps() * 115) / 100;
            pacer.set_target_bps(paced);
        }

        // 3. Drive LtrController from receiver's LTR ACK / recovery flags.
        let acked_ltr = if ack.flags.contains(FeedbackFlags::LTR_ACK_VALID) {
            Some(ack.ltr_frame_id)
        } else {
            None
        };
        let unrecoverable = if ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY) {
            Some(frame_id_wrapping_sub(self.next_frame_id, 1))
        } else {
            None
        };
        let decoder_reset = ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME);
        if decoder_reset {
            self.request_keyframe();
        }
        let ltr_fb = DecoderFeedback {
            last_good_frame_id: ack.ltr_frame_id,
            acked_ltr_frame_id: acked_ltr,
            unrecoverable_frame_id: unrecoverable,
            decoder_reset,
        };
        self.ltr.on_decoder_feedback(ltr_fb, now_us);
    }

    fn handle_control_sync(&mut self, ctrl: ControlSync, now_us: u64) -> StreamResult<()> {
        match ctrl {
            ControlSync::VsyncPhase { phase_error_us, .. } => {
                // Convert filtered phase error back into margin relative to target margin.
                let target_margin = self.config.vsync_pll.target_margin_us;
                self.vsync_pll
                    .update_margin_us(target_margin + f64::from(phase_error_us));
            }
            ControlSync::LtrRequest {
                force_idr,
                base_ltr_frame_id,
                ..
            } => {
                if force_idr {
                    self.request_keyframe();
                }
                self.ltr.on_decoder_feedback(
                    DecoderFeedback {
                        last_good_frame_id: base_ltr_frame_id,
                        acked_ltr_frame_id: Some(base_ltr_frame_id),
                        unrecoverable_frame_id: Some(frame_id_wrapping_sub(self.next_frame_id, 1)),
                        decoder_reset: force_idr,
                    },
                    now_us,
                );
            }
            ControlSync::MtuProbe {
                probe_id,
                probe_mtu,
                ..
            } => {
                let reply = ControlSync::MtuProbeReply {
                    probe_id,
                    acked_mtu: probe_mtu,
                    rx_ts_us: now_us as u32,
                };
                let mut payload = [0u8; CONTROL_SYNC_LEN];
                encode_control_sync_into(&reply, &mut payload)?;
                let seq = self.next_packet_seq;
                self.next_packet_seq = self.next_packet_seq.wrapping_add(1);
                let hdr = PacketHeader::new(
                    PacketType::ControlSync,
                    PacketFlags::EMPTY,
                    self.config.stream_id,
                    0,
                    0,
                    CodecMode::RawControl,
                    seq,
                    self.next_frame_id,
                    0,
                    1,
                    0,
                    now_us as u32,
                );
                send_usp_packet(self.transport.as_ref(), &hdr, &payload)?;
            }
            ControlSync::Resume {
                request_keyframe: true,
                ..
            } => {
                self.request_keyframe();
            }
            ControlSync::MtuProbeReply { .. }
            | ControlSync::Pause { .. }
            | ControlSync::Resume { .. }
            | ControlSync::KeyEpochRotate { .. } => {}
        }
        Ok(())
    }
}

impl Drop for UspSender {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn copy_view_to_bgra(frame: HybridFrameView<'_>, dst: &mut [u8]) {
    let row_bytes = (frame.width as usize) * 4;
    match frame.format {
        HybridPixelFormat::Bgra8 => {
            for y in 0..frame.height {
                let off = (y as usize) * row_bytes;
                dst[off..off + row_bytes].copy_from_slice(frame.row_bytes(y));
            }
        }
        HybridPixelFormat::Rgba8 => {
            for y in 0..frame.height {
                let src_row = frame.row_bytes(y);
                let off = (y as usize) * row_bytes;
                let dst_row = &mut dst[off..off + row_bytes];
                let (s_chunks, _) = src_row.as_chunks::<4>();
                let (d_chunks, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in s_chunks.iter().zip(d_chunks.iter_mut()) {
                    *d = [s[2], s[1], s[0], s[3]];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_stream_proto::MAX_FRAME_ID;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    #[test]
    fn feedback_ack_recovery_wraps_24bit_frame_id_cleanly() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        // Simulate 24-bit wraparound: last transmitted frame was `0x00FF_FFFF`, so `next_frame_id`
        // wrapped to `0`.
        sender.next_frame_id = 0;
        let ack = FeedbackAck {
            highest_packet_seq: 10,
            decode_queue_depth: 0,
            flags: FeedbackFlags::LTR_ACK_VALID | FeedbackFlags::REQUEST_LTR_RECOVERY,
            echo_capture_ts_us: 1000,
            sack_bitmap: u64::MAX,
            owd_gradient_us: 0,
            ltr_frame_id: MAX_FRAME_ID - 5,
            ltr_slot_id: 0,
            recv_rate_kbps: 10_000,
        };
        // Prime an LTR slot first so recovery request is observed cleanly without wraparound bugs.
        let _ = sender.ltr.on_encode_frame(MAX_FRAME_ID - 5, 100, false);
        sender.handle_feedback_ack(ack, 200);
        assert_eq!(frame_id_wrapping_sub(sender.next_frame_id, 1), MAX_FRAME_ID);
        assert!(sender.ltr.recovery_pending());
    }

    #[test]
    fn fec_parity_ramps_on_loss_and_decays_to_zero_after_clean_sacks() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        cfg.cc.loss_tracker.clean_hold_packets = 200;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        assert_eq!(sender.cc().recommend_fec(16).parity_m, 0);

        // Deliver seq 0..=20 with a 2-packet burst missing (seq 5 and 6 dropped).
        let mut sack_loss = (1u64 << 20) - 1;
        sack_loss &= !(1u64 << (20 - 5 - 1));
        sack_loss &= !(1u64 << (20 - 6 - 1));
        let ack_loss = FeedbackAck {
            highest_packet_seq: 20,
            decode_queue_depth: 0,
            flags: FeedbackFlags::FEC_RECOVERED,
            echo_capture_ts_us: 1_000,
            sack_bitmap: sack_loss,
            owd_gradient_us: 100,
            ltr_frame_id: 0,
            ltr_slot_id: 0xFF,
            recv_rate_kbps: 20_000,
        };
        sender.handle_feedback_ack(ack_loss, 10_000);
        assert!(
            sender.cc().recommend_fec(16).parity_m > 0,
            "parity_m must ramp immediately on SACK-reported burst loss"
        );

        // Deliver 560 clean packets across 35 consecutive FeedbackAcks (16 pkts each, matching
        // live per-frame ACKs). Verify `clean_streak` advances and parity decays all the way to 0!
        let mut high = 20u16;
        let mut ts = 20_000u64;
        for _ in 0..35 {
            high = high.wrapping_add(16);
            ts += 16_000;
            let clean_ack = FeedbackAck {
                highest_packet_seq: high,
                decode_queue_depth: 0,
                flags: FeedbackFlags::NONE,
                echo_capture_ts_us: ts as u32,
                sack_bitmap: u64::MAX,
                owd_gradient_us: 50,
                ltr_frame_id: 0,
                ltr_slot_id: 0xFF,
                recv_rate_kbps: 20_000,
            };
            sender.handle_feedback_ack(clean_ack, ts);
        }
        assert_eq!(
            sender.cc().recommend_fec(16).parity_m,
            0,
            "parity_m must decay cleanly back to 0 after >= clean_hold_packets clean SACKs"
        );
    }

    #[test]
    fn out_of_order_feedback_ack_never_rewinds_last_sack_high() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        let ack_new = FeedbackAck {
            highest_packet_seq: 200,
            sack_bitmap: u64::MAX,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_new, 10_000);
        assert_eq!(sender.last_sack_high, Some(200));

        // Slightly delayed ACK (190 < 200) must not rewind `last_sack_high`.
        let ack_delayed = FeedbackAck {
            highest_packet_seq: 190,
            sack_bitmap: u64::MAX,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_delayed, 11_000);
        assert_eq!(sender.last_sack_high, Some(200));

        // Ancient ACK (50, > 64 packets behind) must be ignored cleanly without rewinding.
        let ack_ancient = FeedbackAck {
            highest_packet_seq: 50,
            sack_bitmap: 0,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_ancient, 12_000);
        assert_eq!(sender.last_sack_high, Some(200));
        assert_eq!(sender.cc().recommend_fec(16).parity_m, 0);
    }
}
