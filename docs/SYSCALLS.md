# Syscall coverage

This matrix lists every syscall in `kernel/src/ipc/syscall.rs`, its
`tanix-libsys::sys` wrapper, and which server crates exercise it in the
current tree. Generate the raw caller list by grepping for
`sys::<fn>(` call sites outside `libtanix-sys` itself:

```sh
for fn in send receive spawn who exit_task exit alloc_frames free_frames \
    log wait_irq yield_cpu share_frames unshare_frames sleep exec \
    map_device irq_pending cache_sync sec_storage_put sec_storage_get \
    keybox_gen keybox_seal keybox_unseal attest map_demand map_cow map_cap; do
  callers=$(grep -rl "sys::${fn}(" servers --include=*.rs \
      | grep -v libtanix-sys/src/sys.rs \
      | sed -E 's#servers/([^/]+)/.*#\1#' | sort -u | tr '\n' ',')
  echo "${fn}: ${callers%,}"
done
```

## Coverage table

| # | Syscall | Exercised by | Notes |
|---|---------|---------------|-------|
| 0 | `SYS_SEND` | `can`, `can-demo`, `dev`, `display`, `fs`, `init`, `libtanix-ui`, `mem`, `ping`, `pm`, `pong`, `ramfs`, `shell`, `wm`, `worker` | core IPC primitive, universally used |
| 1 | `SYS_RECEIVE` | `can`, `can-demo`, `clock`, `counter`, `dev`, `display`, `fs`, `init`, `libtanix-ui`, `mem`, `net`, `ping`, `pm`, `pong`, `ramfs`, `shell`, `ui-demo`, `wm`, `worker` | core IPC primitive |
| 2 | `SYS_SPAWN` | `init`, `pm` | requires `AUTH_SPAWN`; child authority is a subset of the caller's |
| 3 | `SYS_WHO` | `can-demo`, `libtanix-ui`, `ping`, `shell`, `wm`, `worker` | name lookup |
| 4 | `SYS_EXIT_TASK` | `pm` | requires `AUTH_KILL` or parenthood; self-exit always allowed |
| 5 | `SYS_EXIT` | `can-demo`, `init`, `worker` | |
| 6 | `SYS_ALLOC_FRAMES` | `display`, `init`, `libtanix-drv`, `libtanix-sys`, `libtanix-ui`, `mem` | allocation owned by the calling task |
| 7 | `SYS_FREE_FRAMES` | `libtanix-ui`, `mem` | owner-only; narrower than `ALLOC_FRAMES` — see gaps below |
| 8 | `SYS_LOG` | 23 server crates | everything with a heartbeat log line |
| 9 | `SYS_WAIT_IRQ` | `display`, `libtanix-drv` | line is capability-granted and claimed per task; `net` polls `IRQ_PENDING`; `fs` uses a synchronous blk loop — see gaps below |
| 10 | `SYS_YIELD` | `can-demo`, `hog`, `libtanix-ui`, `ping`, `shell` | |
| 11 | `SYS_SHARE_FRAMES` | `libtanix-ui` | owner-only; live target task |
| 12 | `SYS_UNSHARE_FRAMES` | `libtanix-ui` | owner-only; live target task |
| 13 | `SYS_SLEEP` | `clock`, `net`, `sec`, `shell` | |
| 14 | `SYS_EXEC` | `shell` | sole consumer; requires `EXEC` authority |
| 15 | `SYS_MAP_DEVICE` | `libtanix-drv` | shared driver library, used by `net`/`fs` transitively |
| 16 | `SYS_IRQ_PENDING` | `net` | capability-granted, single-owner line; see gaps — the `fs` virtio-blk path doesn't poll this |
| 17 | `SYS_CACHE_SYNC` | `display`, `libtanix-drv` | shared driver library |
| 18 | `SYS_SEC_STORAGE_PUT` | `sec` | sbsa-ref only; demo server exclusive |
| 19 | `SYS_SEC_STORAGE_GET` | `sec` | sbsa-ref only |
| 20 | `SYS_KEYBOX_GEN` | `sec` | sbsa-ref only |
| 21 | `SYS_KEYBOX_SEAL` | `sec` | sbsa-ref only |
| 22 | `SYS_KEYBOX_UNSEAL` | `sec` | sbsa-ref only |
| 23 | `SYS_ATTEST` | `sec` | sbsa-ref only |
| 24 | `SYS_MAP_DEMAND` | `init` | see gaps below |
| 25 | `SYS_MAP_COW` | `init` | owner-only; see gaps below |
| 26 | `SYS_MAP_CAP` | `dev` | sole consumer |

**All 27 syscalls have at least one in-tree caller.**
`SYS_ALLOC_FRAMES` and
`SYS_FREE_FRAMES` are both exercised, and the caller imbalance is
architectural (most servers allocate once at startup and never free)
rather than a gap.

## User-pointer validation

Every buffer argument crossing the EL0→EL1 boundary is checked against
the caller's page tables before it is dereferenced (`kernel/src/mem/user.rs`):

