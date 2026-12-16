# Arduino VENTUNO Q — CAN-FD companion

The Arduino VENTUNO Q is the CAN-FD co-processor for Tanix. A QCS6490
board (Dragon Q6A or RUBIK Pi 3) connects to the VENTUNO Q's STM32 over
UART; the STM32 owns the CAN-FD transceiver and speaks the SLCAN-binary
wire format. Tanix's `can` server owns the UART side and exposes the
`M_CAN_*` IPC protocol to the rest of the system.

The wire format and IPC ABI are specified in
[CAN_PROTOCOL.md](../CAN_PROTOCOL.md). This document covers the physical
link, firmware contract, and bring-up sequence.

> **Status.** The Tanix side is implemented and boot-tested against a
> loopback backend: the real codec, filtering, batching, continuations,
> status/error notifications, and Tx-done semantics all run, but frames
> never reach a physical bus. The STM32 firmware is not part of this
> repository. Real CAN-FD requires the UART backend and VENTUNO Q
> firmware described below. See
> [CAN_PROTOCOL.md §9](../CAN_PROTOCOL.md#9-known-limitations) for the
> full list of current limitations.

## Topology

```
QCS6490 (Dragon Q6A / RUBIK Pi 3)
  └─ GENI SE UART ──── 3–5 Mbit/s ──── STM32 on Arduino VENTUNO Q
                                          └─ CAN-FD transceiver
                                              └─ CAN bus
```

No other Tanix component touches the UART or CAN controller directly.
Clients open a channel through `servers/can` and use the `M_CAN_*` ABI.

## UART link

| Parameter | Target |
|-----------|--------|
| Baud | 3 Mbit/s (raise to 5 Mbit/s if sustained throughput requires it) |
| Framing | 8N1, no hardware flow control by default |
| Flow control | Prefer RTS/CTS if the header exposes it |
| Protocol | SLCAN-binary (not ASCII SLCAN) |
| Maximum frame | 74 bytes on the wire |

If the link is two-wire, the STM32 firmware must buffer at least one
maximum CAN-FD burst (64 bytes × 16 frames ≈ 1 KiB) to absorb host
scheduling delays. The decoder resynchronises on `SOF + legal length +
valid CRC`, so a dropped byte does not poison later frames, but sustained
overruns lose frames and increment the overrun counter.

The exact GENI SE instance and pin mux are board-specific. Record them
here once verified:

- Dragon Q6A: _TODO — UART instance, pins, flow control_
- RUBIK Pi 3: _TODO — UART instance, pins, flow control_

## STM32 firmware contract

The firmware must implement the device side of
[CAN_PROTOCOL.md §2](../CAN_PROTOCOL.md#2-slcan-binary-wire-format):

1. Parse host→device DATA, REMOTE, CONFIG, and RESET frames.
2. Transmit DATA/REMOTE frames on the CAN-FD controller; honour BRS and
   the DLC-to-byte mapping.
3. Return an ACK for every Tx attempt, with `seq`, echoed CAN ID, and
   `result` (`0` OK, `1` arbitration lost, `2` bus-off abort).
4. Emit ERROR frames on bus errors and STATUS frames on state changes and
   as a heartbeat.
5. Reject malformed frames without crashing or losing framing.
6. Reset the CAN controller on RESET and require a fresh CONFIG.

Recommended implementation notes:

- Use a DMA RX ring and a small TX queue rather than byte-at-a-time
  polling.
- Keep the ACK path non-blocking; the QCS6490 server permits one
  in-flight transmission per channel and uses the ACK to raise the
  client's Tx-done notification.
- Preserve `seq` exactly; it is only 8 bits and wraps.
- Report error counters and bus state consistently so Tanix's status
  counters and bus-off handling stay meaningful.

## Bring-up sequence

1. **Electrical check.** Confirm 3.3 V logic levels, common ground, and
   the UART crossover (host TX → STM32 RX, STM32 TX → host RX).
2. **Raw UART echo.** Flash a minimal firmware that echoes bytes; verify
   with the QCS6490 UART driver before involving CAN.
3. **Codec validation.** Send a CONFIG frame and a classic DATA frame;
   confirm the STM32 returns a STATUS frame and an ACK that decode
   cleanly with `servers/can/src/slcan.rs`.
4. **CAN loopback.** Put the transceiver in internal loopback and verify
   a transmitted frame is received back with the same ID/DLC/payload.
5. **Bus test.** Connect a second CAN node and exchange standard and
   extended frames, then CAN-FD frames at the configured data bitrate.
6. **Error injection.** Disconnect the bus or force arbitration loss and
   confirm ERROR/STATUS frames update Tanix's counters and notify
   `ERROR_NOTIFY` channels.
7. **Replace `LoopbackBackend`.** Add the GENI SE RX/TX path in
   `servers/can`, feed received bytes into `slcan::Decoder`, and write
   encoded frames to the UART. The IPC ABI and codec do not change.

Until step 7 lands, the server logs `can: up (SLCAN-binary loopback)` and
the boot demo proves the client ABI, filtering, continuation, and
Tx-done paths without hardware.

## Open questions

- **Firmware availability.** Does the VENTUNO Q ship with SLCAN-binary,
  ASCII SLCAN, or a vendor CAN-over-UART protocol? Adopting an existing
  protocol may be preferable to reflashing the STM32.
- **Timestamps.** Should `M_CAN_RECV` carry a hardware receive timestamp
  for sensor fusion? That is an ABI change; reserved bits are available.
- **ISO-TP / UDS.** Multi-frame diagnostic reassembly is deliberately
  left to a separate `uds` server. `servers/can` delivers raw frames.
- **Termination and protection.** Verify the transceiver's bus
  termination, common-mode range, and ESD protection for the target
  vehicle/demo network.

## References

- [CAN_PROTOCOL.md](../CAN_PROTOCOL.md) — wire format and `M_CAN_*` ABI.
- [DRAGON_Q6A.md](DRAGON_Q6A.md) — QCS6490 host bring-up.
- [RUBIK_PI_3.md](RUBIK_PI_3.md) — alternate QCS6490 host.
