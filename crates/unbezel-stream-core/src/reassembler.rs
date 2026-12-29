//! Fixed-slot, zero-allocation ring-buffer frame & slice reassembler with
//! integrated 0-RTT Cauchy RS FEC recovery.
//!
//! All symbol storage and FEC scratch memory is allocated once at construction.
//! Steady-state [`FrameRingReassembler::ingest_packet`] performs zero heap
//! allocations, zero `HashMap` lookups, and zero full-buffer zeroing on slot
//! reuse.

use thiserror::Error;

use crate::{
    FLAG_END_OF_FRAME, FLAG_END_OF_SLICE, PacketMeta,
    fec::{FecDecoder, FecError, MAX_DATA_K, MAX_PARITY_M, MAX_TOTAL_SYMBOLS},
    frame_id_diff,
};

/// Maximum number of slices addressable by the 4-bit USP `slice_id` field.
pub const MAX_SLICES_PER_FRAME: usize = 16;

/// Configuration for [`FrameRingReassembler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReassemblerConfig {
    /// Number of concurrent frame slots in the ring (must be a power of 2 in `2..=1024`).
    pub slot_count: usize,
    /// Maximum source symbols `K` per frame (`1..=128`).
    pub max_data_k: usize,
    /// Maximum parity symbols `M` per frame (`0..=64`).
    pub max_parity_m: usize,
    /// Maximum payload bytes per symbol (e.g. `1500` standard MTU or `8952` jumbo MTU).
    pub max_symbol_bytes: usize,
}

impl Default for ReassemblerConfig {
    fn default() -> Self {
        Self {
            slot_count: 8,
            max_data_k: MAX_DATA_K,
            max_parity_m: MAX_PARITY_M,
            max_symbol_bytes: 1500,
        }
    }
}

/// Errors returned by [`FrameRingReassembler`] construction or packet ingestion.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ReassemblerError {
    /// `slot_count` must be a power of two in `2..=1024`.
    #[error("invalid slot_count {0}: must be a power of two in 2..=1024")]
    InvalidSlotCount(usize),
    /// `max_symbol_bytes` must be in `1..=65535`.
    #[error("invalid max_symbol_bytes {0}: must be in 1..=65535")]
    InvalidMaxSymbolBytes(usize),
    /// Packet header had invalid `data_k` or `parity_m` for this reassembler.
    #[error("invalid FEC geometry in packet: data_k={data_k}, parity_m={parity_m}")]
    InvalidPacketGeometry { data_k: u8, parity_m: u8 },
    /// Packet `sym_idx` exceeded `data_k + parity_m - 1`.
    #[error("symbol index {sym_idx} out of bounds for K={data_k}, M={parity_m}")]
    SymbolIndexOutOfBounds {
        sym_idx: u8,
        data_k: u8,
        parity_m: u8,
    },
    /// Packet `slice_id` exceeded 15 (4-bit wire field).
    #[error("slice_id {0} out of bounds (max 15)")]
    SliceIdOutOfBounds(u8),
    /// Packet payload length exceeded configured `max_symbol_bytes`.
    #[error("payload length {actual} exceeds max_symbol_bytes {max}")]
    PayloadTooLarge { actual: usize, max: usize },
    /// Packet for an active frame disagreed on `(data_k, parity_m)`.
    #[error(
        "conflicting FEC geometry for frame {frame_id}: expected ({expected_k}, {expected_m}), got ({actual_k}, {actual_m})"
    )]
    GeometryConflict {
        frame_id: u32,
        expected_k: u8,
        expected_m: u8,
        actual_k: u8,
        actual_m: u8,
    },
    /// Underlying FEC engine error.
    #[error("FEC error: {0}")]
    Fec(#[from] FecError),
}

