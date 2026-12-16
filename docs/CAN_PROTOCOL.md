# CAN-FD IPC Protocol and Wire-Format Specification

This document defines the two interfaces of the Tanix CAN server:

1. The **SLCAN-binary wire format** between the QCS6490 host
   (Dragon Q6A / RUBIK Pi 3) and the Arduino VENTUNO Q's STM32
   co-processor over the shared UART link.
2. The **Tanix IPC protocol** (`M_CAN_*`) between the `can` server and
   its clients inside Tanix.

It also describes the subscription model, bus-state/error reporting, and
the current link backend.

> **Implementation status.** The wire codec and the complete `M_CAN_*`
> IPC state machine are implemented in `servers/can/`. The boot-time link
> backend is `LoopbackBackend`: every transmitted frame is encoded,
> decoded through the real byte-level codec, filtered, and delivered back
> to subscribers, and the STM32's ACK is synthesised. The GENI SE UART
> backend is not wired yet; §1.2 lists what it needs. `servers/can-demo`
> drives the public IPC protocol end to end at boot (open, subscribe,
> configure, send, receive, status, close).
>
> Known limitations — the loopback-only link, the pending UART/STM32
> backend, the shared subscribe-failure reason `0`, and `u32` handle
> wrap — are listed explicitly in §9.

---

## 1. Context and hardware topology

```
  ┌─────────────────────────────────────┐      UART      ┌──────────────────┐
  │  QCS6490 (Dragon Q6A / RUBIK Pi 3)  │◄──────────────►│  Arduino         │
  │                                     │  3–5 Mbit/s    │  VENTUNO Q       │
  │  ┌──────┐  IPC   ┌─────────────┐    │  hardware UART │  STM32 + CAN-FD  │
  │  │ app  │◄──────►│  can server │    │                │  transceiver     │
  │  └──────┘        │  (EL0)      │    │                │                  │
  │                  └─────────────┘    │                │  CAN-FD bus      │
  └─────────────────────────────────────┘                └──────────────────┘
```

The `can` server is the single owner of the UART peripheral. It speaks
the SLCAN-binary wire format to the STM32 and exposes `M_CAN_*` to every
other Tanix server and app. Nothing else in Tanix touches the CAN link
directly.

### 1.1 Link parameters

| Parameter | Value | Notes |
|-----------|-------|-------|
| UART baud | 3 Mbit/s | Enough for CAN-FD at 8 Mbit/s data phase; raise to 5 Mbit/s if sustained throughput requires it |
| Flow control | None (HW RTS/CTS preferred if pins are available) | STM32 UART with DMA avoids overrun |
| Framing | SLCAN-binary (this spec) | Not ASCII SLCAN — avoids hex-encoding overhead |
| CAN nominal | Up to 1 Mbit/s | Standard arbitration phase |
| CAN-FD data | Up to 8 Mbit/s | BRS supported; ESI is not carried in this revision |
| Max payload | 64 bytes (CAN-FD) | Classic CAN: 8 bytes |

### 1.2 Backend status

`LoopbackBackend` is the only wired backend. Frames never reach a physical
bus, which is why CI can boot and exercise the protocol without hardware.
Wiring the real GENI SE UART requires:

- the QCS6490 UART instance and pin mux used by the board's Arduino
  header (see `docs/hardware/DRAGON_Q6A.md` and
  `docs/hardware/RUBIK_PI_3.md`);
- a UART capability grant for the `can` server, matching the existing
  `dev`/`display` MMIO capability model;
- an RX path that feeds received bytes into `slcan::Decoder` and a TX
  path that writes encoded frames out.

The codec and IPC protocol do not change when that backend lands.

---

## 2. SLCAN-binary wire format

### 2.1 Rationale

ASCII SLCAN (the SocketCAN `slcan` driver format) encodes each byte as two
hex nibbles, doubling frame size and requiring per-nibble parsing. At
CAN-FD rates and burst traffic this matters. The binary format is compact
(maximum frame: 74 bytes on the wire versus ~142 in ASCII SLCAN) and
still trivially parseable: magic byte, length prefix, CRC.

### 2.2 Frame structure

