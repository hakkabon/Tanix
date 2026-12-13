//! Server-process registry and spawn (Phase 6/7).
//!
//! Each server is a separate no_std binary (a member of the workspace under
//! `servers/`), embedded into the kernel at compile time via
//! `include_bytes!` (feature `embed-servers`), exactly like the Zephyr-stub
//! guest.  At spawn time the kernel:
//!
//!   1. zeroes the server's private RAM region,
//!   2. loads the binary (ELF, linked at its final address),
//!   3. **clones the kernel's page tables** into a per-task address space
//!      (Phase 6): every EL1-only mapping is kept, and the server's own
//!      region pages (plus, for the display server, its virtio-mmio window)
//!      are made EL0-visible,
//!   4. creates an **EL0** scheduler task (SPSR_EL1 = EL0t) with a user
//!      stack, a kernel stack at the top of its region, and a `BootInfo`
//!      block in its region (task id) preloaded into its callee-saved x19,
//!   5. hands it the task via `spawn_server_user`; from then on the server
//!      calls the kernel through `svc #0` (see `ipc::syscall`).
//!
//! Phase 7 assigns each server a scheduling priority (see `SERVER_PRIOS`):
//! the display server (GPU owner) is highest, the `hog` spin-demo is
//! lowest, the Phase-4 services sit in the middle.
//!
//! Unlike the Phase-3 guest (loaded at a dynamic address), the servers link
//! at a **fixed** physical address (`LINK_BASE` in each crate's build.rs).
//! The addresses are absolute in the image (function pointers in vtables,
//! static data), so relocation would be required to run them anywhere else;
//! the fixed bases below make them plain statically-linked executables,
//! exactly like the kernel itself.  The bases are chosen clear of the
//! kernel image and the Phase-3 guest RAM, and are identity-mapped by the
//! MMU.
//!
//! `init` is the root server; `pm` (process manager), `mem` (memory
//! service) and `dev` (device service) are started by `init` through the
//! `spawn` syscall, and a `worker` binary exists so `pm` has something
//! realistic to exec.

use crate::mem::{page_table, PAGE_SIZE};
use crate::sched::task::spawn_server_user_locked;
use crate::sched::{BootInfo, TaskId};
use crate::vm::loader;

/// Private memory region size per server (frames).  128 KiB each.
pub const SERVER_RAM_PAGES: usize = 32;

/// User stack size per server (below the EL1-only kernel stack at the top
/// of the region).
pub const USER_STACK_SIZE: usize = 16 * 1024;

/// virtio-mmio window granted to the display server: 32 transports × 0x200
/// bytes, all within 16 KiB (see `servers/display/src/virtio.rs`).
/// `virt` only — `sbsa-ref` has no virtio-mmio (Phase 16).
const DISPLAY_MMIO_BASE: usize = 0x0A00_0000;
const DISPLAY_MMIO_SIZE: usize = 32 * 0x200;

// ── MMIO capability table (Phase 19) ─────────────────────────────────────────
//
// A server may map a device window only when the window is covered by one
// of its granted capabilities — `SYS_MAP_DEVICE` and `SYS_MAP_CAP` are both
// validated against this table.  The windows are *permissions*, resolved to
// machine-specific addresses at check time; the mapping itself happens on
// demand through the syscalls.

/// What a capability names (the address depends on the machine).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapKind {
    /// The machine's PL011 UART window.
    Uart,
    /// QEMU `virt` virtio-mmio transport window (none on `sbsa-ref`).
    VirtioMmio,
    /// PCIe ECAM config space.
    Ecam,
    /// PCI memory BAR window.
    PciMem,
}

/// One granted capability: a device family and a window size.
#[derive(Clone, Copy)]
pub struct MmioCap {
    pub kind: CapKind,
    pub size: usize,
}

