use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use crate::error::TransportError;

/// Conservative IPv6/QUIC-safe minimum UDP payload MTU in bytes.
pub const MIN_MTU_BYTES: usize = 1200;
/// Standard Ethernet / Wi-Fi IPv4 UDP payload MTU in bytes (1500 - 20 IP - 8 UDP - 20 margin).
pub const STANDARD_MTU_BYTES: usize = 1452;
/// LAN Jumbo UDP payload MTU in bytes (9000 - 40 IPv6 - 8 UDP).
pub const LAN_JUMBO_MTU_BYTES: usize = 8952;

/// Snapshot of [`PacketPool`] utilization metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketPoolStats {
    /// Total pre-allocated buffers owned by the pool.
    pub capacity: usize,
    /// Fixed byte capacity of each buffer.
    pub buf_size: usize,
    /// Currently available free buffers.
    pub available: usize,
    /// Currently checked-out buffers.
    pub in_use: usize,
    /// Peak concurrent checked-out buffers observed.
    pub high_water_mark: usize,
    /// Number of times acquisition failed due to pool exhaustion.
    pub exhausted_count: u64,
}

#[derive(Debug)]
struct PoolInner {
    buf_size: usize,
    capacity: usize,
    free_list: Mutex<Vec<Box<[u8]>>>,
    in_use: AtomicUsize,
    high_water_mark: AtomicUsize,
    exhausted_count: AtomicU64,
}

impl PoolInner {
    fn record_checkout(&self, count: usize) {
        let now_in_use = self.in_use.fetch_add(count, Ordering::Relaxed) + count;
        self.high_water_mark
            .fetch_max(now_in_use, Ordering::Relaxed);
    }

    fn return_one(&self, buf: Box<[u8]>) {
        if let Ok(mut guard) = self.free_list.lock() {
            debug_assert!(
                guard.len() < guard.capacity(),
                "PacketPool freelist must never reallocate"
            );
            guard.push(buf);
        }
        self.in_use.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Pre-allocated fixed-capacity pool of reusable MTU-sized packet buffers.
///
/// Steady-state borrow (`try_acquire` / `try_acquire_batch`) and return (`Drop`)
/// perform ZERO heap allocations.
#[derive(Debug, Clone)]
pub struct PacketPool {
    inner: Arc<PoolInner>,
}

impl PacketPool {
    /// Allocates a pool of `capacity` buffers, each `buf_size` bytes long.
    ///
    /// Typical values are `capacity = 256..=2048` and `buf_size = LAN_JUMBO_MTU_BYTES` (8952B).
    pub fn new(capacity: usize, buf_size: usize) -> Self {
        let capacity = capacity.max(1);
        let buf_size = buf_size.max(MIN_MTU_BYTES);
        let mut free_list = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            free_list.push(vec![0u8; buf_size].into_boxed_slice());
        }
        let free_list = Mutex::new(free_list);
        // Prime OS mutex storage eagerly at construction (macOS lazily allocates mutex state on first lock).
        drop(free_list.lock());
        Self {
            inner: Arc::new(PoolInner {
                buf_size,
                capacity,
                free_list,
                in_use: AtomicUsize::new(0),
                high_water_mark: AtomicUsize::new(0),
                exhausted_count: AtomicU64::new(0),
            }),
        }
    }

    /// Creates a pool sized for LAN Jumbo frames (`LAN_JUMBO_MTU_BYTES = 8952`).
    pub fn jumbo(capacity: usize) -> Self {
        Self::new(capacity, LAN_JUMBO_MTU_BYTES)
    }

    /// Returns the fixed byte capacity of every buffer in this pool.
    #[inline]
    pub fn buf_size(&self) -> usize {
        self.inner.buf_size
    }

    /// Returns the total number of pre-allocated buffers in this pool.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Attempts to borrow one reusable buffer without allocating.
    #[inline]
    pub fn try_acquire(&self) -> Option<PacketBuf> {
        let maybe_buf = self
            .inner
            .free_list
            .lock()
            .ok()
            .and_then(|mut guard| guard.pop());
        if let Some(data) = maybe_buf {
            self.inner.record_checkout(1);
            Some(PacketBuf {
                pool: Some(Arc::clone(&self.inner)),
                data: Some(data),
                len: 0,
            })
        } else {
            self.inner.exhausted_count.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Borrows up to `count` buffers in a single lock acquisition, appending into `out`.
    ///
    /// Caller should pre-reserve `out` once to guarantee zero allocations.
    #[inline]
    pub fn try_acquire_batch(&self, out: &mut Vec<PacketBuf>, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let mut acquired = 0;
        if let Ok(mut guard) = self.inner.free_list.lock() {
            while acquired < count {
                let Some(data) = guard.pop() else {
                    break;
                };
                out.push(PacketBuf {
                    pool: Some(Arc::clone(&self.inner)),
                    data: Some(data),
                    len: 0,
                });
                acquired += 1;
            }
        }
        if acquired > 0 {
            self.inner.record_checkout(acquired);
        }
        if acquired < count {
            self.inner.exhausted_count.fetch_add(1, Ordering::Relaxed);
        }
        acquired
    }

    /// Returns a batch of buffers in a single lock acquisition.
    #[inline]
    pub fn release_batch(&self, bufs: &mut Vec<PacketBuf>) {
        if bufs.is_empty() {
            return;
        }
        let mut returned = 0usize;
        if let Ok(mut guard) = self.inner.free_list.lock() {
            for mut pkt in bufs.drain(..) {
                if let Some(pool) = pkt.pool.as_ref()
                    && Arc::ptr_eq(pool, &self.inner)
                    && let Some(data) = pkt.data.take()
                {
                    pkt.pool = None;
                    guard.push(data);
                    returned += 1;
                }
            }
        }
        if returned > 0 {
            self.inner.in_use.fetch_sub(returned, Ordering::Relaxed);
        }
    }

    /// Returns a live snapshot of pool utilization counters.
    pub fn stats(&self) -> PacketPoolStats {
        let available = self.inner.free_list.lock().map_or(0, |g| g.len());
        PacketPoolStats {
            capacity: self.inner.capacity,
            buf_size: self.inner.buf_size,
            available,
            in_use: self.inner.in_use.load(Ordering::Relaxed),
            high_water_mark: self.inner.high_water_mark.load(Ordering::Relaxed),
            exhausted_count: self.inner.exhausted_count.load(Ordering::Relaxed),
        }
    }
}

/// RAII handle to a pre-allocated MTU-sized buffer checked out from a [`PacketPool`].
///
/// Automatically returns its backing buffer to the pool on [`Drop`] with zero allocations.
pub struct PacketBuf {
    pool: Option<Arc<PoolInner>>,
    data: Option<Box<[u8]>>,
    len: usize,
}

impl fmt::Debug for PacketBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketBuf")
            .field("len", &self.len)
            .field("capacity", &self.capacity())
            .finish_non_exhaustive()
    }
}

impl PacketBuf {
    /// Returns the total capacity in bytes of this buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.data.as_ref().map_or(0, |d| d.len())
    }

