//! Cross-platform Media Foundation Long-Term Reference (LTR) slot tracking and output validation.
//!
//! Enforces strict physical slot bounds (zero modulo aliasing) and validates
//! `MFSampleExtension_LongTermReferenceFrameInfo` on every MFT output sample:
//! - Bits `[0..15]`: `LongTermFrameIdx` assigned to this frame, or `0xFFFF` if unmarked.
//! - Bits `[16..31]`: bitmask of LTR indices actually referenced to encode this frame.
//!
//! Any missing or mismatched confirmation disables unreliable native MFT LTR for the session,
//! clears all tracked anchors, and requires a verified IDR keyframe.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

/// Maximum physical LTR slots representable in the 16-bit bitmask of
/// `CODECAPI_AVEncVideoUseLTRFrame` and `MFSampleExtension_LongTermReferenceFrameInfo`.
pub(crate) const MAX_MF_LTR_SLOTS: usize = 16;

/// Sentinel returned in bits `[0..15]` of `MFSampleExtension_LongTermReferenceFrameInfo`
/// when an output frame is not marked as an LTR frame.
pub(crate) const MF_LTR_UNMARKED_IDX: u32 = 0xFFFF;

/// Trust mode `1` ("Trust Until") in bits `[16..31]` of `CODECAPI_AVEncVideoLTRBufferControl`.
pub(crate) const MF_LTR_TRUST_UNTIL_MODE: u32 = 1u32 << 16;

/// Reference-constraint flag `1` in bits `[16..31]` of `CODECAPI_AVEncVideoUseLTRFrame`.
pub(crate) const MF_LTR_USE_CONSTRAINT_FLAG: u32 = 1u32 << 16;

/// Packs `CODECAPI_AVEncVideoLTRBufferControl` (`VT_UI4`: bits `0..15` = max LTR slots,
/// bits `16..31` = trust mode `1`).
pub(crate) const fn encode_ltr_buffer_control(max_slots: u32) -> u32 {
    MF_LTR_TRUST_UNTIL_MODE | (max_slots & 0xFFFF)
}

/// Packs `CODECAPI_AVEncVideoUseLTRFrame` (`VT_UI4`: bits `0..15` = allowed LTR bitmap,
/// bits `16..31` = constraint flag `1`).
pub(crate) const fn encode_use_ltr_frame(slot_idx: u32) -> u32 {
    MF_LTR_USE_CONSTRAINT_FLAG | (1u32 << slot_idx)
}

/// Decoded `MFSampleExtension_LongTermReferenceFrameInfo` output sample attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfLtrFrameInfo {
    /// Confirmed `LongTermFrameIdx` in bits `[0..15]`, or `None` when `0xFFFF` (unmarked).
    pub(crate) marked_idx: Option<u32>,
    /// Bitmask of LTR slots referenced to encode this output frame (bits `[16..31]`).
    pub(crate) used_mask: u16,
}

impl MfLtrFrameInfo {
    /// Decodes a raw `UINT32` `MFSampleExtension_LongTermReferenceFrameInfo` attribute value.
    pub(crate) const fn decode(raw: u32) -> Self {
        let low = raw & 0xFFFF;
        let marked_idx = if low == MF_LTR_UNMARKED_IDX {
            None
        } else {
            Some(low)
        };
        let used_mask = ((raw >> 16) & 0xFFFF) as u16;
        Self {
            marked_idx,
            used_mask,
        }
    }

    /// Encodes `(marked_idx, used_mask)` into the `UINT32` `MFSampleExtension_LongTermReferenceFrameInfo` layout.
    #[cfg(test)]
    pub(crate) const fn encode(marked_idx: Option<u32>, used_mask: u16) -> u32 {
        let low = match marked_idx {
            Some(idx) => idx & 0xFFFF,
            None => MF_LTR_UNMARKED_IDX,
        };
        ((used_mask as u32) << 16) | low
    }
}

/// Per-frame `ICodecAPI` directives planned before `IMFTransform::ProcessInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfLtrPlan {
    /// Whether `CODECAPI_AVEncVideoForceKeyFrame` must be requested on this frame.
    pub(crate) force_idr: bool,
    /// Validated physical slot index (`0..max_slots`) for `CODECAPI_AVEncVideoUseLTRFrame`.
    pub(crate) use_ltr_idx: Option<u32>,
    /// Validated physical slot index (`0..max_slots`) for `CODECAPI_AVEncVideoMarkLTRFrame`.
    pub(crate) mark_ltr_idx: Option<u32>,
}

/// Verified outcome returned after inspecting an encoded MFT or NVENC output sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfLtrOutcome {
    /// `true` only when hardware output metadata confirmed the requested mark slot.
    pub(crate) is_ltr_marked: bool,
    /// `true` when hardware failed to confirm a `mark_ltr` or `use_ltr` directive and native LTR
    /// was permanently disabled for the session.
    pub(crate) reliability_failed: bool,
    /// `true` when any requested recovery / forced IDR was verified (via strict IDR output or
    /// matching hardware used-reference bitmap). `false` means the output frame did NOT satisfy
    /// the requested recovery/IDR and must not be delivered without retrying for a strict IDR.
    pub(crate) recovery_verified: bool,
}

