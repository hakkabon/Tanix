//! CAN server (`can`).
//!
//! Bridges a UART link to the Arduino VENTUNO Q's STM32 co-processor
//! (SLCAN-binary wire format, `docs/CAN_PROTOCOL.md`) and exposes a
//! subscription-based IPC interface (`M_CAN_*`) to Tanix servers and apps.
//!
//! Minix-style: this server is the *only* owner of the CAN link; every
//! client speaks `M_CAN_*` over IPC.  Channels carry per-client filter sets;
//! frames matching any of a channel's subscriptions are delivered to that
//! channel's poll queue or pushed asynchronously (push mode, throttled to
//! one outstanding delivery per channel).
//!
//! ## Link backend
//!
//! `LoopbackBackend` (today's default until the board wiring is confirmed)
//! encodes every transmitted frame, decodes it through the same byte-level
//! codec the UART will use, delivers it to matching subscribers, and
//! synthesises the STM32's ACK frame.  This exercises the complete
//! M_CAN_SEND → encode → decode → filter → M_CAN_RECV pipeline without any
//! hardware, and is what CI boots against.
//!
//! The real GENI SE UART backend is deliberately not wired yet: it needs
//! the QCS6490 UART-to-STM32 pin mapping and a UART capability grant (see
//! the hardware questions in `docs/CAN_PROTOCOL.md`).  The wire codec and
//! IPC protocol are complete independently of that backend.

#![no_std]
#![no_main]
#![allow(dead_code)] // future UART backend shares the same protocol helpers

mod slcan;

use slcan::{dlc_to_bytes, Decoder, Frame as WireFrame};
use tanix_libsys::abi::{
    BootInfo, Message, CAN_BRS, CAN_BUS_ERROR_ACTIVE, CAN_BUS_OFF, CAN_BUS_STOPPED, CAN_IDE,
    CAN_ID_MASK, CAN_OPEN_ERROR_NOTIFY, CAN_OPEN_TX_ENABLE, CAN_REASON_BAD_CONT,
    CAN_REASON_BAD_LENGTH, CAN_REASON_BUSY, CAN_REASON_BUS_OFF, CAN_REASON_INVALID_CHAN,
    CAN_REASON_NOT_CONFIGURED, CAN_REASON_NO_TX_PERMISSION, CAN_RTR, M_ANY, M_CAN_CLOSE,
    M_CAN_CONFIG, M_CAN_DONE, M_CAN_ERROR, M_CAN_GET_STATUS, M_CAN_OPEN, M_CAN_OPEN_REPLY,
    M_CAN_RECV, M_CAN_RECV_CONT, M_CAN_RESET, M_CAN_SEND, M_CAN_SEND_CONT, M_CAN_STATUS,
    M_CAN_SUBSCRIBE, M_CAN_UNSUBSCRIBE,
};
use tanix_libsys::sync::SyncUnsafeCell;
use tanix_libsys::sys;

// ── Resource limits (fixed tables, no heap) ─────────────────────────────────

/// Simultaneous open channels.
const MAX_CHANNELS: usize = 8;
/// Filter subscriptions per channel.
const MAX_SUBS_PER_CHAN: usize = 4;
/// Rx frame queue depth per channel (poll mode).
const CAN_RX_DEPTH: usize = 16;
/// Maximum CAN-FD payload carried by one frame.
const CAN_MAX_DATA: usize = 64;
/// Bytes in the first M_CAN_SEND / M_CAN_RECV message (data[3..8]).
const FIRST_CHUNK: usize = 20;
/// Bytes in one continuation message (data[2..8]).
const CONT_CHUNK: usize = 24;

// ── Channel / subscription state ────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Sub {
    /// CAN ID to match (includes IDE bit).
    filter_id: u32,
    /// 1-bits must match; 0-bits don't care.
    filter_mask: u32,
    /// Also accept remote frames with this ID (sub_flags bit 0).
    allow_rtr: bool,
    /// True = push mode (unsolicited delivery).
    push: bool,
    active: bool,
}

impl Sub {
    const fn empty() -> Self {
        Self {
            filter_id: 0,
            filter_mask: 0,
            allow_rtr: false,
            push: false,
            active: false,
        }
    }

    fn matches(&self, can_id: u32) -> bool {
        if can_id & CAN_RTR != 0 && !self.allow_rtr {
            return false;
        }
        let mask = self.filter_mask & (CAN_ID_MASK | CAN_IDE);
        let id = self.filter_id & (CAN_ID_MASK | CAN_IDE);
        (can_id & mask) == (id & mask)
    }
}

