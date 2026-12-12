//! Kernel-side implementation of the Phase-6 SVC syscall interface.
//!
//! Servers run at EL0 in their own address spaces (per-task TTBR0) and call
//! the kernel with `svc #0`: the syscall number in x0, arguments in x1-x3,
//! result in x0 (vectors.s dispatches EC 0x15 to `tanix_syscall`).
//!
//! IPC model (Minix `send` / `receive`):
//!   • `send(dst, msg)` blocks the sender until the receiver *accepts* the
//!     message (rendezvous).  The kernel copies the message, so the sender's
//!     buffer only needs to be valid while the sender is blocked.
//!   • `receive(filter, out)` blocks until a message from a matching sender
//!     arrives; the kernel copies it into `out` and stamps `src`.
//!   • A sender that cannot rendezvous immediately parks itself in the
//!     receiver's `pending_senders` queue and blocks until the receiver
//!     picks the message up.
//!
//! Address-space notes (Phase 6):
//!   • The kernel runs with the *current* task's TTBR0 active.  The task's
//!     own pages are mapped EL1-accessible (AP 0b01), so pointers the task
//!     passes in are directly dereferenceable — except when the target of
//!     the copy is another task's memory (receive buffers of blocked
//!     receivers).  Those are written under the receiver's own table via
//!     `with_ttbr0`.
//!   • `PendingSend` stores the message *by value*, copied while the
//!     sender's table is still active, so no cross-address-space pointers
//!     are kept.
//!   • `alloc_frames` / `free_frames` map / demote the frames in the
//!     *calling* task's table (identity VA == phys), so the returned
//!     physical base stays directly dereferenceable by the server.
//!
//! Locking (Phase 11, SMP): the whole syscall dispatch runs under
//! `SCHED_LOCK`.  Blocking syscalls switch away with
//! `context_switch_unlock`, which releases the lock *between* saving the
//! current context and restoring the next one; the dispatcher tracks that
//! with the `switched` flag so its tail (wakeup-preemption + unlock) is
//! skipped after a real switch.  `SYS_WAIT_IRQ` is special: its wait loop
//! runs with IRQs unmasked, so it executes *without* the lock (a tick
//! landing while the lock was held would spin forever on the same core),
//! and `SYS_YIELD` / `SYS_EXIT` re-acquire the lock themselves.

use crate::mem::{frame, page_table, user, PAGE_SIZE};
use crate::sched::task::{
    current_authority, current_ttbr0, find_live_task, kill_task_locked, poke_idle_secondaries,
    reap_previous_switch_locked, sched_lock, switch_unlock, Scheduler,
};
use crate::sched::{Message, PendingSend, StagedSend, TaskId, TaskState, M_ANY};

/// Task-control / ownership denial: the caller lacks the capability.
const EPERM: i32 = -1;
/// Frame ownership denial: the run exists but belongs to another task.
const EACCES: i32 = -13;
/// The image's fixed region is still mapped/executing on another CPU;
/// `exec`/`spawn` must be retried once the old instance has switched away.
const EBUSY: i32 = -16;

// ── Syscall numbers (must match `servers/libtanix-sys/src/sys.rs`) ────────────

pub const SYS_SEND: u64 = 0;
pub const SYS_RECEIVE: u64 = 1;
pub const SYS_SPAWN: u64 = 2;
pub const SYS_WHO: u64 = 3;
pub const SYS_EXIT_TASK: u64 = 4;
pub const SYS_EXIT: u64 = 5;
pub const SYS_ALLOC_FRAMES: u64 = 6;
pub const SYS_FREE_FRAMES: u64 = 7;
pub const SYS_LOG: u64 = 8;
pub const SYS_WAIT_IRQ: u64 = 9; // Phase 7: block until a device IRQ fires
pub const SYS_YIELD: u64 = 10; // Phase 7: cooperative yield (RR rotation)
pub const SYS_SHARE_FRAMES: u64 = 11; // Phase 8: map frames into another task's table
pub const SYS_UNSHARE_FRAMES: u64 = 12; // Phase 8: demote frames in another task's table
pub const SYS_SLEEP: u64 = 13; // Phase 8: block until the tick counter passes a deadline
pub const SYS_EXEC: u64 = 14; // Phase 9: exec an embedded app image (replaces a running instance)
pub const SYS_MAP_DEVICE: u64 = 15; // Phase 10: identity-map a device-MMIO window (PCI ECAM/BARs)
pub const SYS_IRQ_PENDING: u64 = 16; // Phase 10: non-blocking "device IRQ delivered?" poll
pub const SYS_CACHE_SYNC: u64 = 17; // Phase 16: clean/invalidate caches after DMA ownership transfer
pub const SYS_SEC_STORAGE_PUT: u64 = 18; // Phase 17: tuck a ≤232 B blob into the EL3 secure store
pub const SYS_SEC_STORAGE_GET: u64 = 19; // Phase 17: read a blob back out of the secure store
pub const SYS_KEYBOX_GEN: u64 = 20; // Phase 17: mint a key inside the EL3 keybox (never exported)
pub const SYS_KEYBOX_SEAL: u64 = 21; // Phase 17: seal a buffer with a key that never leaves EL3
pub const SYS_KEYBOX_UNSEAL: u64 = 22; // Phase 17: inverse of SYS_KEYBOX_SEAL
pub const SYS_ATTEST: u64 = 23; // Phase 17: EL3 quote of this task's own image
pub const SYS_MAP_DEMAND: u64 = 24; // Phase 19: declare a zero-fill demand-paging window
pub const SYS_MAP_COW: u64 = 25; // Phase 19: map a frame run into a task as copy-on-write
pub const SYS_MAP_CAP: u64 = 26; // Phase 19: map a capability-gated MMIO window

// ── Active TTBR0 helpers ──────────────────────────────────────────────────────

/// Read the currently active TTBR0_EL1.
unsafe fn active_ttbr0() -> u64 {
    let t: u64;
    core::arch::asm!("mrs {0}, ttbr0_el1", out(reg) t, options(nomem, nostack));
    t
}

/// Run `f` with the task table `ttbr0` active (the kernel's own table when
/// 0), restoring the previous table afterwards.  Each switch flushes the
/// TLB (we use no ASIDs).
///
/// Safe to use for *live* tasks only; `ttbr0` must not be a dead task's
/// (freed) tables.
///
/// # Safety
/// Must be called from EL1.
unsafe fn with_ttbr0<T>(ttbr0: u64, f: impl FnOnce() -> T) -> T {
    let cur = active_ttbr0();
    if ttbr0 != cur {
        core::arch::asm!(
            "msr ttbr0_el1, {0}",
            "isb",
            in(reg) ttbr0,
            options(nomem, nostack)
        );
        page_table::flush_tlb();
    }
    let r = f();
    if ttbr0 != cur {
        core::arch::asm!(
            "msr ttbr0_el1, {0}",
            "isb",
            in(reg) cur,
            options(nomem, nostack)
        );
        page_table::flush_tlb();
    }
    r
}

