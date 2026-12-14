#![allow(dead_code)]
//! AArch64 4-level page tables (VA[47:0], 4 KiB granule).
//!
//! Table hierarchy:
//!   Level 0 (PGD) — VA[47:39]  512 entries  512 GiB per entry
//!   Level 1 (PUD) — VA[38:30]  512 entries    1 GiB per entry
//!   Level 2 (PMD) — VA[29:21]  512 entries    2 MiB per entry
//!   Level 3 (PTE) — VA[20:12]  512 entries    4 KiB per entry
//!
//! For Phase 2 we build a minimal kernel identity map (PA == VA) that covers:
//!   • the kernel image     (normal, RWX temporarily, tightened in Phase 4)
//!   • GIC MMIO             (device-nGnRnE)
//!   • UART MMIO            (device-nGnRnE)
//!
//! Each table is exactly one 4 KiB page (512 × 8-byte entries).

use super::frame::alloc_frame;
use super::{PhysAddr, VirtAddr, PAGE_SIZE};
use crate::sync::SyncUnsafeCell;

// ── Descriptor flags ─────────────────────────────────────────────────────────

/// Bit 0: valid descriptor.
pub const DESC_VALID: u64 = 1 << 0;
/// Bit 1: table (intermediate) descriptor when set; block descriptor when clear.
pub const DESC_TABLE: u64 = 1 << 1;
/// Bit 1: page descriptor at level 3.
pub const DESC_PAGE: u64 = 1 << 1;

// Access flag — must be set or the hardware raises an Access Flag Fault.
pub const DESC_AF: u64 = 1 << 10;

// Shareability
pub const DESC_SH_INNER: u64 = 0b11 << 8;

// AP[2:1] — access permissions
pub const DESC_AP_RW_EL1: u64 = 0b00 << 6; // R/W at EL1, no access EL0
pub const DESC_AP_RO_EL1: u64 = 0b10 << 6; // R/O at EL1, no access EL0
/// R/W at EL1 and EL0 — the EL0 task's own pages (Phase 6).
pub const DESC_AP_RW_EL0: u64 = 0b01 << 6;
/// R/O at EL1 and EL0 — read-only user pages (code, rodata, COW).
pub const DESC_AP_RO_EL0: u64 = 0b11 << 6;
/// Mask covering both AP[2:1] bits.
pub const DESC_AP_MASK: u64 = 0b11 << 6;

// UXN / PXN — execute-never bits
pub const DESC_UXN: u64 = 1 << 54;
pub const DESC_PXN: u64 = 1 << 53;

// MAIR index (matches MAIR_EL1 programmed in mmu.rs)
pub const ATTR_NORMAL: u64 = 0 << 2; // index 0 = Normal WB/WA
pub const ATTR_DEVICE: u64 = 1 << 2; // index 1 = Device-nGnRnE

/// A complete set of page-table descriptor flags for a normal kernel page.
pub const FLAGS_KERNEL_RWX: u64 =
    DESC_VALID | DESC_PAGE | DESC_AF | DESC_SH_INNER | DESC_AP_RW_EL1 | ATTR_NORMAL;

/// Kernel read/write data page — non-executable at both EL1 and EL0
/// (used when a task's frames are demoted back to kernel-only).
pub const FLAGS_KERNEL_RW: u64 = FLAGS_KERNEL_RWX | DESC_PXN | DESC_UXN;

/// Read-only kernel page (for .rodata sections — Phase 4).
pub const FLAGS_KERNEL_RO: u64 =
    (FLAGS_KERNEL_RWX & !DESC_AP_MASK) | DESC_AP_RO_EL1 | DESC_PXN | DESC_UXN;

/// Device MMIO mapping: non-executable, non-cacheable.
pub const FLAGS_DEVICE: u64 =
    DESC_VALID | DESC_PAGE | DESC_AF | DESC_AP_RW_EL1 | DESC_UXN | DESC_PXN | ATTR_DEVICE;

// ── Block descriptor flags (L2, 2 MiB) ───────────────────────────────────────
//
// Block descriptors must NOT set bit 1 (that marks a table descriptor).
// We use them to pre-map large ranges (entire DDR, MMIO windows) before the
// MMU is enabled, so every later frame-allocation is already mapped and no
// page-table frames need to be allocated after the MMU is live.

/// Normal (WB/WA cacheable) 2 MiB block, RW at EL1.
pub const FLAGS_BLOCK_NORMAL: u64 =
    DESC_VALID | DESC_AF | DESC_SH_INNER | DESC_AP_RW_EL1 | ATTR_NORMAL;

