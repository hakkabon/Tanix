//! SLCAN-binary wire codec.
//!
//! Implements the frame format specified in `docs/CAN_PROTOCOL.md` §2:
//! the byte-level protocol spoken over the UART link between the QCS6490
//! host and the Arduino VENTUNO Q's STM32 co-processor.
//!
//!   SOF (0xAA) | type (1 B) | len (1 B) | payload (len B) | CRC16 (2 B)
//!
//! This module is pure: it encodes/decodes between byte buffers and typed
//! frame values, with no hardware dependency.  It is shared between the
//! QCS6490 side (this server) and, by spec, the STM32 firmware side.
//!
//! The decoder accepts both directions.  A real UART host normally sees
//! only device→host frames, but the loopback backend feeds the encoder's
//! host→device output straight back into the decoder, and a bidirectional
//! codec is also what a protocol analyser or the STM32 side needs.
#![allow(dead_code)] // device-side encoders are exercised by the boot self-test

// ── Wire constants ───────────────────────────────────────────────────────────

/// Start-of-frame magic.  Resynchronisation is on SOF + valid length +
/// valid CRC, not on SOF alone.
pub const SOF: u8 = 0xAA;

/// Maximum payload bytes in any frame type (largest is DATA: 5 + 64 = 69).
pub const MAX_PAYLOAD: usize = 69;

/// Maximum total frame size on the wire: 3-byte header + payload + 2-byte CRC.
pub const MAX_FRAME: usize = 3 + MAX_PAYLOAD + 2;

// ── Frame type byte ──────────────────────────────────────────────────────────

/// DIR bit (7): 0 = host→device, 1 = device→host.
pub const DIR_DEVICE_TO_HOST: u8 = 1 << 7;
/// DIR bit (7): 0 = host→device.
pub const DIR_HOST_TO_DEVICE: u8 = 0;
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

/// Validate the ID portion of a wire/ID field: bit 31 reserved, and a
/// standard frame must not carry bits above the 11-bit identifier.
const fn valid_id(can_id: u32) -> bool {
    if can_id & (1 << 31) != 0 {
        return false;
    }
    can_id & CAN_IDE != 0 || can_id & CAN_ID_MASK <= 0x7FF
}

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

// ── ERROR payload layout (device→host) ───────────────────────────────────────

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// CAN data frame (either direction).  Remote frames carry `CAN_RTR`
    /// in `can_id` and have an empty payload.
    Data {
        /// CAN ID field (CAN_ID_MASK | CAN_IDE | CAN_RTR bits).
        can_id: u32,
        dlc: u8,
        /// Actual data bytes (len == dlc_to_bytes(dlc) for data frames).
        data: [u8; DATA_MAX_DATA],
        data_len: usize,
        /// CAN-FD / BRS flag from the type byte.
        fd: bool,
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
    Ack { can_id: u32, seq: u8, result: u8 },
}

// ── Encoders ────────────────────────────────────────────────────────────────

/// Assemble a complete frame from a pre-validated type byte and payload.
fn encode_frame(type_byte: u8, payload: &[u8], out: &mut [u8; MAX_FRAME]) -> usize {
    if payload.len() > MAX_PAYLOAD {
        return 0;
    }
    let len = payload.len();
    out[0] = SOF;
    out[1] = type_byte;
    out[2] = len as u8;
    out[3..3 + len].copy_from_slice(payload);
    let crc = crc16(&out[1..3 + len]);
    // CRC is transmitted big-endian (high byte first), matching the C
    // reference implementation in the protocol document.
    out[3 + len] = (crc >> 8) as u8;
    out[3 + len + 1] = crc as u8;
    3 + len + 2
}

/// Build a CONFIG frame (host→device) into `out`; returns wire length.
pub fn encode_config(
    nominal_bitrate: u32,
    data_bitrate: u32,
    mode_flags: u8,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    let mut payload = [0u8; CONFIG_LEN];
    payload[..4].copy_from_slice(&nominal_bitrate.to_le_bytes());
    payload[4..8].copy_from_slice(&data_bitrate.to_le_bytes());
    payload[8] = mode_flags;
    encode_frame(DIR_HOST_TO_DEVICE | TYPE_CONFIG, &payload, out)
}