/// One queued received frame (per channel Rx queue).
#[derive(Clone, Copy)]
struct RxSlot {
    can_id: u32,
    dlc: u8,
    seq: u8,
    data: [u8; CAN_MAX_DATA],
    data_len: usize,
    fd_brs: bool,
    /// Set for Tx-done notifications (can_id bit 31 is the marker).
    tx_done: bool,
}

impl RxSlot {
    const fn empty() -> Self {
        Self {
            can_id: 0,
            dlc: 0,
            seq: 0,
            data: [0; CAN_MAX_DATA],
            data_len: 0,
            fd_brs: false,
            tx_done: false,
        }
    }
}

/// A segmented Tx frame waiting for M_CAN_SEND_CONT.
#[derive(Clone, Copy)]
struct PendingTx {
    can_id: u32,
    dlc: u8,
    seq: u8,
    total_len: usize,
    filled: usize,
    data: [u8; CAN_MAX_DATA],
}

impl PendingTx {
    const fn empty() -> Self {
        Self {
            can_id: 0,
            dlc: 0,
            seq: 0,
            total_len: 0,
            filled: 0,
            data: [0; CAN_MAX_DATA],
        }
    }
}

#[derive(Clone, Copy)]
struct Channel {
    /// Non-zero when open.
    chan: u32,
    /// Owning task id (stamped by the kernel in Message.src).
    owner: u32,
    tx_enabled: bool,
    error_notify: bool,
    subs: [Sub; MAX_SUBS_PER_CHAN],
    /// Rx ring (poll mode): frames matching any sub.
    rx: [RxSlot; CAN_RX_DEPTH],
    rx_head: usize,
    rx_count: usize,
    /// Frames dropped because the ring was full, awaiting the next RECV.
    rx_overruns: u32,
    /// One outstanding push (push mode throttle).
    push_pending: bool,
    /// One held push delivered after the client acknowledges the previous.
    push_held: Option<RxSlot>,
    /// In-flight segmented send.
    pending_tx: Option<PendingTx>,
    /// Last accepted Tx, used to match the STM32's ACK echo.
    last_tx_seq: u8,
    last_tx_id: u32,
    /// True between acceptance and the matching ACK (one in flight).
    awaiting_ack: bool,
}

impl Channel {
    const fn empty() -> Self {
        Self {
            chan: 0,
            owner: 0,
            tx_enabled: false,
            error_notify: false,
            subs: [Sub::empty(); MAX_SUBS_PER_CHAN],
            rx: [RxSlot::empty(); CAN_RX_DEPTH],
            rx_head: 0,
            rx_count: 0,
            rx_overruns: 0,
            push_pending: false,
            push_held: None,
            pending_tx: None,
            last_tx_seq: 0,
            last_tx_id: 0,
            awaiting_ack: false,
        }
    }

    fn any_sub_matches(&self, can_id: u32) -> bool {
        self.subs.iter().any(|s| s.active && s.matches(can_id))
    }

    fn any_push_matches(&self, can_id: u32) -> bool {
        self.subs
            .iter()
            .any(|s| s.active && s.push && s.matches(can_id))
    }

    fn any_poll_matches(&self, can_id: u32) -> bool {
        self.subs
            .iter()
            .any(|s| s.active && !s.push && s.matches(can_id))
    }

    /// Push a frame into the Rx ring; drops the oldest and reports whether
    /// the enqueue overflowed.
    fn enqueue_rx(&mut self, slot: RxSlot) -> bool {
        let mut dropped = false;
        if self.rx_count == CAN_RX_DEPTH {
            // Drop the oldest.
            self.rx_head = (self.rx_head + 1) % CAN_RX_DEPTH;
            self.rx_count -= 1;
            self.rx_overruns = self.rx_overruns.wrapping_add(1);
            dropped = true;
        }
        let idx = (self.rx_head + self.rx_count) % CAN_RX_DEPTH;
        self.rx[idx] = slot;
        self.rx_count += 1;
        dropped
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
    /// True once a valid M_CAN_CONFIG has been applied (reset by M_CAN_RESET).
    configured: bool,
    nominal_kbps: u32,
    data_kbps: u32,
    mode_flags: u32,
    /// Global counters (from the device STATUS frames or loopback bookkeeping).
    rx_frames: u32,
    tx_frames: u32,
    error_count: u32,
    overruns: u32,
    tx_err: u8,
    rx_err: u8,
    bus_state: u32,
    /// Wire decoder for the receive direction of the link.
    decoder: Decoder,
}

// The single static instance (single-threaded cooperative server).
static STATE: SyncUnsafeCell<Option<State>> = SyncUnsafeCell::new(None);

fn state() -> &'static mut State {
    // Single-threaded server: `server_main` installs the state before the
    // receive loop and no other context touches it afterwards.
    unsafe { (*STATE.get()).as_mut().unwrap() }
}