/// Device-nGnRnE 2 MiB block for MMIO windows (non-executable).
pub const FLAGS_BLOCK_DEVICE: u64 =
    DESC_VALID | DESC_AF | DESC_AP_RW_EL1 | DESC_UXN | DESC_PXN | ATTR_DEVICE;

// W^X: an EL0-visible page is never writable and executable at the same
// time.  `FLAGS_USER_RW` (data) is UXN; `FLAGS_USER_RX` (code) is read-only
// at EL0.  `assert_wx` below rejects any descriptor that violates this.

/// Normal (WB/WA cacheable) 4 KiB page, RW at EL1 and EL0, non-executable —
/// task data, stacks and shared buffers.
pub const FLAGS_USER_RW: u64 = DESC_VALID
    | DESC_PAGE
    | DESC_AF
    | DESC_SH_INNER
    | DESC_AP_RW_EL0
    | DESC_UXN
    | DESC_PXN
    | ATTR_NORMAL;

/// Normal 4 KiB page, read-only at EL1 and EL0, executable only by EL0 —
/// server code.  Read-only forbids EL0 writes; PXN keeps the kernel from
/// executing it at EL1.
pub const FLAGS_USER_RX: u64 = DESC_VALID
    | DESC_PAGE
    | DESC_AF
    | DESC_SH_INNER
    | DESC_AP_RO_EL0
    | DESC_PXN
    | ATTR_NORMAL;

/// Normal 4 KiB page, read-only at EL1 and EL0, non-executable — `.rodata`.
pub const FLAGS_USER_RO: u64 = DESC_VALID
    | DESC_PAGE
    | DESC_AF
    | DESC_SH_INNER
    | DESC_AP_RO_EL0
    | DESC_UXN
    | DESC_PXN
    | ATTR_NORMAL;

/// Device-nGnRnE 4 KiB page, RW at EL1 and EL0, non-executable — MMIO
/// windows granted to a trusted server (the display server's virtio-mmio).
pub const FLAGS_USER_DEVICE: u64 =
    DESC_VALID | DESC_PAGE | DESC_AF | DESC_AP_RW_EL0 | DESC_UXN | DESC_PXN | ATTR_DEVICE;

// ── Copy-on-write marker bit (Phase 19) ───────────────────────────────────────

/// Bit 11 of a stage-1 descriptor is `nG` (non-global) and is never part
/// of a physical address (4 KiB-aligned frames leave bits [11:0] clear).
/// User mappings already live in per-task page tables and every change
/// flushes the TLB, so the bit is free to borrow as a kernel-side
/// "copy-on-write" tag: a valid user page with this bit set is shared
/// read-only (AP = 0b11 — R/O at both EL1 and EL0).  A permission fault
/// on a tagged page makes the kernel copy the frame into a fresh private
/// frame and remap it RW — the copy-on-write split (Phase 19).
pub const DESC_COW_TAG: u64 = 1 << 11;

/// Shared read-only page (EL0 and EL1), carrying the COW tag — used for the
/// shared zero page (demand filling) and for COW-mapped frame runs.  Shared
/// data is never executable.
pub const FLAGS_USER_COW: u64 = DESC_VALID
    | DESC_PAGE
    | DESC_AF
    | DESC_SH_INNER
    | DESC_AP_RO_EL0
    | DESC_COW_TAG
    | DESC_UXN
    | DESC_PXN
    | ATTR_NORMAL;

/// The physical frame every zero-fill demand page initially aliases
/// (Phase 19).  A write to it is caught, the COW split copies this page
/// into a private frame and remaps the VA RW.
#[repr(C, align(4096))]
struct ZeroPage([u8; PAGE_SIZE]);

/// Read-only after boot; the frame is only ever read by COW splits.
static ZERO_PAGE: SyncUnsafeCell<ZeroPage> = SyncUnsafeCell::new(ZeroPage([0u8; PAGE_SIZE]));

/// Physical address of the shared zero page (identity-mapped in the kernel
/// image's .bss).
pub fn zero_page_phys() -> PhysAddr {
    ZERO_PAGE.get() as PhysAddr
}

// ── Table type ────────────────────────────────────────────────────────────────

/// A single page-table level — 512 × 8-byte entries.
#[repr(C, align(4096))]
pub struct PageTable {
    entries: [u64; 512],
}

impl PageTable {
    pub const fn empty() -> Self {
        Self {
            entries: [0u64; 512],
        }
    }

    pub fn zero(&mut self) {
        for e in self.entries.iter_mut() {
            *e = 0;
        }
    }

