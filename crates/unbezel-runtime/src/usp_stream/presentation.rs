//! Session-scoped USP viewer presentation control (`ViewerPresentationHandle`) and backward-
//! compatible global shims.
//!
//! Each receiver session owns a [`ViewerPresentationHandle`] backed by a dedicated
//! `Arc<AtomicU64>` and exposes a lock-free [`ViewerPresentationReader`] to `ReceiverPipeline`.
//! Dropping the owning handle zeroes the slot and unregisters it from the session registry
//! without ever calling `.unwrap()` / `.expect()` on any mutex.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use unbezel_core::{LockRank, OrderedMutex};
use unbezel_stream_hw::{MobileSurfacePresenter, PlatformVsyncTracker};

/// Presentation mode requested by the active desktop viewer for the USP receiver worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UspViewerPresentation {
    /// Deliver zero-copy GPU surfaces directly to the native OS compositor (`MacVideoLayerHost`
    /// `CALayer` on macOS, `WinVideoLayerHost` `DirectComposition` on Windows) with zero GPU->CPU
    /// readback.
    NativeGpuLayer,
    /// Deliver pre-scaled opaque CPU RGBA8 bitmaps matched 1:1 to `(width, height)` physical draw
    /// pixels off the UI thread (using `FrameSurface::read_rgba_scaled_into` when supported or the
    /// persistent-pool fast fixed-point CPU scaler otherwise).
    CpuScaled { width: u32, height: u32 },
}

/// Minimum and maximum physical pixel dimensions accepted for off-UI-thread viewer pre-scaling.
pub(super) const MIN_VIEWER_TARGET_DIM: u32 = 16;
pub(super) const MAX_VIEWER_TARGET_DIM: u32 = 7680;
pub(super) const MAX_VIEWER_TARGET_PIXELS: u64 = 7680 * 4320;
/// High-bit tag in packed presentation atomics selecting zero-copy native GPU layer presentation.
const VIEWER_PRESENTATION_NATIVE_GPU_BIT: u64 = 1u64 << 63;

/// Process-level opt-in for zero-copy GPU surface delivery (`UspDecodedFrame::gpu_surface`) on
/// macOS and Windows desktop viewers, skipping GPU->CPU RGBA8 readback (`VideoToolbox -> Metal ->
/// CALayer` on macOS; `Media Foundation -> D3D11 -> DirectComposition` on Windows).
static PREFER_GPU_SURFACE: AtomicBool = AtomicBool::new(false);

/// Packed viewer presentation mode compatibility fallback:
/// - `0` = unset / legacy default (respects `PREFER_GPU_SURFACE` and passes through source dims)
/// - `VIEWER_PRESENTATION_NATIVE_GPU_BIT` = explicit `NativeGpuLayer`
/// - `(w << 32) | h` (bit 63 clear, `w, h > 0`) = explicit `CpuScaled { width: w, height: h }`
static USP_VIEWER_PRESENTATION: AtomicU64 = AtomicU64::new(0);
static NEXT_VIEWER_PRESENTATION_OWNER: AtomicU64 = AtomicU64::new(1);
static VIEWER_PRESENTATION_OWNER: OnceLock<OrderedMutex<u64>> = OnceLock::new();
static SESSION_VIEWER_PRESENTATIONS: OnceLock<OrderedMutex<HashMap<u64, Arc<AtomicU64>>>> =
    OnceLock::new();

fn viewer_presentation_owner_lock() -> &'static OrderedMutex<u64> {
    VIEWER_PRESENTATION_OWNER
        .get_or_init(|| OrderedMutex::new(0, LockRank::LEAF, "usp_viewer_presentation_owner"))
}

type MobileGpuPresenterSlot = Arc<OrderedMutex<Box<dyn MobileSurfacePresenter>>>;

struct MobileGpuSinkEntry {
    owner_id: u64,
    attached: Arc<AtomicBool>,
    presenter: MobileGpuPresenterSlot,
    vsync: Arc<PlatformVsyncTracker>,
}

static MOBILE_GPU_SINKS: OnceLock<OrderedMutex<Vec<MobileGpuSinkEntry>>> = OnceLock::new();

fn mobile_gpu_sinks_lock() -> &'static OrderedMutex<Vec<MobileGpuSinkEntry>> {
    MOBILE_GPU_SINKS.get_or_init(|| {
        OrderedMutex::new(Vec::new(), LockRank::LEAF, "usp_mobile_gpu_presenter_sinks")
    })
}