/// Descriptor for an incrementally completed slice ready for sub-frame decode pipelining.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceSpan {
    /// 24-bit frame identifier.
    pub frame_id: u32,
    /// Ring slot holding this frame's symbol data.
    pub slot_idx: usize,
    /// 4-bit slice index (`0..=15`).
    pub slice_id: u8,
    /// First source symbol index (inclusive) of this slice.
    pub sym_start: u8,
    /// Last source symbol index (inclusive) of this slice.
    pub sym_end: u8,
    /// Total payload bytes across symbols `sym_start..=sym_end`.
    pub byte_len: usize,
}

/// Descriptor for a completed frame ready for decoding or consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedFrame {
    /// 24-bit frame identifier.
    pub frame_id: u32,
    /// Ring slot index from which symbols can be read zero-copy.
    pub slot_idx: usize,
    /// Number of source symbols `K`.
    pub data_k: u8,
    /// Number of parity symbols `M`.
    pub parity_m: u8,
    /// Number of missing source symbols reconstructed via 0-RTT FEC (`0` if no loss).
    pub recovered_symbols: usize,
    /// Total source payload bytes across `0..data_k`.
    pub total_bytes: usize,
    /// Uniform FEC symbol length (padded length of each symbol).
    pub fec_symbol_len: usize,
    /// Accumulated frame flags (keyframe, LTR candidate, etc.).
    pub flags: u8,
    /// Sender capture timestamp (microseconds) carried by the frame.
    pub capture_ts_us: u32,
    /// Receiver arrival timestamp (microseconds) of the first packet of this frame.
    pub first_rx_ts_us: u64,
    /// Receiver arrival timestamp (microseconds) of the packet that completed this frame.
    pub complete_rx_ts_us: u64,
}

/// Outcome of ingesting a single packet into [`FrameRingReassembler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestEvent {
    /// Packet stored; frame is not yet complete and no new slice completed.
    Buffered {
        slot_idx: usize,
        data_received: u16,
        total_received: u16,
        data_k: u8,
    },
    /// A sub-frame slice is now completely received and ready for immediate decode pipelining!
    SliceReady(SliceSpan),
    /// The entire frame is complete (either all `K` data symbols arrived or 0-RTT FEC recovered it).
    FrameReady(CompletedFrame),
    /// Duplicate packet (symbol already present, or frame already emitted).
    Duplicate,
    /// Packet belongs to a frame older than the active ring window and was dropped.
    IgnoredStale,
}

/// Cumulative reassembler telemetry counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblerStats {
    /// Total packets accepted for ingestion (excluding errors).
    pub packets_ingested: u64,
    /// Duplicate packets suppressed.
    pub duplicates_suppressed: u64,
    /// Stale out-of-window packets ignored.
    pub stale_ignored: u64,
    /// Frames completed with zero loss (all `K` source symbols received directly).
    pub frames_clean: u64,
    /// Frames completed via 0-RTT Cauchy RS FEC recovery.
    pub frames_fec_recovered: u64,
    /// Total individual source symbols recovered via FEC.
    pub symbols_fec_recovered: u64,
    /// Sub-frame slices emitted incrementally before full-frame completion.
    pub slices_emitted_early: u64,
    /// Incomplete frames evicted when the ring advanced past them.
    pub frames_evicted_incomplete: u64,
}

#[derive(Debug, Clone)]
struct FrameSlot {
    in_use: bool,
    completed: bool,
    frame_id: u32,
    data_k: u8,
    parity_m: u8,
    flags: u8,
    capture_ts_us: u32,
    first_rx_ts_us: u64,
    fec_sym_len: usize,
    data_received: u16,
    total_received: u16,
    present_bits: [u64; 3],
    present_bools: [bool; MAX_TOTAL_SYMBOLS],
    sym_lens: [u16; MAX_TOTAL_SYMBOLS],
    slice_end_sym: [u8; MAX_SLICES_PER_FRAME],
    slice_emitted_mask: u16,
    /// Flat symbol buffer of size `(max_data_k + max_parity_m) * stride`.
    data: Vec<u8>,
}

