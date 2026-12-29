//! Synchronized 1024-Slot Cross-Frame Tile History Cache & Deterministic CPU Overload Breaker.
//!
//! Features:
//! - **1024-slot two-way tile history cache**: caches decoded lossless `DamageTile`s in a
//!   deterministic fixed-capacity ring arena (default 16 MiB, holding >2 full 1080p frames
//!   simultaneously) so IDE tab/window switching emits a 4-byte `TileEncoding::HistoryRef`
//!   (`[slot_u16_le, tag16_le]`) instead of re-encoding & re-transmitting kilobytes of pixels.
//!   Zero steady-state heap allocations on both sender (~64 KiB metadata including rollback) and receiver
//!   (single flat ring arena allocated once).
//! - **Deterministic CPU overload circuit breaker**: tracks consecutive slow lossless passes
//!   (both total pass duration and per-tile cost) and trips after `strike_limit` consecutive
//!   strikes so `HybridAdaptive` automatically offloads heavy bursts to hardware video without
//!   starving the CPU, recovering cleanly after cooldown.

use crate::tile::{BYTES_PER_PIXEL, FrameView, PixelFormat, Rect};

/// Number of direct-mapped slots in the synchronized cross-frame tile history cache.
pub const TILE_HISTORY_SLOTS: usize = 1024;

/// Exact wire payload length in bytes of a [`unbezel_stream_proto::TileEncoding::HistoryRef`] tile.
pub const TILE_HISTORY_REF_PAYLOAD_LEN: usize = unbezel_stream_proto::TILE_HISTORY_REF_LEN;

/// Maximum uncompressed pixel byte size of a single cacheable tile (`16,384 px * 4 B = 64 KiB`,
/// covering all `max_tile_merge_area <= 16,320 px` rects).
pub const TILE_HISTORY_MAX_TILE_BYTES: usize = 65_536;

/// Default flat ring-arena capacity in bytes (16 MiB: holds >2 full 1080p frames of cached tiles).
pub const DEFAULT_TILE_HISTORY_ARENA_BYTES: usize = 16 * 1024 * 1024;

/// Encodes a 4-byte little-endian `HistoryRef` payload `[slot: u16 LE, tag16: u16 LE]`.
#[inline]
pub fn encode_history_ref_payload(slot: u16, tag16: u16) -> [u8; TILE_HISTORY_REF_PAYLOAD_LEN] {
    let s = slot.to_le_bytes();
    let t = tag16.to_le_bytes();
    [s[0], s[1], t[0], t[1]]
}

/// Decodes a 4-byte little-endian `HistoryRef` payload into `(slot, tag16)`.
#[inline]
pub fn decode_history_ref_payload(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != TILE_HISTORY_REF_PAYLOAD_LEN {
        return None;
    }
    let slot = u16::from_le_bytes([payload[0], payload[1]]);
    let tag16 = u16::from_le_bytes([payload[2], payload[3]]);
    Some((slot, tag16))
}