fn session_viewer_presentations_lock() -> &'static OrderedMutex<HashMap<u64, Arc<AtomicU64>>> {
    SESSION_VIEWER_PRESENTATIONS.get_or_init(|| {
        OrderedMutex::new(
            HashMap::new(),
            LockRank::LEAF,
            "usp_session_viewer_presentations",
        )
    })
}

/// Session-scoped owner for a USP viewer's lock-free presentation target (`Arc<AtomicU64>`).
///
/// Dropping a session-registered handle clears its atomic value and removes its compatibility-map
/// entry so ended sessions never leak presentation slots.
#[derive(Debug)]
pub struct ViewerPresentationHandle {
    session_id: u64,
    slot: Arc<AtomicU64>,
    registered: bool,
    allow_legacy_fallback: bool,
    prefer_gpu_override: Option<bool>,
}

/// Cloneable lock-free reader held by `ReceiverPipeline` to poll its session's presentation mode
/// without touching process-global statics directly.
#[derive(Debug, Clone)]
pub struct ViewerPresentationReader {
    slot: Arc<AtomicU64>,
    allow_legacy_fallback: bool,
    prefer_gpu_override: Option<bool>,
}

impl ViewerPresentationHandle {
    /// Creates or attaches to the session-scoped presentation slot for `session_id`, allowing
    /// compatibility callers (`set_usp_viewer_presentation_for_session`) to update the exact same
    /// `Arc<AtomicU64>` polled by the receiver worker.
    pub fn for_session(session_id: u64) -> Self {
        let slot = get_or_create_session_presentation_slot(session_id);
        Self {
            session_id,
            slot,
            registered: session_id != 0,
            allow_legacy_fallback: true,
            prefer_gpu_override: None,
        }
    }

    /// Creates a completely isolated, non-global presentation handle (no process-wide registry or
    /// fallback reads) for explicit session-scoped callers and deterministic unit tests.
    pub fn standalone(initial: Option<UspViewerPresentation>, default_prefer_gpu: bool) -> Self {
        let slot = Arc::new(AtomicU64::new(pack_viewer_presentation(initial)));
        Self {
            session_id: 0,
            slot,
            registered: false,
            allow_legacy_fallback: false,
            prefer_gpu_override: Some(default_prefer_gpu),
        }
    }

    /// Returns the session ID bound to this handle (`0` for standalone handles).
    pub const fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Returns a cloneable lock-free reader for the receiver pipeline worker thread.
    pub fn reader(&self) -> ViewerPresentationReader {
        ViewerPresentationReader {
            slot: Arc::clone(&self.slot),
            allow_legacy_fallback: self.allow_legacy_fallback,
            prefer_gpu_override: self.prefer_gpu_override,
        }
    }

    /// Publishes `presentation` lock-free to the receiver worker holding a [`ViewerPresentationReader`].
    pub fn set(&self, presentation: UspViewerPresentation) {
        self.slot.store(
            pack_viewer_presentation(Some(presentation)),
            Ordering::Release,
        );
    }

    /// Clears the explicit override on this session's atomic slot without detaching the reader.
    pub fn clear(&self) {
        self.slot.store(0, Ordering::Release);
    }

    /// Reads the currently configured explicit presentation mode on this handle.
    pub fn get(&self) -> Option<UspViewerPresentation> {
        unpack_viewer_presentation(self.slot.load(Ordering::Acquire))
    }

    /// Registers a mobile zero-copy GPU presenter and `VSync` tracker owned by `owner_id` so the
    /// USP receiver worker can present decoded frames and hardware cursors directly onto the
    /// native `CAMetalLayer` / `ANativeWindow` surface without CPU RGBA8 readback.
    pub fn register_mobile_gpu_presenter(
        owner_id: u64,
        attached: Arc<AtomicBool>,
        presenter: Arc<OrderedMutex<Box<dyn MobileSurfacePresenter>>>,
        vsync: Arc<PlatformVsyncTracker>,
    ) {
        if let Ok(mut sinks) = mobile_gpu_sinks_lock().lock() {
            sinks.retain(|entry| entry.owner_id != owner_id);
            sinks.push(MobileGpuSinkEntry {
                owner_id,
                attached,
                presenter,
                vsync,
            });
        }
    }

    /// Unregisters a mobile GPU presenter registration safely (never unwraps locks; Drop-safe).
    pub fn unregister_mobile_gpu_presenter(owner_id: u64) {
        if let Ok(mut sinks) = mobile_gpu_sinks_lock().lock() {
            sinks.retain(|entry| entry.owner_id != owner_id);
        }
    }