impl FrameSlot {
    fn new(max_symbols: usize, stride: usize) -> Self {
        Self {
            in_use: false,
            completed: false,
            frame_id: 0,
            data_k: 0,
            parity_m: 0,
            flags: 0,
            capture_ts_us: 0,
            first_rx_ts_us: 0,
            fec_sym_len: 0,
            data_received: 0,
            total_received: 0,
            present_bits: [0; 3],
            present_bools: [false; MAX_TOTAL_SYMBOLS],
            sym_lens: [0; MAX_TOTAL_SYMBOLS],
            slice_end_sym: [u8::MAX; MAX_SLICES_PER_FRAME],
            slice_emitted_mask: 0,
            data: vec![0u8; max_symbols * stride],
        }
    }

    /// Lightweight metadata-only reset (does NOT touch `self.data` buffer).
    #[inline]
    fn reset_for_frame(&mut self, meta: PacketMeta, rx_ts_us: u64) {
        let total = meta.data_k as usize + meta.parity_m as usize;
        self.in_use = true;
        self.completed = false;
        self.frame_id = meta.frame_id_u24();
        self.data_k = meta.data_k;
        self.parity_m = meta.parity_m;
        self.flags = meta.flags;
        self.capture_ts_us = meta.capture_ts_us;
        self.first_rx_ts_us = rx_ts_us;
        self.fec_sym_len = 0;
        self.data_received = 0;
        self.total_received = 0;
        self.present_bits = [0; 3];
        self.present_bools[..total].fill(false);
        self.slice_end_sym = [u8::MAX; MAX_SLICES_PER_FRAME];
        self.slice_emitted_mask = 0;
    }

