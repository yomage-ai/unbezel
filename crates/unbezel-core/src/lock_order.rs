//! Zero-release-cost lock-ordering and AB-BA cycle detector for debug and test builds.
//!
//! In `debug` / `test` builds (`cfg(any(debug_assertions, test))`), [`OrderedMutex`] and
//! [`OrderedRwLock`] maintain:
//! 1. A per-thread stack of currently held locks, asserting strictly ascending [`LockRank`] order
//!    (detecting rank inversions and non-reentrant self-deadlocks immediately).
//! 2. A global directed lock-dependency graph keyed by lock class name, catching potential cross-thread
//!    AB-BA cycles even when threads never collide at the exact same instant during testing.
//!
//! In `release` builds (`cfg(not(any(debug_assertions, test)))`), both wrappers compile down to a
//! thin zero-overhead shell around `std::sync::Mutex` / `std::sync::RwLock`.

use std::{
    fmt,
    ops::{Deref, DerefMut},
    sync::{
        Condvar, LockResult, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard,
        RwLockWriteGuard, TryLockError, TryLockResult, WaitTimeoutResult,
    },
    time::Duration,
};

/// Monotonic lock acquisition rank (`lower` must always be acquired before `higher`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockRank(pub u16);

impl LockRank {
    /// Top-level workspace / hub orchestration locks.
    pub const WORKSPACE_ORCHESTRATION: Self = Self(10);
    /// Persistent `PersonalSpace` serialized writer lock.
    pub const PERSONAL_SPACE_WRITER: Self = Self(20);
    /// Shared table (`Tables`) serialized persistence writer lock.
    pub const TABLE_WRITER: Self = Self(22);
    /// Shared table preview rendering serialization lock.
    pub const TABLE_RENDERING: Self = Self(24);
    /// Shared table connected peers map lock (nested under `TABLE_RENDERING`).
    pub const TABLE_PEERS: Self = Self(25);
    /// Shared table route table lock (nested under `TABLE_PEERS`).
    pub const TABLE_ROUTES: Self = Self(26);
    /// Shared table leaf locks (`pending`, `downloads`, `inbox`).
    pub const TABLE_LEAF: Self = Self(28);
    /// Caller authorization registry lock (`AuditAndCallerState::callers`).
    pub const AUDIT_CALLERS: Self = Self(30);
    /// Privacy-safe activity audit ring lock (`AuditAndCallerState::records`).
    pub const AUDIT_RECORDS: Self = Self(40);
    /// In-memory diagnostic log ring lock (`UnbezelLogStore::ring`).
    pub const LOG_STORE_RING: Self = Self(50);
    /// Telemetry / stream trace / USP diagnostics registry locks.
    pub const TELEMETRY: Self = Self(60);
    /// Global crash breadcrumb ring lock (try-lock only on hot/panic paths).
    pub const CRASH_BREADCRUMBS: Self = Self(65);
    /// Session / hub shared tracking locks (`active_shelf_sends`, `active_cmd_cancels`, `shared_inbox_dir`).
    pub const SESSION_STATE: Self = Self(70);
    /// Authoritative mobile UI projection store lock.
    pub const MOBILE_UI: Self = Self(75);
    /// Mobile platform bridge & event delivery locks.
    pub const MOBILE_BRIDGE: Self = Self(80);
    /// Mobile platform display bounds lock (nested under `cursor` during clamping).
    pub const MOBILE_BRIDGE_DISPLAY: Self = Self(81);
    /// Background desktop job secret vault lock.
    pub const TASK_VAULT: Self = Self(81);
    /// Background desktop job registry lock.
    pub const TASK_REGISTRY: Self = Self(82);
    /// Individual desktop job state lock (nested under `TASK_REGISTRY`).
    pub const TASK_JOB: Self = Self(84);
    /// Mobile fast-input route table lock.
    pub const INPUT_ROUTES: Self = Self(86);
    /// Mobile fast-input active pointer/button state lock (nested under `INPUT_ROUTES`).
    pub const INPUT_STATE: Self = Self(88);
    /// USP media demux inbox / decoder cache / pending resize locks.
    pub const MEDIA_INBOX: Self = Self(90);
    /// USP sender revocation delivery fence lock.
    pub const WORKER_STOP: Self = Self(95);
    /// Leaf state locks that must never acquire any other ordered lock while held.
    pub const LEAF: Self = Self(100);
}

