# CAN-FD IPC Protocol and Wire-Format Specification — Phase 26

This document defines:
1. The **SLCAN-binary wire format** between the QCS6490 host and the
   Arduino Venturo Q's STM32 co-processor over the shared UART link.
2. The **Tanix IPC message protocol** (`M_CAN_*`) between the `can`
   server and its clients within Tanix.
3. The **subscription model** — how clients register interest in specific
   CAN frame IDs rather than receiving every bus frame.
4. The **error and bus-state model** — how bus-off, error-passive, and
   Tx-queue-full conditions are surfaced to clients.

---

## 1. Context and hardware topology

```
  ┌─────────────────────────────────────┐      UART      ┌──────────────────┐
  │  QCS6490 (Dragon Q6A / RUBIK Pi 3)  │◄──────────────►│  Arduino         │
  │                                     │  3–5 Mbit/s    │  Venturo Q       │
  │  ┌──────┐  IPC   ┌─────────────┐    │  hardware UART │  STM32 + CAN-FD  │
  │  │ app  │◄──────►│  can server │    │                │  transceiver     │
  │  └──────┘        │  (EL0)      │    │                │                  │
  │                  └─────────────┘    │                │  CAN-FD bus      │
  └─────────────────────────────────────┘                └──────────────────┘
```

The `can` server is the single owner of the UART peripheral.  It
speaks the SLCAN-binary wire format to the STM32 and exposes the
`M_CAN_*` IPC protocol to all other Tanix servers and apps.  Nothing
else in Tanix ever touches the CAN UART directly.

### Link parameters (preliminary — verify against Venturo Q schematic)

| Parameter | Value | Notes |
|-----------|-------|-------|
| UART baud | 3 Mbit/s | Sufficient for CAN-FD at 8 Mbit/s data phase; increase to 5 Mbit/s if sustained throughput requires it |
| Flow control | None (HW RTS/CTS preferred if pins available) | STM32 UART with DMA avoids overrun |
| Framing | SLCAN-binary (this spec) | Not ASCII SLCAN — avoids hex-encoding overhead |
| CAN nominal | Up to 1 Mbit/s | Standard arbitration phase |
| CAN-FD data | Up to 8 Mbit/s | BRS + ESI supported |
| Max payload | 64 bytes (CAN-FD) | Classic CAN: 8 bytes |

---

## 2. SLCAN-binary wire format (QCS6490 ↔ STM32)

### 2.1 Rationale: binary over ASCII SLCAN

ASCII SLCAN (the SocketCAN `slcan` driver format) encodes each byte as
two hex nibbles, doubling frame size and requiring per-nibble parsing.
At 8 Mbit/s CAN-FD data rates and bursts of many frames per millisecond
this matters.  The binary format defined here:

- Is compact: a maximum CAN-FD frame (64-byte payload) costs 72 bytes
  on the wire vs. ~142 in ASCII SLCAN.
- Is still trivially parseable: fixed magic byte + length prefix + CRC.
- Can be bridged to/from ASCII SLCAN on the STM32 side if needed for
  debugging with standard tools.

### 2.2 Frame structure

Every SLCAN-binary frame on the UART link has the form:

```
 Offset  Size  Field
 ──────  ────  ─────────────────────────────────────────────────────────
   0      1    SOF magic  = 0xAA  (start-of-frame, never appears in payload)
   1      1    type       see §2.3 (frame type + flags byte)
   2      1    len        payload length in bytes (0..72, see §2.4)
   3     len   payload    frame-type-specific (see §2.4–2.7)
  3+len   2    CRC16      CRC-16/CCITT-FALSE over bytes [1..3+len)
                          (type + len + payload; NOT including SOF)
```

Total: 5 + len bytes.  Maximum frame size: 5 + 72 = **77 bytes**.

The SOF byte `0xAA` never appears in the payload because:
- CAN IDs are at most 29 bits (≤ 0x1FFFFFFF).
- Payload bytes are arbitrary data — the framing protocol handles
  `0xAA` appearing in data by including it in the CRC rather than
  escaping it.  The receiver resynchronises on SOF + valid length +
  valid CRC, not on SOF alone.

