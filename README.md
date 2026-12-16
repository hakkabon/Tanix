# Tanix

A Rust microkernel for AArch64 — a research PoC inspired by the Minix
philosophy (a tiny trusted core, most OS services in unprivileged
processes) with an eye on automotive/embedded hypervisor use cases
(Gunyah-style VM management, a Zephyr-like RTOS co-tenant, TrustZone
secure services, and a display/UI stack).

**Status: a working QEMU prototype moving to real QCS6490 hardware.**
Tanix is a Rust microkernel (~23.6K lines across 28 workspace members:
the kernel plus 27 userspace, library, and guest crates). It boots on
two QEMU machines — `virt` (EL2→EL1 drop, PSCI from QEMU's fake EL3
firmware) and `sbsa-ref` (true EL3 reset, with Tanix's own EL3 monitor
supplying PSCI and TrustZone secure services) — and has a `qcs6490`
build target for the Radxa Dragon Q6A and RUBIK Pi 3.

The shipped stack includes SMP with a preemptive priority scheduler,
demand paging/COW, capability-gated MMIO for userspace drivers, TCP/UDP
over virtio-net, a FAT16 filesystem server over virtio-blk, a composited
display/window-manager stack, a shell over a ramdisk, secure services
over SMC, a co-tenant vCPU scheduler running a Zephyr-style RTOS guest,
and a CAN-FD IPC server with a bidirectional SLCAN-binary codec. A
GitHub Actions workflow lints and boots both QEMU machine targets on
every push; `docs/SYSCALLS.md` tracks syscall coverage and
`CHANGELOG.md` records the change history. See
[Continuous integration](#continuous-integration) and
[Current limitations](#current-limitations).

---

## What's implemented

| Area | Shipped capability |
|------|--------------------|
| Boot & machines | AArch64 `virt` boot at EL2→EL1; `sbsa-ref` EL3 monitor, TrustZone secure payload, and PSCI; UEFI/EFI handoff with ACPI (`RSDP → MADT/SPCR/MCFG`) and device-tree discovery; `qcs6490` machine target with GENI SE UART and Gunyah probe |
| Memory | Frame allocator, 4-level page tables, demand paging, copy-on-write, lazy stack growth, capability-gated device MMIO, and W^X EL0 mappings (code RX, data/stack RW with UXN) |
| Scheduling & SMP | Preemptive priority scheduler, per-CPU idle tasks, PSCI `CPU_ON`, shared runqueue, timer preemption |
| IPC & processes | Synchronous message passing, server registry, `init`/`pm`/`mem`/`dev`/`worker` Minix-style services, per-task EL0 address spaces |
| Devices | VirtIO-MMIO and modern VirtIO 1.0 over PCI; virtio-net, virtio-blk, virtio-gpu, virtio-tablet, and virtio-keyboard; IRQ wait and polling paths |
| Networking | ARP/ICMP, UDP, TCP, and a userspace virtio-net server over the shared driver library |
| Storage & shell | FAT16 file server over virtio-blk, RAMFS, interactive shell, and `exec` of embedded app images |
| Display & UI | Virtio-gpu display server, window manager/compositor with damage tracking, and counter/clock/UI demo apps |
| Security | EL3-monitor-backed secure storage, keybox, and attestation over SMC; verified on `sbsa-ref` and degrading cleanly on `virt` |
| Hypervisor & guests | Gunyah-shaped `Hypervisor` trait (VM lifecycle, shared memory, doorbells, message queues), doorbell wakeups, and an N-way co-tenant vCPU scheduler running a Zephyr-modelled RTOS guest |
| CAN-FD | `servers/can` with a bidirectional SLCAN-binary codec, CAN-FD up to 64-byte payloads, filters, poll/push receive, batching, long-frame continuations, status/error notifications, and asynchronous Tx-done; loopback link backend, with the UART backend pending |
| Tooling & CI | `just` build/boot recipes, `scripts/boot-test.sh` console-marker harness, QEMU CI matrix for `virt`/`sbsa-ref`/SMP/networking, and syscall-coverage docs |

MSI-X/ITS and NVMe are not part of the stack: storage uses virtio-blk,
and PCIe uses INTx polling rather than MSI-X.

## Real-hardware bring-up

The QEMU prototype is the reference implementation. The hardware plan
targets Qualcomm QCS6490 boards, in priority order **Radxa Dragon Q6A**
first and **RUBIK Pi 3** second. Both need the same high-level work:
replace the PL011 console with the GENI SE UART, validate GIC/timer/PSCI
behaviour against real firmware, and decide whether Tanix runs bare-metal
or as a Gunyah guest.

The **Arduino VENTUNO Q** is the CAN-FD companion: a QCS6490 UART link
to its STM32, which owns the CAN transceiver. The Tanix server, wire
codec, and IPC ABI are implemented; the STM32 firmware and GENI UART
backend are the remaining pieces.

Board-specific guidance:

- [Dragon Q6A](docs/hardware/DRAGON_Q6A.md) — boot chain, UEFI image,
  systemd-boot entry, console, recovery, and the week-one checklist.
- [RUBIK Pi 3](docs/hardware/RUBIK_PI_3.md) — shared QCS6490 findings
  and the board-specific checks.
- [Arduino VENTUNO Q](docs/hardware/ARDUINO_VENTUNO_Q.md) — UART link,
  STM32 firmware contract, and CAN-FD bring-up.
- [CAN protocol](docs/CAN_PROTOCOL.md) — SLCAN-binary wire format and
  the `M_CAN_*` IPC ABI.

A real `GunyahBackend` additionally requires EL2 stage-2 translation;
the current software vCPU scheduler shares the kernel's EL1 address
space. See [Current limitations](#current-limitations).

---

## Repository layout

```
kernel/                    the microkernel itself (no_std, freestanding binary)
  src/main.rs               boot entry (_start asm stub), kmain, milestone demo wiring
  src/arch/aarch64/
    uart.rs                 PL011 driver + log backend
    exception.rs             VBAR_EL1 install, sync/irq dispatch, user-fault triage
    vectors.s                exception vector table
    gic.rs                   GICv3 distributor + redistributor
    timer.rs                 EL1 physical timer (1 kHz preemption tick)
    mmu.rs                    TCR/MAIR configuration, page-table enable
    boot.rs                   CurrentEL / MPIDR helpers
    cache.rs                  cache maintenance + barriers (DMA ownership transfer)
    psci.rs                   PSCI over SMC (CPU_ON secondary bring-up)
    monitor.rs                EL3 monitor — TrustZone, secure services, PSCI
    fdt.rs / acpi.rs / efi.rs device-tree and ACPI/UEFI machine discovery
    machine.rs                `virt` vs `sbsa-ref` vs `qcs6490` board abstraction
  src/mem/
    frame.rs                  bitmap frame allocator
    page_table.rs             4-level page tables; identity map + MMU enable
    vm_fault.rs                demand paging / COW / stack-growth fault resolver
  src/hypervisor/
    mod.rs / backend.rs       `Hypervisor` trait: vm_create/start/resume, shmem, doorbell
    doorbell.rs                SGI doorbell register/dispatch
    message_queue.rs / msgq_abi.rs   Gunyah-style message-queue object + shared layout
  src/virtio/                shared-memory VirtIO transport (kernel side)
  src/vm/
    mod.rs                     VmRuntime: vCPU pair (kernel ↔ guest) context switch
    sched.rs                   co-tenant vCPU scheduler (multi-VM round robin)
    loader.rs                  ELF64 + raw-binary loader
    shmem.rs                   shared-memory allocator
  src/ipc/                    synchronous send/receive channels + the syscall table (27 calls)
  src/sched/                  preemptive priority scheduler; register-frame context switch
  src/smp.rs                  per-CPU state, secondary bring-up
  src/irq.rs                  IRQ dispatch, pending bitmap, SYS_WAIT_IRQ wake path
  src/server.rs               server registry: embed + spawn by name, region reservation
  link.ld / link-sbsa.ld      kernel image layout for `virt` and `sbsa-ref`
  build.rs                    linker args; generates embedded-server manifest from servers/manifest

servers/
`servers/manifest`        single source of truth: server link bases, priorities, machine shifts
  server-build.rs             shared Cargo build script for every server crate (link base + shift)
  libtanix-sys/               shared no_std crate: syscall table, Message/ABI, BootInfo
  libtanix-drv/                shared userspace driver library: PCI, virtio-pci, vring, blk, net
  libtanix-net/                TCP/UDP protocol stack
  libtanix-fs/                 FAT16 filesystem library
  libtanix-ui/                 shared UI helpers for display apps

  init/ pm/ mem/ dev/ worker/  Minix-style core: process mgmt, memory grants, device I/O
  display/                     virtio-gpu + virtio-tablet driver server
  wm/                          window manager / compositor
  ui-demo/ counter/ clock/     demo GUI apps (button+canvas, counter, clock) over the wm
  hog/                         CPU-bound demo server exercising preemption
  ramfs/ shell/                ramdisk-backed fs + interactive shell
  net/                         virtio-net server, ARP/ICMP + TCP/UDP sockets
  fs/                          FAT16-over-virtio-blk file server
  sec/                         secure-storage/keybox/attestation demo (sbsa-ref only)
  can/                         CAN-FD IPC server + SLCAN-binary wire codec
  can-demo/                    end-to-end CAN IPC client demo
  ping/ pong/                  minimal IPC ping-pong demo servers
  zephyr-stub/                 minimal VirtIO-speaking RTOS guest stub
  rtos-guest/                  Zephyr-modelled RTOS guest (k_thread/k_sem/k_msgq/k_timer)

scripts/
  qemu.sh / qemu-sbsa.sh       QEMU runners for `virt` / `sbsa-ref`
  gdb.sh                       QEMU + GDB attach
  keyboard-demo.sh / mouse-demo.sh / net-test.sh   scripted QMP-driven demos + assertions
  mkfat16.py / elf2efi.py      FAT16 demo-volume builder / ELF→PE-COFF (EFI) converter

justfile                    build/run/lint recipes for each milestone demo
```

---

## Boot sequence

Two independent boot paths share almost all of the kernel above the
entry stub:

**`virt`** (default): QEMU starts the `-kernel` image at EL2 (fake EL3
firmware supplies PSCI). `_start` reads `CurrentEL`, configures
`HCR_EL2.RW`, and erets to EL1h before any Rust code runs (SP must be
set before the compiler prologue touches the stack). `kmain` then brings
up UART → exception vectors → TCR/MAIR → GICv3 → timer → frame allocator
→ MMU enable → hypervisor backend → the embedded demo services.

**`sbsa-ref`** (feature `sbsa-ref`): CPUs reset at EL3
because `sbsa-ref` has no working PSCI of its own. Tanix's own
`monitor_el3_init` runs first: installs EL3 vectors, sets up the secure
payload in secure RAM, and only then drops the primary CPU to EL1
(secondaries park at EL3 until PSCI `CPU_ON` wakes them). From EL1
onward the boot converges with the `virt` path. This machine can also be
entered through UEFI: an EFI stub stashes the system-table
pointer, and `acpi.rs`/`fdt.rs` read the real hardware topology (GIC,
UART, PCIe ECAM) from firmware tables instead of compiled-in constants.

---

## Hypervisor backend & co-tenant scheduler

`kernel/src/hypervisor/` defines a `Hypervisor` trait shaped after
Gunyah's API (`vm_create`, `vm_start`, `vm_resume`, shared-memory
registration, doorbells, message queues). The shipped backend is a
**software vCPU scheduler**, not a second hardware exception level:
guest and kernel are register-frame contexts that hand control to each
other via context switches (`vm/mod.rs`), with no stage-2 translation or
EL2 guest isolation. This was a deliberate scope cut from the original
"port to real Gunyah" plan — the trait boundary is real, but a
hardware-backed implementation (stage-2 page tables, a genuine EL2
world) is future work.

The current implementation extends the single kernel↔guest vCPU pair
into an N-way **co-tenant scheduler** (`vm/sched.rs`): the kernel round-robins over a
tenant table, and the EL1 tick preempts a tenant mid-guest (full frame
capture) exactly like it preempts a native task, resuming it later where
it stopped. The current guest is `rtos-guest`, a Zephyr-modelled RTOS
with `k_thread`/`k_sem`/`k_msgq`/`k_sleep`/`k_timer` primitives and its
own cooperative scheduler inside each time slice.

The VMM-service ABI (`vmm_service` on the EL1 assist path, `EC_HVC64` on
the trap path) treats guest arguments as untrusted even though this
backend shares one address space: `msgq_send`/`msgq_recv` buffers must
lie entirely inside the calling VM's RAM or the shared-memory region it
was booted with, and the kernel rejects null, wrapping, empty and
out-of-range ranges before constructing a slice. That keeps a service
call from aliasing kernel data or device MMIO; it is an ABI guard, not a
substitute for the stage-2 isolation described above.

---

## Syscall surface

27 syscalls (`kernel/src/ipc/syscall.rs`):
IPC (`SEND`/`RECEIVE`), process control (`SPAWN`/`EXEC`/`EXIT`/`WHO`),
memory (`ALLOC_FRAMES`/`FREE_FRAMES`/`SHARE_FRAMES`/`UNSHARE_FRAMES`,
`MAP_DEMAND`/`MAP_COW`/`MAP_CAP`), scheduling
(`YIELD`/`SLEEP`/`WAIT_IRQ`/`IRQ_PENDING`), device access
(`MAP_DEVICE`, `CACHE_SYNC`), and — `sbsa-ref` only — the
secure-service quintet (`SEC_STORAGE_PUT/GET`, `KEYBOX_GEN/SEAL/UNSEAL`,
`ATTEST`), which round-trip through the EL3 monitor over SMC and return
`-1` on `virt` where no monitor exists.

---

## Machine targets

| | `virt` (default) | `sbsa-ref` (`--features sbsa-ref`) |
|---|---|---|
| Boot | `-kernel`, EL2 start, fake-firmware PSCI | EL3 reset, Tanix's own EL3 monitor + PSCI |
| RAM | 256 MiB @ `0x4000_0000` | window @ `0x100_0000_0000` (1 TiB) + 512 MiB secure-only @ `0x2000_0000` |
| GIC | GICv3 @ `0x0800_0000` | GICv3 @ `0x4006_0000` / `0x4008_0000` |
| Console | PL011 @ `0x0900_0000` | PL011 @ `0x6000_0000`, secure PL011 @ `0x6003_0000` |
| PCIe ECAM | `0x3F00_0000` | `0xF000_0000` |
| TrustZone | not modelled | EL3 monitor, secure payload, `sec` server demo |
| Firmware | none, or EFI/ACPI | EFI/ACPI or device tree |

The two targets build into **separate Cargo target directories**
(`target/` vs `target-sbsa/`, via `CARGO_TARGET_DIR` +
`TANIX_LINK_MACHINE`) so binaries linked at different base addresses never
collide.

---

## Build & run

Prerequisites: Rust `nightly-2026-07-01` (pinned by `rust-toolchain.toml`),
the `aarch64-unknown-none` target, QEMU (`brew install qemu` /
`apt install qemu-system-arm`), and `just`. Some recipe names retain
historical milestone labels (`qemu-phaseN`); they select boot scenarios,
not development phases.

```sh
# SMP + full socket stack on virt
just qemu-phase11

# sbsa-ref: EL3 monitor/TrustZone + all machine-agnostic servers
just qemu-sbsa

# sbsa-ref + co-tenant RTOS guest (the current head-of-line demo)
just qemu-sbsa-rtos

# Display/desktop recipes on virt
just qemu-phase5     # display server + ui-demo (virtio-gpu + virtio-tablet)
just qemu-phase7     # + preemptive scheduler, IRQ-driven GPU
just qemu-phase8     # + window manager, multiple composited apps
just qemu-phase9     # + ramfs + shell (virtio-keyboard)

# Scripted demos with QMP-injected input + assertions
just qemu-phase9-demo   # shell over injected keyboard events, screenshots
just qemu-phase8-mouse  # cursor-follows-injected-path screenshot
just net-test            # boots the SMP/socket kernel, drives UDP/TCP wire paths, asserts replies

# Fallback (no embedded guest/servers — builds and boots anywhere)
just qemu

# Quality
just fmt-check  # rustfmt, whole workspace
just lint-all   # clippy, workspace + every package, warnings as errors
just test       # host unit tests (CAN, FAT16, scheduler)
just check      # cargo check, kernel only
just ci         # all of the above, in CI order, with --locked
just debug      # QEMU + GDB attach
```

Each demo recipe builds the exact server set it needs and embeds it in
the kernel image (`embed-servers` feature) — see `justfile` for the full
recipe graph, since later recipes build on earlier server sets (for
example `servers-phase11` depends on `servers-phase10`, which depends on
`servers-phase9`).

### `sbsa-ref` notes

`qemu-sbsa` / `qemu-sbsa-rtos` boot through `scripts/qemu-sbsa.sh`,
which wires a second `-serial` chardev to `target-sbsa/sec.log` for the
secure-world console. Server binaries for this machine are built with
`TANIX_LINK_MACHINE=sbsa-ref` into `target-sbsa/` so their link bases
come from the manifest's sbsa-ref machine row and land inside the 1 TiB
RAM window; `rtos-guest` is the one binary that does *not* need the
shift (it's loaded into kernel-allocated guest RAM at runtime, like
`zephyr-stub`).

---

## Continuous integration

`.github/workflows/ci.yml` runs on every push/PR:

- **`lint`** — `just fmt-check` (rustfmt across the workspace),
  `just check`, `just lint-all` (clippy with warnings as errors across
  the workspace, every package in isolation, and the kernel's
  feature matrix), and `just test` (host unit tests) on the pinned
  `nightly-2026-07-01` toolchain. Every cargo invocation in CI — the
  lint gate and the build recipes invoked by the QEMU jobs — passes
  `--locked`, so a stale `Cargo.lock` fails the run instead of being
  silently updated; the QEMU jobs depend on this gate.
- **`virt-phase11-boot`** — builds `kernel-phase11` and boots it under
  QEMU, asserting on serial-console markers that the Minix-style server
  set *and* the socket stack actually came up (not just that the image
  built).
- **`virt-smp-boot`** — boots the same image with `-smp 4` and asserts
  all three secondary CPUs report in via PSCI `CPU_ON`.
- **`virt-smp-stress`** — repeats the full `-smp 4` boot 20 times,
  requiring every secondary to reach EL1 and park in its idle slot with
  no panic/unhandled exception (the 0d42e4f boot race was intermittent).
- **`virt-net-e2e`** — runs the existing `scripts/net-test.sh` end to
  end (UDP in/out, TCP echo, TCP out) against the real wire paths.
- **`sbsa-boot`** — builds `kernel-sbsa` and asserts both the EL3
  monitor's secure-world console and the FAT16 filesystem server came
  up.
- **`sbsa-rtos-boot`** — builds `kernel-sbsa-rtos` and asserts the
  co-tenant RTOS guest completes its demo.

The boot-assertion logic lives in `scripts/boot-test.sh`, a small
generic "boot in QEMU, wait for console markers, fail loud on timeout"
tool usable locally as well as in CI — see the script's header for
usage. A green CI run is a meaningfully stronger signal than "it
compiled": every job boots the real image and checks it did something,
not just that `cargo build` exited 0.

`docs/SYSCALLS.md` tracks which server crates exercise each of the 27
syscalls (all 27 have at least one in-tree caller); regenerate the raw
data with `just syscall-coverage`. `CHANGELOG.md` records changes by
date and area.

## Memory protection

Server address spaces are W^X: the ELF loader classifies each LOAD
segment, text is mapped read-only/executable (`PXN` set, `UXN` clear),
`.rodata` read-only/non-executable, and data, BSS and stacks read/write
with `UXN|PXN`.  COW/zero-fill and device mappings are non-executable as
well.  The page-table mapping helpers reject a writable+executable EL0
descriptor, and debug builds audit every EL0 descriptor in a finished
task table at spawn.  This guarantee covers EL0 tasks only — the kernel
identity map that runs EL1 guests and the kernel itself remains
executable, as noted under [Current limitations](#current-limitations).

## Current limitations

- **CI does not cover every demo recipe.** The workflow boots the
  `phase11`, `sbsa`, and `sbsa-rtos` images and checks real console
  markers, but the display/UI recipes have no CI coverage yet —
  QEMU's virtio-gpu/tablet path is harder to assert on than a serial
  marker. Syscall coverage is also regenerated by hand rather than
  diffed in CI.
- **The hypervisor backend has no hardware isolation.** Tenants
  (`zephyr-stub`, `rtos-guest`) share the kernel's EL1 address space and
  page tables; there is no EL2 stage-2 translation. A real Gunyah
  backend needs stage-2 page tables and a genuine EL2 world before its
  isolation story is meaningful.
- **`rtos-guest` is freshly stabilized.** A guest
  panic-inside-panic-handler crash was fixed recently, but the
  co-tenant scheduler has not had extensive soak time.
- **Error handling is inconsistent in places.** Around 70 `.unwrap()`
  and 36 `.expect()` calls remain across the kernel and servers, mostly
  on boot-time paths where failure is arguably fatal, but they have not
  been systematically audited.
- **Display demos are single-core.** SMP is exercised by the
  socket-stack builds, but the display/UI recipes still run single-core.
- **VirtIO transports mix legacy and modern.** The kernel↔guest channel
  and the virtio-gpu/virtio-tablet devices are legacy (pre-1.0,
  single-queue); `net` and `fs` use modern VirtIO 1.0 over PCI. New
  device work standardizes on modern VirtIO 1.0. The legacy display
  path is a migration candidate, and real hardware has no virtio-gpu at
  all.
- **MSI-X/ITS and NVMe are out of scope.** PCIe uses INTx polling and
  storage uses virtio-blk with a FAT16 server.
- **The display stack targets an emulated GPU.** `servers/display`
  speaks virtio-gpu; Dragon Q6A and RUBIK Pi 3 carry a real Adreno GPU
  behind Qualcomm's MDSS/DPU controller. Hardware bring-up will need a
  native display-controller driver (or DRM/KMS if the project takes the
  Linux/KVM co-tenancy route).
- **The CAN link is loopback-only, with two ABI caveats.** The server,
  codec, and IPC ABI are complete and boot-tested, but the GENI UART
  backend and STM32 firmware are still required to reach a physical CAN
  bus. `M_CAN_SUBSCRIBE` also shares failure reason `0` between an
  invalid channel and a full filter table, and channel handles wrap after
  `2^32 - 1` opens. See
  [CAN_PROTOCOL.md §9](docs/CAN_PROTOCOL.md#9-known-limitations) and
  [ARDUINO_VENTUNO_Q.md](docs/hardware/ARDUINO_VENTUNO_Q.md).

## License

MIT.