// ── IPC ───────────────────────────────────────────────────────────────────────

/// Deliver `msg` (already copied out of the sender's address space) into
/// `dst`'s receive buffer, stamping `src`.
///
/// The receiver's buffer was validated when it blocked in `receive`; this
/// copy translates it again through the receiver's page table and writes
/// the physical pages, so no TTBR0 switch is needed.  Returns `Err` if the
/// receiver's mapping changed and the buffer is no longer writable.
///
/// # Safety
/// `dst` must be a live, blocked-in-receive task.
unsafe fn deliver(dst: &mut crate::sched::task::Task, src: u32, msg: &Message) -> Result<(), ()> {
    let mut m = *msg;
    m.src = src;
    user::copy_to_user(
        dst.ttbr0,
        dst.recv_buf,
        &m as *const Message as *const u8,
        core::mem::size_of::<Message>(),
    )?;
    dst.recv_blocked = false;
    dst.state = TaskState::Ready;
    // Phase 11: the receiver may be picked up by a parked secondary —
    // poke them so the wake does not wait for the next tick on this core.
    poke_idle_secondaries();
    Ok(())
}

/// Park the current task (its state must already be Blocked / Zombie) and
/// switch to the best runnable task for this CPU.
///
/// # Safety / locking (Phase 11)
/// Requires `SCHED_LOCK` held and interrupts masked — the caller is the
/// syscall dispatcher, which runs the whole syscall under the lock.  The
/// switch releases the lock between saving and restoring; `*switched` is
/// set first so the dispatcher tail knows the lock is already free.
unsafe fn switch_away(sched: &mut Scheduler, from_idx: usize, switched: &mut bool) {
    let cpu = crate::smp::cpu_index();
    let next = sched.pick_next(cpu);
    sched.set_state(next, TaskState::Running);
    crate::smp::set_current(next);
    *switched = true;
    switch_unlock(sched_lock(), from_idx, next);
}

/// `send(dst, msg)` syscall.
unsafe fn sys_send(dst: u32, msg: u64, switched: &mut bool) -> i32 {
    // Snapshot the message once; every later use is the kernel copy, so a
    // user pointer can never be re-dereferenced after validation.
    let mut m = Message::new(0);
    if user::copy_from_user(
        current_ttbr0(),
        &mut m as *mut Message as *mut u8,
        msg,
        core::mem::size_of::<Message>(),
    )
    .is_err()
    {
        return user::EFAULT;
    }

    let sched = crate::sched::task::scheduler();
    let me = sched.current_id().0;
    let my_idx = crate::smp::current_idx();

    if dst == me {
        return -2; // self-send is an error
    }
    let dst_idx = match sched.task_idx(TaskId(dst)) {
        Some(i) => i,
        None => return -3, // no such task
    };

    let (dst_blocked, dst_filter) = {
        let t = sched.task_at(dst_idx).expect("task index out of range");
        (t.recv_blocked, t.recv_filter)
    };

    if dst_blocked && (dst_filter == M_ANY || dst_filter == me as i32) {
        // Rendezvous: receiver is waiting for us — copy directly.
        let dst_task = sched.task_at_mut(dst_idx).unwrap();
        if deliver(dst_task, me, &m).is_err() {
            return user::EFAULT;
        }
        sched.set_woken(dst_idx);
        log::trace!("ipc: {} → {} rendezvous (direct)", me, dst);
        return 0;
    }

    // Receiver not waiting — park ourselves as a pending sender.  Copy the
    // message now, while our table is still active (the receiver runs on a
    // different TTBR0 and must not dereference our pointers later).
    //
    // If the receiver's send queue is full we never drop the message: we
    // block in a queue-wait state and the receiver's `receive` delivers the
    // staged message directly the moment its filter matches (see
    // `sys_receive`).  Dropping a reply because the queue was full would
    // deadlock request/response pairs (the wm once lost the display's
    // MODE_REPLY this way).
    let queued = {
        let dst_task = sched.task_at_mut(dst_idx).unwrap();
        match dst_task.pending_senders.iter_mut().find(|s| s.is_none()) {
            Some(slot) => {
                *slot = Some(PendingSend { src: me, msg: m });
                true
            }
            None => false, // receiver's send queue full
        }
    };
    if !queued {
        // Queue full — stage the message on ourselves and block.  The only
        // way out is the receiver's `receive` delivering it directly, so a
        // resumed send knows its message was consumed.
        log::trace!("ipc: {} → {} queue full, staging send", me, dst);
        {
            let t = sched.task_at_mut(my_idx).unwrap();
            t.send_full_wait = Some(StagedSend {
                dst,
                src: me,
                msg: m,
            });
            t.state = TaskState::Blocked;
        }
        switch_away(sched, my_idx, switched);
        return 0; // delivered by the receiver's receive
    }

    log::trace!("ipc: {} → {} queued, sender blocks", me, dst);
    sched.set_state(my_idx, TaskState::Blocked);
    switch_away(sched, my_idx, switched);
    0
}

