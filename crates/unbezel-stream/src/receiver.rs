//! Production USP v1 [`UspReceiver`] composing 0-RTT AEAD UDP reception,
//! [`FrameRingReassembler`] (0-RTT Cauchy RS FEC recovery + incremental slice pipelining),
//! [`Compositor`] (4:4:4 `BlitOp` + `DamageTile` framebuffer), [`HardwareVideoDecoder`],
//! `UspCc` feedback telemetry, and `VsyncPll`.

use std::collections::VecDeque;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use unbezel_stream_core::{
    BandwidthState, CompletedFrame, FrameRingReassembler, IngestEvent, PacketMeta,
    ReassemblerConfig, UspCc, VsyncPll, VsyncPllSample, VsyncPllSnapshot, frame_id_diff,
    frame_id_wrapping_add,
};
use unbezel_stream_hw::{
    BitstreamFormat, DecodedFrame, EncodedSlice, HardwareVideoDecoder, HwError, monotonic_now_us,
};
use unbezel_stream_hybrid::{
    compositor::Compositor,
    tile::{PixelFormat as HybridPixelFormat, Rect as HybridRect},
};
use unbezel_stream_proto::{
    CONTROL_SYNC_LEN, CodecMode, ControlSync, FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags,
    HEADER_LEN, PacketFlags, PacketHeader, PacketType, StreamMode, decode_control_sync,
    decode_header, encode_control_sync_into, encode_feedback_ack_into,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MediaDatagramTransport, MtuConfig, ReceivedPacket, SessionRole,
    UdpMediaTransport, UdpTransportConfig,
};

use crate::error::{StreamError, StreamResult};
use crate::packetizer::{
    decode_and_apply_hybrid_blits, decode_and_apply_hybrid_tiles, reconstruct_frame_payload,
    send_usp_packet,
};
use crate::session::{ReceiverConfig, ReceiverStats, SessionCredentials, wire_to_video_codec};

/// Completed frame output emitted by [`UspReceiver::poll_frame`].
#[derive(Debug)]
pub enum ReceivedFrame {
    /// Persistent 4:4:4 desktop compositor updated with all `BlitOp` and `DamageTile` patches
    /// for `frame_id`. Read the updated pixels zero-copy via [`UspReceiver::compositor`].
    Desktop {
        /// 24-bit wire `frame_id` of the completing desktop packet.
        frame_id: u32,
        /// Sender capture timestamp (microseconds) carried on the USP header.
        capture_ts_us: u32,
        /// Receiver monotonic completion timestamp (microseconds).
        complete_ts_us: u64,
        /// Number of missing source symbols recovered via 0-RTT Cauchy RS FEC (`0` if clean).
        recovered_symbols: usize,
        /// Number of `BlitOp` records applied for this desktop frame.
        blits_applied: usize,
        /// Number of lossless `DamageTile` patches applied for this desktop frame.
        tiles_applied: usize,
    },
    /// Hardware-decoded (or synthetic-decoded) video frame backed by a zero-copy GPU/CPU surface.
    Video {
        /// 24-bit wire `frame_id`.
        frame_id: u32,
        /// Sender capture timestamp (microseconds) carried on the USP header.
        capture_ts_us: u32,
        /// Receiver monotonic completion timestamp (microseconds) after decode.
        decode_done_ts_us: u64,
        /// Number of missing source symbols recovered via 0-RTT Cauchy RS FEC (`0` if clean).
        recovered_symbols: usize,
        /// Decoded frame carrying the zero-copy `IOSurface` / D3D11 / CPU surface.
        decoded: DecodedFrame,
    },
}

#[derive(Debug, Clone, Copy)]
struct SlotMeta {
    frame_id: u32,
    codec_mode: CodecMode,
    is_keyframe: bool,
    is_ltr: bool,
    end_of_frame: bool,
    max_slice_id: u8,
    slice_end_sym: [Option<u8>; 16],
}

impl Default for SlotMeta {
    fn default() -> Self {
        Self {
            frame_id: u32::MAX,
            codec_mode: CodecMode::Hevc,
            is_keyframe: false,
            is_ltr: false,
            end_of_frame: false,
            max_slice_id: 0,
            slice_end_sym: [None; 16],
        }
    }
}

#[derive(Debug, Clone)]
struct PendingHybridFrame {
    frame_id: u32,
    codec_mode: CodecMode,
    is_keyframe: bool,
    end_of_frame: bool,
    capture_ts_us: u32,
    complete_ts_us: u64,
    recovered_symbols: usize,
    payload: Vec<u8>,
}

/// Unified USP v1 media receiver supporting `HybridAdaptive`, `UltraLowLatencyVideo`, and
/// `SharpDesktop` modes with 0-RTT Cauchy RS FEC recovery and continuous `FeedbackAck` loop.
pub struct UspReceiver {
    config: ReceiverConfig,
    transport: Arc<dyn MediaDatagramTransport>,
    udp: Option<Arc<UdpMediaTransport>>,
    local_addr: Option<SocketAddr>,
    reassembler: FrameRingReassembler,
    slot_meta: Vec<SlotMeta>,
    compositor: Option<Compositor>,
    video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    cc: UspCc,
    vsync_pll: VsyncPll,

    // Ordered hybrid desktop state:
    next_hybrid_frame_id: Option<u32>,
    pending_hybrid: Vec<PendingHybridFrame>,
    pending_blits_for_frame: usize,
    pending_tiles_for_frame: usize,
    ready_frames: VecDeque<ReceivedFrame>,