    #[inline]
    fn is_symbol_present(&self, idx: usize) -> bool {
        (self.present_bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    fn mark_symbol_present(&mut self, idx: usize) {
        self.present_bits[idx >> 6] |= 1u64 << (idx & 63);
        self.present_bools[idx] = true;
    }

    #[inline]
    fn write_symbol_payload(&mut self, sym_idx: usize, payload: &[u8], stride: usize) {
        let len = payload.len();
        let sym_off = sym_idx * stride;
        self.data[sym_off..sym_off + len].copy_from_slice(payload);
        self.sym_lens[sym_idx] = len as u16;

        if len < self.fec_sym_len {
            self.data[sym_off + len..sym_off + self.fec_sym_len].fill(0);
        } else if len > self.fec_sym_len {
            let old_len = self.fec_sym_len;
            if self.total_received > 0 {
                for (word_idx, &word_val) in self.present_bits.iter().enumerate() {
                    let mut w = word_val;
                    while w != 0 {
                        let bit = w.trailing_zeros() as usize;
                        let prev = (word_idx << 6) + bit;
                        let prev_off = prev * stride;
                        self.data[prev_off + old_len..prev_off + len].fill(0);
                        w &= w - 1;
                    }
                }
            }
            self.fec_sym_len = len;
        }
    }

    /// Checks whether slice `s` has known start/end bounds and every symbol in its
    /// range is present, returning its span if not yet emitted.
    #[inline]
    fn try_emit_slice(&mut self, slot_idx: usize, s: usize) -> Option<SliceSpan> {
        if s >= MAX_SLICES_PER_FRAME || (self.slice_emitted_mask & (1u16 << s)) != 0 {
            return None;
        }
        let end = self.slice_end_sym[s];
        if end == u8::MAX || end >= self.data_k {
            return None;
        }
        let start = if s == 0 {
            0u8
        } else {
            let prev_end = self.slice_end_sym[s - 1];
            if prev_end == u8::MAX || prev_end >= end {
                return None;
            }
            prev_end + 1
        };
        if !range_all_present(&self.present_bits, start as usize, end as usize) {
            return None;
        }
        self.slice_emitted_mask |= 1u16 << s;
        let byte_len: usize = self.sym_lens[(start as usize)..=(end as usize)]
            .iter()
            .map(|&l| l as usize)
            .sum();
        Some(SliceSpan {
            frame_id: self.frame_id,
            slot_idx,
            slice_id: s as u8,
            sym_start: start,
            sym_end: end,
            byte_len,
        })
    }
}

/// Checks in O(1) whether all bits in `start..=end` are set in `bits`.
#[inline]
fn range_all_present(bits: &[u64; 3], start: usize, end: usize) -> bool {
    debug_assert!(start <= end && end < MAX_TOTAL_SYMBOLS);
    let mut idx = start;
    while idx <= end {
        let word = idx >> 6;
        let bit_start = idx & 63;
        let word_end = ((word + 1) << 6) - 1;
        let seg_end = if end < word_end { end } else { word_end };
        let count = (seg_end - idx + 1) as u32;
        let mask = if count == 64 {
            u64::MAX
        } else {
            ((1u64 << count) - 1) << bit_start
        };
        if (bits[word] & mask) != mask {
            return false;
        }
        idx = seg_end + 1;
    }
    true
}

/// Rounds `n` up to a 64-byte boundary for SIMD/cache-line alignment.
#[inline]
const fn align_up_64(n: usize) -> usize {
    (n + 63) & !63
}

/// Pre-allocated fixed-slot ring reassembler with 0-RTT Cauchy RS FEC recovery
/// and sub-frame slice incremental emission.
#[derive(Debug, Clone)]
pub struct FrameRingReassembler {
    config: ReassemblerConfig,
    slot_mask: usize,
    stride: usize,
    slots: Vec<FrameSlot>,
    fec: FecDecoder,
    latest_frame_id: Option<u32>,
    evicted: Box<[u32]>,
    evicted_count: usize,
    stats: ReassemblerStats,
}

impl FrameRingReassembler {
    /// Allocates the ring buffer slots and FEC decoder workspace up front.
    pub fn new(config: ReassemblerConfig) -> Result<Self, ReassemblerError> {
        if !config.slot_count.is_power_of_two() || config.slot_count < 2 || config.slot_count > 1024
        {
            return Err(ReassemblerError::InvalidSlotCount(config.slot_count));
        }
        if config.max_symbol_bytes == 0 || config.max_symbol_bytes > u16::MAX as usize {
            return Err(ReassemblerError::InvalidMaxSymbolBytes(
                config.max_symbol_bytes,
            ));
        }
        if config.max_data_k == 0 || config.max_data_k > MAX_DATA_K {
            return Err(ReassemblerError::Fec(FecError::InvalidDataK(
                config.max_data_k,
            )));
        }
        if config.max_parity_m > MAX_PARITY_M {
            return Err(ReassemblerError::Fec(FecError::InvalidParityM(
                config.max_parity_m,
            )));
        }

        let stride = align_up_64(config.max_symbol_bytes);
        let max_symbols = config.max_data_k + config.max_parity_m;
        let fec = FecDecoder::new(config.max_data_k, config.max_parity_m, stride)?;
        let mut slots = Vec::with_capacity(config.slot_count);
        for _ in 0..config.slot_count {
            slots.push(FrameSlot::new(max_symbols, stride));
        }

        Ok(Self {
            config,
            slot_mask: config.slot_count - 1,
            stride,
            slots,
            fec,
            latest_frame_id: None,
            evicted: vec![0; config.slot_count].into_boxed_slice(),
            evicted_count: 0,
            stats: ReassemblerStats::default(),
        })
    }

    /// Returns the configuration used to build this reassembler.
    #[inline]
    pub const fn config(&self) -> ReassemblerConfig {
        self.config
    }

    /// Returns cumulative telemetry statistics.
    #[inline]
    pub const fn stats(&self) -> &ReassemblerStats {
        &self.stats
    }

    /// Returns the highest 24-bit `frame_id` observed so far, if any.
    #[inline]
    pub const fn latest_frame_id(&self) -> Option<u32> {
        self.latest_frame_id
    }

    /// Returns the live frame in a slot, if any. The receiver uses this
    /// before ingestion to distinguish a new block from a continuation.
    #[inline]
    pub fn slot_frame_id(&self, idx: usize) -> Option<u32> {
        let slot = self.slots.get(idx)?;
        slot.in_use.then_some(slot.frame_id)
    }

    /// Pop an incomplete block retired by the latest window advance, newest
    /// first. One jump can retire several blocks. Drain before the next advance.
    #[inline]
    pub fn take_last_evicted_incomplete(&mut self) -> Option<u32> {
        self.evicted_count = self.evicted_count.checked_sub(1)?;
        Some(self.evicted[self.evicted_count])
    }

    /// Retire the outgoing part of the old window, even when the new packet
    /// skips slots. No two live IDs can map to one slot. Never compare a
    /// current ID against an occupant from a previous serial-number epoch.
    fn advance_window(&mut self, latest: u32, step: usize) {
        let count = step.min(self.slots.len());
        self.evicted_count = 0;
        for offset in 1..=count {
            let idx = (latest as usize + offset) & self.slot_mask;
            let slot = &mut self.slots[idx];
            if slot.in_use && !slot.completed {
                self.stats.frames_evicted_incomplete += 1;
                self.evicted[self.evicted_count] = slot.frame_id;
                self.evicted_count += 1;
            }
            slot.in_use = false;
        }
    }

    /// Resets all ring slots and counters without reallocating buffers.
    pub fn reset(&mut self) {
        for slot in &mut self.slots {
            slot.in_use = false;
            slot.completed = false;
            slot.present_bits = [0; 3];
            slot.data_received = 0;
            slot.total_received = 0;
        }
        self.latest_frame_id = None;
        self.evicted_count = 0;
        self.stats = ReassemblerStats::default();
    }

    /// Validates packet metadata and payload bounds before touching slot state.
    #[inline]
    fn validate_packet(
        &self,
        meta: PacketMeta,
        payload_len: usize,
    ) -> Result<(), ReassemblerError> {
        let data_k = meta.data_k as usize;
        let parity_m = meta.parity_m as usize;
        if data_k == 0 || data_k > self.config.max_data_k || parity_m > self.config.max_parity_m {
            return Err(ReassemblerError::InvalidPacketGeometry {
                data_k: meta.data_k,
                parity_m: meta.parity_m,
            });
        }
        if (meta.sym_idx as usize) >= data_k + parity_m {
            return Err(ReassemblerError::SymbolIndexOutOfBounds {
                sym_idx: meta.sym_idx,
                data_k: meta.data_k,
                parity_m: meta.parity_m,
            });
        }
        if (meta.slice_id as usize) >= MAX_SLICES_PER_FRAME {
            return Err(ReassemblerError::SliceIdOutOfBounds(meta.slice_id));
        }
        if payload_len > self.config.max_symbol_bytes {
            return Err(ReassemblerError::PayloadTooLarge {
                actual: payload_len,
                max: self.config.max_symbol_bytes,
            });
        }
        Ok(())
    }

    /// Completes a frame once at least `K` total symbols have arrived, running 0-RTT FEC if needed.
    #[inline]
    fn complete_slot(
        &mut self,
        slot_idx: usize,
        frame_id: u32,
        meta: PacketMeta,
        rx_ts_us: u64,
    ) -> Result<CompletedFrame, ReassemblerError> {
        let data_k = meta.data_k as usize;
        let parity_m = meta.parity_m as usize;
        let slot = &mut self.slots[slot_idx];

        let recovered = if slot.data_received as usize == data_k {
            self.stats.frames_clean += 1;
            0
        } else {
            let r = self.fec.recover_missing_contiguous(
                &mut slot.data,
                data_k,
                parity_m,
                slot.fec_sym_len,
                self.stride,
                &mut slot.present_bools,
            )?;
            for j in 0..data_k {
                if !slot.is_symbol_present(j) {
                    slot.present_bits[j >> 6] |= 1u64 << (j & 63);
                    slot.sym_lens[j] = slot.fec_sym_len as u16;
                }
            }
            slot.data_received = data_k as u16;
            self.stats.frames_fec_recovered += 1;
            self.stats.symbols_fec_recovered += r as u64;
            r
        };

        slot.completed = true;
        slot.slice_emitted_mask = u16::MAX;
        let total_bytes: usize = slot.sym_lens[..data_k].iter().map(|&l| l as usize).sum();

        Ok(CompletedFrame {
            frame_id,
            slot_idx,
            data_k: meta.data_k,
            parity_m: meta.parity_m,
            recovered_symbols: recovered,
            total_bytes,
            fec_symbol_len: slot.fec_sym_len,
            flags: slot.flags,
            capture_ts_us: slot.capture_ts_us,
            first_rx_ts_us: slot.first_rx_ts_us,
            complete_rx_ts_us: rx_ts_us,
        })
    }

    /// Ingests a single packet into the ring buffer with **zero heap allocations**.
    ///
    /// - Suppresses duplicates in O(1).
    /// - Rejects out-of-window stale frames using 24-bit wrap-aware comparisons.
    /// - Emits [`IngestEvent::SliceReady`] as soon as any slice's symbols arrive intact.
    /// - Emits [`IngestEvent::FrameReady`] immediately when all `K` source symbols arrive
    ///   OR when `K` total (source + parity) symbols arrive and 0-RTT FEC recovers missing data.
    pub fn ingest_packet(
        &mut self,
        meta: PacketMeta,
        payload: &[u8],
        rx_ts_us: u64,
    ) -> Result<IngestEvent, ReassemblerError> {
        self.validate_packet(meta, payload.len())?;
        self.stats.packets_ingested += 1;

        let data_k = meta.data_k as usize;
        let sym_idx = meta.sym_idx as usize;
        let frame_id = meta.frame_id_u24();
        let window_i32 = i32::try_from(self.config.slot_count).unwrap_or(1024);

        if let Some(latest) = self.latest_frame_id {
            let delta = frame_id_diff(frame_id, latest);
            if delta <= -window_i32 {
                self.stats.stale_ignored += 1;
                return Ok(IngestEvent::IgnoredStale);
            }
            if delta > 0 {
                self.advance_window(latest, delta as usize);
                self.latest_frame_id = Some(frame_id);
            }
        } else {
            self.latest_frame_id = Some(frame_id);
        }

        let slot_idx = (frame_id as usize) & self.slot_mask;
        let slot = &mut self.slots[slot_idx];

        if slot.in_use {
            debug_assert_eq!(slot.frame_id, frame_id);
            if slot.completed {
                self.stats.duplicates_suppressed += 1;
                return Ok(IngestEvent::Duplicate);
            }
            if slot.data_k != meta.data_k || slot.parity_m != meta.parity_m {
                return Err(ReassemblerError::GeometryConflict {
                    frame_id,
                    expected_k: slot.data_k,
                    expected_m: slot.parity_m,
                    actual_k: meta.data_k,
                    actual_m: meta.parity_m,
                });
            }
        } else {
            slot.reset_for_frame(meta, rx_ts_us);
        }

        if slot.is_symbol_present(sym_idx) {
            self.stats.duplicates_suppressed += 1;
            return Ok(IngestEvent::Duplicate);
        }

        slot.write_symbol_payload(sym_idx, payload, self.stride);
        slot.mark_symbol_present(sym_idx);
        slot.total_received += 1;
        slot.flags |= meta.flags;

        let is_data = sym_idx < data_k;
        if is_data {
            slot.data_received += 1;
            let s = meta.slice_id as usize;
            let is_slice_end = (meta.flags & FLAG_END_OF_SLICE) != 0
                || ((meta.flags & FLAG_END_OF_FRAME) != 0 && sym_idx + 1 == data_k);
            if is_slice_end {
                slot.slice_end_sym[s] = meta.sym_idx;
            }
        }

        if slot.total_received as usize >= data_k {
            let completed = self.complete_slot(slot_idx, frame_id, meta, rx_ts_us)?;
            return Ok(IngestEvent::FrameReady(completed));
        }

        if is_data {
            let s = meta.slice_id as usize;
            if let Some(span) = slot.try_emit_slice(slot_idx, s) {
                self.stats.slices_emitted_early += 1;
                return Ok(IngestEvent::SliceReady(span));
            }
            if (meta.flags & FLAG_END_OF_SLICE) != 0
                && s + 1 < MAX_SLICES_PER_FRAME
                && let Some(span) = slot.try_emit_slice(slot_idx, s + 1)
            {
                self.stats.slices_emitted_early += 1;
                return Ok(IngestEvent::SliceReady(span));
            }
        }

        Ok(IngestEvent::Buffered {
            slot_idx,
            data_received: slot.data_received,
            total_received: slot.total_received,
            data_k: meta.data_k,
        })
    }

    /// Polls any additional completed slices in `slot_idx` that were unblocked simultaneously
    /// by an out-of-order `FLAG_END_OF_SLICE` boundary packet.
    pub fn poll_ready_slice(&mut self, slot_idx: usize) -> Option<SliceSpan> {
        let slot = self.slots.get_mut(slot_idx)?;
        if !slot.in_use || slot.completed {
            return None;
        }
        for s in 0..MAX_SLICES_PER_FRAME {
            if let Some(span) = slot.try_emit_slice(slot_idx, s) {
                self.stats.slices_emitted_early += 1;
                return Some(span);
            }
        }
        None
    }

    /// Zero-copy slice view of symbol `sym_idx` inside ring slot `slot_idx`.
    #[inline]
    pub fn symbol_slice(&self, slot_idx: usize, sym_idx: usize) -> Option<&[u8]> {
        let slot = self.slots.get(slot_idx)?;
        if !slot.in_use
            || sym_idx >= (slot.data_k as usize + slot.parity_m as usize)
            || !slot.is_symbol_present(sym_idx)
        {
            return None;
        }
        let off = sym_idx * self.stride;
        let len = slot.sym_lens[sym_idx] as usize;
        Some(&slot.data[off..off + len])
    }

    /// Copies a completed frame's contiguous source payload (`0..data_k`) into `out`,
    /// returning the number of bytes written (or `None` if `out` is too small or slot incomplete).
    pub fn copy_frame_into(&self, slot_idx: usize, out: &mut [u8]) -> Option<usize> {
        let slot = self.slots.get(slot_idx)?;
        if !slot.in_use || !slot.completed {
            return None;
        }
        let k = slot.data_k as usize;
        let mut cursor = 0usize;
        for j in 0..k {
            let len = slot.sym_lens[j] as usize;
            if cursor + len > out.len() {
                return None;
            }
            let off = j * self.stride;
            out[cursor..cursor + len].copy_from_slice(&slot.data[off..off + len]);
            cursor += len;
        }
        Some(cursor)
    }

    /// Copies a completed slice's contiguous payload (`sym_start..=sym_end`) into `out`,
    /// returning the number of bytes written.
    pub fn copy_slice_into(&self, span: SliceSpan, out: &mut [u8]) -> Option<usize> {
        let slot = self.slots.get(span.slot_idx)?;
        if !slot.in_use || slot.frame_id != span.frame_id {
            return None;
        }
        let mut cursor = 0usize;
        for j in (span.sym_start as usize)..=(span.sym_end as usize) {
            if !slot.is_symbol_present(j) {
                return None;
            }
            let len = slot.sym_lens[j] as usize;
            if cursor + len > out.len() {
                return None;
            }
            let off = j * self.stride;
            out[cursor..cursor + len].copy_from_slice(&slot.data[off..off + len]);
            cursor += len;
        }
        Some(cursor)
    }
}