```
 Offset  Size  Field
 ──────  ────  ─────────────────────────────────────────────────────────
   0      1    SOF magic  = 0xAA
   1      1    type       frame type + flags (see §2.3)
   2      1    len        payload length in bytes (0..69)
   3     len   payload    frame-type-specific (see §2.4–2.9)
  3+len   2    CRC16      CRC-16/CCITT-FALSE over bytes [1..3+len)
                         (type + len + payload; NOT including SOF)
```

Total length is `5 + len`, maximum **74 bytes** (payload 69 = 4-byte CAN
ID + 1-byte DLC + 64 data bytes). The CRC is transmitted **big-endian**
(high byte first), matching the C reference in §2.10.

`0xAA` may occur inside a payload. Framing therefore resynchronises on
SOF + a legal length + a valid CRC, not on SOF alone. A corrupt frame is
discarded and the decoder resumes scanning at the next SOF.

The decoder accepts both directions. On a real UART the host normally
sees only device→host frames, but the loopback backend feeds the
encoder's host→device output straight back in, and a protocol analyser
or the STM32 side also needs a bidirectional codec. The DIR bit is
informational; frame validity is determined by the type and payload.

### 2.3 Frame type byte

```
  Bit 7   Bit 6   Bits 5:4    Bits 3:0
  ──────  ──────  ──────────  ────────────────────────────────
  DIR     FD      reserved    TYPE
```

| DIR | Meaning |
|-----|---------|
| 0   | QCS6490 → STM32 (host-to-device: send/configure/reset) |
| 1   | STM32 → QCS6490 (device-to-host: received frame, status, ack, error) |

| FD | Meaning |
|----|---------|
| 0  | Classic CAN frame (≤ 8-byte payload) |
| 1  | CAN-FD frame (BRS set; ≤ 64-byte payload) |

| TYPE (4 bits) | Symbol | Typical direction | Description |
|---------------|--------|-------------------|-------------|
| 0x0 | `TYPE_DATA` | both | CAN data frame |
| 0x1 | `TYPE_REMOTE` | host→dev | Remote (RTR) request |
| 0x2 | `TYPE_ERROR` | dev→host | Bus error / error-counter event |
| 0x3 | `TYPE_STATUS` | dev→host | Bus-state and counter update |
| 0x4 | `TYPE_ACK` | dev→host | Tx acknowledgement |
| 0x5 | `TYPE_CONFIG` | host→dev | Bus configuration |
| 0x6 | `TYPE_RESET` | host→dev | Controller reset / bus-off recovery |
| 0x7–0xF | — | — | Reserved |

### 2.4 DATA / REMOTE payload (TYPE_DATA, TYPE_REMOTE)

```
 Offset  Size  Field
 ──────  ────  ────────────────────────────────────────────────────
   0      4    CAN ID field (little-endian u32)
                 bits [28:0] = CAN ID (11-bit standard: bits [10:0];
                                        29-bit extended: bits [28:0])
                 bit  [29]   = IDE (1 = extended 29-bit frame)
                 bit  [30]   = RTR (remote frame; no data bytes)
                 bit  [31]   = reserved, always 0
   4      1    DLC (0..15; CAN-FD DLC maps to bytes per the table below)
   5      N    data bytes, N = dlc_to_bytes(DLC)
                (N = 0 for remote frames)
```

A DATA frame with the RTR bit set is rejected, as is a standard frame
whose ID exceeds `0x7FF` or any frame with bit 31 set. The 11-bit
standard range is checked before the ID is placed on the wire.

`dlc_to_bytes`:

| DLC | Bytes | DLC | Bytes |
|-----|-------|-----|-------|
| 0–8 | 0–8   | 12  | 24    |
| 9   | 12    | 13  | 32    |
| 10  | 16    | 14  | 48    |
| 11  | 20    | 15  | 64    |

Maximum payload length: 5 + 64 = **69 bytes**; full frame **74 bytes**.

Remote frames carry a DLC (the requested length) but no data bytes, so
their payload length is always 5.

### 2.5 ERROR payload (TYPE_ERROR, dev→host)

```
 Offset  Size  Field
 ──────  ────  ───────────────────────────────────────────────
   0      1    error_flags   bitmask:
                  bit 0 = stuff error
                  bit 1 = form error
                  bit 2 = ack error
                  bit 3 = bit recessive error
                  bit 4 = bit dominant error
                  bit 5 = CRC error
                  bit 6 = Rx overrun (STM32 UART buffer full)
                  bit 7 = lost arbitration
   1      1    tx_err_cnt    transmit error counter (0..255)
   2      1    rx_err_cnt    receive error counter (0..255)
   3      1    bus_state     0=error-active, 1=error-passive, 2=bus-off
```

