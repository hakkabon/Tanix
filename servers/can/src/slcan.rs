//! SLCAN-binary wire codec — Phase 26.
//!
//! Implements the frame format specified in `docs/CAN_PROTOCOL.md` §2:
//! the byte-level protocol spoken over the UART link between the QCS6490
//! host and the Arduino Venturo Q's STM32 co-processor.
//!
//!   SOF (0xAA) | type (1 B) | len (1 B) | payload (len B) | CRC16 (2 B)
//!
//! This module is pure: it encodes/decodes between byte buffers and typed
//! frame values, with no hardware dependency.  It is shared between the
//! QCS6490 side (this server) and, by spec, the STM32 firmware side.
//
// Phase 26 in progress: constants cover the full wire protocol; the
// loopback backend exercises DATA/CONFIG/RESET encoders and the full
// decoder, while the STM32-side ACK/STATUS/ERROR producers don't exist
// until the real link lands.
#![allow(dead_code)]

// ── Wire constants ───────────────────────────────────────────────────────────

/// Start-of-frame magic.  Resynchronisation is on SOF + valid length +
/// valid CRC, not on SOF alone.
pub const SOF: u8 = 0xAA;

/// Maximum payload bytes in any frame type (largest is DATA: 5 + 64 = 69).
pub const MAX_PAYLOAD: usize = 69;

/// Maximum total frame size on the wire: 3-byte header + payload + 2-byte CRC.
pub const MAX_FRAME: usize = 3 + MAX_PAYLOAD + 2;

// ── Frame type byte ──────────────────────────────────────────────────────────

// DIR bit (7): 0 = host→device, 1 = device→host.
const DIR_DEVICE_TO_HOST: u8 = 1 << 7;
// FD bit (6): 1 = CAN-FD frame (BRS set).
const FLAG_FD: u8 = 1 << 6;

// TYPE nibble (bits 3:0).
pub const TYPE_DATA: u8 = 0x0;
pub const TYPE_REMOTE: u8 = 0x1;
pub const TYPE_ERROR: u8 = 0x2;
pub const TYPE_STATUS: u8 = 0x3;
pub const TYPE_ACK: u8 = 0x4;
pub const TYPE_CONFIG: u8 = 0x5;
pub const TYPE_RESET: u8 = 0x6;

// ── CAN ID field encoding (payload offset 0, 4 bytes little-endian) ─────────

pub const CAN_ID_MASK: u32 = 0x1FFF_FFFF;
pub const CAN_IDE: u32 = 1 << 29; // extended (29-bit) frame
pub const CAN_RTR: u32 = 1 << 30; // remote frame

// ── DATA frame payload layout ────────────────────────────────────────────────

/// DATA payload: can_id (4) + dlc (1) + data (0..64) = 5..69 bytes.
pub const DATA_MAX_DATA: usize = 64;

/// CAN-FD DLC → byte count (ISO 11898-1).  Classic CAN: DLC == bytes (0..8).
pub const fn dlc_to_bytes(dlc: u8) -> usize {
    match dlc {
        0..=8 => dlc as usize,
        9 => 12,
        10 => 16,
        11 => 20,
        12 => 24,
        13 => 32,
        14 => 48,
        15 => 64,
        _ => 0,
    }
}

/// Byte count → nearest legal DLC (inverse of `dlc_to_bytes`).
pub const fn bytes_to_dlc(n: usize) -> u8 {
    match n {
        0..=8 => n as u8,
        9..=12 => 9,
        13..=16 => 10,
        17..=20 => 11,
        21..=24 => 12,
        25..=32 => 13,
        33..=48 => 14,
        _ => 15,
    }
}

// ── STATUS payload layout (device→host) ──────────────────────────────────────

pub const STATUS_LEN: usize = 15; // state, tx_err, rx_err, rx_cnt(4), tx_cnt(4), err_cnt(4)

// ── ACK payload layout (device→host) ─────────────────────────────────────────

pub const ACK_LEN: usize = 6; // can_id(4), seq(1), result(1)

pub const ACK_RESULT_OK: u8 = 0;
pub const ACK_RESULT_ARB_LOST: u8 = 1;
pub const ACK_RESULT_BUS_OFF: u8 = 2;

