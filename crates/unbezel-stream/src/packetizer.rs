//! RFC §5 USP v1 packetization, Cauchy RS FEC symbol framing, and hybrid desktop
//! (`BlitOp` + `DamageTile`) payload codecs.

use std::thread;
use std::time::{Duration, Instant};

use unbezel_stream_core::{CompletedFrame, FecEncoder, FrameRingReassembler};
use unbezel_stream_hybrid::{
    FrameUpdate, codec::DamageTileHeader as HybridDamageTileHeader, compositor::Compositor,
    scroll::BlitOp as HybridBlitOp,
};
use unbezel_stream_proto::{
    BLIT_OP_LEN, BlitOp as ProtoBlitOp, BlitOpIter, CodecMode, DAMAGE_TILE_HEADER_LEN,
    FEC_SYMBOL_PREFIX_LEN, HEADER_LEN, MEDIA_OVERHEAD_LEN, PacketFlags, PacketHeader, PacketType,
    decode_damage_tile_header, decode_fec_symbol_len, encode_blit_op_into,
    encode_fec_symbol_len_into,
};
use unbezel_stream_transport::{MediaDatagramTransport, PacketBuf, TransportError};

use crate::error::{StreamError, StreamResult};

/// Maximum time we will wait on transient local TX queue/pool pressure before failing.
const TX_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(200);

/// Aligns a symbol stride up to 64 bytes for cache-line and SIMD efficiency.
#[inline]
const fn align_up_64(n: usize) -> usize {
    (n + 63) & !63
}

/// Summary of packets emitted for a single frame block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketizeSummary {
    /// Number of source data packets transmitted (`K`).
    pub data_k: u8,
    /// Number of Cauchy RS parity packets transmitted (`M`).
    pub parity_m: u8,
    /// Total plaintext payload bytes across all transmitted packets.
    pub payload_bytes: usize,
    /// Total encrypted wire bytes across all transmitted packets (`payload + 32B` each).
    pub wire_bytes: usize,
}

/// Pre-allocated RFC §5 USP v1 packetizer + Cauchy RS GF(2^8) FEC encoder.
#[derive(Debug)]
pub struct FramePacketizer {
    max_data_k: usize,
    max_parity_m: usize,
    max_symbol_bytes: usize,
    stride: usize,
    fec: FecEncoder,
    /// Contiguous `(max_data_k + max_parity_m) * stride` FEC symbol scratch buffer.
    fec_buf: Vec<u8>,
    /// Per-source-symbol metadata: `(slice_id, valid_wire_len, end_of_slice)`.
    sym_meta: Vec<(u8, usize, bool)>,
}

impl FramePacketizer {
    /// Allocates the Cauchy RS encoder and symbol scratch memory once up front.
    pub fn new(
        max_data_k: usize,
        max_parity_m: usize,
        max_symbol_bytes: usize,
    ) -> StreamResult<Self> {
        let stride = align_up_64(max_symbol_bytes.max(64));
        let fec = FecEncoder::new(max_data_k, max_parity_m)?;
        let total_syms = max_data_k + max_parity_m;
        Ok(Self {
            max_data_k,
            max_parity_m,
            max_symbol_bytes,
            stride,
            fec,
            fec_buf: vec![0u8; total_syms * stride],
            sym_meta: Vec::with_capacity(max_data_k),
        })
    }

    /// Returns the maximum source symbol data bytes (excluding the 2B FEC length prefix)
    /// that fit in one transport datagram.
    #[inline]
    pub fn max_symbol_chunk_bytes(&self, transport: &dyn MediaDatagramTransport) -> usize {
        let mtu_payload = transport
            .max_datagram_payload()
            .min(self.max_symbol_bytes)
            .max(64);
        mtu_payload.saturating_sub(FEC_SYMBOL_PREFIX_LEN)
    }

    /// Returns the maximum plaintext payload bytes that fit inside a single USP FEC block
    /// given `transport`'s current MTU.
    pub fn max_frame_payload_bytes(&self, transport: &dyn MediaDatagramTransport) -> usize {
        let max_chunk = self.max_symbol_chunk_bytes(transport);
        self.max_data_k.saturating_mul(max_chunk)
    }

