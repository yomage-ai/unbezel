//! Fine-grained waits. Windows rounds every timed wait up to its 15.6 ms tick otherwise.
#![allow(unsafe_code)]

use windows_sys::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};

const PERIOD_MS: u32 = 1;

/// Windows counts nested requests itself, so guards may overlap.
#[derive(Debug)]
pub(crate) struct FineTimer(());

impl FineTimer {
    pub(crate) fn acquire() -> Option<Self> {
        // SAFETY: Takes no pointers. Each success is paired with `timeEndPeriod` on drop.
        (unsafe { timeBeginPeriod(PERIOD_MS) } == TIMERR_NOERROR).then_some(Self(()))
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        // SAFETY: Matches the successful request made by `acquire`.
        unsafe { timeEndPeriod(PERIOD_MS) };
    }
}