/// `receive(filter, out)` syscall.  Returns the sender's id (or -errno).
unsafe fn sys_receive(filter: i32, out: u64, switched: &mut bool) -> i32 {
    let ttbr0 = current_ttbr0();
    if user::validate(ttbr0, out, core::mem::size_of::<Message>(), true).is_err() {
        return user::EFAULT;
    }

    let sched = crate::sched::task::scheduler();
    let my_idx = crate::smp::current_idx();
    let my_id = sched.current_id().0;

    // Any pending sender already waiting for us?  The parked message is a
    // kernel value copy; deliver it through the validated user buffer.
    let pending = {
        let t = sched.task_at_mut(my_idx).unwrap();
        let mut found = None;
        for slot in t.pending_senders.iter_mut() {
            if let Some(p) = *slot {
                if filter == M_ANY || p.src == filter as u32 {
                    *slot = None;
                    found = Some(p);
                    break;
                }
            }
        }
        found
    };
    if let Some(p) = pending {
        let mut m = p.msg;
        m.src = p.src;
        if user::copy_to_user(
            ttbr0,
            out,
            &m as *const Message as *const u8,
            core::mem::size_of::<Message>(),
        )
        .is_err()
        {
            return user::EFAULT;
        }
        if let Some(src_idx) = sched.task_idx(TaskId(p.src)) {
            let t = sched.task_at_mut(src_idx).unwrap();
            if t.state != TaskState::Zombie {
                // Skip a sender killed while parked — its message is
                // dropped with it (never revive a zombie).
                t.state = TaskState::Ready;
                sched.set_woken(src_idx);
                log::trace!("ipc: {} wakes pending sender {}", my_idx, p.src);
                poke_idle_secondaries();
            }
        }
        return p.src as i32;
    }

    // Nothing parked matches our filter.  A sender may be staged on us
    // because its send hit our full queue before we ever got here — deliver
    // the staged message directly instead of blocking (the sender keeps
    // `send_full_wait` set until this point).
    for idx in 1..crate::sched::task::MAX_TASKS {
        let Some(t) = sched.task_at_mut(idx) else {
            continue;
        };
        let hit = t
            .send_full_wait
            .is_some_and(|s| s.dst == my_id && (filter == M_ANY || s.src == filter as u32));
        if hit && t.state != TaskState::Zombie {
            let s = t.send_full_wait.take().unwrap();
            let mut m = s.msg;
            m.src = s.src;
            if user::copy_to_user(
                ttbr0,
                out,
                &m as *const Message as *const u8,
                core::mem::size_of::<Message>(),
            )
            .is_err()
            {
                return user::EFAULT;
            }
            t.state = TaskState::Ready;
            sched.set_woken(idx);
            log::trace!("ipc: {} delivers staged send from {}", my_idx, s.src);
            poke_idle_secondaries();
            return s.src as i32;
        }
    }

    // Nothing available — block until a sender rendezvouses with us.  The
    // buffer was validated above; `deliver` re-checks it against our table
    // when the message actually arrives.
    {
        let t = sched.task_at_mut(my_idx).unwrap();
        t.recv_blocked = true;
        t.recv_filter = filter;
        t.recv_buf = out;
        t.state = TaskState::Blocked;
    }
    switch_away(sched, my_idx, switched);

    // Resumed: the sender already copied the message into our buffer.
    // Read only the kernel-visible sender stamp through the same check.
    let mut m = Message::new(0);
    if user::copy_from_user(
        ttbr0,
        &mut m as *mut Message as *mut u8,
        out,
        core::mem::size_of::<Message>(),
    )
    .is_err()
    {
        return user::EFAULT;
    }
    m.src as i32
}

// ── Process-management syscalls ───────────────────────────────────────────────

/// Copy a task/image name out of the caller's address space.  Returns the
/// string slice or a syscall error (`EFAULT` for a bad pointer, `-E2BIG`
/// for a name that does not fit in the 16-byte ABI buffer).
unsafe fn read_name(name: u64, buf: &mut [u8; 16]) -> Result<&str, i32> {
    let n = match user::copy_cstr_from_user(current_ttbr0(), name, buf) {
        Ok(n) => n,
        Err(user::EFAULT) => return Err(user::EFAULT),
        Err(_) => return Err(-5),
    };
    core::str::from_utf8(&buf[..n]).map_err(|_| -5)
}

/// `spawn(name) -> new task id | -errno`.  Name is a NUL-terminated string
/// in the caller's memory.
///
/// Requires `AUTH_SPAWN`, and the created image may not carry authority
/// bits the caller does not already hold (a process manager cannot be
/// forged by an app).  The child's parent is the caller.
unsafe fn sys_spawn(name: u64) -> i32 {
    let caller = crate::sched::task::current_id();
    let authority = current_authority();
    if authority & crate::server::AUTH_SPAWN == 0 {
        log::warn!(
            "spawn: task '{}' denied (no SPAWN authority)",
            crate::sched::task::current_name()
        );
        return EPERM;
    }
    let mut buf = [0u8; 16];
    let s = match read_name(name, &mut buf) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let granted = crate::server::authority_for(s);
    if granted & !authority != 0 {
        log::warn!(
            "spawn: task '{}' cannot grant authority {:#x} to '{}'",
            crate::sched::task::current_name(),
            granted,
            s
        );
        return EPERM;
    }
    match crate::server::spawn_by_name_as_locked(s, caller, granted) {
        Ok(id) => id.0 as i32,
        Err(e) => e,
    }
}

/// `exec(name)` — Phase 9.  Load an app from the kernel's embedded image
/// registry and start it, *replacing* any live instance of the same image
/// (the images link at fixed addresses, so at most one instance can run).
/// Returns the new task id (or -errno).
///
/// Requires `AUTH_EXEC`; the caller may not mint an image with authority
/// it lacks, and may only retire a live instance it owns or has
/// `AUTH_KILL` for.  Device-service images (MMIO capabilities) need
/// `AUTH_SPAWN` so an app-level exec cannot inherit their mappings.
unsafe fn sys_exec(name: u64) -> i32 {
    let caller = crate::sched::task::current_id();
    let authority = current_authority();
    if authority & crate::server::AUTH_EXEC == 0 {
        log::warn!(
            "exec: task '{}' denied (no EXEC authority)",
            crate::sched::task::current_name()
        );
        return EPERM;
    }
    let mut buf = [0u8; 16];
    let s = match read_name(name, &mut buf) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let granted = crate::server::authority_for(s);
    if granted & !authority != 0 {
        log::warn!(
            "exec: task '{}' cannot grant authority {:#x} to '{}'",
            crate::sched::task::current_name(),
            granted,
            s
        );
        return EPERM;
    }
    if crate::server::has_mmio_caps(s) && authority & crate::server::AUTH_SPAWN == 0 {
        log::warn!(
            "exec: task '{}' denied device image '{}' (needs SPAWN)",
            crate::sched::task::current_name(),
            s
        );
        return EPERM;
    }

    // Exec replaces: retire a live task of the same name first (its image
    // region is reloaded below — it must not be running when we zero it).
    if let Some(target) = find_live_task(s) {
        if target == caller {
            // Replacing the calling image would retire the task that is
            // still executing this syscall; it would return to EL0 as a
            // zombie and never be picked again.  There is no exec-self
            // user yet, so deny instead of implementing it half-way.
            log::warn!(
                "exec: task '{}' cannot replace itself",
                crate::sched::task::current_name()
            );
            return EPERM;
        }
        let (parent, active) = {
            let sched = crate::sched::task::scheduler();
            match sched.task_by_id(target) {
                Some(t) => (Some(t.parent), t.ttbr_cpus != 0),
                None => (None, false),
            }
        };
        if authority & crate::server::AUTH_KILL == 0 && parent != Some(caller) {
            log::warn!(
                "exec: task '{}' denied replacing live '{}' ({:?})",
                crate::sched::task::current_name(),
                s,
                target
            );
            return EPERM;
        }
        if active {
            // The old instance still has its TTBR0 installed on a CPU.  Its
            // context is about to be abandoned, but the fixed image region
            // (code, data *and* its kernel stack) cannot be zeroed until
            // that CPU executes the switch and reloads TTBR0.  Refuse now
            // instead of killing the task on a half-completed exec.
            log::warn!("exec: image '{}' still executing on another CPU — retry", s);
            return EBUSY;
        }
        log::trace!("exec: killing previous '{}' instance {:?}", s, target);
        if !kill_task_locked(target) {
            return -3;
        }
    }
    match crate::server::spawn_by_name_as_locked(s, caller, granted) {
        Ok(id) => {
            log::info!("exec: '{}' started as {:?}", s, id);
            id.0 as i32
        }
        Err(e) => e,
    }
}