// ── Message helpers ─────────────────────────────────────────────────────────

fn reply(dst: u32, mtype: u32, data: &[u32]) {
    let mut m = Message::new(mtype);
    for (i, v) in data.iter().take(8).enumerate() {
        m.data[i] = *v;
    }
    let _ = sys::send(dst, &m);
}

fn pack_words(words: &mut [u32], bytes: &[u8]) {
    for (i, w) in words.iter_mut().enumerate() {
        let start = i * 4;
        if start >= bytes.len() {
            *w = 0;
            continue;
        }
        let mut b = [0u8; 4];
        let n = (bytes.len() - start).min(4);
        b[..n].copy_from_slice(&bytes[start..start + n]);
        *w = u32::from_le_bytes(b);
    }
}

fn unpack_words(src: &[u32], out: &mut [u8]) {
    for (i, w) in src.iter().enumerate() {
        let start = i * 4;
        if start >= out.len() {
            break;
        }
        let b = w.to_le_bytes();
        let n = (out.len() - start).min(4);
        out[start..start + n].copy_from_slice(&b[..n]);
    }
}

fn find_channel(chan: u32, owner: u32) -> Option<usize> {
    state()
        .channels
        .iter()
        .position(|c| c.chan == chan && c.chan != 0 && c.owner == owner)
}

fn close_channel_by_chan(chan: u32) {
    let st = state();
    if let Some(i) = st.channels.iter().position(|c| c.chan == chan) {
        st.channels[i] = Channel::empty();
    }
}

fn status_data(st: &State, chan: u32) -> [u32; 8] {
    [
        chan,
        st.bus_state,
        st.tx_err as u32,
        st.rx_err as u32,
        st.rx_frames,
        st.tx_frames,
        st.error_count,
        st.overruns,
    ]
}

fn reply_status(dst: u32, st: &State, chan: u32) {
    reply(dst, M_CAN_STATUS, &status_data(st, chan));
}

// ── Link path ──────────────────────────────────────────────────────────────

/// Build an RxSlot from decoded frame data.
fn slot_from_frame(
    can_id: u32,
    dlc: u8,
    seq: u8,
    data: &[u8],
    fd_brs: bool,
    tx_done: bool,
) -> RxSlot {
    let c = data.len().min(CAN_MAX_DATA);
    let mut s = RxSlot::empty();
    s.can_id = can_id;
    s.dlc = dlc;
    s.seq = seq;
    s.data_len = c;
    s.data[..c].copy_from_slice(&data[..c]);
    s.fd_brs = fd_brs;
    s.tx_done = tx_done;
    s
}

/// Send one frame, followed by as many M_CAN_RECV_CONT messages as needed.
/// `batch_count` is the total number of M_CAN_RECV data messages the client
/// should drain for this poll; continuation messages follow each one.
/// Returns false if the destination no longer exists.
fn send_frame(dst: u32, chan: u32, slot: &RxSlot, overrun: bool, batch_count: u8) -> bool {
    let mut m = Message::new(M_CAN_RECV);
    m.data[0] = chan;
    // In RECV messages bit 31 means "Tx-done", not FD/BRS (that moves to
    // data[2] bit 25).
    m.data[1] = if slot.tx_done {
        slot.can_id | CAN_BRS
    } else {
        slot.can_id & !CAN_BRS
    };
    m.data[2] = (slot.dlc as u32)
        | ((slot.seq as u32) << 8)
        | ((batch_count as u32) << 16)
        | if overrun { 1 << 24 } else { 0 }
        | if slot.fd_brs { 1 << 25 } else { 0 };
    let first = slot.data_len.min(FIRST_CHUNK);
    pack_words(&mut m.data[3..8], &slot.data[..first]);
    if sys::send(dst, &m) != 0 {
        return false;
    }

    let mut off = FIRST_CHUNK;
    while off < slot.data_len {
        let n = (slot.data_len - off).min(CONT_CHUNK);
        let more = off + n < slot.data_len;
        let mut c = Message::new(M_CAN_RECV_CONT);
        c.data[0] = chan;
        c.data[1] = (slot.seq as u32) | ((off as u32) << 8) | if more { 1 << 16 } else { 0 };
        pack_words(&mut c.data[2..8], &slot.data[off..off + n]);
        if sys::send(dst, &c) != 0 {
            return false;
        }
        off += n;
    }
    true
}