Payload length 4; full frame **9 bytes**.

### 2.6 STATUS payload (TYPE_STATUS, dev→host)

Sent on bus-state transitions and periodically as a heartbeat.

```
 Offset  Size  Field
 ──────  ────  ───────────────────────────────────────────────────
   0      1    bus_state      0=error-active, 1=error-passive, 2=bus-off
   1      1    tx_err_cnt
   2      1    rx_err_cnt
   3      4    rx_frame_count  (little-endian u32, wraps)
   7      4    tx_frame_count  (little-endian u32, wraps)
  11      4    error_count     (little-endian u32, since reset)
```

Payload length 15; full frame **20 bytes**.

### 2.7 ACK payload (TYPE_ACK, dev→host)

Sent after the STM32 attempts to transmit a frame.

```
 Offset  Size  Field
 ──────  ────  ──────────────────────────────────────────────────
   0      4    CAN ID field (same encoding as §2.4; echoes the Tx ID)
   4      1    seq     sequence number from the Tx request
   5      1    result  0=OK, 1=arbitration lost (retried), 2=bus-off abort
```

Payload length 6; full frame **11 bytes**.

`seq` is client-assigned and is echoed so the server can match a Tx to
its completion. In the current implementation each channel has at most
one transmission awaiting an ACK; the ACK completes that transmission.

### 2.8 CONFIG payload (TYPE_CONFIG, host→dev)

```
 Offset  Size  Field
 ──────  ────  ────────────────────────────────────────────────────────
   0      4    nominal_bitrate   bits/s, little-endian u32
   4      4    data_bitrate      bits/s for the CAN-FD data phase;
                                  0 = classic CAN only
   8      1    mode_flags        bit 0 = loopback, bit 1 = listen-only,
                                  bit 2 = fd_non_iso
```

Payload length 9; full frame **14 bytes**.

A successful CONFIG puts the STM32 into the started state. It replies
with a STATUS frame; `bus_state = 0` (error-active) confirms the bus came
up. In the loopback backend the server applies the configuration locally
and reports error-active immediately.

### 2.9 RESET (TYPE_RESET, host→dev)

Zero-length payload (`len = 0`). Triggers a controller reset and bus-off
recovery on the STM32 (CAN controller reset, wait for 128 × 11 recessive
bits, re-apply the last CONFIG). Full frame **5 bytes**.

### 2.10 CRC algorithm

CRC-16/CCITT-FALSE: init `0xFFFF`, polynomial `0x1021`, no input/output
reflection, computed over `type + len + payload` (excluding SOF).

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

The 16-bit result is written high byte first.

---

## 3. Tanix IPC protocol (`M_CAN_*`)

All messages use the standard 40-byte Tanix `Message` struct
(`src: u32`, `mtype: u32`, `data: [u32; 8]`). The namespace is `0x0900`.

```
  M_CAN_OPEN         = 0x0900   client → can server
  M_CAN_OPEN_REPLY   = 0x0901   can server → client
  M_CAN_CLOSE        = 0x0902   client → can server
  M_CAN_DONE         = 0x0903   can server → client (replies and push acks)
  M_CAN_SEND         = 0x0904   client → can server
  M_CAN_RECV         = 0x0905   can server → client (poll reply or push)
  M_CAN_SUBSCRIBE    = 0x0906   client → can server
  M_CAN_UNSUBSCRIBE  = 0x0907   client → can server
  M_CAN_STATUS       = 0x0908   can server → client (poll reply or push)
  M_CAN_GET_STATUS   = 0x0909   client → can server
  M_CAN_CONFIG       = 0x090A   client → can server
  M_CAN_ERROR        = 0x090B   can server → client (unsolicited)
  M_CAN_SEND_CONT    = 0x090C   client → can server
  M_CAN_RECV_CONT    = 0x090D   can server → client
  M_CAN_RESET        = 0x090E   client → can server
```

### 3.1 Channel handles

`M_CAN_OPEN` returns a non-zero **channel handle** (`chan`). It is:

- unique for every open call (u32 counter, collision-checked on wrap;
  see §9.4 for the wrap caveat);
- tied to the calling task's task ID — operations from another task with
  the same handle are rejected;
- required in all later calls. An unknown handle returns `M_CAN_DONE`
  with `ok = 0` and reason `0` (invalid channel), except where a handler
  documents a different reply.

Up to **8 channels** may be open at once.

### 3.2 `M_CAN_OPEN` — open a channel

```
  client → can: M_CAN_OPEN
    data[0]  flags   bit 0 = TX_ENABLE     (client may send/reset/configure)
                     bit 1 = ERROR_NOTIFY  (receive M_CAN_ERROR and
                                            bus-state M_CAN_STATUS pushes)
                     bits 2:31 = reserved

  can → client: M_CAN_OPEN_REPLY
    data[0]  chan    channel handle (0 on failure)
    data[1]  ok      1 = success, 0 = failure
    data[2]  reason  on failure: 0 = no free channel slot
```

### 3.3 `M_CAN_CLOSE` — close a channel

```
  client → can: M_CAN_CLOSE
    data[0]  chan

  can → client: M_CAN_DONE
    data[0]  ok  1 = closed, 0 = invalid handle
```

All subscriptions and queued Rx state for the channel are discarded.

### 3.4 `M_CAN_SEND` — transmit a CAN frame

```
  client → can: M_CAN_SEND
    data[0]  chan
    data[1]  can_id   bits[28:0] = ID, bit[29] = IDE, bit[30] = RTR,
                      bit[31] = FD/BRS (set for CAN-FD framing)
    data[2]  dlc_seq  bits[7:0]  = DLC (0..15)
                      bits[15:8] = seq (0..255, echoed by the ACK)
                      bit[16]    = MORE (1 if a continuation follows)
                      bits[31:17] reserved
    data[3]  payload bytes  0..3   (little-endian)
    data[4]  payload bytes  4..7
    data[5]  payload bytes  8..11
    data[6]  payload bytes 12..15
    data[7]  payload bytes 16..19

  can → client: M_CAN_DONE
    data[0]  ok              1 = accepted (complete, or first fragment)
    data[1]  seq             echoed sequence number
    data[2]  reason          on failure:
                               0 = invalid_chan
                               1 = bus_off
                               2 = tx_full (reserved; see §4)
                               3 = not_configured
                               4 = no_tx_permission
                               5 = bad_length / malformed ID or DLC
                               6 = busy (a segmented send is already open)
                               7 = bad_cont (malformed continuation)
    data[3]  more_expected   1 = send continuation(s), 0 = complete
```

The first message carries at most **20 payload bytes**. A frame whose
DLC maps to more than 20 bytes must set `MORE` and continue with
`M_CAN_SEND_CONT` (§3.10). Setting `MORE` on a frame that fits is
rejected as malformed (`bad_length`); so is omitting it when required.

The server validates ID form (standard range or extended), DLC, and the
classic CAN limit of 8 bytes. Remote frames accept a DLC but no payload
bytes. Transmission is non-blocking from the client's perspective: an
accepted frame is handed to the link immediately, and completion is
reported asynchronously as a Tx-done `M_CAN_RECV` entry (see §3.7).

Completion matching uses the channel's one in-flight `(seq, id)` pair.
The loopback backend generates the STM32's ACK synchronously; the UART
backend will match the real ACK when it arrives.

### 3.5 `M_CAN_SUBSCRIBE` — register a receive filter

```
  client → can: M_CAN_SUBSCRIBE
    data[0]  chan
    data[1]  filter_id    CAN ID to match (IDE bit included)
    data[2]  filter_mask  1-bits must match; 0-bits are don't-care
    data[3]  sub_flags    bit 0 = also match RTR frames with this ID
                          bit 1 = push mode (§3.6)
                          bits 2:31 reserved

  can → client: M_CAN_DONE
    data[0]  ok       1 = registered, 0 = failed
    data[1]  sub_id   subscription id (0..3)
    data[2]  reason   on failure: 0 = invalid channel or filter table full
                       (§9.3 — the two cases share reason 0)
```

Matching rule: `(frame_id & filter_mask) == (filter_id & filter_mask)`
over the ID and IDE bits. Include `CAN_IDE` in the mask when standard and
extended frames with the same numeric ID must be distinguished.

