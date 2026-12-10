# Tanix on RUBIK Pi 3 (QCS6490)

The RUBIK Pi 3 is Tanix's second QCS6490 board. It shares the SoC,
GICv3, timer, GENI UART IP, and Adreno GPU family with the
[Dragon Q6A](DRAGON_Q6A.md), so most Dragon Q6A bring-up findings should
transfer. Board wiring, firmware, boot-media selection, and the exposed
Arduino header must still be verified independently.

> **Status.** Deferred until the Dragon Q6A bring-up establishes the
> QCS6490 boot story. The shared `qcs6490` kernel target is expected to
> boot here with board-specific UART/pin-mux and possibly firmware-table
> changes; nothing in this document is hardware-verified yet.

## Shared with Dragon Q6A

- QCS6490 SoC: 8-core CPU topology, GICv3, Qualcomm GENI SE UART.
- The `qcs6490` machine target and `just kernel-qcs6490-efi` build.
- The EFI/ACPI handoff, Gunyah probe, and secure-world assumptions.
- The CAN-FD companion architecture: QCS6490 UART → Arduino VENTUNO Q
  STM32 → CAN bus, implemented by `servers/can` and specified in
  [../CAN_PROTOCOL.md](../CAN_PROTOCOL.md).

## Board-specific checks

1. **UART debug header.** Confirm the physical header, pin order, voltage,
   and baud. Do not assume the Dragon Q6A pinout.
2. **UART instance and pin mux.** Verify which GENI SE instance is wired
   to the debug header and, separately, which one reaches the Arduino
   header. Update the machine table if they differ from Dragon Q6A.
3. **Firmware and boot chain.** Capture a cold-boot log. Confirm whether
   the board ships UEFI/EDK2 and whether stock Linux runs under Gunyah,
   under KVM, or bare-metal.
4. **ESP layout.** Check the bootloader and ESP layout before assuming a
   systemd-boot entry will be honoured.
5. **Recovery path.** Identify the board's EDL/SPI recovery procedure and
   exercise it before changing the on-board ESP.
6. **Memory map.** Compare the DRAM window and firmware-reserved regions
   with the Dragon Q6A linker layout.

## Bring-up outline

Use [DRAGON_Q6A.md](DRAGON_Q6A.md) as the detailed procedure, replacing
board-specific values:

1. Capture the stock boot log and confirm the firmware mode.
2. Exercise recovery.
3. Build `just kernel-qcs6490-efi`.
4. Boot from a spare SD card or an additional boot entry.
5. Expect the same Tanix console markers, adjusted for the board's UART.
6. Record differences in GIC redistributor layout, timer behaviour, and
   firmware tables.

Only after the Dragon Q6A decision document exists should this board get
its own week-long spike. If the Dragon Q6A result is "Gunyah EL1 App
only", the same constraint likely applies here; if it is "bare-metal EFI
entry works", RUBIK Pi 3 should be a short port.

## CAN-FD

The QCS6490 has no native CAN-FD controller exposed for this project.
The plan is an Arduino VENTUNO Q companion over UART, identical to the
Dragon Q6A path. Confirm the RUBIK Pi 3 header exposes a suitable UART
(and optionally RTS/CTS) and update
[../CAN_PROTOCOL.md](../CAN_PROTOCOL.md) with the discovered instance and
pin mux. See [ARDUINO_VENTUNO_Q.md](ARDUINO_VENTUNO_Q.md).
