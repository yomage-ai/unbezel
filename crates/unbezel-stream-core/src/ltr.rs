//! Long-Term Reference (LTR) ACK State Machine (`LtrController`).
//!
//! Prevents catastrophic IDR keyframe bitrate spikes after severe network bursts
//! that exceed FEC recovery capacity. Maintains a fixed-size pool of decoder-
//! confirmed LTR reference frames so the encoder can immediately recover via a
//! compact P-frame referencing a known-good LTR frame instead of forcing an IDR.

use crate::{FRAME_ID_MASK, frame_id_diff};

/// Maximum number of LTR reference slots managed by [`LtrController`].
pub const MAX_LTR_SLOTS: usize = 8;

/// Configuration for [`LtrController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LtrConfig {
    /// Number of active LTR reference slots in the DPB pool (`1..=8`, default `4`).
    pub slot_count: usize,
    /// Promote a new LTR candidate every N frames during steady state (default `30`).
    pub refresh_interval_frames: u32,
    /// Timeout (microseconds) after which an unacknowledged `PendingAck` slot may be recycled.
    pub pending_timeout_us: u64,
    /// Maximum age in frames of a confirmed LTR reference before falling back to IDR (`0` = unlimited).
    pub max_reference_age_frames: u32,
}

impl Default for LtrConfig {
    fn default() -> Self {
        Self {
            slot_count: 4,
            refresh_interval_frames: 30,
            pending_timeout_us: 250_000,
            max_reference_age_frames: 0,
        }
    }
}

/// Lifecycle state of an individual LTR reference pool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LtrSlotState {
    /// Slot does not currently hold a reference frame.
    #[default]
    Empty,
    /// Frame was encoded with `FLAG_LTR_CANDIDATE`, awaiting decoder acknowledgement.
    PendingAck,
    /// Decoder explicitly acknowledged receipt and retention of this LTR frame.
    Confirmed,
}

/// Read-only view of a single slot in the LTR reference pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LtrSlot {
    /// Slot lifecycle state.
    pub state: LtrSlotState,
    /// 24-bit `frame_id` stored in this slot.
    pub frame_id: u32,
    /// Timestamp (microseconds) when this frame was marked as an LTR candidate.
    pub marked_ts_us: u64,
    /// Timestamp (microseconds) when the decoder confirmed this slot (`0` if unconfirmed).
    pub acked_ts_us: u64,
}

/// Feedback delivered from receiver/decoder to [`LtrController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecoderFeedback {
    /// Highest 24-bit `frame_id` decoded cleanly without reference corruption.
    pub last_good_frame_id: u32,
    /// Optional 24-bit `frame_id` of an LTR candidate explicitly retained in the decoder DPB.
    pub acked_ltr_frame_id: Option<u32>,
    /// Optional 24-bit `frame_id` that failed FEC recovery and requires reference recovery.
    pub unrecoverable_frame_id: Option<u32>,
    /// `true` if the decoder reset its reference picture buffer (invalidates all LTR slots).
    pub decoder_reset: bool,
}

/// Encoding instruction emitted by [`LtrController::on_encode_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeDirective {
    /// Standard inter-frame (P-frame) referencing the previous frame.
    NormalPFrame {
        /// If `Some(slot)`, mark this frame with `FLAG_LTR_CANDIDATE` in LTR slot `slot`.
        mark_as_ltr_slot: Option<u8>,
    },
    /// Fast, spike-free recovery P-frame referencing a decoder-confirmed LTR anchor.
    RecoverFromLtr {
        /// 24-bit `frame_id` of the confirmed LTR anchor frame to reference.
        reference_frame_id: u32,
        /// Slot index holding `reference_frame_id`.
        reference_slot: u8,
        /// Optional slot index to promote this recovery frame into as a new LTR candidate.
        mark_as_ltr_slot: Option<u8>,
    },
    /// Full IDR keyframe (used on stream start, scene cut, or when no confirmed LTR exists).
    ForceIdr {
        /// Optional LTR slot index to store this IDR frame as an anchor candidate.
        mark_as_ltr_slot: Option<u8>,
    },
}

