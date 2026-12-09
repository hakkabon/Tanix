//! CAN server (`can`) — Phase 26.
//!
//! Bridges the UART link to the Arduino Venturo Q's STM32 co-processor
//! (SLCAN-binary wire format, `docs/CAN_PROTOCOL.md`) and exposes a
//! subscription-based IPC interface (`M_CAN_*`) to Tanix servers and
//! apps.
//!
//! Minix-style: this server is the *only* owner of the CAN link; every
//! client speaks `M_CAN_*` over IPC.  Channels carry per-client filter
//! sets; frames matching any of a channel's subscriptions are delivered
//! to that channel's Rx queue (poll mode) or pushed asynchronously
//! (push mode, throttled to one outstanding delivery per channel).
//!
//! ## Link backends
//!
//! `LoopbackBackend` (default until the Phase 26 hardware lands) echoes
//! every transmitted frame back as a received frame after the server-side
//! round trip — this exercises the full encode → wire → decode → filter
//! → deliver pipeline without any hardware, and is what CI boots against.
//!
//! `UartBackend` is the real-hardware path: a GENI SE UART at the base
//! published in BootInfo/machine tables.  It is a stub until the
//! Dragon Q6A / Arduino Venturo Q wiring is confirmed (see the open
//! questions in `docs/CAN_PROTOCOL.md` §8).

#![no_std]
#![no_main]
// Phase 26 in progress: the SLCAN wire constants and the Tx-side queue
// cover the full protocol surface; not every path is exercised by the
// loopback backend yet.
#![allow(dead_code)]

mod slcan;

use slcan::{dlc_to_bytes, Decoder, Frame as WireFrame};
use tanix_libsys::abi::{
    BootInfo, Message, M_ANY, CAN_BRS, CAN_BUS_ERROR_ACTIVE, CAN_BUS_STOPPED, M_CAN_CLOSE,
    M_CAN_CONFIG, M_CAN_DONE, M_CAN_GET_STATUS, CAN_IDE, CAN_ID_MASK, M_CAN_OPEN,
    M_CAN_OPEN_REPLY, CAN_OPEN_TX_ENABLE, CAN_RTR, M_CAN_RECV, M_CAN_SEND, M_CAN_STATUS,
    M_CAN_SUBSCRIBE, M_CAN_UNSUBSCRIBE,
};
use tanix_libsys::sys;

// ── Resource limits (fixed tables, no heap) ─────────────────────────────────

/// Simultaneous open channels.
const MAX_CHANNELS: usize = 8;
/// Filter subscriptions per channel.
const MAX_SUBS_PER_CHAN: usize = 4;
/// Rx frame queue depth per channel (poll mode).
const CAN_RX_DEPTH: usize = 16;
/// Tx queue depth (shared across all channels).
const CAN_TX_DEPTH: usize = 16;

// ── Channel / subscription state ────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Sub {
    /// CAN ID to match (includes IDE bit).
    filter_id: u32,
    /// 1-bits must match; 0-bits don't care.
    filter_mask: u32,
    /// True = push mode (unsolicited delivery).
    push: bool,
    active: bool,
}

impl Sub {
    const fn empty() -> Self {
        Self { filter_id: 0, filter_mask: 0, push: false, active: false }
    }

    fn matches(&self, can_id: u32) -> bool {
        (can_id & self.filter_mask) == (self.filter_id & self.filter_mask)
    }
}

/// One queued received frame (per channel Rx queue).
#[derive(Clone, Copy)]
struct RxSlot {
    can_id: u32,
    dlc: u8,
    seq: u8,
    data: [u8; 20],
    data_len: usize,
    /// Set for Tx-done notifications (can_id carries BRS bit 31).
    tx_done: bool,
}

impl RxSlot {
    const fn empty() -> Self {
        Self { can_id: 0, dlc: 0, seq: 0, data: [0; 20], data_len: 0, tx_done: false }
    }
}

#[derive(Clone, Copy)]
struct Channel {
    /// Non-zero when open.
    chan: u32,
    /// Owning task id (stamped by the kernel in Message.src).
    owner: u32,
    tx_enabled: bool,
    subs: [Sub; MAX_SUBS_PER_CHAN],
    /// Rx ring (poll mode): frames matching any sub.
    rx: [RxSlot; CAN_RX_DEPTH],
    rx_head: usize,
    rx_count: usize,
    /// Frames dropped because the ring was full.
    overruns: u32,
    /// One outstanding push (push mode throttle).
    push_pending: bool,
}