/// Tracks confirmed Media Foundation physical LTR slots and enforces strict output verification.
#[derive(Debug, Clone)]
pub(crate) struct MfLtrTracker {
    ltr_enabled: bool,
    ltr_num_frames: u32,
    ltr_slot_valid: [bool; MAX_MF_LTR_SLOTS],
    require_verified_idr: bool,
}

impl MfLtrTracker {
    /// Creates a tracker initialized with the physical slot count accepted by
    /// `CODECAPI_AVEncVideoLTRBufferControl` (`0` disables native LTR).
    pub(crate) const fn new(probed_slots: u32) -> Self {
        let capped = if probed_slots > MAX_MF_LTR_SLOTS as u32 {
            MAX_MF_LTR_SLOTS as u32
        } else {
            probed_slots
        };
        Self {
            ltr_enabled: capped > 0,
            ltr_num_frames: capped,
            ltr_slot_valid: [false; MAX_MF_LTR_SLOTS],
            require_verified_idr: false,
        }
    }

    /// Returns `true` while native hardware MFT LTR remains enabled and reliable.
    pub(crate) const fn supports_ltr(&self) -> bool {
        self.ltr_enabled && self.ltr_num_frames > 0
    }

    /// Exact physical LTR slot capacity (`0` when disabled).
    pub(crate) const fn max_ltr_slots(&self) -> usize {
        if self.supports_ltr() {
            self.ltr_num_frames as usize
        } else {
            0
        }
    }

    /// Returns `true` when a verified IDR keyframe must still be produced.
    pub(crate) const fn requires_verified_idr(&self) -> bool {
        self.require_verified_idr
    }

    /// Returns `true` if physical slot `slot` currently holds a verified marked anchor.
    #[cfg(test)]
    pub(crate) const fn is_slot_valid(&self, slot: u8) -> bool {
        let idx = slot as usize;
        self.supports_ltr() && idx < self.ltr_num_frames as usize && self.ltr_slot_valid[idx]
    }

    /// Clears tracked anchor state when the MFT is flushed.
    pub(crate) fn on_flush(&mut self) {
        self.ltr_slot_valid = [false; MAX_MF_LTR_SLOTS];
    }

    /// Permanently disables unreliable native MFT LTR, clears all tracked anchors, and arms
    /// `require_verified_idr` when requested.
    pub(crate) fn disable_unreliable_ltr(&mut self, require_idr: bool) {
        self.ltr_enabled = false;
        self.ltr_num_frames = 0;
        self.ltr_slot_valid = [false; MAX_MF_LTR_SLOTS];
        if require_idr {
            self.require_verified_idr = true;
        }
    }

