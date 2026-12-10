# Tanix on Dragon Q6A (QCS6490)

The Radxa Dragon Q6A is Tanix's first real-hardware target. It uses the
Qualcomm QCS6490 SoC (8-core Kryo 670: Cortex-A78 + Cortex-A55, Adreno
643 GPU, GICv3), the same SoC family as the RUBIK Pi 3. This document is
the board-specific bring-up guide; the shared CAN companion plan lives in
[ARDUINO_VENTUNO_Q.md](ARDUINO_VENTUNO_Q.md).

> **Status.** Tanix has a `qcs6490` machine target, a GENI SE UART driver,
> a Gunyah hypervisor probe, and an EFI build recipe. QEMU CI exercises
> the shared kernel and server stack; on-board boot is still being
> validated, so treat the hardware steps below as the bring-up plan
> rather than a finished installation guide.

## Why this board first

- The stock firmware uses a standard UEFI/EDK2 + systemd-boot ESP layout,
  which matches Tanix's existing EFI/ACPI path instead of requiring a
  from-scratch boot chain.
- Gunyah is already active in the default boot flow, so the board is the
  natural place to answer whether Tanix should run bare-metal or as a
  Gunyah guest.
- Recovery through Qualcomm EDL mode is documented and vendor-supported,
  so experiments are recoverable.

## What the stock firmware does

Desk research (not yet verified on current board firmware) reports this
boot chain:

```
PBL (ROM) → XBL → TZ/HYP → UEFI/EDK2 → systemd-boot → OS
```

A community serial log shows stock Linux being launched as an EL1 App
under Gunyah by default:

```
enable-kvm is not set in DTB, booting with EL1 App
...
Gunyah based bootup
Exit EBS        [31655] UEFI End
```

The same log shows a systemd-boot ESP layout
(`EFI/BOOT/BOOTAA64.EFI` → `EFI/systemd/systemd-bootaa64.efi`,
`/loader/loader.conf`, `/loader/entries/*.conf`) and a console on
Qualcomm's `ttyMSM0` UART (`115200n8`), not a PL011.

Every item above is a hypothesis to confirm on the actual board and
firmware revision. In particular, determine what `enable-kvm` in the DTB
changes: it may select between Gunyah and a direct EL2/KVM launch.

## Build the EFI image

```sh
# Kernel ELF for QCS6490 (GENI UART, GICv3, Gunyah probe)
just kernel-qcs6490

# PE/COFF EFI application + a 16 MiB FAT16 ESP image
just kernel-qcs6490-efi
```

Outputs:

- `target/tanix-qcs6490.efi` — EFI application
- `target/tanix-qcs6490-esp.img` — FAT16 image containing
  `\EFI\BOOT\BOOTAA64.EFI` and `startup.nsh`

## UART console

Connect a 3.3 V USB-serial adapter to the board's UART debug header:

| Pin | Signal |
|-----|--------|
| 1   | GND |
| 2   | TX (board → host) |
| 3   | RX (host → board) |

Baud rate: **115200 n8 1**. Open the console before powering on:

```sh
# macOS
screen /dev/tty.usbserial-* 115200

# Linux
minicom -D /dev/ttyUSB0 -b 115200
```

## Boot options

### Option A — dedicated SD card (recommended first)

This leaves the on-board UFS and stock OS untouched.

```sh
# macOS: replace diskN with the SD card device (diskutil list)
diskutil eraseDisk FAT32 TANIXESP GPT /dev/diskN

# Linux: create one GPT partition of type EF00, then
mkfs.fat -F32 /dev/sdX1
```

Copy the EFI application to the fallback path:

```sh
# macOS (ESP normally mounts at /Volumes/TANIXESP)
mkdir -p /Volumes/TANIXESP/EFI/BOOT
cp target/tanix-qcs6490.efi /Volumes/TANIXESP/EFI/BOOT/BOOTAA64.EFI

# Linux
mount /dev/sdX1 /mnt
mkdir -p /mnt/EFI/BOOT
cp target/tanix-qcs6490.efi /mnt/EFI/BOOT/BOOTAA64.EFI
umount /mnt
```

Select the SD card from the firmware boot menu (often Volume Down at
power-on, or a systemd-boot device menu).

### Option B — additional systemd-boot entry (non-destructive)

Copy the EFI application and loader entry onto the board's ESP without
touching the vendor OS:

```sh
mkdir -p /boot/efi/EFI/tanix
cp target/tanix-qcs6490.efi /boot/efi/EFI/tanix/tanix.efi
cp scripts/loader-entries/tanix.conf /boot/efi/loader/entries/tanix.conf
```

`scripts/loader-entries/tanix.conf` uses the `efi` key (Tanix is the EFI
application, not a Linux kernel; no `initrd`/`devicetree` lines):

```ini
title   Tanix (QCS6490)
efi     /EFI/tanix/tanix.efi
```

Set `timeout 5` in `/loader/loader.conf` if the boot menu is hidden, then
select the Tanix entry. Remove the entry to return to the stock OS.