A remote frame matches only a subscription whose `sub_flags` bit 0 is
set; data frames matching the ID are delivered to the same subscription.
Up to **4 subscriptions** per channel; they are OR'd, so a frame
matching multiple filters is delivered once.

### 3.6 Push vs. poll receive mode

**Poll mode** (`sub_flags` bit 1 = 0): the client calls `M_CAN_RECV` to
drain its queue. Each channel queues up to **16** frames; on overflow the
oldest frame is dropped, the channel's overrun counter is incremented,
and the overrun flag is set on the next `M_CAN_RECV`.

**Push mode** (`sub_flags` bit 1 = 1): the server sends an unsolicited
`M_CAN_RECV` when a matching frame arrives. At most one push is
outstanding per channel; the next matching frame is held until the client
acknowledges with:

```
  client → can: M_CAN_DONE
    data[0]  chan
```

The held frame is then delivered. Additional frames arriving while one is
held are dropped and counted as overruns. Push delivery is appropriate
for latency-sensitive signals; a client that cannot keep up should use
poll mode instead.

### 3.7 `M_CAN_RECV` — receive CAN frames

**Poll request** (client → can):

```
  data[0]  chan
  data[1]  max_frames   how many frames to drain in one call (clamped to 1..4)
```

**Data delivery** (can → client; poll reply or unsolicited push):

```
  data[0]  chan
  data[1]  can_id    §2.4 encoding; bit[31] set = Tx-done notification
                     (in that case bit[31] is the marker, not FD/BRS)
  data[2]  bits[7:0]   DLC
           bits[15:8]  seq (Tx-done: echoes the transmitted seq)
           bits[23:16] batch_count — number of M_CAN_RECV data messages
                       the client should drain from this poll (1..4)
           bit[24]     overrun — frames were dropped since the last RECV
           bit[25]     fd_brs  — CAN-FD BRS was set
           bit[26]     reserved (0)
           bits[31:27] reserved
  data[3..7]  first 20 payload bytes (little-endian words)
```

If the queue is empty, the server sends one `M_CAN_RECV` with
`can_id = 0`, `batch_count = 0`, and the overrun flag if frames were
dropped. An invalid channel returns `M_CAN_DONE` with reason
`invalid_chan` instead.

A poll may return up to `max_frames` frames. Every data message in the
batch carries the same `batch_count`; the client should read that many
`M_CAN_RECV` messages (plus any `M_CAN_RECV_CONT` messages belonging to
each). The server sends the batch back-to-back; it does not wait for a
new poll between frames.

Payloads longer than 20 bytes use `M_CAN_RECV_CONT` (§3.10).

**Tx-done entries.** A successfully transmitted frame is reported once
through the same Rx queue, with `data[1]` bit 31 set. `DLC` is 0, `seq`
echoes the request, and the CAN ID is the transmitted ID with the BRS
marker removed. A non-OK ACK does **not** produce a Tx-done entry; it
increments the error count and, for `ERROR_NOTIFY` channels, produces an
`M_CAN_ERROR` (arbitration lost → flag bit 7; bus-off abort → bus state
2 and a status push).

### 3.8 `M_CAN_UNSUBSCRIBE` — remove a filter

```
  client → can: M_CAN_UNSUBSCRIBE
    data[0]  chan
    data[1]  sub_id (from the M_CAN_DONE after SUBSCRIBE)

  can → client: M_CAN_DONE
    data[0]  ok  1 = removed, 0 = not found
```

### 3.9 `M_CAN_STATUS` / `M_CAN_GET_STATUS` — bus health

```
  client → can: M_CAN_GET_STATUS
    data[0]  chan   (0 = global; any other value must be an owned channel)

  can → client: M_CAN_STATUS  (reply, or unsolicited push on state change)
    data[0]  chan
    data[1]  bus_state    0 = error-active, 1 = error-passive,
                          2 = bus-off, 3 = stopped (not configured)
    data[2]  tx_err_cnt
    data[3]  rx_err_cnt
    data[4]  rx_frames    total received since CONFIG/RESET (wraps)
    data[5]  tx_frames    total transmitted since CONFIG/RESET
    data[6]  error_count  cumulative link/bus errors since CONFIG/RESET
    data[7]  overruns     global count of dropped Rx frames since
                          CONFIG/RESET
```