    /// Plans per-frame `ICodecAPI` directives without modulo aliasing.
    ///
    /// - Out-of-range `recover_ltr_slot` (`>= max_ltr_slots`) or unmarked slots fall back cleanly
    ///   to `force_idr = true`.
    /// - Out-of-range `mark_ltr_slot` (`>= max_ltr_slots`) is rejected (`mark_ltr_idx = None`) so
    ///   existing confirmed physical slots are never overwritten/aliased.
    pub(crate) const fn plan_frame(
        &self,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> MfLtrPlan {
        let mut effective_force_idr = force_idr || self.require_verified_idr;
        let mut use_ltr_idx = None;
        if let Some(req_slot) = recover_ltr_slot {
            let idx = req_slot as u32;
            if self.supports_ltr()
                && !effective_force_idr
                && idx < self.ltr_num_frames
                && self.ltr_slot_valid[idx as usize]
            {
                use_ltr_idx = Some(idx);
            } else {
                effective_force_idr = true;
            }
        }
        let mark_ltr_idx = if self.supports_ltr() {
            match mark_ltr_slot {
                Some(slot) if (slot as u32) < self.ltr_num_frames => Some(slot as u32),
                _ => None,
            }
        } else {
            None
        };
        MfLtrPlan {
            force_idr: effective_force_idr,
            use_ltr_idx,
            mark_ltr_idx,
        }
    }

    /// Validates an MFT output sample against the submitted `ICodecAPI` directives and updates
    /// confirmed slot state.
    ///
    /// `actual_is_idr` MUST reflect strict IDR NAL detection (H.264 type `5`; HEVC `19`/`20`,
    /// excluding non-IDR IRAP pictures such as HEVC BLA `16..=18` and CRA `21`).
    pub(crate) fn commit_output(
        &mut self,
        submitted_force_idr: bool,
        submitted_use_ltr: Option<u32>,
        submitted_mark_ltr: Option<u32>,
        actual_is_idr: bool,
        raw_ltr_attr: Option<u32>,
    ) -> MfLtrOutcome {
        let info = raw_ltr_attr.map(MfLtrFrameInfo::decode);

        if actual_is_idr {
            // Every strict IDR resets the DPB; only a slot explicitly confirmed on this IDR may remain.
            self.ltr_slot_valid = [false; MAX_MF_LTR_SLOTS];
            self.require_verified_idr = false;
        } else if submitted_force_idr {
            // MFT ignored `CODECAPI_AVEncVideoForceKeyFrame` (emitted a P-frame or non-IDR CRA/BLA).
            // Never accept an unverified non-IDR frame as forced-IDR recovery, and invalidate any
            // requested mark slot so no stale anchor can survive.
            self.require_verified_idr = true;
            if let Some(mark_idx) = submitted_mark_ltr
                && (mark_idx as usize) < MAX_MF_LTR_SLOTS
            {
                self.ltr_slot_valid[mark_idx as usize] = false;
            }
            return MfLtrOutcome {
                is_ltr_marked: false,
                reliability_failed: false,
                recovery_verified: false,
            };
        }

        // 1. Validate recovery directive (`CODECAPI_AVEncVideoUseLTRFrame`).
        if let Some(req_idx) = submitted_use_ltr {
            let expected_bit = 1u16.checked_shl(req_idx).unwrap_or(0);
            let use_confirmed = actual_is_idr
                || (expected_bit != 0 && info.is_some_and(|f| f.used_mask == expected_bit));
            if !use_confirmed {
                self.disable_unreliable_ltr(true);
                return MfLtrOutcome {
                    is_ltr_marked: false,
                    reliability_failed: true,
                    recovery_verified: false,
                };
            }
        }

        // 2. Validate mark directive (`CODECAPI_AVEncVideoMarkLTRFrame`).
        if let Some(mark_idx) = submitted_mark_ltr {
            let mark_confirmed = self.supports_ltr()
                && mark_idx < self.ltr_num_frames
                && info.is_some_and(|f| f.marked_idx == Some(mark_idx));
            if mark_confirmed {
                self.ltr_slot_valid[mark_idx as usize] = true;
                return MfLtrOutcome {
                    is_ltr_marked: true,
                    reliability_failed: false,
                    recovery_verified: true,
                };
            }
            // Missing attribute, `0xFFFF` unmarked, or mismatched `LongTermFrameIdx`:
            // refuse to claim the slot, clear all tracked anchors, disable unreliable native LTR,
            // and require a verified IDR.
            self.disable_unreliable_ltr(true);
            return MfLtrOutcome {
                is_ltr_marked: false,
                reliability_failed: true,
                recovery_verified: true,
            };
        }

        MfLtrOutcome {
            is_ltr_marked: false,
            reliability_failed: false,
            recovery_verified: true,
        }
    }
}

/// Maximum physical LTR slots tracked by Direct NVIDIA NVENC (`nvEncodeAPI64.dll`).
pub(crate) const MAX_NVENC_LTR_SLOTS: usize = 4;

/// Per-frame Direct NVENC LTR directives planned before `nvEncEncodePicture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NvencLtrPlan {
    /// Whether `NV_ENC_PIC_FLAG_FORCEIDR` must be set on this frame.
    pub(crate) force_idr: bool,
    /// Validated `(physical_slot_idx, trusted_timestamp_us)` for `ltrUseFrames` + RFI.
    pub(crate) use_ltr: Option<(u32, u64)>,
    /// Validated physical slot index (`0..max_slots`) for `ltrMarkFrame`.
    pub(crate) mark_ltr_idx: Option<u32>,
}

/// Cross-platform Direct NVENC LTR slot tracker verifying `NV_ENC_LOCK_BITSTREAM` output
/// confirmation (`pictureType`, `ltrFrame`, `ltrFrameIdx`, `ltrFrameBitmap`) and strict IDR NALs.
#[derive(Debug, Clone)]
pub(crate) struct NvencLtrTracker {
    ltr_enabled: bool,
    ltr_num_frames: u32,
    ltr_slot_timestamps: [Option<u64>; MAX_NVENC_LTR_SLOTS],
    require_verified_idr: bool,
}

impl NvencLtrTracker {
    /// Creates a Direct NVENC LTR tracker initialized with `probed_slots` (`0..=4`).
    pub(crate) const fn new(probed_slots: u32) -> Self {
        let capped = if probed_slots > MAX_NVENC_LTR_SLOTS as u32 {
            MAX_NVENC_LTR_SLOTS as u32
        } else {
            probed_slots
        };
        Self {
            ltr_enabled: capped > 0,
            ltr_num_frames: capped,
            ltr_slot_timestamps: [None; MAX_NVENC_LTR_SLOTS],
            require_verified_idr: false,
        }
    }

    /// Returns `true` while Direct NVENC native LTR remains enabled and reliable.
    pub(crate) const fn supports_ltr(&self) -> bool {
        self.ltr_enabled && self.ltr_num_frames > 0
    }