/// Build a RESET frame (host→device) into `out`; returns wire length.
pub fn encode_reset(out: &mut [u8; MAX_FRAME]) -> usize {
    encode_frame(DIR_HOST_TO_DEVICE | TYPE_RESET, &[], out)
}

/// Build a DATA or REMOTE frame (host→device) into `out`; returns wire
/// length or 0 on invalid input.  `can_id` uses the CAN_IDE/CAN_RTR
/// encoding; the FD bit in the type byte is set when `fd` is true.
///
/// Remote frames carry `CAN_RTR` and must have an empty `data` slice; the
/// DLC still conveys the requested length.  Classic data frames are limited
/// to 8 bytes, CAN-FD frames to 64.
pub fn encode_data(
    can_id: u32,
    dlc: u8,
    data: &[u8],
    fd: bool,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    // Bit 31 is reserved in the wire ID field; callers pass the IPC ID with
    // the FD/BRS marker stripped.
    if can_id & (1 << 31) != 0 || !valid_id(can_id) {
        return 0;
    }
    let n = dlc_to_bytes(dlc);
    if dlc > 15 || (!fd && n > 8) {
        return 0;
    }

    let mut payload = [0u8; MAX_PAYLOAD];
    payload[..4].copy_from_slice(&can_id.to_le_bytes());
    payload[4] = dlc;

    let (type_byte, payload_len) = if can_id & CAN_RTR != 0 {
        if !data.is_empty() {
            return 0;
        }
        let ty = TYPE_REMOTE | if fd { FLAG_FD } else { 0 };
        (ty, 5)
    } else {
        if data.len() != n {
            return 0;
        }
        payload[5..5 + n].copy_from_slice(data);
        let ty = TYPE_DATA | if fd { FLAG_FD } else { 0 };
        (ty, 5 + n)
    };

    encode_frame(DIR_HOST_TO_DEVICE | type_byte, &payload[..payload_len], out)
}

/// Build an ERROR frame (device→host) into `out`; returns wire length.
pub fn encode_error(
    flags: u8,
    tx_err: u8,
    rx_err: u8,
    bus_state: u8,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    let payload = [flags, tx_err, rx_err, bus_state];
    encode_frame(DIR_DEVICE_TO_HOST | TYPE_ERROR, &payload, out)
}

/// Build a STATUS frame (device→host) into `out`; returns wire length.
pub fn encode_status(
    bus_state: u8,
    tx_err: u8,
    rx_err: u8,
    rx_frames: u32,
    tx_frames: u32,
    error_count: u32,
    out: &mut [u8; MAX_FRAME],
) -> usize {
    let mut payload = [0u8; STATUS_LEN];
    payload[0] = bus_state;
    payload[1] = tx_err;
    payload[2] = rx_err;
    payload[3..7].copy_from_slice(&rx_frames.to_le_bytes());
    payload[7..11].copy_from_slice(&tx_frames.to_le_bytes());
    payload[11..15].copy_from_slice(&error_count.to_le_bytes());
    encode_frame(DIR_DEVICE_TO_HOST | TYPE_STATUS, &payload, out)
}