// ── CONFIG payload layout (host→device) ──────────────────────────────────────

pub const CONFIG_LEN: usize = 9; // nominal(4), data(4), mode(1)

// ── ERROR payload layout (device→host) ──────────────────────────────────────

pub const ERROR_LEN: usize = 4; // flags, tx_err, rx_err, bus_state

// ── CRC-16/CCITT-FALSE ──────────────────────────────────────────────────────

/// CRC-16/CCITT-FALSE (init 0xFFFF, poly 0x1021, no reflection) over
/// `type + len + payload`.  Excludes the SOF byte.
pub fn crc16(buf: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in buf {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

// ── Typed frame values ──────────────────────────────────────────────────────

/// A decoded frame off the wire (or one about to be encoded).
#[derive(Clone, Copy)]
pub enum Frame {
    /// CAN data frame (either direction).
    Data {
        /// CAN ID field (CAN_ID_MASK | CAN_IDE | CAN_RTR bits).
        can_id: u32,
        dlc: u8,
        /// Actual data bytes (len == dlc_to_bytes(dlc)).
        data: [u8; DATA_MAX_DATA],
        data_len: usize,
    },
    /// Bus error report (device→host).
    Error {
        flags: u8,
        tx_err: u8,
        rx_err: u8,
        bus_state: u8,
    },
    /// Status/heartbeat (device→host).
    Status {
        bus_state: u8,
        tx_err: u8,
        rx_err: u8,
        rx_frames: u32,
        tx_frames: u32,
        error_count: u32,
    },
    /// Tx acknowledgement (device→host).
    Ack {
        can_id: u32,
        seq: u8,
        result: u8,
    },
}

// ── Host→device encoders ────────────────────────────────────────────────────
//
// The host side never encodes Error/Status/Ack (those flow device→host);
// use `encode_data`, `encode_config` and `encode_reset` below.

/// Build a wire frame from a type nibble and payload.
// ── Decoder ─────────────────────────────────────────────────────────────────

/// Incremental decoder state for the receive side of the UART link.
///
/// Feed bytes with `feed`; the decoder collects a candidate frame starting
/// at SOF, validates length + CRC, and returns the decoded `Frame` when a
/// complete valid frame has been consumed.  Garbage bytes between frames
/// are skipped until the next SOF.
pub struct Decoder {
    buf: [u8; MAX_FRAME],
    fill: usize,
}

impl Decoder {
    pub const fn new() -> Self {
        Self { buf: [0; MAX_FRAME], fill: 0 }
    }

    /// Reset the decoder (e.g. after a link glitch).
    pub fn reset(&mut self) {
        self.fill = 0;
    }

    /// Feed one received byte.  Returns `Some(frame)` exactly once per
    /// complete, CRC-valid frame.
    pub fn feed(&mut self, b: u8) -> Option<Frame> {
        if self.fill == 0 {
            if b != SOF {
                return None; // inter-frame garbage — skip
            }
            self.buf[0] = b;
            self.fill = 1;
            return None;
        }

        // Header byte: type.  Reject device→host DIR bit 0? No — on the
        // host side we only ever accept DIR=1 (device→host) frames.
        if self.fill == 1 {
            if b & 0x80 == 0 {
                // DIR=0: a host→device frame echoed back or line noise.
                self.fill = 0;
                return None;
            }
            self.buf[1] = b;
            self.fill = 2;
            return None;
        }

        // Length byte.  A frame larger than MAX_FRAME-5 is invalid.
        if self.fill == 2 {
            if (b as usize) > MAX_PAYLOAD {
                self.fill = 0;
                return None;
            }
            self.buf[2] = b;
            self.fill = 3;
            return None;
        }

        let plen = self.buf[2] as usize;
        let total = 3 + plen + 2;
        if self.fill < total {
            self.buf[self.fill] = b;
            self.fill += 1;
            if self.fill < total {
                return None;
            }
        }

        // Complete: verify CRC over type+len+payload.
        let crc = crc16(&self.buf[1..3 + plen]);
        let wire_crc = ((self.buf[3 + plen] as u16) << 8) | self.buf[3 + plen + 1] as u16;
        let frame = if crc == wire_crc {
            decode_payload(self.buf[1] & 0x0F, plen, &self.buf[3..3 + plen])
        } else {
            None
        };
        self.fill = 0;
        frame
    }
}

/// Decode a validated frame body (type nibble + payload) into a `Frame`.
fn decode_payload(type_nibble: u8, plen: usize, p: &[u8]) -> Option<Frame> {
    match type_nibble {
        TYPE_DATA if plen >= 5 => {
            let can_id = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let dlc = p[4];
            let n = dlc_to_bytes(dlc);
            if 5 + n != plen {
                return None; // length/DLC mismatch
            }
            let mut data = [0u8; DATA_MAX_DATA];
            data[..n].copy_from_slice(&p[5..5 + n]);
            Some(Frame::Data { can_id, dlc, data, data_len: n })
        }
        TYPE_ERROR if plen == ERROR_LEN => Some(Frame::Error {
            flags: p[0],
            tx_err: p[1],
            rx_err: p[2],
            bus_state: p[3],
        }),
        TYPE_STATUS if plen == STATUS_LEN => Some(Frame::Status {
            bus_state: p[0],
            tx_err: p[1],
            rx_err: p[2],
            rx_frames: u32::from_le_bytes([p[3], p[4], p[5], p[6]]),
            tx_frames: u32::from_le_bytes([p[7], p[8], p[9], p[10]]),
            error_count: u32::from_le_bytes([p[11], p[12], p[13], p[14]]),
        }),
        TYPE_ACK if plen == ACK_LEN => Some(Frame::Ack {
            can_id: u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
            seq: p[4],
            result: p[5],
        }),
        _ => None,
    }
}

/// Build a CONFIG frame (host→device) into `out`; returns wire length.
pub fn encode_config(
    nominal_bitrate: u32,
    data_bitrate: u32,
    mode_flags: u8,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    let mut payload = [0u8; MAX_PAYLOAD];
    payload[..4].copy_from_slice(&nominal_bitrate.to_le_bytes());
    payload[4..8].copy_from_slice(&data_bitrate.to_le_bytes());
    payload[8] = mode_flags;
    out[0] = SOF;
    out[1] = TYPE_CONFIG; // DIR=0, FD=0
    out[2] = CONFIG_LEN as u8;
    out[3..3 + CONFIG_LEN].copy_from_slice(&payload[..CONFIG_LEN]);
    let crc = crc16(&out[1..3 + CONFIG_LEN]);
    out[3 + CONFIG_LEN] = (crc >> 8) as u8;
    out[3 + CONFIG_LEN + 1] = crc as u8;
    3 + CONFIG_LEN + 2
}

/// Build a RESET frame (host→device) into `out`; returns wire length.
pub fn encode_reset(out: &mut [u8; MAX_FRAME]) -> usize {
    out[0] = SOF;
    out[1] = TYPE_RESET;
    out[2] = 0;
    let crc = crc16(&out[1..3]);
    out[3] = (crc >> 8) as u8;
    out[4] = crc as u8;
    5
}

/// Build a DATA frame (host→device) into `out`; returns wire length or 0
/// on invalid input.  `can_id` uses the CAN_IDE/CAN_RTR encoding; the FD
/// bit in the type byte is set when `fd` is true.
pub fn encode_data(
    can_id: u32,
    dlc: u8,
    data: &[u8],
    fd: bool,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    let n = dlc_to_bytes(dlc);
    if data.len() != n {
        return 0;
    }
    let mut payload = [0u8; MAX_PAYLOAD];
    payload[..4].copy_from_slice(&can_id.to_le_bytes());
    payload[4] = dlc;
    payload[5..5 + n].copy_from_slice(data);
    let type_byte = TYPE_DATA | if fd { FLAG_FD } else { 0 };
    out[0] = SOF;
    out[1] = type_byte; // DIR=0 (host→device)
    out[2] = (5 + n) as u8;
    out[3..3 + 5 + n].copy_from_slice(&payload[..5 + n]);
    let crc = crc16(&out[1..3 + 5 + n]);
    out[3 + 5 + n] = (crc >> 8) as u8;
    out[3 + 5 + n + 1] = crc as u8;
    3 + 5 + n + 2
}