/// `who(name) -> task id | -1`.
unsafe fn sys_who(name: u64) -> i32 {
    let mut buf = [0u8; 16];
    let s = match read_name(name, &mut buf) {
        Ok(s) => s,
        Err(_) => return -1,
    };
    match find_live_task(s) {
        Some(id) => id.0 as i32,
        None => -1,
    }
}

/// `exit_task(pid)` — kill another task.
///
/// A task may always exit itself.  Otherwise the caller needs `AUTH_KILL`
/// or must be the target's parent; kernel/idle contexts can never be
/// targets.
unsafe fn sys_exit_task(pid: u32) -> i32 {
    let me = crate::sched::task::current_id();
    let (parent, is_idle) = {
        let sched = crate::sched::task::scheduler();
        match sched.task_by_id(TaskId(pid)) {
            Some(t) => (t.parent, t.cpu_affinity.is_some()),
            None => return -3, // no such task
        }
    };
    if pid == 0 || is_idle {
        return -3;
    }
    if pid != me.0 && current_authority() & crate::server::AUTH_KILL == 0 && parent != me {
        log::warn!(
            "exit_task: task '{}' denied kill of {}",
            crate::sched::task::current_name(),
            pid
        );
        return EPERM;
    }
    if kill_task_locked(TaskId(pid)) {
        0
    } else {
        -3
    }
}

/// `exit()` — terminate the calling task.
unsafe fn sys_exit() -> ! {
    crate::sched::task::exit_current()
}

// ── Memory syscalls ───────────────────────────────────────────────────────────

/// `alloc_frames(n) -> physical base | 0`.
///
/// The frames are mapped into the *calling task's* address space at their
/// physical address (identity), so the returned base is directly usable —
/// same ABI as Phase 4, where servers simply dereferenced the physical
/// addresses the kernel handed out.
unsafe fn sys_alloc_frames(pages: u32) -> u64 {
    if pages == 0 || pages > 4096 {
        return 0;
    }
    let owner = crate::sched::task::current_id().0;
    let base = match frame::alloc_frames(pages as usize) {
        Some(b) => b,
        None => return 0,
    };
    if !frame::record_grant(base, pages as usize, owner) {
        // Grant table full (or a defensive overlap): return the frames
        // rather than handing out memory the kernel cannot attribute.
        for i in 0..pages as usize {
            frame::free_frame(base + i * PAGE_SIZE);
        }
        log::warn!(
            "alloc_frames: task {} could not record {} pages — allocation refused",
            owner,
            pages
        );
        return 0;
    }
    let ttbr0 = current_ttbr0();
    if ttbr0 != 0 {
        page_table::map_user_pages(
            ttbr0 as usize,
            base,
            pages as usize * PAGE_SIZE,
            page_table::FLAGS_USER_RWX,
        );
        page_table::flush_tlb();
    }
    log::trace!(
        "alloc_frames: {} pages → {:#x} (ttbr0={:#x})",
        pages,
        base,
        ttbr0
    );
    base as u64
}

/// `free_frames(base, n)`.
///
/// Demotes the pages back to EL1-only in the calling task's table before
/// releasing the frames (the frames' contents stay valid for the kernel).
unsafe fn sys_free_frames(base: u64, pages: u32) -> i32 {
    if base == 0 || pages == 0 || pages > 4096 || base & (PAGE_SIZE as u64 - 1) != 0 {
        return -11;
    }
    let owner = crate::sched::task::current_id().0;
    if !frame::release_grant(base as usize, pages as usize, owner) {
        log::warn!(
            "free_frames: task '{}' does not own {:#x}+{} pages",
            crate::sched::task::current_name(),
            base,
            pages
        );
        return EACCES;
    }
    let ttbr0 = current_ttbr0();
    for i in 0..pages as usize {
        let pa = base as usize + i * PAGE_SIZE;
        if ttbr0 != 0 {
            page_table::map_user_pages(ttbr0 as usize, pa, PAGE_SIZE, page_table::FLAGS_KERNEL_RWX);
        }
        frame::free_frame(pa);
    }
    if ttbr0 != 0 {
        page_table::flush_tlb();
    }
    0
}

/// `map_device(phys, pages)` — Phase 10.
///
/// Identity-maps the device-MMIO window `[phys .. phys + pages*4096)` into
/// the calling task's address space as EL0-visible Device-nGnRnE memory
/// (and into the kernel's own table so kernel-side access works too).
///
/// Phase 19: the window must lie inside one of the caller's *granted MMIO
/// capabilities* (`server::SERVER_MMIO_CAPS`) — a server can no longer map
/// arbitrary device addresses, only the windows the kernel has awarded it
/// (`dev`: UART, `net`: PCIe ECAM + BAR space, `display`: virtio-mmio).
///
/// The physical addresses are those of MMIO, not of allocator frames — the
/// caller must NOT pass a `SYS_ALLOC_FRAMES` result here (those are already
/// mapped).  Returns 0 on success, -errno otherwise.
unsafe fn sys_map_device(phys: u64, pages: u64) -> i32 {
    let base = phys as usize;
    if base & (PAGE_SIZE - 1) != 0 {
        return -12; // not page-aligned
    }
    if pages == 0 || pages > 65536 {
        return -12;
    }
    let size = pages as usize * PAGE_SIZE;

    // Phase 19: capability gate — the window must be covered by a granted cap.
    if !crate::server::cap_permits(crate::sched::task::current_name(), base, size) {
        log::warn!(
            "map_device: task '{}' denied window {:#x}+{} KiB (no capability)",
            crate::sched::task::current_name(),
            base,
            size / 1024
        );
        return -13; // EACCES
    }

    // Kernel view: Device-nGnRnE, non-executable (map_page is a no-op if a
    // covering block already exists — nothing pre-maps these windows).
    for i in 0..pages as usize {
        page_table::map_page(
            base + i * PAGE_SIZE,
            base + i * PAGE_SIZE,
            page_table::FLAGS_DEVICE,
        );
    }

    // Caller's view: EL0-visible device memory (identity VA == phys).
    let ttbr0 = current_ttbr0();
    if ttbr0 != 0 {
        page_table::map_user_pages(ttbr0 as usize, base, size, page_table::FLAGS_USER_DEVICE);
    }
    page_table::flush_tlb();
    log::trace!("map_device: {:#x}+{} KiB", base, size / 1024);
    0
}