/// Build an ACK frame (device→host) into `out`; returns wire length.
pub fn encode_ack(can_id: u32, seq: u8, result: u8, out: &mut [u8; MAX_FRAME]) -> usize {
    let mut payload = [0u8; ACK_LEN];
    payload[..4].copy_from_slice(&can_id.to_le_bytes());
    payload[4] = seq;
    payload[5] = result;
    encode_frame(DIR_DEVICE_TO_HOST | TYPE_ACK, &payload, out)
}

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
        Self {
            buf: [0; MAX_FRAME],
            fill: 0,
        }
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

        // Header byte: type + direction + FD.  Both directions are accepted
        // because the same codec is used for loopback and by both link ends.
        if self.fill == 1 {
            self.buf[1] = b;
            self.fill = 2;
            return None;
        }

        // Length byte.  A frame larger than MAX_PAYLOAD is invalid.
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
            decode_payload(self.buf[1], plen, &self.buf[3..3 + plen])
        } else {
            None
        };
        self.fill = 0;
        frame
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode a validated frame body (type byte + payload) into a `Frame`.
fn decode_payload(type_byte: u8, plen: usize, p: &[u8]) -> Option<Frame> {
    let type_nibble = type_byte & 0x0F;
    let fd = type_byte & FLAG_FD != 0;
    match type_nibble {
        TYPE_DATA if plen >= 5 => decode_can_payload(fd, false, plen, p),
        TYPE_REMOTE if plen >= 5 => decode_can_payload(fd, true, plen, p),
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

fn decode_can_payload(fd: bool, remote: bool, plen: usize, p: &[u8]) -> Option<Frame> {
    let mut can_id = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
    if !valid_id(can_id) {
        return None;
    }
    if !remote && can_id & CAN_RTR != 0 {
        return None; // DATA frames must not carry the RTR flag
    }
    let dlc = p[4];
    if dlc > 15 || (!fd && dlc > 8) {
        return None;
    }

    let mut data = [0u8; DATA_MAX_DATA];
    let data_len = if remote {
        if plen != 5 {
            return None; // remote frames carry no data bytes
        }
        can_id |= CAN_RTR;
        0
    } else {
        let n = dlc_to_bytes(dlc);
        if 5 + n != plen {
            return None; // length/DLC mismatch
        }
        data[..n].copy_from_slice(&p[5..5 + n]);
        n
    };

    Some(Frame::Data {
        can_id,
        dlc,
        data,
        data_len,
        fd,
    })
}

// ── Boot / host self-test ───────────────────────────────────────────────────

/// Decode a complete byte slice with a fresh decoder.
pub fn decode_once(bytes: &[u8]) -> Option<Frame> {
    let mut dec = Decoder::new();
    let mut got = None;
    for &b in bytes {
        if let Some(f) = dec.feed(b) {
            got = Some(f);
        }
    }
    got
}

/// Codec self-test: classic and 64-byte CAN-FD data frames, ACK/STATUS/ERROR
/// device frames, and CRC rejection.  Called at boot by the CAN server and
/// reused as a host unit test.
pub fn self_test() -> bool {
    use crate::abi::CAN_IDE;

    let mut ok = true;

    // Classic 8-byte data frame, standard ID.
    let data = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let mut wire = [0u8; MAX_FRAME];
    let n = encode_data(0x0C0, 8, &data, false, &mut wire);
    match decode_once(&wire[..n]) {
        Some(Frame::Data {
            can_id,
            dlc,
            data: rdata,
            data_len,
            fd,
        }) => {
            ok &= can_id == 0x0C0 && dlc == 8 && data_len == 8 && !fd && rdata[..8] == data;
        }
        _ => ok = false,
    }

    // Maximum CAN-FD frame: 64-byte payload, extended ID, FD/BRS flag.
    let mut fd_data = [0u8; 64];
    for (i, b) in fd_data.iter_mut().enumerate() {
        *b = i as u8;
    }
    let n = encode_data(CAN_IDE | 0x1AB_CDE, 15, &fd_data, true, &mut wire);
    match decode_once(&wire[..n]) {
        Some(Frame::Data {
            can_id,
            dlc,
            data: rdata,
            data_len,
            fd,
        }) => {
            ok &= can_id == (CAN_IDE | 0x1AB_CDE)
                && dlc == 15
                && data_len == 64
                && fd
                && rdata[..64] == fd_data;
        }
        _ => ok = false,
    }

    // Device→host frame decoders used by the real UART path.
    let n = encode_ack(0x0C0, 7, ACK_RESULT_OK, &mut wire);
    match decode_once(&wire[..n]) {
        Some(Frame::Ack {
            can_id,
            seq,
            result,
        }) => {
            ok &= can_id == 0x0C0 && seq == 7 && result == ACK_RESULT_OK;
        }
        _ => ok = false,
    }
    let n = encode_status(0, 1, 2, 3, 4, 5, &mut wire);
    match decode_once(&wire[..n]) {
        Some(Frame::Status {
            bus_state,
            tx_err,
            rx_err,
            rx_frames,
            tx_frames,
            error_count,
        }) => {
            ok &= bus_state == 0
                && tx_err == 1
                && rx_err == 2
                && rx_frames == 3
                && tx_frames == 4
                && error_count == 5;
        }
        _ => ok = false,
    }
    let n = encode_error(0x81, 9, 10, 2, &mut wire);
    match decode_once(&wire[..n]) {
        Some(Frame::Error {
            flags,
            tx_err,
            rx_err,
            bus_state,
        }) => {
            ok &= flags == 0x81 && tx_err == 9 && rx_err == 10 && bus_state == 2;
        }
        _ => ok = false,
    }

    // CRC corruption check: flip one payload bit, expect a decode failure.
    let n = encode_data(0x0C0, 8, &data, false, &mut wire);
    let mut bad = wire;
    bad[4] ^= 0x01;
    let corrupted_ok = decode_once(&bad[..n]).is_none();

    ok && corrupted_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn decode_all(dec: &mut Decoder, bytes: &[u8]) -> Vec<Frame> {
        let mut out = Vec::new();
        for &b in bytes {
            if let Some(f) = dec.feed(b) {
                out.push(f);
            }
        }
        out
    }

    /// Encode an arbitrary (possibly malformed) frame body with a valid CRC.
    fn raw(type_byte: u8, payload: &[u8]) -> Vec<u8> {
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_frame(type_byte, payload, &mut wire);
        wire[..n].to_vec()
    }

    fn can_payload(can_id: u32, dlc: u8, data: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&can_id.to_le_bytes());
        p.push(dlc);
        p.extend_from_slice(data);
        p
    }

    #[test]
    fn crc_matches_ccitt_false_reference_vector() {
        // CRC-16/CCITT-FALSE check value for "123456789".
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn dlc_and_byte_counts_round_trip() {
        let table = [
            (0, 0),
            (1, 1),
            (8, 8),
            (9, 12),
            (10, 16),
            (11, 20),
            (12, 24),
            (13, 32),
            (14, 48),
            (15, 64),
        ];
        for (dlc, bytes) in table {
            assert_eq!(dlc_to_bytes(dlc), bytes, "dlc {dlc}");
            assert_eq!(bytes_to_dlc(bytes), dlc, "bytes {bytes}");
        }
        assert_eq!(dlc_to_bytes(16), 0);
        assert_eq!(bytes_to_dlc(9), 9);
        assert_eq!(bytes_to_dlc(64), 15);
    }

    #[test]
    fn classic_data_frame_round_trip() {
        let data = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(0x0C0, 8, &data, false, &mut wire);

        assert_eq!(n, 3 + 5 + 8 + 2);
        assert_eq!(wire[0], SOF);
        assert_eq!(wire[1], DIR_HOST_TO_DEVICE | TYPE_DATA);
        assert_eq!(wire[2], 13);
        assert_eq!(
            decode_once(&wire[..n]),
            Some(Frame::Data {
                can_id: 0x0C0,
                dlc: 8,
                data: {
                    let mut d = [0u8; DATA_MAX_DATA];
                    d[..8].copy_from_slice(&data);
                    d
                },
                data_len: 8,
                fd: false,
            })
        );
    }

    #[test]
    fn extended_fd_frame_round_trip() {
        let mut data = [0u8; 64];
        for (i, b) in data.iter_mut().enumerate() {
            *b = i as u8;
        }
        let id = CAN_IDE | 0x1AB_CDE;
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(id, 15, &data, true, &mut wire);
        assert_eq!(wire[1], DIR_HOST_TO_DEVICE | FLAG_FD | TYPE_DATA);
        assert_eq!(wire[2], 5 + 64);

        match decode_once(&wire[..n]) {
            Some(Frame::Data {
                can_id,
                dlc,
                data: got,
                data_len,
                fd,
            }) => {
                assert_eq!(can_id, id);
                assert_eq!(dlc, 15);
                assert_eq!(data_len, 64);
                assert!(fd);
                assert_eq!(&got[..], &data[..]);
            }
            other => panic!("unexpected decode: {other:?}"),
        }
    }

    #[test]
    fn remote_frame_round_trip() {
        let id = CAN_IDE | 0x123 | CAN_RTR;
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(id, 4, &[], false, &mut wire);
        assert_eq!(wire[1], DIR_HOST_TO_DEVICE | TYPE_REMOTE);
        assert_eq!(
            decode_once(&wire[..n]),
            Some(Frame::Data {
                can_id: id,
                dlc: 4,
                data: [0u8; DATA_MAX_DATA],
                data_len: 0,
                fd: false,
            })
        );
    }

    #[test]
    fn device_frames_round_trip() {
        let mut wire = [0u8; MAX_FRAME];

        let n = encode_ack(0x0C0, 7, ACK_RESULT_BUS_OFF, &mut wire);
        assert_eq!(
            decode_once(&wire[..n]),
            Some(Frame::Ack {
                can_id: 0x0C0,
                seq: 7,
                result: ACK_RESULT_BUS_OFF,
            })
        );

        let n = encode_status(2, 9, 10, 11, 12, 13, &mut wire);
        assert_eq!(
            decode_once(&wire[..n]),
            Some(Frame::Status {
                bus_state: 2,
                tx_err: 9,
                rx_err: 10,
                rx_frames: 11,
                tx_frames: 12,
                error_count: 13,
            })
        );

        let n = encode_error(0x81, 3, 4, 1, &mut wire);
        assert_eq!(
            decode_once(&wire[..n]),
            Some(Frame::Error {
                flags: 0x81,
                tx_err: 3,
                rx_err: 4,
                bus_state: 1,
            })
        );

        let n = encode_config(500_000, 2_000_000, 0b101, &mut wire);
        assert_eq!(decode_once(&wire[..n]), None); // host→device config is not decoded

        let n = encode_reset(&mut wire);
        assert_eq!(n, 5);
        assert_eq!(decode_once(&wire[..n]), None);
    }

    #[test]
    fn encoder_rejects_invalid_input() {
        let mut wire = [0u8; MAX_FRAME];

        // Reserved ID bit.
        assert_eq!(encode_data(1 << 31, 0, &[], false, &mut wire), 0);
        // Standard frame with more than 11 ID bits.
        assert_eq!(encode_data(0x800, 0, &[], false, &mut wire), 0);
        // DLC out of range.
        assert_eq!(encode_data(0x100, 16, &[], true, &mut wire), 0);
        // Classic frame with an FD-length DLC.
        assert_eq!(encode_data(0x100, 9, &[0; 12], false, &mut wire), 0);
        // Data length must match the DLC byte count.
        assert_eq!(encode_data(0x100, 8, &[0; 7], false, &mut wire), 0);
        assert_eq!(encode_data(0x100, 2, &[0; 3], false, &mut wire), 0);
        // Remote frames carry no payload bytes.
        assert_eq!(encode_data(0x100 | CAN_RTR, 0, &[1], false, &mut wire), 0);
        // A 64-byte FD frame needs all 64 bytes.
        assert_eq!(encode_data(0x100, 15, &[0; 63], true, &mut wire), 0);
    }

    #[test]
    fn decoder_rejects_bad_crc() {
        let data = [1, 2, 3, 4];
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(0x123, 4, &data, false, &mut wire);
        wire[n - 1] ^= 0x01;
        assert_eq!(decode_once(&wire[..n]), None);
    }

    #[test]
    fn decoder_rejects_oversized_length_header() {
        let mut dec = Decoder::new();
        assert_eq!(dec.feed(SOF), None);
        assert_eq!(dec.feed(DIR_HOST_TO_DEVICE | TYPE_DATA), None);
        assert_eq!(dec.feed(MAX_PAYLOAD as u8 + 1), None);

        // The decoder must resynchronise on the next SOF.
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(0x100, 1, &[0x42], false, &mut wire);
        let frames = decode_all(&mut dec, &wire[..n]);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn decoder_skips_inter_frame_garbage() {
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(0x0C0, 8, &[0; 8], false, &mut wire);

        let mut dec = Decoder::new();
        assert_eq!(dec.feed(0x00), None);
        assert_eq!(dec.feed(0x55), None);
        assert_eq!(dec.feed(0xFF), None);
        let frames = decode_all(&mut dec, &wire[..n]);
        assert!(matches!(
            frames.as_slice(),
            [Frame::Data { can_id: 0x0C0, .. }]
        ));
    }

    #[test]
    fn decoder_resynchronises_after_corruption() {
        let mut good = [0u8; MAX_FRAME];
        let n = encode_data(0x0C0, 2, &[7, 8], false, &mut good);

        let mut bad = good;
        bad[4] ^= 0x80;

        let mut stream = Vec::new();
        stream.extend_from_slice(&bad[..n]);
        stream.extend_from_slice(&good[..n]);

        let frames = decode_all(&mut Decoder::new(), &stream);
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            &frames[0],
            Frame::Data {
                can_id: 0x0C0,
                data_len: 2,
                ..
            }
        ));
    }

    #[test]
    fn reset_discards_a_partial_frame() {
        let mut wire = [0u8; MAX_FRAME];
        let n = encode_data(0x321, 8, &[9; 8], false, &mut wire);

        let mut dec = Decoder::new();
        for &b in &wire[..n / 2] {
            assert_eq!(dec.feed(b), None);
        }
        dec.reset();
        let frames = decode_all(&mut dec, &wire[..n]);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn decoder_handles_back_to_back_frames_and_sof_in_payload() {
        let mut a = [0u8; MAX_FRAME];
        let an = encode_data(0x101, 4, &[SOF, SOF, 0xAA, 0x55], false, &mut a);
        let mut b = [0u8; MAX_FRAME];
        let bn = encode_ack(0x101, 3, ACK_RESULT_OK, &mut b);

        let mut stream = Vec::new();
        stream.extend_from_slice(&a[..an]);
        stream.extend_from_slice(&b[..bn]);

        let frames = decode_all(&mut Decoder::new(), &stream);
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            &frames[0],
            Frame::Data {
                can_id: 0x101,
                data_len: 4,
                ..
            }
        ));
        assert!(matches!(
            &frames[1],
            Frame::Ack {
                can_id: 0x101,
                seq: 3,
                ..
            }
        ));
    }

    #[test]
    fn decoder_rejects_malformed_can_payloads() {
        // Standard frame with more than 11 ID bits.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(0x800, 0, &[])
            )),
            None
        );
        // Reserved ID bit.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(1 << 31, 0, &[])
            )),
            None
        );
        // DATA frame carrying the RTR marker.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(0x100 | CAN_RTR, 0, &[])
            )),
            None
        );
        // Remote frame with payload bytes.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_REMOTE,
                &can_payload(0x100, 2, &[1, 2])
            )),
            None
        );
        // Classic frame with an FD-length DLC.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(0x100, 9, &[0; 12])
            )),
            None
        );
        // DLC byte count does not match the payload length.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(0x100, 2, &[0xAA])
            )),
            None
        );
        // DLC > 15.
        assert_eq!(
            decode_once(&raw(
                DIR_HOST_TO_DEVICE | TYPE_DATA,
                &can_payload(0x100, 16, &[])
            )),
            None
        );
    }

    #[test]
    fn decoder_rejects_malformed_device_payloads() {
        assert_eq!(
            decode_once(&raw(DIR_DEVICE_TO_HOST | TYPE_ACK, &[0; ACK_LEN - 1])),
            None
        );
        assert_eq!(
            decode_once(&raw(DIR_DEVICE_TO_HOST | TYPE_ERROR, &[0; ERROR_LEN - 1])),
            None
        );
        assert_eq!(
            decode_once(&raw(DIR_DEVICE_TO_HOST | TYPE_STATUS, &[0; STATUS_LEN - 1])),
            None
        );
        // Unknown / unsupported type nibble.
        assert_eq!(
            decode_once(&raw(DIR_DEVICE_TO_HOST | TYPE_CONFIG, &[])),
            None
        );
    }

    #[test]
    fn codec_self_test_passes() {
        assert!(self_test());
    }
}