    // Continuous FeedbackAck / ControlSync state:
    last_feedback_sent_us: u64,
    packets_since_feedback: u32,
    last_echo_capture_ts_us: u32,
    last_ltr_frame_id: Option<u32>,
    last_ltr_slot_id: u8,
    fec_recovered_pending: bool,
    unrecoverable_pending: bool,
    keyframe_requested_pending: bool,
    feedback_seq: u16,
    feedback_frame_id: u32,
    vblank_seq: u32,
    shutdown_called: bool,

    // Reusable scratch buffers:
    rx_batch: Vec<ReceivedPacket>,
    frame_scratch: Vec<u8>,

    // Telemetry counters:
    packets_received: u64,
    frames_completed: u64,
    hybrid_frames_applied: u64,
    video_frames_decoded: u64,
    feedback_acks_sent: u64,
    control_syncs_sent: u64,
}

impl fmt::Debug for UspReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UspReceiver")
            .field("mode", &self.config.mode)
            .field("width", &self.config.width)
            .field("height", &self.config.height)
            .field("stream_id", &self.config.stream_id)
            .field("local_addr", &self.local_addr)
            .field("frames_completed", &self.frames_completed)
            .finish_non_exhaustive()
    }
}

impl UspReceiver {
    /// Performs 0-RTT HKDF-SHA256 key derivation from `creds`, binds a tuned raw UDP socket at
    /// `bind_addr` targeting `peer_addr`, and builds a ready-to-receive [`UspReceiver`].
    pub fn bind_udp(
        config: ReceiverConfig,
        creds: &SessionCredentials,
        bind_addr: SocketAddr,
        peer_addr: SocketAddr,
        video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        let cipher = creds.derive_cipher(SessionRole::Responder)?;
        let mut udp_cfg = UdpTransportConfig::new(bind_addr, peer_addr);
        udp_cfg.poll_mode = config.poll_mode;
        udp_cfg.pool_capacity = config.pool_capacity;
        udp_cfg.pool_buf_size = config.max_symbol_bytes.max(LAN_JUMBO_MTU_BYTES);
        udp_cfg.mtu = MtuConfig::default();

        let udp = Arc::new(UdpMediaTransport::bind(udp_cfg, cipher)?);
        let local_addr = udp.local_addr();
        let transport: Arc<dyn MediaDatagramTransport> =
            Arc::clone(&udp) as Arc<dyn MediaDatagramTransport>;
        let mut receiver = Self::with_transport(config, transport, video_decoder)?;
        receiver.udp = Some(udp);
        receiver.local_addr = Some(local_addr);
        Ok(receiver)
    }

    /// Constructs a [`UspReceiver`] over any pre-bound [`MediaDatagramTransport`].
    pub fn with_transport(
        config: ReceiverConfig,
        transport: Arc<dyn MediaDatagramTransport>,
        video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        if config.mode == StreamMode::UltraLowLatencyVideo && video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }

        let reassembler = FrameRingReassembler::new(ReassemblerConfig {
            slot_count: config.reassembler_slots,
            max_data_k: config.max_fec_data_k,
            max_parity_m: config.max_fec_parity_m,
            max_symbol_bytes: config.max_symbol_bytes,
        })?;

        let compositor = match config.mode {
            StreamMode::UltraLowLatencyVideo => None,
            StreamMode::SharpDesktop | StreamMode::HybridAdaptive => Some(Compositor::new(
                config.width,
                config.height,
                config.compositor_pixel_format,
            )?),
        };

        let mut cc_cfg = config.cc;
        cc_cfg.loss_tracker.reorder_window = cc_cfg.loss_tracker.reorder_window.min(12);

