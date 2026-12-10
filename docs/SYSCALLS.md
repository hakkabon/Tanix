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
| 2 | `SYS_SPAWN` | `init`, `pm` | root server + process manager only, as designed |
| 3 | `SYS_WHO` | `can-demo`, `libtanix-ui`, `ping`, `shell`, `wm`, `worker` | name lookup |
| 4 | `SYS_EXIT_TASK` | `pm` | process manager only |
| 5 | `SYS_EXIT` | `can-demo`, `init`, `worker` | |
| 6 | `SYS_ALLOC_FRAMES` | `display`, `init`, `libtanix-drv`, `libtanix-sys`, `libtanix-ui`, `mem` | |
| 7 | `SYS_FREE_FRAMES` | `libtanix-ui`, `mem` | narrower than `ALLOC_FRAMES` — see gaps below |
| 8 | `SYS_LOG` | 23 server crates | everything with a heartbeat log line |
| 9 | `SYS_WAIT_IRQ` | `display`, `libtanix-drv` | `net` polls `IRQ_PENDING`; `fs` uses a synchronous blk loop — see gaps below |
| 10 | `SYS_YIELD` | `can-demo`, `hog`, `libtanix-ui`, `ping`, `shell` | |
| 11 | `SYS_SHARE_FRAMES` | `libtanix-ui` | |
| 12 | `SYS_UNSHARE_FRAMES` | `libtanix-ui` | |
| 13 | `SYS_SLEEP` | `clock`, `net`, `sec`, `shell` | |
| 14 | `SYS_EXEC` | `shell` | sole consumer, by design (interactive exec) |
| 15 | `SYS_MAP_DEVICE` | `libtanix-drv` | shared driver library, used by `net`/`fs` transitively |
| 16 | `SYS_IRQ_PENDING` | `net` | see gaps — the `fs` virtio-blk path doesn't poll this |
| 17 | `SYS_CACHE_SYNC` | `display`, `libtanix-drv` | shared driver library |
| 18 | `SYS_SEC_STORAGE_PUT` | `sec` | sbsa-ref only; demo server exclusive |
| 19 | `SYS_SEC_STORAGE_GET` | `sec` | sbsa-ref only |
| 20 | `SYS_KEYBOX_GEN` | `sec` | sbsa-ref only |
| 21 | `SYS_KEYBOX_SEAL` | `sec` | sbsa-ref only |
| 22 | `SYS_KEYBOX_UNSEAL` | `sec` | sbsa-ref only |
| 23 | `SYS_ATTEST` | `sec` | sbsa-ref only |
| 24 | `SYS_MAP_DEMAND` | `init` | see gaps below |
| 25 | `SYS_MAP_COW` | `init` | see gaps below |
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

## Where this is checked

`ci.yml`'s `lint` job runs `just check` and `just lint-all` (clippy
across the workspace) on every push/PR, which catches unused-import and
dead-code drift in this table's caller list. Run
`just syscall-coverage` to regenerate the raw caller list when adding a
syscall or a new caller; it is not yet wired into CI as an automated
diff against this file.
