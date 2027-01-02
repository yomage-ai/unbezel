//! Per-output DXGI Desktop Duplication ownership serialization and transient handover retry.
//!
//! Windows DXGI permits at most **one** active `IDXGIOutputDuplication` instance per physical
//! `IDXGIOutput` within a single process; a second overlapping `IDXGIOutput1::DuplicateOutput`
//! call returns `E_INVALIDARG (0x80070057)` (`-2_147_024_809`).
//!
//! During rapid stream handover (for example, cancelling an unconfirmed speculative prewarm whose
//! sender thread is still initializing NVENC/Media Foundation and immediately starting a deliberate
//! stream, or reattaching right after `IUnknown::Release()` while DWM finalizes kernel teardown),
//! [`DxgiOutputLeaseRegistry`] and [`retry_duplicate_output_on_handover`] serialize per-output
//! ownership and absorb brief teardown overlap without penalizing `E_ACCESSDENIED (0x80070005)`
//! Secure Desktop fallback.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::error::{HwError, HwResult};

type CaptureCancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

thread_local! {
    static CAPTURE_CANCEL_HOOK: RefCell<Option<CaptureCancelCheck>> = const { RefCell::new(None) };
}

struct CaptureCancelScopeGuard(Option<CaptureCancelCheck>);

impl Drop for CaptureCancelScopeGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        CAPTURE_CANCEL_HOOK.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Runs `f` with a thread-scoped cancellation predicate observed by blocking hardware capture
/// handover waits (such as Windows DXGI per-output duplication handover).
pub fn with_capture_cancel_hook<T>(is_cancelled: CaptureCancelCheck, f: impl FnOnce() -> T) -> T {
    let prev = CAPTURE_CANCEL_HOOK.with(|slot| slot.borrow_mut().replace(is_cancelled));
    let _guard = CaptureCancelScopeGuard(prev);
    f()
}

pub(crate) fn is_capture_cancelled() -> bool {
    CAPTURE_CANCEL_HOOK.with(|slot| slot.borrow().as_ref().is_some_and(|check| check()))
}

/// Win32 `E_INVALIDARG` (`0x80070057` as signed `HRESULT`), returned by
/// `IDXGIOutput1::DuplicateOutput` when the calling process already holds an active duplication
/// on the same output (or DWM has not yet finished releasing a just-dropped duplication).
pub(crate) const WIN_E_INVALIDARG: i32 = -2_147_024_809_i32;

/// Win32 `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` (`0x887A0022` as signed `HRESULT`), transiently
/// returned when desktop duplication resources are cycling during handover.
pub(crate) const WIN_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: i32 = -2_005_270_494_i32;

/// Handover wait budget for a newly created `WinDxgiCaptureSource::start()` call.
///
/// Covers retiring sender threads unwinding out of ~100 ms hardware encoder setup plus DWM release
/// slack, while staying well within interactive stream startup budgets.
pub(crate) const DXGI_INITIAL_START_HANDOVER_BUDGET: Duration = Duration::from_millis(450);

/// Short handover budget for mid-stream `try_reattach()` / Secure Desktop recovery probes so
/// fallback frame pacing never stalls when a second concurrent viewer legitimately owns DXGI.
pub(crate) const DXGI_REATTACH_HANDOVER_BUDGET: Duration = Duration::from_millis(20);

const DXGI_RETRY_BACKOFF: Duration = Duration::from_millis(10);
const DXGI_CANCEL_POLL_SLICE: Duration = Duration::from_millis(20);

struct OutputSlot {
    occupied: Mutex<bool>,
    cvar: Condvar,
}