/// Per-server capability grants (Phase 19).  `dev` owns the console UART,
/// `net` the PCIe config + BAR space, `display` the virtio-mmio transports.
pub const SERVER_MMIO_CAPS: &[(&str, &[MmioCap])] = &[
    (
        "dev",
        &[MmioCap {
            kind: CapKind::Uart,
            size: PAGE_SIZE,
        }],
    ),
    (
        "net",
        &[
            MmioCap {
                kind: CapKind::Ecam,
                size: 16 * 1024 * 1024,
            },
            MmioCap {
                kind: CapKind::PciMem,
                size: 0x3000_0000,
            },
        ],
    ),
    // Phase 20: `fs` owns the virtio-blk PCI device (same windows as `net`).
    (
        "fs",
        &[
            MmioCap {
                kind: CapKind::Ecam,
                size: 16 * 1024 * 1024,
            },
            MmioCap {
                kind: CapKind::PciMem,
                size: 0x3000_0000,
            },
        ],
    ),
    (
        "display",
        &[MmioCap {
            kind: CapKind::VirtioMmio,
            size: DISPLAY_MMIO_SIZE,
        }],
    ),
];

/// Resolve a capability window to machine-specific `(base, size)`.
/// `None` when the cap index is out of range or the window does not exist
/// on this machine (e.g. virtio-mmio on `sbsa-ref`).
pub fn cap_window_for(name: &str, idx: usize) -> Option<(usize, usize)> {
    let caps = SERVER_MMIO_CAPS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, c)| *c)?;
    let cap = caps.get(idx)?;
    let m = crate::arch::aarch64::machine();
    let base = match cap.kind {
        CapKind::Uart => m.uart_base,
        CapKind::VirtioMmio => m.virtio_mmio_base,
        CapKind::Ecam => {
            if m.id == crate::arch::aarch64::machine::MACHINE_SBSA_REF {
                0xF000_0000
            } else {
                0x3F00_0000
            }
        }
        CapKind::PciMem => {
            if m.id == crate::arch::aarch64::machine::MACHINE_SBSA_REF {
                0xC000_0000
            } else {
                0x1000_0000
            }
        }
    };
    if base == 0 {
        return None;
    }
    Some((base, cap.size))
}

/// Does the caller's capability set permit mapping `[base, base + size)`?
pub fn cap_permits(name: &str, base: usize, size: usize) -> bool {
    (0..16).any(|i| match cap_window_for(name, i) {
        Some((cap_base, cap_size)) => {
            base >= cap_base && size <= cap_size && base - cap_base + size <= cap_size
        }
        None => false,
    })
}

// ── Interrupt-line capabilities (Phase 22 hardening) ─────────────────────────
//
// `wait_irq` / `irq_pending` take an INTID, so without a capability a task
// could arm and consume any GIC line (including kernel PPIs).  Only the
// device servers that actually drive an interrupt are granted their
// machine's SPI windows; the kernel additionally rejects PPIs/SGIs and
// enforces a single owner per line (see `kernel/src/irq.rs`).

/// A window of user-waitable GIC SPIs granted to one image.
#[derive(Clone, Copy)]
pub struct IrqCap {
    pub first: u32,
    pub count: u32,
}

/// QEMU `virt`: the four gpex INTx lines are SPIs 35..38 (hw/arm/virt.c).
static PCI_INTX_VIRT: [IrqCap; 1] = [IrqCap {
    first: 35,
    count: 4,
}];
/// QEMU `sbsa-ref`: the four gpex INTx lines are SPIs 40..43.
static PCI_INTX_SBSA: [IrqCap; 1] = [IrqCap {
    first: 40,
    count: 4,
}];
/// QEMU `virt`: virtio-mmio transports use SPIs 48..79 (`48 + slot`).
static VIRTIO_MMIO_VIRT: [IrqCap; 1] = [IrqCap {
    first: 48,
    count: 32,
}];
static NO_IRQS: [IrqCap; 0] = [];

/// Interrupt windows granted to `name` on the running machine.  `net` and
/// `fs` discover their PCI INTx line at runtime; `display` owns the
/// virtio-mmio transport window (absent on `sbsa-ref`).
pub fn irq_caps_for(name: &str) -> &'static [IrqCap] {
    let sbsa = crate::arch::aarch64::machine::is_sbsa_ref();
    match name {
        "net" | "fs" => {
            if sbsa {
                &PCI_INTX_SBSA
            } else {
                &PCI_INTX_VIRT
            }
        }
        "display" if !sbsa => &VIRTIO_MMIO_VIRT,
        _ => &NO_IRQS,
    }
}

