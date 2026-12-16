# Tanix kernel build recipes
# Usage: just <recipe>   (requires https://github.com/casey/just)

TARGET      := "aarch64-unknown-none"
KERNEL_PKG  := "tanix-kernel"
STUB_PKG    := "tanix-zephyr-stub"
RTOS_PKG    := "tanix-rtos-guest"

# Default: build kernel (debug)
default: kernel

# ── Build ─────────────────────────────────────────────────────────────────────

# Build the Zephyr-stub guest binary (must be done before kernel-embed)
zephyr-stub:
    cargo build --locked --package {{STUB_PKG}} --target {{TARGET}}

# Build the Zephyr-stub in release mode
zephyr-stub-release:
    cargo build --locked --package {{STUB_PKG}} --target {{TARGET}} --release

# Build every userspace server binary embedded by an `embed-servers` kernel.
# The kernel's include_bytes! list covers all of them regardless of which
# milestone recipe is being used, so a clean tree must build them all before
# any `embed-servers` kernel target.  Guest images are built separately (they
# link at base 0 and are loaded into guest RAM at runtime).
servers:
    cargo build --locked --workspace --target {{TARGET}} \
        --exclude {{KERNEL_PKG}} --exclude {{STUB_PKG}} --exclude {{RTOS_PKG}}

# Build the Phase-5 display stack (display server + Iced-style UI lib + demo)
servers-ui: servers
    cargo build --locked --package tanix-libtanix-ui --package tanix-display \
        --package tanix-ui-demo --target {{TARGET}}

# Build the Phase-4 server binaries + the Phase-7 hog demo
servers-phase7: servers
    cargo build --locked --package tanix-hog --target {{TARGET}}

# Build the Phase-8 window stack (all server binaries up to and incl. hog)
servers-phase8: servers-ui servers-phase7
    cargo build --locked --package tanix-wm --package tanix-counter \
        --package tanix-clock --target {{TARGET}}

# Build the Phase-9 desktop stack (adds ramfs + shell to the Phase-8 set)
servers-phase9: servers-phase8
    cargo build --locked --package tanix-ramfs --package tanix-shell --target {{TARGET}}

# Build the Phase-10 network stack (driver library + net server)
servers-phase10: servers-phase9
    cargo build --locked --package tanix-libdrv --package tanix-net --target {{TARGET}}

# Build the Phase-17 secure-services demo server
servers-phase17: servers-phase10
    cargo build --locked --package tanix-sec --target {{TARGET}}

# Build the kernel with all Phase-8 window-stack servers embedded
kernel-phase8: servers-phase8
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel with all Phase-9 servers embedded
kernel-phase9: servers-phase9
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel with all Phase-10 servers embedded
kernel-phase10: servers-phase10
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel with the Phase-4 server binaries embedded
kernel-phase4: servers
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel with the Phase-4 servers + Phase-5 display stack embedded
kernel-phase5: servers-ui
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel with the Phase-5 display stack + Phase-7 scheduler embedded
kernel-phase7: servers-ui servers-phase7
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build the kernel (debug, stub embedded as fallback WFI loop)
kernel:
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}}

# Build the kernel with the real Zephyr-stub embedded
# Run `just zephyr-stub` first to produce the stub binary.
kernel-embed: zephyr-stub
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-zephyr-stub

# Build both in release mode with the stub embedded
release: zephyr-stub-release
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --release --features embed-zephyr-stub

# Build everything in the workspace
all:
    cargo build --locked --target {{TARGET}}

# ── Run ───────────────────────────────────────────────────────────────────────

# Build (debug, fallback stub) and run in QEMU
qemu: kernel
    ./scripts/qemu.sh

# Build with real stub embedded and run in QEMU — Phase 3 VirtIO demo
qemu-phase3: kernel-embed
    ./scripts/qemu.sh

# Build with real stub embedded and run in QEMU — Phase 2 ping-pong demo
qemu-phase2: kernel-embed
    ./scripts/qemu.sh

# Build with Phase-4 servers embedded and run in QEMU — server demo
qemu-phase4: kernel-phase4
    ./scripts/qemu.sh