/// Cumulative statistics for [`LtrController`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LtrStats {
    /// Total frames scheduled via `on_encode_frame`.
    pub frames_encoded: u64,
    /// Number of severe burst losses recovered smoothly via a confirmed LTR anchor (no IDR!).
    pub ltr_recoveries: u64,
    /// Number of recoveries that had to fall back to a full IDR keyframe.
    pub idr_fallbacks: u64,
    /// Total IDR frames emitted (initial stream start + scene cuts + fallbacks).
    pub total_idrs: u64,
    /// Number of LTR candidates promoted and confirmed by the decoder.
    pub ltr_confirmations: u64,
    /// Number of unrecoverable frame loss notifications processed.
    pub unrecoverable_losses_reported: u64,
}

/// Zero-allocation Long-Term Reference ACK state machine.
///
/// Guarantees a key safety invariant: once at least one slot reaches
/// [`LtrSlotState::Confirmed`], normal refresh promotions will **never**
/// overwrite the sole remaining confirmed anchor.
#[derive(Debug, Clone)]
pub struct LtrController {
    config: LtrConfig,
    slot_count: usize,
    slots: [LtrSlot; MAX_LTR_SLOTS],
    last_good_frame_id: Option<u32>,
    last_sent_frame_id: Option<u32>,
    last_recovery_frame_id: Option<u32>,
    frames_since_ltr_mark: u32,
    recovery_needed: bool,
    stats: LtrStats,
}

impl Default for LtrController {
    fn default() -> Self {
        Self::new(LtrConfig::default())
    }
}

impl LtrController {
    /// Creates a new LTR controller with `config` (zero heap allocations).
    pub fn new(config: LtrConfig) -> Self {
        let slot_count = config.slot_count.clamp(1, MAX_LTR_SLOTS);
        Self {
            config: LtrConfig {
                slot_count,
                ..config
            },
            slot_count,
            slots: [LtrSlot::default(); MAX_LTR_SLOTS],
            last_good_frame_id: None,
            last_sent_frame_id: None,
            last_recovery_frame_id: None,
            frames_since_ltr_mark: 0,
            recovery_needed: false,
            stats: LtrStats::default(),
        }
    }

    /// Constrains the active LTR slot pool to `slot_count` (`1..=MAX_LTR_SLOTS`), clearing any
    /// slots outside the new physical bound so logical slot indices never alias physical slots.
    pub fn set_slot_count(&mut self, slot_count: usize) {
        let clamped = slot_count.clamp(1, MAX_LTR_SLOTS);
        if clamped < self.slot_count {
            for slot in &mut self.slots[clamped..self.slot_count] {
                *slot = LtrSlot::default();
            }
        }
        self.slot_count = clamped;
        self.config.slot_count = clamped;
    }

    /// Clears a single `PendingAck` slot when the encoder did not honor the requested LTR mark
    /// for `frame_id`, preventing phantom unconfirmed candidates from lingering in the pool.
    pub fn clear_pending_slot(&mut self, slot_idx: u8, frame_id: u32) {
        let idx = usize::from(slot_idx);
        let fid = frame_id & FRAME_ID_MASK;
        if idx < self.slot_count
            && self.slots[idx].state == LtrSlotState::PendingAck
            && self.slots[idx].frame_id == fid
        {
            self.slots[idx] = LtrSlot::default();
        }
    }

    /// Clears all tracked LTR slots without altering `recovery_needed` or IDR statistics (e.g.
    /// when a verified IDR output dropped native LTR marking).
    pub fn clear_all_slots(&mut self) {
        self.slots.fill(LtrSlot::default());
    }

    /// Invalidates every tracked LTR anchor and arms an unavoidable IDR on the next encode call
    /// (used when hardware native LTR fails output validation or becomes unavailable mid-stream).
    pub fn invalidate_anchors_and_require_idr(&mut self) {
        self.slots.fill(LtrSlot::default());
        self.last_good_frame_id = None;
        self.recovery_needed = true;
    }

