#![allow(dead_code)]
//! Physical frame allocator — bitmap over the machine's DDR.
//!
//! The DRAM window (base + size) is discovered at boot from the device
//! tree (Phase 16); the fallback is the machine's compiled-in default
//! (`virt`: 256 MiB at 0x4000_0000, `sbsa-ref`: 1 GiB at 0x100_0000_0000).
//!
//! The kernel image sits at the DRAM base.  We reserve everything below
//! `__kernel_end` (rounded up to the next page) and hand the rest out as
//! 4 KiB frames.
//!
//! The bitmap itself is stored in a static array so we need no allocator
//! to initialise the allocator.  One bit = one 4 KiB page.  The bitmap is
//! sized for the largest supported window (1 GiB / 4 KiB = 262 144 pages
//! → 4096 u64s = 32 KiB); smaller windows simply never touch the tail.

use super::{PhysAddr, PAGE_SIZE};

/// Maximum managed DDR size the bitmap can represent (1 GiB).
const MAX_RAM_SIZE: usize = 1024 * 1024 * 1024;
const MAX_FRAMES: usize = MAX_RAM_SIZE / PAGE_SIZE; // 262 144
const BITMAP_WORDS: usize = MAX_FRAMES / 64; // 4096 u64s = 32 KiB

/// Global frame allocator state.
///
/// A bit value of `1` means the frame is **free**; `0` means allocated.
/// Using free=1 lets us use `leading_zeros` / `trailing_zeros` to find the
/// first free frame quickly.
pub struct FrameAllocator {
    /// DRAM window this allocator manages (set by `init`).
    ram_start: PhysAddr,
    ram_size: usize,
    total_frames: usize,
    bitmap: [u64; BITMAP_WORDS],
    free_frames: usize,
}

impl FrameAllocator {
    const fn new_zeroed() -> Self {
        Self {
            ram_start: 0,
            ram_size: 0,
            total_frames: 0,
            bitmap: [0u64; BITMAP_WORDS],
            free_frames: 0,
        }
    }