    /// Packetizes a single block slice with explicit `wire_slice_id` and `is_end_of_slice` control,
    /// supporting oversized multi-block Annex-B video IDR splitting across consecutive FEC blocks.
    #[allow(clippy::too_many_arguments)]
    pub fn packetize_and_send_block(
        &mut self,
        transport: &dyn MediaDatagramTransport,
        stream_id: u8,
        packet_type: PacketType,
        codec_mode: CodecMode,
        base_flags: PacketFlags,
        frame_id: u32,
        capture_ts_us: u32,
        seq_counter: &mut u16,
        wire_slice_id: u8,
        is_end_of_slice: bool,
        payload: &[u8],
        requested_parity_m: u8,
    ) -> StreamResult<PacketizeSummary> {
        self.packetize_and_send_block_observing(
            transport,
            stream_id,
            packet_type,
            codec_mode,
            base_flags,
            frame_id,
            capture_ts_us,
            seq_counter,
            wire_slice_id,
            is_end_of_slice,
            payload,
            requested_parity_m,
            |_, _| {},
        )
    }

    /// Same as [`Self::packetize_and_send_block`], invoking `on_source_symbol` with the exact
    /// wire [`PacketHeader`] and plaintext symbol payload of every transmitted source symbol
    /// (`0..data_k`) immediately after enqueueing it on `transport` (zero heap allocations).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn packetize_and_send_block_observing(
        &mut self,
        transport: &dyn MediaDatagramTransport,
        stream_id: u8,
        packet_type: PacketType,
        codec_mode: CodecMode,
        base_flags: PacketFlags,
        frame_id: u32,
        capture_ts_us: u32,
        seq_counter: &mut u16,
        wire_slice_id: u8,
        is_end_of_slice: bool,
        payload: &[u8],
        requested_parity_m: u8,
        mut on_source_symbol: impl FnMut(&PacketHeader, &[u8]),
    ) -> StreamResult<PacketizeSummary> {
        if payload.is_empty() {
            return Ok(PacketizeSummary::default());
        }

        let mtu_payload = transport
            .max_datagram_payload()
            .min(self.max_symbol_bytes)
            .max(64);
        let parity_m = usize::from(requested_parity_m).min(self.max_parity_m);
        let is_jumbo = transport.active_mtu() > 1500;
        let jumbo_flag = if is_jumbo {
            PacketFlags::JUMBO_MTU
        } else {
            PacketFlags::EMPTY
        };
        let clamped_slice_id = wire_slice_id.min(15);

        // Fast uncoded RFC §5 §2 path: single chunk fits in 1 packet with M == 0 -> zero 2B prefix!
        if parity_m == 0 && payload.len() <= mtu_payload {
            let seq = next_seq(seq_counter);
            let mut flags = base_flags | jumbo_flag;
            if is_end_of_slice {
                flags |= PacketFlags::END_OF_SLICE;
            }
            let hdr = PacketHeader::new(
                packet_type,
                flags,
                stream_id,
                0,
                clamped_slice_id,
                codec_mode,
                seq,
                frame_id,
                0,
                1,
                0,
                capture_ts_us,
            );
            send_usp_packet(transport, &hdr, payload)?;
            on_source_symbol(&hdr, payload);
            return Ok(PacketizeSummary {
                data_k: 1,
                parity_m: 0,
                payload_bytes: payload.len(),
                wire_bytes: payload.len() + MEDIA_OVERHEAD_LEN,
            });
        }

        let max_chunk = mtu_payload.saturating_sub(FEC_SYMBOL_PREFIX_LEN);
        if max_chunk == 0 {
            return Err(StreamError::InvalidConfig(
                "transport MTU too small for FEC framing",
            ));
        }

        let (data_k, fec_sym_len) = self.stage_single_block_symbols(
            payload,
            clamped_slice_id,
            is_end_of_slice,
            max_chunk,
            parity_m,
        )?;
        if data_k == 0 {
            return Ok(PacketizeSummary::default());
        }

        self.transmit_staged_symbols(
            transport,
            stream_id,
            packet_type,
            codec_mode,
            base_flags | jumbo_flag,
            frame_id,
            capture_ts_us,
            seq_counter,
            data_k,
            parity_m,
            fec_sym_len,
            clamped_slice_id,
            is_end_of_slice,
            on_source_symbol,
        )
    }

    /// Packetizes one or more sub-frame `slices` into a single frame-wide USP v1 FEC block,
    /// generates `parity_m` Cauchy RS parity symbols if `parity_m > 0`, and transmits all
    /// packets through `transport`.
    #[allow(clippy::too_many_arguments)]
    pub fn packetize_and_send(
        &mut self,
        transport: &dyn MediaDatagramTransport,
        stream_id: u8,
        packet_type: PacketType,
        codec_mode: CodecMode,
        base_flags: PacketFlags,
        frame_id: u32,
        capture_ts_us: u32,
        seq_counter: &mut u16,
        slices: &[&[u8]],
        requested_parity_m: u8,
    ) -> StreamResult<PacketizeSummary> {
        self.packetize_and_send_observing(
            transport,
            stream_id,
            packet_type,
            codec_mode,
            base_flags,
            frame_id,
            capture_ts_us,
            seq_counter,
            slices,
            requested_parity_m,
            |_, _| {},
        )
    }

    /// Same as [`Self::packetize_and_send`], invoking `on_source_symbol` with each transmitted
    /// plaintext source symbol (`0..data_k`) for zero-allocation plaintext retransmit caching.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn packetize_and_send_observing(
        &mut self,
        transport: &dyn MediaDatagramTransport,
        stream_id: u8,
        packet_type: PacketType,
        codec_mode: CodecMode,
        base_flags: PacketFlags,
        frame_id: u32,
        capture_ts_us: u32,
        seq_counter: &mut u16,
        slices: &[&[u8]],
        requested_parity_m: u8,
        on_source_symbol: impl FnMut(&PacketHeader, &[u8]),
    ) -> StreamResult<PacketizeSummary> {
        // Empty encoder outputs have no wire symbol. Decide framing from
        // the slices actually transmitted, just as the receiver does.
        let mut nonempty = slices.iter().copied().filter(|s| !s.is_empty());
        let Some(first) = nonempty.next() else {
            return Ok(PacketizeSummary::default());
        };
        if nonempty.next().is_none() {
            return self.packetize_and_send_block_observing(
                transport,
                stream_id,
                packet_type,
                codec_mode,
                base_flags,
                frame_id,
                capture_ts_us,
                seq_counter,
                0,
                true,
                first,
                requested_parity_m,
                on_source_symbol,
            );
        }

        let mtu_payload = transport
            .max_datagram_payload()
            .min(self.max_symbol_bytes)
            .max(64);
        let parity_m = usize::from(requested_parity_m).min(self.max_parity_m);
        let is_jumbo = transport.active_mtu() > 1500;
        let jumbo_flag = if is_jumbo {
            PacketFlags::JUMBO_MTU
        } else {
            PacketFlags::EMPTY
        };

        let max_chunk = mtu_payload.saturating_sub(FEC_SYMBOL_PREFIX_LEN);
        if max_chunk == 0 {
            return Err(StreamError::InvalidConfig(
                "transport MTU too small for FEC framing",
            ));
        }

        let (data_k, fec_sym_len) = self.stage_fec_symbols(slices, max_chunk, parity_m)?;
        if data_k == 0 {
            return Ok(PacketizeSummary::default());
        }

        let first_slice_id = self.sym_meta.first().map_or(0, |m| m.0);
        self.transmit_staged_symbols(
            transport,
            stream_id,
            packet_type,
            codec_mode,
            base_flags | jumbo_flag,
            frame_id,
            capture_ts_us,
            seq_counter,
            data_k,
            parity_m,
            fec_sym_len,
            first_slice_id,
            true,
            on_source_symbol,
        )
    }

    fn stage_single_block_symbols(
        &mut self,
        payload: &[u8],
        slice_id: u8,
        is_end_of_slice: bool,
        max_chunk: usize,
        parity_m: usize,
    ) -> StreamResult<(usize, usize)> {
        self.sym_meta.clear();
        let chunk_count = payload.len().div_ceil(max_chunk);
        if chunk_count > self.max_data_k {
            return Err(StreamError::FrameTooLarge {
                bytes: payload.len(),
                max_bytes: self.max_data_k * max_chunk,
            });
        }

        let mut max_wire_sym_len = FEC_SYMBOL_PREFIX_LEN;
        let mut offset = 0usize;
        for c in 0..chunk_count {
            let end = (offset + max_chunk).min(payload.len());
            let chunk = &payload[offset..end];
            let wire_len = FEC_SYMBOL_PREFIX_LEN + chunk.len();
            let sym_off = c * self.stride;
            encode_fec_symbol_len_into(chunk.len() as u16, &mut self.fec_buf[sym_off..])?;
            self.fec_buf[sym_off + FEC_SYMBOL_PREFIX_LEN..sym_off + wire_len]
                .copy_from_slice(chunk);
            max_wire_sym_len = max_wire_sym_len.max(wire_len);
            self.sym_meta
                .push((slice_id, wire_len, is_end_of_slice && c + 1 == chunk_count));
            offset = end;
        }

        if chunk_count > 0 && parity_m > 0 {
            for (idx, &(_, wire_len, _)) in self.sym_meta.iter().enumerate() {
                if wire_len < max_wire_sym_len {
                    let sym_off = idx * self.stride;
                    self.fec_buf[sym_off + wire_len..sym_off + max_wire_sym_len].fill(0);
                }
            }
            let (data_buf, parity_buf) = self.fec_buf.split_at_mut(chunk_count * self.stride);
            self.fec.encode_parity_contiguous(
                data_buf,
                parity_buf,
                chunk_count,
                parity_m,
                max_wire_sym_len,
                self.stride,
            )?;
        }
        Ok((chunk_count, max_wire_sym_len))
    }

    fn stage_fec_symbols(
        &mut self,
        slices: &[&[u8]],
        max_chunk: usize,
        parity_m: usize,
    ) -> StreamResult<(usize, usize)> {
        let total_payload_bytes: usize = slices.iter().map(|s| s.len()).sum();
        self.sym_meta.clear();
        let mut sym_idx = 0usize;
        let mut max_wire_sym_len = FEC_SYMBOL_PREFIX_LEN;

        for (s_idx, &slice_data) in slices.iter().filter(|s| !s.is_empty()).enumerate() {
            let slice_id = (s_idx.min(15)) as u8;
            let chunk_count = slice_data.len().div_ceil(max_chunk);
            if sym_idx + chunk_count > self.max_data_k {
                return Err(StreamError::FrameTooLarge {
                    bytes: total_payload_bytes,
                    max_bytes: self.max_data_k * max_chunk,
                });
            }

            let mut offset = 0usize;
            for c in 0..chunk_count {
                let end = (offset + max_chunk).min(slice_data.len());
                let chunk = &slice_data[offset..end];
                let wire_len = FEC_SYMBOL_PREFIX_LEN + chunk.len();
                let sym_off = sym_idx * self.stride;
                encode_fec_symbol_len_into(chunk.len() as u16, &mut self.fec_buf[sym_off..])?;
                self.fec_buf[sym_off + FEC_SYMBOL_PREFIX_LEN..sym_off + wire_len]
                    .copy_from_slice(chunk);
                max_wire_sym_len = max_wire_sym_len.max(wire_len);
                self.sym_meta
                    .push((slice_id, wire_len, c + 1 == chunk_count));
                sym_idx += 1;
                offset = end;
            }
        }

        let data_k = sym_idx;
        if data_k > 0 && parity_m > 0 {
            for (idx, &(_, wire_len, _)) in self.sym_meta.iter().enumerate() {
                if wire_len < max_wire_sym_len {
                    let sym_off = idx * self.stride;
                    self.fec_buf[sym_off + wire_len..sym_off + max_wire_sym_len].fill(0);
                }
            }
            let (data_buf, parity_buf) = self.fec_buf.split_at_mut(data_k * self.stride);
            self.fec.encode_parity_contiguous(
                data_buf,
                parity_buf,
                data_k,
                parity_m,
                max_wire_sym_len,
                self.stride,
            )?;
        }
        Ok((data_k, max_wire_sym_len))
    }

    #[allow(clippy::too_many_arguments)]
    fn transmit_staged_symbols(
        &self,
        transport: &dyn MediaDatagramTransport,
        stream_id: u8,
        packet_type: PacketType,
        codec_mode: CodecMode,
        flags_with_jumbo: PacketFlags,
        frame_id: u32,
        capture_ts_us: u32,
        seq_counter: &mut u16,
        data_k: usize,
        parity_m: usize,
        fec_sym_len: usize,
        parity_slice_id: u8,
        parity_end_of_slice: bool,
        mut on_source_symbol: impl FnMut(&PacketHeader, &[u8]),
    ) -> StreamResult<PacketizeSummary> {
        let k_u8 = data_k as u8;
        let m_u8 = parity_m as u8;
        let has_eof = flags_with_jumbo.contains(PacketFlags::END_OF_FRAME);
        let common_flags = flags_with_jumbo
            .without(PacketFlags::END_OF_FRAME)
            .without(PacketFlags::END_OF_SLICE);

        let mut payload_bytes = 0usize;
        let mut wire_bytes = 0usize;

        for (idx, &(slice_id, wire_len, is_slice_end)) in self.sym_meta.iter().enumerate() {
            let mut flags = common_flags;
            if is_slice_end {
                flags |= PacketFlags::END_OF_SLICE;
            }
            if has_eof && idx + 1 == data_k {
                flags |= PacketFlags::END_OF_FRAME;
            }
            let hdr = PacketHeader::new(
                packet_type,
                flags,
                stream_id,
                0,
                slice_id,
                codec_mode,
                next_seq(seq_counter),
                frame_id,
                idx as u8,
                k_u8,
                m_u8,
                capture_ts_us,
            );
            let sym_off = idx * self.stride;
            let sym_payload = &self.fec_buf[sym_off..sym_off + wire_len];
            send_usp_packet(transport, &hdr, sym_payload)?;
            on_source_symbol(&hdr, sym_payload);
            payload_bytes += wire_len;
            wire_bytes += wire_len + MEDIA_OVERHEAD_LEN;
        }

        for p in 0..parity_m {
            let idx = data_k + p;
            let mut flags = common_flags;
            if parity_end_of_slice {
                flags |= PacketFlags::END_OF_SLICE;
            }
            if has_eof {
                flags |= PacketFlags::END_OF_FRAME;
            }
            let hdr = PacketHeader::new(
                PacketType::FecParity,
                flags,
                stream_id,
                0,
                parity_slice_id,
                codec_mode,
                next_seq(seq_counter),
                frame_id,
                idx as u8,
                k_u8,
                m_u8,
                capture_ts_us,
            );
            let sym_off = idx * self.stride;
            send_usp_packet(
                transport,
                &hdr,
                &self.fec_buf[sym_off..sym_off + fec_sym_len],
            )?;
            payload_bytes += fec_sym_len;
            wire_bytes += fec_sym_len + MEDIA_OVERHEAD_LEN;
        }

        Ok(PacketizeSummary {
            data_k: k_u8,
            parity_m: m_u8,
            payload_bytes,
            wire_bytes,
        })
    }
}