    #[inline]
    pub fn entry(&self, idx: usize) -> u64 {
        self.entries[idx]
    }

    #[inline]
    pub fn set_entry(&mut self, idx: usize, val: u64) {
        self.entries[idx] = val;
    }
}

// ── Index helpers ─────────────────────────────────────────────────────────────

#[inline]
pub fn l0_idx(va: VirtAddr) -> usize {
    (va >> 39) & 0x1FF
}
#[inline]
pub fn l1_idx(va: VirtAddr) -> usize {
    (va >> 30) & 0x1FF
}
#[inline]
pub fn l2_idx(va: VirtAddr) -> usize {
    (va >> 21) & 0x1FF
}
#[inline]
pub fn l3_idx(va: VirtAddr) -> usize {
    (va >> 12) & 0x1FF
}

// ── Root table ────────────────────────────────────────────────────────────────

/// The kernel's root (L0) page table.
///
/// This is a static so it does not occupy heap space before the allocator
/// is ready.  All other levels are allocated dynamically via the frame
/// allocator.
/// Mutated under `FRAME_LOCK` / during single-threaded boot; mapping
/// helpers always reach it through the raw pointer, never a `&mut static`.
static KERNEL_L0: SyncUnsafeCell<PageTable> = SyncUnsafeCell::new(PageTable::empty());

/// Return the physical address of the kernel L0 table.
pub fn kernel_l0_phys() -> PhysAddr {
    KERNEL_L0.get() as PhysAddr
}

// ── Mapping helpers ───────────────────────────────────────────────────────────

/// Enforce W^X on every descriptor that becomes visible to EL0.
///
/// Writable means AP = 0b01 (RW at EL1 and EL0); executable means UXN is
/// clear.  Read-only executable code (AP = 0b11, UXN clear) is allowed;
/// EL1-only descriptors (AP = 0b00) are not user mappings and are not
/// constrained here.
#[inline]
fn assert_wx(flags: u64) {
    let el0_writable = flags & DESC_AP_MASK == DESC_AP_RW_EL0;
    let el0_executable = flags & DESC_UXN == 0;
    assert!(
        !(el0_writable && el0_executable),
        "W^X: refusing writable+executable EL0 descriptor (flags={:#x})",
        flags
    );
}

/// Allocate and zero a new page table frame.
///
/// # Safety
/// Frame allocator must be initialised.
unsafe fn alloc_table() -> *mut PageTable {
    let phys = alloc_frame().expect("page table: out of memory");
    let ptr = phys as *mut PageTable;
    (*ptr).zero();
    ptr
}

/// Ensure a table entry at `table[idx]` points to a next-level table.
/// If the entry is empty, allocate a new table.
/// Returns a pointer to the next-level table.
unsafe fn ensure_table(table: *mut PageTable, idx: usize) -> *mut PageTable {
    let entry = (*table).entry(idx);
    if entry & DESC_VALID != 0 {
        // Already present — extract the physical address from bits [47:12].
        ((entry & 0x0000_FFFF_FFFF_F000) as usize) as *mut PageTable
    } else {
        let child = alloc_table();
        let child_phys = child as u64;
        (*table).set_entry(idx, child_phys | DESC_VALID | DESC_TABLE);
        child
    }
}

/// Map a single 4 KiB page: VA `vaddr` → PA `paddr` with `flags`.
///
/// If a covering L2 block descriptor already exists (the DDR pre-map), this
/// is a no-op — the range is already mapped.
///
/// # Safety
/// Frame allocator must be initialised.  `vaddr` and `paddr` must be
/// 4 KiB-aligned.
pub unsafe fn map_page(vaddr: VirtAddr, paddr: PhysAddr, flags: u64) {
    debug_assert_eq!(vaddr & (PAGE_SIZE - 1), 0, "map_page: vaddr unaligned");
    debug_assert_eq!(paddr & (PAGE_SIZE - 1), 0, "map_page: paddr unaligned");
    assert_wx(flags);

    let l0 = KERNEL_L0.get();
    let l1 = ensure_table(l0, l0_idx(vaddr));
    let l2 = ensure_table(l1, l1_idx(vaddr));

    let l2e = (*l2).entry(l2_idx(vaddr));
    if l2e & DESC_VALID != 0 && l2e & DESC_TABLE == 0 {
        // A block descriptor already covers this address — nothing to do.
        return;
    }

    let l3 = ensure_table(l2, l2_idx(vaddr));

    // At level 3 every valid descriptor must carry the page-descriptor
    // encoding bits[1:0] = 0b11.  Callers pass block-style flags (e.g.
    // FLAGS_BLOCK_DEVICE); force the PAGE type bit so the entry is a
    // valid L3 page descriptor regardless.
    (*l3).set_entry(l3_idx(vaddr), (paddr as u64) | flags | DESC_PAGE);
}