impl OutputSlot {
    const fn new() -> Self {
        Self {
            occupied: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }
}

/// Process-wide per-output lease registry keyed by canonical desktop origin `(left, top)`.
#[derive(Default)]
pub(crate) struct DxgiOutputLeaseRegistry {
    slots: Mutex<HashMap<(i32, i32), Arc<OutputSlot>>>,
}

/// RAII guard holding exclusive in-process DXGI duplication ownership for one desktop output.
///
/// Must be declared **after** `IDXGIOutputDuplication` and its owning `ID3D11Device` inside
/// `DxgiCaptureInner` so COM teardown completes strictly before waiting threads wake.
pub(crate) struct DxgiOutputLeaseGuard {
    slot: Arc<OutputSlot>,
}

impl Drop for DxgiOutputLeaseGuard {
    fn drop(&mut self) {
        let mut occupied = self
            .slot
            .occupied
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *occupied = false;
        drop(occupied);
        self.slot.cvar.notify_all();
    }
}

impl DxgiOutputLeaseRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn slot_for(&self, output_origin: (i32, i32)) -> Arc<OutputSlot> {
        let mut map = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(output_origin)
                .or_insert_with(|| Arc::new(OutputSlot::new())),
        )
    }

    /// Attempts to claim `output_origin` without waiting.
    pub(crate) fn try_acquire(&self, output_origin: (i32, i32)) -> Option<DxgiOutputLeaseGuard> {
        let slot = self.slot_for(output_origin);
        let mut occupied = slot.occupied.lock().unwrap_or_else(PoisonError::into_inner);
        if *occupied {
            return None;
        }
        *occupied = true;
        drop(occupied);
        Some(DxgiOutputLeaseGuard { slot })
    }

    /// Waits up to `budget` for a retiring in-process capture on `output_origin` to drop its
    /// duplication lease, aborting promptly if the calling sender worker is cancelled.
    ///
    /// If another active stream in this process continues holding `output_origin` past `budget`,
    /// returns [`HwError::Capture`] rather than [`HwError::Unsupported`] so multi-monitor Windows
    /// hosts never silently degrade to an uncropped full-virtual-desktop `BitBlt` fallback.
    pub(crate) fn acquire_with_budget(
        &self,
        output_origin: (i32, i32),
        budget: Duration,
    ) -> HwResult<DxgiOutputLeaseGuard> {
        let slot = self.slot_for(output_origin);
        let deadline = Instant::now() + budget;
        let mut occupied = slot.occupied.lock().unwrap_or_else(PoisonError::into_inner);
        while *occupied {
            if is_capture_cancelled() {
                return Err(HwError::Capture("capture start cancelled".to_owned()));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(DXGI_CANCEL_POLL_SLICE);
            let (next, _) = slot
                .cvar
                .wait_timeout(occupied, slice)
                .unwrap_or_else(PoisonError::into_inner);
            occupied = next;
        }
        if is_capture_cancelled() {
            return Err(HwError::Capture("capture start cancelled".to_owned()));
        }
        if *occupied {
            return Err(HwError::Capture(format!(
                "DXGI output at ({}, {}) is already duplicated by another active stream in this process",
                output_origin.0, output_origin.1
            )));
        }
        *occupied = true;
        drop(occupied);
        Ok(DxgiOutputLeaseGuard { slot })
    }
}

/// Returns the process-global DXGI output duplication lease registry.
pub(crate) fn global_dxgi_output_leases() -> &'static DxgiOutputLeaseRegistry {
    static REGISTRY: OnceLock<DxgiOutputLeaseRegistry> = OnceLock::new();
    REGISTRY.get_or_init(DxgiOutputLeaseRegistry::new)
}

/// Returns `true` when `err` is a transient DXGI duplication handover conflict
/// (`E_INVALIDARG / 0x80070057` or `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE / 0x887A0022`), and `false`
/// for immediate errors such as `E_ACCESSDENIED (0x80070005)` on Secure Desktop.
pub(crate) fn is_transient_dxgi_duplicate_busy_error(err: &HwError) -> bool {
    match err {
        HwError::Backend { code, message } => {
            *code == WIN_E_INVALIDARG
                || *code == WIN_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
                || message.contains("0x80070057")
                || message.contains("0x887A0022")
                || message.contains("0x887a0022")
        }
        _ => false,
    }
}