    /// Resets all slots and state (e.g. on stream restart).
    pub fn reset(&mut self) {
        self.slots = [LtrSlot::default(); MAX_LTR_SLOTS];
        self.last_good_frame_id = None;
        self.last_sent_frame_id = None;
        self.last_recovery_frame_id = None;
        self.frames_since_ltr_mark = 0;
        self.recovery_needed = false;
        self.stats = LtrStats::default();
    }

    /// Returns the highest decoder-acknowledged intact 24-bit `frame_id`.
    #[inline]
    pub const fn last_good_frame_id(&self) -> Option<u32> {
        self.last_good_frame_id
    }

    /// Returns whether a recovery frame is currently pending on the next encode call.
    #[inline]
    pub const fn recovery_pending(&self) -> bool {
        self.recovery_needed
    }

    /// Returns read-only slice of the active LTR slot pool (`0..slot_count`).
    #[inline]
    pub fn slots(&self) -> &[LtrSlot] {
        &self.slots[..self.slot_count]
    }

    /// Returns the number of currently confirmed LTR reference slots.
    #[inline]
    pub fn confirmed_count(&self) -> usize {
        self.slots[..self.slot_count]
            .iter()
            .filter(|s| s.state == LtrSlotState::Confirmed)
            .count()
    }

    /// Returns cumulative controller statistics.
    #[inline]
    pub const fn stats(&self) -> &LtrStats {
        &self.stats
    }

    /// Processes decoder ACK / LTR retention / loss feedback.
    pub fn on_decoder_feedback(&mut self, fb: DecoderFeedback, now_us: u64) {
        if fb.decoder_reset {
            for slot in &mut self.slots[..self.slot_count] {
                *slot = LtrSlot::default();
            }
            self.last_good_frame_id = None;
            self.recovery_needed = true;
            return;
        }

        let good_id = fb.last_good_frame_id & FRAME_ID_MASK;
        let is_newer_good = match self.last_good_frame_id {
            None => true,
            Some(prev) => frame_id_diff(good_id, prev) >= 0,
        };
        if is_newer_good {
            self.last_good_frame_id = Some(good_id);
        }

        // A clean decode does not imply retention in the decoder picture
        // buffer. Only the explicit LTR acknowledgement authorizes reuse.
        if let Some(ltr_id_raw) = fb.acked_ltr_frame_id {
            let ltr_id = ltr_id_raw & FRAME_ID_MASK;
            self.confirm_slot_for_frame(ltr_id, now_us);
        }

        // Process unrecoverable loss report if present.
        if let Some(lost_id) = fb.unrecoverable_frame_id {
            self.on_unrecoverable_loss(lost_id);
        }
    }

    /// Convenience helper when receiver acknowledges a clean frame and optionally an LTR frame.
    #[inline]
    pub fn on_decoder_ack(
        &mut self,
        last_good_frame_id: u32,
        acked_ltr_frame_id: Option<u32>,
        now_us: u64,
    ) {
        self.on_decoder_feedback(
            DecoderFeedback {
                last_good_frame_id,
                acked_ltr_frame_id,
                unrecoverable_frame_id: None,
                decoder_reset: false,
            },
            now_us,
        );
    }

    /// Marks an unrecoverable frame loss (beyond FEC capacity) to trigger LTR recovery
    /// on the very next [`on_encode_frame`](Self::on_encode_frame).
    pub fn on_unrecoverable_loss(&mut self, lost_frame_id: u32) {
        let lost_id = lost_frame_id & FRAME_ID_MASK;

        // Invalidate any PendingAck candidate matching the lost frame.
        for slot in &mut self.slots[..self.slot_count] {
            if slot.state == LtrSlotState::PendingAck && slot.frame_id == lost_id {
                *slot = LtrSlot::default();
            }
        }

        // Ignore stale loss reports for frames already superseded by a newer recovery or good frame.
        if let Some(rec_id) = self.last_recovery_frame_id
            && frame_id_diff(rec_id, lost_id) > 0
        {
            return;
        }
        if let Some(good_id) = self.last_good_frame_id
            && frame_id_diff(good_id, lost_id) > 0
        {
            return;
        }

        self.stats.unrecoverable_losses_reported += 1;
        self.recovery_needed = true;
    }