/// Deliver one received bus frame to every channel whose subscriptions
/// match.  Push subscriptions bypass the poll queue; if a push is already
/// outstanding, one frame is held for delivery after the client's ack.
fn deliver_data(can_id: u32, dlc: u8, seq: u8, data: &[u8], fd_brs: bool) {
    let slot = slot_from_frame(can_id, dlc, seq, data, fd_brs, false);
    let mut actions: [Option<(u32, u32, RxSlot)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
    let mut dropped = false;

    {
        let st = state();
        for (i, ch) in st.channels.iter_mut().enumerate() {
            if ch.chan == 0 {
                continue;
            }
            let push_match = ch.any_push_matches(can_id);
            let poll_match = ch.any_poll_matches(can_id);
            if push_match {
                if !ch.push_pending {
                    ch.push_pending = true;
                    actions[i] = Some((ch.owner, ch.chan, slot));
                } else if ch.push_held.is_none() {
                    ch.push_held = Some(slot);
                } else {
                    ch.rx_overruns = ch.rx_overruns.wrapping_add(1);
                    dropped = true;
                }
            } else if poll_match && ch.enqueue_rx(slot) {
                dropped = true;
            }
        }
        if dropped {
            st.overruns = st.overruns.wrapping_add(1);
        }
    }

    for action in actions.into_iter().flatten() {
        let (dst, chan, slot) = action;
        if !send_frame(dst, chan, &slot, false, 1) {
            close_channel_by_chan(chan);
        }
    }
}

/// Notify ERROR_NOTIFY channels of a device error frame.
fn notify_error(flags: u8, tx_err: u8, rx_err: u8, bus_state: u32) {
    let mut targets: [Option<(u32, u32)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
    {
        let st = state();
        for (i, ch) in st.channels.iter().enumerate() {
            if ch.chan != 0 && ch.error_notify {
                targets[i] = Some((ch.owner, ch.chan));
            }
        }
    }
    for (dst, chan) in targets.into_iter().flatten() {
        let mut m = Message::new(M_CAN_ERROR);
        m.data[0] = chan;
        m.data[1] = flags as u32;
        m.data[2] = tx_err as u32;
        m.data[3] = rx_err as u32;
        m.data[4] = bus_state;
        if sys::send(dst, &m) != 0 {
            close_channel_by_chan(chan);
        }
    }
}

/// Push a STATUS update to every ERROR_NOTIFY channel after a bus-state
/// transition.
fn notify_status_change() {
    let mut targets: [Option<(u32, u32)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
    {
        let st = state();
        for (i, ch) in st.channels.iter().enumerate() {
            if ch.chan != 0 && ch.error_notify {
                targets[i] = Some((ch.owner, ch.chan));
            }
        }
    }
    let st = state();
    for (dst, chan) in targets.into_iter().flatten() {
        reply_status(dst, st, chan);
    }
}

/// Handle one decoded device→host frame.  Used by the real UART path and
/// by the loopback backend's synthesised ACK.
fn handle_device_frame(frame: WireFrame) {
    match frame {
        WireFrame::Data {
            can_id,
            dlc,
            data,
            data_len,
            fd,
        } => {
            {
                let st = state();
                st.rx_frames = st.rx_frames.wrapping_add(1);
            }
            deliver_data(can_id, dlc, 0, &data[..data_len], fd);
        }
        WireFrame::Ack {
            can_id,
            seq,
            result,
        } => {
            let mut matched = false;
            let mut dropped = false;
            {
                let st = state();
                for ch in st.channels.iter_mut() {
                    if ch.chan != 0
                        && ch.tx_enabled
                        && ch.awaiting_ack
                        && ch.last_tx_seq == seq
                        && ch.last_tx_id == can_id
                    {
                        ch.awaiting_ack = false;
                        matched = true;
                        if result == slcan::ACK_RESULT_OK {
                            // One Tx-done marker per accepted frame.  The
                            // client drains it through the same Rx queue.
                            let slot = slot_from_frame(can_id, 0, seq, &[], false, true);
                            if ch.enqueue_rx(slot) {
                                dropped = true;
                            }
                        } else {
                            st.error_count = st.error_count.wrapping_add(1);
                        }
                        break;
                    }
                }
                if dropped {
                    st.overruns = st.overruns.wrapping_add(1);
                }
            }

            if matched {
                match result {
                    slcan::ACK_RESULT_ARB_LOST => {
                        let (tx_err, rx_err, bus_state) = {
                            let st = state();
                            (st.tx_err, st.rx_err, st.bus_state)
                        };
                        notify_error(1 << 7, tx_err, rx_err, bus_state);
                    }
                    slcan::ACK_RESULT_BUS_OFF => {
                        let (tx_err, rx_err) = {
                            let st = state();
                            st.bus_state = CAN_BUS_OFF;
                            (st.tx_err, st.rx_err)
                        };
                        notify_error(0, tx_err, rx_err, CAN_BUS_OFF);
                        notify_status_change();
                    }
                    _ => {}
                }
            }
        }
        WireFrame::Status {
            bus_state,
            tx_err,
            rx_err,
            rx_frames,
            tx_frames,
            error_count,
        } => {
            let old;
            let new;
            {
                let st = state();
                old = st.bus_state;
                st.bus_state = bus_state as u32;
                st.tx_err = tx_err;
                st.rx_err = rx_err;
                st.rx_frames = rx_frames;
                st.tx_frames = tx_frames;
                st.error_count = error_count;
                new = st.bus_state;
            }
            if old != new {
                notify_status_change();
            }
        }
        WireFrame::Error {
            flags,
            tx_err,
            rx_err,
            bus_state,
        } => {
            let old;
            let new;
            {
                let st = state();
                old = st.bus_state;
                st.tx_err = tx_err;
                st.rx_err = rx_err;
                st.bus_state = bus_state as u32;
                st.error_count = st.error_count.wrapping_add(1);
                new = st.bus_state;
            }
            notify_error(flags, tx_err, rx_err, new);
            if old != new {
                notify_status_change();
            }
        }
    }
}

/// Run one frame through the loopback path: encode as host→device, decode
/// through the same codec the UART will use, deliver it to subscribers, then
/// synthesise the STM32's ACK and let the normal ACK path raise Tx-done.
fn loopback_frame(can_id: u32, dlc: u8, data: &[u8], seq: u8) {
    let n = dlc_to_bytes(dlc);
    let remote = can_id & CAN_RTR != 0;
    if !remote && data.len() < n {
        return;
    }
    let fd = can_id & CAN_BRS != 0;
    let id_field = can_id & !CAN_BRS;

    let mut wire = [0u8; slcan::MAX_FRAME];
    let wire_len = slcan::encode_data(id_field, dlc, data, fd, &mut wire);
    if wire_len == 0 {
        return;
    }

    let mut decoded: [Option<WireFrame>; 2] = [None; 2];
    {
        let st = state();
        for &b in &wire[..wire_len] {
            if let Some(f) = st.decoder.feed(b) {
                decoded[0] = Some(f);
            }
        }
    }

    // The STM32 acknowledges a successfully transmitted frame.  Feeding a
    // real ACK frame through the decoder exercises the same path the UART
    // backend will use.
    let mut ack = [0u8; slcan::MAX_FRAME];
    let ack_len = slcan::encode_ack(id_field, seq, slcan::ACK_RESULT_OK, &mut ack);
    {
        let st = state();
        for &b in &ack[..ack_len] {
            if let Some(f) = st.decoder.feed(b) {
                decoded[1] = Some(f);
            }
        }
    }

    for frame in decoded.into_iter().flatten() {
        handle_device_frame(frame);
    }
}

/// Validate a client-supplied CAN ID/DLC pair.  Returns the number of data
/// bytes the caller must supply (always zero for remote frames).
fn validate_frame(can_id: u32, dlc: u8) -> Option<usize> {
    if dlc > 15 {
        return None;
    }
    let fd = can_id & CAN_BRS != 0;
    if !fd && dlc > 8 {
        return None;
    }
    if can_id & CAN_IDE == 0 && (can_id & CAN_ID_MASK) > 0x7FF {
        return None;
    }
    if can_id & CAN_RTR != 0 {
        // Remote frames carry a DLC but no data bytes on the wire.
        Some(0)
    } else {
        Some(dlc_to_bytes(dlc))
    }
}

fn transmit(idx: usize, can_id: u32, dlc: u8, seq: u8, data: &[u8]) {
    let id_field = can_id & !CAN_BRS;
    {
        let st = state();
        st.tx_frames = st.tx_frames.wrapping_add(1);
        let ch = &mut st.channels[idx];
        ch.last_tx_seq = seq;
        ch.last_tx_id = id_field;
        ch.awaiting_ack = true;
        ch.pending_tx = None;
    }
    loopback_frame(can_id, dlc, data, seq);
}

// ── IPC handlers ───────────────────────────────────────────────────────────

fn serve_open(src: u32, msg: &Message) {
    let st = state();
    let flags = msg.data[0];
    let slot = st.channels.iter().position(|c| c.chan == 0);
    match slot {
        None => reply(src, M_CAN_OPEN_REPLY, &[0, 0, 0]),
        Some(i) => {
            // Pick a handle that is not currently in use, even after wrap.
            let mut chan = st.next_chan.max(1);
            while st.channels.iter().any(|c| c.chan == chan) {
                chan = chan.wrapping_add(1).max(1);
            }
            st.next_chan = chan.wrapping_add(1).max(1);
            st.channels[i] = Channel {
                chan,
                owner: src,
                tx_enabled: flags & CAN_OPEN_TX_ENABLE != 0,
                error_notify: flags & CAN_OPEN_ERROR_NOTIFY != 0,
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
            reply(src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN]);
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
                allow_rtr: sub_flags & 0b01 != 0,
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
    let more = dlc_seq & (1 << 16) != 0;

    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(
                src,
                M_CAN_DONE,
                &[0, seq as u32, CAN_REASON_INVALID_CHAN, 0],
            );
            return;
        }
    };

    let n = match validate_frame(can_id, dlc) {
        Some(n) => n,
        None => {
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0]);
            return;
        }
    };

    {
        let st = state();
        let ch = &st.channels[idx];
        if !ch.tx_enabled {
            reply(
                src,
                M_CAN_DONE,
                &[0, seq as u32, CAN_REASON_NO_TX_PERMISSION, 0],
            );
            return;
        }
        if st.bus_state == CAN_BUS_OFF {
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BUS_OFF, 0]);
            return;
        }
        if !st.configured {
            reply(
                src,
                M_CAN_DONE,
                &[0, seq as u32, CAN_REASON_NOT_CONFIGURED, 0],
            );
            return;
        }
    }

    let mut payload = [0u8; CAN_MAX_DATA];
    let first = n.min(FIRST_CHUNK);
    unpack_words(&msg.data[3..8], &mut payload[..first]);

    if n > FIRST_CHUNK {
        if !more {
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0]);
            return;
        }
        let ch = &mut state().channels[idx];
        if ch.pending_tx.is_some() {
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BUSY, 1]);
            return;
        }
        let mut pending = PendingTx::empty();
        pending.can_id = can_id;
        pending.dlc = dlc;
        pending.seq = seq;
        pending.total_len = n;
        pending.filled = FIRST_CHUNK;
        pending.data[..FIRST_CHUNK].copy_from_slice(&payload[..FIRST_CHUNK]);
        ch.pending_tx = Some(pending);
        // More fragments are required before the frame can be queued.
        reply(src, M_CAN_DONE, &[1, seq as u32, 0, 1]);
        return;
    }

    if more {
        // A short frame cannot have a continuation.
        reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0]);
        return;
    }

    transmit(idx, can_id, dlc, seq, &payload[..n]);
    reply(src, M_CAN_DONE, &[1, seq as u32, 0, 0]);
}