#[inline]
const fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Computes a deterministic 128-bit fingerprint `(h1, h2)` over `(rect.width, rect.height, format,
/// pixels)` directly from a strided [`FrameView`].
///
/// Produces bit-identical results on sender and receiver regardless of framebuffer stride.
#[inline]
pub fn compute_tile_fingerprint(frame: FrameView<'_>, rect: Rect) -> (u64, u64) {
    const MUL1: u64 = 0x9E37_79B1_85EB_CA87;
    const MUL2: u64 = 0xC2B2_AE3D_27D4_EB4F;

    let fmt_tag = match frame.format {
        PixelFormat::Rgba8 => 1_u64,
        PixelFormat::Bgra8 => 2_u64,
    };
    let mut h1 = 0x243F_6A88_85A3_08D3_u64
        ^ (u64::from(rect.width) << 32)
        ^ u64::from(rect.height)
        ^ (fmt_tag << 60);
    let mut h2 = 0x1319_8A2E_0370_7344_u64
        ^ (u64::from(rect.height) << 32)
        ^ u64::from(rect.width)
        ^ (fmt_tag << 56);

    let x_off = (rect.x as usize) * BYTES_PER_PIXEL;
    let row_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
    for y in rect.y..rect.bottom() {
        let row = &frame.row_bytes(y)[x_off..x_off + row_bytes];
        let (chunks, tail) = row.as_chunks::<8>();
        for &chunk in chunks {
            let w = u64::from_le_bytes(chunk);
            h1 = (h1 ^ w).wrapping_mul(MUL1).rotate_left(27);
            h2 = (h2.wrapping_add(w.rotate_left(13)))
                .wrapping_mul(MUL2)
                .rotate_left(31);
        }
        if !tail.is_empty() {
            let mut last = [0u8; 8];
            last[..tail.len()].copy_from_slice(tail);
            let w = u64::from_le_bytes(last);
            h1 = (h1 ^ w).wrapping_mul(MUL1).rotate_left(27);
            h2 = (h2.wrapping_add(w.rotate_left(13)))
                .wrapping_mul(MUL2)
                .rotate_left(31);
        }
    }

    (mix64(h1), mix64(h2))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SenderHistorySlot {
    h1: u64,
    h2: u64,
    written_start: u64,
    width: u16,
    height: u16,
    valid: bool,
}

/// Lookup outcome from [`SenderTileHistoryCache::lookup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderHistoryLookup {
    /// Exact content match still resident in the synchronized ring arena -> emit 4-byte `HistoryRef`.
    Hit {
        /// Two-way cache slot index (`0..1024`).
        slot: u16,
        /// 16-bit verification tag derived from `h2`.
        tag16: u16,
    },
    /// Cache miss (or ring-evicted slot) -> encode tile normally and optionally commit via `insert`.
    Miss {
        /// Target cache slot index (`0..1024`).
        slot: u16,
        /// Primary 64-bit hash.
        h1: u64,
        /// Secondary 64-bit hash.
        h2: u64,
    },
}

/// Sender-side 1024-slot metadata mirror of the receiver's flat ring arena.
///
/// Consumes ~64 KiB RAM including rollback (no pixel buffers stored) and tracks exact ring eviction via
/// monotonic `write_cursor` arithmetic so sender and receiver stay 100% lock-step synchronized.
#[derive(Debug, Clone)]
pub struct SenderTileHistoryCache {
    slots: Box<[SenderHistorySlot]>,
    // Preserve the pre-frame value once per slot, regardless of how many
    // times a large frame replaces the same two ways. Clones retain all slots.
    undo_slots: Box<[SenderHistorySlot]>,
    touched: [u64; TILE_HISTORY_SLOTS / 64],
    saved_write_cursor: u64,
    saved_inserts: u64,
    saved_evictions: u64,
    arena_cap: u64,
    write_cursor: u64,
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
}

impl Default for SenderTileHistoryCache {
    fn default() -> Self {
        Self::new(DEFAULT_TILE_HISTORY_ARENA_BYTES)
    }
}

impl SenderTileHistoryCache {
    /// Creates a new sender cache mirroring a receiver ring arena of `arena_bytes` bytes.
    pub fn new(arena_bytes: usize) -> Self {
        let cap = arena_bytes.max(TILE_HISTORY_MAX_TILE_BYTES) as u64;
        Self {
            slots: vec![SenderHistorySlot::default(); TILE_HISTORY_SLOTS].into_boxed_slice(),
            undo_slots: vec![SenderHistorySlot::default(); TILE_HISTORY_SLOTS].into_boxed_slice(),
            touched: [0; TILE_HISTORY_SLOTS / 64],
            saved_write_cursor: 0,
            saved_inserts: 0,
            saved_evictions: 0,
            arena_cap: cap,
            write_cursor: 0,
            hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
        }
    }

    /// Clears all cached slots and resets ring cursor (must be called alongside receiver reset).
    pub fn reset(&mut self) {
        self.slots.fill(SenderHistorySlot::default());
        self.write_cursor = 0;
        self.begin_frame();
    }

    /// Marks the beginning of a frame so uncommitted inserts can be rolled back with zero
    /// allocations if the transport falls back to hardware video instead of transmitting tiles.
    #[inline]
    pub fn begin_frame(&mut self) {
        self.touched.fill(0);
        self.saved_write_cursor = self.write_cursor;
        self.saved_inserts = self.inserts;
        self.saved_evictions = self.evictions;
    }