### 2.3 Frame type byte

```
  Bit 7   Bit 6   Bits 5:4    Bits 3:0
  ──────  ──────  ──────────  ────────────────────────────────
  DIR     FD      reserved    TYPE
```

| DIR | Meaning |
|-----|---------|
| 0   | QCS6490 → STM32 (host-to-device: send a CAN frame, configure) |
| 1   | STM32 → QCS6490 (device-to-host: received CAN frame, status, ack) |

| FD | Meaning |
|----|---------|
| 0  | Classic CAN frame (≤ 8-byte payload) |
| 1  | CAN-FD frame (BRS bit set; ≤ 64-byte payload) |

| TYPE (4 bits) | Symbol | Direction | Description |
|---------------|--------|-----------|-------------|
| 0x0 | `TYPE_DATA` | both | CAN data frame |
| 0x1 | `TYPE_REMOTE` | host→dev | Remote frame (RTR) request |
| 0x2 | `TYPE_ERROR` | dev→host | Error frame / bus event |
| 0x3 | `TYPE_STATUS` | dev→host | Bus state update |
| 0x4 | `TYPE_ACK` | dev→host | Tx acknowledgement |
| 0x5 | `TYPE_CONFIG` | host→dev | Bus configuration |
| 0x6 | `TYPE_RESET` | host→dev | Reset / bus-off recovery |
| 0x7–0xF | — | — | Reserved |

### 2.4 DATA frame payload (TYPE_DATA, TYPE_REMOTE)

```
  Offset  Size  Field
  ──────  ────  ────────────────────────────────────────────────────
    0      4    CAN ID  (little-endian u32)
                  bits [28:0] = CAN-ID (11-bit standard: bits [10:0];
                                        29-bit extended: bits [28:0])
                  bit  [29]   = IDE (1 = extended 29-bit frame)
                  bit  [30]   = RTR (remote frame; payload empty)
                  bit  [31]   = reserved, always 0
    4      1    DLC     data length code (0..15; CAN-FD DLC maps to
                        actual byte count per ISO 11898-1 table)
    5     N     data    N = dlc_to_bytes(DLC) bytes of payload
                        (N = 0 for RTR frames)
```

`dlc_to_bytes`: classic CAN: DLC = bytes (0–8).  CAN-FD:

| DLC | Bytes |
|-----|-------|
| 0–8 | 0–8   |
| 9   | 12    |
| 10  | 16    |
| 11  | 20    |
| 12  | 24    |
| 13  | 32    |
| 14  | 48    |
| 15  | 64    |

Maximum payload length: 5 + 64 = **69 bytes**.  With header+CRC: **74 bytes**.

### 2.5 ERROR frame payload (TYPE_ERROR, dev→host)

```
  Offset  Size  Field
  ──────  ────  ───────────────────────────────────────────────
    0      1    error_flags   bitmask:
                  bit 0  = stuff error
                  bit 1  = form error
                  bit 2  = ack error
                  bit 3  = bit recessive error
                  bit 4  = bit dominant error
                  bit 5  = CRC error
                  bit 6  = rx overrun (host UART buffer full)
                  bit 7  = lost arbitration
    1      1    tx_err_cnt    transmit error counter (0..255)
    2      1    rx_err_cnt    receive error counter (0..255)
    3      1    bus_state     0=error-active, 1=error-passive, 2=bus-off
```

Total payload length: 4 bytes.  Full frame: 9 bytes.

### 2.6 STATUS frame payload (TYPE_STATUS, dev→host)

Sent by the STM32 on bus state transitions and periodically (every 1 s)
as a heartbeat.

```
  Offset  Size  Field
  ──────  ────  ───────────────────────────────────────────────────
    0      1    bus_state     0=error-active, 1=error-passive, 2=bus-off
    1      1    tx_err_cnt
    2      1    rx_err_cnt
    3      4    rx_frame_count  (little-endian u32, wraps)
    7      4    tx_frame_count  (little-endian u32, wraps)
    11     4    error_count     (little-endian u32, cumulative since reset)
```

Total payload length: 15 bytes.  Full frame: 20 bytes.

### 2.7 ACK frame payload (TYPE_ACK, dev→host)