/// Reconstructs the exact original frame payload from a completed [`FrameRingReassembler`] slot,
/// transparently stripping RFC §5 §3 2-byte `valid_len` prefixes when `data_k > 1 || parity_m > 0`.
pub fn reconstruct_frame_payload(
    reassembler: &FrameRingReassembler,
    completed: CompletedFrame,
    out: &mut Vec<u8>,
) -> StreamResult<()> {
    out.clear();

    // Fast uncoded RFC §5 §2 path.
    if completed.data_k == 1 && completed.parity_m == 0 {
        let sym =
            reassembler
                .symbol_slice(completed.slot_idx, 0)
                .ok_or(StreamError::CorruptPayload(
                    "missing symbol 0 in completed slot",
                ))?;
        out.extend_from_slice(sym);
        return Ok(());
    }

    // RFC §5 §3 FEC-framed symbols: strip exact `valid_len` prefix from every source symbol.
    for j in 0..usize::from(completed.data_k) {
        let sym =
            reassembler
                .symbol_slice(completed.slot_idx, j)
                .ok_or(StreamError::CorruptPayload(
                    "missing source symbol in completed slot",
                ))?;
        let valid_len = usize::from(decode_fec_symbol_len(sym)?);
        let end = FEC_SYMBOL_PREFIX_LEN + valid_len;
        if end > sym.len() {
            return Err(StreamError::CorruptPayload(
                "FEC symbol valid_len exceeds received symbol bytes",
            ));
        }
        out.extend_from_slice(&sym[FEC_SYMBOL_PREFIX_LEN..end]);
    }
    Ok(())
}

