//! EL0 pointer validation and safe copies across the syscall boundary.
//!
//! The kernel runs with the calling task's TTBR0 active, but a user-supplied
//! address is not trustworthy: it may be unmapped, point at kernel-only
//! memory, name a device register, or alias a read-only COW page.  Every
//! syscall argument that is dereferenced as a buffer must therefore be
//! checked against the task's page tables first.
//!
//! The helpers here translate the range page by page and enforce:
//!   • the address (and `address + len`) lies in the 48-bit TTBR0 range;
//!   • every page has a valid, access-flagged final descriptor;
//!   • the descriptor grants EL0 access (AP[1] = 1);
//!   • writes only target EL0 read/write pages (AP = 0b01), never COW/RO;
//!   • the target is Normal memory, not a device mapping.
//!
//! Copies go through the translated physical address, so they do not depend
//! on which TTBR0 is active.  This is what makes a receiver's buffer safe to
//! fill from the sender's syscall context without switching address spaces.

use super::page_table;
use super::{PhysAddr, PAGE_SIZE};

/// User virtual addresses are 48-bit (TCR_EL1.T0SZ = 16).  Reject tagged
/// or non-canonical pointers rather than letting the top byte alias.
pub const USER_VA_LIMIT: u64 = 1 << 48;

/// `EFAULT`: bad user pointer, matching the usual Linux errno convention.
pub const EFAULT: i32 = -14;
/// `-E2BIG`-style error used for an unterminated / over-long C string.
pub const ETOOLONG: i32 = -5;

/// Final-descriptor checks shared by validation and the copy loops.
#[inline]
fn check_descriptor(desc: u64, write: bool) -> Result<(), ()> {
    // Hardware would fault on a missing access flag; treat it as unusable.
    if desc & page_table::DESC_AF == 0 {
        return Err(());
    }
    // Never copy through device memory (MMIO has read/write side effects).
    if desc & (0b111 << 2) == page_table::ATTR_DEVICE {
        return Err(());
    }
    // AP[1] (bit 6) = 1 means EL0 may access the page at all.
    if desc & page_table::DESC_AP_RW_EL0 == 0 {
        return Err(());
    }
    // Writes require exactly AP = 0b01 (RW at EL1 and EL0).  AP = 0b11 is
    // read-only at both levels (COW-tagged or otherwise) and must not be
    // written behind the fault handler's back.
    if write && (desc & page_table::DESC_AP_MASK) != page_table::DESC_AP_RW_EL0 {
        return Err(());
    }
    Ok(())
}

/// Walk `[va, va + len)` in `root` and call `f(pa, chunk_len)` for each
/// contiguous run that fits in a page.
///
/// Validates the complete range before the first callback, so a bad page
/// late in the range cannot leave a partially-written user buffer.
unsafe fn for_each_chunk(
    root: u64,
    va: u64,
    len: usize,
    write: bool,
    mut f: impl FnMut(PhysAddr, usize),
) -> Result<(), ()> {
    if len == 0 {
        return Ok(());
    }
    if root == 0 || va >= USER_VA_LIMIT {
        return Err(());
    }
    let end = va.checked_add(len as u64).ok_or(())?;
    if end > USER_VA_LIMIT {
        return Err(());
    }

    // Pass 1: validate the whole range.
    let mut cur = va;
    let mut left = len;
    while left != 0 {
        let (_, desc) = page_table::translate_user(root as usize, cur as usize).ok_or(())?;
        check_descriptor(desc, write)?;
        let chunk = left.min(PAGE_SIZE - (cur as usize & (PAGE_SIZE - 1)));
        cur += chunk as u64;
        left -= chunk;
    }

    // Pass 2: the mapping is stable under SCHED_LOCK, so copy through the
    // translated physical addresses.
    let mut cur = va;
    let mut left = len;
    while left != 0 {
        let (pa, desc) = page_table::translate_user(root as usize, cur as usize).ok_or(())?;
        check_descriptor(desc, write)?;
        let chunk = left.min(PAGE_SIZE - (cur as usize & (PAGE_SIZE - 1)));
        f(pa, chunk);
        cur += chunk as u64;
        left -= chunk;
    }
    Ok(())
}

/// Check that `[va, va + len)` is a readable (or writable) EL0 buffer in
/// the address space rooted at `root`.
pub unsafe fn validate(root: u64, va: u64, len: usize, write: bool) -> Result<(), ()> {
    for_each_chunk(root, va, len, write, |_, _| {})
}

/// Copy a user buffer into kernel memory.
///
/// # Safety
/// `dst` must point to at least `len` writable kernel bytes.
pub unsafe fn copy_from_user(root: u64, dst: *mut u8, src: u64, len: usize) -> Result<(), ()> {
    let mut off = 0usize;
    for_each_chunk(root, src, len, false, |pa, chunk| {
        core::ptr::copy_nonoverlapping(pa as *const u8, dst.add(off), chunk);
        off += chunk;
    })
}

/// Copy kernel memory into a user buffer.
///
/// # Safety
/// `src` must point to at least `len` readable kernel bytes.
pub unsafe fn copy_to_user(root: u64, dst: u64, src: *const u8, len: usize) -> Result<(), ()> {
    let mut off = 0usize;
    for_each_chunk(root, dst, len, true, |pa, chunk| {
        core::ptr::copy_nonoverlapping(src.add(off), pa as *mut u8, chunk);
        off += chunk;
    })
}

/// Copy a NUL-terminated string from user memory into `buf`.
///
/// Returns the length without the NUL.  `Err(EFAULT)` means the pointer was
/// not a readable EL0 string; `Err(ETOOLONG)` means no NUL fit in `buf`
/// (the buffer is filled with the prefix in that case).
pub unsafe fn copy_cstr_from_user(root: u64, src: u64, buf: &mut [u8]) -> Result<usize, i32> {
    if buf.is_empty() {
        return Err(ETOOLONG);
    }
    let mut n = 0usize;
    while n < buf.len() {
        let va = src.checked_add(n as u64).ok_or(EFAULT)?;
        if va >= USER_VA_LIMIT {
            return Err(EFAULT);
        }
        let (pa, desc) = page_table::translate_user(root as usize, va as usize).ok_or(EFAULT)?;
        check_descriptor(desc, false).map_err(|_| EFAULT)?;
        let b = core::ptr::read_volatile(pa as *const u8);
        if b == 0 {
            return Ok(n);
        }
        buf[n] = b;
        n += 1;
    }
    Err(ETOOLONG)
}