    /// Reverts all inserts committed since the most recent [`Self::begin_frame`] call with zero
    /// allocations, keeping sender and receiver ring arenas 100% lock-step synchronized.
    pub fn rollback_frame(&mut self) {
        for (word, mask) in self.touched.iter_mut().enumerate() {
            while *mask != 0 {
                let idx = word * 64 + mask.trailing_zeros() as usize;
                self.slots[idx] = self.undo_slots[idx];
                *mask &= *mask - 1;
            }
        }
        self.write_cursor = self.saved_write_cursor;
        self.inserts = self.saved_inserts;
        self.evictions = self.saved_evictions;
    }

    /// Configured ring arena capacity in bytes.
    #[inline]
    pub const fn arena_capacity(&self) -> usize {
        self.arena_cap as usize
    }

    /// Total `HistoryRef` cache hits.
    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// Total cache misses.
    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    /// Total committed inserts.
    #[inline]
    pub const fn inserts(&self) -> u64 {
        self.inserts
    }

    /// Total slot evictions (direct-mapped overwrite or ring wrap-around).
    #[inline]
    pub const fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Looks up `rect` in the 1024-slot 2-way set-associative cache (512 sets x 2 ways) with
    /// zero heap allocations.
    #[inline]
    pub fn lookup(&mut self, frame: FrameView<'_>, rect: Rect) -> SenderHistoryLookup {
        let (h1, h2) = compute_tile_fingerprint(frame, rect);
        let set_base = ((h1 as usize) & ((TILE_HISTORY_SLOTS / 2) - 1)) * 2;
        let tag16 = (h2 & 0xFFFF) as u16;
        let w16 = rect.width as u16;
        let h16 = rect.height as u16;

        let mut victim_idx = set_base;
        let mut found_empty = false;
        let mut oldest_written = u64::MAX;

        for way in 0..2 {
            let idx = set_base + way;
            let entry = self.slots[idx];
            let still_resident = entry.valid
                && self.write_cursor.saturating_sub(entry.written_start) <= self.arena_cap;

            if still_resident
                && entry.h1 == h1
                && entry.h2 == h2
                && entry.width == w16
                && entry.height == h16
            {
                self.hits += 1;
                return SenderHistoryLookup::Hit {
                    slot: idx as u16,
                    tag16,
                };
            }
            if !still_resident {
                if !found_empty {
                    victim_idx = idx;
                    found_empty = true;
                }
            } else if !found_empty && entry.written_start < oldest_written {
                oldest_written = entry.written_start;
                victim_idx = idx;
            }
        }

        self.misses += 1;
        SenderHistoryLookup::Miss {
            slot: victim_idx as u16,
            h1,
            h2,
        }
    }