/// Encodes a slice of hybrid `BlitOp`s into exact RFC §4.3 packed 16-byte wire records.
pub fn encode_hybrid_blits(blits: &[HybridBlitOp], out: &mut Vec<u8>) -> StreamResult<usize> {
    out.clear();
    let total = blits.len().saturating_mul(BLIT_OP_LEN);
    out.resize(total, 0);
    for (idx, op) in blits.iter().enumerate() {
        let proto = ProtoBlitOp::from(*op);
        let off = idx * BLIT_OP_LEN;
        encode_blit_op_into(&proto, &mut out[off..off + BLIT_OP_LEN])?;
    }
    Ok(total)
}

/// Decodes exact RFC §4.3 packed 16-byte `BlitOp` records and applies them to `compositor`.
///
/// Pre-validates every `BlitOp`'s source and destination bounds against `compositor` before
/// mutating a single pixel so an out-of-bounds record (e.g. after a dropped resolution-change
/// announcement) leaves the clean framebuffer completely untouched.
pub fn decode_and_apply_hybrid_blits(
    payload: &[u8],
    compositor: &mut Compositor,
) -> StreamResult<usize> {
    let fb_w = compositor.width();
    let fb_h = compositor.height();
    for proto_op in BlitOpIter::new(payload)? {
        let op = HybridBlitOp::from(proto_op);
        let w = u32::from(op.width);
        let h = u32::from(op.height);
        if w > 0
            && h > 0
            && (u32::from(op.src_x).saturating_add(w) > fb_w
                || u32::from(op.src_y).saturating_add(h) > fb_h
                || u32::from(op.dst_x).saturating_add(w) > fb_w
                || u32::from(op.dst_y).saturating_add(h) > fb_h)
        {
            return Err(StreamError::Compositor(
                unbezel_stream_hybrid::compositor::CompositorError::BlitOutOfBounds {
                    op,
                    fb_w,
                    fb_h,
                },
            ));
        }
    }

    let mut count = 0usize;
    for proto_op in BlitOpIter::new(payload)? {
        compositor.apply_blit(HybridBlitOp::from(proto_op))?;
        count += 1;
    }
    Ok(count)
}