impl Channel {
    const fn empty() -> Self {
        Self {
            chan: 0,
            owner: 0,
            tx_enabled: false,
            subs: [Sub::empty(); MAX_SUBS_PER_CHAN],
            rx: [RxSlot::empty(); CAN_RX_DEPTH],
            rx_head: 0,
            rx_count: 0,
            overruns: 0,
            push_pending: false,
        }
    }

    fn any_sub_matches(&self, can_id: u32) -> bool {
        self.subs.iter().any(|s| s.active && s.matches(can_id))
    }

    /// Push a frame into the Rx ring; drops the oldest and counts the
    /// overrun when full.
    fn enqueue_rx(&mut self, slot: RxSlot) {
        if self.rx_count == CAN_RX_DEPTH {
            // Drop the oldest.
            self.rx_head = (self.rx_head + 1) % CAN_RX_DEPTH;
            self.rx_count -= 1;
            self.overruns = self.overruns.wrapping_add(1);
        }
        let idx = (self.rx_head + self.rx_count) % CAN_RX_DEPTH;
        self.rx[idx] = slot;
        self.rx_count += 1;
    }

    fn dequeue_rx(&mut self) -> Option<RxSlot> {
        if self.rx_count == 0 {
            return None;
        }
        let s = self.rx[self.rx_head];
        self.rx_head = (self.rx_head + 1) % CAN_RX_DEPTH;
        self.rx_count -= 1;
        Some(s)
    }
}

// ── Server state ────────────────────────────────────────────────────────────

struct State {
    channels: [Channel; MAX_CHANNELS],
    next_chan: u32,
    /// True once a valid M_CAN_CONFIG has been applied (reset by RESET).
    configured: bool,
    nominal_kbps: u32,
    data_kbps: u32,
    /// Global counters (from the device STATUS frames or loopback bookkeeping).
    rx_frames: u32,
    tx_frames: u32,
    error_count: u32,
    overruns: u32,
    bus_state: u32,
    /// Wire decoder for the receive direction of the link.
    decoder: Decoder,
    /// Loopback backing store for encode/decode round trips.
    loop_tx: [u8; slcan::MAX_FRAME],
}

// The single static instance (single-threaded cooperative server).
static mut STATE: Option<State> = None;

fn state() -> &'static mut State {
    // `addr_of_mut!` avoids creating a reference to the mutable static
    // (static_mut_refs); the Option's as_mut is the only borrow taken.
    unsafe { (*core::ptr::addr_of_mut!(STATE)).as_mut().unwrap() }
}

// ── Link backend ───────────────────────────────────────────────────────────
//
// LoopbackBackend: encodes the Tx frame, immediately decodes it, and
// delivers it to matching channels as a received frame.  This exercises
// the full pipeline: M_CAN_SEND → encode_data → Decoder::feed → filter →
// Rx queue → M_CAN_RECV.

/// Build an RxSlot from decoded frame data (payload truncated to 20 B,
/// the single-message limit — DLC > 10 needs M_CAN_RECV_CONT, future work).
fn slot_from_frame(can_id: u32, dlc: u8, seq: u8, data: &[u8], tx_done: bool) -> RxSlot {
    let c = data.len().min(20);
    let mut s = RxSlot::empty();
    s.can_id = can_id;
    s.dlc = dlc;
    s.seq = seq;
    s.data_len = c;
    s.data[..c].copy_from_slice(&data[..c]);
    s.tx_done = tx_done;
    s
}