    /// Computes the encoding directive for the next frame `frame_id` (`24-bit`).
    pub fn on_encode_frame(
        &mut self,
        frame_id: u32,
        now_us: u64,
        scene_cut: bool,
    ) -> EncodeDirective {
        let fid = frame_id & FRAME_ID_MASK;
        self.stats.frames_encoded += 1;

        let is_first_frame = self.last_sent_frame_id.is_none();
        self.last_sent_frame_id = Some(fid);

        // 1. Initial frame or explicit scene cut -> IDR + seed LTR slot.
        if is_first_frame || scene_cut {
            return self.force_idr(fid, now_us);
        }

        // 2. Recovery requested after unrecoverable burst -> prefer newest Confirmed LTR!
        if self.recovery_needed {
            self.recovery_needed = false;
            self.last_recovery_frame_id = Some(fid);
            self.frames_since_ltr_mark = 0;

            if let Some((ref_slot, ref_fid)) = self.newest_valid_confirmed_slot(fid) {
                self.stats.ltr_recoveries += 1;
                let mark_slot = self.pick_promotion_slot(now_us, Some(ref_slot));
                if let Some(s) = mark_slot {
                    self.mark_slot_pending(s as usize, fid, now_us);
                }
                return EncodeDirective::RecoverFromLtr {
                    reference_frame_id: ref_fid,
                    reference_slot: ref_slot as u8,
                    mark_as_ltr_slot: mark_slot,
                };
            }

            // No confirmed LTR anchor exists -> unavoidable IDR fallback.
            self.stats.idr_fallbacks += 1;
            return self.force_idr(fid, now_us);
        }

        // 3. Steady-state P-frame: periodically refresh LTR pool while preserving confirmed anchors.
        self.frames_since_ltr_mark = self.frames_since_ltr_mark.saturating_add(1);
        let needs_pool_fill =
            self.confirmed_count() < self.slot_count && !self.has_fresh_pending(now_us);
        let due_for_refresh = self.config.refresh_interval_frames > 0
            && self.frames_since_ltr_mark >= self.config.refresh_interval_frames;

        let mark_slot = if needs_pool_fill || due_for_refresh {
            let chosen = self.pick_promotion_slot(now_us, None);
            if let Some(s) = chosen {
                self.mark_slot_pending(s as usize, fid, now_us);
                self.frames_since_ltr_mark = 0;
            }
            chosen
        } else {
            None
        };

        EncodeDirective::NormalPFrame {
            mark_as_ltr_slot: mark_slot,
        }
    }

    fn force_idr(&mut self, fid: u32, now_us: u64) -> EncodeDirective {
        self.begin_idr(fid, Some(0), now_us);
        EncodeDirective::ForceIdr {
            mark_as_ltr_slot: Some(0),
        }
    }

    /// A hardware encoder may produce an IDR despite a P-frame directive.
    /// Preserve only the slot actually marked on this output, if any.
    pub fn on_unplanned_idr(&mut self, frame_id: u32, marked_slot: Option<u8>, now_us: u64) {
        let fid = frame_id & FRAME_ID_MASK;
        if self.last_sent_frame_id == Some(fid) {
            self.begin_idr(fid, marked_slot, now_us);
        }
    }

    // An IDR starts a new reference pool. A late ACK for an old pending
    // frame must not resurrect it after the decoder has discarded it.
    fn begin_idr(&mut self, fid: u32, marked_slot: Option<u8>, now_us: u64) {
        self.slots.fill(LtrSlot::default());
        self.last_good_frame_id = None;
        self.last_recovery_frame_id = Some(fid);
        self.frames_since_ltr_mark = 0;
        self.recovery_needed = false;
        self.stats.total_idrs += 1;
        if let Some(slot) = marked_slot.map(usize::from)
            && slot < self.slot_count
        {
            self.mark_slot_pending(slot, fid, now_us);
        }
    }