    /// Commits a missed tile into the mirrored ring arena. Returns `true` when committed (sender
    /// should set `TileFlags::HISTORY_INSERT` on the emitted `DamageTileHeader`).
    #[inline]
    pub fn commit_insert(&mut self, slot: u16, h1: u64, h2: u64, width: u16, height: u16) -> bool {
        let byte_len = usize::from(width) * usize::from(height) * BYTES_PER_PIXEL;
        if byte_len == 0
            || byte_len > TILE_HISTORY_MAX_TILE_BYTES
            || (byte_len as u64) > self.arena_cap
        {
            return false;
        }
        let idx = usize::from(slot);
        if idx >= TILE_HISTORY_SLOTS {
            return false;
        }
        let len_u64 = byte_len as u64;
        let rem = self.write_cursor % self.arena_cap;
        if rem + len_u64 > self.arena_cap {
            self.write_cursor += self.arena_cap - rem;
        }
        let written_start = self.write_cursor;
        self.write_cursor += len_u64;

        let prev = self.slots[idx];
        let mask = &mut self.touched[idx / 64];
        let bit = 1_u64 << (idx % 64);
        if *mask & bit == 0 {
            self.undo_slots[idx] = prev;
            *mask |= bit;
        }
        if prev.valid && self.write_cursor.saturating_sub(prev.written_start) <= self.arena_cap {
            self.evictions += 1;
        }
        self.slots[idx] = SenderHistorySlot {
            h1,
            h2,
            written_start,
            width,
            height,
            valid: true,
        };
        self.inserts += 1;
        true
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReceiverHistorySlot {
    written_start: u64,
    arena_off: u32,
    byte_len: u32,
    width: u16,
    height: u16,
    tag16: u16,
    valid: bool,
}

/// Receiver-side 1024-slot tile pixel cache backed by a single flat ring arena.
///
/// The flat ring buffer is lazily allocated once on the first `HISTORY_INSERT` (so tiny
/// compositors that never use history caching incur zero arena memory overhead, while active
/// streams incur **0 heap allocations** in steady state).
#[derive(Debug, Clone)]
pub struct ReceiverTileHistoryCache {
    slots: Box<[ReceiverHistorySlot]>,
    arena: Vec<u8>,
    arena_cap: u64,
    write_cursor: u64,
    hits: u64,
    misses: u64,
    inserts: u64,
}

impl Default for ReceiverTileHistoryCache {
    fn default() -> Self {
        Self::new(DEFAULT_TILE_HISTORY_ARENA_BYTES)
    }
}

impl ReceiverTileHistoryCache {
    /// Creates a new receiver cache with a flat ring arena ceiling of `arena_bytes`.
    pub fn new(arena_bytes: usize) -> Self {
        let cap = arena_bytes.max(TILE_HISTORY_MAX_TILE_BYTES) as u64;
        Self {
            slots: vec![ReceiverHistorySlot::default(); TILE_HISTORY_SLOTS].into_boxed_slice(),
            arena: Vec::new(),
            arena_cap: cap,
            write_cursor: 0,
            hits: 0,
            misses: 0,
            inserts: 0,
        }
    }

    /// Pre-allocates the flat ring arena up front (useful for deterministic zero-alloc tests).
    pub fn ensure_allocated(&mut self) {
        let cap = self.arena_cap as usize;
        if self.arena.len() != cap {
            self.arena.resize(cap, 0);
        }
    }

    /// Clears all cached slot metadata and resets ring cursor without freeing the flat arena.
    pub fn reset(&mut self) {
        self.slots.fill(ReceiverHistorySlot::default());
        self.write_cursor = 0;
    }

    /// Total `HistoryRef` cache hits applied onto the framebuffer.
    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// Total `HistoryRef` lookup misses (e.g. due to dropped prior frame or late joiner).
    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    /// Total tile inserts stored in the flat ring arena.
    #[inline]
    pub const fn inserts(&self) -> u64 {
        self.inserts
    }

    /// Commits decoded pixels at `rect` from `fb` into the synchronized 1024-slot ring arena.
    pub fn insert_from_framebuffer(&mut self, fb: FrameView<'_>, rect: Rect) -> bool {
        let byte_len = (rect.width as usize) * (rect.height as usize) * BYTES_PER_PIXEL;
        if byte_len == 0
            || byte_len > TILE_HISTORY_MAX_TILE_BYTES
            || (byte_len as u64) > self.arena_cap
        {
            return false;
        }
        self.ensure_allocated();

        let (h1, h2) = compute_tile_fingerprint(fb, rect);
        let set_base = ((h1 as usize) & ((TILE_HISTORY_SLOTS / 2) - 1)) * 2;
        let tag16 = (h2 & 0xFFFF) as u16;

        // Deterministic 2-way victim selection (identical to `SenderTileHistoryCache::lookup`):
        // prefer the first non-resident way, otherwise evict the way with the smaller `written_start`.
        let mut idx = set_base;
        let mut found_empty = false;
        let mut oldest_written = u64::MAX;
        for way in 0..2 {
            let cand = set_base + way;
            let e = self.slots[cand];
            let still_resident =
                e.valid && self.write_cursor.saturating_sub(e.written_start) <= self.arena_cap;
            if !still_resident {
                if !found_empty {
                    idx = cand;
                    found_empty = true;
                }
            } else if !found_empty && e.written_start < oldest_written {
                oldest_written = e.written_start;
                idx = cand;
            }
        }

        let len_u64 = byte_len as u64;
        let rem = self.write_cursor % self.arena_cap;
        if rem + len_u64 > self.arena_cap {
            self.write_cursor += self.arena_cap - rem;
        }
        let written_start = self.write_cursor;
        let arena_off = (written_start % self.arena_cap) as usize;
        self.write_cursor += len_u64;

        let x_off = (rect.x as usize) * BYTES_PER_PIXEL;
        let row_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
        let mut dst_off = arena_off;
        for y in rect.y..rect.bottom() {
            let src_row = &fb.row_bytes(y)[x_off..x_off + row_bytes];
            self.arena[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
            dst_off += row_bytes;
        }

        self.slots[idx] = ReceiverHistorySlot {
            written_start,
            arena_off: arena_off as u32,
            byte_len: byte_len as u32,
            width: rect.width as u16,
            height: rect.height as u16,
            tag16,
            valid: true,
        };
        self.inserts += 1;
        true
    }

    /// Copies cached pixels from `(slot, tag16)` directly into `dst_fb` at `rect`.
    /// Returns `true` on exact verified hit, or `false` on miss/mismatch.
    pub fn copy_to_framebuffer(
        &mut self,
        slot: u16,
        tag16: u16,
        rect: Rect,
        dst_fb: &mut [u8],
        dst_stride: usize,
    ) -> bool {
        let idx = usize::from(slot);
        if idx >= TILE_HISTORY_SLOTS || self.arena.is_empty() {
            self.misses += 1;
            return false;
        }
        let entry = self.slots[idx];
        let expected_len = (rect.width as usize) * (rect.height as usize) * BYTES_PER_PIXEL;
        let still_resident =
            entry.valid && self.write_cursor.saturating_sub(entry.written_start) <= self.arena_cap;
        if !still_resident
            || entry.tag16 != tag16
            || entry.width != rect.width as u16
            || entry.height != rect.height as u16
            || (entry.byte_len as usize) != expected_len
        {
            self.misses += 1;
            return false;
        }

        let start = entry.arena_off as usize;
        let end = start + expected_len;
        if end > self.arena.len() {
            self.misses += 1;
            return false;
        }

        let x_off = (rect.x as usize) * BYTES_PER_PIXEL;
        let row_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
        let mut src_off = start;
        for y in rect.y..rect.bottom() {
            let dst_off = (y as usize) * dst_stride + x_off;
            dst_fb[dst_off..dst_off + row_bytes]
                .copy_from_slice(&self.arena[src_off..src_off + row_bytes]);
            src_off += row_bytes;
        }

        self.hits += 1;
        true
    }
}

/// Configuration for [`CpuOverloadBreaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuOverloadConfig {
    /// Total tile-encode pass duration threshold in microseconds (default `5_000` us = 5 ms).
    pub pass_budget_us: u64,
    /// Minimum per-tile encode cost in microseconds paired with `pass_budget_us` so large
    /// 2K/4K sweeps running at `15..50 us/tile` never false-trip (default `450` us/tile in
    /// release, `4_500` us/tile in debug).
    pub per_tile_budget_us: u64,
    /// Consecutive slow passes required to trip the breaker (default `15`).
    pub strike_limit: u32,
    /// Cooldown duration in milliseconds during which lossless passes bypass to hardware video
    /// before probing lossless again (default `5_000` ms).
    pub cooldown_ms: u64,
}

impl Default for CpuOverloadConfig {
    fn default() -> Self {
        Self {
            pass_budget_us: 5_000,
            #[cfg(not(debug_assertions))]
            per_tile_budget_us: 450,
            #[cfg(debug_assertions)]
            per_tile_budget_us: 4_500,
            strike_limit: 15,
            cooldown_ms: 5_000,
        }
    }
}

/// State returned by [`CpuOverloadBreaker::record_pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuOverloadState {
    /// CPU lossless encoding is within budget.
    Healthy,
    /// Circuit breaker tripped; caller should offload heavy updates to hardware video until cooldown.
    Tripped,
}

/// Deterministic CPU overload circuit breaker preventing lossless tile encoding from starving
/// frame pacing on constrained or thermally throttled hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuOverloadBreaker {
    config: CpuOverloadConfig,
    consecutive_strikes: u32,
    tripped_until_ms: Option<u64>,
    total_trips: u64,
}