fn serve_send_cont(src: u32, msg: &Message) {
    let chan = msg.data[0];
    let seq_offset = msg.data[1];
    let seq = (seq_offset & 0xFF) as u8;
    let offset = ((seq_offset >> 8) & 0xFF) as usize;
    let more = seq_offset & (1 << 16) != 0;

    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(
                src,
                M_CAN_DONE,
                &[0, seq as u32, CAN_REASON_INVALID_CHAN, 0],
            );
            return;
        }
    };

    let mut chunk = [0u8; CONT_CHUNK];
    unpack_words(&msg.data[2..8], &mut chunk);

    let complete: Option<(u32, u8, u8, [u8; CAN_MAX_DATA], usize)>;
    {
        let ch = &mut state().channels[idx];
        let Some(pending) = ch.pending_tx.as_mut() else {
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_CONT, 0]);
            return;
        };
        if pending.seq != seq || pending.filled != offset {
            ch.pending_tx = None;
            reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_CONT, 0]);
            return;
        }

        let remaining = pending.total_len - pending.filled;
        let n = remaining.min(CONT_CHUNK);
        pending.data[pending.filled..pending.filled + n].copy_from_slice(&chunk[..n]);
        pending.filled += n;

        if pending.filled < pending.total_len {
            if !more {
                ch.pending_tx = None;
                reply(src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BAD_CONT, 0]);
                return;
            }
            reply(src, M_CAN_DONE, &[1, seq as u32, 0, 1]);
            return;
        }

        // Final fragment: hand the assembled frame to the link.
        let p = pending;
        complete = Some((p.can_id, p.dlc, p.seq, p.data, p.total_len));
        ch.pending_tx = None;
    }

    if let Some((can_id, dlc, seq, data, len)) = complete {
        transmit(idx, can_id, dlc, seq, &data[..len]);
        reply(src, M_CAN_DONE, &[1, seq as u32, 0, 0]);
    }
}

