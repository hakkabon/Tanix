//! Per-CPU state and secondary-core bring-up — Phase 11 (SMP).
//!
//! QEMU's PSCI implementation (v11.0.3, `target/arm/tcg/psci.c`) starts a
//! `CPU_ON` target at the *highest enabled* exception level — EL2 when
//! `virtualization=on` — with the requested entry address in PC and
//! `context_id` in x0 (AArch64).  Each secondary therefore re-runs the
//! kernel's EL2→EL1 drop (`secondary_entry` in main.rs), enables its own
//! MMU / vectors / GIC redistributor / timer, and then parks in its own
//! idle slot, competing for tasks on the single global runqueue.

#![allow(dead_code)]

use crate::arch::aarch64::boot;
use crate::sync::SyncUnsafeCell;

/// Maximum number of CPUs this kernel supports (QEMU `-smp 4`).
pub const MAX_CPUS: usize = 4;

/// Stack size per secondary CPU (they never allocate anything on it —
/// the per-CPU idle context + IRQ frames).
pub const SECONDARY_STACK_SIZE: usize = 0x1_0000; // 64 KiB

/// Boot stacks for secondary CPUs (CPU 1..MAX_CPUS-1).  `secondary_entry`
/// (main.rs) picks its stack from `mpidr()`:  base + (cpu-1) * size.
///
/// Lives in BSS (zeroed by the primary before any secondary starts).
///
/// The wrapper must be `align(0x10000)`: a plain `[u8; N]` has alignment 1,
/// so the linker could place it at an odd address, and the secondary's
/// first `stp` (16-byte paired store) then raises an alignment fault
/// (DFSC 0x21) before Rust even runs.
#[repr(C, align(0x10000))]
pub struct SecondaryStacks([u8; SECONDARY_STACK_SIZE * (MAX_CPUS - 1)]);

/// The pointer is used by `secondary_entry` (assembly) before any Rust
/// code runs on that CPU; Rust never accesses the bytes.
#[no_mangle]
pub static SECONDARY_STACKS: SyncUnsafeCell<SecondaryStacks> =
    SyncUnsafeCell::new(SecondaryStacks([0u8; SECONDARY_STACK_SIZE * (MAX_CPUS - 1)]));

/// "No switch in flight" marker for [`PerCpu::switch_from`].
pub const NO_SLOT: usize = usize::MAX;

/// Per-CPU runtime state.
pub struct PerCpu {
    /// Scheduler slot this CPU is currently executing (0 = boot context
    /// on CPU 0; the CPU's own idle slot on secondaries).
    ///
    /// Written only by the owning CPU (Phase 12: plain, not atomic —
    /// other cores never read it).
    pub current: usize,
    /// Scheduler slot this CPU was executing when it entered the most
    /// recent `context_switch*`, or [`NO_SLOT`].
    ///
    /// Set immediately before the switch stub releases `SCHED_LOCK` and
    /// cleared at this CPU's next scheduler entry — by then the stub has
    /// reloaded `TTBR0_EL1`, so the recorded task's page table is provably
    /// no longer installed here.  This is what lets `kill_task_locked`
    /// defer freeing a task's tables until every CPU that ever ran it has
    /// left it (see `task::switch_unlock` / `task::reap_previous_switch`).
    ///
    /// Written and read only by the owning CPU, always under `SCHED_LOCK`.
    pub switch_from: usize,
    /// Brought up via PSCI CPU_ON.
    ///
    /// Phase 12: atomic — `set_online` runs on CPU 0 while the poke paths
    /// (`poke_idle_secondaries` / `poke_other_cpus`) read it from any core.
    pub online: core::sync::atomic::AtomicBool,
}

/// Indexed by `cpu_index()`.
///
/// Each CPU creates `&mut` references only to its own element; `CPUS.get()`
/// is a raw pointer so the array-wide access does not alias another core's
/// element.
pub static CPUS: SyncUnsafeCell<[PerCpu; MAX_CPUS]> = SyncUnsafeCell::new([
    PerCpu {
        current: 0,
        switch_from: NO_SLOT,
        online: core::sync::atomic::AtomicBool::new(false),
    },
    PerCpu {
        current: 0,
        switch_from: NO_SLOT,
        online: core::sync::atomic::AtomicBool::new(false),
    },
    PerCpu {
        current: 0,
        switch_from: NO_SLOT,
        online: core::sync::atomic::AtomicBool::new(false),
    },
    PerCpu {
        current: 0,
        switch_from: NO_SLOT,
        online: core::sync::atomic::AtomicBool::new(false),
    },
]);

/// Index of the CPU currently executing this code (MPIDR Aff0).
#[inline]
pub fn cpu_index() -> usize {
    (boot::mpidr() & 0xFF) as usize
}