/// `map_demand(va, pages)` — Phase 19.
///
/// Declares a zero-fill demand-paging window `[va, va + pages*4096)` in the
/// calling task's address space.  No frames are allocated: the first touch
/// of a page aliases the shared zero page (read-only, COW-tagged) and a
/// subsequent write copies it into a private frame.  `va` must be
/// page-aligned and live in the free VA zone above 4 GiB (clear of every
/// identity-mapped kernel / server / MMIO window on both machines).
/// Returns 0, or -errno.
unsafe fn sys_map_demand(va: u64, pages: u64) -> i32 {
    if current_ttbr0() == 0 {
        return -5; // not an EL0 task
    }
    let base = va as usize;
    if base & (PAGE_SIZE - 1) != 0 {
        return -12;
    }
    if pages == 0 || pages > 512 {
        return -12;
    }
    if base < 0x1_0000_0000 {
        return -12; // must sit in the free VA zone above 4 GiB
    }
    if !crate::sched::task::push_current_region(
        crate::sched::task::REGION_DEMAND,
        base,
        pages as usize,
    ) {
        return -12; // region table full or overlapping
    }
    log::debug!(
        "map_demand: '{}' window {:#x}+{} pages (zero-fill, COW)",
        crate::sched::task::current_name(),
        base,
        pages
    );
    0
}

/// `map_cow(phys, pages, task)` — Phase 19.
///
/// Maps the physical run `[phys, phys + pages*4096)` into task `task`'s
/// address space as shared **read-only** pages carrying the COW tag.  The
/// first write by that task faults and the kernel copies the frame into a
/// private RW page (copy-on-write split); every other alias keeps the
/// shared frame.  `phys` must be a managed-RAM run (e.g. from
/// `SYS_ALLOC_FRAMES`).  Returns 0, or -errno.
unsafe fn sys_map_cow(phys: u64, pages: u32, task: u32) -> i32 {
    if phys == 0 || pages == 0 || pages > 4096 {
        return -11;
    }
    if phys & (PAGE_SIZE as u64 - 1) != 0 {
        return -12;
    }
    let (ram_base, ram_size) = frame::ram_bounds();
    let size = pages as usize * PAGE_SIZE;
    let end = (phys as usize).wrapping_add(size);
    if end > ram_base + ram_size || (phys as usize) < ram_base {
        return -12; // not managed RAM
    }
    let owner = crate::sched::task::current_id().0;
    if !frame::grant_owned(phys as usize, pages as usize, owner) {
        log::warn!(
            "map_cow: task '{}' does not own {:#x}+{} pages",
            crate::sched::task::current_name(),
            phys,
            pages
        );
        return EACCES;
    }
    let sched = crate::sched::task::scheduler();
    let ttbr0 = match sched.task_by_id(TaskId(task)) {
        Some(dst) if dst.state != TaskState::Zombie => dst.ttbr0,
        Some(_) => return -3, // dead task
        None => return -3,    // no such task
    };
    if ttbr0 == 0 {
        return 0; // kernel-side task — nothing to map
    }
    with_ttbr0(ttbr0, || {
        page_table::map_user_pages(
            ttbr0 as usize,
            phys as usize,
            size,
            page_table::FLAGS_USER_COW,
        );
    });
    page_table::flush_tlb();
    log::debug!(
        "map_cow: '{}' -> task {} frames {:#x}+{} pages (shared RO)",
        crate::sched::task::current_name(),
        task,
        phys,
        pages
    );
    0
}

/// `map_cap(idx)` — Phase 19.
///
/// Maps capability `idx` of the calling task's MMIO capability set
/// (`server::SERVER_MMIO_CAPS`) into its address space as EL0-visible
/// Device-nGnRnE memory.  Returns the resolved window base on success
/// (machine-aware), or 0 when the capability does not exist / the window is
/// unavailable on this machine.
unsafe fn sys_map_cap(idx: u64) -> u64 {
    if current_ttbr0() == 0 {
        return 0;
    }
    let name = crate::sched::task::current_name();
    let (base, size) = match crate::server::cap_window_for(name, idx as usize) {
        Some(w) => w,
        None => {
            log::warn!("map_cap: '{}' has no capability #{}", name, idx);
            return 0;
        }
    };
    if base == 0 || size == 0 {
        return 0;
    }
    // Kernel view (windowed maps for windows the boot pre-map does not cover).
    for i in 0..size.div_ceil(PAGE_SIZE) {
        page_table::map_page(
            base + i * PAGE_SIZE,
            base + i * PAGE_SIZE,
            page_table::FLAGS_DEVICE,
        );
    }
    // Caller's view.
    let ttbr0 = current_ttbr0();
    if ttbr0 != 0 {
        page_table::map_user_pages(ttbr0 as usize, base, size, page_table::FLAGS_USER_DEVICE);
    }
    page_table::flush_tlb();
    log::info!(
        "map_cap: '{}' cap #{} -> {:#x}+{} KiB (device, EL0)",
        name,
        idx,
        base,
        size / 1024
    );
    base as u64
}

/// `share_frames(base, pages, task)` — Phase 8.
///
/// Maps the physical run `base .. base + pages*PAGE_SIZE` into task
/// `task`'s address space as EL0-visible (identity VA == phys), so two
/// servers can share a buffer (the window compositor blits canvases that
/// the owning app allocated).  The frames are NOT re-allocated: the caller
/// must own them (`alloc_frames`) and the target must not already map them.
unsafe fn sys_share_frames(base: u64, pages: u32, task: u32) -> i32 {
    if base == 0 || pages == 0 || pages > 4096 || base & (PAGE_SIZE as u64 - 1) != 0 {
        return -11;
    }
    let owner = crate::sched::task::current_id().0;
    if !frame::grant_owned(base as usize, pages as usize, owner) {
        log::warn!(
            "share_frames: task '{}' does not own {:#x}+{} pages",
            crate::sched::task::current_name(),
            base,
            pages
        );
        return EACCES;
    }
    let sched = crate::sched::task::scheduler();
    let ttbr0 = match sched.task_by_id(TaskId(task)) {
        Some(dst) if dst.state != TaskState::Zombie => dst.ttbr0,
        Some(_) => return -3, // dead task
        None => return -3,    // no such task
    };
    if ttbr0 == 0 {
        return 0; // kernel-side task — nothing to map
    }
    with_ttbr0(ttbr0, || {
        page_table::map_user_pages(
            ttbr0 as usize,
            base as usize,
            pages as usize * PAGE_SIZE,
            page_table::FLAGS_USER_RWX,
        );
    });
    page_table::flush_tlb();
    log::trace!("share_frames: {:#x}+{} pages → task {}", base, pages, task);
    0
}