# Build with the Phase-5 display stack embedded and run in QEMU — UI demo
# (virtio-gpu + virtio-tablet devices; a window shows the UI)
qemu-phase5: kernel-phase5
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device

# Build with the Phase-7 preemptive scheduler and run in QEMU — IRQ-driven
# GPU + tick preemption demo (the hog spins at the lowest priority while
# ticks fire; the display server's virtio-gpu runs interrupt-driven)
qemu-phase7: kernel-phase7
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device

# Build with the Phase-8 window stack and run in QEMU — composited desktop
# demo (window manager + ui-demo/counter/clock apps + hog, all preempted
# by the 1 kHz tick)
qemu-phase8: kernel-phase8
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device

# Build with the Phase-9 desktop stack and run in QEMU — shell demo
# (window manager + ramfs + shell + hog; apps are `exec`'d on demand from
# the shell's keyboard input)
qemu-phase9: kernel-phase9
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device \
        -device virtio-keyboard-device

# Build with the Phase-10 network server embedded and run in QEMU — the
# virtio-net-pci NIC (modern virtio over PCIe, INTx) drives an ARP/ICMP
# ping demo against slirp's 10.0.2.2 gateway
qemu-phase10: kernel-phase10
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device \
        -device virtio-keyboard-device \
        -device virtio-net-pci,netdev=n0,disable-legacy=on \
        -netdev user,id=n0

# Phase-9 keyboard demo: boots the desktop, injects virtio-keyboard events
# over the QEMU monitor and screendumps the shell answering commands
# (screenshots in /tmp/tanix-shell-*.ppm)
qemu-phase9-demo: kernel-phase9
    ./scripts/keyboard-demo.sh

# Phase-8 mouse demo: boots the desktop, injects virtio-tablet pointer
# events over the QEMU monitor and screendumps the cursor following the
# injected path (screenshot in /tmp/tanix-mouse.ppm)
qemu-phase8-mouse: kernel-phase8
    ./scripts/mouse-demo.sh

# Build (release) and run in QEMU
qemu-release: release
    PROFILE=release ./scripts/qemu.sh

# ── Debug ─────────────────────────────────────────────────────────────────────

# Build (debug) and launch QEMU + GDB
debug: kernel
    ./scripts/gdb.sh

# ── Quality ───────────────────────────────────────────────────────────────────

# Check formatting across the whole workspace (rustfmt, pinned toolchain)
fmt-check:
    cargo fmt --all -- --check

# Run clippy on the kernel across every feature set the build recipes use,
# with warnings as errors.  Separate invocations are required because
# `sbsa-ref` and `qcs6490` select different machine tables, and the embed
# features are only compiled when enabled.
lint:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features embed-servers -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features embed-zephyr-stub -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features sbsa-ref,embed-servers -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features sbsa-ref,embed-servers,embed-zephyr-stub,embed-rtos -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features qcs6490 -- -D warnings
    cargo clippy --locked --package {{KERNEL_PKG}} --target {{TARGET}} --features gunyah -- -D warnings

# Run clippy on the whole workspace, then on every package in isolation so
# feature unification between workspace members cannot hide warnings.  The
# kernel is skipped in the loop (`--all-features` mixes the mutually
# exclusive machine tables); `just lint` covers its feature matrix instead.
lint-all:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo clippy --locked --target {{TARGET}} -- -D warnings
    for pkg in $(cargo metadata --locked --no-deps --format-version 1 \
        | python3 -c 'import json, sys; print(*sorted(p["name"] for p in json.load(sys.stdin)["packages"]))'); do
        if [ "$pkg" = "{{KERNEL_PKG}}" ]; then
            continue
        fi
        cargo clippy --locked --package "$pkg" --target {{TARGET}} --all-features -- -D warnings
    done
    "{{just_executable()}}" lint

# Run host unit tests (pure no_std logic crates: CAN codec/state machine,
# FAT16 parser, scheduler policy/invariants).  These do not need QEMU or
# the kernel; the aarch64-only crates use inline asm and do not build for
# the host, so this is an explicit host-testable subset.  `--locked`
# makes a stale Cargo.lock a failure instead of a silent update.
test:
    cargo test --locked --package tanix-can-core --package tanix-libfs --package tanix-sched-core