    /// Exact physical LTR slot capacity (`0` when disabled).
    pub(crate) const fn max_ltr_slots(&self) -> usize {
        if self.supports_ltr() {
            self.ltr_num_frames as usize
        } else {
            0
        }
    }

    /// Returns `true` when a verified strict IDR keyframe must still be produced.
    pub(crate) const fn requires_verified_idr(&self) -> bool {
        self.require_verified_idr
    }

    /// Returns the confirmed timestamp stored in `slot`, if any.
    #[cfg(test)]
    pub(crate) const fn slot_timestamp(&self, slot: u8) -> Option<u64> {
        let idx = slot as usize;
        if self.supports_ltr() && idx < self.ltr_num_frames as usize {
            self.ltr_slot_timestamps[idx]
        } else {
            None
        }
    }

    /// Resets tracked anchor timestamps on session flush/reconfigure.
    pub(crate) fn on_flush(&mut self) {
        self.ltr_slot_timestamps = [None; MAX_NVENC_LTR_SLOTS];
    }

    /// Disables unreliable native NVENC LTR, clears all tracked anchors, and arms verified IDR.
    pub(crate) fn disable_unreliable_ltr(&mut self, require_idr: bool) {
        self.ltr_enabled = false;
        self.ltr_num_frames = 0;
        self.ltr_slot_timestamps = [None; MAX_NVENC_LTR_SLOTS];
        if require_idr {
            self.require_verified_idr = true;
        }
    }