/// Executes `attempt_open` and, on transient `E_INVALIDARG (0x80070057)` /
/// `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` after a prior duplication release, retries with a short
/// 10 ms backoff until `deadline`.
pub(crate) fn retry_duplicate_output_until<T, F>(
    deadline: Instant,
    mut attempt_open: F,
) -> HwResult<T>
where
    F: FnMut(usize) -> HwResult<T>,
{
    let mut attempt = 0usize;
    loop {
        if is_capture_cancelled() {
            return Err(HwError::Capture("capture start cancelled".to_owned()));
        }
        match attempt_open(attempt) {
            Ok(val) => return Ok(val),
            Err(err) if is_transient_dxgi_duplicate_busy_error(&err) => {
                if is_capture_cancelled() {
                    return Err(HwError::Capture("capture start cancelled".to_owned()));
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(err);
                };
                if remaining.is_zero() {
                    return Err(err);
                }
                std::thread::sleep(remaining.min(DXGI_RETRY_BACKOFF));
                attempt = attempt.saturating_add(1);
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn per_output_lease_waits_for_retiring_holder_and_wakes_immediately_on_drop() {
        let registry = Arc::new(DxgiOutputLeaseRegistry::new());
        let first = registry
            .try_acquire((0, 0))
            .expect("first lease on (0,0) must succeed");
        assert!(
            registry.try_acquire((0, 0)).is_none(),
            "duplicate try_acquire on same output must observe active lease"
        );
        // Distinct monitor coordinates (e.g. dual 2560x1440 setup) must never block each other.
        let second_display = registry
            .try_acquire((2560, 0))
            .expect("distinct output (2560,0) must acquire independently");
        drop(second_display);

        let reg_bg = Arc::clone(&registry);
        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(35));
            drop(first);
        });

        let started = Instant::now();
        let handed_over = reg_bg
            .acquire_with_budget((0, 0), DXGI_INITIAL_START_HANDOVER_BUDGET)
            .expect("handover within budget must succeed once retiring holder drops");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(25) && waited < Duration::from_millis(350),
            "expected prompt wakeup on drop (~35ms), waited {waited:?}"
        );
        drop(handed_over);
        release_thread.join().unwrap();
    }

    #[test]
    fn active_concurrent_stream_past_budget_returns_capture_error_without_virtual_desktop_leak() {
        let registry = DxgiOutputLeaseRegistry::new();
        let _active = registry.try_acquire((0, 0)).unwrap();
        let Err(err) = registry.acquire_with_budget((0, 0), Duration::from_millis(25)) else {
            panic!("second long-lived stream on same output must fail after handover budget");
        };
        assert!(
            matches!(err, HwError::Capture(_)),
            "expected HwError::Capture (not Unsupported) to prevent uncropped virtual-desktop fallback, got {err:?}"
        );
    }

    #[test]
    fn cancelled_sender_aborts_dxgi_lease_wait_promptly() {
        use std::sync::atomic::AtomicBool;

        let registry = Arc::new(DxgiOutputLeaseRegistry::new());
        let _active = registry.try_acquire((0, 0)).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_bg = Arc::clone(&cancelled);
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            cancelled_bg.store(true, Ordering::Release);
        });

        let started = Instant::now();
        let check: CaptureCancelCheck = Arc::new(move || cancelled.load(Ordering::Acquire));
        let res = with_capture_cancel_hook(check, || {
            registry.acquire_with_budget((0, 0), Duration::from_millis(450))
        });
        assert!(res.is_err());
        assert!(
            started.elapsed() < Duration::from_millis(180),
            "cancelled sender must abort well before the 450ms handover budget, took {:?}",
            started.elapsed()
        );
        cancel_thread.join().unwrap();
    }

    #[test]
    fn transient_e_invalidarg_retries_until_dwm_releases_while_access_denied_fails_fast() {
        let attempts = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_millis(200);
        let ok_val = retry_duplicate_output_until(deadline, |_| {
            let n = attempts.fetch_add(1, Ordering::AcqRel);
            if n < 2 {
                Err(HwError::Backend {
                    code: WIN_E_INVALIDARG,
                    message: "IDXGIOutput1::DuplicateOutput failed: 参数错误。 (0x80070057)"
                        .to_owned(),
                })
            } else {
                Ok(42u32)
            }
        })
        .expect("transient 0x80070057 must succeed on retry");
        assert_eq!(ok_val, 42);
        assert_eq!(attempts.load(Ordering::Acquire), 3);

        // Secure Desktop E_ACCESSDENIED (0x80070005 = -2147024891) must NOT retry or add latency.
        let denied_attempts = AtomicUsize::new(0);
        let started = Instant::now();
        let err = retry_duplicate_output_until(Instant::now() + Duration::from_millis(300), |_| {
            denied_attempts.fetch_add(1, Ordering::AcqRel);
            Err::<(), _>(HwError::Backend {
                code: -2_147_024_891,
                message: "IDXGIOutput1::DuplicateOutput failed: 拒绝访问。 (0x80070005)".to_owned(),
            })
        })
        .unwrap_err();
        assert_eq!(denied_attempts.load(Ordering::Acquire), 1);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "E_ACCESSDENIED must fail immediately for Secure Desktop fallback"
        );
        assert!(matches!(
            err,
            HwError::Backend {
                code: -2_147_024_891,
                ..
            }
        ));
    }
}