/// Encodes all lossless `DamageTile` patches from `update` into exact RFC §4.4 packed
/// `[12B DamageTileHeader | tile_bytes]*` wire format.
pub fn encode_hybrid_tiles(update: FrameUpdate<'_>, out: &mut Vec<u8>) -> StreamResult<usize> {
    out.clear();
    for (header, tile_payload, _is_settle) in update.damage_tiles() {
        let mut hdr_bytes = [0u8; DAMAGE_TILE_HEADER_LEN];
        header.encode_into(&mut hdr_bytes);
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(tile_payload);
    }
    Ok(out.len())
}

/// Splits a packed `[12B DamageTileHeader | tile_bytes]*` buffer along exact tile record
/// boundaries into consecutive `(start, end)` byte ranges, each guaranteed `<= max_batch_bytes`.
pub fn split_encoded_tiles_into_batches(
    payload: &[u8],
    max_batch_bytes: usize,
) -> StreamResult<Vec<(usize, usize)>> {
    if payload.is_empty() {
        return Ok(Vec::new());
    }
    if payload.len() <= max_batch_bytes {
        return Ok(vec![(0, payload.len())]);
    }

    let mut batches = Vec::new();
    let mut batch_start = 0usize;
    let mut pos = 0usize;

    while pos < payload.len() {
        if payload.len() - pos < DAMAGE_TILE_HEADER_LEN {
            return Err(StreamError::CorruptPayload(
                "truncated DamageTileHeader while batching tiles",
            ));
        }
        let proto_hdr = decode_damage_tile_header(&payload[pos..pos + DAMAGE_TILE_HEADER_LEN])?;
        let record_len = DAMAGE_TILE_HEADER_LEN + usize::from(proto_hdr.payload_len);
        if pos + record_len > payload.len() {
            return Err(StreamError::CorruptPayload(
                "truncated tile payload while batching tiles",
            ));
        }
        if record_len > max_batch_bytes {
            return Err(StreamError::FrameTooLarge {
                bytes: record_len,
                max_bytes: max_batch_bytes,
            });
        }
        if pos > batch_start && (pos - batch_start) + record_len > max_batch_bytes {
            batches.push((batch_start, pos));
            batch_start = pos;
        }
        pos += record_len;
    }

    if batch_start < pos {
        batches.push((batch_start, pos));
    }
    Ok(batches)
}