/// Map a contiguous physical range [paddr .. paddr + size) to the same
/// virtual range (identity map) with the given `flags`.
///
/// `size` is rounded up to the nearest page.
///
/// # Safety
/// Same requirements as `map_page`.
pub unsafe fn map_range(paddr: PhysAddr, size: usize, flags: u64) {
    let pages = size.div_ceil(PAGE_SIZE);
    for i in 0..pages {
        let offset = i * PAGE_SIZE;
        map_page(paddr + offset, paddr + offset, flags);
    }
}

/// Identity-map a region as a series of 2 MiB block descriptors.
///
/// `vaddr`/`paddr` must be 2 MiB-aligned and `size` a multiple of 2 MiB.
/// Used at boot to pre-map large ranges before the MMU is enabled.
///
/// # Safety
/// Frame allocator must be initialised.
pub unsafe fn map_block(vaddr: VirtAddr, paddr: PhysAddr, size: usize, flags: u64) {
    assert_eq!(
        vaddr & (2 * 1024 * 1024 - 1),
        0,
        "map_block: vaddr unaligned"
    );
    assert_eq!(
        paddr & (2 * 1024 * 1024 - 1),
        0,
        "map_block: paddr unaligned"
    );
    assert_wx(flags);

    let l0 = KERNEL_L0.get();
    let l1 = ensure_table(l0, l0_idx(vaddr));
    let l2 = ensure_table(l1, l1_idx(vaddr));

    let mut offset = 0;
    while offset < size {
        (*l2).set_entry(
            l2_idx(vaddr + offset),
            (paddr as u64 + offset as u64) | flags,
        );
        offset += 2 * 1024 * 1024;
    }
}

// ── Per-task address spaces (Phase 6) ─────────────────────────────────────────

/// Allocate a page-table frame and reserve it in the frame allocator so it
/// is never handed out as normal memory while a task's tables are live.
///
/// # Safety
/// Frame allocator must be initialised.
unsafe fn alloc_table_frame() -> usize {
    let phys = alloc_frame().expect("page table: out of memory");
    super::frame::reserve_region(phys, PAGE_SIZE);
    phys
}

/// Recursively clone the kernel's table levels into freshly allocated
/// frames.  `src` is the physical address of a table page, `level` 0 = L0.
///
/// Every valid table descriptor is cloned; block/page descriptors (and
/// zero entries) are copied verbatim.
///
/// # Safety
/// Frame allocator must be initialised.  `src` must be a valid table.
unsafe fn clone_level(src: PhysAddr, level: usize) -> PhysAddr {
    let dst = alloc_table_frame() as *mut PageTable;
    let src_tbl = src as *const PageTable;
    for i in 0..512 {
        let e = (*src_tbl).entry(i);
        if e & DESC_VALID != 0 && e & DESC_TABLE != 0 && level < 3 {
            let child_phys = clone_level((e & 0x0000_FFFF_FFFF_F000) as usize, level + 1);
            (*dst).set_entry(i, (child_phys as u64) | DESC_VALID | DESC_TABLE);
        } else {
            (*dst).set_entry(i, e);
        }
    }
    dst as usize
}

/// Clone the kernel's identity map into a fresh set of tables and return
/// the physical address of the new L0 root.
///
/// The clone maps the entire DDR + MMIO EL1-only — exactly like the kernel
/// table — so the kernel can run (and touch any task's memory) while this
/// table is active.  EL0-visible pages are added afterwards with
/// `map_user_pages` / `set_user_block`.
///
/// # Safety
/// Frame allocator must be initialised.
pub unsafe fn clone_kernel_table() -> PhysAddr {
    let root = clone_level(kernel_l0_phys(), 0);
    log::debug!("page_table: cloned kernel table root={:#x}", root);
    root
}