# Type-check without producing artifacts
check:
    cargo check --locked --package {{KERNEL_PKG}} --target {{TARGET}}

# Every gate the CI lint job runs, in order (same commands, same flags).
ci: fmt-check check lint-all test

# ── Housekeeping ──────────────────────────────────────────────────────────────

# Remove build artefacts
clean:
    cargo clean

# Regenerate the syscall-coverage caller list for docs/SYSCALLS.md
syscall-coverage:
    #!/usr/bin/env bash
    set -euo pipefail
    for fn in send receive spawn who exit_task exit alloc_frames free_frames \
        log wait_irq yield_cpu share_frames unshare_frames sleep exec \
        map_device irq_pending cache_sync sec_storage_put sec_storage_get \
        keybox_gen keybox_seal keybox_unseal attest map_demand map_cow map_cap; do
      callers=$(grep -rl "sys::${fn}(" servers --include=*.rs \
          | grep -v libtanix-sys/src/sys.rs \
          | sed -E 's#servers/([^/]+)/.*#\1#' | sort -u | tr '\n' ',')
      echo "${fn}: ${callers%,}"
    done

# Build the Phase-11 socket layer (libtanix-net + net server)
servers-phase11: servers-phase10
    cargo build --locked --package tanix-libnet --package tanix-net --target {{TARGET}}

# Build the kernel with the Phase-11 socket stack embedded
kernel-phase11: servers-phase11
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features embed-servers

# Build with the Phase-11 socket stack embedded and run in QEMU — ARP/ping
# probes plus the wire paths: UDP hostfwd in on 5555, UDP markers out on
# 5557, TCP echo listener on 7777, outbound TCP markers to 7778
qemu-phase11: kernel-phase11
    ./scripts/qemu.sh -device virtio-gpu-device -device virtio-tablet-device \
        -device virtio-keyboard-device \
        -device virtio-net-pci,netdev=n0,disable-legacy=on \
        -netdev user,id=n0,hostfwd=udp::5555-:5555,hostfwd=udp::5557-:5557,hostfwd=tcp::7777-:7777,hostfwd=tcp::7778-:7778

# Phase-11 e2e: boots the socket-stack kernel, then drives each wire path
# from the host (UDP in/out, TCP echo, TCP out) and asserts the results
net-test: kernel-phase11
    ./scripts/net-test.sh

# Repeated -smp 4 boots: stress secondary bring-up and the scheduler race
# window (the 0d42e4f boot race was only reproducible with repetition).
# ITERATIONS=25 just smp-stress to run longer.
smp-stress: kernel-phase11
    ./scripts/smp-stress.sh

# ── sbsa-ref: EL3 monitor + TrustZone ─────────────────────────────────────────

# Build every server binary *for the sbsa-ref machine*: linked at the 1 TiB
# RAM window (TANIX_LINK_MACHINE=sbsa-ref selects the manifest's machine
# link shift), into a separate target dir (target-sbsa) so the virt binaries
# in target/ stay untouched.  The virtio transport guest (zephyr-stub) is
# built here too so the whole embedded image set comes from one directory.
# The shift walks the whole server map 32 MiB above the raw RAM window to
# clear the sbsa kernel image; kernel/build.rs generates the matching
# runtime SERVER_LINK_SHIFTS table from the same servers/manifest machine
# row.
servers-sbsa:
    TANIX_LINK_MACHINE=sbsa-ref CARGO_TARGET_DIR=target-sbsa cargo build --locked \
        --package tanix-zephyr-stub --package tanix-libsys \
        --package tanix-init --package tanix-pm --package tanix-mem \
        --package tanix-dev --package tanix-worker \
        --package tanix-libtanix-ui --package tanix-display \
        --package tanix-ui-demo --package tanix-hog --package tanix-wm \
        --package tanix-counter --package tanix-clock --package tanix-ramfs \
        --package tanix-shell --package tanix-libdrv --package tanix-net \
        --package tanix-ping --package tanix-pong --package tanix-sec \
        --package tanix-fs --package tanix-can --package tanix-can-demo \
        --target {{TARGET}}