/// Decodes packed RFC §4.4 `[12B DamageTileHeader | tile_bytes]*` records and applies
/// each lossless patch directly onto `compositor`.
///
/// Pre-validates record framing and every tile's rectangle bounds against `compositor` before
/// mutating a single pixel so an out-of-bounds post-resize packet leaves the clean framebuffer
/// completely frozen until `REQUEST_KEYFRAME` resynchronizes geometry.
pub fn decode_and_apply_hybrid_tiles(
    payload: &[u8],
    compositor: &mut Compositor,
) -> StreamResult<usize> {
    let fb_w = compositor.width();
    let fb_h = compositor.height();
    let mut scan = 0usize;
    while scan < payload.len() {
        if payload.len() - scan < DAMAGE_TILE_HEADER_LEN {
            return Err(StreamError::CorruptPayload(
                "truncated DamageTileHeader in DamageTile payload",
            ));
        }
        let proto_hdr = decode_damage_tile_header(&payload[scan..scan + DAMAGE_TILE_HEADER_LEN])?;
        scan += DAMAGE_TILE_HEADER_LEN;
        let data_len = usize::from(proto_hdr.payload_len);
        if payload.len() - scan < data_len {
            return Err(StreamError::CorruptPayload(
                "truncated tile data bytes in DamageTile payload",
            ));
        }
        let rect = HybridDamageTileHeader::from(proto_hdr).rect();
        if rect.is_empty() || rect.right() > fb_w || rect.bottom() > fb_h {
            return Err(StreamError::Compositor(
                unbezel_stream_hybrid::compositor::CompositorError::Codec(
                    unbezel_stream_hybrid::codec::CodecError::OutOfBounds { rect, fb_w, fb_h },
                ),
            ));
        }
        scan += data_len;
    }

    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < payload.len() {
        let proto_hdr = decode_damage_tile_header(&payload[pos..pos + DAMAGE_TILE_HEADER_LEN])?;
        pos += DAMAGE_TILE_HEADER_LEN;
        let data_len = usize::from(proto_hdr.payload_len);
        let tile_data = &payload[pos..pos + data_len];
        pos += data_len;
        compositor.apply_damage_tile(HybridDamageTileHeader::from(proto_hdr), tile_data)?;
        count += 1;
    }
    Ok(count)
}