/// Map the 4 KiB pages `[va .. va + size)` of the table rooted at `root`
/// with `flags` (typically `FLAGS_USER_*`), splitting any covering 2 MiB
/// block descriptor into an L3 table whose other entries stay EL1-only.
///
/// # Safety
/// `root` must be a valid task table (phys) and `va`/`size` page-aligned.
pub unsafe fn map_user_pages(root: PhysAddr, va: usize, size: usize, flags: u64) {
    debug_assert_eq!(va & (PAGE_SIZE - 1), 0, "map_user_pages: va unaligned");
    debug_assert_eq!(size & (PAGE_SIZE - 1), 0, "map_user_pages: size unaligned");
    assert_wx(flags);

    let l0 = root as *mut PageTable;
    let l1 = ensure_table(l0, l0_idx(va));
    let l2 = ensure_table(l1, l1_idx(va));

    // Walk page-by-page so the split happens exactly once per block.
    let mut offset = 0;
    while offset < size {
        let cur = va + offset;
        let l2e = (*l2).entry(l2_idx(cur));
        if l2e & DESC_VALID != 0 && l2e & DESC_TABLE == 0 {
            // Covering block descriptor — split it into an L3 table.  The
            // other pages keep the block's attributes (normal vs device,
            // AP, shareability, XN) so we never silently change how the
            // kernel sees the rest of the 2 MiB range.
            let l3 = alloc_table_frame() as *mut PageTable;
            let block_base = cur & !(2 * 1024 * 1024 - 1);
            // Keep every descriptor bit the block carries (valid, AttrIndx,
            // NS, AP, SH, AF, nG, UXN, PXN) and switch the type bit to PAGE.
            let fill_flags = (l2e & (0xFFF | DESC_UXN | DESC_PXN)) | DESC_PAGE;
            for i in 0..512 {
                (*l3).set_entry(
                    i,
                    (block_base as u64 + (i as u64 * PAGE_SIZE as u64)) | fill_flags,
                );
            }
            (*l2).set_entry(l2_idx(cur), (l3 as u64) | DESC_VALID | DESC_TABLE);
        }
        let l3 = ensure_table(l2, l2_idx(cur));
        (*l3).set_entry(l3_idx(cur), (cur as u64) | flags);
        offset += PAGE_SIZE;
    }
    // Real hardware (Phase 16): the table writes above are plain stores;
    // make them globally visible, then drop stale TLB entries.
    super::super::arch::aarch64::cache::tlb_flush_all();
}

/// Map a single page `va → pa` in the table rooted at `root` (Phase 19).
///
/// Unlike `map_user_pages` (identity VA == PA), the destination frame is
/// explicit — the demand-fill path maps VAs onto the shared zero page, and
/// the COW split maps them onto a fresh private frame.
///
/// Intermediate levels are allocated on demand, so a fault address with no
/// table entries at all (a free VA zone) works too.
///
/// # Safety
/// `root` must be a valid task table (phys) and `va`/`pa` page-aligned.
pub unsafe fn map_user_frame(root: PhysAddr, va: usize, pa: PhysAddr, flags: u64) {
    debug_assert_eq!(va & (PAGE_SIZE - 1), 0, "map_user_frame: va unaligned");
    debug_assert_eq!(pa & (PAGE_SIZE - 1), 0, "map_user_frame: pa unaligned");
    assert_wx(flags);

    let l0 = root as *mut PageTable;
    let l1 = ensure_table(l0, l0_idx(va));
    let l2 = ensure_table(l1, l1_idx(va));
    let l3 = ensure_table(l2, l2_idx(va));
    (*l3).set_entry(l3_idx(va), (pa as u64) | flags);
    super::super::arch::aarch64::cache::tlb_flush_all();
}

/// Read the level-3 descriptor for `va` in the table rooted at `root`
/// (0 when none — missing intermediate tables read as zero) (Phase 19).
///
/// # Safety
/// `root` must be a valid task table (phys).
pub unsafe fn read_user_page(root: PhysAddr, va: usize) -> u64 {
    let l0 = root as *const PageTable;
    let l0e = (*l0).entry(l0_idx(va));
    if l0e & DESC_VALID == 0 {
        return 0;
    }
    let l1 = (l0e & 0x0000_FFFF_FFFF_F000) as *const PageTable;
    let l1e = (*l1).entry(l1_idx(va));
    if l1e & DESC_VALID == 0 {
        return 0;
    }
    let l2 = (l1e & 0x0000_FFFF_FFFF_F000) as *const PageTable;
    let l2e = (*l2).entry(l2_idx(va));
    if l2e & DESC_VALID == 0 || l2e & DESC_TABLE == 0 {
        return 0; // L2 is a block descriptor (or absent) — no L3 slot
    }
    let l3 = (l2e & 0x0000_FFFF_FFFF_F000) as *const PageTable;
    (*l3).entry(l3_idx(va))
}