/// May `name` wait on `intid`?
pub fn irq_permitted(name: &str, intid: u32) -> bool {
    irq_caps_for(name)
        .iter()
        .any(|c| intid >= c.first && intid - c.first < c.count)
}

// ── Task authority (Phase 22 hardening) ──────────────────────────────────────
//
// Task-control syscalls (`spawn` / `exec` / `exit_task`) are capabilities,
// not ambient rights.  The kernel grants a fixed authority mask at spawn
// time based on the boot image name; a syscall-created child can never
// exceed its creator's mask, and the mask is never raised afterwards.

/// May create new tasks from the embedded image registry.
pub const AUTH_SPAWN: u8 = 1 << 0;
/// May replace an image (`exec`) and retire the previous instance.
pub const AUTH_EXEC: u8 = 1 << 1;
/// May terminate arbitrary tasks (parents may always terminate children).
pub const AUTH_KILL: u8 = 1 << 2;

/// Authority granted to a boot image.  `init` is the root server, `pm` is
/// the process manager, and `shell` may launch app images; every other
/// server starts with no task-control authority.
pub fn authority_for(name: &str) -> u8 {
    match name {
        "init" | "pm" => AUTH_SPAWN | AUTH_EXEC | AUTH_KILL,
        "shell" => AUTH_EXEC,
        _ => 0,
    }
}

/// True when `name` owns kernel-granted MMIO windows.  Such images may only
/// be created by a SPAWN-capable task, so an app that can `exec` cannot
/// mint a replacement device server (and inherit its mappings by name).
pub fn has_mmio_caps(name: &str) -> bool {
    SERVER_MMIO_CAPS
        .iter()
        .any(|(n, caps)| *n == name && !caps.is_empty())
}

// ── Embedded binaries ─────────────────────────────────────────────────────────

#[cfg(feature = "embed-servers")]
static SERVER_BINS: &[(&str, &[u8])] = &[
    ("init", include_bytes!(env!("TANIX_INIT_BIN_PATH"))),
    ("pm", include_bytes!(env!("TANIX_PM_BIN_PATH"))),
    ("mem", include_bytes!(env!("TANIX_MEM_BIN_PATH"))),
    ("dev", include_bytes!(env!("TANIX_DEV_BIN_PATH"))),
    ("worker", include_bytes!(env!("TANIX_WORKER_BIN_PATH"))),
    ("display", include_bytes!(env!("TANIX_DISPLAY_BIN_PATH"))),
    ("ui-demo", include_bytes!(env!("TANIX_UI_DEMO_BIN_PATH"))),
    ("wm", include_bytes!(env!("TANIX_WM_BIN_PATH"))),
    ("counter", include_bytes!(env!("TANIX_COUNTER_BIN_PATH"))),
    ("clock", include_bytes!(env!("TANIX_CLOCK_BIN_PATH"))),
    ("hog", include_bytes!(env!("TANIX_HOG_BIN_PATH"))),
    ("ramfs", include_bytes!(env!("TANIX_RAMFS_BIN_PATH"))),
    ("shell", include_bytes!(env!("TANIX_SHELL_BIN_PATH"))),
    ("net", include_bytes!(env!("TANIX_NET_BIN_PATH"))),
    ("ping", include_bytes!(env!("TANIX_PING_BIN_PATH"))),
    ("pong", include_bytes!(env!("TANIX_PONG_BIN_PATH"))),
    ("sec", include_bytes!(env!("TANIX_SEC_BIN_PATH"))),
    ("fs", include_bytes!(env!("TANIX_FS_BIN_PATH"))),
    ("can", include_bytes!(env!("TANIX_CAN_BIN_PATH"))),
    ("can-demo", include_bytes!(env!("TANIX_CAN_DEMO_BIN_PATH"))),
];

#[cfg(not(feature = "embed-servers"))]
static SERVER_BINS: &[(&str, &[u8])] = &[];