#[cfg(any(debug_assertions, test))]
mod tracker {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet, VecDeque},
        sync::{Mutex, OnceLock, PoisonError},
    };

    use super::LockRank;

    #[derive(Debug, Clone, Copy)]
    struct HeldEntry {
        rank: LockRank,
        name: &'static str,
        addr: usize,
    }

    thread_local! {
        static HELD: RefCell<Vec<HeldEntry>> = const { RefCell::new(Vec::new()) };
    }

    #[derive(Default)]
    struct LockGraph {
        /// Directed edges `before -> {after}` observed across all threads in this process.
        edges: BTreeMap<&'static str, BTreeSet<&'static str>>,
    }

    impl LockGraph {
        fn record_and_check_cycle(
            &mut self,
            before: &'static str,
            after: &'static str,
        ) -> Option<Vec<&'static str>> {
            if before == after {
                return Some(vec![before, after]);
            }
            // If `before` is already reachable from `after`, adding `before -> after` closes a cycle.
            if let Some(mut path) = self.find_path(after, before) {
                path.push(after);
                return Some(path);
            }
            self.edges.entry(before).or_default().insert(after);
            None
        }

        fn find_path(&self, start: &'static str, goal: &'static str) -> Option<Vec<&'static str>> {
            let mut visited = BTreeSet::new();
            let mut queue = VecDeque::new();
            let mut parent: BTreeMap<&'static str, &'static str> = BTreeMap::new();
            visited.insert(start);
            queue.push_back(start);

            while let Some(node) = queue.pop_front() {
                if node == goal {
                    let mut path = vec![goal];
                    let mut cur = goal;
                    while let Some(&prev) = parent.get(cur) {
                        path.push(prev);
                        cur = prev;
                    }
                    path.reverse();
                    return Some(path);
                }
                if let Some(neighbors) = self.edges.get(node) {
                    for &next in neighbors {
                        if visited.insert(next) {
                            parent.insert(next, node);
                            queue.push_back(next);
                        }
                    }
                }
            }
            None
        }
    }

    static GRAPH: OnceLock<Mutex<LockGraph>> = OnceLock::new();

    fn graph() -> &'static Mutex<LockGraph> {
        GRAPH.get_or_init(|| Mutex::new(LockGraph::default()))
    }

    /// Guard token popped automatically on drop (including during panic unwinding).
    #[derive(Debug)]
    pub(super) struct HeldToken {
        addr: usize,
        name: &'static str,
    }

    impl Drop for HeldToken {
        fn drop(&mut self) {
            HELD.with(|stack| {
                let mut stack = stack.borrow_mut();
                if let Some(pos) = stack
                    .iter()
                    .rposition(|e| e.addr == self.addr && e.name == self.name)
                {
                    stack.remove(pos);
                }
            });
        }
    }

    pub(super) fn before_acquire(rank: LockRank, name: &'static str, addr: usize) -> HeldToken {
        let held_snapshot: Vec<HeldEntry> = HELD.with(|stack| stack.borrow().clone());

        for prev in &held_snapshot {
            assert!(
                prev.addr != addr,
                "deadlock detected: thread attempted to re-acquire lock `{name}` (rank={}) while already holding it; held stack={held_snapshot:?}",
                rank.0
            );
            // Allow same-rank graph tracking when `rank == LockRank::LEAF`? No: strictly enforce
            // ascending rank whenever both ranks are distinct, and also allow explicit dynamic-only
            // rank (`u16::MAX`) to rely solely on the global dependency graph.
            if rank.0 != u16::MAX && prev.rank.0 != u16::MAX {
                assert!(
                    rank > prev.rank,
                    "lock-order rank violation: acquiring `{name}` (rank={}) while holding `{}` (rank={}); held stack={held_snapshot:?}",
                    rank.0,
                    prev.name,
                    prev.rank.0
                );
            }
        }

        if !held_snapshot.is_empty() {
            let mut g = graph().lock().unwrap_or_else(PoisonError::into_inner);
            for prev in &held_snapshot {
                if let Some(cycle) = g.record_and_check_cycle(prev.name, name) {
                    drop(g);
                    panic!(
                        "AB-BA lock-order cycle detected while acquiring `{name}` (held `{}`): cycle={}",
                        prev.name,
                        cycle.join(" -> ")
                    );
                }
            }
        }

        HELD.with(|stack| {
            stack.borrow_mut().push(HeldEntry { rank, name, addr });
        });
        HeldToken { addr, name }
    }

    pub(super) fn push_acquired_unchecked(
        rank: LockRank,
        name: &'static str,
        addr: usize,
    ) -> HeldToken {
        HELD.with(|stack| {
            stack.borrow_mut().push(HeldEntry { rank, name, addr });
        });
        HeldToken { addr, name }
    }

    #[cfg(test)]
    pub(super) fn reset_graph_for_test() {
        let mut g = graph().lock().unwrap_or_else(PoisonError::into_inner);
        g.edges.clear();
    }
}