Sent after the STM32 successfully transmits a frame onto the bus.

```
  Offset  Size  Field
  ──────  ────  ──────────────────────────────────────────────────
    0      4    CAN ID  (same encoding as §2.4 — echoes back what was sent)
    4      1    seq     sequence number echoed from the Tx DATA frame
                        (the host assigns seq 0..255 cyclically; the ACK
                         echoes it so the host can match Tx→Ack pairs)
    5      1    result  0=OK, 1=arbitration lost (retried), 2=bus-off abort
```

Total payload length: 6 bytes.  Full frame: 11 bytes.

### 2.8 CONFIG frame payload (TYPE_CONFIG, host→dev)

Sets the CAN bus timing parameters.  Sent once at startup; a successful
CONFIG puts the STM32 into STARTED state and it begins forwarding frames.

```
  Offset  Size  Field
  ──────  ────  ────────────────────────────────────────────────────────
    0      4    nominal_bitrate   bits/s, little-endian u32
                                  (e.g. 500000 = 500 kbit/s)
    4      4    data_bitrate      bits/s for CAN-FD data phase; 0 = classic
                                  CAN only (no BRS)
    8      1    mode_flags        bit 0 = loopback, bit 1 = listen-only,
                                  bit 2 = fd_non_iso (ISO 11898-7 vs Bosch)
```

Total payload length: 9 bytes.  Full frame: 14 bytes.

The STM32 replies with a STATUS frame (TYPE_STATUS) reflecting the new
bus state; `bus_state = 0` (error-active) confirms the bus came up.

### 2.9 RESET frame (TYPE_RESET, host→dev)

Payload length 0 (len = 0 in header).  Triggers a bus-off recovery
sequence on the STM32 (CAN controller reset, wait for 128×11 recessive
bits, re-apply last CONFIG).  Full frame: 5 bytes.

### 2.10 CRC algorithm

CRC-16/CCITT-FALSE (initialised with 0xFFFF, polynomial 0x1021, no
input/output reflection).  Computed over `type + len + payload` (3+len
bytes, excluding the SOF byte).

Reference implementation (STM32 HAL-compatible):

```c
uint16_t slcan_crc(const uint8_t *buf, size_t len) {
    uint16_t crc = 0xFFFF;
    for (size_t i = 0; i < len; i++) {
        crc ^= (uint16_t)buf[i] << 8;
        for (int j = 0; j < 8; j++)
            crc = (crc & 0x8000) ? (crc << 1) ^ 0x1021 : (crc << 1);
    }
    return crc;
}
```

---

## 3. Tanix IPC message protocol (`M_CAN_*`)

All `M_CAN_*` messages travel in the standard 40-byte Tanix `Message`
struct (`src: u32, mtype: u32, data: [u32; 8]`).  The namespace is
`0x0900`.

```
  M_CAN_OPEN         = 0x0900   client → can server
  M_CAN_OPEN_REPLY   = 0x0901   can server → client
  M_CAN_CLOSE        = 0x0902   client → can server
  M_CAN_DONE         = 0x0903   can server → client  (reply to CLOSE/SEND)
  M_CAN_SEND         = 0x0904   client → can server
  M_CAN_RECV         = 0x0905   can server → client  (push or poll reply)
  M_CAN_SUBSCRIBE    = 0x0906   client → can server
  M_CAN_UNSUBSCRIBE  = 0x0907   client → can server
  M_CAN_STATUS       = 0x0908   can server → client  (unsolicited or polled)
  M_CAN_GET_STATUS   = 0x0909   client → can server
  M_CAN_CONFIG       = 0x090A   client → can server  (privileged)
  M_CAN_ERROR        = 0x090B   can server → client  (unsolicited)
```

### 3.1 Channel handles

A **channel handle** (`chan: u32`) is returned by `M_CAN_OPEN` and
identifies a per-client subscription context.  It is:
- Unique per open call (never reused within a server lifetime).
- Tied to the calling task's ID — a close or subscribe from a different
  task with the same handle is rejected.
- Required in all subsequent calls; invalid handles return
  `M_CAN_DONE` with `ok = 0`.

