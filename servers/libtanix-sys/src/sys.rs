//! Safe wrappers over the `svc #0` syscall interface (Phase 6).
//!
//! Syscall numbers match `kernel/src/ipc/syscall.rs`.  The kernel clobbers
//! x1-x18 in the SVC handler, so the inline assembly must list them as
//! clobbered; x30 is preserved by the handler, so it is *not* clobbered.
//! The kernel returns the result in x0.
//!
//! Strings passed to the kernel are copied into a NUL-terminated stack
//! buffer first.  The kernel validates every user pointer range against the
//! caller's page tables and copies through translated pages; an unmapped,
//! read-only-for-write, device, or over-long buffer fails with `-EFAULT`
//! (or `-E2BIG`) instead of being dereferenced.

use crate::abi::{BootInfo, Message};
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

// ── Syscall numbers (must match `kernel/src/ipc/syscall.rs`) ─────────────────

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
pub const SYS_YIELD: u64 = 10; // Phase 7: cooperative yield
pub const SYS_SHARE_FRAMES: u64 = 11; // Phase 8: map frames into another task's table
pub const SYS_UNSHARE_FRAMES: u64 = 12; // Phase 8: demote frames in another task's table
pub const SYS_SLEEP: u64 = 13; // Phase 8: block for `ms` scheduler ticks
pub const SYS_EXEC: u64 = 14; // Phase 9: exec an embedded app image (replaces a live instance)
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

/// Invoke syscall `nr` with arguments `a0..a2`; returns the kernel's x0.
///
/// # Safety
/// `a0..a2` must match the syscall's ABI.  Pointer arguments are validated
/// by the kernel (invalid ranges return `-EFAULT`); the values must still
/// describe the intended objects for the duration of the call.
#[inline]
unsafe fn raw_syscall(nr: u64, a0: u64, a1: u64, a2: u64) -> u64 {
    let r: u64;
    core::arch::asm!(
        "svc #0",
        inlateout("x0") nr => r,
        in("x1") a0,
        in("x2") a1,
        in("x3") a2,
        lateout("x1") _,
        lateout("x2") _,
        lateout("x3") _,
        clobber_abi("C"),
        options(nostack),
    );
    r
}

/// Read the current task's boot info (own task id).
///
/// # Safety
/// Called once from the entry stub, which received the pointer in x19.
///
/// x19 is only trustworthy at the very first call (`_start` runs before any
/// function prologue has had a chance to reuse it), so the pointer is
/// cached in `.bss` on the first read.
pub unsafe fn boot_info() -> &'static BootInfo {
    static CACHE: AtomicPtr<BootInfo> = AtomicPtr::new(core::ptr::null_mut());
    let mut cached = CACHE.load(Ordering::Relaxed);
    if cached.is_null() {
        let ptr: usize;
        core::arch::asm!("mov {0}, x19", out(reg) ptr, options(nomem, nostack));
        cached = ptr as *mut BootInfo;
        CACHE.store(cached, Ordering::Relaxed);
    }
    // SAFETY: written once above, single-threaded cooperative execution.
    unsafe { &*cached }
}

/// `send(dst, msg)` — blocking rendezvous.  Returns `0` on success.
pub fn send(dst: u32, msg: &Message) -> i32 {
    unsafe { raw_syscall(SYS_SEND, dst as u64, msg as *const Message as u64, 0) as i32 }
}

/// `receive(filter)` — blocks until a message arrives; returns (src, msg).
pub fn receive(filter: i32) -> (u32, Message) {
    let mut msg = Message::new(0);
    let rc = unsafe {
        raw_syscall(
            SYS_RECEIVE,
            filter as u64,
            &mut msg as *mut Message as u64,
            0,
        )
    };
    ((rc as i32).max(0) as u32, msg)
}