    fn confirm_slot_for_frame(&mut self, frame_id: u32, now_us: u64) {
        for slot in &mut self.slots[..self.slot_count] {
            if slot.state == LtrSlotState::PendingAck && slot.frame_id == frame_id {
                slot.state = LtrSlotState::Confirmed;
                slot.acked_ts_us = now_us;
                self.stats.ltr_confirmations += 1;
            }
        }
    }

    fn has_fresh_pending(&self, now_us: u64) -> bool {
        self.slots[..self.slot_count].iter().any(|s| {
            s.state == LtrSlotState::PendingAck
                && now_us.saturating_sub(s.marked_ts_us) < self.config.pending_timeout_us
        })
    }

    fn newest_valid_confirmed_slot(&self, current_frame_id: u32) -> Option<(usize, u32)> {
        let mut best: Option<(usize, u32)> = None;
        for (idx, slot) in self.slots[..self.slot_count].iter().enumerate() {
            if slot.state != LtrSlotState::Confirmed {
                continue;
            }
            let age = frame_id_diff(current_frame_id, slot.frame_id);
            if age < 0 {
                continue;
            }
            if self.config.max_reference_age_frames > 0
                && (age as u32) > self.config.max_reference_age_frames
            {
                continue;
            }
            match best {
                None => best = Some((idx, slot.frame_id)),
                Some((_, best_fid)) => {
                    if frame_id_diff(slot.frame_id, best_fid) > 0 {
                        best = Some((idx, slot.frame_id));
                    }
                }
            }
        }
        best
    }

    /// Selects a slot index for promoting a new LTR candidate without ever
    /// evicting `protected_slot` or the sole remaining `Confirmed` anchor.
    fn pick_promotion_slot(&self, now_us: u64, protected_slot: Option<usize>) -> Option<u8> {
        // 1. Prefer any Empty slot.
        for (idx, slot) in self.slots[..self.slot_count].iter().enumerate() {
            if Some(idx) != protected_slot && slot.state == LtrSlotState::Empty {
                return Some(idx as u8);
            }
        }

        // 2. Next prefer the oldest timed-out PendingAck slot.
        let mut oldest_pending: Option<(usize, u64)> = None;
        for (idx, slot) in self.slots[..self.slot_count].iter().enumerate() {
            if Some(idx) == protected_slot || slot.state != LtrSlotState::PendingAck {
                continue;
            }
            let timed_out =
                now_us.saturating_sub(slot.marked_ts_us) >= self.config.pending_timeout_us;
            if timed_out {
                match oldest_pending {
                    None => oldest_pending = Some((idx, slot.marked_ts_us)),
                    Some((_, ts)) if slot.marked_ts_us < ts => {
                        oldest_pending = Some((idx, slot.marked_ts_us));
                    }
                    _ => {}
                }
            }
        }
        if let Some((idx, _)) = oldest_pending {
            return Some(idx as u8);
        }

        // 3. Only evict a confirmed slot if another confirmed slot remains.
        if self.confirmed_count() >= 2 {
            let mut oldest_confirmed: Option<(usize, u32)> = None;
            for (idx, slot) in self.slots[..self.slot_count].iter().enumerate() {
                if Some(idx) == protected_slot || slot.state != LtrSlotState::Confirmed {
                    continue;
                }
                match oldest_confirmed {
                    None => oldest_confirmed = Some((idx, slot.frame_id)),
                    Some((_, old_fid)) => {
                        if frame_id_diff(slot.frame_id, old_fid) < 0 {
                            oldest_confirmed = Some((idx, slot.frame_id));
                        }
                    }
                }
            }
            if let Some((idx, _)) = oldest_confirmed {
                return Some(idx as u8);
            }
        }

        None
    }

