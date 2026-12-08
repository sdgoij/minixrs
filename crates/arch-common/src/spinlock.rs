//! Ticket spinlock shared by every architecture.
//!
//! A test-and-set lock lets a late CPU starve under contention; a ticket lock
//! hands out tickets in arrival order, so every waiter is served exactly once.
//! The algorithm is the one in `.notes/smp.md` section 4.3.
//!
//! The activation policy belongs to the caller. `arch-x86_64` keeps every
//! operation a no-op while `SPINLOCKS_ACTIVE` is false, so a single-CPU boot
//! pays nothing. This type is always a real lock; it does not read `CONFIG_SMP`.

use core::sync::atomic::{AtomicU32, Ordering};

/// A FIFO ticket lock.
///
/// `next` is the ticket the next caller will take; `owner` is the ticket
/// currently allowed to run. The lock is free exactly when the two are equal.
pub struct Spinlock {
    next: AtomicU32,
    owner: AtomicU32,
}

impl Spinlock {
    /// Create an unlocked lock.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next: AtomicU32::new(0),
            owner: AtomicU32::new(0),
        }
    }

    /// Acquire the lock, spinning until this caller's ticket is served.
    ///
    /// # Safety
    ///
    /// The caller must not already hold the lock, and must only spin where the
    /// holder cannot be preempted on this CPU (interrupts disabled, or a
    /// scheduler that will not schedule another thread on the same CPU).
    pub unsafe fn lock(&self) {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        while self.owner.load(Ordering::Acquire) != ticket {
            core::hint::spin_loop();
        }
    }

    /// Try to acquire the lock without waiting.
    ///
    /// Succeeds only when the lock is free. A caller whose ticket is already in
    /// `next` (a spinner) is never overtaken: a free lock requires
    /// `owner == next`, and a busy one fails that comparison before any CAS, so
    /// a late arrival cannot skip the queue.
    ///
    /// # Safety
    ///
    /// The caller must not already hold the lock.
    pub unsafe fn try_lock(&self) -> bool {
        let next = self.next.load(Ordering::Relaxed);
        let owner = self.owner.load(Ordering::Relaxed);
        if owner != next {
            return false;
        }
        self.next
            .compare_exchange(
                next,
                next.wrapping_add(1),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Release the lock, serving the next waiting ticket.
    ///
    /// # Safety
    ///
    /// The caller must hold the lock.
    pub unsafe fn unlock(&self) {
        self.owner.fetch_add(1, Ordering::Release);
    }

    /// Report whether a ticket is outstanding (held or still waiting).
    ///
    /// This is a racy snapshot for diagnostics only. It is not a
    /// synchronisation primitive and must not gate a decision.
    pub fn is_locked(&self) -> bool {
        self.owner.load(Ordering::Relaxed) != self.next.load(Ordering::Relaxed)
    }
}

impl Default for Spinlock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use self::std::sync::Arc;
    use self::std::thread;

    #[test]
    fn new_is_const() {
        // Constructing in a const item proves `new` is usable for statics.
        const _CHECK: () = {
            let _: Spinlock = Spinlock::new();
        };
    }

    #[test]
    fn fresh_lock_is_free() {
        let lock = Spinlock::new();
        assert!(!lock.is_locked());
        unsafe {
            assert!(lock.try_lock());
        }
    }

    #[test]
    fn try_lock_fails_while_held() {
        let lock = Spinlock::new();
        unsafe {
            assert!(lock.try_lock());
            assert!(lock.is_locked());
            assert!(!lock.try_lock());
            lock.unlock();
            assert!(!lock.is_locked());
            assert!(lock.try_lock());
            lock.unlock();
        }
    }

    #[test]
    fn lock_unlock_roundtrip() {
        let lock = Spinlock::new();
        unsafe {
            lock.lock();
            assert!(lock.is_locked());
            assert!(!lock.try_lock());
            lock.unlock();
            assert!(!lock.is_locked());
            assert!(lock.try_lock());
            lock.unlock();
        }
    }

    #[test]
    fn try_lock_does_not_overtake_a_waiting_ticket() {
        // Drive the queue on one thread with the same atomic steps `lock`
        // takes, then check a free-lock test cannot jump a queued waiter.
        let lock = Spinlock::new();
        // CPU A takes ticket 0 and holds the lock.
        let holder = lock.next.fetch_add(1, Ordering::Relaxed);
        assert_eq!(holder, 0);
        assert!(lock.is_locked());
        // CPU B queues behind A with ticket 1 and must not barge in.
        let waiter = lock.next.fetch_add(1, Ordering::Relaxed);
        assert_eq!(waiter, 1);
        unsafe {
            assert!(!lock.try_lock());
        }
        // A releases; B becomes the owner.
        lock.owner.fetch_add(1, Ordering::Release);
        assert_eq!(lock.owner.load(Ordering::Acquire), waiter);
        // B releases; the lock is idle and a fresh try_lock succeeds.
        lock.owner.fetch_add(1, Ordering::Release);
        unsafe {
            assert!(lock.try_lock());
            lock.unlock();
        }
    }

    #[test]
    fn second_thread_cannot_enter_while_held() {
        let lock = Arc::new(Spinlock::new());
        unsafe {
            lock.lock();
        }
        let peer = Arc::clone(&lock);
        let entered = thread::spawn(move || unsafe { peer.try_lock() });
        assert!(matches!(entered.join(), Ok(false)));
        unsafe {
            lock.unlock();
            assert!(lock.try_lock());
            lock.unlock();
        }
    }

    #[test]
    fn two_threads_serialise() {
        // The counter is read then written under the lock; a lost mutual
        // exclusion shows up as a short total.
        const PER_THREAD: u32 = 2_000;
        let lock = Arc::new(Spinlock::new());
        let counter = Arc::new(AtomicU32::new(0));

        let lock_a = Arc::clone(&lock);
        let counter_a = Arc::clone(&counter);
        let worker_a = thread::spawn(move || {
            for _ in 0..PER_THREAD {
                unsafe {
                    lock_a.lock();
                    let value = counter_a.load(Ordering::Relaxed);
                    counter_a.store(value + 1, Ordering::Relaxed);
                    lock_a.unlock();
                }
            }
        });

        let lock_b = Arc::clone(&lock);
        let counter_b = Arc::clone(&counter);
        let worker_b = thread::spawn(move || {
            for _ in 0..PER_THREAD {
                unsafe {
                    lock_b.lock();
                    let value = counter_b.load(Ordering::Relaxed);
                    counter_b.store(value + 1, Ordering::Relaxed);
                    lock_b.unlock();
                }
            }
        });

        worker_a.join().expect("worker A panicked");
        worker_b.join().expect("worker B panicked");
        assert_eq!(counter.load(Ordering::Relaxed), 2 * PER_THREAD);
    }
}