/// `unshare_frames(base, pages, task)` — Phase 8 mirror: demote the run
/// back to EL1-only in `task`'s table (the owning task keeps its own
/// mapping; free the frames only after unsharing).
unsafe fn sys_unshare_frames(base: u64, pages: u32, task: u32) -> i32 {
    if base == 0 || pages == 0 || pages > 4096 || base & (PAGE_SIZE as u64 - 1) != 0 {
        return -11;
    }
    let owner = crate::sched::task::current_id().0;
    if !frame::grant_owned(base as usize, pages as usize, owner) {
        log::warn!(
            "unshare_frames: task '{}' does not own {:#x}+{} pages",
            crate::sched::task::current_name(),
            base,
            pages
        );
        return EACCES;
    }
    let sched = crate::sched::task::scheduler();
    let ttbr0 = match sched.task_by_id(TaskId(task)) {
        Some(dst) if dst.state != TaskState::Zombie => dst.ttbr0,
        Some(_) => return -3,
        None => return -3,
    };
    if ttbr0 == 0 {
        return 0;
    }
    with_ttbr0(ttbr0, || {
        for i in 0..pages as usize {
            page_table::map_user_pages(
                ttbr0 as usize,
                base as usize + i * PAGE_SIZE,
                PAGE_SIZE,
                page_table::FLAGS_KERNEL_RWX,
            );
        }
    });
    page_table::flush_tlb();
    0
}

// ── IRQ syscalls (Phase 7) ────────────────────────────────────────────────────

/// Validate that the calling task may use `irq`, then claim it.
///
/// SGIs and PPIs (INTID < 32) are kernel-only — the timer PPI must never be
/// consumable from EL0.  User lines are SPIs backed by the calling image's
/// explicit interrupt capability (`server::irq_caps_for`), and each line has
/// exactly one owning task for its lifetime.
unsafe fn claim_user_irq(irq: u32) -> Result<(), i32> {
    if !(32..crate::irq::IRQ_MAX as u32).contains(&irq) {
        return Err(-10); // invalid or kernel-only INTID
    }
    let name = crate::sched::task::current_name();
    if !crate::server::irq_permitted(name, irq) {
        log::warn!(
            "irq: task '{}' denied INTID {} (no interrupt capability)",
            name,
            irq
        );
        return Err(EACCES);
    }
    let me = crate::sched::task::current_id().0;
    if !crate::irq::claim(irq, me) {
        log::warn!(
            "irq: task '{}' denied INTID {} (owned by task {})",
            name,
            irq,
            crate::irq::owner(irq)
        );
        return Err(EACCES);
    }
    Ok(())
}

/// `wait_irq(irq) -> 0`.  Blocks the calling task until the device
/// interrupt `irq` has been delivered; the interrupt is enabled in the GIC
/// lazily on the first wait.
///
/// Capability: only SPIs granted to the calling image may be used, and the
/// first caller claims the line (see [`claim_user_irq`]); other tasks get
/// `-13` (`EACCES`), kernel-only INTIDs get `-10`.
///
/// Implementation notes:
///   • The caller is parked in a *kernel* wait loop.  IRQs are masked
///     whenever the CPU is in the kernel, so the loop runs with IRQs
///     unmasked (`daifclr #2`) and sleeps in `wfi` — the device IRQ (or the
///     tick) wakes the core, `irq_handler` records the pending bit, and the
///     loop re-tests it.  The handler never switches away from this loop
///     (its `from_el0` is false), so the waiter's kernel stack stays
///     consistent.
///   • An IRQ that arrived *before* the wait is recorded by the handler and
///     returns immediately (test-and-clear first).
///   • If the task is killed while parked, the loop observes the Zombie
///     state, leaves the pending bit for the line's next owner, and
///     returns `-3`; the scheduler retires the zombie at the next tick.
///
/// Phase 11 (SMP): this syscall runs *without* `SCHED_LOCK` — the wait
/// loop needs IRQs unmasked, and holding the scheduler lock there would
/// deadlock the tick on the same core.  The `irq_wait` field it writes is
/// diagnostic only (single aligned word — safe for concurrent readers).
/// A device IRQ lands on the core that enabled it (CPU 0), whose handler
/// records the pending bit and SGIs every other online core so a waiter
/// parked in `wfi` on another core re-checks the bit.
unsafe fn sys_wait_irq(irq: u32) -> i32 {
    let sched = crate::sched::task::scheduler();
    let my_idx = crate::smp::current_idx();

    if let Err(e) = claim_user_irq(irq) {
        return e;
    }
    crate::arch::aarch64::gic::enable_irq(irq);

    if crate::irq::take_pending(irq) {
        return 0; // already serviced
    }

    sched.task_at_mut(my_idx).unwrap().irq_wait = Some(irq);

    // Wait loop: interrupts unmasked, sleeping in wfi.
    //
    // The pending check is the FIRST instruction after `daifclr`: if the
    // IRQ was already asserted (level-triggered device, completed request
    // before we armed the GIC), the delivery fires immediately after
    // unmasking and the handler records the bit *before* eret — so the
    // re-executed check observes it.  With the check placed after the
    // `wfi` instead, eret would resume at the `wfi` (the IRQ can land at
    // any instruction, even the branch before it) and sleep forever: the
    // level is high but `irq_handler` disabled the SPI, so no wake ever
    // comes again.
    core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); // clear I
    let mut killed = false;
    loop {
        // A kill marks the task Zombie (possibly before it recorded
        // `irq_wait`, so check the state, not the field).  Do not consume
        // the pending bit on behalf of a dead owner — leave it for the
        // replacement task, which may already have re-claimed the line.
        if sched
            .task_at(my_idx)
            .map(|t| t.state == TaskState::Zombie)
            .unwrap_or(true)
        {
            killed = true;
            break;
        }
        if crate::irq::pending(irq) {
            break;
        }
        core::arch::asm!("wfi", options(nomem, nostack));
    }
    core::arch::asm!("msr daifset, #2", options(nomem, nostack)); // set I
    let t = sched.task_at_mut(my_idx).unwrap();
    t.irq_wait = None;
    if killed {
        return -3;
    }
    crate::irq::clear_pending(irq);
    0
}

/// Phase 16: cache-coherency barrier for DMA transfers — the kernel side
/// of SYS_CACHE_SYNC.  A device that DMA'd into memory must be handed the
/// CPU through a clean/invalidate; a buffer handed to a device needs the
/// CPU writes cleaned first.  QEMU's emulated devices are coherent, but a
/// real SoC is not, so the kernel flushes the instruction caches and
/// full pipeline + data barriers (the calling task's data range lives in
/// its own address space; a global barrier is the safe one-size-fits-all
/// for a microkernel syscall that takes no address).
fn sys_cache_sync() -> u64 {
    unsafe {
        core::arch::asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack));
    }
    0
}