fn serve_recv(src: u32, msg: &Message) {
    let chan = msg.data[0];
    let max_frames = msg.data[1].clamp(1, 4) as usize;
    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
            return;
        }
    };

    // Drain up to `max_frames` slots, then report the batch size in every
    // M_CAN_RECV so the client knows how many data messages to expect.
    let mut batch = [RxSlot::empty(); 4];
    let mut count = 0usize;
    let overrun;
    {
        let ch = &mut state().channels[idx];
        overrun = ch.rx_overruns > 0;
        if overrun {
            ch.rx_overruns = 0;
        }
        while count < max_frames {
            match ch.dequeue_rx() {
                Some(slot) => {
                    batch[count] = slot;
                    count += 1;
                }
                None => break,
            }
        }
    }

    if count == 0 {
        reply(
            src,
            M_CAN_RECV,
            &[chan, 0, if overrun { 1 << 24 } else { 0 }, 0, 0, 0, 0, 0],
        );
        return;
    }

    for (i, slot) in batch[..count].iter().enumerate() {
        if !send_frame(src, chan, slot, overrun && i == 0, count as u8) {
            close_channel_by_chan(chan);
            return;
        }
    }
}

fn serve_push_ack(src: u32, msg: &Message) {
    let chan = msg.data[0];
    let Some(idx) = find_channel(chan, src) else {
        return;
    };
    let mut held = None;
    {
        let ch = &mut state().channels[idx];
        ch.push_pending = false;
        if let Some(slot) = ch.push_held.take() {
            ch.push_pending = true;
            held = Some(slot);
        }
    }
    if let Some(slot) = held {
        if !send_frame(src, chan, &slot, false, 1) {
            close_channel_by_chan(chan);
        }
    }
}