# Build the kernel for sbsa-ref (feature sbsa-ref: EL3-reset boot, EL3
# monitor, secure payload, sbsa linker script) with the sbsa server
# binaries embedded.  Kernel lands in target-sbsa/ too.
kernel-sbsa: servers-sbsa
    CARGO_TARGET_DIR=target-sbsa TANIX_SERVER_TARGET_DIR=target-sbsa \
        cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features sbsa-ref,embed-servers

# Boot the sbsa-ref kernel in QEMU: EL3 → monitor → EL2 → EL1, TrustZone
# secure payload on the second serial (target-sbsa/sec.log), PSCI from the
# EL3 monitor, TCB-measurement + world-switch demos, then the
# machine-agnostic servers (init/pm/mem/dev/worker/net/hog/ping/pong).
qemu-sbsa: kernel-sbsa
    ./scripts/qemu-sbsa.sh

# ── Co-tenant RTOS guests ──────────────────────────────────────────────────────

# Build the RTOS guest binary (base-0 linked, loaded into allocated
# guest RAM like zephyr-stub — no machine link shift needed).
rtos-guest:
    cargo build --locked --package {{RTOS_PKG}} --target {{TARGET}}

# Build the RTOS guest into the sbsa target dir (for kernel-sbsa-rtos).
rtos-guest-sbsa:
    CARGO_TARGET_DIR=target-sbsa cargo build --locked --package {{RTOS_PKG}} --target {{TARGET}}

# sbsa kernel with the real Zephyr stub AND the co-tenant RTOS guest
# (demo) embedded.
kernel-sbsa-rtos: servers-sbsa rtos-guest-sbsa
    CARGO_TARGET_DIR=target-sbsa TANIX_SERVER_TARGET_DIR=target-sbsa \
        cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features sbsa-ref,embed-servers,embed-zephyr-stub,embed-rtos

# Boot the full Phase-21 demo on the sbsa-ref machine.
qemu-sbsa-rtos: kernel-sbsa-rtos
    ./scripts/qemu-sbsa.sh

# ── QCS6490 real-hardware target ──────────────────────────────────────────────

# Build the kernel for QCS6490 (Radxa Dragon Q6A / RUBIK Pi 3).
# Feature flags: qcs6490 (enables gunyah probe + GENI UART + QCS6490 machine
# table).  No embedded servers yet — this is a bare-metal boot probe.
# Produces: target/aarch64-unknown-none/debug/tanix-kernel
kernel-qcs6490:
    cargo build --locked --package {{KERNEL_PKG}} --target {{TARGET}} \
        --features qcs6490

# Build a QCS6490 kernel EFI application image ready for the Dragon Q6A ESP.
#   1. cargo build --locked  → tanix-kernel ELF
#   2. elf2efi.py   → tanix-qcs6490.efi  (PE/COFF AArch64 EFI application)
#   3. elf2efi.py   → tanix-qcs6490-esp.img  (FAT16 ESP image for dd or CP)
#
# The .efi file is the one you copy to the board's SD card ESP as either:
#   /EFI/BOOT/BOOTAA64.EFI  (fallback boot, replaces default)
#   /EFI/tanix/tanix.efi    (entry pointed to by /loader/entries/tanix.conf)
# See docs/hardware/DRAGON_Q6A.md for the full procedure.
kernel-qcs6490-efi: kernel-qcs6490
    python3 scripts/elf2efi.py \
        target/aarch64-unknown-none/debug/tanix-kernel \
        target/tanix-qcs6490.efi \
        target/tanix-qcs6490-esp.img
    @echo "EFI image: target/tanix-qcs6490.efi"
    @echo "ESP image: target/tanix-qcs6490-esp.img"

# Smoke-test the QCS6490 build in QEMU virt (no GENI UART on virt; this
# only checks that the kernel compiles and reaches kmain without crashing —
# UART output will be silent after the PL011 init because the QCS6490 table
# points uart_base at the GENI SE address 0x00A9_0000 which doesn't exist on
# virt).  Use for CI compile-check only; real bring-up requires the board.
#
# Tip: boot with -M virt and redirect serial to file, then check that
# `phase 23: QCS6490 kernel alive` does NOT appear (expected — no GENI SE
# on virt) but the kernel image did not panic (no exception vector entry).
qemu-qcs6490-smoketest: kernel-qcs6490
    ./scripts/qemu.sh