### 3.2 `M_CAN_OPEN` — open a channel

```
  client → can: M_CAN_OPEN
    data[0]  flags   bit 0 = TX_ENABLE (client may send frames)
                     bit 1 = ERROR_NOTIFY (receive M_CAN_ERROR on bus errors)
                     bits 2:31 = reserved, must be 0

  can → client: M_CAN_OPEN_REPLY
    data[0]  chan    channel handle (0 = failed)
    data[1]  ok      1 = success, 0 = failure
    data[2]  reason  on failure: 0=no_resource, 1=bus_off, 2=not_configured
```

Up to **8 simultaneous channels** are supported (matching `MAX_WINDOWS`
and the general Tanix pattern of small fixed-size resource tables).

### 3.3 `M_CAN_CLOSE` — close a channel

```
  client → can: M_CAN_CLOSE
    data[0]  chan

  can → client: M_CAN_DONE
    data[0]  ok  1 = closed, 0 = invalid handle
```

All active subscriptions for this channel are implicitly removed.

### 3.4 `M_CAN_SEND` — transmit a CAN frame

```
  client → can: M_CAN_SEND
    data[0]  chan
    data[1]  can_id   (same encoding as §2.4: bits[28:0]=ID, bit[29]=IDE,
                       bit[30]=RTR, bit[31]=FD_BRS — set BRS for CAN-FD
                       data-phase rate switching)
    data[2]  dlc_seq  bits[7:0]  = DLC (0..15)
                      bits[15:8] = seq (0..255, client-assigned, echoed in ACK)
                      bits[31:16] = reserved
    data[3]  payload_lo   bytes  0..3  of data (little-endian)
    data[4]  payload_hi   bytes  4..7  of data
    ── for CAN-FD frames with DLC > 8 (payload > 8 bytes): ──
    data[5]  ext_payload[0..3]   bytes  8..11
    data[6]  ext_payload[4..7]   bytes 12..15
    data[7]  ext_payload[8..11]  bytes 16..19

  can → client: M_CAN_DONE
    data[0]  ok    1 = queued, 0 = rejected (chan invalid / bus-off / Tx full)
    data[1]  seq   echoed sequence number
    data[2]  reason  on failure: 0=invalid_chan, 1=bus_off, 2=tx_full,
                                 3=not_configured, 4=no_tx_permission
```

**CAN-FD frames with payload > 20 bytes** (DLC > 10, i.e. > 20 data
bytes) cannot fit in a single Tanix message.  The protocol handles this
with a **two-message send**: the first `M_CAN_SEND` carries bytes 0..19
and sets `bit[16]` of `dlc_seq` (the `MORE` flag); a second
`M_CAN_SEND_CONT` (type `0x090C`) carries the remaining bytes.  See
§3.10 for the continuation format.  For the automotive use cases in Phase
28 (vehicle sensor data, CAN-FD DLC ≤ 12 = 24 bytes), the common path
fits in one message.

Transmission is **non-blocking from the client's perspective**: `ok = 1`
means the frame was accepted into the server's Tx queue; the actual
on-wire transmission is confirmed asynchronously via `M_CAN_RECV` with
`can_id` bit[31] set as a Tx-done notification if the channel was opened
with `TX_ENABLE` (clients that do not need Tx confirmation simply ignore
these).

### 3.5 `M_CAN_SUBSCRIBE` — register a receive filter

```
  client → can: M_CAN_SUBSCRIBE
    data[0]  chan
    data[1]  filter_id    CAN ID to match (§2.4 encoding, IDE bit included)
    data[2]  filter_mask  1-bits = must match; 0-bits = don't care
                          Set all bits (0xFFFF_FFFF) for an exact-ID match.
                          Set to 0x00000000 to receive all frames on this
                          channel (promiscuous — use with care).
    data[3]  sub_flags   bit 0 = also match RTR frames with this ID
                         bit 1 = push mode (see §3.6)
                         bits 2:31 = reserved

  can → client: M_CAN_DONE
    data[0]  ok      1 = registered, 0 = failed
    data[1]  sub_id  subscription id (0..MAX_SUBS_PER_CHAN-1)
    data[2]  reason  on failure: 0=table_full, 1=invalid_chan
```