### Option C — modify the on-board ESP

Only after the EDL recovery dry run below. Apply the same files as
Option B to the on-board UFS ESP.

## What success looks like

The first goal is any output from Tanix's own code on the UART, for
example:

```
[INFO ] phase 23: QCS6490 kernel alive (GENI UART=0xa90000, GICv3 GICD=0x17a00000)
[INFO ] phase 23: entered Rust at EL1
[INFO ] phase 23: Gunyah hypervisor detected — running as EL1 App
```

If `GENI SE` init fails (SE not powered, wrong base address, or wrong pin
mux), output may stop at the earlier generic banner. That is still
evidence the EFI stub ran and BSS was zeroed.

### Failure triage

| Symptom | Likely cause | Next step |
|---------|--------------|-----------|
| No UART output at all | GENI SE not accessible at `0x00A9_0000` | Compare `UART_BASE`/clock/pin mux with the board DTS |
| Boot loops to stock OS | EFI image rejected or entry not selected | Check EDK2 secure-boot log lines and the ESP path |
| Exception/abort immediately | Wrong exception level or MMU transition | Read the EL report; verify the EFI handoff path |
| Gunyah not detected | Firmware launched with `enable-kvm=1` or another mode | Record the mode; it decides the Gunyah-vs-KVM path |
| No display output | Expected at this stage | Console bring-up comes before GPU/display work |

## EDL recovery

Exercise recovery before modifying the on-board ESP:

```sh
# Enter EDL: hold the EDL button while applying power (or as documented
# for the board revision), then confirm enumeration:
lsusb | grep "05c6:9008"   # Qualcomm HS-USB QDLoader 9008

# Read-only probe; confirms the tool chain without flashing
edl-ng --help
edl-ng getgpt
```

Keep the `edl-ng` tool and a current SPI boot-firmware snapshot on the
host before the first custom-image experiment.

## Week-one bring-up checklist

### Prerequisites

- [ ] Board, USB-C-to-USB-A cable for EDL, and a 3.3 V USB-serial
      adapter for the debug header.
- [ ] Read Radxa's Getting Started, Low-level Development (BIOS/EDL/SPI
      firmware), and the board schematic.
- [ ] Download `edl-ng` and the latest SPI boot-firmware snapshot.
- [ ] Fetch the upstream `qcs6490-radxa-dragon-q6a.dts` and
      `qcs6490.dtsi` for real GIC/UART/PCIe addresses.
- [ ] Have a spare SD card or USB drive ready.

### Day 1 — passive observation

Boot the board exactly as shipped and capture the full cold-boot UART
log. Confirm or refute:

- Does `Gunyah based bootup` appear?
- What does `enable-kvm is not set in DTB` mean? Decompile the shipped
  DTB (`dtc -I dtb -O dts`) and find the property and its siblings.
- Does the ESP match the systemd-boot layout described above?

### Day 2 — recovery dry run

Enter EDL, confirm `05c6:9008`, run `edl-ng --version` and a read-only
GPT dump. Do not skip this safety net.

### Day 3 — first Tanix EFI boot

Build the EFI image, put it on a spare SD card or add a second
systemd-boot entry, and boot it. Success is any Tanix UART output.

### Day 4 — triage

- If the EFI stub never runs, distinguish signature/secure-boot rejection
  from an image-format problem in `elf2efi.py`.
- If it runs, record whether the `Gunyah based bootup` line precedes
  Tanix output. That determines whether Tanix is a Gunyah EL1 App or
  landed at EL1/EL2 outside Gunyah.

### Day 5 — decision document

Answer, with UART evidence:

1. Does the EFI path boot Tanix at all, and if not, where exactly does it
   fail?
2. Is stock firmware definitely running production code under Gunyah?
3. Is there a visible mechanism to launch a second VM under the same
   Gunyah instance, or does that require modifying a signed Resource
   Manager VM?
4. Should the next step be bare-metal hardening, a Gunyah-guest spike, or
   both?

Exit criterion: a one-page decision document confident enough to commit
engineering time to the next step. A working demo is not required; a
precise failure point and next action is a valid outcome.

## Following work

Once the board boots:

1. Validate GICv3 redistributor stride and CPU affinity mapping for the
   8-core A78/A55 topology.
2. Use the virtual timer (PPI 27) where Gunyah EL1-App semantics require
   it.
3. Add a QCS6490 linker layout matched to the firmware's load address.
4. Add EL2 stage-2 translation before claiming real Gunyah isolation.
5. Bring up the display path around the Adreno/MDSS controller rather
   than virtio-gpu.
6. Wire the CAN server to the Arduino VENTUNO Q companion — see
   [ARDUINO_VENTUNO_Q.md](ARDUINO_VENTUNO_Q.md).

The RUBIK Pi 3 uses the same SoC; see
[RUBIK_PI_3.md](RUBIK_PI_3.md) for the transferable findings and the
board-specific checks that remain.