/// Mutex instrumented with debug/test lock-order and AB-BA cycle checking.
pub struct OrderedMutex<T> {
    inner: Mutex<T>,
    #[cfg(any(debug_assertions, test))]
    rank: LockRank,
    #[cfg(any(debug_assertions, test))]
    name: &'static str,
}

impl<T: fmt::Debug> fmt::Debug for OrderedMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

/// Guard returned by [`OrderedMutex::lock`].
pub struct OrderedMutexGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    #[cfg(any(debug_assertions, test))]
    _token: tracker::HeldToken,
}

impl<T: fmt::Debug> fmt::Debug for OrderedMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.guard.fmt(f)
    }
}

impl<T> Deref for OrderedMutexGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for OrderedMutexGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> OrderedMutex<T> {
    /// Creates a new ordered mutex tagged with `rank` and a human-readable class `name`.
    #[inline]
    pub const fn new(value: T, rank: LockRank, name: &'static str) -> Self {
        #[cfg(not(any(debug_assertions, test)))]
        let _ = (rank, name);
        Self {
            inner: Mutex::new(value),
            #[cfg(any(debug_assertions, test))]
            rank,
            #[cfg(any(debug_assertions, test))]
            name,
        }
    }

    /// Acquires the mutex, checking lock ordering in debug/test builds before blocking.
    #[inline]
    pub fn lock(&self) -> LockResult<OrderedMutexGuard<'_, T>> {
        #[cfg(any(debug_assertions, test))]
        let token = tracker::before_acquire(
            self.rank,
            self.name,
            std::ptr::from_ref(&self.inner) as usize,
        );
        match self.inner.lock() {
            Ok(guard) => Ok(OrderedMutexGuard {
                guard,
                #[cfg(any(debug_assertions, test))]
                _token: token,
            }),
            Err(poisoned) => Err(PoisonError::new(OrderedMutexGuard {
                guard: poisoned.into_inner(),
                #[cfg(any(debug_assertions, test))]
                _token: token,
            })),
        }
    }

    /// Attempts to acquire the mutex without blocking (and without panicking if contended or
    /// already held by the current thread, making it safe inside panic hooks and hot paths).
    #[inline]
    pub fn try_lock(&self) -> TryLockResult<OrderedMutexGuard<'_, T>> {
        match self.inner.try_lock() {
            Ok(guard) => Ok(OrderedMutexGuard {
                guard,
                #[cfg(any(debug_assertions, test))]
                _token: tracker::push_acquired_unchecked(
                    self.rank,
                    self.name,
                    std::ptr::from_ref(&self.inner) as usize,
                ),
            }),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
            Err(TryLockError::Poisoned(poisoned)) => Err(TryLockError::Poisoned(PoisonError::new(
                OrderedMutexGuard {
                    guard: poisoned.into_inner(),
                    #[cfg(any(debug_assertions, test))]
                    _token: tracker::push_acquired_unchecked(
                        self.rank,
                        self.name,
                        std::ptr::from_ref(&self.inner) as usize,
                    ),
                },
            ))),
        }
    }

    /// Returns a mutable reference to the underlying data without locking (exclusive `&mut self`).
    #[inline]
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }
}