Each channel supports up to **4 active subscriptions** simultaneously.
Multiple subscriptions on the same channel are OR'd — a frame matching
any filter is delivered once.

**Filter matching rule**: `(frame_id & filter_mask) == (filter_id & filter_mask)`

### 3.6 Push vs. poll receive mode

There are two delivery modes, selected per-subscription by `sub_flags`
bit 1:

**Poll mode** (bit 1 = 0, default): the client calls `M_CAN_RECV`
explicitly to drain queued frames.  The server queues up to
`CAN_RX_DEPTH = 16` frames per channel; oldest frames are dropped on
overflow with an `overrun` count incremented in the next `M_CAN_STATUS`.

**Push mode** (bit 1 = 1): the server sends an unsolicited `M_CAN_RECV`
message to the client task when a matching frame arrives.  The client
must be in `receive(M_ANY)` or `receive(can_server_id)` to catch it.
Push mode is appropriate for latency-sensitive subscriptions (e.g.
safety-critical signals) where polling lag is unacceptable.  The server
throttles push delivery: at most one outstanding unsolicited `M_CAN_RECV`
per channel (the next push is held until the client calls `M_CAN_DONE` to
acknowledge receipt — this prevents flooding a slow client).

### 3.7 `M_CAN_RECV` — receive a CAN frame (poll or push)

**Poll call** (client → can):
```
  data[0]  chan
  data[1]  max_frames   how many frames to drain in one call (1..4)
```

**Push delivery** (can → client, unsolicited) or **poll reply** (can → client):
```
  data[0]  chan
  data[1]  can_id    (§2.4 encoding; bit[31] set = Tx-done notification)
  data[2]  dlc_seq   bits[7:0]=DLC, bits[15:8]=seq (Tx-done: echoes Tx seq)
                     bits[23:16]=frame_count_in_this_reply (1..4)
                     bit[24]=overrun (frames were dropped since last recv)
                     bit[25]=fd_brs  (CAN-FD BRS bit was set)
                     bit[26]=fd_esi  (CAN-FD ESI = sender error-passive)
  data[3]  payload_lo    bytes 0..3
  data[4]  payload_hi    bytes 4..7
  data[5]  ext_payload[0..3]   bytes  8..11
  data[6]  ext_payload[4..7]   bytes 12..15
  data[7]  ext_payload[8..11]  bytes 16..19
```

As with `M_CAN_SEND`, payloads > 20 bytes use a `M_CAN_RECV_CONT`
continuation message (§3.10).

When `frame_count_in_this_reply` > 1, additional frames are delivered in
subsequent `M_CAN_RECV` messages without the client needing to re-poll;
the server sends them back-to-back.  The client must drain all
`frame_count_in_this_reply` messages to release the server's send slot.

If the Rx queue is empty, a poll call returns immediately with
`frame_count_in_this_reply = 0` and `can_id = 0`.

### 3.8 `M_CAN_UNSUBSCRIBE` — remove a filter

```
  client → can: M_CAN_UNSUBSCRIBE
    data[0]  chan
    data[1]  sub_id   (from M_CAN_DONE after SUBSCRIBE)

  can → client: M_CAN_DONE
    data[0]  ok   1 = removed, 0 = not found
```

### 3.9 `M_CAN_STATUS` / `M_CAN_GET_STATUS` — bus health

```
  client → can: M_CAN_GET_STATUS
    data[0]  chan   (0 = global, not channel-specific)

  can → client: M_CAN_STATUS  (reply or unsolicited push on bus-state change)
    data[0]  chan
    data[1]  bus_state    0=error-active, 1=error-passive, 2=bus-off,
                          3=stopped (not configured yet)
    data[2]  tx_err_cnt
    data[3]  rx_err_cnt
    data[4]  rx_frames    total received (wraps at u32 max)
    data[5]  tx_frames    total transmitted
    data[6]  error_count  cumulative bus errors since last CONFIG/RESET
    data[7]  overruns     Rx frames dropped due to queue-full since last STATUS
```