    /// Exposes the underlying shared atomic slot for tests and internal compatibility bridges.
    #[cfg(test)]
    pub(super) fn slot(&self) -> &Arc<AtomicU64> {
        &self.slot
    }

    /// Detaches this handle from automatic session-registry removal on drop (used only when
    /// ownership transfers externally).
    #[cfg(test)]
    pub(super) fn disarm_unregister(&mut self) {
        self.registered = false;
    }
}

impl Drop for ViewerPresentationHandle {
    fn drop(&mut self) {
        self.slot.store(0, Ordering::Release);
        if self.registered && self.session_id != 0 {
            // Never unwrap/expect locks inside Drop (see `static_invariants.rs`).
            if let Ok(mut map) = session_viewer_presentations_lock().lock()
                && map
                    .get(&self.session_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
                && let Some(removed) = map.remove(&self.session_id)
            {
                removed.store(0, Ordering::Release);
            }
        }
    }
}

impl ViewerPresentationReader {
    /// Creates a detached reader directly from a caller-owned packed atomic (for isolated tests).
    pub(super) fn from_detached_atomic(
        slot: Arc<AtomicU64>,
        default_prefer_gpu: Option<bool>,
    ) -> Self {
        Self {
            slot,
            allow_legacy_fallback: false,
            prefer_gpu_override: default_prefer_gpu,
        }
    }

    /// Creates a reader bound to `session_id`'s compatibility slot without taking unregister
    /// ownership (used when constructing standalone receiver workers in unit tests).
    pub(super) fn for_session(session_id: u64) -> Self {
        Self {
            slot: get_or_create_session_presentation_slot(session_id),
            allow_legacy_fallback: true,
            prefer_gpu_override: None,
        }
    }

    /// Reads the active [`UspViewerPresentation`] override for this receiver session.
    pub fn current(&self) -> Option<UspViewerPresentation> {
        let session_packed = self.slot.load(Ordering::Acquire);
        if session_packed != 0 {
            return unpack_viewer_presentation(session_packed);
        }
        if self.allow_legacy_fallback {
            usp_viewer_presentation()
        } else {
            None
        }
    }

    /// Returns whether this reader defaults to zero-copy native GPU surfaces when no explicit
    /// `CpuScaled` override is active.
    pub fn default_prefer_gpu(&self) -> bool {
        if let Some(explicit) = self.prefer_gpu_override {
            return explicit;
        }
        default_platform_prefer_gpu_surface()
    }

    /// Resolves `(presentation, want_gpu_surface, scale_target)` for a frame of `(src_w, src_h)`.
    pub fn resolve(
        &self,
        src_w: u32,
        src_h: u32,
    ) -> (Option<UspViewerPresentation>, bool, Option<(u32, u32)>) {
        let pres = self.current();
        let (want_gpu, target) =
            resolve_receiver_presentation(pres, self.default_prefer_gpu(), src_w, src_h);
        (pres, want_gpu, target)
    }

    /// Returns the explicit CPU physical scaling target requested by the viewer, if any.
    pub fn cpu_target_px(&self) -> Option<(u32, u32)> {
        match self.current() {
            Some(UspViewerPresentation::CpuScaled { width, height }) => Some((width, height)),
            Some(UspViewerPresentation::NativeGpuLayer) | None => None,
        }
    }

    /// Returns the currently attached mobile zero-copy GPU presenter (if any).
    ///
    /// Clones the `Arc` out of the registry lock and drops the registry lock immediately so no
    /// two `LockRank::LEAF` mutexes are ever held concurrently.
    pub(super) fn active_mobile_gpu_presenter() -> Option<(Arc<AtomicBool>, MobileGpuPresenterSlot)>
    {
        let sinks = mobile_gpu_sinks_lock().lock().ok()?;
        sinks
            .iter()
            .rev()
            .find(|entry| entry.attached.load(Ordering::Acquire))
            .map(|entry| (Arc::clone(&entry.attached), Arc::clone(&entry.presenter)))
    }