/// `spawn(name)` — start a registered server.  Returns its task id or
/// -errno (`-1` without `SPAWN` authority, `-17` if the image is live,
/// `-16` if a previous instance is still mapped on another CPU — retry).
/// The child is parented to the caller and can never receive more
/// task-control authority than the caller holds.
pub fn spawn(name: &str) -> i32 {
    let mut buf = [0u8; 16];
    let n = name.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    unsafe { raw_syscall(SYS_SPAWN, buf.as_ptr() as u64, 0, 0) as i32 }
}

/// `who(name)` — resolve a server name to its task id (-1 if unknown).
pub fn who(name: &str) -> i32 {
    let mut buf = [0u8; 16];
    let n = name.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    unsafe { raw_syscall(SYS_WHO, buf.as_ptr() as u64, 0, 0) as i32 }
}

/// `exit_task(pid)` — kill another task.  Returns `0` on success.
/// A task may always exit itself; killing another task requires `KILL`
/// authority or being its parent (`-1` otherwise).
pub fn exit_task(pid: u32) -> i32 {
    unsafe { raw_syscall(SYS_EXIT_TASK, pid as u64, 0, 0) as i32 }
}

/// `exit()` — terminate this task.
pub fn exit() -> ! {
    unsafe { raw_syscall(SYS_EXIT, 0, 0, 0) };
    unreachable!()
}

/// `alloc_frames(n)` — physical base of n contiguous frames (0 = OOM).
///
/// The kernel maps the frames into this task's address space (identity
/// VA == phys), so the returned base is directly dereferenceable — same
/// contract as before the EL0 split.
pub fn alloc_frames(n: u32) -> u64 {
    unsafe { raw_syscall(SYS_ALLOC_FRAMES, n as u64, 0, 0) }
}

/// `free_frames(base, n)` — release a run returned by `alloc_frames`.
/// Only the task that allocated the exact run may free it; a foreign or
/// already-released run returns `-13` (`EACCES`).
pub fn free_frames(base: u64, n: u32) -> i32 {
    unsafe { raw_syscall(SYS_FREE_FRAMES, base, n as u64, 0) as i32 }
}

/// `share_frames(base, pages, task)` — Phase 8.  Maps the frame run
/// `base .. base+pages*4096` into `task`'s address space (identity VA ==
/// phys), so the two servers can share a buffer.  The caller must own the
/// exact run (`alloc_frames`) and `task` must be live; `-13` otherwise.
pub fn share_frames(base: u64, pages: u32, task: u32) -> i32 {
    unsafe { raw_syscall(SYS_SHARE_FRAMES, base, pages as u64, task as u64) as i32 }
}

/// `unshare_frames(base, pages, task)` — Phase 8 mirror: demote the run in
/// `task`'s table (the owning task keeps its own mapping; free the frames
/// only after unsharing).  Like `share_frames`, the caller must own the
/// exact run and `task` must be live.
pub fn unshare_frames(base: u64, pages: u32, task: u32) -> i32 {
    unsafe { raw_syscall(SYS_UNSHARE_FRAMES, base, pages as u64, task as u64) as i32 }
}

/// `sleep(ms)` — Phase 8.  Blocks this task for roughly `ms` milliseconds
/// (scheduler ticks are 1 ms).  Returns `0` on success.
pub fn sleep(ms: u32) -> i32 {
    unsafe { raw_syscall(SYS_SLEEP, ms as u64, 0, 0) as i32 }
}

/// `exec(name)` — Phase 9.  Start an app from the kernel's embedded image
/// registry, replacing a live instance of the same app.  Returns the new
/// task id, or a negative error.  Requires `EXEC` authority; a live
/// instance may only be retired by its parent or a task with `KILL`
/// authority, and MMIO-owning device images also require `SPAWN`.
/// `-16` (`EBUSY`) means a previous instance is still mapped on another
/// CPU; retry after it has switched out.
pub fn exec(name: &str) -> i32 {
    let mut buf = [0u8; 16];
    let n = name.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    unsafe { raw_syscall(SYS_EXEC, buf.as_ptr() as u64, 0, 0) as i32 }
}