/// Allocates a pooled buffer, writes the 16-byte USP header + `payload`, and enqueues it on
/// `transport` with bounded backpressure retries up to `deadline`.
///
/// When `deadline` has already elapsed, performs a single non-blocking `try_acquire` +
/// `send_packet` attempt and immediately returns `PoolExhausted` / `QueueFull` on pressure.
pub fn send_usp_packet_until(
    transport: &dyn MediaDatagramTransport,
    header: &PacketHeader,
    payload: &[u8],
    deadline: Instant,
) -> StreamResult<()> {
    let plain_len = HEADER_LEN + payload.len();
    loop {
        let mut buf = alloc_with_backpressure(transport, deadline)?;
        if plain_len + unbezel_stream_proto::AEAD_TAG_LEN > buf.capacity() {
            return Err(StreamError::Transport(TransportError::PacketTooLarge {
                len: plain_len + unbezel_stream_proto::AEAD_TAG_LEN,
                max: buf.capacity(),
            }));
        }
        header.encode_into(&mut buf.as_full_mut()[..HEADER_LEN])?;
        buf.as_full_mut()[HEADER_LEN..plain_len].copy_from_slice(payload);
        buf.set_len(plain_len);
        match transport.send_packet(buf) {
            Ok(()) => return Ok(()),
            Err(TransportError::QueueFull) => {
                if Instant::now() >= deadline {
                    return Err(StreamError::Transport(TransportError::QueueFull));
                }
                thread::yield_now();
            }
            Err(err) => return Err(StreamError::Transport(err)),
        }
    }
}

/// Allocates a pooled buffer, writes the 16-byte USP header + `payload`, and enqueues it on
/// `transport` with bounded backpressure retries on transient pool/queue saturation.
pub fn send_usp_packet(
    transport: &dyn MediaDatagramTransport,
    header: &PacketHeader,
    payload: &[u8],
) -> StreamResult<()> {
    send_usp_packet_until(
        transport,
        header,
        payload,
        Instant::now() + TX_BACKPRESSURE_TIMEOUT,
    )
}

#[inline]
fn next_seq(seq_counter: &mut u16) -> u16 {
    let seq = *seq_counter;
    *seq_counter = seq_counter.wrapping_add(1);
    seq
}