    /// Returns the active mobile `PlatformVsyncTracker`, preferring an attached surface's tracker.
    pub(super) fn active_mobile_vsync() -> Option<Arc<PlatformVsyncTracker>> {
        let sinks = mobile_gpu_sinks_lock().lock().ok()?;
        sinks
            .iter()
            .rev()
            .find(|entry| entry.attached.load(Ordering::Acquire))
            .or_else(|| sinks.last())
            .map(|entry| Arc::clone(&entry.vsync))
    }
}

fn default_platform_prefer_gpu_surface() -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        PREFER_GPU_SURFACE.load(Ordering::Acquire)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Enables or disables zero-copy GPU surface handoff on the USP receiver worker.
///
/// Defaults to `false` so headless tests, CLI callers, and non-desktop consumers continue receiving
/// populated CPU `rgba` buffers without change.
pub fn set_usp_prefer_gpu_surface(enabled: bool) {
    PREFER_GPU_SURFACE.store(enabled, Ordering::Release);
}

pub(super) fn get_or_create_session_presentation_slot(session_id: u64) -> Arc<AtomicU64> {
    if session_id == 0 {
        return Arc::new(AtomicU64::new(0));
    }
    if let Ok(mut map) = session_viewer_presentations_lock().lock() {
        return Arc::clone(
            map.entry(session_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(0))),
        );
    }
    Arc::new(AtomicU64::new(0))
}

/// Publishes an explicit receiver presentation mode (`NativeGpuLayer` or `CpuScaled`) scoped to
/// a single active USP `session_id` so multiple concurrent slide viewports on heterogeneous
/// monitors never clobber each other's off-UI-thread pre-scaling target.
pub fn set_usp_viewer_presentation_for_session(
    session_id: u64,
    presentation: UspViewerPresentation,
) {
    if session_id == 0 {
        return;
    }
    let packed = pack_viewer_presentation(Some(presentation));
    let slot = get_or_create_session_presentation_slot(session_id);
    slot.store(packed, Ordering::Release);
}

/// Clears the per-session viewer presentation override for `session_id` (zeroing the live
/// atomic slot so the receiver worker falls back immediately without detaching its shared `Arc`,
/// allowing subsequent `set_usp_viewer_presentation_for_session` updates during keep-warm reopen
/// or Slide<->Window handoff to take effect live on the running worker).
pub fn clear_usp_viewer_presentation_for_session(session_id: u64) {
    if session_id == 0 {
        return;
    }
    if let Ok(map) = session_viewer_presentations_lock().lock()
        && let Some(slot) = map.get(&session_id)
    {
        slot.store(0, Ordering::Release);
    }
}

/// Removes and zeroes the per-session presentation slot for `session_id` once the session has
/// permanently ended (stop/fail/prune/shutdown/worker-exit) so map entries never leak.
pub(crate) fn remove_usp_viewer_presentation_slot(session_id: u64) {
    if session_id == 0 {
        return;
    }
    if let Ok(mut map) = session_viewer_presentations_lock().lock()
        && let Some(slot) = map.remove(&session_id)
    {
        slot.store(0, Ordering::Release);
    }
}

/// Returns the per-session presentation override configured for `session_id`, if any.
pub fn usp_viewer_presentation_for_session(session_id: u64) -> Option<UspViewerPresentation> {
    if session_id == 0 {
        return None;
    }
    let packed = session_viewer_presentations_lock()
        .lock()
        .ok()
        .and_then(|map| {
            map.get(&session_id)
                .map(|slot| slot.load(Ordering::Acquire))
        })
        .unwrap_or(0);
    unpack_viewer_presentation(packed)
}

/// Packs an optional `(width, height)` physical pixel target into a lock-free `u64`
/// (`0` = unset / disabled), clamping dimensions to sane display bounds (bit 63 always `0`).
pub(super) fn pack_viewer_target_px(target: Option<(u32, u32)>) -> u64 {
    let Some((raw_w, raw_h)) = target else {
        return 0;
    };
    if raw_w == 0 || raw_h == 0 {
        return 0;
    }
    let mut w = raw_w.clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    let mut h = raw_h.clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    let px = u64::from(w) * u64::from(h);
    if px > MAX_VIEWER_TARGET_PIXELS {
        let scale = (MAX_VIEWER_TARGET_PIXELS as f64 / px as f64).sqrt();
        w = ((f64::from(w) * scale).floor() as u32)
            .clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
        h = ((f64::from(h) * scale).floor() as u32)
            .clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    }
    (u64::from(w) << 32) | u64::from(h)
}

/// Unpacks a packed `u64` CPU target into `Option<(width, height)>`.
pub(super) const fn unpack_viewer_target_px(packed: u64) -> Option<(u32, u32)> {
    if packed == 0 || (packed & VIEWER_PRESENTATION_NATIVE_GPU_BIT) != 0 {
        return None;
    }
    let w = (packed >> 32) as u32;
    let h = packed as u32;
    if w == 0 || h == 0 { None } else { Some((w, h)) }
}

