use core::{
    cell::UnsafeCell,
    fmt,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU64, Ordering},
};

/// Bit 63: exclusive writer holds the lock.
const WRITER_LOCKED: u64 = 1u64 << 63;
/// Bits 32..=62: number of writers currently waiting to acquire the lock.
/// While non-zero, new readers spin instead of cutting ahead of waiting writers.
const WRITER_WAIT_ONE: u64 = 1u64 << 32;
const WRITER_WAIT_MASK: u64 = 0x7FFF_FFFF_0000_0000;
/// Bits 0..=31: number of active readers holding the lock.
const READER_MASK: u64 = 0x0000_0000_FFFF_FFFF;

/// A `no_std`, zero-allocation, writer-fair spin `RwLock`.
///
/// Unlike `spin::RwLock` (which allows continuous readers to starve a waiting writer
/// indefinitely), `FairRwLock` records waiting writers in `WRITER_WAIT_MASK` and blocks
/// new readers from acquiring the lock while any writer is queued.
///
/// # Deadlock Caution
/// A thread holding a read guard must **never** re-acquire `read()` on the same
/// `FairRwLock` (nested reads would deadlock if a writer queues between the two reads).
pub struct FairRwLock<T: ?Sized> {
    state: AtomicU64,
    data: UnsafeCell<T>,
}

// SAFETY: `FairRwLock<T>` synchronizes shared/exclusive access to `T` via atomic state.
unsafe impl<T: ?Sized + Send> Send for FairRwLock<T> {}
// SAFETY: Shared references require `T: Sync`; exclusive access requires `T: Send`.
unsafe impl<T: ?Sized + Send + Sync> Sync for FairRwLock<T> {}

pub struct FairRwLockReadGuard<'a, T: ?Sized + 'a> {
    lock: &'a FairRwLock<T>,
}

pub struct FairRwLockWriteGuard<'a, T: ?Sized + 'a> {
    lock: &'a FairRwLock<T>,
}

// SAFETY: `FairRwLockReadGuard` provides `&T`, which is `Sync` when `T: Sync`.
unsafe impl<T: ?Sized + Sync> Sync for FairRwLockReadGuard<'_, T> {}
// SAFETY: `FairRwLockWriteGuard` provides `&mut T`, which is `Sync` when `T: Sync`.
unsafe impl<T: ?Sized + Sync> Sync for FairRwLockWriteGuard<'_, T> {}

struct WriterWaitGuard<'a, T: ?Sized> {
    lock: &'a FairRwLock<T>,
}

impl<T: ?Sized> Drop for WriterWaitGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.state.fetch_sub(WRITER_WAIT_ONE, Ordering::Relaxed);
    }
}