        Ok(Self {
            slot_meta: vec![SlotMeta::default(); config.reassembler_slots],
            config,
            transport,
            udp: None,
            local_addr: None,
            reassembler,
            compositor,
            video_decoder,
            cc: UspCc::new(cc_cfg),
            vsync_pll: VsyncPll::new(config.vsync_pll),
            next_hybrid_frame_id: None,
            pending_hybrid: Vec::with_capacity(8),
            pending_blits_for_frame: 0,
            pending_tiles_for_frame: 0,
            ready_frames: VecDeque::with_capacity(8),
            last_feedback_sent_us: 0,
            packets_since_feedback: 0,
            last_echo_capture_ts_us: 0,
            last_ltr_frame_id: None,
            last_ltr_slot_id: 0xFF,
            fec_recovered_pending: false,
            unrecoverable_pending: false,
            keyframe_requested_pending: false,
            feedback_seq: 0,
            feedback_frame_id: 0,
            vblank_seq: 0,
            shutdown_called: false,
            rx_batch: Vec::with_capacity(64),
            frame_scratch: Vec::with_capacity(131_072),
            packets_received: 0,
            frames_completed: 0,
            hybrid_frames_applied: 0,
            video_frames_decoded: 0,
            feedback_acks_sent: 0,
            control_syncs_sent: 0,
        })
    }

    /// Returns the bound UDP socket address when created via [`Self::bind_udp`].
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Updates the remote sender UDP socket address when backed by `UdpMediaTransport`.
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

    /// Returns a read-only reference to the persistent 4:4:4 desktop [`Compositor`] when active.
    #[inline]
    pub const fn compositor(&self) -> Option<&Compositor> {
        self.compositor.as_ref()
    }

    /// Returns a mutable reference to the persistent 4:4:4 desktop [`Compositor`] when active.
    #[inline]
    pub fn compositor_mut(&mut self) -> Option<&mut Compositor> {
        self.compositor.as_mut()
    }

    /// Returns a read-only reference to the receiver's `UspCc` controller.
    #[inline]
    pub const fn cc(&self) -> &UspCc {
        &self.cc
    }

    /// Polls the transport up to `timeout` until the next complete desktop or video frame is
    /// ready (running 0-RTT Cauchy RS FEC recovery and emitting `FeedbackAck` packets automatically).
    pub fn poll_frame(&mut self, timeout: Duration) -> StreamResult<Option<ReceivedFrame>> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        if let Some(frame) = self.ready_frames.pop_front() {
            return Ok(Some(frame));
        }

        let deadline = Instant::now() + timeout;
        loop {
            self.drain_available_packets()?;
            if let Some(frame) = self.ready_frames.pop_front() {
                return Ok(Some(frame));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Flush any timed-out pending hybrid frames if nothing else arrived.
                self.flush_stale_hybrid_if_needed()?;
                return Ok(self.ready_frames.pop_front());
            }

            let wait = remaining.min(Duration::from_millis(2));
            if let Some(pkt) = self.transport.recv_packet_timeout(wait)? {
                self.process_received_packet(&pkt)?;
            }
            self.maybe_send_periodic_feedback(false)?;
            if let Some(frame) = self.ready_frames.pop_front() {
                return Ok(Some(frame));
            }
        }
    }

    /// Records a local display `VBlank` observation, updates the receiver [`VsyncPll`], and
    /// transmits a 16-byte `ControlSync::VsyncPhase` packet back to the sender.
    pub fn report_vblank(
        &mut self,
        decode_done_ts_us: u64,
        vblank_ts_us: u64,
    ) -> StreamResult<VsyncPllSnapshot> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let snap = self.vsync_pll.update(VsyncPllSample {
            decode_done_ts_us,
            vblank_ts_us,
        });
        let vseq = self.vblank_seq;
        self.vblank_seq = self.vblank_seq.wrapping_add(1);

        let sync = ControlSync::VsyncPhase {
            phase_error_us: snap.phase_error_us.round() as i32,
            refresh_interval_us: self.config.vsync_pll.nominal_period_us.round().max(1.0) as u32,
            vblank_seq: vseq,
        };
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&sync, &mut payload)?;
        let seq = self.next_feedback_seq();
        let fid = self.next_feedback_frame_id();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::EMPTY,
            self.config.stream_id,
            0,
            0,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            monotonic_now_us() as u32,
        );
        send_usp_packet(self.transport.as_ref(), &hdr, &payload)?;
        self.control_syncs_sent += 1;
        Ok(snap)
    }

    /// Explicitly transmits a 28-byte `FeedbackAck` packet reflecting current SACK, OWD, and LTR state.
    pub fn send_feedback_ack(&mut self) -> StreamResult<()> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        self.emit_feedback_ack(monotonic_now_us())
    }

    /// Returns live receiver telemetry counters, CC snapshot, reassembler stats, and transport stats.
    pub fn stats(&self) -> ReceiverStats {
        let pll = self.vsync_pll.snapshot();
        ReceiverStats {
            packets_received: self.packets_received,
            frames_completed: self.frames_completed,
            hybrid_frames_applied: self.hybrid_frames_applied,
            video_frames_decoded: self.video_frames_decoded,
            feedback_acks_sent: self.feedback_acks_sent,
            control_syncs_sent: self.control_syncs_sent,
            vsync_locked: pll.locked,
            vsync_phase_error_us: pll.phase_error_us,
            cc: self.cc.snapshot(),
            reassembler: *self.reassembler.stats(),
            transport: self.transport.telemetry(),
        }
    }

    /// Cleanly shuts down the underlying UDP/QUIC transport and hardware video decoder.
    pub fn shutdown(&mut self) {
        if self.shutdown_called {
            return;
        }
        self.shutdown_called = true;
        if let Some(dec) = self.video_decoder.as_mut() {
            let _ = dec.flush();
        }
        self.transport.shutdown();
    }

    fn drain_available_packets(&mut self) -> StreamResult<()> {
        let mut batch = std::mem::take(&mut self.rx_batch);
        batch.clear();
        let count = self.transport.try_recv_batch(&mut batch, 64)?;
        if count > 0 {
            for pkt in batch.drain(..) {
                self.process_received_packet(&pkt)?;
            }
        }
        self.rx_batch = batch;
        Ok(())
    }

    fn process_received_packet(&mut self, pkt: &ReceivedPacket) -> StreamResult<()> {
        let bytes = pkt.buf.as_slice();
        let Ok(hdr) = decode_header(bytes) else {
            return Ok(());
        };
        if hdr.stream_id != self.config.stream_id {
            return Ok(());
        }
        let payload = &bytes[HEADER_LEN..];
        let rx_ts_us = monotonic_now_us();

        match hdr.packet_type {
            PacketType::VideoSlice
            | PacketType::FecParity
            | PacketType::BlitOp
            | PacketType::DamageTile => {
                self.packets_received += 1;
                self.packets_since_feedback = self.packets_since_feedback.saturating_add(1);
                self.last_echo_capture_ts_us = hdr.capture_ts_us;
                let meta = PacketMeta::from(&hdr);
                self.cc.on_packet_received(meta, rx_ts_us, payload.len());

                let event = self.reassembler.ingest_packet(meta, payload, rx_ts_us)?;

                // Only update slot metadata on newly accepted packets (`Buffered`, `SliceReady`,
                // `FrameReady`) — never on `IgnoredStale` or `Duplicate` — so a stale packet from
                // `F - slot_count` can never clobber active frame `F`'s metadata.
                if matches!(
                    event,
                    IngestEvent::Buffered { .. }
                        | IngestEvent::SliceReady(_)
                        | IngestEvent::FrameReady(_)
                ) {
                    self.record_slot_meta(meta.frame_id_u24(), &hdr);
                }

                if self.reassembler.take_last_evicted_incomplete().is_some() {
                    self.unrecoverable_pending = true;
                    if self.last_ltr_frame_id.is_none() {
                        self.keyframe_requested_pending = true;
                    }
                    self.maybe_send_periodic_feedback(true)?;
                }

                if let IngestEvent::FrameReady(completed) = event {
                    self.on_frame_completed(completed)?;
                } else if self.packets_since_feedback >= 32 {
                    // Emit intermediate SACK before > 32 packets accumulate so the 64-bit
                    // FeedbackAck SACK window always overlaps the prior ACK on large keyframes.
                    self.maybe_send_periodic_feedback(true)?;
                }
            }
            PacketType::ControlSync => {
                if let Ok(ControlSync::MtuProbe {
                    probe_id,
                    probe_mtu,
                    ..
                }) = decode_control_sync(payload)
                {
                    let reply = ControlSync::MtuProbeReply {
                        probe_id,
                        acked_mtu: probe_mtu,
                        rx_ts_us: rx_ts_us as u32,
                    };
                    let mut reply_buf = [0u8; CONTROL_SYNC_LEN];
                    encode_control_sync_into(&reply, &mut reply_buf)?;
                    let seq = self.next_feedback_seq();
                    let fid = self.next_feedback_frame_id();
                    let reply_hdr = PacketHeader::new(
                        PacketType::ControlSync,
                        PacketFlags::EMPTY,
                        self.config.stream_id,
                        0,
                        0,
                        CodecMode::RawControl,
                        seq,
                        fid,
                        0,
                        1,
                        0,
                        rx_ts_us as u32,
                    );
                    send_usp_packet(self.transport.as_ref(), &reply_hdr, &reply_buf)?;
                    self.control_syncs_sent += 1;
                }
            }
            PacketType::CursorShape | PacketType::AudioFrame | PacketType::FeedbackAck => {}
        }
        Ok(())
    }

    fn record_slot_meta(&mut self, fid: u32, hdr: &PacketHeader) {
        let slot_idx = (fid as usize) & (self.slot_meta.len() - 1);
        let slot = &mut self.slot_meta[slot_idx];
        if slot.frame_id == fid {
            slot.is_keyframe |= hdr.flags.contains(PacketFlags::KEYFRAME);
            slot.is_ltr |= hdr.flags.contains(PacketFlags::LTR_CANDIDATE);
            slot.end_of_frame |= hdr.flags.contains(PacketFlags::END_OF_FRAME);
            if hdr.packet_type != PacketType::FecParity {
                slot.codec_mode = hdr.codec_mode;
                slot.max_slice_id = slot.max_slice_id.max(hdr.slice_id);
            }
        } else if slot.frame_id == u32::MAX || frame_id_diff(fid, slot.frame_id) > 0 {
            *slot = SlotMeta {
                frame_id: fid,
                codec_mode: hdr.codec_mode,
                is_keyframe: hdr.flags.contains(PacketFlags::KEYFRAME),
                is_ltr: hdr.flags.contains(PacketFlags::LTR_CANDIDATE),
                end_of_frame: hdr.flags.contains(PacketFlags::END_OF_FRAME),
                max_slice_id: hdr.slice_id,
                slice_end_sym: [None; 16],
            };
        }
        if slot.frame_id == fid
            && hdr.packet_type != PacketType::FecParity
            && hdr.flags.contains(PacketFlags::END_OF_SLICE)
            && usize::from(hdr.slice_id) < 16
        {
            slot.slice_end_sym[usize::from(hdr.slice_id)] = Some(hdr.sym_idx);
        }
    }

    fn on_frame_completed(&mut self, completed: CompletedFrame) -> StreamResult<()> {
        self.frames_completed += 1;
        let sm = self.slot_meta[completed.slot_idx];
        if completed.recovered_symbols > 0 {
            self.fec_recovered_pending = true;
        }
        if sm.is_ltr || sm.is_keyframe {
            self.last_ltr_frame_id = Some(completed.frame_id);
            self.last_ltr_slot_id = 0;
        }

        match sm.codec_mode {
            CodecMode::BlitOps | CodecMode::YCoCgRLossless => {
                let mut payload = Vec::new();
                reconstruct_frame_payload(&self.reassembler, completed, &mut payload)?;
                self.enqueue_hybrid_frame(PendingHybridFrame {
                    frame_id: completed.frame_id,
                    codec_mode: sm.codec_mode,
                    is_keyframe: sm.is_keyframe,
                    end_of_frame: sm.end_of_frame,
                    capture_ts_us: completed.capture_ts_us,
                    complete_ts_us: completed.complete_rx_ts_us,
                    recovered_symbols: completed.recovered_symbols,
                    payload,
                })?;
            }
            CodecMode::Hevc | CodecMode::H264 | CodecMode::Av1 => {
                self.decode_completed_video_frame(completed, sm)?;
            }
            CodecMode::Opus | CodecMode::RawControl => {}
        }

        // Send immediate FeedbackAck on every completed frame so sender CC/FEC/LTR stays tight!
        self.maybe_send_periodic_feedback(true)?;
        Ok(())
    }

    fn enqueue_hybrid_frame(&mut self, frame: PendingHybridFrame) -> StreamResult<()> {
        if frame.is_keyframe {
            // A full desktop keyframe supersedes any vanished pre-blackout frames immediately.
            self.pending_hybrid.clear();
            self.pending_blits_for_frame = 0;
            self.pending_tiles_for_frame = 0;
            self.next_hybrid_frame_id = Some(frame_id_wrapping_add(frame.frame_id, 1));
            return self.apply_hybrid_payload(&frame);
        }

        if let Some(expected) = self.next_hybrid_frame_id {
            // Never apply a stale delayed hybrid delta on top of newer framebuffer pixels or
            // rewind `next_hybrid_frame_id`.
            if frame_id_diff(frame.frame_id, expected) < 0 {
                return Ok(());
            }
        } else {
            self.next_hybrid_frame_id = Some(frame.frame_id);
        }

        self.pending_hybrid.push(frame);
        self.pending_hybrid
            .sort_by(|a, b| frame_id_diff(a.frame_id, b.frame_id).cmp(&0));

        while let Some(expected) = self.next_hybrid_frame_id {
            let Some(first) = self.pending_hybrid.first() else {
                break;
            };
            let diff = frame_id_diff(first.frame_id, expected);
            if diff < 0 {
                self.pending_hybrid.remove(0);
                continue;
            }
            // Defer ONLY when `diff == 1` (a DamageTile arrived one packet ahead of its BlitOp).
            // Any gap `diff > 1` means earlier frames were lost; advance immediately without stalling.
            if diff == 0 || diff > 1 || self.pending_hybrid.len() >= 4 {
                let item = self.pending_hybrid.remove(0);
                self.next_hybrid_frame_id = Some(frame_id_wrapping_add(item.frame_id, 1));
                self.apply_hybrid_payload(&item)?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn flush_stale_hybrid_if_needed(&mut self) -> StreamResult<()> {
        while !self.pending_hybrid.is_empty() {
            let item = self.pending_hybrid.remove(0);
            self.next_hybrid_frame_id = Some(frame_id_wrapping_add(item.frame_id, 1));
            self.apply_hybrid_payload(&item)?;
        }
        Ok(())
    }

    fn apply_hybrid_payload(&mut self, item: &PendingHybridFrame) -> StreamResult<()> {
        let Some(compositor) = self.compositor.as_mut() else {
            return Ok(());
        };
        match item.codec_mode {
            CodecMode::BlitOps => {
                let blits = decode_and_apply_hybrid_blits(&item.payload, compositor)?;
                self.pending_blits_for_frame += blits;
                if item.end_of_frame {
                    let blits_applied = std::mem::take(&mut self.pending_blits_for_frame);
                    self.hybrid_frames_applied += 1;
                    self.ready_frames.push_back(ReceivedFrame::Desktop {
                        frame_id: item.frame_id,
                        capture_ts_us: item.capture_ts_us,
                        complete_ts_us: item.complete_ts_us,
                        recovered_symbols: item.recovered_symbols,
                        blits_applied,
                        tiles_applied: 0,
                    });
                }
            }
            CodecMode::YCoCgRLossless => {
                let tiles = decode_and_apply_hybrid_tiles(&item.payload, compositor)?;
                self.pending_tiles_for_frame += tiles;
                if item.end_of_frame {
                    let blits_applied = std::mem::take(&mut self.pending_blits_for_frame);
                    let tiles_applied = std::mem::take(&mut self.pending_tiles_for_frame);
                    self.hybrid_frames_applied += 1;
                    self.ready_frames.push_back(ReceivedFrame::Desktop {
                        frame_id: item.frame_id,
                        capture_ts_us: item.capture_ts_us,
                        complete_ts_us: item.complete_ts_us,
                        recovered_symbols: item.recovered_symbols,
                        blits_applied,
                        tiles_applied,
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn decode_completed_video_frame(
        &mut self,
        completed: CompletedFrame,
        sm: SlotMeta,
    ) -> StreamResult<()> {
        let Some(codec) = wire_to_video_codec(sm.codec_mode) else {
            return Ok(());
        };
        let Some(decoder) = self.video_decoder.as_mut() else {
            return Err(StreamError::MissingVideoDecoder);
        };

        let slice_count = sm.max_slice_id.saturating_add(1);
        let can_split_slices =
            slice_count > 1 && has_complete_slice_bounds(&sm, slice_count, completed.data_k);
        let mut decoded_out: Option<DecodedFrame> = None;

        if can_split_slices {
            // Reconstruct each sub-frame slice individually using verified `END_OF_SLICE` bounds.
            let mut sym_start = 0usize;
            for s in 0..usize::from(slice_count) {
                let sym_end = sm.slice_end_sym[s].map_or_else(
                    || usize::from(completed.data_k.saturating_sub(1)),
                    usize::from,
                );
                self.frame_scratch.clear();
                for j in sym_start..=sym_end {
                    let sym = self
                        .reassembler
                        .symbol_slice(completed.slot_idx, j)
                        .ok_or(StreamError::CorruptPayload("missing slice symbol"))?;
                    if completed.data_k == 1 && completed.parity_m == 0 {
                        self.frame_scratch.extend_from_slice(sym);
                    } else {
                        let valid_len =
                            usize::from(unbezel_stream_proto::decode_fec_symbol_len(sym)?);
                        let end = unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN + valid_len;
                        if end > sym.len() {
                            return Err(StreamError::CorruptPayload("invalid slice symbol len"));
                        }
                        self.frame_scratch.extend_from_slice(
                            &sym[unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN..end],
                        );
                    }
                }
                let slice = EncodedSlice {
                    frame_id: u64::from(completed.frame_id),
                    slice_id: s as u8,
                    slice_count,
                    codec,
                    format: BitstreamFormat::AnnexB,
                    is_keyframe: sm.is_keyframe,
                    is_ltr: sm.is_ltr,
                    capture_ts_us: u64::from(completed.capture_ts_us),
                    encode_done_ts_us: completed.complete_rx_ts_us,
                    encode_latency_us: 0,
                    payload: self.frame_scratch.clone(),
                    parameter_sets: None,
                };
                match decoder.decode_slice(&slice) {
                    Ok(Some(frame)) => decoded_out = Some(frame),
                    Ok(None) => {}
                    Err(HwError::Codec(_)) => {
                        // Missing initial parameter sets (VPS/SPS/PPS) or broken reference chain:
                        // trigger immediate 1-RTT keyframe recovery via FeedbackAck instead of failing.
                        self.keyframe_requested_pending = true;
                        return Ok(());
                    }
                    Err(err) => return Err(err.into()),
                }
                sym_start = sym_end + 1;
            }
        } else {
            // Single-slice frame OR multi-slice frame whose intermediate `END_OF_SLICE` packet
            // was lost and recovered via Cauchy RS FEC: reconstruct full Annex-B frame cleanly.
            reconstruct_frame_payload(&self.reassembler, completed, &mut self.frame_scratch)?;
            let slice = EncodedSlice {
                frame_id: u64::from(completed.frame_id),
                slice_id: 0,
                slice_count: 1,
                codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe: sm.is_keyframe,
                is_ltr: sm.is_ltr,
                capture_ts_us: u64::from(completed.capture_ts_us),
                encode_done_ts_us: completed.complete_rx_ts_us,
                encode_latency_us: 0,
                payload: self.frame_scratch.clone(),
                parameter_sets: None,
            };
            match decoder.decode_slice(&slice) {
                Ok(frame_opt) => decoded_out = frame_opt,
                Err(HwError::Codec(_)) => {
                    self.keyframe_requested_pending = true;
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            }
        }

        if let Some(decoded) = decoded_out {
            self.sync_compositor_with_decoded_video(&decoded);
            self.video_frames_decoded += 1;
            let decode_done_ts_us = monotonic_now_us();
            self.ready_frames.push_back(ReceivedFrame::Video {
                frame_id: completed.frame_id,
                capture_ts_us: completed.capture_ts_us,
                decode_done_ts_us,
                recovered_symbols: completed.recovered_symbols,
                decoded,
            });
        }
        Ok(())
    }

    fn sync_compositor_with_decoded_video(&mut self, decoded: &DecodedFrame) {
        // Keep the persistent HybridAdaptive compositor synced when an AutoHybrid frame
        // fell back to the hardware video track so subsequent small lossless deltas compose cleanly.
        if self.config.mode == StreamMode::HybridAdaptive
            && let Some(comp) = self.compositor.as_mut()
            && decoded.width == comp.width()
            && decoded.height == comp.height()
            && let Ok(mut pixels) = decoded.surface.read_bgra()
        {
            if comp.format() == HybridPixelFormat::Rgba8 {
                for px in pixels.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            let full_rect = HybridRect {
                x: 0,
                y: 0,
                width: decoded.width,
                height: decoded.height,
            };
            let stride = (decoded.width as usize) * 4;
            let _ = comp.apply_raw_rect(full_rect, &pixels, stride);
        }
    }

    fn maybe_send_periodic_feedback(&mut self, force: bool) -> StreamResult<()> {
        if !self.cc.loss_tracker().is_initialized() {
            return Ok(());
        }
        let now_us = monotonic_now_us();
        let interval_us = u64::try_from(self.config.feedback_interval.as_micros()).unwrap_or(5_000);
        if force || now_us.saturating_sub(self.last_feedback_sent_us) >= interval_us {
            self.emit_feedback_ack(now_us)?;
        }
        Ok(())
    }

    fn emit_feedback_ack(&mut self, now_us: u64) -> StreamResult<()> {
        let (highest_packet_seq, sack_bitmap) = self.cc.loss_tracker().sack_snapshot();
        let cc_snap = self.cc.snapshot();

        let mut flags = FeedbackFlags::NONE;
        let ltr_frame_id = if let Some(fid) = self.last_ltr_frame_id {
            flags |= FeedbackFlags::LTR_ACK_VALID;
            fid
        } else {
            0
        };
        if self.fec_recovered_pending {
            flags |= FeedbackFlags::FEC_RECOVERED;
            self.fec_recovered_pending = false;
        }
        if self.unrecoverable_pending {
            flags |= FeedbackFlags::REQUEST_LTR_RECOVERY;
            self.unrecoverable_pending = false;
        }
        if self.keyframe_requested_pending {
            flags |= FeedbackFlags::REQUEST_KEYFRAME;
            self.keyframe_requested_pending = false;
        }
        if cc_snap.state == BandwidthState::Overusing {
            flags |= FeedbackFlags::CONGESTION_WARNING;
        }

        let ack = FeedbackAck {
            highest_packet_seq,
            decode_queue_depth: self.ready_frames.len().min(usize::from(u8::MAX)) as u8,
            flags,
            echo_capture_ts_us: self.last_echo_capture_ts_us,
            sack_bitmap,
            owd_gradient_us: cc_snap
                .smoothed_queue_us
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                as i32,
            ltr_frame_id,
            ltr_slot_id: self.last_ltr_slot_id,
            recv_rate_kbps: (cc_snap.delivery_rate_bps / 1_000).min(u64::from(u32::MAX)) as u32,
        };

        let mut payload = [0u8; FEEDBACK_ACK_LEN];
        encode_feedback_ack_into(&ack, &mut payload)?;
        let seq = self.next_feedback_seq();
        let fid = self.next_feedback_frame_id();
        let hdr = PacketHeader::new(
            PacketType::FeedbackAck,
            PacketFlags::EMPTY,
            self.config.stream_id,
            0,
            0,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            now_us as u32,
        );
        send_usp_packet(self.transport.as_ref(), &hdr, &payload)?;
        self.last_feedback_sent_us = now_us;
        self.packets_since_feedback = 0;
        self.feedback_acks_sent += 1;
        Ok(())
    }

    #[inline]
    fn next_feedback_seq(&mut self) -> u16 {
        let s = self.feedback_seq;
        self.feedback_seq = self.feedback_seq.wrapping_add(1);
        s
    }

    #[inline]
    fn next_feedback_frame_id(&mut self) -> u32 {
        let f = self.feedback_frame_id;
        self.feedback_frame_id = frame_id_wrapping_add(self.feedback_frame_id, 1);
        f
    }
}

impl Drop for UspReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Checks whether all intermediate `END_OF_SLICE` boundaries `0..(slice_count - 1)` were observed
/// and form a valid strictly ascending partition of `0..data_k`.
fn has_complete_slice_bounds(sm: &SlotMeta, slice_count: u8, data_k: u8) -> bool {
    if slice_count <= 1 || data_k == 0 {
        return false;
    }
    let mut prev_end: Option<u8> = None;
    for (s, &recorded_end) in sm
        .slice_end_sym
        .iter()
        .enumerate()
        .take(usize::from(slice_count))
    {
        let end = if let Some(e) = recorded_end {
            e
        } else if s + 1 == usize::from(slice_count) {
            data_k - 1
        } else {
            return false;
        };
        if end >= data_k {
            return false;
        }
        if let Some(prev) = prev_end
            && end <= prev
        {
            return false;
        }
        prev_end = Some(end);
    }
    prev_end == Some(data_k - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use unbezel_stream_core::FecEncoder;
    use unbezel_stream_hw::{CpuFrameSurface, DecodeConfig, VideoCodec};
    use unbezel_stream_proto::encode_fec_symbol_len_into;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    #[derive(Debug)]
    struct CapturingDecoder {
        cfg: DecodeConfig,
        received_slices: Vec<(u8, u8, Vec<u8>)>,
    }

    impl HardwareVideoDecoder for CapturingDecoder {
        fn config(&self) -> &DecodeConfig {
            &self.cfg
        }

        fn is_hardware_accelerated(&self) -> bool {
            false
        }

        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            self.received_slices
                .push((slice.slice_id, slice.slice_count, slice.payload.clone()));
            let bgra = vec![0u8; (self.cfg.width * self.cfg.height * 4) as usize];
            let surface = Arc::new(CpuFrameSurface::from_bgra(
                self.cfg.width,
                self.cfg.height,
                bgra,
            )?);
            Ok(Some(DecodedFrame {
                frame_id: slice.frame_id,
                capture_ts_us: slice.capture_ts_us,
                decode_done_ts_us: monotonic_now_us(),
                decode_latency_us: 0,
                width: self.cfg.width,
                height: self.cfg.height,
                pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                surface,
            }))
        }

        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(Vec::new())
        }
    }

    fn make_raw_packet(hdr: &PacketHeader, payload: &[u8]) -> ReceivedPacket {
        let pool = unbezel_stream_transport::PacketPool::new(4, 1500);
        let mut buf = pool.try_acquire().unwrap();
        hdr.encode_into(&mut buf.as_full_mut()[..HEADER_LEN])
            .unwrap();
        buf.as_full_mut()[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
        buf.set_len(HEADER_LEN + payload.len());
        ReceivedPacket {
            buf,
            from: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            recv_at: Instant::now(),
        }
    }

    #[test]
    fn stale_packet_cannot_clobber_active_slot_meta() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
        cfg.reassembler_slots = 16;
        let dec = CapturingDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            received_slices: Vec::new(),
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Symbol 0 of active frame F = 16 (lands in ring slot 16 & 15 == 0).
        let mut sym0 = [0u8; 6];
        encode_fec_symbol_len_into(4, &mut sym0).unwrap();
        sym0[2..6].copy_from_slice(b"ABCD");
        let hdr_f16_s0 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::LTR_CANDIDATE,
            0,
            0,
            0,
            CodecMode::Hevc,
            100,
            16,
            0,
            2,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_f16_s0, &sym0))
            .unwrap();
        assert_eq!(rx.slot_meta[0].frame_id, 16);
        assert!(rx.slot_meta[0].is_keyframe);
        assert_eq!(rx.slot_meta[0].codec_mode, CodecMode::Hevc);

        // Inject a stale packet from F - slot_count = 0 (collides on slot_idx 0!) with conflicting
        // CodecMode::H264 and no keyframe/LTR flags: reassembler returns IgnoredStale and slot_meta
        // for active frame 16 must remain completely untouched!
        let hdr_stale_f0 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_FRAME,
            0,
            0,
            3,
            CodecMode::H264,
            1,
            0,
            0,
            2,
            0,
            10,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_stale_f0, &sym0))
            .unwrap();
        assert_eq!(rx.slot_meta[0].frame_id, 16);
        assert_eq!(rx.slot_meta[0].codec_mode, CodecMode::Hevc);
        assert!(rx.slot_meta[0].is_keyframe);
        assert!(rx.slot_meta[0].is_ltr);
        assert_eq!(rx.slot_meta[0].max_slice_id, 0);

        // Complete frame 16 with symbol 1 and verify full frame decodes cleanly.
        let mut sym1 = [0u8; 6];
        encode_fec_symbol_len_into(4, &mut sym1).unwrap();
        sym1[2..6].copy_from_slice(b"EFGH");
        let hdr_f16_s1 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            101,
            16,
            1,
            2,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_f16_s1, &sym1))
            .unwrap();
        assert_eq!(rx.video_frames_decoded, 1);
    }

    #[test]
    fn multi_slice_fec_recovery_missing_end_of_slice_falls_back_to_full_frame() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
        let dec = CapturingDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            received_slices: Vec::new(),
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Build 2-slice frame (K=2, M=1): slice 0 = sym 0 (LOST!), slice 1 = sym 1, parity = sym 2.
        let mut data = [0u8; 12]; // 2 symbols x 6 bytes
        encode_fec_symbol_len_into(4, &mut data[0..6]).unwrap();
        data[2..6].copy_from_slice(b"SLC0");
        encode_fec_symbol_len_into(4, &mut data[6..12]).unwrap();
        data[8..12].copy_from_slice(b"SLC1");

        let mut parity = [0u8; 6];
        let mut fec = FecEncoder::new(2, 1).unwrap();
        fec.encode_parity_contiguous(&data, &mut parity, 2, 1, 6, 6)
            .unwrap();

        // Deliver ONLY slice 1 (sym 1) + parity (sym 2); sym 0 (slice 0 END_OF_SLICE) was dropped!
        let hdr_s1 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            1,
            CodecMode::Hevc,
            11,
            5,
            1,
            2,
            1,
            5000,
        );
        let hdr_p0 = PacketHeader::new(
            PacketType::FecParity,
            PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            12,
            5,
            2,
            2,
            1,
            5000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_s1, &data[6..12]))
            .unwrap();
        rx.process_received_packet(&make_raw_packet(&hdr_p0, &parity))
            .unwrap();

        // FEC recovers sym 0 and falls back to full-frame Annex-B delivery (`SLC0SLC1`) without
        // silently dropping either slice!
        assert_eq!(rx.video_frames_decoded, 1);
        assert_eq!(rx.reassembler.stats().frames_fec_recovered, 1);
        assert_eq!(rx.frame_scratch, b"SLC0SLC1");
    }

    #[test]
    fn stale_delayed_hybrid_frame_is_dropped_without_corrupting_compositor() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(16, 16, 60, StreamMode::SharpDesktop);
        let mut rx = UspReceiver::with_transport(cfg, transport, None).unwrap();

        let make_solid_tile_payload = |bgra: [u8; 4]| -> Vec<u8> {
            let hdr = unbezel_stream_proto::DamageTileHeader {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                encoding: unbezel_stream_proto::TileEncoding::SolidFill,
                flags: unbezel_stream_proto::TileFlags::BGR_ORDER,
                payload_len: 4,
            };
            let mut out = vec![0u8; unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN + 4];
            hdr.encode_into(&mut out).unwrap();
            out[unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN..].copy_from_slice(&bgra);
            out
        };

        // Apply newer frame 10 (solid green).
        let green = [0x00, 0xFF, 0x00, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 1000,
            complete_ts_us: 1010,
            recovered_symbols: 0,
            payload: make_solid_tile_payload(green),
        })
        .unwrap();
        assert_eq!(rx.next_hybrid_frame_id, Some(11));
        assert_eq!(&rx.compositor().unwrap().framebuffer()[..4], &green);

        // Now deliver a stale delayed older frame 8 (solid red): must be dropped cleanly without
        // overwriting green pixels OR rewinding `next_hybrid_frame_id`!
        let red = [0x00, 0x00, 0xFF, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 8,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 800,
            complete_ts_us: 1020,
            recovered_symbols: 0,
            payload: make_solid_tile_payload(red),
        })
        .unwrap();
        assert_eq!(rx.next_hybrid_frame_id, Some(11));
        assert_eq!(&rx.compositor().unwrap().framebuffer()[..4], &green);
    }
}
