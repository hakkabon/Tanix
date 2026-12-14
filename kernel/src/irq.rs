//! Interrupt pending bookkeeping — Phase 7.
//!
//! The GIC is the single interrupt source on this CPU (PPIs 16..31, SPIs
//! 32..1019).  `irq_handler` records every delivered device interrupt in a
//! pending bitmap; the `SYS_WAIT_IRQ` syscall parks the calling task until
//! its IRQ's bit is set (polling the bit with interrupts unmasked).
//!
//! The bitmap covers the user-waitable SPI window (PCI INTx 35..43,
//! virtio-mmio SPIs 48..79) and the PPIs below it; the `SYS_WAIT_IRQ` wait
//! loop treats any recorded IRQ as "serviced and pending".
//!
//! Phase 12 (SMP): the bits are atomics — device SPIs are routed to CPU 0
//! only, but a `SYS_WAIT_IRQ` waiter may be parked in `wfi` on any core,
//! and the `irq_handler` on CPU 0 both records the bit here and SGIs the
//! other cores so their wait loops re-poll it.  Cross-core writers and
//! readers need the atomicity + ordering (AcqRel between the handler's
//! record and a woken core's poll).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::{SpinLock, SyncUnsafeCell};

/// Pending-bitmap size: covers the user-waitable SPI windows plus the PPIs
/// below them.  User syscalls are further restricted to SPIs 32..IRQ_MAX.
pub const IRQ_MAX: usize = 96;

static PENDING: [AtomicBool; IRQ_MAX] = [const { AtomicBool::new(false) }; IRQ_MAX];

// ── Line ownership ───────────────────────────────────────────────────────────
//
// User IRQ syscalls are capabilities, not ambient rights: a task may only
// claim a line granted by its image's `server::irq_caps_for` entry, and a
// line has at most one owning task at a time.  Claims last for the task's
// lifetime (a device server keeps its line across sleeps/polls) and are
// dropped when it dies.  The lock is separate from `SCHED_LOCK` because
// `wait_irq` runs with interrupts unmasked and without the scheduler lock.

struct IrqOwners([u32; IRQ_MAX]);

static OWNER_LOCK: SpinLock = SpinLock::new();
/// Guarded by `OWNER_LOCK`.
static OWNERS: SyncUnsafeCell<IrqOwners> = SyncUnsafeCell::new(IrqOwners([0; IRQ_MAX]));

/// Claim `intid` for `owner`.  Returns `false` when another live task
/// already owns it; re-claiming your own line succeeds.
pub fn claim(intid: u32, owner: u32) -> bool {
    if intid as usize >= IRQ_MAX || owner == 0 {
        return false;
    }
    OWNER_LOCK.lock();
    let owners = unsafe { &mut *OWNERS.get() };
    let slot = &mut owners.0[intid as usize];
    let ok = *slot == 0 || *slot == owner;
    if ok {
        *slot = owner;
    }
    OWNER_LOCK.unlock();
    ok
}

/// Drop every line claimed by a dead task so its replacement can take over.
pub fn release_owner(owner: u32) {
    if owner == 0 {
        return;
    }
    OWNER_LOCK.lock();
    let owners = unsafe { &mut *OWNERS.get() };
    let mut dropped = 0usize;
    for slot in owners.0.iter_mut() {
        if *slot == owner {
            *slot = 0;
            dropped += 1;
        }
    }
    OWNER_LOCK.unlock();
    if dropped != 0 {
        log::debug!(
            "irq: dropped {} line claim(s) for dead task {}",
            dropped,
            owner
        );
    }
}

/// Current owner of `intid` (`0` = unclaimed) — diagnostics.
pub fn owner(intid: u32) -> u32 {
    if intid as usize >= IRQ_MAX {
        return 0;
    }
    OWNER_LOCK.lock();
    let owners = unsafe { &*OWNERS.get() };
    let owner = owners.0[intid as usize];
    OWNER_LOCK.unlock();
    owner
}

/// Record a delivered interrupt (called from `irq_handler`).
pub fn note_pending(intid: u32) {
    if (intid as usize) < IRQ_MAX {
        PENDING[intid as usize].store(true, Ordering::Release);
    }
}

/// True if `intid` has been delivered and not yet consumed.
///
/// Acquire load: the `SYS_WAIT_IRQ` wait loop spins on this bit while the
/// IRQ handler (on CPU 0 — possibly a *different* core, Phase 12) sets it.
/// The `wfi` instruction is `nomem` to the compiler, so a plain load could
/// legally be hoisted out of the loop — the atomic read keeps the loop
/// observing the handler's stores.
pub fn pending(intid: u32) -> bool {
    if (intid as usize) < IRQ_MAX {
        PENDING[intid as usize].load(Ordering::Acquire)
    } else {
        false
    }
}

/// Test-and-clear: consume a recorded interrupt.
pub fn take_pending(intid: u32) -> bool {
    if (intid as usize) < IRQ_MAX {
        PENDING[intid as usize].swap(false, Ordering::AcqRel)
    } else {
        false
    }
}

/// Clear a recorded interrupt.
pub fn clear_pending(intid: u32) {
    if (intid as usize) < IRQ_MAX {
        PENDING[intid as usize].store(false, Ordering::Release);
    }
}