impl<T> FairRwLock<T> {
    #[inline]
    pub const fn new(data: T) -> Self {
        Self {
            state: AtomicU64::new(0),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> FairRwLock<T> {
    /// Acquires a shared read lock, spinning if a writer holds or is waiting for the lock.
    #[inline]
    pub fn read(&self) -> FairRwLockReadGuard<'_, T> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & (WRITER_LOCKED | WRITER_WAIT_MASK)) != 0 || (s & READER_MASK) == READER_MASK {
                core::hint::spin_loop();
                continue;
            }
            if self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return FairRwLockReadGuard { lock: self };
            }
            core::hint::spin_loop();
        }
    }

    /// Attempts to acquire a shared read lock without spinning on writers.
    #[inline]
    pub fn try_read(&self) -> Option<FairRwLockReadGuard<'_, T>> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & (WRITER_LOCKED | WRITER_WAIT_MASK)) != 0 || (s & READER_MASK) == READER_MASK {
                return None;
            }
            if self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Some(FairRwLockReadGuard { lock: self });
            }
        }
    }

    /// Acquires an exclusive write lock. If contended, marks a waiting writer so no new
    /// readers can cut ahead until the writer completes.
    #[inline]
    pub fn write(&self) -> FairRwLockWriteGuard<'_, T> {
        // Fast path: uncontended lock acquisition in a single CAS.
        if self
            .state
            .compare_exchange(0, WRITER_LOCKED, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return FairRwLockWriteGuard { lock: self };
        }

        // Slow path: register as a waiting writer so new readers yield.
        self.state.fetch_add(WRITER_WAIT_ONE, Ordering::Relaxed);
        let wait_guard = WriterWaitGuard { lock: self };

        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & (WRITER_LOCKED | READER_MASK)) == 0 {
                let next = (s - WRITER_WAIT_ONE) | WRITER_LOCKED;
                if self
                    .state
                    .compare_exchange_weak(s, next, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    core::mem::forget(wait_guard);
                    return FairRwLockWriteGuard { lock: self };
                }
            } else {
                core::hint::spin_loop();
            }
        }
    }

    /// Attempts to acquire an exclusive write lock without blocking.
    #[inline]
    pub fn try_write(&self) -> Option<FairRwLockWriteGuard<'_, T>> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & (WRITER_LOCKED | READER_MASK)) != 0 {
                return None;
            }
            if self
                .state
                .compare_exchange_weak(s, s | WRITER_LOCKED, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Some(FairRwLockWriteGuard { lock: self });
            }
        }
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

impl<T: ?Sized> Deref for FairRwLockReadGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: Reader count > 0 guarantees no writer holds exclusive access.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for FairRwLockReadGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.state.fetch_sub(1, Ordering::Release);
    }
}

impl<T: ?Sized> Deref for FairRwLockWriteGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: `WRITER_LOCKED` guarantees exclusive access.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for FairRwLockWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `WRITER_LOCKED` guarantees exclusive access.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for FairRwLockWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.state.fetch_sub(WRITER_LOCKED, Ordering::Release);
    }
}

impl<T: Default> Default for FairRwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for FairRwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_read() {
            Some(guard) => f.debug_struct("FairRwLock").field("data", &&*guard).finish(),
            None => f
                .debug_struct("FairRwLock")
                .field("data", &"<locked>")
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize},
        Arc,
    };
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn basic_read_write_and_try() {
        let lock = FairRwLock::new(42u64);
        {
            let r1 = lock.read();
            let r2 = lock.try_read().expect("concurrent try_read should succeed");
            assert_eq!(*r1, 42);
            assert_eq!(*r2, 42);
            assert!(lock.try_write().is_none());
        }
        {
            let mut w = lock.write();
            *w = 99;
            assert!(lock.try_read().is_none());
            assert!(lock.try_write().is_none());
        }
        assert_eq!(*lock.read(), 99);
    }

    #[test]
    fn writer_is_not_starved_by_continuous_readers() {
        let lock = Arc::new(FairRwLock::new(0u64));
        let stop = Arc::new(AtomicBool::new(false));
        let reads_done = Arc::new(AtomicUsize::new(0));

        // Spawn 4 aggressive reader threads that continuously hold read locks.
        let mut readers = Vec::new();
        for _ in 0..4 {
            let l = lock.clone();
            let s = stop.clone();
            let c = reads_done.clone();
            readers.push(thread::spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    let g = l.read();
                    let _ = *g;
                    // Simulate non-trivial read critical section
                    for _ in 0..64 {
                        core::hint::spin_loop();
                    }
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }

        // Wait until readers are actively hammering the lock
        while reads_done.load(Ordering::Relaxed) < 100 {
            thread::yield_now();
        }

        // Perform 200 writes under continuous reader pressure; each must complete promptly.
        let start = Instant::now();
        for i in 1..=200u64 {
            let mut w = lock.write();
            *w = i;
        }
        let elapsed = start.elapsed();

        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }

        assert_eq!(*lock.read(), 200);
        assert!(
            elapsed < Duration::from_secs(5),
            "writer was starved: 200 writes took {:?}",
            elapsed
        );
    }
}