/// Debug-only W^X audit of every EL0-visible descriptor reachable from
/// `root`: no page may be writable and executable at EL0, and every
/// EL0-executable page must also be PXN (the kernel must not run it).
/// Returns the number of EL0 (executable, non-executable) pages.
///
/// # Safety
/// `root` must be a valid task table (phys).
#[cfg(debug_assertions)]
pub unsafe fn audit_user_wx(root: PhysAddr) -> (usize, usize) {
    unsafe fn walk(table: PhysAddr, level: usize, exec: &mut usize, data: &mut usize) {
        let t = table as *const PageTable;
        for i in 0..512 {
            let e = (*t).entry(i);
            if e & DESC_VALID == 0 {
                continue;
            }
            if level < 3 && e & DESC_TABLE != 0 {
                walk((e & 0x0000_FFFF_FFFF_F000) as usize, level + 1, exec, data);
                continue;
            }
            // AP[1] = 1 is what makes a descriptor EL0-visible.
            if e & DESC_AP_RW_EL0 == 0 {
                continue;
            }
            let writable = e & DESC_AP_MASK == DESC_AP_RW_EL0;
            let executable = e & DESC_UXN == 0;
            assert!(
                !(writable && executable),
                "W^X audit: EL0 descriptor is writable+executable ({:#x})",
                e
            );
            assert!(
                !executable || e & DESC_PXN != 0,
                "W^X audit: EL0-executable descriptor lacks PXN ({:#x})",
                e
            );
            if executable {
                *exec += 1;
            } else {
                *data += 1;
            }
        }
    }
    let mut exec = 0;
    let mut data = 0;
    walk(root, 0, &mut exec, &mut data);
    (exec, data)
}

/// Translate `va` through the table rooted at `root`, returning the final
/// physical address (including the page offset) and the final descriptor.
///
/// Supports 1 GiB and 2 MiB block descriptors as well as 4 KiB pages, so
/// callers can validate ranges that use either mapping granularity.  Only
/// the descriptor is returned; permission checks belong to the caller.
///
/// # Safety
/// `root` must be a valid task table (phys).
pub unsafe fn translate_user(root: PhysAddr, va: usize) -> Option<(PhysAddr, u64)> {
    const PAGE_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    const L2_BLOCK_MASK: u64 = 0x0000_FFFF_FFE0_0000;
    const L1_BLOCK_MASK: u64 = 0x0000_FFFF_C000_0000;

    let l0e = (*(root as *const PageTable)).entry(l0_idx(va));
    if l0e & DESC_VALID == 0 || l0e & DESC_TABLE == 0 {
        return None;
    }
    let l1 = (l0e & PAGE_MASK) as *const PageTable;
    let l1e = (*l1).entry(l1_idx(va));
    if l1e & DESC_VALID == 0 {
        return None;
    }
    if l1e & DESC_TABLE == 0 {
        // 1 GiB block.
        let pa = (l1e & L1_BLOCK_MASK) as usize + (va & 0x3FFF_FFFF);
        return Some((pa, l1e));
    }
    let l2 = (l1e & PAGE_MASK) as *const PageTable;
    let l2e = (*l2).entry(l2_idx(va));
    if l2e & DESC_VALID == 0 {
        return None;
    }
    if l2e & DESC_TABLE == 0 {
        // 2 MiB block.
        let pa = (l2e & L2_BLOCK_MASK) as usize + (va & 0x1F_FFFF);
        return Some((pa, l2e));
    }
    let l3 = (l2e & PAGE_MASK) as *const PageTable;
    let l3e = (*l3).entry(l3_idx(va));
    // A level-3 descriptor must carry the page encoding (bits[1:0] = 0b11).
    if l3e & (DESC_VALID | DESC_PAGE) != (DESC_VALID | DESC_PAGE) {
        return None;
    }
    Some(((l3e & PAGE_MASK) as usize + (va & (PAGE_SIZE - 1)), l3e))
}

/// Overwrite the level-3 descriptor for `va` in the table rooted at `root`
/// and flush the TLB (Phase 19).  The old entry must be a valid page
/// descriptor (COW split / AF fixup both rewrite existing pages).
///
/// # Safety
/// `root` must be a valid task table (phys).
pub unsafe fn write_user_page(root: PhysAddr, va: usize, entry: u64) {
    assert_wx(entry);
    let l0 = root as *mut PageTable;
    let l1 = ((&*l0).entry(l0_idx(va)) & 0x0000_FFFF_FFFF_F000) as *mut PageTable;
    let l2 = ((&*l1).entry(l1_idx(va)) & 0x0000_FFFF_FFFF_F000) as *mut PageTable;
    let l3 = ((&*l2).entry(l2_idx(va)) & 0x0000_FFFF_FFFF_F000) as *mut PageTable;
    (*l3).set_entry(l3_idx(va), entry);
    super::super::arch::aarch64::cache::tlb_flush_all();
}