fn serve_get_status(src: u32, msg: &Message) {
    let chan = msg.data[0];
    if chan != 0 && find_channel(chan, src).is_none() {
        reply(src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
        return;
    }
    let st = state();
    reply_status(src, st, chan);
}

fn serve_config(src: u32, msg: &Message) {
    let (chan, nominal_kbps, data_kbps, mode_flags) =
        (msg.data[0], msg.data[1], msg.data[2], msg.data[3]);

    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(
                src,
                M_CAN_STATUS,
                &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
            );
            return;
        }
    };
    if !state().channels[idx].tx_enabled {
        reply(
            src,
            M_CAN_STATUS,
            &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
        );
        return;
    }
    if state().configured {
        // Idempotent: a second CONFIG while running returns the live status
        // unchanged.  Use M_CAN_RESET first to change bus timing.
        let st = state();
        reply_status(src, st, chan);
        return;
    }
    if nominal_kbps == 0 || nominal_kbps > 1000 || data_kbps > 8000 || mode_flags & !0x7 != 0 {
        reply(
            src,
            M_CAN_STATUS,
            &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
        );
        return;
    }

    let mut wire = [0u8; slcan::MAX_FRAME];
    let len = slcan::encode_config(
        nominal_kbps.saturating_mul(1000),
        data_kbps.saturating_mul(1000),
        mode_flags as u8,
        &mut wire,
    );
    if len == 0 {
        reply(
            src,
            M_CAN_STATUS,
            &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
        );
        return;
    }

    let st = state();
    st.configured = true;
    st.nominal_kbps = nominal_kbps;
    st.data_kbps = data_kbps;
    st.mode_flags = mode_flags;
    st.tx_err = 0;
    st.rx_err = 0;
    st.rx_frames = 0;
    st.tx_frames = 0;
    st.overruns = 0;
    st.error_count = 0;
    st.bus_state = CAN_BUS_ERROR_ACTIVE;
    st.decoder.reset();

    let mut b = tanix_libsys::fmt::StrBuf::new();
    b.push_str("can: bus configured ");
    b.push_dec32(nominal_kbps);
    b.push_str("k (data ");
    b.push_dec32(data_kbps);
    b.push_str("k) — loopback active");
    sys::log(0, b.as_str());

    reply_status(src, st, chan);
}