Channels opened with `ERROR_NOTIFY` receive an unsolicited
`M_CAN_STATUS` when the bus state changes (error-active → error-passive,
error-passive → bus-off, recovery). The push carries the recipient's own
channel handle in `data[0]`.

The per-channel overrun flag in `M_CAN_RECV` is edge-triggered: it is
reported once and cleared, while `data[7]` above is cumulative.

### 3.10 Long-frame continuation

CAN-FD payloads of 21..64 bytes (DLC 11..15) cannot fit in one Tanix
message. Continuations carry 24 bytes each:

```
  M_CAN_SEND_CONT = 0x090C   client → can, follows SEND with MORE=1
  M_CAN_RECV_CONT = 0x090D   can → client, follows RECV

  data[0]  chan
  data[1]  seq_offset  bits[7:0]  = seq
                       bits[15:8] = byte offset of this chunk
                       bit[16]    = MORE (1 if another chunk follows)
  data[2..7]  payload  up to 24 bytes
```

For a 64-byte frame the first `M_CAN_SEND` carries bytes 0..19 and two
continuations carry bytes 20..43 and 44..63. The final continuation
clears `MORE`. The server replies to each accepted fragment with
`M_CAN_DONE`; `data[3] = 1` means another fragment is expected, `0`
means the frame was handed to the link. A wrong sequence, wrong offset,
missing `MORE`, or a continuation without an open send returns
`M_CAN_DONE` with `ok = 0` and reason `bad_cont` (7) or `busy` (6).
`M_CAN_RECV_CONT` mirrors the same `seq_offset` layout and is emitted
immediately after its `M_CAN_RECV`.

### 3.11 `M_CAN_CONFIG` — configure the bus

The first successful CONFIG after startup or `M_CAN_RESET` establishes
the bus timing. A second CONFIG while the bus is configured is
**idempotent**: it returns the current `M_CAN_STATUS` and changes
nothing. Reset the link first to change timing.

```
  client → can: M_CAN_CONFIG
    data[0]  chan           (must be open with TX_ENABLE)
    data[1]  nominal_kbps   nominal bitrate in kbit/s (1..1000)
    data[2]  data_kbps      CAN-FD data bitrate in kbit/s
                            (0 = classic CAN; otherwise 1..8000)
    data[3]  mode_flags     bit 0 = loopback, bit 1 = listen-only,
                            bit 2 = fd_non_iso; all other bits reserved

  can → client: M_CAN_STATUS
    bus_state = 0 (error-active) on success,
                3 (stopped) on invalid parameters, invalid channel,
                or a channel without TX_ENABLE
```

Bus configuration is **TX_ENABLE-gated, not kernel-privileged**. Tanix
servers are trusted peers today; a dedicated CAN-management capability
would be the natural way to enforce a single bus owner on real hardware.

### 3.12 `M_CAN_RESET` — reset the link

```
  client → can: M_CAN_RESET
    data[0]  chan   (must be open with TX_ENABLE)

  can → client: M_CAN_DONE
    data[0]  ok
    data[1..3] reserved / 0
```

Reset clears the configured bitrate, bus state (→ stopped), all counters,
pending segmented sends, queued Rx batches, and push state, and drops the
wire decoder's partial frame. On the wire it emits `TYPE_RESET`; the
loopback backend resets only the server-side state. The next
`M_CAN_CONFIG` starts the bus again.

### 3.13 `M_CAN_ERROR` — error notification

```
  can → client (ERROR_NOTIFY channels only):
    data[0]  chan
    data[1]  error_flags   §2.5 bitmask (bit 7 = lost arbitration on a
                           failed Tx ACK)
    data[2]  tx_err_cnt
    data[3]  rx_err_cnt
    data[4]  bus_state
```

An error frame from the STM32 updates the global counters and is
forwarded to every open `ERROR_NOTIFY` channel. A bus-state transition
also triggers an `M_CAN_STATUS` push after the error notification.

---

## 4. Server resource limits