Clients that opened with `ERROR_NOTIFY` receive an unsolicited
`M_CAN_STATUS` on every bus state transition (error-active →
error-passive, error-passive → bus-off, bus-off recovery complete).

### 3.10 Long-frame continuation (`M_CAN_SEND_CONT` / `M_CAN_RECV_CONT`)

For CAN-FD payloads of 21..64 bytes (DLC 11..15), one Tanix message
cannot carry the full payload (20-byte limit in data[3..7]).  The
continuation messages carry the remaining bytes:

```
  M_CAN_SEND_CONT = 0x090C   client → can (follows M_CAN_SEND with MORE=1)
  M_CAN_RECV_CONT = 0x090D   can → client (follows M_CAN_RECV)

  data[0]  chan
  data[1]  seq_offset  bits[7:0]=seq (same as in M_CAN_SEND/RECV),
                       bits[15:8]=byte_offset (start byte of this chunk)
  data[2..7]  payload  up to 24 more bytes (data[2]=bytes[20..23], etc.)
```

Up to two continuation messages are needed for the maximum 64-byte
payload: bytes 20..43 in the first continuation, bytes 44..63 in a
second (with a `MORE` flag in the first continuation's `seq_offset`
bit[16]).

In practice, Phase 28's automotive use cases (vehicle speed, ADAS sensor
fusion, ECU diagnostics) use DLC ≤ 12 (24 bytes) for real-time signals
and DLC 15 (64 bytes) only for ISO 15765-2 (UDS over CAN-FD) diagnostic
frames.  The common path — one `M_CAN_SEND` + one `M_CAN_DONE` — handles
all real-time signals without continuation messages.

### 3.11 `M_CAN_CONFIG` — configure the bus (privileged)

Only the first client to call `M_CAN_CONFIG` after a `RESET` is accepted;
subsequent CONFIG calls return `ok = 0` with `reason = 2` (already
configured) until a `RESET` is issued.  This prevents multiple clients
from fighting over bus timing.

```
  client → can: M_CAN_CONFIG
    data[0]  chan           (must be open and TX_ENABLE)
    data[1]  nominal_kbps  nominal bitrate in kbit/s (125/250/500/1000)
    data[2]  data_kbps     CAN-FD data bitrate in kbit/s; 0 = classic CAN
    data[3]  mode_flags    bit 0 = loopback, bit 1 = listen-only,
                           bit 2 = fd_non_iso

  can → client: M_CAN_STATUS (bus_state = 0 = error-active on success,
                               bus_state = 3 = stopped on failure)
```

---

## 4. Server internals — resource table sizes

These constants will live in `servers/can/src/main.rs`:

```
MAX_CHANNELS       = 8    // simultaneous open() callers
MAX_SUBS_PER_CHAN  = 4    // filter subscriptions per channel
CAN_RX_DEPTH      = 16   // Rx frame queue depth per channel
CAN_TX_DEPTH      = 16   // Tx queue depth (shared across all channels)
MAX_FRAME_SEQ     = 256  // sequence counter wraps (u8)
```

All are compile-time constants over fixed arrays — no heap, consistent
with every other Tanix server.

---

## 5. Error handling summary

| Condition | Server action | Client notification |
|-----------|--------------|---------------------|
| UART framing error (bad CRC) | Log, discard frame, increment error_count | M_CAN_STATUS on next GET_STATUS |
| STM32 Rx overrun (UART buffer full) | Reflected in TYPE_ERROR frame from STM32 | M_CAN_ERROR to ERROR_NOTIFY channels |
| Bus-off | Stop Tx queue; record state | Unsolicited M_CAN_STATUS to all ERROR_NOTIFY channels |
| Tx queue full | Reject M_CAN_SEND with ok=0, reason=tx_full | Synchronous reply |
| Rx queue full (per channel) | Drop oldest frame; set overrun bit | Next M_CAN_RECV reply has overrun=1 |
| Push-mode client not receiving | Hold push delivery (at most 1 outstanding) | Next push sent after M_CAN_DONE ack |
| Client task exits without M_CAN_CLOSE | Server detects send failure; auto-closes channel | None |

---

## 6. IPC constants to add to `abi.rs`