/// Phase 17: EL3 attestation of the calling task's own image.
///
/// The kernel quotes `[image_base, image_end)` — the very bytes the
/// server's loader wrote into its region — bound to the caller's `nonce`,
/// and returns digest + MAC in `out[0..2]`.  `out` must be 16 writable
/// bytes (EL0 memory of the caller).  The quote is built in a kernel
/// buffer and copied out only after the monitor succeeds.  Returns 0, -1
/// (no image bounds / monitor rejection), or `EFAULT`.
unsafe fn sys_attest(out: u64, nonce: u64) -> i64 {
    let ttbr0 = current_ttbr0();
    if out == 0 || user::validate(ttbr0, out, 16, true).is_err() {
        return user::EFAULT as i64;
    }
    let (base, end) = crate::sched::task::current_image_range();
    if base == 0 || end <= base {
        return -1;
    }
    let mut quote = [0u64; 2];
    let rc = crate::arch::aarch64::monitor::attest(base, end - base, nonce, &mut quote);
    if rc == 0
        && user::copy_to_user(
            ttbr0,
            out,
            quote.as_ptr() as *const u8,
            core::mem::size_of::<[u64; 2]>(),
        )
        .is_err()
    {
        return user::EFAULT as i64;
    }
    rc
}

/// `irq_pending(irq) -> 1|0` — Phase 10.  Non-blocking sibling of
/// `wait_irq`: arms the interrupt and reports whether it has been
/// delivered since the last call, without sleeping.  Lets a server run an
/// event loop with its own timing (the net server polls the virtio-pci
/// INTx line at its own cadence while SYS_SLEEP drives the ping timer).
///
/// The same capability and single-owner rules as `wait_irq` apply;
/// unpermitted or already-owned lines return `-13`, kernel-only INTIDs
/// `-10`.
unsafe fn sys_irq_pending(irq: u32) -> i32 {
    if let Err(e) = claim_user_irq(irq) {
        return e;
    }
    crate::arch::aarch64::gic::enable_irq(irq);
    if crate::irq::take_pending(irq) {
        1
    } else {
        0
    }
}

// ── Sleep syscall (Phase 8) ───────────────────────────────────────────────────

/// `sleep(ms) -> 0`.  Blocks the calling task until `ms` scheduler ticks
/// (1 ms each, Phase 7) have elapsed, then returns.
///
/// The deadline is stored in the task's `sleep_deadline`; the timer-tick
/// IRQ handler wakes expired sleepers (`task::tick_preempt`).  Waking is
/// purely a state change — the CPU is handed over here and picked up again
/// by the regular scheduling points (next tick, next syscall tail), so a
/// sleeping task never occupies the core.
unsafe fn sys_sleep(ms: u32, switched: &mut bool) -> i32 {
    let ms = ms.clamp(1, 60_000);
    let sched = crate::sched::task::scheduler();
    let my_idx = crate::smp::current_idx();
    let deadline = crate::arch::aarch64::timer::ticks().saturating_add(ms as u64);

    sched.task_at_mut(my_idx).unwrap().sleep_deadline = deadline;
    sched.set_state(my_idx, TaskState::Blocked);
    switch_away(sched, my_idx, switched);

    // Resumed once the deadline passed (tick_preempt woke us).
    sched.task_at_mut(my_idx).unwrap().sleep_deadline = 0;
    0
}

// ── Logging syscall ───────────────────────────────────────────────────────────

fn emit_log(level: u32, name: &str, text: &str) {
    match level {
        0 => log::info!("[{}] {}", name, text),
        1 => log::warn!("[{}] {}", name, text),
        _ => log::error!("[{}] {}", name, text),
    }
}

/// `log(level, msg)` — kernel log line prefixed with the sender's name.
///
/// The string is copied out of the caller's address space through the
/// page-table validator.  A string longer than the 256-byte kernel buffer
/// is truncated (matching the old scan limit); a bad pointer returns
/// `EFAULT` and logs a kernel-side warning instead of faulting.
unsafe fn sys_log(level: u32, msg: u64) -> i32 {
    let name = crate::sched::task::current_name();
    let mut buf = [0u8; 256];
    match user::copy_cstr_from_user(current_ttbr0(), msg, &mut buf) {
        Ok(n) => {
            emit_log(level, name, core::str::from_utf8(&buf[..n]).unwrap_or("?"));
            0
        }
        Err(user::ETOOLONG) => {
            emit_log(level, name, core::str::from_utf8(&buf).unwrap_or("?"));
            0
        }
        Err(_) => {
            log::warn!("log: task '{}' passed invalid buffer {:#x}", name, msg);
            user::EFAULT
        }
    }
}

// ── Secure-service syscalls (Phase 17) ────────────────────────────────────────

/// Limits match the EL3 monitor's secure-store / keybox slots.
const SEC_STORE_MAX: usize = 232;
const SEC_SEAL_MAX: usize = 256;

/// Copy the 8-byte secure-store name out of EL0 memory.
unsafe fn read_user_name(ptr: u64) -> Result<[u8; 8], i32> {
    if ptr == 0 {
        return Err(user::EFAULT);
    }
    let mut name = [0u8; 8];
    user::copy_from_user(current_ttbr0(), name.as_mut_ptr(), ptr, 8).map_err(|_| user::EFAULT)?;
    Ok(name)
}

/// `sec_storage_put(name, data, len)`: stage the plaintext in kernel
/// memory, then hand that buffer to EL3.  User pointers never reach the
/// monitor (which treats addresses as physical).
unsafe fn sys_sec_storage_put(name_ptr: u64, data_ptr: u64, len: u64) -> u64 {
    if len as usize > SEC_STORE_MAX {
        return !0;
    }
    let name = match read_user_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e as i64 as u64,
    };
    let mut data = [0u8; SEC_STORE_MAX];
    if user::copy_from_user(current_ttbr0(), data.as_mut_ptr(), data_ptr, len as usize).is_err() {
        return user::EFAULT as i64 as u64;
    }
    crate::arch::aarch64::monitor::secure_storage_put(&name, &data[..len as usize]) as u64
}