    /// Returns the active initialized length in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when `self.len() == 0`.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Resets the logical length to 0 without touching the backing slice.
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Sets the active length in bytes. Panics in debug/release if `len > self.capacity()`.
    #[inline]
    pub fn set_len(&mut self, len: usize) {
        assert!(
            len <= self.capacity(),
            "PacketBuf::set_len({len}) exceeds capacity {}",
            self.capacity()
        );
        self.len = len;
    }

    /// Returns an immutable slice over the active bytes `&buf[..len]`.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_deref().map_or(&[], |d| &d[..self.len])
    }

    /// Returns a mutable slice over the active bytes `&mut buf[..len]`.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        let len = self.len;
        self.data.as_deref_mut().map_or(&mut [], |d| &mut d[..len])
    }

    /// Returns an immutable slice over the entire backing capacity `&buf[..capacity]`.
    #[inline]
    pub fn as_full_slice(&self) -> &[u8] {
        self.data.as_deref().map_or(&[], |d| d)
    }

    /// Returns a mutable slice over the entire backing capacity `&mut buf[..capacity]`.
    ///
    /// Use this for zero-copy socket receives or in-place AEAD seal operations that append
    /// a 16-byte authentication tag past the plaintext length.
    #[inline]
    pub fn as_full_mut(&mut self) -> &mut [u8] {
        self.data.as_deref_mut().map_or(&mut [], |d| d)
    }

    /// Copies `src` into the start of this buffer and updates `len`.
    #[inline]
    pub fn copy_from_slice(&mut self, src: &[u8]) -> Result<(), TransportError> {
        let cap = self.capacity();
        if src.len() > cap {
            return Err(TransportError::PacketTooLarge {
                len: src.len(),
                max: cap,
            });
        }
        self.as_full_mut()[..src.len()].copy_from_slice(src);
        self.len = src.len();
        Ok(())
    }
}

impl AsRef<[u8]> for PacketBuf {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Drop for PacketBuf {
    #[inline]
    fn drop(&mut self) {
        if let (Some(pool), Some(buf)) = (self.pool.take(), self.data.take()) {
            pool.return_one(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_borrow_return_and_exhaustion() {
        let pool = PacketPool::jumbo(4);
        assert_eq!(pool.buf_size(), LAN_JUMBO_MTU_BYTES);
        assert_eq!(pool.capacity(), 4);

        let mut held = Vec::with_capacity(4);
        assert_eq!(pool.try_acquire_batch(&mut held, 4), 4);
        assert!(pool.try_acquire().is_none());

        let stats = pool.stats();
        assert_eq!(stats.available, 0);
        assert_eq!(stats.in_use, 4);
        assert_eq!(stats.high_water_mark, 4);
        assert_eq!(stats.exhausted_count, 1);

        held[0].copy_from_slice(b"hello-usp").unwrap();
        assert_eq!(held[0].as_slice(), b"hello-usp");

        pool.release_batch(&mut held);
        assert!(held.is_empty());
        assert_eq!(pool.stats().available, 4);
        assert_eq!(pool.stats().in_use, 0);
    }
}