/// Run one frame through the loopback path: encode, decode, deliver.
fn loopback_frame(can_id: u32, dlc: u8, data: &[u8], seq: u8) {
    let st = state();
    let n = dlc_to_bytes(dlc);
    if data.len() < n {
        return;
    }
    let fd = can_id & CAN_BRS != 0;
    let id_field = can_id & (CAN_ID_MASK | CAN_IDE | CAN_RTR);
    let wire_len = slcan::encode_data(id_field, dlc, &data[..n], fd, &mut st.loop_tx);
    if wire_len == 0 {
        return;
    }

    // Feed the encoded frame through the decoder (the same path the real
    // UART bytes would take).
    let mut decoded: Option<WireFrame> = None;
    for i in 0..wire_len {
        let b = st.loop_tx[i];
        if let Some(f) = st.decoder.feed(b) {
            decoded = Some(f);
        }
    }

    let (rid, rdlc, rdata, rn) = match decoded {
        Some(WireFrame::Data { can_id, dlc, data, data_len }) => (can_id, dlc, data, data_len),
        _ => return,
    };

    // Deliver to every channel with a matching subscription.
    for ch in st.channels.iter_mut() {
        if ch.chan == 0 || !ch.any_sub_matches(rid) {
            continue;
        }
        let push_mode = ch.subs.iter().any(|s| s.active && s.push && s.matches(rid));
        ch.enqueue_rx(slot_from_frame(rid, rdlc, seq, &rdata[..rn], false));
        // Push mode: deliver one unsolicited M_CAN_RECV per channel
        // (throttled — the next push is held until the client drains
        // via M_CAN_RECV, which clears push_pending).
        if push_mode && !ch.push_pending {
            let owner = ch.owner;
            let mut m = Message::new(M_CAN_RECV);
            m.data[0] = ch.chan;
            m.data[1] = rid;
            m.data[2] = (rdlc as u32) | ((seq as u32) << 8) | (1 << 16);
            let slot = ch.rx[(ch.rx_head + ch.rx_count - 1) % CAN_RX_DEPTH];
            for i in 0..5 {
                if i * 4 < slot.data_len {
                    let mut w = [0u8; 4];
                    let c = (slot.data_len - i * 4).min(4);
                    w[..c].copy_from_slice(&slot.data[i * 4..i * 4 + c]);
                    m.data[3 + i] = u32::from_le_bytes(w);
                }
            }
            ch.push_pending = true;
            sys::send(owner, &m);
        }
    }
    st.rx_frames = st.rx_frames.wrapping_add(1);
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn reply(dst: u32, mtype: u32, data: &[u32]) {
    let mut m = Message::new(mtype);
    for (i, v) in data.iter().take(8).enumerate() {
        m.data[i] = *v;
    }
    sys::send(dst, &m);
}

fn find_channel(chan: u32, owner: u32) -> Option<usize> {
    state()
        .channels
        .iter()
        .position(|c| c.chan == chan && c.chan != 0 && c.owner == owner)
}

// ── IPC handlers ──────────────────────────────────────────────────────────

fn serve_open(src: u32, msg: &Message) {
    let st = state();
    let flags = msg.data[0];
    let slot = st.channels.iter().position(|c| c.chan == 0);
    match slot {
        None => reply(src, M_CAN_OPEN_REPLY, &[0, 0, 0]),
        Some(i) => {
            let chan = st.next_chan;
            st.next_chan = st.next_chan.wrapping_add(1).max(1);
            st.channels[i] = Channel {
                chan,
                owner: src,
                tx_enabled: flags & CAN_OPEN_TX_ENABLE != 0,
                ..Channel::empty()
            };
            reply(src, M_CAN_OPEN_REPLY, &[chan, 1, 0]);
        }
    }
}

fn serve_close(src: u32, msg: &Message) {
    let ok = match find_channel(msg.data[0], src) {
        Some(i) => {
            state().channels[i] = Channel::empty();
            true
        }
        None => false,
    };
    reply(src, M_CAN_DONE, &[ok as u32]);
}

fn serve_subscribe(src: u32, msg: &Message) {
    let (chan, filter_id, filter_mask, sub_flags) =
        (msg.data[0], msg.data[1], msg.data[2], msg.data[3]);
    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_DONE, &[0, 0, 1]); // invalid_chan
            return;
        }
    };
    let ch = &mut state().channels[idx];
    match ch.subs.iter().position(|s| !s.active) {
        None => reply(src, M_CAN_DONE, &[0, 0, 0]), // table_full
        Some(sub_id) => {
            ch.subs[sub_id] = Sub {
                filter_id: filter_id & (CAN_ID_MASK | CAN_IDE),
                filter_mask: filter_mask & (CAN_ID_MASK | CAN_IDE),
                push: sub_flags & 0b10 != 0,
                active: true,
            };
            reply(src, M_CAN_DONE, &[1, sub_id as u32, 0]);
        }
    }
}

fn serve_unsubscribe(src: u32, msg: &Message) {
    let (chan, sub_id) = (msg.data[0], msg.data[1]);
    let ok = match find_channel(chan, src) {
        Some(i) if (sub_id as usize) < MAX_SUBS_PER_CHAN => {
            let ch = &mut state().channels[i];
            let was = ch.subs[sub_id as usize].active;
            ch.subs[sub_id as usize] = Sub::empty();
            was
        }
        _ => false,
    };
    reply(src, M_CAN_DONE, &[ok as u32]);
}