    #[inline]
    fn mark_slot_pending(&mut self, slot_idx: usize, frame_id: u32, now_us: u64) {
        self.slots[slot_idx] = LtrSlot {
            state: LtrSlotState::PendingAck,
            frame_id,
            marked_ts_us: now_us,
            acked_ts_us: 0,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_physical_slot_never_aliases_or_evicts_sole_confirmed_anchor() {
        let mut ltr = LtrController::new(LtrConfig {
            slot_count: 1,
            refresh_interval_frames: 2,
            pending_timeout_us: 100,
            max_reference_age_frames: 0,
        });
        assert_eq!(ltr.slots().len(), 1);

        // Initial IDR seeds slot 0.
        assert_eq!(
            ltr.on_encode_frame(10, 1_000, false),
            EncodeDirective::ForceIdr {
                mark_as_ltr_slot: Some(0)
            }
        );
        ltr.on_decoder_ack(10, Some(10), 1_050);
        assert_eq!(ltr.confirmed_count(), 1);

        // Subsequent P-frames past refresh_interval MUST NOT promote or overwrite slot 0.
        for f in 11..=16 {
            assert_eq!(
                ltr.on_encode_frame(f, 2_000 + u64::from(f) * 100, false),
                EncodeDirective::NormalPFrame {
                    mark_as_ltr_slot: None
                }
            );
        }

        // Loss recovers from physical slot 0 WITHOUT promoting over slot 0.
        ltr.on_unrecoverable_loss(16);
        assert_eq!(
            ltr.on_encode_frame(17, 5_000, false),
            EncodeDirective::RecoverFromLtr {
                reference_frame_id: 10,
                reference_slot: 0,
                mark_as_ltr_slot: None,
            }
        );
        assert_eq!(ltr.slots()[0].state, LtrSlotState::Confirmed);
        assert_eq!(ltr.slots()[0].frame_id, 10);
    }

    #[test]
    fn two_physical_slots_keep_indices_in_range_across_lost_promotion_frames() {
        let mut ltr = LtrController::new(LtrConfig {
            slot_count: 4,
            refresh_interval_frames: 1,
            pending_timeout_us: 100,
            max_reference_age_frames: 0,
        });
        // Constrain to 2 physical slots (Codex #5).
        ltr.set_slot_count(2);
        assert_eq!(ltr.slots().len(), 2);

        // Seed and confirm slot 0.
        assert_eq!(
            ltr.on_encode_frame(1, 100, false),
            EncodeDirective::ForceIdr {
                mark_as_ltr_slot: Some(0)
            }
        );
        ltr.on_decoder_ack(1, Some(1), 110);

        // Frame 2 promotes into slot 1; never emits slot >= 2.
        assert_eq!(
            ltr.on_encode_frame(2, 120, false),
            EncodeDirective::NormalPFrame {
                mark_as_ltr_slot: Some(1)
            }
        );

        // Frame 2 (the promotion frame) is lost! Slot 1 clears, slot 0 stays Confirmed.
        ltr.on_unrecoverable_loss(2);
        assert_eq!(ltr.slots()[0].state, LtrSlotState::Confirmed);
        assert_eq!(ltr.slots()[1].state, LtrSlotState::Empty);

        // Recovery uses physical slot 0 and promotes into slot 1 (zero aliasing).
        assert_eq!(
            ltr.on_encode_frame(3, 130, false),
            EncodeDirective::RecoverFromLtr {
                reference_frame_id: 1,
                reference_slot: 0,
                mark_as_ltr_slot: Some(1),
            }
        );

        // If encoder failed to mark slot 1, clear_pending_slot cleans it without touching slot 0.
        ltr.clear_pending_slot(1, 3);
        assert_eq!(ltr.slots()[0].state, LtrSlotState::Confirmed);
        assert_eq!(ltr.slots()[1].state, LtrSlotState::Empty);

        // If native LTR drops out, invalidate_anchors_and_require_idr forces an IDR.
        ltr.invalidate_anchors_and_require_idr();
        assert_eq!(ltr.confirmed_count(), 0);
        assert!(matches!(
            ltr.on_encode_frame(4, 140, false),
            EncodeDirective::ForceIdr { .. }
        ));
    }
}
