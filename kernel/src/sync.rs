//! Minimal IRQ-safe spinlock — Phase 11 (SMP).
//!
//! The kernel schedules with IRQs masked (exception entry masks DAIF),
//! so a plain spinlock suffices: no IRQ can fire on the spinning CPU
//! while it waits, and the holder can never be preempted mid-critical-
//! section by an interrupt on the same CPU.

#![allow(dead_code)]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

/// Interior-mutable storage for kernel `static`s.
///
/// This replaces `static mut`: obtaining a reference to the contents is an
/// explicit `unsafe` operation, and `UnsafeCell` tells the compiler that the
/// bytes may change through a shared reference (so repeated reads are not
/// folded).  It deliberately provides **no** synchronization — every static
/// using this type must document how accesses are serialized:
///
///   • by a spinlock (`SCHED_LOCK`, `FRAME_LOCK`, a subsystem lock),
///   • by single-CPU ownership (per-CPU state touched only by its CPU), or
///   • by the single-threaded boot phase (write once, then read-only).
///
/// Creating references to the contents while another core holds a `&mut`
/// into the same object is still undefined behaviour; the safety contract on
/// each accessor makes that the caller's responsibility, as with any
/// `UnsafeCell` wrapper.
#[repr(transparent)]
pub struct SyncUnsafeCell<T: ?Sized> {
    value: UnsafeCell<T>,
}

// SAFETY: `SyncUnsafeCell` adds no implicit synchronization.  It is `Sync` so
// it can live in a `static`; the access rules above are enforced by the
// kernel's lock discipline, not by the type system.
unsafe impl<T: ?Sized> Sync for SyncUnsafeCell<T> {}

impl<T> SyncUnsafeCell<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    /// Raw pointer to the contents.  Does not create a reference, so it is
    /// safe to call while other CPUs access other parts of the same static.
    #[inline]
    pub const fn get(&self) -> *mut T {
        self.value.get()
    }
}

/// Simple acquire/release spinlock.
///
/// `#[repr(C)]` pins the layout for `context_switch_unlock` (switch.s):
/// `held` is a single byte at offset 0, released with `stlrb`.
#[repr(C)]
pub struct SpinLock {
    held: AtomicBool,
}

impl SpinLock {
    pub const fn new() -> Self {
        Self {
            held: AtomicBool::new(false),
        }
    }

    /// Acquire the lock, spinning with `pause`-style backoff.
    pub fn lock(&self) {
        while self.held.swap(true, Ordering::Acquire) {
            while self.held.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
        }
    }

    /// Release the lock.
    pub fn unlock(&self) {
        self.held.store(false, Ordering::Release);
    }

    /// True if any CPU currently holds the lock (debugging aid).
    pub fn is_locked(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }
}