/// Patch the flags of a 2 MiB block descriptor in the table rooted at
/// `root` (used to grant an EL0 task a whole MMIO window in place, without
/// splitting it into pages).
///
/// # Safety
/// `root` must be a valid task table and `va` 2 MiB-aligned.
pub unsafe fn set_user_block(root: PhysAddr, va: usize, flags: u64) {
    debug_assert_eq!(
        va & (2 * 1024 * 1024 - 1),
        0,
        "set_user_block: va unaligned"
    );
    assert_wx(flags);
    let l0 = root as *mut PageTable;
    let l1 = ensure_table(l0, l0_idx(va));
    let l2 = ensure_table(l1, l1_idx(va));
    let e = (*l2).entry(l2_idx(va));
    assert!(
        e & DESC_VALID != 0 && e & DESC_TABLE == 0,
        "set_user_block: no block"
    );
    (*l2).set_entry(l2_idx(va), (e & 0x0000_FFFF_FFFF_F000) | flags);
    // Real hardware (Phase 16): flush the TLB after the descriptor change.
    super::super::arch::aarch64::cache::tlb_flush_all();
}

/// Invalidate all stage-1 TLB entries (after any table/descriptor change).
///
/// # Safety
/// Must not be called from EL0.
pub fn flush_tlb() {
    unsafe {
        core::arch::asm!("tlbi vmalle1is", "dsb sy", "isb", options(nomem, nostack));
    }
}

/// Free every page-table frame reachable from `root` (the task's tables,
/// not the memory its descriptors point to), so the frames return to the
/// allocator.
///
/// Must be called when a task is killed *and its tables are no longer
/// active*.  The caller clears the task's `ttbr0` first.
///
/// # Safety
/// `root` must be a task table allocated by `clone_kernel_table` /
/// `alloc_table_frame`, not the kernel's own table.
pub unsafe fn free_task_tables(root: PhysAddr) {
    unsafe fn walk(tbl: PhysAddr, level: usize) {
        let t = tbl as *const PageTable;
        for i in 0..512 {
            let e = (*t).entry(i);
            if level < 3 && e & DESC_VALID != 0 && e & DESC_TABLE != 0 {
                walk((e & 0x0000_FFFF_FFFF_F000) as usize, level + 1);
            }
        }
        // Release the table frame itself (it was reserved by
        // `alloc_table_frame` — a plain free restores its bit).
        super::frame::free_frame(tbl);
    }
    debug_assert_ne!(root, kernel_l0_phys(), "free_task_tables: kernel table");
    walk(root, 0);
    log::debug!("page_table: freed task tables root={:#x}", root);
}

// ── MMU enable ────────────────────────────────────────────────────────────────