impl Default for CpuOverloadBreaker {
    fn default() -> Self {
        Self::new(CpuOverloadConfig::default())
    }
}

impl CpuOverloadBreaker {
    /// Creates a new [`CpuOverloadBreaker`].
    #[inline]
    pub const fn new(config: CpuOverloadConfig) -> Self {
        Self {
            config,
            consecutive_strikes: 0,
            tripped_until_ms: None,
            total_trips: 0,
        }
    }

    /// Resets strike counters and clears any active trip.
    #[inline]
    pub const fn reset(&mut self) {
        self.consecutive_strikes = 0;
        self.tripped_until_ms = None;
    }

    /// Current consecutive slow-pass strike count.
    #[inline]
    pub const fn strikes(&self) -> u32 {
        self.consecutive_strikes
    }

    /// Total number of times this breaker has tripped.
    #[inline]
    pub const fn total_trips(&self) -> u64 {
        self.total_trips
    }

    /// Returns `true` while the breaker is actively tripped at `now_ms`.
    #[inline]
    pub const fn is_tripped(&self, now_ms: u64) -> bool {
        match self.tripped_until_ms {
            Some(until) => now_ms < until,
            None => false,
        }
    }

    /// Records the observed duration and encoded tile count of a lossless pass at `now_ms`.
    ///
    /// A strike increments only when BOTH `elapsed_us > pass_budget_us` AND
    /// `elapsed_us / tile_count.max(1) >= per_tile_budget_us` (distinguishing genuine CPU
    /// starvation from fast high-res batch sweeps). Reaching `strike_limit` trips the breaker
    /// for `cooldown_ms`.
    #[inline]
    pub fn record_pass(
        &mut self,
        elapsed_us: u64,
        tile_count: usize,
        now_ms: u64,
    ) -> CpuOverloadState {
        if self.is_tripped(now_ms) {
            return CpuOverloadState::Tripped;
        }
        if self.tripped_until_ms.is_some() {
            // Cooldown elapsed: auto-recover and probe healthy again.
            self.tripped_until_ms = None;
            self.consecutive_strikes = 0;
        }

        let tiles = (tile_count.max(1)) as u64;
        let per_tile_us = elapsed_us / tiles;
        if elapsed_us > self.config.pass_budget_us && per_tile_us >= self.config.per_tile_budget_us
        {
            self.consecutive_strikes = self.consecutive_strikes.saturating_add(1);
            if self.consecutive_strikes >= self.config.strike_limit.max(1) {
                self.tripped_until_ms = Some(now_ms.saturating_add(self.config.cooldown_ms));
                self.total_trips = self.total_trips.saturating_add(1);
                return CpuOverloadState::Tripped;
            }
        } else {
            self.consecutive_strikes = 0;
        }

        CpuOverloadState::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_arena_lockstep_hit_and_exact_eviction() {
        // Arena holds exactly 4 tiles of 32x32 (4,096 B each -> 16,384 B).
        let arena_bytes = 65_536;
        let mut tx = SenderTileHistoryCache::new(arena_bytes);
        let mut rx = ReceiverTileHistoryCache::new(arena_bytes);

        let w = 64u32;
        let h = 64u32;
        let rect = Rect::new(0, 0, w, h);
        // Each 64x64 tile is 16,384 B -> 4 tiles fill the 65,536 B ring exactly.
        let mut frames = Vec::new();
        for idx in 0..6u8 {
            let mut px = vec![0u8; (w * h * 4) as usize];
            for (i, b) in px.iter_mut().enumerate() {
                *b = idx.wrapping_mul(37).wrapping_add((i % 251) as u8);
            }
            frames.push(px);
        }

        // Insert frames 0..4 (fills exact 65,536 B).
        let mut slots = Vec::new();
        for f in &frames[0..4] {
            let fv = FrameView::new(f, w, h, PixelFormat::Bgra8).unwrap();
            let SenderHistoryLookup::Miss { slot, h1, h2 } = tx.lookup(fv, rect) else {
                panic!("expected initial miss");
            };
            assert!(tx.commit_insert(slot, h1, h2, w as u16, h as u16));
            assert!(rx.insert_from_framebuffer(fv, rect));
            slots.push((slot, (h2 & 0xFFFF) as u16));
        }

        // All 4 tiles must still hit on sender and decode bit-exact on receiver.
        let mut dst = vec![0u8; (w * h * 4) as usize];
        for (i, f) in frames[0..4].iter().enumerate() {
            let fv = FrameView::new(f, w, h, PixelFormat::Bgra8).unwrap();
            let SenderHistoryLookup::Hit { slot, tag16 } = tx.lookup(fv, rect) else {
                panic!("expected hit for resident tile {i}");
            };
            assert_eq!((slot, tag16), slots[i]);
            dst.fill(0);
            assert!(rx.copy_to_framebuffer(slot, tag16, rect, &mut dst, (w * 4) as usize));
            assert_eq!(&dst, f);
        }

        // Inserting frame 4 wraps and overwrites frame 0's region; frame 0 must now miss on BOTH
        // sender and receiver, while frames 1..4 remain valid!
        let fv4 = FrameView::new(&frames[4], w, h, PixelFormat::Bgra8).unwrap();
        let SenderHistoryLookup::Miss { slot, h1, h2 } = tx.lookup(fv4, rect) else {
            panic!("expected miss for frame 4");
        };
        assert!(tx.commit_insert(slot, h1, h2, w as u16, h as u16));
        assert!(rx.insert_from_framebuffer(fv4, rect));

        let fv0 = FrameView::new(&frames[0], w, h, PixelFormat::Bgra8).unwrap();
        assert!(matches!(
            tx.lookup(fv0, rect),
            SenderHistoryLookup::Miss { .. }
        ));
        assert!(!rx.copy_to_framebuffer(slots[0].0, slots[0].1, rect, &mut dst, (w * 4) as usize));

        // Frame 1 is still intact.
        let fv1 = FrameView::new(&frames[1], w, h, PixelFormat::Bgra8).unwrap();
        let SenderHistoryLookup::Hit { slot, tag16 } = tx.lookup(fv1, rect) else {
            panic!("frame 1 must still be resident");
        };
        dst.fill(0);
        assert!(rx.copy_to_framebuffer(slot, tag16, rect, &mut dst, (w * 4) as usize));
        assert_eq!(&dst, &frames[1]);
    }

    #[test]
    fn cpu_overload_breaker_trips_and_recovers_after_cooldown() {
        let mut brk = CpuOverloadBreaker::new(CpuOverloadConfig {
            pass_budget_us: 5_000,
            per_tile_budget_us: 450,
            strike_limit: 15,
            cooldown_ms: 5_000,
        });

        // Fast large 4K sweep (6 ms across 200 tiles = 30 us/tile) must NOT accumulate strikes.
        for t in 0..20u64 {
            assert_eq!(
                brk.record_pass(6_000, 200, t * 16),
                CpuOverloadState::Healthy
            );
            assert_eq!(brk.strikes(), 0);
        }

        // 14 consecutive slow passes (6 ms for 4 tiles = 1,500 us/tile) stay below limit.
        for i in 0..14u64 {
            assert_eq!(
                brk.record_pass(6_000, 4, 1_000 + i * 16),
                CpuOverloadState::Healthy
            );
            assert_eq!(brk.strikes(), (i + 1) as u32);
        }

        // 15th consecutive slow pass trips the circuit breaker for 5,000 ms.
        assert_eq!(brk.record_pass(6_000, 4, 1_300), CpuOverloadState::Tripped);
        assert!(brk.is_tripped(1_300));
        assert!(brk.is_tripped(6_299));
        assert_eq!(brk.total_trips(), 1);

        // After cooldown (6,300 ms), a healthy pass auto-recovers.
        assert!(!brk.is_tripped(6_300));
        assert_eq!(brk.record_pass(800, 4, 6_300), CpuOverloadState::Healthy);
        assert_eq!(brk.strikes(), 0);
    }
}