/// Fixed link/runtime base per server — MUST match `--defsym=LINK_BASE` in
/// each crate's `servers/*/build.rs`.
///
/// The bases must stay clear of everything the frame allocator hands out:
/// the kernel image (which embeds the server binaries — a full debug build
/// pushes its end to ~0x4131_0000) and the Phase-3 guest RAM / shmem and the
/// display framebuffer (4 MiB) allocated just after it.  The 0x4200_0000
/// block (20 × 128 KiB slots = 2.5 MiB) leaves >13 MiB of headroom above the
/// current kernel image in a full debug build.
///
/// `reserve_regions()` runs *before* any dynamic allocation (kmain, right
/// after the frame allocator starts), so neither the guest nor any server
/// can receive frames that overlap a live server image.
pub const SERVER_BASES: &[(&str, usize)] = &[
    ("init", 0x4200_0000),
    ("pm", 0x4202_0000),
    ("mem", 0x4204_0000),
    ("dev", 0x4206_0000),
    ("worker", 0x4208_0000),
    ("display", 0x420A_0000),
    ("ui-demo", 0x420C_0000),
    ("hog", 0x420E_0000),
    ("wm", 0x4210_0000),
    ("counter", 0x4212_0000),
    ("clock", 0x4214_0000),
    ("ramfs", 0x4216_0000),
    ("shell", 0x4218_0000),
    ("net", 0x421A_0000),
    ("ping", 0x421C_0000),
    ("pong", 0x421E_0000),
    ("sec", 0x4220_0000),
    ("fs", 0x4222_0000),
    ("can", 0x4224_0000),
    ("can-demo", 0x4226_0000),
];

/// Phase 16: the fixed link bases above are chosen for the `virt` machine's
/// 1 GiB DRAM window (`0x4000_0000`).  Other machines move the whole RAM
/// window by a constant offset — `sbsa-ref` starts its DDR at 1 TiB
/// (`0x100_0000_0000`) — and every server binary is *linked at the shifted
/// address* (the sbsa server build sets `TANIX_LINK_SHIFT` in `justfile`,
/// which all `servers/*/build.rs` add to their base).  This must stay in
/// lockstep with those build scripts.
fn machine_base_shift() -> usize {
    let m = crate::arch::aarch64::machine();
    if m.id == crate::arch::aarch64::machine::MACHINE_SBSA_REF {
        // The sbsa-ref kernel image — .text/.rodata/.data, .bss (ends
        // 0x100010f0158), the EL3 stack and the secure payload — spans
        // `_start`..`__kernel_end` (0x10000080000..0x10001110000) and
        // overlaps the plain-shifted server map (worker..wm).  Walk the
        // whole map up by 32 MiB so every server region sits above the
        // kernel image; mirrors `TANIX_LINK_SHIFT=0xFFC2000000` in the
        // `servers-sbsa` recipe of `justfile`.
        m.dram_base.wrapping_sub(0x4000_0000) + 0x200_0000
    } else {
        0
    }
}

/// The runtime base of server `name`, machine-aware (Phase 16).
pub fn server_link_base(name: &str) -> usize {
    let virt_base = SERVER_BASES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, b)| *b);
    match virt_base {
        Some(b) => b + machine_base_shift(),
        None => {
            log::error!("server: unknown server name '{}'", name);
            0
        }
    }
}

/// Scheduling priority per server (Phase 7) — lower runs first.  The
/// display server owns the GPU, so it is highest; the `hog` demo spins on
/// the CPU at the lowest priority and is only scheduled when everything
/// else is idle.
pub const SERVER_PRIOS: &[(&str, u8)] = &[
    ("init", 128),
    ("pm", 128),
    ("mem", 128),
    ("dev", 128),
    ("worker", 128),
    ("display", 32),
    ("wm", 48),
    ("ramfs", 64),
    ("ui-demo", 96),
    ("counter", 96),
    ("clock", 96),
    ("shell", 96),
    ("net", 96),
    ("ping", 96),
    ("pong", 96),
    ("sec", 96),
    ("fs", 96),
    ("can", 96),
    ("can-demo", 96),
    ("hog", 192),
];

// ── Spawn ─────────────────────────────────────────────────────────────────────