/// `map_device(phys, pages)` — Phase 10.  Identity-maps the device-MMIO
/// window `[phys .. phys + pages*4096)` into this task's address space as
/// EL0-visible Device-nGnRnE memory (also into the kernel's table).  Use
/// for PCI windows the kernel does not pre-map (ECAM, BARs).  Returns `0`
/// on success, negative errno otherwise.
pub fn map_device(phys: u64, pages: u32) -> i32 {
    unsafe { raw_syscall(SYS_MAP_DEVICE, phys, pages as u64, 0) as i32 }
}

/// `cache_sync()` — Phase 16.  Cache-coherency barrier: clears the
/// instruction caches and issues data/pipeline barriers.  A driver calls
/// this after the CPU writes a DMA ring/descriptor owned by a device (and
/// after the device's DMA lands before the CPU reads it).  QEMU's devices
/// are coherent, so this is a no-op in practice there — but real SoCs
/// (the sbsa-ref / SBSA story this syscall exists for) are not.
pub fn cache_sync() -> i32 {
    unsafe { raw_syscall(SYS_CACHE_SYNC, 0, 0, 0) as i32 }
}

// ── Phase 19 memory + MMIO capability syscalls ───────────────────────────────

/// `map_demand(va, pages)` — declare a zero-fill demand-paging window.
/// No frames are allocated up front; the first touch aliases the shared
/// zero page (COW) and a write copies it into a private frame.  `va` must
/// be page-aligned and above 4 GiB.  Returns 0, or negative errno.
pub fn map_demand(va: usize, pages: u32) -> i32 {
    unsafe { raw_syscall(SYS_MAP_DEMAND, va as u64, pages as u64, 0) as i32 }
}

/// `map_cow(phys, pages, task)` — map the frame run `phys` as shared
/// read-only (copy-on-write) into task `task`'s address space.  The first
/// write by that task gets a private copy; other aliases keep the shared
/// frame.  The caller must own the exact run.  Returns 0, or negative
/// errno (`-13` for a foreign run).
pub fn map_cow(phys: u64, pages: u32, task: u32) -> i32 {
    unsafe { raw_syscall(SYS_MAP_COW, phys, pages as u64, task as u64) as i32 }
}

/// `map_cap(idx)` — map MMIO capability `idx` of this task's granted set
/// (dev: 0 = UART; net: 0 = PCIe ECAM, 1 = PCI BAR window; display:
/// 0 = virtio-mmio).  Returns the machine-resolved window base on success,
/// 0 on failure.
pub fn map_cap(idx: u64) -> usize {
    unsafe { raw_syscall(SYS_MAP_CAP, idx, 0, 0) as usize }
}

// ── Phase 17 secure services ─────────────────────────────────────────────────

/// `sec_storage_put(name, data)` — store `data` (≤ 232 B) in the EL3
/// secure store under the 8-byte `name` (sbsa-ref only; -1 on virt).
/// Returns 0, or -1.
pub fn sec_storage_put(name: &[u8; 8], data: &[u8]) -> i32 {
    unsafe {
        raw_syscall(
            SYS_SEC_STORAGE_PUT,
            name.as_ptr() as u64,
            data.as_ptr() as u64,
            data.len() as u64,
        ) as i32
    }
}

/// `sec_storage_get(name, out)` — read the blob stored under `name`.
/// Returns the stored length, -1 if absent, -2 if `out` is too small.
pub fn sec_storage_get(name: &[u8; 8], out: &mut [u8]) -> i32 {
    unsafe {
        raw_syscall(
            SYS_SEC_STORAGE_GET,
            name.as_ptr() as u64,
            out.as_mut_ptr() as u64,
            out.len() as u64,
        ) as i32
    }
}

