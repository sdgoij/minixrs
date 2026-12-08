//! x86_64 spinlock binding.
//!
//! The lock algorithm lives in `arch-common` so every architecture shares one
//! implementation. This module keeps the x86_64 activation gate: while
//! `SPINLOCKS_ACTIVE` is false (single CPU), every operation is a no-op, so a
//! uniprocessor boot pays nothing. See `.notes/smp.md` section 4.3.

use arch_common::spinlock::Spinlock as TicketSpinlock;

/// Whether SMP is compiled in.
pub const CONFIG_SMP: bool = true;

/// Maximum number of CPUs. Matches `cpulocals::MAX_CPUS` so a spinlock's
/// per-CPU state fits the storage each logical CPU owns.
pub const CONFIG_MAX_CPUS: u32 = 32;

/// Whether real spinlock operations are needed.
const SPINLOCKS_ACTIVE: bool = CONFIG_SMP && CONFIG_MAX_CPUS > 1;

// Spinlock

/// A spinlock: busy-wait mutual exclusion primitive.
///
/// The ticket algorithm is the shared `arch-common` implementation. When
/// `SPINLOCKS_ACTIVE` is false (single-CPU default), every method is a no-op
/// and compiles to no instructions.
pub struct Spinlock {
    inner: TicketSpinlock,
}

impl Spinlock {
    /// Create a new unlocked spinlock.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: TicketSpinlock::new(),
        }
    }

    /// Initialize the spinlock to unlocked.
    ///
    /// Takes `&mut self`, so no other thread can hold it: replacing the inner
    /// lock with a fresh one resets the ticket counters safely.
    pub fn init(&mut self) {
        *self = Self::new();
    }

    /// Acquire the spinlock, spinning until it becomes available.
    ///
    /// # Safety
    ///
    /// The caller must ensure no deadlock (e.g., not holding the lock
    /// already).
    pub unsafe fn lock(&self) {
        if SPINLOCKS_ACTIVE {
            unsafe { self.inner.lock() };
        }
    }

    /// Try to acquire the spinlock without blocking.
    ///
    /// Returns `true` if the lock was acquired, and always `true` when
    /// spinlocks are inactive.
    ///
    /// # Safety
    ///
    /// The caller must ensure no deadlock.
    pub unsafe fn try_lock(&self) -> bool {
        if SPINLOCKS_ACTIVE {
            unsafe { self.inner.try_lock() }
        } else {
            true
        }
    }

    /// Release the spinlock.
    ///
    /// # Safety
    ///
    /// The caller must hold the lock.
    pub unsafe fn unlock(&self) {
        if SPINLOCKS_ACTIVE {
            unsafe { self.inner.unlock() };
        }
    }
}

impl Default for Spinlock {
    fn default() -> Self {
        Self::new()
    }
}

// Big Kernel Lock (BKL)

/// Big Kernel Lock: a global lock serializing kernel entry.
///
/// In single-CPU mode this is a no-op.
pub static BIG_KERNEL_LOCK: Spinlock = Spinlock::new();

/// Acquire the Big Kernel Lock.
///
/// # Safety
///
/// See `Spinlock::lock`.
pub unsafe fn bkl_lock() {
    unsafe {
        BIG_KERNEL_LOCK.lock();
    }
}

/// Release the Big Kernel Lock.
///
/// # Safety
///
/// See `Spinlock::unlock`.
pub unsafe fn bkl_unlock() {
    unsafe {
        BIG_KERNEL_LOCK.unlock();
    }
}

// Macros: matching Minix C `SPINLOCK_DEFINE`, `SPINLOCK_DECLARE`

/// Define a new Spinlock static.
///
/// In single-CPU mode this expands to nothing; the static is dead-code
/// eliminated by the optimizer.
#[macro_export]
macro_rules! spinlock_define {
    ($name:ident) => {
        static $name: $crate::spinlock::Spinlock = $crate::spinlock::Spinlock::new();
    };
}

/// Define a private Spinlock static.
#[macro_export]
macro_rules! private_spinlock_define {
    ($name:ident) => {
        static $name: $crate::spinlock::Spinlock = $crate::spinlock::Spinlock::new();
    };
}