pub(super) fn pack_viewer_presentation(presentation: Option<UspViewerPresentation>) -> u64 {
    match presentation {
        None => 0,
        Some(UspViewerPresentation::NativeGpuLayer) => VIEWER_PRESENTATION_NATIVE_GPU_BIT,
        Some(UspViewerPresentation::CpuScaled { width, height }) => {
            pack_viewer_target_px(Some((width, height)))
        }
    }
}

pub(super) const fn unpack_viewer_presentation(packed: u64) -> Option<UspViewerPresentation> {
    if packed == 0 {
        return None;
    }
    if (packed & VIEWER_PRESENTATION_NATIVE_GPU_BIT) != 0 {
        return Some(UspViewerPresentation::NativeGpuLayer);
    }
    match unpack_viewer_target_px(packed) {
        Some((width, height)) => Some(UspViewerPresentation::CpuScaled { width, height }),
        None => None,
    }
}

/// Allocates a globally unique non-zero ownership token for a desktop viewer stream attempt so
/// stale stop notifications from an earlier session can never clear a newer session's scaling state.
pub fn allocate_usp_viewer_presentation_owner() -> u64 {
    let mut id = NEXT_VIEWER_PRESENTATION_OWNER.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        id = NEXT_VIEWER_PRESENTATION_OWNER
            .fetch_add(1, Ordering::Relaxed)
            .max(1);
    }
    id
}

/// Atomically publishes `presentation` for `owner_id`, updating the lock-free receiver atomic.
pub fn set_usp_viewer_presentation_for_owner(owner_id: u64, presentation: UspViewerPresentation) {
    if owner_id == 0 {
        return;
    }
    let packed = pack_viewer_presentation(Some(presentation));
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock() {
        *owner = owner_id;
        USP_VIEWER_PRESENTATION.store(packed, Ordering::Release);
    }
}

/// Clears the active viewer presentation state **only** if `owner_id` still owns it (no-op if a
/// newer viewer session has already claimed ownership).
pub fn clear_usp_viewer_presentation_for_owner(owner_id: u64) {
    if owner_id == 0 {
        return;
    }
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock()
        && *owner == owner_id
    {
        *owner = 0;
        USP_VIEWER_PRESENTATION.store(0, Ordering::Release);
    }
}

/// Returns the currently configured viewer presentation mode (lock-free).
pub fn usp_viewer_presentation() -> Option<UspViewerPresentation> {
    unpack_viewer_presentation(USP_VIEWER_PRESENTATION.load(Ordering::Acquire))
}

/// Sets (or clears with `None`) the active viewer's exact physical pixel draw size for CPU RGBA
/// presentation so the USP receiver worker pre-scales frames off the UI thread to match 1:1.
pub fn set_usp_viewer_target_px(target: Option<(u32, u32)>) {
    let packed = pack_viewer_target_px(target);
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock() {
        *owner = 0;
        USP_VIEWER_PRESENTATION.store(packed, Ordering::Release);
    }
}

/// Returns the currently configured CPU viewer target physical pixel size, if any.
pub fn usp_viewer_target_px() -> Option<(u32, u32)> {
    unpack_viewer_target_px(USP_VIEWER_PRESENTATION.load(Ordering::Acquire))
}

/// Resolves receiver-side GPU-surface eligibility and CPU scaling target from the explicit viewer
/// presentation state and process-level `default_prefer_gpu` fallback.
pub(super) fn resolve_receiver_presentation(
    presentation: Option<UspViewerPresentation>,
    default_prefer_gpu: bool,
    src_w: u32,
    src_h: u32,
) -> (bool, Option<(u32, u32)>) {
    match presentation {
        Some(UspViewerPresentation::CpuScaled { width, height }) => (
            false,
            resolve_viewer_scale_target(src_w, src_h, Some((width, height))),
        ),
        Some(UspViewerPresentation::NativeGpuLayer) | None => (default_prefer_gpu, None),
    }
}