The following block goes at the end of `servers/libtanix-sys/src/abi.rs`
as Phase 26 work, immediately after the `M_FS_*` block:

```rust
/// CAN server (`can`) — Phase 26.  Bridges the UART link to the Arduino
/// Venturo Q STM32 co-processor (SLCAN-binary wire format) and exposes a
/// subscription-based IPC interface to Tanix servers and apps.
pub const M_CAN_OPEN:         u32 = 0x0900;
pub const M_CAN_OPEN_REPLY:   u32 = 0x0901;
pub const M_CAN_CLOSE:        u32 = 0x0902;
pub const M_CAN_DONE:         u32 = 0x0903;
pub const M_CAN_SEND:         u32 = 0x0904;
pub const M_CAN_RECV:         u32 = 0x0905;
pub const M_CAN_SUBSCRIBE:    u32 = 0x0906;
pub const M_CAN_UNSUBSCRIBE:  u32 = 0x0907;
pub const M_CAN_STATUS:       u32 = 0x0908;
pub const M_CAN_GET_STATUS:   u32 = 0x0909;
pub const M_CAN_CONFIG:       u32 = 0x090A;
pub const M_CAN_ERROR:        u32 = 0x090B;
pub const M_CAN_SEND_CONT:    u32 = 0x090C;
pub const M_CAN_RECV_CONT:    u32 = 0x090D;
```

---

## 7. Phase 28 integration sketch

The intended consumer of the CAN server in Phase 28 is the HMI
compositor, which will display live vehicle data alongside the Zephyr
RTOS co-tenant's output.  The data flow:

```
  CAN bus → STM32 → UART → [can server] → M_CAN_RECV → [hmi app]
                                                              ↓
                                            M_WM_FLUSH → [wm] → Adreno GPU
```

A typical Phase 28 HMI app would:
1. Call `M_CAN_OPEN` with `TX_ENABLE = 0` (receive-only).
2. Subscribe to vehicle speed (e.g. CAN ID `0x00C`, mask `0x7FF`).
3. Subscribe to engine RPM (e.g. CAN ID `0x0C0`, mask `0x7FF`).
4. Enter its main loop: `M_WM_TICK` → update display if pointer event,
   then `M_CAN_RECV` → if new frame, decode and redraw the gauge.
5. `M_WM_FLUSH` to composite.

The exact CAN IDs depend on the vehicle/demo CAN network configuration
on the Arduino Venturo Q; the server is ID-agnostic.

---

## 8. Open questions (to be resolved before Phase 26 implementation)

1. **Physical UART mapping**: which UART instance on QCS6490 is wired to
   the Arduino Venturo Q header on Dragon Q6A / RUBIK Pi 3?  Verify
   against the board schematic — the DTS has `uart1@a94000` as a second
   GENI SE instance; confirm it is exposed on a header pin.

2. **Flow control**: does the Dragon Q6A header expose RTS/CTS for the
   UART link, or is it a bare 2-wire (TX/RX) connection?  If bare,
   the STM32 must be able to buffer at least one maximum-size CAN-FD
   burst (64 bytes × 16 frames = 1 KiB) without overflow at 3 Mbit/s
   UART.

3. **STM32 firmware**: the Arduino Venturo Q ships with its own firmware.
   Is the SLCAN-binary format (this spec) the right interface, or does
   it already run a CAN-over-UART protocol that should be adopted
   instead?  If it runs ASCII SLCAN, it may be simpler to add a thin
   ASCII-SLCAN parser on the Tanix side rather than reflashing the
   Arduino.

4. **Timestamp support**: the STM32's CAN controller can timestamp frames
   at hardware reception time.  Should timestamps be included in the
   `M_CAN_RECV` message?  There is room in `data[7]` for a 32-bit µs
   timestamp if needed for sensor fusion.

5. **UDS/ISO 15765-2 reassembly**: diagnostic frames use multi-frame
   transport (single frame SF, first frame FF, consecutive frame CF,
   flow control FC).  Should the `can` server handle reassembly into
   complete PDUs, or deliver raw frames and let a separate `uds` server
   do reassembly?  The latter is cleaner (single responsibility) and
   the preferred approach here.