/// Build the kernel identity map and enable the MMU.
///
/// After this call all physical addresses equal their virtual addresses.
///
/// Mapping strategy: every range is pre-mapped *before* the MMU is enabled,
/// using 2 MiB block descriptors.  The ranges come from `machine` (Phase
/// 16), so the same code serves `virt` and `sbsa-ref`:
///
///   • the machine's DRAM window (normal WB/WA, RWX) — base + size from
///     the device tree, fallback to the machine default;
///   • GICv3 distributor + redistributors (device-nGnRnE);
///   • PL011 UART (device-nGnRnE);
///   • `virt` only: the virtio-mmio transport window.
///
/// Mapping the *entire* DDR means any frame later handed out by the frame
/// allocator (shared memory, guest RAM, page tables) is already mapped —
/// no table allocation is required after the MMU is live, which avoids the
/// classic "who maps the page-table pages?" chicken-and-egg problem.
///
/// Phase 16 (real hardware): the handover follows the ARM DDI 0487
/// sequence — DSB ISH (table writes visible), TLB flush + I-cache
/// invalidation while the MMU is still off, `isb`, set SCTLR_EL1.M, then
/// re-flush the TLB.  QEMU ignores caches; real CPUs do not.
///
/// # Safety
/// Must be called exactly once, after the frame allocator is initialised.
pub unsafe fn enable(ram_base: usize, ram_size: usize) {
    let m = crate::arch::aarch64::machine();
    use super::super::arch::aarch64::cache;

    // 1. Entire DRAM window as 2 MiB blocks (identity, RWX for now).
    map_block(ram_base, ram_base, ram_size, FLAGS_BLOCK_NORMAL);

    // 2. GICv3 distributor + redistributors (device-nGnRnE).  Page
    //    granularity: the machine bases (0x0800_0000 / 0x080A_0000 on
    //    `virt`, 0x4006_0000 / 0x4008_0000 on `sbsa-ref`) are not 2 MiB
    //    aligned, so 2 MiB block descriptors cannot cover them directly.
    map_range(m.gic_dist_base, 2 * 1024 * 1024, FLAGS_BLOCK_DEVICE);
    map_range(m.gic_redist_base, 2 * 1024 * 1024, FLAGS_BLOCK_DEVICE);

    // 3. PL011 UART (device-nGnRnE), one page is enough.
    map_range(m.uart_base, PAGE_SIZE, FLAGS_BLOCK_DEVICE);

    // 4. `virt` only: QEMU virtio-mmio transports (32 slots × 0x200 in a
    //    2 MiB window).  `sbsa-ref` has no virtio-mmio (everything is on
    //    the PCI bus).
    if m.virtio_mmio_base != 0 {
        map_range(m.virtio_mmio_base, 2 * 1024 * 1024, FLAGS_BLOCK_DEVICE);
    }

    // 5. Legacy guest-console window (0x0900_0000): the Phase-3 stub and
    //    Phase-21 RTOS guests print through a PL011 they hard-wire to the
    //    QEMU `virt` address.  Mapping it as device memory on *every*
    //    machine keeps those guests fault-free on `sbsa-ref` (there the
    //    accesses reach unassigned bus space and are silently absorbed;
    //    on `virt` it is the real PL011).  Without this a guest's first
    //    console write takes a data abort in the middle of guest code —
    //    indistinguishable from a kernel bug.
    map_range(0x0900_0000, 2 * 1024 * 1024, FLAGS_BLOCK_DEVICE);

    // 5. Install TTBR0_EL1 (user/low address space) — we use TTBR0 for
    //    the identity map since our kernel VAs are below 0x0001_0000_0000.
    //    Real hardware: DSB ISH makes the table writes above globally
    //    visible before the MMU reads them.
    cache::dsb_ish();
    let ttbr0 = kernel_l0_phys() as u64;
    core::arch::asm!(
        "msr TTBR0_EL1, {t}",
        "isb",
        t = in(reg) ttbr0,
        options(nomem, nostack)
    );

    // 6. TLB + I-cache maintenance while the MMU is still off.
    cache::before_mmu_enable();

    // 7. Enable MMU: set SCTLR_EL1.M (bit 0), I-cache (bit 12) and the
    //    cacheability bits (C bit 2, D-cache) — the identity map is
    //    Normal WB/WA, so the D-cache must be on to use it as intended.
    let mut sctlr: u64;
    core::arch::asm!("mrs {s}, SCTLR_EL1", s = out(reg) sctlr, options(nomem, nostack));
    sctlr |= 1 | (1 << 2) | (1 << 12); // M | C | I
    core::arch::asm!(
        "msr SCTLR_EL1, {s}",
        "isb",
        s = in(reg) sctlr,
        options(nomem, nostack)
    );

    // 8. Re-flush the TLB and synchronize after the enable.
    cache::after_mmu_enable();

    log::info!("MMU enabled — identity map active (DDR + MMIO pre-mapped)");
}

/// Enable the MMU on a *secondary* CPU (Phase 11 SMP): the identity map
/// itself is global (already built by `enable()` on CPU 0), but TTBR0,
/// the TLB, the I-cache and SCTLR_EL1.M are per-CPU and reset to 0 on a
/// fresh core.
///
/// Must be called after `mmu::init()` (TCR/MAIR are also per-CPU).
///
/// # Safety
/// Called from `kmain_secondary_entry` on the secondary CPU itself.
pub unsafe fn enable_secondary() {
    use super::super::arch::aarch64::cache;

    // Make any prior writes globally visible, then install TTBR0.
    cache::dsb_ish();
    let ttbr0 = kernel_l0_phys() as u64;
    core::arch::asm!(
        "msr TTBR0_EL1, {t}",
        "isb",
        t = in(reg) ttbr0,
        options(nomem, nostack)
    );
    cache::before_mmu_enable();
    let mut sctlr: u64;
    core::arch::asm!("mrs {s}, SCTLR_EL1", s = out(reg) sctlr, options(nomem, nostack));
    sctlr |= 1 | (1 << 2) | (1 << 12); // M | C | I
    core::arch::asm!(
        "msr SCTLR_EL1, {s}",
        "isb",
        s = in(reg) sctlr,
        options(nomem, nostack)
    );
    cache::after_mmu_enable();
}