/// Resolves whether a `(src_w, src_h)` frame should be pre-scaled for `target`, returning
/// `Some((dst_w, dst_h))` when scaling is needed or `None` for 1:1 passthrough.
///
/// When `target` matches the source aspect ratio within rounding tolerance (`<= 4%` or `<= 2.5 px`),
/// it is returned verbatim so `cpui` hits its exact 1:1 blit path. When `target` carries a stale
/// orientation/aspect from an earlier stream, the source is aspect-fitted inside `target` so the
/// frame is never stretched.
pub fn resolve_viewer_scale_target(
    src_w: u32,
    src_h: u32,
    target: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let (dst_w, dst_h) = target?;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected_h = (f64::from(dst_w) * f64::from(src_h)) / f64::from(src_w);
    let diff_h = (expected_h - f64::from(dst_h)).abs();
    let tol_h = (expected_h * 0.04).max(2.5);
    let (eff_w, eff_h) = if diff_h <= tol_h {
        (dst_w, dst_h)
    } else {
        let scale = (f64::from(dst_w) / f64::from(src_w)).min(f64::from(dst_h) / f64::from(src_h));
        let fitted_w = ((f64::from(src_w) * scale).round() as u32).max(1);
        let fitted_h = ((f64::from(src_h) * scale).round() as u32).max(1);
        (fitted_w, fitted_h)
    };
    if eff_w == src_w && eff_h == src_h {
        None
    } else {
        Some((eff_w, eff_h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_handle_is_session_scoped_and_clears_on_drop() {
        let handle = ViewerPresentationHandle::standalone(
            Some(UspViewerPresentation::CpuScaled {
                width: 1280,
                height: 720,
            }),
            true,
        );
        let reader = handle.reader();
        assert_eq!(
            reader.resolve(2560, 1440),
            (
                Some(UspViewerPresentation::CpuScaled {
                    width: 1280,
                    height: 720,
                }),
                false,
                Some((1280, 720)),
            )
        );
        handle.set(UspViewerPresentation::NativeGpuLayer);
        assert_eq!(
            reader.resolve(2560, 1440),
            (Some(UspViewerPresentation::NativeGpuLayer), true, None)
        );
        handle.clear();
        assert_eq!(reader.current(), None);
        assert_eq!(reader.resolve(2560, 1440), (None, true, None));
        handle.set(UspViewerPresentation::CpuScaled {
            width: 800,
            height: 600,
        });
        drop(handle);
        assert_eq!(reader.current(), None);
    }

    #[test]
    fn session_handle_bridges_compat_api_and_cleans_up_on_drop() {
        let sid = 987_654_321u64;
        let handle = ViewerPresentationHandle::for_session(sid);
        let reader = handle.reader();

        set_usp_viewer_presentation_for_session(
            sid,
            UspViewerPresentation::CpuScaled {
                width: 640,
                height: 360,
            },
        );
        assert_eq!(
            reader.current(),
            Some(UspViewerPresentation::CpuScaled {
                width: 640,
                height: 360,
            })
        );
        assert_eq!(
            handle.get(),
            Some(UspViewerPresentation::CpuScaled {
                width: 640,
                height: 360,
            })
        );

        clear_usp_viewer_presentation_for_session(sid);
        assert_eq!(handle.get(), None);
        // Re-setting writes through the same live Arc.
        set_usp_viewer_presentation_for_session(sid, UspViewerPresentation::NativeGpuLayer);
        assert_eq!(
            reader.current(),
            Some(UspViewerPresentation::NativeGpuLayer)
        );

        // Dropping the handle zeroes the slot and unregisters the session map entry.
        drop(handle);
        assert_eq!(usp_viewer_presentation_for_session(sid), None);
        assert_eq!(reader.slot.load(Ordering::Acquire), 0);
    }

    #[test]
    fn concurrent_session_handles_remain_strictly_isolated() {
        let mut h1 = ViewerPresentationHandle::for_session(987_654_322);
        let mut h2 = ViewerPresentationHandle::for_session(987_654_323);
        let r1 = h1.reader();
        let r2 = h2.reader();
        h1.set(UspViewerPresentation::CpuScaled {
            width: 540,
            height: 1200,
        });
        h2.set(UspViewerPresentation::NativeGpuLayer);
        assert_eq!(
            r1.current(),
            Some(UspViewerPresentation::CpuScaled {
                width: 540,
                height: 1200,
            })
        );
        assert_eq!(r2.current(), Some(UspViewerPresentation::NativeGpuLayer));
        assert!(!Arc::ptr_eq(h1.slot(), h2.slot()));
        h1.disarm_unregister();
        h2.disarm_unregister();
        remove_usp_viewer_presentation_slot(987_654_322);
        remove_usp_viewer_presentation_slot(987_654_323);
    }
}
