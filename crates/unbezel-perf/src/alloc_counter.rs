//! Thread-isolated global allocation counter for deterministic zero-allocation hot-path gates.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

static ANY_TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static MEASURE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Heap allocation statistics captured during a single measured critical section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocStats {
    pub alloc_count: usize,
    pub alloc_bytes: usize,
}

/// Thin passthrough allocator delegating to [`System`] while recording allocations
/// exclusively for the thread currently inside [`measure_allocations`].
#[derive(Debug, Default)]
pub struct CountingAlloc;

#[allow(unsafe_code)]
// SAFETY: All methods forward directly to `std::alloc::System` with identical layouts
// and pointers; atomic/TLS bookkeeping touches no heap memory and never aliases.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to the system allocator with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates directly to the system allocator with matching ptr/layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to the system allocator with the caller's layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to the system allocator with matching ptr/layout/new_size.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Executes `f` and returns its result alongside exact heap allocations performed
/// on the current thread. Requires [`CountingAlloc`] installed as `#[global_allocator]`.
pub fn measure_allocations<R>(f: impl FnOnce() -> R) -> (R, AllocStats) {
    let _guard = MEASURE_LOCK.lock().expect("measure lock poisoned");
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);

    TRACK_THIS_THREAD.with(|flag| flag.set(true));
    ANY_TRACKING.store(true, Ordering::SeqCst);

    let result = f();

    ANY_TRACKING.store(false, Ordering::SeqCst);
    TRACK_THIS_THREAD.with(|flag| flag.set(false));

    let stats = AllocStats {
        alloc_count: ALLOC_COUNT.load(Ordering::SeqCst),
        alloc_bytes: ALLOC_BYTES.load(Ordering::SeqCst),
    };
    (result, stats)
}