impl<T> OrderedMutexGuard<'_, T> {
    /// Atomically releases the underlying lock, waits on `condvar`, and re-acquires the lock while
    /// preserving lock-order tracking across the wait.
    pub fn wait_condvar(self, condvar: &Condvar) -> LockResult<Self> {
        let OrderedMutexGuard {
            guard,
            #[cfg(any(debug_assertions, test))]
                _token: token,
        } = self;
        match condvar.wait(guard) {
            Ok(next) => Ok(OrderedMutexGuard {
                guard: next,
                #[cfg(any(debug_assertions, test))]
                _token: token,
            }),
            Err(poisoned) => Err(PoisonError::new(OrderedMutexGuard {
                guard: poisoned.into_inner(),
                #[cfg(any(debug_assertions, test))]
                _token: token,
            })),
        }
    }

    /// Atomically releases the underlying lock, waits on `condvar` for up to `dur`, and re-acquires
    /// the lock while preserving lock-order tracking across the wait.
    pub fn wait_condvar_timeout(
        self,
        condvar: &Condvar,
        dur: Duration,
    ) -> LockResult<(Self, WaitTimeoutResult)> {
        let OrderedMutexGuard {
            guard,
            #[cfg(any(debug_assertions, test))]
                _token: token,
        } = self;
        match condvar.wait_timeout(guard, dur) {
            Ok((next, status)) => Ok((
                OrderedMutexGuard {
                    guard: next,
                    #[cfg(any(debug_assertions, test))]
                    _token: token,
                },
                status,
            )),
            Err(poisoned) => {
                let (next, status) = poisoned.into_inner();
                Err(PoisonError::new((
                    OrderedMutexGuard {
                        guard: next,
                        #[cfg(any(debug_assertions, test))]
                        _token: token,
                    },
                    status,
                )))
            }
        }
    }
}

/// `RwLock` instrumented with debug/test lock-order and AB-BA cycle checking.
pub struct OrderedRwLock<T> {
    inner: RwLock<T>,
    #[cfg(any(debug_assertions, test))]
    rank: LockRank,
    #[cfg(any(debug_assertions, test))]
    name: &'static str,
}

impl<T: fmt::Debug> fmt::Debug for OrderedRwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

/// Read guard returned by [`OrderedRwLock::read`].
pub struct OrderedRwLockReadGuard<'a, T> {
    guard: RwLockReadGuard<'a, T>,
    #[cfg(any(debug_assertions, test))]
    _token: tracker::HeldToken,
}

impl<T: fmt::Debug> fmt::Debug for OrderedRwLockReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.guard.fmt(f)
    }
}

impl<T> Deref for OrderedRwLockReadGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

/// Write guard returned by [`OrderedRwLock::write`].
pub struct OrderedRwLockWriteGuard<'a, T> {
    guard: RwLockWriteGuard<'a, T>,
    #[cfg(any(debug_assertions, test))]
    _token: tracker::HeldToken,
}

impl<T: fmt::Debug> fmt::Debug for OrderedRwLockWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.guard.fmt(f)
    }
}

impl<T> Deref for OrderedRwLockWriteGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for OrderedRwLockWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> OrderedRwLock<T> {
    /// Creates a new ordered `RwLock` tagged with `rank` and a human-readable class `name`.
    #[inline]
    pub const fn new(value: T, rank: LockRank, name: &'static str) -> Self {
        #[cfg(not(any(debug_assertions, test)))]
        let _ = (rank, name);
        Self {
            inner: RwLock::new(value),
            #[cfg(any(debug_assertions, test))]
            rank,
            #[cfg(any(debug_assertions, test))]
            name,
        }
    }

