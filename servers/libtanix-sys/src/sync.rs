//! `static`-friendly interior mutability for server state.
//!
//! A server is a single-threaded EL0 task: its globals are only touched by
//! that task, between syscalls.  Using `static mut` still invites aliasing
//! UB because Rust cannot see that the bytes change through a shared
//! reference; `SyncUnsafeCell` makes every access an explicit `unsafe`
//! operation and keeps the compiler from folding reads.
//!
//! There is no lock here: server globals are owned by one task, so the
//! caller only has to avoid keeping two live `&mut` to the same value.

use core::cell::UnsafeCell;

/// Interior-mutable static storage for the single-threaded server model.
#[repr(transparent)]
pub struct SyncUnsafeCell<T: ?Sized> {
    value: UnsafeCell<T>,
}

// SAFETY: a server has one execution context.  The type is `Sync` only so
// it can be placed in a `static`; callers must still honor the single-task
// access rule documented above.
unsafe impl<T: ?Sized> Sync for SyncUnsafeCell<T> {}

impl<T> SyncUnsafeCell<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    /// Raw pointer to the contents; does not create a reference.
    #[inline]
    pub const fn get(&self) -> *mut T {
        self.value.get()
    }
}