fn serve_send(src: u32, msg: &Message) {
    let (chan, can_id, dlc_seq) = (msg.data[0], msg.data[1], msg.data[2]);
    let dlc = (dlc_seq & 0xFF) as u8;
    let seq = ((dlc_seq >> 8) & 0xFF) as u8;

    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_DONE, &[0, seq as u32, 0]); // invalid_chan
            return;
        }
    };

    // Validate: TX permission, configured bus, payload fits.
    let st = state();
    if !st.channels[idx].tx_enabled {
        reply(src, M_CAN_DONE, &[0, seq as u32, 4]); // no_tx_permission
        return;
    }
    if !st.configured {
        reply(src, M_CAN_DONE, &[0, seq as u32, 3]); // not_configured
        return;
    }
    let n = dlc_to_bytes(dlc);
    if n > 20 {
        // Payload > 20 bytes needs M_CAN_SEND_CONT — rejected until that
        // lands (real-time signals all fit in one message).
        reply(src, M_CAN_DONE, &[0, seq as u32, 5]); // too_long
        return;
    }

    // Gather the payload bytes from data[3..7].
    let mut data = [0u8; 64];
    let mut words = [0u32; 5];
    for i in 0..5 {
        words[i] = msg.data[3 + i];
    }
    let mut all = [0u8; 20];
    for (i, w) in words.iter().enumerate() {
        all[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let c = n.min(20);
    data[..c].copy_from_slice(&all[..c]);

    // Loopback: encode → decode → deliver (real link: encode → UART TX).
    loopback_frame(can_id, dlc, &data[..c], seq);
    {
        let st = state();
        st.tx_frames = st.tx_frames.wrapping_add(1);
    }

    reply(src, M_CAN_DONE, &[1, seq as u32, 0]);
}

fn serve_recv(src: u32, msg: &Message) {
    let chan = msg.data[0];
    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_RECV, &[chan, 0, 0, 0, 0, 0, 0, 0]);
            return;
        }
    };

    // Drain up to 4 frames, sending one M_CAN_RECV per frame.
    let st = state();
    st.channels[idx].push_pending = false; // client drained — re-arm push
    let mut sent_any = false;
    for _ in 0..4 {
        let (slot, overrun) = {
            let ch = &mut st.channels[idx];
            (ch.dequeue_rx(), ch.overruns)
        };
        let Some(s) = slot else { break };
        let mut m = Message::new(M_CAN_RECV);
        m.data[0] = chan;
        // Received frames: bit 31 only for Tx-done (loopback never sets it).
        m.data[1] = s.can_id;
        m.data[2] = (s.dlc as u32)
            | ((s.seq as u32) << 8)
            | (1 << 16) // frame_count_in_this_reply = 1
            | if overrun > 0 { 1 << 24 } else { 0 };
        for i in 0..5 {
            if i * 4 < s.data_len {
                let mut w = [0u8; 4];
                let c = (s.data_len - i * 4).min(4);
                w[..c].copy_from_slice(&s.data[i * 4..i * 4 + c]);
                m.data[3 + i] = u32::from_le_bytes(w);
            }
        }
        sys::send(src, &m);
        sent_any = true;
    }

    if !sent_any {
        // Empty queue: one reply with frame_count = 0.
        reply(src, M_CAN_RECV, &[chan, 0, 0, 0, 0, 0, 0, 0]);
    }
}

fn serve_get_status(src: u32, _msg: &Message) {
    let st = state();
    reply(
        src,
        M_CAN_STATUS,
        &[
            0,
            st.bus_state,
            0, // tx_err (device-supplied on real link)
            0, // rx_err
            st.rx_frames,
            st.tx_frames,
            st.error_count,
            st.overruns,
        ],
    );
}