    /// Initialise the allocator over `[ram_start, ram_start + ram_size)`.
    ///
    /// Marks all frames free, then reserves everything from `ram_start`
    /// to `kernel_end` inclusive.
    ///
    /// `kernel_end` is the physical address of the first byte *after* the
    /// kernel image (read from the linker-script symbol `__kernel_end`).
    pub fn init(&mut self, kernel_end: PhysAddr, ram_start: PhysAddr, ram_size: usize) {
        assert!(ram_size <= MAX_RAM_SIZE, "frame: RAM too large for bitmap");
        assert_eq!(ram_start & (PAGE_SIZE - 1), 0, "frame: RAM start unaligned");

        self.ram_start = ram_start;
        self.ram_size = ram_size;
        self.total_frames = ram_size / PAGE_SIZE;

        // Mark everything free.
        for word in self.bitmap.iter_mut() {
            *word = !0u64;
        }
        self.free_frames = self.total_frames;

        // Reserve frames [0 .. kernel_end] (rounded up to page boundary).
        let reserved_end = (kernel_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let reserved_frames = (reserved_end.saturating_sub(ram_start)) / PAGE_SIZE;
        let reserved_frames = reserved_frames.min(self.total_frames);

        for i in 0..reserved_frames {
            self.set_used(i);
        }
    }

    fn set_used(&mut self, frame_idx: usize) {
        let word = frame_idx / 64;
        let bit = frame_idx % 64;
        if self.bitmap[word] & (1u64 << bit) != 0 {
            self.bitmap[word] &= !(1u64 << bit);
            self.free_frames -= 1;
        }
    }

    fn set_free(&mut self, frame_idx: usize) {
        let word = frame_idx / 64;
        let bit = frame_idx % 64;
        if self.bitmap[word] & (1u64 << bit) == 0 {
            self.bitmap[word] |= 1u64 << bit;
            self.free_frames += 1;
        }
    }

    /// Reserve a range of physical memory so it is never handed out.
    ///
    /// Rounds `start` up and `start + size` down to page boundaries; the
    /// range is clamped to the managed RAM window.
    pub fn reserve_region(&mut self, start: PhysAddr, size: usize) {
        let begin = (start + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let end = (start + size) & !(PAGE_SIZE - 1);
        if end <= begin {
            return;
        }
        let begin_idx = Self::phys_to_idx(begin, self.ram_start, self.ram_size).unwrap_or(0);
        let end_idx =
            Self::phys_to_idx(end, self.ram_start, self.ram_size).unwrap_or(self.total_frames);
        for i in begin_idx..end_idx.min(self.total_frames) {
            self.set_used(i);
        }
    }

    fn phys_to_idx(addr: PhysAddr, ram_start: PhysAddr, ram_size: usize) -> Option<usize> {
        if !(ram_start..ram_start + ram_size).contains(&addr) {
            return None;
        }
        Some((addr - ram_start) / PAGE_SIZE)
    }

    /// Allocate one physical 4 KiB frame.
    ///
    /// Returns `None` if memory is exhausted.  The returned address is
    /// page-aligned and **not** zeroed — callers must zero before use if
    /// they will be used for page tables or user data.
    pub fn alloc(&mut self) -> Option<PhysAddr> {
        for (word_idx, &word) in self.bitmap.iter().enumerate() {
            if word == 0 {
                continue;
            }
            let bit = word.trailing_zeros() as usize;
            let frame_idx = word_idx * 64 + bit;
            if frame_idx >= self.total_frames {
                return None;
            }
            self.set_used(frame_idx);
            return Some(self.ram_start + frame_idx * PAGE_SIZE);
        }
        None
    }

    /// Allocate `n` **contiguous** physical frames.
    ///
    /// Returns the base address of the first frame, or `None` if no
    /// contiguous run of `n` free frames exists.
    pub fn alloc_contiguous(&mut self, n: usize) -> Option<PhysAddr> {
        if n == 0 {
            return None;
        }
        let mut run_start = 0usize;
        let mut run_len = 0usize;
        for i in 0..self.total_frames {
            let word = i / 64;
            let bit = i % 64;
            if self.bitmap[word] & (1u64 << bit) != 0 {
                // frame is free
                if run_len == 0 {
                    run_start = i;
                }
                run_len += 1;
                if run_len == n {
                    for j in run_start..run_start + n {
                        self.set_used(j);
                    }
                    return Some(self.ram_start + run_start * PAGE_SIZE);
                }
            } else {
                run_len = 0;
            }
        }
        None
    }

    /// Free a previously allocated frame.
    ///
    /// # Panics
    /// Panics if `addr` is not page-aligned or not in the managed range.
    pub fn free(&mut self, addr: PhysAddr) {
        assert_eq!(addr & (PAGE_SIZE - 1), 0, "free: address not page-aligned");
        let idx = Self::phys_to_idx(addr, self.ram_start, self.ram_size)
            .unwrap_or_else(|| panic!("free: address {:#x} out of range", addr));
        self.set_free(idx);
    }

    pub fn free_frames(&self) -> usize {
        self.free_frames
    }

    pub fn total_frames(&self) -> usize {
        self.total_frames
    }
}

// ── Global instance ───────────────────────────────────────────────────────────

/// Serializes allocator access across cores (Phase 12).
///
/// Lock ordering: `FRAME_LOCK` is always taken *inside* `SCHED_LOCK`
/// (syscalls run under the scheduler lock and may allocate frames); nothing
/// ever takes `SCHED_LOCK` while holding `FRAME_LOCK`.  IRQs are masked in
/// every window where the lock can be held (the only unmasked windows — the
/// `SYS_WAIT_IRQ` wait loop and the secondary idle loop — never allocate),
/// so a holder is never preempted by a re-entrant allocation.
static FRAME_LOCK: crate::sync::SpinLock = crate::sync::SpinLock::new();

/// The single global frame allocator.
static mut FRAME_ALLOC: FrameAllocator = FrameAllocator::new_zeroed();

/// Initialise the global frame allocator over the machine's DRAM window.
/// Call once from `kmain`.
///
/// # Safety
/// Must be called before any call to `alloc_frame` / `free_frame`.
/// Must be called from a single thread (no concurrent callers).
pub unsafe fn init(kernel_end: PhysAddr, ram_start: PhysAddr, ram_size: usize) {
    (*core::ptr::addr_of_mut!(FRAME_ALLOC)).init(kernel_end, ram_start, ram_size);
    log::info!(
        "frame allocator: {} MiB free of {:#x}..{:#x} ({} frames)",
        (*core::ptr::addr_of!(FRAME_ALLOC)).free_frames() * PAGE_SIZE / (1024 * 1024),
        ram_start,
        ram_start + ram_size,
        (*core::ptr::addr_of!(FRAME_ALLOC)).free_frames()
    );
}

/// Allocate one physical frame.  Returns `None` on OOM.
///
/// # Safety
/// `init` must have been called.
pub unsafe fn alloc_frame() -> Option<PhysAddr> {
    FRAME_LOCK.lock();
    let r = (*core::ptr::addr_of_mut!(FRAME_ALLOC)).alloc();
    FRAME_LOCK.unlock();
    r
}

/// Allocate `n` contiguous physical frames.  Returns `None` on OOM.
///
/// # Safety
/// `init` must have been called.
pub unsafe fn alloc_frames(n: usize) -> Option<PhysAddr> {
    FRAME_LOCK.lock();
    let r = (*core::ptr::addr_of_mut!(FRAME_ALLOC)).alloc_contiguous(n);
    FRAME_LOCK.unlock();
    r
}

/// Reserve a range of physical memory so it is never handed out.
///
/// # Safety
/// `init` must have been called; the range must not already be in use.
pub unsafe fn reserve_region(start: PhysAddr, size: usize) {
    FRAME_LOCK.lock();
    (*core::ptr::addr_of_mut!(FRAME_ALLOC)).reserve_region(start, size);
    FRAME_LOCK.unlock();
}

/// Free a physical frame.
///
/// # Safety
/// `addr` must have been returned by `alloc_frame` / `alloc_frames` and
/// must not be freed more than once.
pub unsafe fn free_frame(addr: PhysAddr) {
    FRAME_LOCK.lock();
    (*core::ptr::addr_of_mut!(FRAME_ALLOC)).free(addr);
    FRAME_LOCK.unlock();
}

/// The managed DRAM window (after `init`).
pub fn ram_bounds() -> (PhysAddr, usize) {
    unsafe {
        (
            (*core::ptr::addr_of!(FRAME_ALLOC)).ram_start,
            (*core::ptr::addr_of!(FRAME_ALLOC)).ram_size,
        )
    }
}

/// Number of currently free frames.
pub fn free_frames() -> usize {
    unsafe { (*core::ptr::addr_of!(FRAME_ALLOC)).free_frames() }
}

// ── User frame grants ─────────────────────────────────────────────────────────
//
// `SYS_ALLOC_FRAMES` hands a physical run to one task.  The bitmap only
// knows used/free, so this table records *who* owns each run; free, share,
// unshare and map_cow then require the caller to be that task.  A run is
// tracked as one exact (base, pages) grant — the current ABI allocates and
// releases whole runs.
//
// Entries are dropped when the owning task dies, but the frames are **not**
// freed: the dead task's pages may still be mapped into a peer (there is no
// revoke/unmap path yet), so recycling them would be a use-after-free.  The
// grant slot is reclaimed; the physical frames leak until reboot.

/// Maximum number of live user frame allocations tracked at once.
pub const MAX_FRAME_GRANTS: usize = 128;

#[derive(Clone, Copy)]
struct FrameGrant {
    base: PhysAddr,
    pages: usize,
    /// Owning task id (`Scheduler::current_id()` at allocation).
    owner: u32,
}

struct GrantTable {
    entries: [Option<FrameGrant>; MAX_FRAME_GRANTS],
}

/// Serializes all grant-table access.  Lock order: `GRANT_LOCK` is taken
/// inside `SCHED_LOCK` (syscalls) and never while `FRAME_LOCK` is held.
static GRANT_LOCK: crate::sync::SpinLock = crate::sync::SpinLock::new();

/// Interior mutability for the grant table; every access goes through
/// `GRANT_LOCK`, so the `unsafe impl Sync` is sound.
struct GrantCell(core::cell::UnsafeCell<GrantTable>);
// SAFETY: `GRANT_LOCK` is the only way the table is read or written.
unsafe impl Sync for GrantCell {}

static GRANTS: GrantCell = GrantCell(core::cell::UnsafeCell::new(GrantTable {
    entries: [None; MAX_FRAME_GRANTS],
}));

/// Validate a page-aligned run and return its end address.  Rejects empty,
/// unaligned, non-RAM and overflowing ranges.
fn grant_run_end(base: PhysAddr, pages: usize) -> Option<PhysAddr> {
    if pages == 0 || base & (PAGE_SIZE - 1) != 0 {
        return None;
    }
    let size = pages.checked_mul(PAGE_SIZE)?;
    let end = base.checked_add(size)?;
    let (ram_start, ram_size) = ram_bounds();
    let ram_end = ram_start.checked_add(ram_size)?;
    if base < ram_start || end > ram_end {
        return None;
    }
    Some(end)
}

/// Record `[base, base + pages*PAGE_SIZE)` as owned by `owner`.
///
/// Rejects invalid runs, overlap with an existing grant, and a full table.
/// Returns `false` on rejection (the caller must then free the frames).
pub fn record_grant(base: PhysAddr, pages: usize, owner: u32) -> bool {
    let Some(end) = grant_run_end(base, pages) else {
        return false;
    };
    GRANT_LOCK.lock();
    let table = unsafe { &mut *GRANTS.0.get() };
    let overlaps = table.entries.iter().flatten().any(|g| {
        let g_end = g.base + g.pages * PAGE_SIZE;
        base < g_end && g.base < end
    });
    if overlaps {
        GRANT_LOCK.unlock();
        return false;
    }
    let recorded = match table.entries.iter_mut().find(|e| e.is_none()) {
        Some(slot) => {
            *slot = Some(FrameGrant { base, pages, owner });
            true
        }
        None => false,
    };
    GRANT_LOCK.unlock();
    recorded
}

/// True when exactly this run is recorded and owned by `owner`.
pub fn grant_owned(base: PhysAddr, pages: usize, owner: u32) -> bool {
    if grant_run_end(base, pages).is_none() {
        return false;
    }
    GRANT_LOCK.lock();
    let table = unsafe { &*GRANTS.0.get() };
    let owned = table
        .entries
        .iter()
        .flatten()
        .any(|g| g.base == base && g.pages == pages && g.owner == owner);
    GRANT_LOCK.unlock();
    owned
}

/// Remove an exact run if `owner` holds it.  Returns `false` for an
/// unknown run, a foreign run, or a double release.
pub fn release_grant(base: PhysAddr, pages: usize, owner: u32) -> bool {
    if grant_run_end(base, pages).is_none() {
        return false;
    }
    GRANT_LOCK.lock();
    let table = unsafe { &mut *GRANTS.0.get() };
    let mut released = false;
    for slot in table.entries.iter_mut() {
        if matches!(slot, Some(g) if g.base == base && g.pages == pages && g.owner == owner) {
            *slot = None;
            released = true;
            break;
        }
    }
    GRANT_LOCK.unlock();
    released
}

/// Forget every grant owned by a dead task.  The frames themselves are not
/// returned to the allocator (see the module note above).
pub fn release_owner(owner: u32) {
    GRANT_LOCK.lock();
    let table = unsafe { &mut *GRANTS.0.get() };
    let mut dropped = 0usize;
    for slot in table.entries.iter_mut() {
        if matches!(slot, Some(g) if g.owner == owner) {
            *slot = None;
            dropped += 1;
        }
    }
    GRANT_LOCK.unlock();
    if dropped != 0 {
        log::debug!(
            "frame: dropped {} grant(s) for dead task {}",
            dropped,
            owner
        );
    }
}