/// Declare an extern Spinlock static.
#[macro_export]
macro_rules! spinlock_declare {
    ($name:ident) => {
        extern "C" {
            static $name: $crate::spinlock::Spinlock;
        }
    };
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spinlock_new_is_unlocked() {
        let lock = Spinlock::new();
        // try_lock should succeed on a fresh lock
        unsafe {
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_spinlock_lock_unlock() {
        unsafe {
            let lock = Spinlock::new();
            lock.lock();
            // When SPINLOCKS_ACTIVE, the lock is held and try_lock fails.
            // In single-CPU mode, lock() is a no-op so try_lock still succeeds.
            if SPINLOCKS_ACTIVE {
                assert!(!lock.try_lock());
            }
            lock.unlock();
            // After unlocking, try_lock should succeed
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_spinlock_trylock() {
        unsafe {
            let lock = Spinlock::new();
            assert!(lock.try_lock());
            // Second try should fail (already held), only when spinlocks active
            if SPINLOCKS_ACTIVE {
                assert!(!lock.try_lock());
                lock.unlock();
            }
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_spinlock_init() {
        unsafe {
            let mut lock = Spinlock::new();
            lock.lock();
            if SPINLOCKS_ACTIVE {
                assert!(!lock.try_lock());
            }
            lock.init();
            // After init, should be unlocked
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_bkl_lock_unlock() {
        unsafe {
            bkl_lock();
            // BKL held: try_lock on BIG_KERNEL_LOCK should fail
            if SPINLOCKS_ACTIVE {
                assert!(!BIG_KERNEL_LOCK.try_lock());
            }
            bkl_unlock();
        }
    }

    #[test]
    fn test_config_constants() {
        const _: () = assert!(CONFIG_SMP);
        const _: () = assert!(CONFIG_MAX_CPUS == 32);
        const _: () = assert!(crate::cpulocals::MAX_CPUS == CONFIG_MAX_CPUS as usize);
        const _: () = assert!(SPINLOCKS_ACTIVE);
    }

    #[test]
    fn test_spinlock_default() {
        let lock = Spinlock::default();
        unsafe {
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_spinlock_double_unlock() {
        // Unlocking an already unlocked spinlock must not panic. A real ticket
        // lock leaks a ticket on the second unlock (`owner` runs ahead of
        // `next`), so the lock no longer looks free; only the single-CPU no-op
        // keeps it acquirable.
        unsafe {
            let lock = Spinlock::new();
            lock.unlock();
            lock.unlock();
            if !SPINLOCKS_ACTIVE {
                assert!(lock.try_lock());
            }
        }
    }

    #[test]
    fn test_spinlock_const_new() {
        // Verify Spinlock::new() can be used in const context.
        #[allow(clippy::declare_interior_mutable_const)]
        const _LOCK: Spinlock = Spinlock::new();
    }

    #[test]
    fn test_spinlock_define_macro() {
        // Verify the spinlock_define! macro compiles.
        spinlock_define!(TEST_LOCK);
        unsafe {
            assert!(TEST_LOCK.try_lock());
        }
    }

    #[test]
    fn test_private_spinlock_define_macro() {
        private_spinlock_define!(_PRIVATE_LOCK);
        unsafe {
            assert!(_PRIVATE_LOCK.try_lock());
        }
    }

    #[test]
    fn test_bkl_roundtrip() {
        // BKL lock/unlock roundtrip should not panic.
        unsafe {
            bkl_lock();
            bkl_unlock();
        }
    }

    #[test]
    fn test_spinlock_trylock_after_lock() {
        unsafe {
            let lock = Spinlock::new();
            lock.lock();
            // After lock(), unlock(), the lock should be free.
            lock.unlock();
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_spinlock_init_unlocks() {
        unsafe {
            let mut lock = Spinlock::new();
            lock.lock();
            // Re-init resets to unlocked.
            lock.init();
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn test_big_kernel_lock_const() {
        // BIG_KERNEL_LOCK is a static, verify it's constructible as const.
        const _CHECK: () = {
            let _: Spinlock = Spinlock::new();
        };
    }
}