/// `sec_storage_get(name, out, cap)`: read into a kernel buffer, then copy
/// the returned length to the validated user range.
unsafe fn sys_sec_storage_get(name_ptr: u64, out_ptr: u64, cap: u64) -> u64 {
    let name = match read_user_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e as i64 as u64,
    };
    let cap = cap.min(SEC_STORE_MAX as u64) as usize;
    if user::validate(current_ttbr0(), out_ptr, cap, true).is_err() {
        return user::EFAULT as i64 as u64;
    }
    let mut out = [0u8; SEC_STORE_MAX];
    let rc = crate::arch::aarch64::monitor::secure_storage_get(&name, &mut out[..cap]);
    if rc >= 0 {
        let n = rc as usize;
        if n > cap {
            return !0; // defensive: the monitor must never exceed the cap
        }
        if user::copy_to_user(current_ttbr0(), out_ptr, out.as_ptr(), n).is_err() {
            return user::EFAULT as i64 as u64;
        }
    }
    rc as u64
}

/// `keybox_seal` / `keybox_unseal`: cipher a validated user buffer in a
/// kernel staging buffer, then publish the result only on success.
unsafe fn sys_keybox_cipher(id: u64, buf_ptr: u64, len: u64, seal: bool) -> u64 {
    if len as usize > SEC_SEAL_MAX {
        return !0;
    }
    let ttbr0 = current_ttbr0();
    let len = len as usize;
    if user::validate(ttbr0, buf_ptr, len, true).is_err() {
        return user::EFAULT as i64 as u64;
    }
    let mut buf = [0u8; SEC_SEAL_MAX];
    if user::copy_from_user(ttbr0, buf.as_mut_ptr(), buf_ptr, len).is_err() {
        return user::EFAULT as i64 as u64;
    }
    let rc = if seal {
        crate::arch::aarch64::monitor::keybox_seal(id, &mut buf[..len])
    } else {
        crate::arch::aarch64::monitor::keybox_unseal(id, &mut buf[..len])
    };
    if rc == 0 && user::copy_to_user(ttbr0, buf_ptr, buf.as_ptr(), len).is_err() {
        return user::EFAULT as i64 as u64;
    }
    rc as u64
}

// ── SVC dispatcher ────────────────────────────────────────────────────────────

/// Phase-6 SVC dispatch entry, called from `vectors.s` (EC 0x15) with the
/// syscall number in x0 and arguments in x1-x3.  Returns the result in x0.
///
/// Must not clobber x30 (the stub preserves it for the caller) and must
/// return the result in x0.  x4+ are freely clobberable — the server-side
/// wrappers list them as clobbered.
///
/// Locking (Phase 11): everything runs under `SCHED_LOCK` (held for the
/// whole syscall, so the task table mutations are serialized across
/// cores).  Blocking syscalls switch away with `context_switch_unlock`
/// and set `switched`; the tail — wakeup-preemption + unlock — runs only
/// when no switch happened (after a switch the lock is already free).
/// `SYS_WAIT_IRQ` (unmasked wait loop) and `SYS_YIELD` / `SYS_EXIT` (they
/// lock themselves) are dispatched before the lock is taken.
#[no_mangle]
pub unsafe extern "C" fn tanix_syscall(nr: u64, a0: u64, a1: u64, a2: u64) -> u64 {
    match nr {
        // Unmasked wait loop — never under the scheduler lock.
        SYS_WAIT_IRQ => return sys_wait_irq(a0 as u32) as u64,
        // These re-acquire the lock themselves.
        SYS_YIELD => {
            crate::sched::task::yield_cpu();
            return 0;
        }
        _ => {}
    }

    let lock = sched_lock();
    lock.lock();
    reap_previous_switch_locked();
    let mut switched = false;
    let result = match nr {
        SYS_SEND => sys_send(a0 as u32, a1, &mut switched) as u64,
        SYS_RECEIVE => sys_receive(a0 as i32, a1, &mut switched) as u64,
        SYS_SPAWN => sys_spawn(a0) as u64,
        SYS_WHO => sys_who(a0) as u64,
        // Self-exit must switch away with the lock still held: the normal
        // syscall tail refuses to reschedule a task that is already a
        // zombie, which would return to EL0 and spin forever.
        SYS_EXIT_TASK if a0 != 0 && a0 as u32 == crate::sched::task::current_id().0 => {
            lock.unlock();
            crate::sched::task::exit_current();
        }
        SYS_EXIT_TASK => sys_exit_task(a0 as u32) as u64,
        SYS_EXIT => {
            lock.unlock();
            sys_exit();
        }
        SYS_ALLOC_FRAMES => sys_alloc_frames(a0 as u32),
        SYS_FREE_FRAMES => sys_free_frames(a0, a1 as u32) as u64,
        SYS_SHARE_FRAMES => sys_share_frames(a0, a1 as u32, a2 as u32) as u64,
        SYS_UNSHARE_FRAMES => sys_unshare_frames(a0, a1 as u32, a2 as u32) as u64,
        SYS_SLEEP => sys_sleep(a0 as u32, &mut switched) as u64,
        SYS_EXEC => sys_exec(a0) as u64,
        SYS_MAP_DEVICE => sys_map_device(a0, a1) as u64,
        SYS_MAP_DEMAND => sys_map_demand(a0, a1) as u64,
        SYS_MAP_COW => sys_map_cow(a0, a1 as u32, a2 as u32) as u64,
        SYS_MAP_CAP => sys_map_cap(a0),
        SYS_IRQ_PENDING => sys_irq_pending(a0 as u32) as u64,
        SYS_CACHE_SYNC => sys_cache_sync(),
        // Phase 17 secure services — forwarded to the EL3 monitor.  On
        // `virt` there is no EL3 monitor; QEMU traps the SMC and returns
        // PSCI_NOT_SUPPORTED (the wrappers translate it to an error).
        SYS_SEC_STORAGE_PUT => sys_sec_storage_put(a0, a1, a2),
        SYS_SEC_STORAGE_GET => sys_sec_storage_get(a0, a1, a2),
        SYS_KEYBOX_GEN => crate::arch::aarch64::monitor::keybox_gen(a0) as u64,
        SYS_KEYBOX_SEAL => sys_keybox_cipher(a0, a1, a2, true),
        SYS_KEYBOX_UNSEAL => sys_keybox_cipher(a0, a1, a2, false),
        SYS_ATTEST => sys_attest(a0, a1) as u64,
        SYS_LOG => sys_log(a0 as u32, a1) as u64,
        other => {
            log::error!(
                "syscall: task '{}' invoked unknown syscall {}",
                crate::sched::task::current_name(),
                other
            );
            0
        }
    };
    // Phase 7: every syscall return re-evaluates the run queue.  A task
    // woken by this syscall (higher priority, or next in the RR rotation)
    // runs before we return to EL0.  When we are resumed, the saved
    // syscall frame continues here and hands `result` to the caller.
    //
    // Phase 11: skipped after a blocking switch — the lock was released
    // mid-switch, so there is nothing left to protect (or unlock).
    if !switched {
        if !crate::sched::task::reschedule() {
            lock.unlock();
        }
    }
    result
}