/// This CPU's record.  `current`/`switch_from` are only ever touched by the
/// owning CPU (the `online` flag is atomic and may be read from any core).
pub fn current_cpu() -> &'static PerCpu {
    let idx = cpu_index();
    debug_assert!(idx < MAX_CPUS);
    unsafe { &*CPUS.get().cast::<PerCpu>().add(idx) }
}

/// Mutable access to this CPU's record.  See [`current_cpu`]: the raw
/// element pointer keeps other cores' elements out of the borrow.
pub fn current_cpu_mut() -> &'static mut PerCpu {
    let idx = cpu_index();
    debug_assert!(idx < MAX_CPUS);
    unsafe { &mut *CPUS.get().cast::<PerCpu>().add(idx) }
}

/// Scheduler slot this CPU is running right now.
#[inline]
pub fn current_idx() -> usize {
    current_cpu().current
}

#[inline]
pub fn set_current(idx: usize) {
    current_cpu_mut().current = idx;
}

/// Record the slot whose page table this CPU is leaving for the switch that
/// is about to release `SCHED_LOCK`.  Caller holds `SCHED_LOCK`.
#[inline]
pub fn set_switch_from(idx: usize) {
    current_cpu_mut().switch_from = idx;
}

/// Take (and clear) this CPU's outgoing-switch record.  Returns
/// [`NO_SLOT`] when no switch is in flight.  Caller holds `SCHED_LOCK`.
#[inline]
pub fn take_switch_from() -> usize {
    let cpu = current_cpu_mut();
    let idx = cpu.switch_from;
    cpu.switch_from = NO_SLOT;
    idx
}

pub fn set_online(cpu: usize) {
    debug_assert!(cpu < MAX_CPUS);
    let p = unsafe { &(*CPUS.get().cast::<PerCpu>().add(cpu)).online };
    p.store(true, core::sync::atomic::Ordering::Release);
}

pub fn is_online(cpu: usize) -> bool {
    if cpu >= MAX_CPUS {
        return false;
    }
    let p = unsafe { &(*CPUS.get().cast::<PerCpu>().add(cpu)).online };
    p.load(core::sync::atomic::Ordering::Acquire)
}

/// The scheduler slot that serves as CPU `cpu`'s idle fallback:
///   • CPU 0 → slot 0 (the kernel boot context, which halts when idle).
///   • CPU n → a dedicated per-CPU idle task slot (sched::task::IDLE_SLOT_BASE + n - 1).
pub fn idle_slot(cpu: usize) -> usize {
    if cpu == 0 {
        0
    } else {
        crate::sched::task::IDLE_SLOT_BASE + cpu - 1
    }
}

/// MPIDR value PSCI needs to address CPU `cpu` (QEMU `virt`: Aff0 only).
pub fn mpidr_for(cpu: usize) -> u64 {
    cpu as u64
}

/// Bring up the secondary cores.
///
/// 1. Allocate each secondary's idle task slot (before any secondary can
///    run scheduler code).
/// 2. Release each secondary from QEMU's PSCI power-off state: it starts
///    at EL2, drops to EL1 and idles.
///
/// Safe to call with the system still single-threaded (kmain, IRQs
/// masked); secondaries begin racing for the runqueue as soon as their
/// per-CPU init completes.
///
/// IRQs must stay masked for the whole call: `add_idle` holds SCHED_LOCK,
/// and with the preemption tick armed an interrupt taken mid-critical-
/// section would re-enter the lock on this CPU (`tick_preempt` → spinlock
/// self-deadlock).  The first task switch (`sched::enter`) restores the
/// target task's own unmasked PSTATE.
pub fn bring_up() {
    let daif: u64;
    unsafe {
        core::arch::asm!(
            "mrs {d}, daif",
            "msr daifset, #2",
            d = out(reg) daif,
            options(nomem, nostack)
        );
    }
    let _ = daif; // boot path stays masked until the first context switch

    set_online(0);

    for cpu in 1..MAX_CPUS {
        crate::sched::task::add_idle(cpu);
    }

    for cpu in 1..MAX_CPUS {
        extern "C" {
            fn secondary_entry();
        }
        let entry = secondary_entry as unsafe extern "C" fn() as usize as u64;
        let ret = crate::arch::aarch64::psci::cpu_on(mpidr_for(cpu), entry, 0);
        log::info!("smp: PSCI CPU_ON(cpu {}) → {}", cpu, ret);
        if ret == 0 {
            set_online(cpu);
        } else {
            log::warn!(
                "smp: CPU {} not available ({} — run QEMU with -smp {}?)",
                cpu,
                ret,
                MAX_CPUS
            );
        }
    }
}