fn serve_reset(src: u32, msg: &Message) {
    let chan = msg.data[0];
    let idx = match find_channel(chan, src) {
        Some(i) => i,
        None => {
            reply(src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
            return;
        }
    };
    if !state().channels[idx].tx_enabled {
        reply(src, M_CAN_DONE, &[0, 0, CAN_REASON_NO_TX_PERMISSION, 0]);
        return;
    }

    let mut wire = [0u8; slcan::MAX_FRAME];
    let _ = slcan::encode_reset(&mut wire);

    {
        let st = state();
        st.configured = false;
        st.nominal_kbps = 0;
        st.data_kbps = 0;
        st.mode_flags = 0;
        st.tx_err = 0;
        st.rx_err = 0;
        st.rx_frames = 0;
        st.tx_frames = 0;
        st.overruns = 0;
        st.error_count = 0;
        st.bus_state = CAN_BUS_STOPPED;
        st.decoder.reset();
        for ch in st.channels.iter_mut() {
            ch.pending_tx = None;
            ch.push_held = None;
            ch.push_pending = false;
            ch.awaiting_ack = false;
            ch.rx_head = 0;
            ch.rx_count = 0;
            ch.rx_overruns = 0;
        }
    }
    sys::log(0, "can: link reset (CONFIG required)");
    reply(src, M_CAN_DONE, &[1, 0, 0, 0]);
}

// ── Server main ────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn server_main(_info: *const BootInfo) -> ! {
    sys::log(0, "can: up (SLCAN-binary loopback)");

    unsafe {
        *STATE.get() = Some(State {
            channels: [Channel::empty(); MAX_CHANNELS],
            next_chan: 1,
            configured: false,
            nominal_kbps: 0,
            data_kbps: 0,
            mode_flags: 0,
            rx_frames: 0,
            tx_frames: 0,
            error_count: 0,
            overruns: 0,
            tx_err: 0,
            rx_err: 0,
            bus_state: CAN_BUS_STOPPED,
            decoder: Decoder::new(),
        });
    }

    // Self-test: exercise the codec round trip so a boot log shows the wire
    // format working before any client connects.
    self_test();

    loop {
        let (src, msg) = sys::receive(M_ANY);
        match msg.mtype {
            M_CAN_OPEN => serve_open(src, &msg),
            M_CAN_CLOSE => serve_close(src, &msg),
            M_CAN_DONE => serve_push_ack(src, &msg),
            M_CAN_SEND => serve_send(src, &msg),
            M_CAN_SEND_CONT => serve_send_cont(src, &msg),
            M_CAN_RECV => serve_recv(src, &msg),
            M_CAN_SUBSCRIBE => serve_subscribe(src, &msg),
            M_CAN_UNSUBSCRIBE => serve_unsubscribe(src, &msg),
            M_CAN_GET_STATUS => serve_get_status(src, &msg),
            M_CAN_CONFIG => serve_config(src, &msg),
            M_CAN_RESET => serve_reset(src, &msg),
            _ => {
                // Unknown request — drop it without replying.
            }
        }
    }
}

/// Decode a complete byte slice with a fresh decoder (self-test helper).
fn decode_once(bytes: &[u8]) -> Option<WireFrame> {
    let mut dec = Decoder::new();
    let mut got = None;
    for &b in bytes {
        if let Some(f) = dec.feed(b) {
            got = Some(f);
        }
    }
    got
}

/// Boot-time codec self-test: classic and 64-byte CAN-FD data frames,
/// ACK/STATUS/ERROR device frames, and CRC rejection.
fn self_test() {
    let mut ok = true;

    // Classic 8-byte data frame, standard ID.
    let data = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let mut wire = [0u8; slcan::MAX_FRAME];
    let n = slcan::encode_data(0x0C0, 8, &data, false, &mut wire);
    match decode_once(&wire[..n]) {
        Some(WireFrame::Data {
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
    let n = slcan::encode_data(CAN_IDE | 0x1AB_CDE, 15, &fd_data, true, &mut wire);
    match decode_once(&wire[..n]) {
        Some(WireFrame::Data {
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
    let n = slcan::encode_ack(0x0C0, 7, slcan::ACK_RESULT_OK, &mut wire);
    match decode_once(&wire[..n]) {
        Some(WireFrame::Ack {
            can_id,
            seq,
            result,
        }) => {
            ok &= can_id == 0x0C0 && seq == 7 && result == slcan::ACK_RESULT_OK;
        }
        _ => ok = false,
    }
    let n = slcan::encode_status(0, 1, 2, 3, 4, 5, &mut wire);
    match decode_once(&wire[..n]) {
        Some(WireFrame::Status {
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
    let n = slcan::encode_error(0x81, 9, 10, 2, &mut wire);
    match decode_once(&wire[..n]) {
        Some(WireFrame::Error {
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
    let n = slcan::encode_data(0x0C0, 8, &data, false, &mut wire);
    let mut bad = wire;
    bad[4] ^= 0x01;
    let corrupted_ok = decode_once(&bad[..n]).is_none();

    if ok && corrupted_ok {
        sys::log(
            0,
            "can: codec self-test OK (classic, FD-64, ACK/STATUS/ERROR, CRC reject)",
        );
    } else {
        sys::log(1, "can: codec self-test FAILED");
    }
}