/// `keybox_gen(id)` — generate a 16-byte key inside the EL3 keybox
/// (the key never leaves the secure world).  Returns 0, or -1.
pub fn keybox_gen(id: u64) -> i32 {
    unsafe { raw_syscall(SYS_KEYBOX_GEN, id, 0, 0) as i32 }
}

/// `keybox_seal(id, buf)` — XTEA-CFB the buffer with key `id` inside the
/// EL3 keybox.  The key itself never leaves the secure world.  Returns 0,
/// or -1 (unknown key / too large / counter wrap).
pub fn keybox_seal(id: u64, buf: &mut [u8]) -> i32 {
    unsafe {
        raw_syscall(
            SYS_KEYBOX_SEAL,
            id,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ) as i32
    }
}

/// `keybox_unseal(id, buf)` — inverse of `keybox_seal`.
pub fn keybox_unseal(id: u64, buf: &mut [u8]) -> i32 {
    unsafe {
        raw_syscall(
            SYS_KEYBOX_UNSEAL,
            id,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ) as i32
    }
}

/// `attest(nonce, out)` — EL3 quote of *this* server's own image, bound
/// to `nonce`: `out[0]` = FNV-1a digest, `out[1]` = keyed MAC over
/// (secret ‖ nonce ‖ digest).  Returns 0, or -1.
pub fn attest(nonce: u64, out: &mut [u64; 2]) -> i32 {
    unsafe { raw_syscall(SYS_ATTEST, out.as_mut_ptr() as u64, nonce, 0) as i32 }
}

/// `log(level, msg)` — kernel log line, prefixed with this server's name.
pub fn log(level: u32, msg: &str) {
    let mut buf = [0u8; 128];
    let n = msg.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&msg.as_bytes()[..n]);
    unsafe { raw_syscall(SYS_LOG, level as u64, buf.as_ptr() as u64, 0) };
}

/// `wait_irq(irq)` — Phase 7.  Blocks until the device interrupt `irq` has
/// been delivered; the kernel enables it in the GIC on the first wait.
/// Returns `0` on success, `-10` for a kernel-only or invalid INTID, and
/// `-13` when the line is not granted to this image or is owned by
/// another task.
///
/// Only SPIs granted to the image may be used: `net`/`fs` may use the
/// PCI INTx lines (SPIs 35..38 on `virt`, 40..43 on `sbsa-ref`) and
/// `display` the virtio-mmio transports (SPIs 48..79, `48 + slot`).
/// The first permitted task to use a line owns it until it exits.
pub fn wait_irq(irq: u32) -> i32 {
    unsafe { raw_syscall(SYS_WAIT_IRQ, irq as u64, 0, 0) as i32 }
}

/// `irq_pending(irq) -> 1|0` — Phase 10.  Non-blocking poll: arms the
/// interrupt (like `wait_irq`) and returns whether it has been delivered
/// since the last call, without sleeping.  For event-loop servers that
/// keep their own timing (the net server's virtio-pci INTx line).
///
/// Same capability and single-owner rules as `wait_irq`: `-10` for a
/// kernel-only/invalid INTID, `-13` for an unpermitted or busy line.
pub fn irq_pending(irq: u32) -> i32 {
    unsafe { raw_syscall(SYS_IRQ_PENDING, irq as u64, 0, 0) as i32 }
}

/// `yield_cpu()` — Phase 7.  Cooperative yield: hand the CPU to a strictly
/// higher-priority runnable task, if any (equal-priority rotation happens
/// on the preemption tick).
pub fn yield_cpu() {
    unsafe { raw_syscall(SYS_YIELD, 0, 0, 0) };
}

/// Own-task id, cached from boot info (cheap).
pub fn task_id() -> u32 {
    static CACHE: AtomicU32 = AtomicU32::new(0);
    let cached = CACHE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let id = unsafe { boot_info().task_id };
    CACHE.store(id, Ordering::Relaxed);
    id
}