/// Spawn a server by its registered name.  Returns the new task id.
///
/// This is what the kernel's own Phase-4/5/8/9/10 boot paths call (not
/// under `SCHED_LOCK`); the `spawn` / `exec` syscalls use the locked
/// variant below instead — the syscall dispatcher already holds the lock.
pub fn spawn_by_name(name: &str) -> Result<TaskId, i32> {
    let lock = crate::sched::task::sched_lock();
    lock.lock();
    let r = spawn_by_name_locked(name);
    lock.unlock();
    r
}

/// `spawn_by_name` with `SCHED_LOCK` already held (Phase 11).
///
/// Kernel/boot callers use this variant: the task is parented to the boot
/// context and receives the image's full boot authority.
pub fn spawn_by_name_locked(name: &str) -> Result<TaskId, i32> {
    spawn_by_name_as_locked(name, TaskId(0), authority_for(name))
}

/// Spawn `name` on behalf of `parent` with an explicit authority mask.
///
/// The syscall layer must already have checked that the caller may create
/// this image and that `authority` is a subset of its own mask.  A live
/// task with the same name is rejected: every image links at one fixed
/// address, so a second instance would share (and zero) the first one's
/// code and data.
pub fn spawn_by_name_as_locked(name: &str, parent: TaskId, authority: u8) -> Result<TaskId, i32> {
    if crate::sched::task::find_live_task(name).is_some() {
        log::warn!("server: refusing duplicate live image '{}'", name);
        return Err(-17); // EEXIST
    }
    // A previous instance may have been killed while it was running on
    // another CPU.  It is a zombie and will never run again, but until that
    // CPU switches away its TTBR0 still maps the region and its kernel
    // stack may still be in use — zeroing/reloading the fixed image region
    // now would corrupt the kernel under it (and free a page table in use).
    if !crate::sched::task::image_region_quiesced(name) {
        log::warn!(
            "server: image '{}' still mapped on another CPU — refusing to reload",
            name
        );
        return Err(-16); // EBUSY
    }
    let bin = SERVER_BINS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, b)| *b)
        .ok_or(-7)?; // unknown server name
    let base = server_link_base(name);
    if base == 0 {
        return Err(-7);
    }

    let ram_size = SERVER_RAM_PAGES * PAGE_SIZE;

    // Zero the region, then load the binary.  The image links at its final
    // address, so the loader runs with base 0 (dest = vaddr = fixed phys);
    // the region bound is `base + ram_size`.
    unsafe {
        core::ptr::write_bytes(base as *mut u8, 0, ram_size);
    }
    let img = loader::load_flat_full(bin, 0, base + ram_size).map_err(|_| -9)?;
    let entry = img.entry;
    let image_end = img.image_end; // absolute (servers link at LINK_BASE)

    // ── Phase 6: per-task address space ─────────────────────────────────────
    // Clone the kernel's identity map (all of it EL1-only) and open up
    // exactly what this server may touch at EL0:
    //   • its own region: code RX, rodata RO, data/bss + bootinfo page RW
    //     (W^X — no user page is ever writable and executable),
    //   • the top 4 KiB of its user stack — the rest of the stack window is
    //     faulted in page-by-page as it grows down (Phase 19),
    //   • Phase 19: device windows are no longer granted here — servers
    //     request them through SYS_MAP_DEVICE / SYS_MAP_CAP, which the
    //     kernel validates against SERVER_MMIO_CAPS.
    // The kernel stack at the top of the region stays EL1-only.
    let ttbr0 = unsafe { page_table::clone_kernel_table() };

    let boot_page = image_end;
    let user_area_end = boot_page + PAGE_SIZE + USER_STACK_SIZE;
    assert!(
        user_area_end <= base + ram_size,
        "server '{}': image too large for its region ({:#x} .. {:#x})",
        name,
        base,
        base + ram_size
    );
    let stack_window_base = boot_page + PAGE_SIZE;
    unsafe {
        // Every image page starts as EL0 data (RW, UXN), then the loader's
        // page-aligned ranges narrow it: executable segments become RX
        // (read-only), read-only segments become RO.  BSS and the bootinfo
        // page stay RW; none of them are executable.
        page_table::map_user_pages(ttbr0, base, boot_page - base, page_table::FLAGS_USER_RW);
        if img.text_end > img.text_start {
            page_table::map_user_pages(
                ttbr0,
                img.text_start,
                img.text_end - img.text_start,
                page_table::FLAGS_USER_RX,
            );
        }
        if img.rodata_end > img.rodata_start {
            page_table::map_user_pages(
                ttbr0,
                img.rodata_start,
                img.rodata_end - img.rodata_start,
                page_table::FLAGS_USER_RO,
            );
        }
        page_table::map_user_pages(ttbr0, boot_page, PAGE_SIZE, page_table::FLAGS_USER_RW);
        page_table::map_user_pages(
            ttbr0,
            stack_window_base + USER_STACK_SIZE - PAGE_SIZE,
            PAGE_SIZE,
            page_table::FLAGS_USER_RW,
        );
        // `display` (legacy, `virt` only) probes the virtio-mmio window with
        // fixed build-time addresses and never asks for it — keep the
        // spawn-time grant (its grant is mirrored in SERVER_MMIO_CAPS).  On
        // `sbsa-ref` the window does not exist.  Phase 19: all other windows
        // are requested through SYS_MAP_DEVICE / SYS_MAP_CAP instead.
        if name == "display" && DISPLAY_MMIO_BASE != 0 {
            page_table::map_user_pages(
                ttbr0,
                DISPLAY_MMIO_BASE,
                DISPLAY_MMIO_SIZE,
                page_table::FLAGS_USER_DEVICE,
            );
        }
    }

    // Debug builds audit the finished address space: no EL0 page may be
    // writable and executable, and EL0 code must be PXN at EL1.
    #[cfg(debug_assertions)]
    {
        let (code, data) = unsafe { page_table::audit_user_wx(ttbr0) };
        log::debug!(
            "server '{}': W^X audit — {} EL0 code page(s), {} EL0 data page(s)",
            name,
            code,
            data
        );
    }

    let kernel_stack_top = base + ram_size;
    let sp_el0 = boot_page + PAGE_SIZE + USER_STACK_SIZE;
    let boot = BootInfo {
        task_id: 0,
        machine: crate::arch::aarch64::machine::machine().id,
    };
    let id = unsafe {
        spawn_server_user_locked(
            name,
            entry,
            ttbr0 as u64,
            sp_el0,
            kernel_stack_top,
            boot_page,
            boot,
            base,
            image_end,
            parent,
            authority,
        )
    }
    .ok_or(-8)?;
    // Phase 19: record the (bottom, top] stack window so the fault
    // resolver can grow it page-by-page from the single mapped top page.
    if !crate::sched::task::push_region_for(
        id,
        crate::sched::task::REGION_STACK,
        stack_window_base,
        USER_STACK_SIZE / PAGE_SIZE,
    ) {
        log::warn!("server: '{}' stack region registration failed", name);
    }
    // Phase 7: assign the server's scheduling priority.
    let prio = SERVER_PRIOS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, p)| *p)
        .unwrap_or(crate::sched::PRIO_NORMAL);
    unsafe {
        crate::sched::task::set_task_priority_locked(id, prio);
    }

    log::info!(
        "server: spawned '{}' {:?} EL0 region={:#x}+{} KB entry={:#x} image_end={:#x} ttbr0={:#x} sp_el0={:#x} prio={}",
        name, id, base, ram_size / 1024, entry, image_end, ttbr0, sp_el0, prio
    );
    Ok(id)
}

/// Whether any server binaries are embedded (feature enabled + built).
pub fn available() -> bool {
    !SERVER_BINS.is_empty()
}

/// Reserve every server's private RAM region in the physical frame
/// allocator.
///
/// The frame allocator only reserves `[RAM_START .. kernel_end]` at boot;
/// without this, kernel services (e.g. the display framebuffer, handed out
/// as one large contiguous run) can be allocated frames that overlap a
/// live server image, silently corrupting its code and data.  Must be
/// called before any server task can run or make allocations.
pub fn reserve_regions() {
    for &(name, _) in SERVER_BASES {
        let base = server_link_base(name);
        let size = SERVER_RAM_PAGES * PAGE_SIZE;
        unsafe {
            crate::mem::frame::reserve_region(base, size);
        }
        log::info!("server: reserved region {:#x}+{} KiB", base, size / 1024);
    }
}