    /// Plans per-frame NVENC LTR directives with strict slot bounds (zero modulo aliasing).
    pub(crate) const fn plan_frame(
        &self,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> NvencLtrPlan {
        let mut effective_force_idr = force_idr || self.require_verified_idr;
        let mut use_ltr = None;
        if let Some(req_slot) = recover_ltr_slot {
            let idx = req_slot as u32;
            if self.supports_ltr() && !effective_force_idr && idx < self.ltr_num_frames {
                if let Some(trusted_ts) = self.ltr_slot_timestamps[idx as usize] {
                    use_ltr = Some((idx, trusted_ts));
                } else {
                    effective_force_idr = true;
                }
            } else {
                effective_force_idr = true;
            }
        }
        let mark_ltr_idx = if self.supports_ltr() {
            match mark_ltr_slot {
                Some(slot) if (slot as u32) < self.ltr_num_frames => Some(slot as u32),
                _ => None,
            }
        } else {
            None
        };
        NvencLtrPlan {
            force_idr: effective_force_idr,
            use_ltr,
            mark_ltr_idx,
        }
    }

    /// Validates `NV_ENC_LOCK_BITSTREAM` hardware output (`ltrFrame`, `ltrFrameIdx`,
    /// `ltrFrameBitmap`, and strict IDR verification) against the submitted directives.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_output(
        &mut self,
        submitted_force_idr: bool,
        submitted_use_ltr: Option<u32>,
        submitted_mark_ltr: Option<u32>,
        actual_is_idr: bool,
        lock_ltr_frame: bool,
        lock_ltr_frame_idx: u32,
        lock_ltr_frame_bitmap: u32,
        enc_ts: u64,
    ) -> MfLtrOutcome {
        if actual_is_idr {
            self.ltr_slot_timestamps = [None; MAX_NVENC_LTR_SLOTS];
            self.require_verified_idr = false;
        } else if submitted_force_idr {
            self.require_verified_idr = true;
            if let Some(mark_idx) = submitted_mark_ltr
                && (mark_idx as usize) < MAX_NVENC_LTR_SLOTS
            {
                self.ltr_slot_timestamps[mark_idx as usize] = None;
            }
            return MfLtrOutcome {
                is_ltr_marked: false,
                reliability_failed: false,
                recovery_verified: false,
            };
        }

        if let Some(req_idx) = submitted_use_ltr {
            let expected_bitmap = 1u32.checked_shl(req_idx).unwrap_or(0);
            let use_confirmed = actual_is_idr
                || (expected_bitmap != 0 && lock_ltr_frame_bitmap == expected_bitmap);
            if !use_confirmed {
                self.disable_unreliable_ltr(true);
                return MfLtrOutcome {
                    is_ltr_marked: false,
                    reliability_failed: true,
                    recovery_verified: false,
                };
            }
        }

        if let Some(mark_idx) = submitted_mark_ltr {
            let mark_confirmed = self.supports_ltr()
                && mark_idx < self.ltr_num_frames
                && lock_ltr_frame
                && lock_ltr_frame_idx == mark_idx;
            if mark_confirmed {
                self.ltr_slot_timestamps[mark_idx as usize] = Some(enc_ts);
                return MfLtrOutcome {
                    is_ltr_marked: true,
                    reliability_failed: false,
                    recovery_verified: true,
                };
            }
            // Hardware did not confirm `ltrFrame == 1 && ltrFrameIdx == mark_idx`:
            // never store a phantom timestamp or claim `is_ltr = true`.
            self.disable_unreliable_ltr(true);
            return MfLtrOutcome {
                is_ltr_marked: false,
                reliability_failed: true,
                recovery_verified: true,
            };
        }

        MfLtrOutcome {
            is_ltr_marked: false,
            reliability_failed: false,
            recovery_verified: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_slot_cap_rejects_out_of_range_without_aliasing_confirmed_slot_zero() {
        let mut tracker = MfLtrTracker::new(1);
        assert!(tracker.supports_ltr());
        assert_eq!(tracker.max_ltr_slots(), 1);

        // Mark slot 0 on initial IDR and confirm via `MFSampleExtension_LongTermReferenceFrameInfo`.
        let p0 = tracker.plan_frame(true, Some(0), None);
        assert_eq!(
            p0,
            MfLtrPlan {
                force_idr: true,
                use_ltr_idx: None,
                mark_ltr_idx: Some(0),
            }
        );
        let o0 = tracker.commit_output(
            true,
            None,
            Some(0),
            true,
            Some(MfLtrFrameInfo::encode(Some(0), 0)),
        );
        assert_eq!(
            o0,
            MfLtrOutcome {
                is_ltr_marked: true,
                reliability_failed: false,
                recovery_verified: true,
            }
        );
        assert!(tracker.is_slot_valid(0));

        // Out-of-range mark for logical slot 1 MUST NOT alias onto physical slot 0.
        let p1 = tracker.plan_frame(false, Some(1), None);
        assert_eq!(
            p1,
            MfLtrPlan {
                force_idr: false,
                use_ltr_idx: None,
                mark_ltr_idx: None,
            }
        );
        let o1 = tracker.commit_output(false, None, None, false, None);
        assert!(!o1.is_ltr_marked);
        assert!(!o1.reliability_failed);
        assert!(tracker.supports_ltr());
        assert!(tracker.is_slot_valid(0));

        // Out-of-range recovery for logical slot 1 MUST fall back to IDR instead of aliasing slot 0.
        let p2 = tracker.plan_frame(false, None, Some(1));
        assert_eq!(
            p2,
            MfLtrPlan {
                force_idr: true,
                use_ltr_idx: None,
                mark_ltr_idx: None,
            }
        );

        // In-range recovery for confirmed slot 0 uses `CODECAPI_AVEncVideoUseLTRFrame` bit 0.
        let p3 = tracker.plan_frame(false, None, Some(0));
        assert_eq!(
            p3,
            MfLtrPlan {
                force_idr: false,
                use_ltr_idx: Some(0),
                mark_ltr_idx: None,
            }
        );
        assert_eq!(encode_use_ltr_frame(0), (1u32 << 16) | 1u32);
        let o3 = tracker.commit_output(
            false,
            Some(0),
            None,
            false,
            Some(MfLtrFrameInfo::encode(None, 1u16 << 0)),
        );
        assert_eq!(
            o3,
            MfLtrOutcome {
                is_ltr_marked: false,
                reliability_failed: false,
                recovery_verified: true,
            }
        );
        assert!(tracker.supports_ltr());
        assert!(tracker.is_slot_valid(0));
    }

    #[test]
    fn two_slot_cap_tracks_both_slots_and_rejects_slot_two() {
        let mut tracker = MfLtrTracker::new(2);
        assert!(tracker.supports_ltr());
        assert_eq!(tracker.max_ltr_slots(), 2);

        // Confirm slot 0 on IDR, then slot 1 on a P-frame.
        let _ = tracker.commit_output(
            true,
            None,
            Some(0),
            true,
            Some(MfLtrFrameInfo::encode(Some(0), 0)),
        );
        let p_mark1 = tracker.plan_frame(false, Some(1), None);
        assert_eq!(p_mark1.mark_ltr_idx, Some(1));
        let o_mark1 = tracker.commit_output(
            false,
            None,
            Some(1),
            false,
            Some(MfLtrFrameInfo::encode(Some(1), 0)),
        );
        assert!(o_mark1.is_ltr_marked);
        assert!(tracker.is_slot_valid(0));
        assert!(tracker.is_slot_valid(1));

        // Slot 2 is out of range: must NOT mark or alias slot 0, and recovery must force IDR.
        let p_oob = tracker.plan_frame(false, Some(2), Some(2));
        assert!(p_oob.force_idr);
        assert_eq!(p_oob.use_ltr_idx, None);
        assert_eq!(p_oob.mark_ltr_idx, None);

        // Slot 1 recovery works with bit 1 confirmed in upper 16 bits.
        let p_rec1 = tracker.plan_frame(false, None, Some(1));
        assert!(!p_rec1.force_idr);
        assert_eq!(p_rec1.use_ltr_idx, Some(1));
        assert_eq!(encode_use_ltr_frame(1), (1u32 << 16) | (1u32 << 1));
        let o_rec1 = tracker.commit_output(
            false,
            Some(1),
            None,
            false,
            Some(MfLtrFrameInfo::encode(None, 1u16 << 1)),
        );
        assert!(o_rec1.recovery_verified);
        assert!(!o_rec1.reliability_failed);
    }

    #[test]
    fn missing_or_mismatched_mark_attribute_disables_ltr_and_requires_verified_idr() {
        for bad_attr in [
            None,
            Some(MfLtrFrameInfo::encode(None, 0)), // 0xFFFF unmarked
            Some(MfLtrFrameInfo::encode(Some(0), 0)), // requested slot 1, driver returned slot 0
        ] {
            let mut tracker = MfLtrTracker::new(2);
            // First establish confirmed slot 0.
            let o0 = tracker.commit_output(
                true,
                None,
                Some(0),
                true,
                Some(MfLtrFrameInfo::encode(Some(0), 0)),
            );
            assert!(o0.is_ltr_marked);
            assert!(tracker.is_slot_valid(0));

            // Now request marking slot 1 on a P-frame, but driver fails to confirm it.
            let p1 = tracker.plan_frame(false, Some(1), None);
            assert_eq!(p1.mark_ltr_idx, Some(1));
            let o1 = tracker.commit_output(false, None, Some(1), false, bad_attr);
            assert!(!o1.is_ltr_marked);
            assert!(o1.reliability_failed);
            assert!(o1.recovery_verified);
            assert!(!tracker.supports_ltr());
            assert_eq!(tracker.max_ltr_slots(), 0);
            assert!(!tracker.is_slot_valid(0));
            assert!(!tracker.is_slot_valid(1));
            assert!(tracker.requires_verified_idr());

            // Subsequent frame must force a verified IDR with no LTR directives.
            let p2 = tracker.plan_frame(false, Some(0), None);
            assert_eq!(
                p2,
                MfLtrPlan {
                    force_idr: true,
                    use_ltr_idx: None,
                    mark_ltr_idx: None,
                }
            );
            // Once an actual IDR is emitted, `requires_verified_idr` clears.
            let o2 = tracker.commit_output(true, None, None, true, None);
            assert!(!o2.is_ltr_marked);
            assert!(!o2.reliability_failed);
            assert!(!tracker.requires_verified_idr());
        }
    }

    #[test]
    fn missing_or_wrong_use_ltr_bitmap_fails_recovery_disables_ltr_and_requires_idr() {
        for bad_attr in [
            None,
            Some(MfLtrFrameInfo::encode(None, 0)), // no LTR bit set in upper 16 bits
            Some(MfLtrFrameInfo::encode(None, 1u16 << 0)), // requested slot 1, used slot 0
            Some(MfLtrFrameInfo::encode(None, (1u16 << 0) | (1u16 << 1))), // extra unrequested slot bit
        ] {
            let mut tracker = MfLtrTracker::new(2);
            let _ = tracker.commit_output(
                true,
                None,
                Some(0),
                true,
                Some(MfLtrFrameInfo::encode(Some(0), 0)),
            );
            let _ = tracker.commit_output(
                false,
                None,
                Some(1),
                false,
                Some(MfLtrFrameInfo::encode(Some(1), 0)),
            );

            let p_rec = tracker.plan_frame(false, Some(0), Some(1));
            assert_eq!(p_rec.use_ltr_idx, Some(1));
            assert_eq!(p_rec.mark_ltr_idx, Some(0));

            let outcome = tracker.commit_output(false, Some(1), Some(0), false, bad_attr);
            assert!(!outcome.recovery_verified);
            assert!(outcome.reliability_failed);
            assert!(!outcome.is_ltr_marked);
            assert!(!tracker.supports_ltr());
            assert_eq!(tracker.max_ltr_slots(), 0);
            assert!(!tracker.is_slot_valid(0));
            assert!(!tracker.is_slot_valid(1));
            assert!(tracker.requires_verified_idr());
        }
    }

    #[test]
    fn use_ltr_satisfied_by_actual_idr_output_without_attribute_is_verified() {
        let mut tracker = MfLtrTracker::new(2);
        let _ = tracker.commit_output(
            true,
            None,
            Some(0),
            true,
            Some(MfLtrFrameInfo::encode(Some(0), 0)),
        );

        let p_rec = tracker.plan_frame(false, None, Some(0));
        assert_eq!(p_rec.use_ltr_idx, Some(0));
        // MFT chose to emit an actual IDR instead of an LTR P-frame: recovery is verified,
        // old slot 0 is cleared by IDR, and LTR stays healthy when no mark was requested.
        let outcome = tracker.commit_output(false, Some(0), None, true, None);
        assert!(outcome.recovery_verified);
        assert!(!outcome.reliability_failed);
        assert!(!outcome.is_ltr_marked);
        assert!(tracker.supports_ltr());
        assert!(!tracker.is_slot_valid(0));
        assert!(!tracker.requires_verified_idr());
    }

    #[test]
    fn buffer_control_and_frame_info_bit_packing_matches_mf_spec() {
        assert_eq!(encode_ltr_buffer_control(4), 0x0001_0004);
        assert_eq!(encode_ltr_buffer_control(1), 0x0001_0001);
        assert_eq!(encode_use_ltr_frame(0), 0x0001_0001);
        assert_eq!(encode_use_ltr_frame(3), 0x0001_0008);

        let decoded = MfLtrFrameInfo::decode(0x0004_0002);
        assert_eq!(decoded.marked_idx, Some(2));
        assert_eq!(decoded.used_mask, 0x0004);

        let unmarked = MfLtrFrameInfo::decode(0x0002_FFFF);
        assert_eq!(unmarked.marked_idx, None);
        assert_eq!(unmarked.used_mask, 0x0002);
    }

    #[test]
    fn initial_idr_missing_mark_attribute_disables_ltr_and_never_claims_slot() {
        let mut tracker = MfLtrTracker::new(4);
        let p0 = tracker.plan_frame(true, Some(0), None);
        assert!(p0.force_idr);
        assert_eq!(p0.mark_ltr_idx, Some(0));

        // Driver emitted an actual IDR but omitted `MFSampleExtension_LongTermReferenceFrameInfo`.
        let o0 = tracker.commit_output(true, None, Some(0), true, None);
        assert!(!o0.is_ltr_marked);
        assert!(o0.reliability_failed);
        assert!(o0.recovery_verified);
        assert!(!tracker.supports_ltr());
        assert_eq!(tracker.max_ltr_slots(), 0);
        assert!(!tracker.is_slot_valid(0));
        assert!(tracker.requires_verified_idr());
    }

    #[test]
    fn combined_use_and_mark_validates_both_halves_independently() {
        let mut tracker = MfLtrTracker::new(2);
        let _ = tracker.commit_output(
            true,
            None,
            Some(0),
            true,
            Some(MfLtrFrameInfo::encode(Some(0), 0)),
        );

        // Both use(0) and mark(1) confirmed -> both succeed and slot 1 becomes valid.
        let p1 = tracker.plan_frame(false, Some(1), Some(0));
        assert_eq!(p1.use_ltr_idx, Some(0));
        assert_eq!(p1.mark_ltr_idx, Some(1));
        let o1 = tracker.commit_output(
            false,
            Some(0),
            Some(1),
            false,
            Some(MfLtrFrameInfo::encode(Some(1), 1u16 << 0)),
        );
        assert!(o1.recovery_verified);
        assert!(o1.is_ltr_marked);
        assert!(!o1.reliability_failed);
        assert!(tracker.is_slot_valid(0));
        assert!(tracker.is_slot_valid(1));

        // use(1) confirmed in upper 16 bits, but mark(0) returned 0xFFFF unmarked ->
        // recovery frame is valid, mark is NOT claimed, LTR disabled, and verified IDR required.
        let o2 = tracker.commit_output(
            false,
            Some(1),
            Some(0),
            false,
            Some(MfLtrFrameInfo::encode(None, 1u16 << 1)),
        );
        assert!(o2.recovery_verified);
        assert!(!o2.is_ltr_marked);
        assert!(o2.reliability_failed);
        assert!(!tracker.supports_ltr());
        assert_eq!(tracker.max_ltr_slots(), 0);
        assert!(tracker.requires_verified_idr());
    }

    #[test]
    fn ignored_force_idr_or_hevc_cra_never_passes_recovery_verification() {
        let mut tracker = MfLtrTracker::new(2);

        // Recovery targeting unmarked slot 1 converts to forced IDR.
        let plan = tracker.plan_frame(false, Some(0), Some(1));
        assert!(plan.force_idr);
        assert_eq!(plan.use_ltr_idx, None);

        // Case 1: MFT ignores ForceKeyFrame and emits a P-frame (`actual_is_idr = false`).
        let p_frame_bytes = [0u8, 0, 0, 1, 0x02, 0x01, 0x10]; // HEVC TRAIL_R (type 1)
        let is_idr_p = crate::nalu::annex_b_has_strict_idr(crate::types::VideoCodec::Hevc, &p_frame_bytes);
        assert!(!is_idr_p);
        let o_p = tracker.commit_output(plan.force_idr, None, plan.mark_ltr_idx, is_idr_p, None);
        assert!(
            !o_p.recovery_verified,
            "ignored force-IDR emitting P-frame must report recovery_verified=false"
        );
        assert!(!o_p.is_ltr_marked);
        assert!(tracker.requires_verified_idr());

        // Case 2: MFT emits HEVC CRA (`nal_type = 21`, header byte `21 << 1 = 0x2A`) or BLA (`16..=18`):
        // CRA/BLA are generic IRAP pictures, NOT strict IDR -> must NOT satisfy verified IDR recovery!
        for irap_nal_type in [16u8, 17, 18, 21] {
            let cra_bytes = [0u8, 0, 0, 1, irap_nal_type << 1, 0x01, 0xAA];
            let actual_idr =
                crate::nalu::annex_b_has_strict_idr(crate::types::VideoCodec::Hevc, &cra_bytes);
            assert!(
                !actual_idr,
                "HEVC NAL type {irap_nal_type} must not be treated as strict IDR"
            );
            let o_cra = tracker.commit_output(true, None, None, actual_idr, None);
            assert!(!o_cra.recovery_verified);
            assert!(tracker.requires_verified_idr());
        }

        // Case 3: Strict HEVC IDR (`IDR_W_RADL = 19`, `0x26`) verifies recovery and clears flag.
        let idr_bytes = [0u8, 0, 0, 1, 19 << 1, 0x01, 0xBB];
        let actual_idr =
            crate::nalu::annex_b_has_strict_idr(crate::types::VideoCodec::Hevc, &idr_bytes);
        assert!(actual_idr);
        let o_idr = tracker.commit_output(true, None, None, actual_idr, None);
        assert!(o_idr.recovery_verified);
        assert!(!tracker.requires_verified_idr());
    }

    #[test]
    fn nvenc_tracker_requires_lock_bitstream_confirmation_and_rejects_unconfirmed_marks_or_recovery()
    {
        // 1. Confirmed mark + confirmed recovery succeeds without IDR fallback.
        let mut ok_tracker = NvencLtrTracker::new(2);
        assert_eq!(ok_tracker.max_ltr_slots(), 2);
        let p0 = ok_tracker.plan_frame(true, Some(0), None);
        assert!(p0.force_idr);
        assert_eq!(p0.mark_ltr_idx, Some(0));
        let o0 = ok_tracker.commit_output(true, None, Some(0), true, true, 0, 0, 100);
        assert!(o0.is_ltr_marked);
        assert!(o0.recovery_verified);
        assert_eq!(ok_tracker.slot_timestamp(0), Some(100));

        // Out-of-range slot 2 is rejected cleanly without aliasing slot 0.
        let p_oob = ok_tracker.plan_frame(false, Some(2), Some(2));
        assert!(p_oob.force_idr);
        assert_eq!(p_oob.use_ltr, None);
        assert_eq!(p_oob.mark_ltr_idx, None);

        // Confirmed recovery from slot 0 via matching `ltr_frame_bitmap == (1 << 0)`.
        let p_rec = ok_tracker.plan_frame(false, None, Some(0));
        assert!(!p_rec.force_idr);
        assert_eq!(p_rec.use_ltr, Some((0, 100)));
        let o_rec = ok_tracker.commit_output(false, Some(0), None, false, false, 0, 1u32 << 0, 200);
        assert!(o_rec.recovery_verified);
        assert!(!o_rec.reliability_failed);
        assert!(ok_tracker.supports_ltr());

        // 2. Unconfirmed mark (`ltrFrame == 0` or mismatched `ltrFrameIdx`) MUST NOT claim `is_ltr`
        //    or retain stale slot timestamp, and must disable unreliable LTR + require verified IDR.
        for (lock_flag, lock_idx) in [(false, 0u32), (true, 1u32)] {
            let mut tracker = NvencLtrTracker::new(2);
            let _ = tracker.commit_output(true, None, Some(0), true, true, 0, 0, 100);
            assert_eq!(tracker.slot_timestamp(0), Some(100));

            let o_bad =
                tracker.commit_output(false, None, Some(0), false, lock_flag, lock_idx, 0, 300);
            assert!(!o_bad.is_ltr_marked);
            assert!(o_bad.reliability_failed);
            assert!(!tracker.supports_ltr());
            assert_eq!(tracker.max_ltr_slots(), 0);
            assert_eq!(tracker.slot_timestamp(0), None);
            assert!(tracker.requires_verified_idr());
        }

        // 3. Unconfirmed recovery (`ltrFrameBitmap` wrong/zero on non-IDR) fails recovery & disables LTR.
        for bad_bitmap in [0u32, 1u32 << 1, (1u32 << 0) | (1u32 << 1)] {
            let mut tracker = NvencLtrTracker::new(2);
            let _ = tracker.commit_output(true, None, Some(0), true, true, 0, 0, 100);
            let o_bad_rec =
                tracker.commit_output(false, Some(0), None, false, false, 0, bad_bitmap, 400);
            assert!(!o_bad_rec.recovery_verified);
            assert!(o_bad_rec.reliability_failed);
            assert!(!tracker.supports_ltr());
            assert!(tracker.requires_verified_idr());
        }

        // 4. Ignored force-IDR on NVENC returns `recovery_verified = false`.
        let mut idr_tracker = NvencLtrTracker::new(2);
        let o_no_idr = idr_tracker.commit_output(true, None, Some(0), false, false, 0, 0, 500);
        assert!(!o_no_idr.recovery_verified);
        assert!(!o_no_idr.is_ltr_marked);
        assert!(idr_tracker.requires_verified_idr());
    }
}