fn serve_config(src: u32, msg: &Message) {
    let (chan, nominal_kbps, data_kbps, mode_flags) =
        (msg.data[0], msg.data[1], msg.data[2], msg.data[3]);

    // Privileged: only a TX-enabled channel may configure.
    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_STATUS, &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0]);
            return;
        }
    };
    if !state().channels[idx].tx_enabled {
        reply(src, M_CAN_STATUS, &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0]);
        return;
    }
    let st = state();
    if st.configured {
        // Already configured — needs a RESET first.
        reply(src, M_CAN_STATUS, &[chan, st.bus_state, 0, 0, st.rx_frames, st.tx_frames, st.error_count, st.overruns]);
        return;
    }

    // Apply (loopback: just record; real link: encode CONFIG frame).
    st.configured = true;
    st.nominal_kbps = nominal_kbps;
    st.data_kbps = data_kbps;
    let _ = mode_flags;
    st.bus_state = CAN_BUS_ERROR_ACTIVE;

    // Encode the CONFIG frame once to validate the codec path.
    let mut wire = [0u8; slcan::MAX_FRAME];
    let len = slcan::encode_config(
        nominal_kbps.saturating_mul(1000),
        data_kbps.saturating_mul(1000),
        0,
        &mut wire,
    );
    let _ = len;

    let mut b = tanix_libsys::fmt::StrBuf::new();
    b.push_str("can: bus configured ");
    b.push_dec32(nominal_kbps);
    b.push_str("k (data ");
    b.push_dec32(data_kbps);
    b.push_str("k) — loopback active");
    sys::log(0, b.as_str());

    reply(
        src,
        M_CAN_STATUS,
        &[chan, st.bus_state, 0, 0, st.rx_frames, st.tx_frames, st.error_count, st.overruns],
    );
}

// ── Server main ────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn server_main(_info: *const BootInfo) -> ! {
    sys::log(0, "can: up (SLCAN-binary loopback)");

    unsafe {
        STATE = Some(State {
            channels: [Channel::empty(); MAX_CHANNELS],
            next_chan: 1,
            configured: false,
            nominal_kbps: 0,
            data_kbps: 0,
            rx_frames: 0,
            tx_frames: 0,
            error_count: 0,
            overruns: 0,
            bus_state: CAN_BUS_STOPPED,
            decoder: Decoder::new(),
            loop_tx: [0; slcan::MAX_FRAME],
        });
    }

    // Self-test: exercise the codec round trip so a boot log shows the
    // wire format working before any client connects.
    self_test();

    loop {
        let (src, msg) = sys::receive(M_ANY);
        match msg.mtype {
            M_CAN_OPEN => serve_open(src, &msg),
            M_CAN_CLOSE => serve_close(src, &msg),
            M_CAN_SEND => serve_send(src, &msg),
            M_CAN_RECV => serve_recv(src, &msg),
            M_CAN_SUBSCRIBE => serve_subscribe(src, &msg),
            M_CAN_UNSUBSCRIBE => serve_unsubscribe(src, &msg),
            M_CAN_GET_STATUS => serve_get_status(src, &msg),
            M_CAN_CONFIG => serve_config(src, &msg),
            _ => {
                // Unknown request — drop it without replying.
            }
        }
    }
}

/// Boot-time codec self-test: encode a classic 8-byte data frame, decode
/// it back, verify the CAN ID and payload survive the round trip.
fn self_test() {
    let mut wire = [0u8; slcan::MAX_FRAME];
    let data = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let n = slcan::encode_data(0x0C0, 8, &data, false, &mut wire);
    if n == 0 {
        sys::log(1, "can: self-test encode FAILED");
        return;
    }

    let mut dec = Decoder::new();
    let mut got: Option<WireFrame> = None;
    for &b in &wire[..n] {
        if let Some(f) = dec.feed(b) {
            got = Some(f);
        }
    }

    match got {
        Some(WireFrame::Data { can_id, dlc, data: rdata, data_len }) => {
            let ok = can_id == 0x0C0
                && dlc == 8
                && data_len == 8
                && rdata[..8] == data;
            if ok {
                sys::log(0, "can: codec self-test OK (8-byte frame round trip)");
            } else {
                sys::log(1, "can: codec self-test MISMATCH on decode");
            }
        }
        _ => sys::log(1, "can: codec self-test decode FAILED"),
    }

    // CRC corruption check: flip one payload bit, expect a decode failure.
    let mut bad = wire;
    bad[4] ^= 0x01;
    let mut dec2 = Decoder::new();
    let mut corrupted_ok = true;
    for &b in &bad[..n] {
        if dec2.feed(b).is_some() {
            corrupted_ok = false;
        }
    }
    if corrupted_ok {
        sys::log(0, "can: codec CRC rejection OK");
    } else {
        sys::log(1, "can: codec CRC rejection FAILED (corrupted frame accepted)");
    }
}