| Constant | Value | Meaning |
|----------|-------|---------|
| `MAX_CHANNELS` | 8 | Simultaneous open channels |
| `MAX_SUBS_PER_CHAN` | 4 | Filter subscriptions per channel |
| `CAN_RX_DEPTH` | 16 | Queued received frames per channel |
| `FIRST_CHUNK` | 20 | Payload bytes in the first SEND/RECV message |
| `CONT_CHUNK` | 24 | Payload bytes per continuation message |
| `CAN_MAX_DATA` | 64 | Maximum CAN-FD payload |

All state lives in fixed arrays; there is no heap. The current loopback
link transmits synchronously and keeps at most one segmented send in
flight per channel. There is no pending Tx queue: an accepted frame is
already on the link when `M_CAN_DONE` reports success. The UART backend
will need a real Tx queue (and may then use reason 2, `tx_full`).

---

## 5. Error handling summary

| Condition | Server action | Client notification |
|-----------|--------------|---------------------|
| Wire CRC/framing error | Discard the frame; resynchronise on the next SOF | None in this revision (the UART backend should count link errors) |
| STM32 status/error frame | Update counters and bus state | `M_CAN_ERROR` + `M_CAN_STATUS` to `ERROR_NOTIFY` channels |
| Bus-off | Reject sends with reason `bus_off`; keep the channel open | Status push; reset/reconfigure required |
| Malformed ID/DLC/length | Reject the send | `M_CAN_DONE`, reason `bad_length` |
| Continuation unavailable/busy | Reject the fragment | `M_CAN_DONE`, reason `busy`/`bad_cont` |
| Rx queue full | Drop the oldest frame, raise the channel overrun flag | Overrun bit on the next `M_CAN_RECV`; global count in STATUS |
| Push client not acknowledging | Hold one frame; drop further matches | Next push after the client's `M_CAN_DONE` ack |
| Client exits without CLOSE | Auto-close only when a later send to it fails | None; eight exited poll-only clients can exhaust the table |
| Non-OK Tx ACK | Increment error count; no Tx-done entry | `M_CAN_ERROR` (`ERROR_NOTIFY`); bus-off also forces state 2 |

The last two rows are known limitations of the cooperative, no-heap
design and the loopback backend; both are candidates for the hardware
bring-up work. §9 lists the remaining backend and ABI limitations.

---

## 6. ABI constants

The protocol constants live in `servers/libtanix-sys/src/abi.rs`:

```rust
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
pub const M_CAN_RESET:        u32 = 0x090E;
```

Open flags are `CAN_OPEN_TX_ENABLE` (bit 0) and
`CAN_OPEN_ERROR_NOTIFY` (bit 1). Frame IDs use `CAN_ID_MASK`,
`CAN_IDE`, `CAN_RTR`, and `CAN_BRS`. Bus states are
`CAN_BUS_ERROR_ACTIVE` (0), `CAN_BUS_ERROR_PASSIVE` (1), `CAN_BUS_OFF`
(2), and `CAN_BUS_STOPPED` (3). Send/continuation reasons are exposed as
`CAN_REASON_*`; see §3.4 for the current table.

The pure SLCAN codec and IPC state machine live in `servers/can-core`
(no syscalls, heap, or hardware dependency).  `servers/can/src/main.rs`
asserts at compile time that the core's mirrored constants match
`libtanix-sys`, and `cargo test -p tanix-can-core` (or `just test`) runs
the host tests covering malformed frames, continuation reassembly,
filters, overrun handling, and receive batching.

---

## 7. Integration sketch

A receive-only HMI client is the canonical consumer:

```
  CAN bus → STM32 → UART → [can server] → M_CAN_RECV → [hmi app]
                                                          ↓
                                        M_WM_FLUSH → [wm] → display
```

Typical flow:

1. `M_CAN_OPEN` with flags 0 (receive-only).
2. `M_CAN_SUBSCRIBE` to vehicle speed (e.g. ID `0x00C`, mask `0x7FF`)
   and engine RPM (e.g. ID `0x0C0`, mask `0x7FF`).
3. Poll `M_CAN_RECV` from the main loop, or subscribe in push mode for
   signals that must not wait for the next poll.
4. Decode the payload, update the gauge, and `M_WM_FLUSH` to composite.
5. `M_CAN_CLOSE` on shutdown.

The server is ID-agnostic; the exact IDs depend on the demo CAN network
on the Arduino VENTUNO Q.