    /// Acquires shared read access, checking lock ordering in debug/test builds before blocking.
    #[inline]
    pub fn read(&self) -> LockResult<OrderedRwLockReadGuard<'_, T>> {
        #[cfg(any(debug_assertions, test))]
        let token = tracker::before_acquire(
            self.rank,
            self.name,
            std::ptr::from_ref(&self.inner) as usize,
        );
        match self.inner.read() {
            Ok(guard) => Ok(OrderedRwLockReadGuard {
                guard,
                #[cfg(any(debug_assertions, test))]
                _token: token,
            }),
            Err(poisoned) => Err(PoisonError::new(OrderedRwLockReadGuard {
                guard: poisoned.into_inner(),
                #[cfg(any(debug_assertions, test))]
                _token: token,
            })),
        }
    }

    /// Acquires exclusive write access, checking lock ordering in debug/test builds before blocking.
    #[inline]
    pub fn write(&self) -> LockResult<OrderedRwLockWriteGuard<'_, T>> {
        #[cfg(any(debug_assertions, test))]
        let token = tracker::before_acquire(
            self.rank,
            self.name,
            std::ptr::from_ref(&self.inner) as usize,
        );
        match self.inner.write() {
            Ok(guard) => Ok(OrderedRwLockWriteGuard {
                guard,
                #[cfg(any(debug_assertions, test))]
                _token: token,
            }),
            Err(poisoned) => Err(PoisonError::new(OrderedRwLockWriteGuard {
                guard: poisoned.into_inner(),
                #[cfg(any(debug_assertions, test))]
                _token: token,
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn ascending_lock_order_passes_for_mutex_and_rwlock() {
        let a = OrderedMutex::new(1u32, LockRank(10), "test_asc_a");
        let b = OrderedRwLock::new(2u32, LockRank(20), "test_asc_b");
        let c = OrderedMutex::new(3u32, LockRank(30), "test_asc_c");

        let ga = a.lock().unwrap();
        let gb = b.read().unwrap();
        let gc = c.lock().unwrap();
        assert_eq!(*ga + *gb + *gc, 6);
    }

    #[test]
    #[should_panic(expected = "lock-order rank violation")]
    fn descending_lock_order_panics_immediately() {
        let high = OrderedMutex::new((), LockRank(40), "test_desc_high");
        let low = OrderedMutex::new((), LockRank(20), "test_desc_low");
        let _g_high = high.lock().unwrap();
        let _g_low = low.lock().unwrap();
    }

    #[test]
    #[should_panic(expected = "re-acquire lock")]
    fn self_reentrant_acquisition_panics_immediately() {
        let m = OrderedMutex::new((), LockRank(10), "test_self_reenter");
        let _g1 = m.lock().unwrap();
        let _g2 = m.lock().unwrap();
    }

    #[test]
    fn cross_thread_ab_ba_cycle_detected_even_without_contention() {
        tracker::reset_graph_for_test();
        let lock_a = Arc::new(OrderedMutex::new((), LockRank(u16::MAX), "test_cycle_a"));
        let lock_b = Arc::new(OrderedMutex::new((), LockRank(u16::MAX), "test_cycle_b"));

        // Thread 1 observes A -> B and releases both cleanly.
        let (a1, b1) = (Arc::clone(&lock_a), Arc::clone(&lock_b));
        std::thread::spawn(move || {
            let _ga = a1.lock().unwrap();
            let _gb = b1.lock().unwrap();
        })
        .join()
        .expect("thread 1 should succeed");

        // Thread 2 later observes B -> A with zero contention; graph detector must catch AB-BA cycle!
        let (a2, b2) = (Arc::clone(&lock_a), Arc::clone(&lock_b));
        let res = std::thread::spawn(move || {
            let _gb = b2.lock().unwrap();
            let _ga = a2.lock().unwrap();
        })
        .join();

        assert!(res.is_err(), "expected AB-BA lock cycle detection panic");
        let payload = res.unwrap_err();
        let msg = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(
            msg.contains("AB-BA lock-order cycle detected"),
            "unexpected panic message: {msg}"
        );
    }
}