/// Splits an oversized Annex-B video slice/keyframe payload cleanly into consecutive
/// `(start, end)` block ranges, each guaranteed `<= max_block_bytes`, preferring exact Annex-B
/// NALU start-code boundaries (`00 00 00 01` / `00 00 01`) whenever doing so adds zero extra
/// FEC blocks and avoiding mid-start-code splits on giant single-NALU IDRs.
///
/// Reuses `out`'s existing capacity (zero steady-state heap allocations).
pub fn split_annexb_into_blocks(
    data: &[u8],
    max_block_bytes: usize,
    out: &mut Vec<(usize, usize)>,
) -> StreamResult<()> {
    out.clear();
    if data.is_empty() {
        return Ok(());
    }
    if max_block_bytes < 8 {
        return Err(StreamError::InvalidConfig(
            "max_block_bytes must be >= 8 for video block splitting",
        ));
    }
    if data.len() <= max_block_bytes {
        out.push((0, data.len()));
        return Ok(());
    }

    let mut block_start = 0usize;
    while block_start < data.len() {
        let limit = (block_start + max_block_bytes).min(data.len());
        if limit == data.len() {
            out.push((block_start, data.len()));
            break;
        }

        // Look for the latest Annex-B NALU start code within `(block_start + 1)..=limit`.
        let best_nalu_split = find_last_annexb_start_code(data, block_start + 1, limit);
        let min_rem_blocks = (data.len() - limit).div_ceil(max_block_bytes);

        let split_at = if let Some(sc) = best_nalu_split
            && (data.len() - sc).div_ceil(max_block_bytes) <= min_rem_blocks
        {
            sc
        } else {
            avoid_mid_start_code_split(data, block_start, limit)
        };

        out.push((block_start, split_at));
        block_start = split_at;
    }
    Ok(())
}

/// Scans backwards from `limit` down to `min_pos` for the last Annex-B NALU start code
/// (`00 00 00 01` or `00 00 01`), returning the starting byte index of that start code.
fn find_last_annexb_start_code(data: &[u8], min_pos: usize, limit: usize) -> Option<usize> {
    if data.len() < 3 || min_pos > limit {
        return None;
    }
    let search_end = limit.min(data.len() - 3);
    let mut i = search_end;
    loop {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                // If preceded by a 0x00 byte that is still >= min_pos, include it as 4-byte code.
                if i > min_pos && data[i - 1] == 0 {
                    return Some(i - 1);
                }
                return Some(i);
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some(i);
            }
        }
        if i <= min_pos {
            break;
        }
        i -= 1;
    }
    None
}

/// If `limit` would cut through the middle of an Annex-B start code (`00 00 01` or `00 00 00 01`),
/// backs up 1..=3 bytes to keep the start code intact inside the next block.
fn avoid_mid_start_code_split(data: &[u8], block_start: usize, limit: usize) -> usize {
    for back in 1usize..=3 {
        if limit <= block_start + back {
            break;
        }
        let p = limit - back;
        if p + 3 <= data.len() && data[p] == 0 && data[p + 1] == 0 && data[p + 2] == 1 {
            return if p > block_start + 1 && data[p - 1] == 0 {
                p - 1
            } else {
                p
            };
        }
        if p + 4 <= data.len()
            && data[p] == 0
            && data[p + 1] == 0
            && data[p + 2] == 0
            && data[p + 3] == 1
        {
            return p;
        }
    }
    limit
}

fn alloc_with_backpressure(
    transport: &dyn MediaDatagramTransport,
    deadline: Instant,
) -> StreamResult<PacketBuf> {
    loop {
        if let Some(buf) = transport.pool().try_acquire() {
            return Ok(buf);
        }
        if Instant::now() >= deadline {
            return Err(StreamError::Transport(TransportError::PoolExhausted));
        }
        thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annexb_prefers_nalu_boundaries_and_handles_giant_single_idr() {
        // Case 1: Multi-NALU IDR where clean NALU split adds 0 extra blocks.
        let mut multi = Vec::new();
        multi.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01]);
        multi.resize(120, 0x11);
        let nalu2_start = multi.len();
        multi.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]);
        multi.resize(260, 0x22);
        let mut ranges = Vec::new();
        split_annexb_into_blocks(&multi, 180, &mut ranges).unwrap();
        assert_eq!(ranges, vec![(0, nalu2_start), (nalu2_start, 260)]);

        // Case 2: Single giant 400 KB IDR NALU exceeding 181.5 KB block ceiling.
        let mut giant = vec![0xAAu8; 400_000];
        giant[0..4].copy_from_slice(&[0, 0, 0, 1]);
        giant[40..44].copy_from_slice(&[0, 0, 0, 1]);
        split_annexb_into_blocks(&giant, 181_504, &mut ranges).unwrap();
        assert_eq!(ranges.len(), 3);
        let mut reassembled = Vec::new();
        for &(s, e) in &ranges {
            assert!(e > s && e - s <= 181_504);
            reassembled.extend_from_slice(&giant[s..e]);
        }
        assert_eq!(reassembled, giant);
    }
}