- the address and `address + len` must stay inside the 48-bit TTBR0 range;
- every page needs a valid, access-flagged final descriptor;
- reads require EL0 access; writes require an EL0 read/write descriptor
  (COW/read-only pages are rejected, so the kernel cannot write a shared
  frame behind the fault handler's back);
- Device-nGnRnE mappings are rejected — MMIO has read/write side effects;
- copies go through the translated physical address under `SCHED_LOCK`,
  and a complete range is validated before the first byte is written.

`send`, `receive`, `spawn`, `exec`, `log`, `attest`, and the secure-store /
keybox syscalls return `-14` (`EFAULT`) for a bad pointer.  `who` keeps its
`-1` lookup-failure convention, and an over-long task name or log string
returns `-5` / truncates.  Secure-service buffers are staged in kernel
memory before the SMC, so the EL3 monitor never receives a user VA (which
would be wrong for non-identity demand-paged mappings).

## Task and frame authority

Task-control and frame syscalls are capability-checked in the kernel
(`kernel/src/server.rs`, `kernel/src/mem/frame.rs`):

- Every task carries an immutable `authority` mask fixed at spawn. `init`
  and `pm` receive `SPAWN | EXEC | KILL`; `shell` receives `EXEC`; every
  other image starts at 0.
- `spawn` requires `SPAWN`, and the new image's boot authority must be a
  subset of the caller's. The child's parent is the caller. A live task
  with the same name is rejected with `-17` (`EEXIST`) because every
  image links at one fixed address and a duplicate would share (and
  zero) the first instance's code and data.
- `exec` requires `EXEC` plus the same subset rule. It may retire a live
  instance only when the caller holds `KILL` or is that task's parent.
  Images granted MMIO windows additionally require `SPAWN`, so an
  app-level exec cannot mint a replacement device server and inherit its
  mappings by name.
- `exit_task` allows self-exit; killing anything else needs `KILL` or
  parenthood. Kernel and idle contexts are never valid targets.
- `wait_irq` / `irq_pending` are capability-scoped. SGIs and PPIs are
  kernel-only; each image may only use the SPI windows granted to it
  (`net`/`fs`: the four PCI INTx lines; `display`: the virtio-mmio
  transports). The first permitted task to use a line owns it for its
  lifetime; any other task gets `-13` (`EACCES`). Claims are dropped when
  the owner dies, so a respawned device server can take its line back,
  and a task killed inside the wait loop does not consume the pending
  interrupt.
- A task killed while another core may still have its page table loaded
  is not reclaimed immediately: it becomes an unreachable zombie and the
  last CPU to switch away from it frees its page tables. `spawn`/`exec`
  of a fixed image whose previous instance is still mapped on another
  CPU return `-16` (`EBUSY`) rather than zeroing the code/data/stack
  region underneath a running context; callers retry once it has
  switched out. A killed task therefore never frees memory that another
  core is still executing on.
- `alloc_frames` records the calling task as owner of the exact
  contiguous run (up to 16 MiB / 4096 pages, at most 128 live grants).
  `free_frames`, `share_frames`, `unshare_frames` and `map_cow` accept
  only that run and owner (`-13` otherwise); double-free and foreign
  release are rejected. Share/unshare/COW targets must be live tasks.
- Grant records are dropped when the owning task dies, but the frames are
  not recycled while a peer could still map them (there is no revoke/unmap
  path yet); those frames leak until reboot rather than risk a
  use-after-free.
- `pm` performs privileged task-control syscalls on behalf of clients, so
  it applies its own policy on top of the kernel checks: only the root
  server (`init`) may request a spawn, and an exit request is honoured
  only from the target itself or its recorded parent. This prevents any
  server with a send capability from using `pm` as an unauthenticated
  spawn/kill proxy.

## Known coverage gaps (candidates for future work, not bugs)

- **`SYS_WAIT_IRQ`** is used by `display` and `libtanix-drv`. The `net`
  server uses non-blocking `SYS_IRQ_PENDING` instead, and the `fs`
  server's virtio-blk path completes synchronously without driving
  interrupts. Moving `fs` to `SYS_WAIT_IRQ` on the blk completion IRQ
  would be useful on real storage hardware, where polling a controller
  is far more expensive than polling QEMU's virtio-blk.
- **`SYS_MAP_DEMAND` / `SYS_MAP_COW`** are only driven by `init`'s
  demand-paging/COW self-test, not by a steady-state server that would
  benefit from lazy memory (for example `shell` growing a process image
  or `wm` compositing buffers). Revisit when real-hardware memory
  pressure makes eager allocation costly.
- **`SYS_SHARE_FRAMES` / `SYS_UNSHARE_FRAMES`** are only exercised by
  `libtanix-ui` (the display server's framebuffer grant to app
  processes). No non-UI server shares memory today, so this path is
  narrower than the syscall design suggests.
- **The secure-service syscalls (18–23)** are intentionally exclusive to
  the `sec` demo server and only meaningful on `sbsa-ref`; on `virt`
  they return `-1` because no EL3 monitor exists.
- **Shared PCI INTx lines** have a single owning task today (`net` and
  `fs` are both granted the four INTx lines, but each line admits one
  claim).  Only one virtio-pci device is attached in the current
  boot/test setups, so this has not bitten; if two devices swizzle onto
  the same physical line, the claim table needs shared-owner support.
  MSI/MSI-X would remove the sharing question entirely and is the
  natural follow-up for real hardware.

## Where this is checked

`ci.yml`'s `lint` job runs `just fmt-check`, `just check`, `just
lint-all` (clippy across the workspace, every package in isolation, and
the kernel's feature matrix), and `just test` on every
push/PR, which catches unused-import, dead-code, and formatting drift
in this table's caller list. Run
`just syscall-coverage` to regenerate the raw caller list when adding a
syscall or a new caller; it is not yet wired into CI as an automated
diff against this file.