`servers/can-demo` implements the transmit-side variant at boot: open
with `TX_ENABLE | ERROR_NOTIFY`, subscribe, configure 500 kbit/s
nominal / 2 Mbit/s data, send one classic frame, receive both the
loopback echo and the Tx-done entry, read global status, and close.

---

## 8. Hardware bring-up checklist

These are the questions that must be answered before the UART backend
can replace loopback. They are tracked in the per-board documents under
`docs/hardware/`:

1. **Physical UART mapping** — which QCS6490 GENI SE instance is wired to
   the Arduino header on Dragon Q6A and RUBIK Pi 3? Verify against the
   board schematic and confirm the pin mux.
2. **Flow control** — does the header expose RTS/CTS, or is it a bare
   two-wire link? If bare, the STM32 must buffer at least one maximum
   CAN-FD burst (64 bytes × 16 frames = 1 KiB) at 3 Mbit/s.
3. **STM32 firmware** — does the VENTUNO Q ship with SLCAN-binary, ASCII
   SLCAN, or a vendor CAN-over-UART protocol? Adopting an existing
   protocol may be preferable to reflashing.
4. **Timestamps** — should `M_CAN_RECV` carry a hardware receive
   timestamp for sensor fusion? A 32-bit microsecond value could use one
   of the reserved bits/words, but that is an ABI change.
5. **UDS / ISO 15765-2 reassembly** — multi-frame diagnostic transport
   is deliberately left to a separate `uds` server; the CAN server
   delivers raw frames.

---

## 9. Known limitations

These limitations are accepted for the current bring-up phase. They are
listed here explicitly so clients and integrators do not have to infer
them from the implementation.

### 9.1 The link backend is loopback-only

`servers/can` always constructs `LoopbackBackend` at boot. Every
transmitted frame is encoded with the real SLCAN-binary codec, decoded,
filtered, and delivered back to local subscribers, and the STM32's ACK is
synthesised. The IPC state machine, batching, long-frame continuations,
and status/error notifications are therefore exercised end to end, but
**no frame reaches a physical CAN bus**. Bus arbitration, real error
counters, and bus-off transitions are simulated from the loopback path,
not observed on a wire. CI relies on this: the boot tests run without CAN
hardware.

### 9.2 The GENI SE UART / STM32 backend is not implemented

The real link backend is still pending. Wiring it requires:

- the QCS6490 GENI SE UART instance and pin mux wired to the Arduino
  header (still TODO in `docs/hardware/DRAGON_Q6A.md` and
  `docs/hardware/RUBIK_PI_3.md`);
- a UART MMIO capability grant for the `can` server, matching the
  existing `dev`/`display` model;
- RX/TX pumps around `slcan::Decoder` and the encoder.

The VENTUNO Q's STM32 firmware is outside this repository, and its
protocol variant (SLCAN-binary, ASCII SLCAN, or vendor-specific) is not
yet confirmed. Until both sides land, `M_CAN_CONFIG` bitrates and
`mode_flags` update only server-side state, and ACK/status/error frames
are loopback-generated rather than received from an STM32. §1.2 and §8
track the remaining bring-up questions.

### 9.3 `M_CAN_SUBSCRIBE` shares failure reason `0`

A subscribe request returns `ok = 0, reason = 0` in two different cases:

- the channel handle is unknown or owned by another task; or
- the channel's four-entry filter table is already full.

Reason `0` is `CAN_REASON_INVALID_CHAN`; there is no distinct
`table_full` reason. A client cannot tell a stale/foreign handle from
filter exhaustion using the reply alone. Until a distinct reason is added
to the ABI, track the client's own active subscription count and
unsubscribe before retrying when it reaches four.

### 9.4 Channel handles wrap at `u32`

`M_CAN_OPEN` allocates handles from a `u32` counter (`next_chan` in
`servers/can-core/src/machine.rs`). The counter starts at 1, skips 0, and
skips any handle currently held by one of the eight live channels. The
collision check only covers live channels, so after `2^32 - 1` successful
opens the counter wraps and previously used handle values become
allocatable again. A stale handle from a closed channel can then alias a
new channel opened by the same task.

Reaching the wrap requires about 4.29 billion `M_CAN_OPEN` calls in a
single boot, so this is theoretical today. A 64-bit counter or a
generation field in the handle would remove the caveat.
