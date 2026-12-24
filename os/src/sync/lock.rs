//! IRQ-safe leaf lock for the event state.
//!
//! On the bare-metal kernel target this disables S-mode interrupts for the
//! duration of the critical section (composing safely with the scheduler's
//! own `IrqLock`).  On host targets — used by the offline mock tests — it is a
//! short spin lock so work-queue tests can exercise real multi-threaded races.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "riscv64")]
#[inline]
fn critical_enter() -> bool {
    crate::arch::irq_disable()
}

#[cfg(target_arch = "riscv64")]
#[inline]
fn critical_exit(prev: bool) {
    crate::arch::irq_restore(prev);
}

#[cfg(not(target_arch = "riscv64"))]
#[inline]
fn critical_enter() -> bool {
    false
}

#[cfg(not(target_arch = "riscv64"))]
#[inline]
fn critical_exit(_prev: bool) {}

/// Leaf critical-section lock: locks are never held across blocking or I/O.
pub(crate) struct IrqSafeLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for IrqSafeLock<T> {}
unsafe impl<T: Send> Send for IrqSafeLock<T> {}

pub(crate) struct IrqSafeLockGuard<'a, T> {
    lock: &'a IrqSafeLock<T>,
    prev_critical: bool,
}

impl<T> IrqSafeLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    pub fn lock(&self) -> IrqSafeLockGuard<'_, T> {
        let prev_critical = critical_enter();
        loop {
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
            #[cfg(target_arch = "riscv64")]
            {
                // Single hart with interrupts disabled: contention means a
                // recursive acquisition on the same hart, which would
                // otherwise deadlock silently.
                critical_exit(prev_critical);
                panic!("IrqSafeLock recursive/contended lock on single hart");
            }
            #[cfg(not(target_arch = "riscv64"))]
            {
                core::hint::spin_loop();
            }
        }
        IrqSafeLockGuard {
            lock: self,
            prev_critical,
        }
    }
}

impl<T> Deref for IrqSafeLockGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqSafeLockGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqSafeLockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        critical_exit(self.prev_critical);
    }
}
