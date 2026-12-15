//! Pure CAN-server state machine.
//!
//! The complete IPC-visible behaviour of the `can` server lives here: the
//! channel table, subscription filters, poll queues, push throttling,
//! segmented Tx reassembly, the loopback link, and bus-status accounting.
//! There is no syscall, heap, or hardware dependency; outbound messages go
//! to a [`Sink`] supplied by the caller.  `servers/can` implements that
//! trait over Tanix IPC, while the tests at the bottom of this file drive
//! the machine directly on the host.

use crate::abi::*;
use crate::slcan::{self, dlc_to_bytes, Decoder, Frame as WireFrame};

// ── Resource limits (fixed tables, no heap) ─────────────────────────────────

/// Simultaneous open channels.
pub const MAX_CHANNELS: usize = 8;
/// Filter subscriptions per channel.
pub const MAX_SUBS_PER_CHAN: usize = 4;
/// Rx frame queue depth per channel (poll mode).
pub const CAN_RX_DEPTH: usize = 16;
/// Maximum CAN-FD payload carried by one frame.
pub const CAN_MAX_DATA: usize = 64;
/// Bytes in the first M_CAN_SEND / M_CAN_RECV message (data[3..8]).
pub const FIRST_CHUNK: usize = 20;
/// Bytes in one continuation message (data[2..8]).
pub const CONT_CHUNK: usize = 24;

// ── IPC message ─────────────────────────────────────────────────────────────

/// One IPC message, layout-compatible with `tanix_libsys::abi::Message`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    /// Message type (see the `M_CAN_*` constants).
    pub mtype: u32,
    /// Payload words, interpreted per `mtype`.
    pub data: [u32; 8],
}

impl Message {
    pub const fn new(mtype: u32) -> Self {
        Self {
            mtype,
            data: [0u32; 8],
        }
    }
}

/// Destination for the state machine's outbound messages and log lines.
pub trait Sink {
    /// Deliver one message.  Returns `false` when the destination no longer
    /// exists (the server then closes the associated channel).
    fn send(&mut self, dst: u32, msg: &Message) -> bool;

    /// Emit a diagnostic line.  The default implementation discards it.
    fn log(&mut self, _level: u32, _text: &str) {}
}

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

impl State {
    const fn new() -> Self {
        Self {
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
        }
    }
}

/// The CAN server state machine.
pub struct Machine {
    state: State,
}

impl Machine {
    pub const fn new() -> Self {
        Self {
            state: State::new(),
        }
    }

    /// Handle one request message from `src`.
    pub fn handle<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        match msg.mtype {
            M_CAN_OPEN => self.serve_open(src, msg, sink),
            M_CAN_CLOSE => self.serve_close(src, msg, sink),
            M_CAN_DONE => self.serve_push_ack(src, msg, sink),
            M_CAN_SEND => self.serve_send(src, msg, sink),
            M_CAN_SEND_CONT => self.serve_send_cont(src, msg, sink),
            M_CAN_RECV => self.serve_recv(src, msg, sink),
            M_CAN_SUBSCRIBE => self.serve_subscribe(src, msg, sink),
            M_CAN_UNSUBSCRIBE => self.serve_unsubscribe(src, msg, sink),
            M_CAN_GET_STATUS => self.serve_get_status(src, msg, sink),
            M_CAN_CONFIG => self.serve_config(src, msg, sink),
            M_CAN_RESET => self.serve_reset(src, msg, sink),
            _ => {
                // Unknown request — drop it without replying.
            }
        }
    }

    fn find_channel(&self, chan: u32, owner: u32) -> Option<usize> {
        self.state
            .channels
            .iter()
            .position(|c| c.chan == chan && c.chan != 0 && c.owner == owner)
    }

    fn close_channel_by_chan(&mut self, chan: u32) {
        if let Some(i) = self.state.channels.iter().position(|c| c.chan == chan) {
            self.state.channels[i] = Channel::empty();
        }
    }

    /// Deliver one received bus frame to every channel whose subscriptions
    /// match.  Push subscriptions bypass the poll queue; if a push is already
    /// outstanding, one frame is held for delivery after the client's ack.
    fn deliver_data<S: Sink>(
        &mut self,
        sink: &mut S,
        can_id: u32,
        dlc: u8,
        seq: u8,
        data: &[u8],
        fd_brs: bool,
    ) {
        let slot = slot_from_frame(can_id, dlc, seq, data, fd_brs, false);
        let mut actions: [Option<(u32, u32, RxSlot)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
        let mut dropped = false;

        {
            for (i, ch) in self.state.channels.iter_mut().enumerate() {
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
                self.state.overruns = self.state.overruns.wrapping_add(1);
            }
        }

        for action in actions.into_iter().flatten() {
            let (dst, chan, slot) = action;
            if !send_frame(sink, dst, chan, &slot, false, 1) {
                self.close_channel_by_chan(chan);
            }
        }
    }

    /// Notify ERROR_NOTIFY channels of a device error frame.
    fn notify_error<S: Sink>(
        &mut self,
        sink: &mut S,
        flags: u8,
        tx_err: u8,
        rx_err: u8,
        bus_state: u32,
    ) {
        let mut targets: [Option<(u32, u32)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
        for (i, ch) in self.state.channels.iter().enumerate() {
            if ch.chan != 0 && ch.error_notify {
                targets[i] = Some((ch.owner, ch.chan));
            }
        }
        for (dst, chan) in targets.into_iter().flatten() {
            let mut m = Message::new(M_CAN_ERROR);
            m.data[0] = chan;
            m.data[1] = flags as u32;
            m.data[2] = tx_err as u32;
            m.data[3] = rx_err as u32;
            m.data[4] = bus_state;
            if !sink.send(dst, &m) {
                self.close_channel_by_chan(chan);
            }
        }
    }

    /// Push a STATUS update to every ERROR_NOTIFY channel after a bus-state
    /// transition.
    fn notify_status_change<S: Sink>(&mut self, sink: &mut S) {
        let mut targets: [Option<(u32, u32)>; MAX_CHANNELS] = [None; MAX_CHANNELS];
        for (i, ch) in self.state.channels.iter().enumerate() {
            if ch.chan != 0 && ch.error_notify {
                targets[i] = Some((ch.owner, ch.chan));
            }
        }
        for (dst, chan) in targets.into_iter().flatten() {
            reply_status(sink, dst, &self.state, chan);
        }
    }

    /// Handle one decoded device→host frame.  Used by the real UART path and
    /// by the loopback backend's synthesised ACK.
    pub fn handle_device_frame<S: Sink>(&mut self, sink: &mut S, frame: WireFrame) {
        match frame {
            WireFrame::Data {
                can_id,
                dlc,
                data,
                data_len,
                fd,
            } => {
                self.state.rx_frames = self.state.rx_frames.wrapping_add(1);
                self.deliver_data(sink, can_id, dlc, 0, &data[..data_len], fd);
            }
            WireFrame::Ack {
                can_id,
                seq,
                result,
            } => {
                let mut matched = false;
                let mut dropped = false;
                {
                    for ch in self.state.channels.iter_mut() {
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
                                self.state.error_count = self.state.error_count.wrapping_add(1);
                            }
                            break;
                        }
                    }
                    if dropped {
                        self.state.overruns = self.state.overruns.wrapping_add(1);
                    }
                }

                if matched {
                    match result {
                        slcan::ACK_RESULT_ARB_LOST => {
                            self.notify_error(
                                sink,
                                1 << 7,
                                self.state.tx_err,
                                self.state.rx_err,
                                self.state.bus_state,
                            );
                        }
                        slcan::ACK_RESULT_BUS_OFF => {
                            self.state.bus_state = CAN_BUS_OFF;
                            let (tx_err, rx_err) = (self.state.tx_err, self.state.rx_err);
                            self.notify_error(sink, 0, tx_err, rx_err, CAN_BUS_OFF);
                            self.notify_status_change(sink);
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
                let old = self.state.bus_state;
                self.state.bus_state = bus_state as u32;
                self.state.tx_err = tx_err;
                self.state.rx_err = rx_err;
                self.state.rx_frames = rx_frames;
                self.state.tx_frames = tx_frames;
                self.state.error_count = error_count;
                if old != self.state.bus_state {
                    self.notify_status_change(sink);
                }
            }
            WireFrame::Error {
                flags,
                tx_err,
                rx_err,
                bus_state,
            } => {
                let old = self.state.bus_state;
                self.state.tx_err = tx_err;
                self.state.rx_err = rx_err;
                self.state.bus_state = bus_state as u32;
                self.state.error_count = self.state.error_count.wrapping_add(1);
                let new = self.state.bus_state;
                self.notify_error(sink, flags, tx_err, rx_err, new);
                if old != new {
                    self.notify_status_change(sink);
                }
            }
        }
    }

    /// Run one frame through the loopback path: encode as host→device, decode
    /// through the same codec the UART will use, deliver it to subscribers,
    /// then synthesise the STM32's ACK and let the normal ACK path raise
    /// Tx-done.
    fn loopback_frame<S: Sink>(
        &mut self,
        sink: &mut S,
        can_id: u32,
        dlc: u8,
        data: &[u8],
        seq: u8,
    ) {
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
        for &b in &wire[..wire_len] {
            if let Some(f) = self.state.decoder.feed(b) {
                decoded[0] = Some(f);
            }
        }

        // The STM32 acknowledges a successfully transmitted frame.  Feeding a
        // real ACK frame through the decoder exercises the same path the UART
        // backend will use.
        let mut ack = [0u8; slcan::MAX_FRAME];
        let ack_len = slcan::encode_ack(id_field, seq, slcan::ACK_RESULT_OK, &mut ack);
        for &b in &ack[..ack_len] {
            if let Some(f) = self.state.decoder.feed(b) {
                decoded[1] = Some(f);
            }
        }

        for frame in decoded.into_iter().flatten() {
            self.handle_device_frame(sink, frame);
        }
    }

    fn transmit<S: Sink>(
        &mut self,
        sink: &mut S,
        idx: usize,
        can_id: u32,
        dlc: u8,
        seq: u8,
        data: &[u8],
    ) {
        let id_field = can_id & !CAN_BRS;
        {
            self.state.tx_frames = self.state.tx_frames.wrapping_add(1);
            let ch = &mut self.state.channels[idx];
            ch.last_tx_seq = seq;
            ch.last_tx_id = id_field;
            ch.awaiting_ack = true;
            ch.pending_tx = None;
        }
        self.loopback_frame(sink, can_id, dlc, data, seq);
    }

    // ── IPC handlers ───────────────────────────────────────────────────────

    fn serve_open<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let flags = msg.data[0];
        let slot = self.state.channels.iter().position(|c| c.chan == 0);
        match slot {
            None => {
                reply(sink, src, M_CAN_OPEN_REPLY, &[0, 0, 0]);
            }
            Some(i) => {
                // Pick a handle that is not currently in use, even after wrap.
                let mut chan = self.state.next_chan.max(1);
                while self.state.channels.iter().any(|c| c.chan == chan) {
                    chan = chan.wrapping_add(1).max(1);
                }
                self.state.next_chan = chan.wrapping_add(1).max(1);
                self.state.channels[i] = Channel {
                    chan,
                    owner: src,
                    tx_enabled: flags & CAN_OPEN_TX_ENABLE != 0,
                    error_notify: flags & CAN_OPEN_ERROR_NOTIFY != 0,
                    ..Channel::empty()
                };
                reply(sink, src, M_CAN_OPEN_REPLY, &[chan, 1, 0]);
            }
        }
    }

    fn serve_close<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let ok = match self.find_channel(msg.data[0], src) {
            Some(i) => {
                self.state.channels[i] = Channel::empty();
                true
            }
            None => false,
        };
        reply(sink, src, M_CAN_DONE, &[ok as u32]);
    }

    fn serve_subscribe<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let (chan, filter_id, filter_mask, sub_flags) =
            (msg.data[0], msg.data[1], msg.data[2], msg.data[3]);
        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(sink, src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN]);
                return;
            }
        };
        let ch = &mut self.state.channels[idx];
        match ch.subs.iter().position(|s| !s.active) {
            None => {
                reply(sink, src, M_CAN_DONE, &[0, 0, 0]); // table_full
            }
            Some(sub_id) => {
                ch.subs[sub_id] = Sub {
                    filter_id: filter_id & (CAN_ID_MASK | CAN_IDE),
                    filter_mask: filter_mask & (CAN_ID_MASK | CAN_IDE),
                    allow_rtr: sub_flags & 0b01 != 0,
                    push: sub_flags & 0b10 != 0,
                    active: true,
                };
                reply(sink, src, M_CAN_DONE, &[1, sub_id as u32, 0]);
            }
        }
    }

    fn serve_unsubscribe<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let (chan, sub_id) = (msg.data[0], msg.data[1]);
        let ok = match self.find_channel(chan, src) {
            Some(i) if (sub_id as usize) < MAX_SUBS_PER_CHAN => {
                let ch = &mut self.state.channels[i];
                let was = ch.subs[sub_id as usize].active;
                ch.subs[sub_id as usize] = Sub::empty();
                was
            }
            _ => false,
        };
        reply(sink, src, M_CAN_DONE, &[ok as u32]);
    }

    fn serve_send<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let (chan, can_id, dlc_seq) = (msg.data[0], msg.data[1], msg.data[2]);
        let dlc = (dlc_seq & 0xFF) as u8;
        let seq = ((dlc_seq >> 8) & 0xFF) as u8;
        let more = dlc_seq & (1 << 16) != 0;

        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(
                    sink,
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
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0],
                );
                return;
            }
        };

        {
            let st = &self.state;
            let ch = &st.channels[idx];
            if !ch.tx_enabled {
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_NO_TX_PERMISSION, 0],
                );
                return;
            }
            if st.bus_state == CAN_BUS_OFF {
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_BUS_OFF, 0],
                );
                return;
            }
            if !st.configured {
                reply(
                    sink,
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
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0],
                );
                return;
            }
            let ch = &mut self.state.channels[idx];
            if ch.pending_tx.is_some() {
                reply(sink, src, M_CAN_DONE, &[0, seq as u32, CAN_REASON_BUSY, 1]);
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
            reply(sink, src, M_CAN_DONE, &[1, seq as u32, 0, 1]);
            return;
        }

        if more {
            // A short frame cannot have a continuation.
            reply(
                sink,
                src,
                M_CAN_DONE,
                &[0, seq as u32, CAN_REASON_BAD_LENGTH, 0],
            );
            return;
        }

        self.transmit(sink, idx, can_id, dlc, seq, &payload[..n]);
        reply(sink, src, M_CAN_DONE, &[1, seq as u32, 0, 0]);
    }

    fn serve_send_cont<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let chan = msg.data[0];
        let seq_offset = msg.data[1];
        let seq = (seq_offset & 0xFF) as u8;
        let offset = ((seq_offset >> 8) & 0xFF) as usize;
        let more = seq_offset & (1 << 16) != 0;

        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(
                    sink,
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
            let ch = &mut self.state.channels[idx];
            let Some(pending) = ch.pending_tx.as_mut() else {
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_BAD_CONT, 0],
                );
                return;
            };
            if pending.seq != seq || pending.filled != offset {
                ch.pending_tx = None;
                reply(
                    sink,
                    src,
                    M_CAN_DONE,
                    &[0, seq as u32, CAN_REASON_BAD_CONT, 0],
                );
                return;
            }

            let remaining = pending.total_len - pending.filled;
            let n = remaining.min(CONT_CHUNK);
            pending.data[pending.filled..pending.filled + n].copy_from_slice(&chunk[..n]);
            pending.filled += n;

            if pending.filled < pending.total_len {
                if !more {
                    ch.pending_tx = None;
                    reply(
                        sink,
                        src,
                        M_CAN_DONE,
                        &[0, seq as u32, CAN_REASON_BAD_CONT, 0],
                    );
                    return;
                }
                reply(sink, src, M_CAN_DONE, &[1, seq as u32, 0, 1]);
                return;
            }

            // Final fragment: hand the assembled frame to the link.
            let p = pending;
            complete = Some((p.can_id, p.dlc, p.seq, p.data, p.total_len));
            ch.pending_tx = None;
        }

        if let Some((can_id, dlc, seq, data, len)) = complete {
            self.transmit(sink, idx, can_id, dlc, seq, &data[..len]);
            reply(sink, src, M_CAN_DONE, &[1, seq as u32, 0, 0]);
        }
    }

    fn serve_recv<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let chan = msg.data[0];
        let max_frames = msg.data[1].clamp(1, 4) as usize;
        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(sink, src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
                return;
            }
        };

        // Drain up to `max_frames` slots, then report the batch size in every
        // M_CAN_RECV so the client knows how many data messages to expect.
        let mut batch = [RxSlot::empty(); 4];
        let mut count = 0usize;
        let overrun;
        {
            let ch = &mut self.state.channels[idx];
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
                sink,
                src,
                M_CAN_RECV,
                &[chan, 0, if overrun { 1 << 24 } else { 0 }, 0, 0, 0, 0, 0],
            );
            return;
        }

        for (i, slot) in batch[..count].iter().enumerate() {
            if !send_frame(sink, src, chan, slot, overrun && i == 0, count as u8) {
                self.close_channel_by_chan(chan);
                return;
            }
        }
    }

    fn serve_push_ack<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let chan = msg.data[0];
        let Some(idx) = self.find_channel(chan, src) else {
            return;
        };
        let mut held = None;
        {
            let ch = &mut self.state.channels[idx];
            ch.push_pending = false;
            if let Some(slot) = ch.push_held.take() {
                ch.push_pending = true;
                held = Some(slot);
            }
        }
        if let Some(slot) = held {
            if !send_frame(sink, src, chan, &slot, false, 1) {
                self.close_channel_by_chan(chan);
            }
        }
    }

    fn serve_get_status<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let chan = msg.data[0];
        if chan != 0 && self.find_channel(chan, src).is_none() {
            reply(sink, src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
            return;
        }
        reply_status(sink, src, &self.state, chan);
    }

    fn serve_config<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let (chan, nominal_kbps, data_kbps, mode_flags) =
            (msg.data[0], msg.data[1], msg.data[2], msg.data[3]);

        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(
                    sink,
                    src,
                    M_CAN_STATUS,
                    &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
                );
                return;
            }
        };
        if !self.state.channels[idx].tx_enabled {
            reply(
                sink,
                src,
                M_CAN_STATUS,
                &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
            );
            return;
        }
        if self.state.configured {
            // Idempotent: a second CONFIG while running returns the live status
            // unchanged.  Use M_CAN_RESET first to change bus timing.
            reply_status(sink, src, &self.state, chan);
            return;
        }
        if nominal_kbps == 0 || nominal_kbps > 1000 || data_kbps > 8000 || mode_flags & !0x7 != 0 {
            reply(
                sink,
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
                sink,
                src,
                M_CAN_STATUS,
                &[chan, CAN_BUS_STOPPED, 0, 0, 0, 0, 0, 0],
            );
            return;
        }

        self.state.configured = true;
        self.state.nominal_kbps = nominal_kbps;
        self.state.data_kbps = data_kbps;
        self.state.mode_flags = mode_flags;
        self.state.tx_err = 0;
        self.state.rx_err = 0;
        self.state.rx_frames = 0;
        self.state.tx_frames = 0;
        self.state.overruns = 0;
        self.state.error_count = 0;
        self.state.bus_state = CAN_BUS_ERROR_ACTIVE;
        self.state.decoder.reset();

        let mut b = LogBuf::new();
        b.push_str("can: bus configured ");
        b.push_dec(nominal_kbps);
        b.push_str("k (data ");
        b.push_dec(data_kbps);
        b.push_str("k) — loopback active");
        sink.log(0, b.as_str());

        reply_status(sink, src, &self.state, chan);
    }

    fn serve_reset<S: Sink>(&mut self, src: u32, msg: &Message, sink: &mut S) {
        let chan = msg.data[0];
        let idx = match self.find_channel(chan, src) {
            Some(i) => i,
            None => {
                reply(sink, src, M_CAN_DONE, &[0, 0, CAN_REASON_INVALID_CHAN, 0]);
                return;
            }
        };
        if !self.state.channels[idx].tx_enabled {
            reply(
                sink,
                src,
                M_CAN_DONE,
                &[0, 0, CAN_REASON_NO_TX_PERMISSION, 0],
            );
            return;
        }

        let mut wire = [0u8; slcan::MAX_FRAME];
        let _ = slcan::encode_reset(&mut wire);

        self.state.configured = false;
        self.state.nominal_kbps = 0;
        self.state.data_kbps = 0;
        self.state.mode_flags = 0;
        self.state.tx_err = 0;
        self.state.rx_err = 0;
        self.state.rx_frames = 0;
        self.state.tx_frames = 0;
        self.state.overruns = 0;
        self.state.error_count = 0;
        self.state.bus_state = CAN_BUS_STOPPED;
        self.state.decoder.reset();
        for ch in self.state.channels.iter_mut() {
            ch.pending_tx = None;
            ch.push_held = None;
            ch.push_pending = false;
            ch.awaiting_ack = false;
            ch.rx_head = 0;
            ch.rx_count = 0;
            ch.rx_overruns = 0;
        }
        sink.log(0, "can: link reset (CONFIG required)");
        reply(sink, src, M_CAN_DONE, &[1, 0, 0, 0]);
    }
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

// ── Stateless helpers ───────────────────────────────────────────────────────

fn reply<S: Sink>(sink: &mut S, dst: u32, mtype: u32, data: &[u32]) -> bool {
    let mut m = Message::new(mtype);
    for (i, v) in data.iter().take(8).enumerate() {
        m.data[i] = *v;
    }
    sink.send(dst, &m)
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

fn reply_status<S: Sink>(sink: &mut S, dst: u32, st: &State, chan: u32) {
    reply(sink, dst, M_CAN_STATUS, &status_data(st, chan));
}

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
fn send_frame<S: Sink>(
    sink: &mut S,
    dst: u32,
    chan: u32,
    slot: &RxSlot,
    overrun: bool,
    batch_count: u8,
) -> bool {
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
    if !sink.send(dst, &m) {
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
        if !sink.send(dst, &c) {
            return false;
        }
        off += n;
    }
    true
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

// ── Tiny log builder (no `core::fmt` formatting machinery) ──────────────────

struct LogBuf {
    buf: [u8; 96],
    len: usize,
}

impl LogBuf {
    const fn new() -> Self {
        Self {
            buf: [0u8; 96],
            len: 0,
        }
    }

    fn push_str(&mut self, s: &str) {
        for &b in s.as_bytes() {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
    }

    fn push_dec(&mut self, v: u32) {
        let mut tmp = [0u8; 10];
        let mut n = v;
        let mut i = tmp.len();
        if n == 0 {
            tmp[i - 1] = b'0';
            i -= 1;
        } else {
            while n > 0 {
                i -= 1;
                tmp[i] = b'0' + (n % 10) as u8;
                n /= 10;
            }
        }
        self.push_str(core::str::from_utf8(&tmp[i..]).unwrap_or("?"));
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slcan::{bytes_to_dlc, dlc_to_bytes, ACK_RESULT_BUS_OFF};
    use std::string::{String, ToString};
    use std::vec::Vec;

    // ── Capture sink ───────────────────────────────────────────────────────

    #[derive(Default)]
    struct Capture {
        sent: Vec<(u32, Message)>,
        logs: Vec<(u32, String)>,
        fail_dst: Option<u32>,
    }

    impl Capture {
        fn new() -> Self {
            Self::default()
        }

        fn clear(&mut self) {
            self.sent.clear();
        }

        fn last(&self, mtype: u32) -> Message {
            self.sent
                .iter()
                .rev()
                .find(|(_, m)| m.mtype == mtype)
                .map(|(_, m)| *m)
                .unwrap_or_else(|| panic!("no message of type {mtype:#x}"))
        }

        fn count(&self, mtype: u32) -> usize {
            self.sent.iter().filter(|(_, m)| m.mtype == mtype).count()
        }
    }

    impl Sink for Capture {
        fn send(&mut self, dst: u32, msg: &Message) -> bool {
            self.sent.push((dst, *msg));
            self.fail_dst != Some(dst)
        }

        fn log(&mut self, level: u32, text: &str) {
            self.logs.push((level, text.to_string()));
        }
    }

    // ── Request helpers ────────────────────────────────────────────────────

    fn request(mtype: u32) -> Message {
        Message::new(mtype)
    }

    fn open(m: &mut Machine, cap: &mut Capture, owner: u32, flags: u32) -> u32 {
        let mut req = request(M_CAN_OPEN);
        req.data[0] = flags;
        m.handle(owner, &req, cap);
        let reply = cap.last(M_CAN_OPEN_REPLY);
        assert_eq!(reply.data[1], 1, "open failed");
        reply.data[0]
    }

    fn try_open(m: &mut Machine, cap: &mut Capture, owner: u32, flags: u32) -> Message {
        let mut req = request(M_CAN_OPEN);
        req.data[0] = flags;
        m.handle(owner, &req, cap);
        cap.last(M_CAN_OPEN_REPLY)
    }

    fn subscribe(
        m: &mut Machine,
        cap: &mut Capture,
        owner: u32,
        chan: u32,
        filter_id: u32,
        filter_mask: u32,
        sub_flags: u32,
    ) -> Message {
        let mut req = request(M_CAN_SUBSCRIBE);
        req.data[0] = chan;
        req.data[1] = filter_id;
        req.data[2] = filter_mask;
        req.data[3] = sub_flags;
        m.handle(owner, &req, cap);
        cap.last(M_CAN_DONE)
    }

    fn configure(m: &mut Machine, cap: &mut Capture, owner: u32, chan: u32) -> Message {
        let mut req = request(M_CAN_CONFIG);
        req.data[0] = chan;
        req.data[1] = 500;
        req.data[2] = 2000;
        req.data[3] = 0;
        m.handle(owner, &req, cap);
        cap.last(M_CAN_STATUS)
    }

    fn send_request(
        chan: u32,
        can_id: u32,
        dlc: u8,
        seq: u8,
        more: bool,
        payload: &[u8],
    ) -> Message {
        let mut req = request(M_CAN_SEND);
        req.data[0] = chan;
        req.data[1] = can_id;
        req.data[2] = (dlc as u32) | ((seq as u32) << 8) | if more { 1 << 16 } else { 0 };
        pack_words(&mut req.data[3..8], payload);
        req
    }

    fn cont_request(chan: u32, seq: u8, offset: usize, more: bool, chunk: &[u8]) -> Message {
        let mut req = request(M_CAN_SEND_CONT);
        req.data[0] = chan;
        req.data[1] = (seq as u32) | ((offset as u32) << 8) | if more { 1 << 16 } else { 0 };
        pack_words(&mut req.data[2..8], chunk);
        req
    }

    fn poll(m: &mut Machine, cap: &mut Capture, owner: u32, chan: u32, max: u32) -> Vec<Message> {
        cap.clear();
        let mut req = request(M_CAN_RECV);
        req.data[0] = chan;
        req.data[1] = max;
        m.handle(owner, &req, cap);
        cap.sent.iter().map(|(_, m)| *m).collect()
    }

    fn done_reason(cap: &Capture) -> (u32, u32) {
        let d = cap.last(M_CAN_DONE);
        (d.data[0], d.data[2])
    }

    // ── Bus injection helpers ──────────────────────────────────────────────

    fn inject_data(m: &mut Machine, cap: &mut Capture, can_id: u32, payload: &[u8], fd: bool) {
        let mut data = [0u8; slcan::DATA_MAX_DATA];
        data[..payload.len()].copy_from_slice(payload);
        m.handle_device_frame(
            cap,
            WireFrame::Data {
                can_id,
                dlc: bytes_to_dlc(payload.len()),
                data,
                data_len: payload.len(),
                fd,
            },
        );
    }

    fn inject_remote(m: &mut Machine, cap: &mut Capture, can_id: u32, dlc: u8) {
        m.handle_device_frame(
            cap,
            WireFrame::Data {
                can_id: can_id | CAN_RTR,
                dlc,
                data: [0u8; slcan::DATA_MAX_DATA],
                data_len: 0,
                fd: false,
            },
        );
    }

    /// Parse a poll response into (RECV message, reconstructed payload) pairs.
    fn parse_recv(msgs: &[Message]) -> Vec<(Message, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < msgs.len() {
            match msgs[i].mtype {
                M_CAN_RECV => {
                    let m = msgs[i];
                    let dlc = (m.data[2] & 0xFF) as u8;
                    let len = if m.data[1] & CAN_RTR != 0 {
                        0
                    } else {
                        dlc_to_bytes(dlc)
                    };
                    // Empty-queue notification: not a data frame.
                    if m.data[1] == 0 && dlc == 0 && ((m.data[2] >> 16) & 0xFF) == 0 {
                        i += 1;
                        continue;
                    }
                    let mut data = std::vec![0u8; FIRST_CHUNK.min(len)];
                    unpack_words(&m.data[3..8], &mut data[..]);
                    i += 1;
                    while data.len() < len {
                        let c = msgs[i];
                        assert_eq!(c.mtype, M_CAN_RECV_CONT, "expected continuation");
                        let off = ((c.data[1] >> 8) & 0xFF) as usize;
                        assert_eq!(off, data.len(), "continuation offset");
                        let n = CONT_CHUNK.min(len - data.len());
                        let start = data.len();
                        data.resize(start + n, 0);
                        unpack_words(&c.data[2..8], &mut data[start..]);
                        i += 1;
                    }
                    out.push((m, data));
                }
                M_CAN_RECV_CONT => panic!("orphan M_CAN_RECV_CONT"),
                _ => i += 1,
            }
        }
        out
    }

    fn batch_count(m: &Message) -> u32 {
        (m.data[2] >> 16) & 0xFF
    }

    fn overrun_bit(m: &Message) -> bool {
        m.data[2] & (1 << 24) != 0
    }

    fn fd_bit(m: &Message) -> bool {
        m.data[2] & (1 << 25) != 0
    }

    // ── Channel lifecycle ──────────────────────────────────────────────────

    #[test]
    fn open_close_and_table_exhaustion() {
        let mut m = Machine::new();
        let mut cap = Capture::new();

        let a = open(&mut m, &mut cap, 10, CAN_OPEN_TX_ENABLE);
        let b = open(&mut m, &mut cap, 10, 0);
        assert_ne!(a, b);
        assert_ne!(a, 0);
        assert_ne!(b, 0);

        for _ in 0..(MAX_CHANNELS - 2) {
            open(&mut m, &mut cap, 10, 0);
        }
        let full = try_open(&mut m, &mut cap, 10, 0);
        assert_eq!(full.data[0], 0);
        assert_eq!(full.data[1], 0, "ninth channel must be rejected");

        // Wrong owner cannot close the channel.
        let mut close = request(M_CAN_CLOSE);
        close.data[0] = a;
        m.handle(11, &close, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 0);

        // The owner can, and the handle can be reused afterwards.
        m.handle(10, &close, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 1);
        m.handle(10, &close, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 0, "double close");

        let c = open(&mut m, &mut cap, 12, 0);
        assert_ne!(c, 0);
        assert_ne!(c, a);
        assert_ne!(c, b);
    }

    // ── Filtering ──────────────────────────────────────────────────────────

    #[test]
    fn subscription_filters_match_masks_ide_and_rtr() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 20;
        let chan = open(&mut m, &mut cap, owner, 0);

        let r = subscribe(&mut m, &mut cap, owner, chan, 0x100, 0x7FF, 0);
        assert_eq!(r.data[0], 1);
        assert_eq!(r.data[1], 0);

        inject_data(&mut m, &mut cap, 0x100, &[1], false);
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0.data[1], 0x100);
        assert_eq!(frames[0].1, [1]);

        // Different ID: no delivery.
        inject_data(&mut m, &mut cap, 0x101, &[2], false);
        assert!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).is_empty());

        // The IDE bit is outside the 0x7FF mask by design.
        inject_data(&mut m, &mut cap, CAN_IDE | 0x100, &[3], false);
        assert_eq!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).len(), 1);

        // Remote frame is rejected unless the subscription opts in.
        inject_remote(&mut m, &mut cap, 0x100, 4);
        assert!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).is_empty());

        let r = subscribe(&mut m, &mut cap, owner, chan, 0x100, 0x7FF, 0b01);
        assert_eq!(r.data[0], 1);
        assert_eq!(r.data[1], 1);

        inject_remote(&mut m, &mut cap, 0x100, 4);
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0.data[1], 0x100 | CAN_RTR);
        assert_eq!(frames[0].0.data[2] & 0xFF, 4);
        assert!(frames[0].1.is_empty());

        // Overlapping subscriptions OR together but deliver once.
        inject_data(&mut m, &mut cap, 0x100, &[4], false);
        assert_eq!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).len(), 1);

        // Masked compare: 0x120/0x7F0 matches 0x123 but not 0x133.
        let r = subscribe(&mut m, &mut cap, owner, chan, 0x120, 0x7F0, 0);
        let sub2 = r.data[1];
        assert_eq!(r.data[0], 1);
        inject_data(&mut m, &mut cap, 0x123, &[5], false);
        assert_eq!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).len(), 1);
        inject_data(&mut m, &mut cap, 0x133, &[6], false);
        assert!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).is_empty());

        // Unsubscribe drops only that filter.
        let mut unsub = request(M_CAN_UNSUBSCRIBE);
        unsub.data[0] = chan;
        unsub.data[1] = sub2;
        m.handle(owner, &unsub, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 1);
        inject_data(&mut m, &mut cap, 0x123, &[7], false);
        assert!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).is_empty());

        // Out-of-range sub id and wrong owner are rejected.
        unsub.data[1] = MAX_SUBS_PER_CHAN as u32;
        m.handle(owner, &unsub, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 0);
        unsub.data[1] = sub2;
        m.handle(owner + 1, &unsub, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 0);
    }

    #[test]
    fn subscription_table_has_a_fixed_capacity() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 21;
        let chan = open(&mut m, &mut cap, owner, 0);
        for i in 0..MAX_SUBS_PER_CHAN {
            let r = subscribe(&mut m, &mut cap, owner, chan, 0x200 + i as u32, 0x7FF, 0);
            assert_eq!(r.data[0], 1);
        }
        let r = subscribe(&mut m, &mut cap, owner, chan, 0x300, 0x7FF, 0);
        assert_eq!(r.data[0], 0);
        assert_eq!(r.data[2], 0, "table_full reason");
    }

    // ── Queue / batching / overrun ─────────────────────────────────────────

    #[test]
    fn recv_batches_and_reports_the_batch_size() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 30;
        let chan = open(&mut m, &mut cap, owner, 0);
        subscribe(&mut m, &mut cap, owner, chan, 0x200, 0x7FF, 0);
        cap.clear();

        for i in 0..4u8 {
            inject_data(&mut m, &mut cap, 0x200, &[i], false);
        }
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 4);
        for (i, (msg, data)) in frames.iter().enumerate() {
            assert_eq!(batch_count(msg), 4);
            assert!(!overrun_bit(msg));
            assert_eq!(data, &[i as u8]);
        }

        // Empty queue: one RECV with id 0 and batch_count 0.
        let empty = poll(&mut m, &mut cap, owner, chan, 4);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].data[1], 0);
        assert_eq!(batch_count(&empty[0]), 0);

        // Requests are clamped to 1..4.
        for i in 0..3u8 {
            inject_data(&mut m, &mut cap, 0x200, &[0x10 + i], false);
        }
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 99));
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|(msg, _)| batch_count(msg) == 3));

        for i in 0..2u8 {
            inject_data(&mut m, &mut cap, 0x200, &[0x20 + i], false);
        }
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 0));
        assert_eq!(frames.len(), 1);
        assert_eq!(batch_count(&frames[0].0), 1);
        assert_eq!(frames[0].1, [0x20]);
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 0));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].1, [0x21]);
    }

    #[test]
    fn rx_overrun_drops_the_oldest_frame_and_reports_once() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 31;
        let chan = open(&mut m, &mut cap, owner, 0);
        subscribe(&mut m, &mut cap, owner, chan, 0x300, 0x7FF, 0);
        cap.clear();

        let total = CAN_RX_DEPTH + 2;
        for i in 0..total {
            inject_data(&mut m, &mut cap, 0x300, &[i as u8], false);
        }

        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 4);
        assert!(overrun_bit(&frames[0].0), "overrun reported on first frame");
        assert_eq!(frames[0].1, [2], "two oldest frames were dropped");
        assert_eq!(batch_count(&frames[0].0), 4);
        assert!(!overrun_bit(&frames[1].0), "edge-triggered flag");

        let mut seen = frames.len();
        loop {
            let rest = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
            if rest.is_empty() {
                break;
            }
            assert!(rest.iter().all(|(m, _)| !overrun_bit(m)));
            seen += rest.len();
            if rest.len() < 4 {
                break;
            }
        }
        assert_eq!(seen, CAN_RX_DEPTH);

        // Cumulative count in STATUS.
        let mut status = request(M_CAN_GET_STATUS);
        status.data[0] = 0;
        m.handle(owner, &status, &mut cap);
        let st = cap.last(M_CAN_STATUS);
        assert_eq!(st.data[7], 2);
        assert_eq!(st.data[4], total as u32);
    }

    // ── Push mode ──────────────────────────────────────────────────────────

    #[test]
    fn push_mode_holds_one_frame_and_acks_release_it() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 40;
        let chan = open(&mut m, &mut cap, owner, 0);
        let r = subscribe(&mut m, &mut cap, owner, chan, 0x400, 0x7FF, 0b10);
        assert_eq!(r.data[0], 1);
        cap.clear();

        inject_data(&mut m, &mut cap, 0x400, &[1], false);
        assert_eq!(cap.count(M_CAN_RECV), 1);
        let first = cap.last(M_CAN_RECV);
        assert_eq!(first.data[1], 0x400);
        assert_eq!(first.data[2] & 0xFF, 1);

        // One push outstanding: hold exactly one, drop the rest.
        inject_data(&mut m, &mut cap, 0x400, &[2], false);
        assert_eq!(cap.count(M_CAN_RECV), 1, "second frame is held");
        inject_data(&mut m, &mut cap, 0x400, &[3], false);
        assert_eq!(cap.count(M_CAN_RECV), 1, "third frame is dropped");

        let mut ack = request(M_CAN_DONE);
        ack.data[0] = chan;
        m.handle(owner, &ack, &mut cap);
        let held = cap.last(M_CAN_RECV);
        assert_eq!(held.data[1], 0x400);
        assert_eq!(held.data[2] & 0xFF, 1);
        // Reconstruct the held payload (1 byte) from data[3].
        assert_eq!(held.data[3] & 0xFF, 2);

        // A duplicate ack with no held frame is a no-op.
        let before = cap.count(M_CAN_RECV);
        m.handle(owner, &ack, &mut cap);
        assert_eq!(cap.count(M_CAN_RECV), before);

        // The drop set the channel's edge-triggered overrun flag.
        let empty = poll(&mut m, &mut cap, owner, chan, 4);
        assert_eq!(empty.len(), 1);
        assert!(overrun_bit(&empty[0]));
        assert_eq!(batch_count(&empty[0]), 0);
    }

    // ── Transmit path and loopback ─────────────────────────────────────────

    #[test]
    fn classic_send_loops_back_and_generates_tx_done() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 50;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        subscribe(&mut m, &mut cap, owner, chan, 0x500, 0x7FF, 0);
        configure(&mut m, &mut cap, owner, chan);
        cap.clear();

        let payload = [1, 2, 3, 4, 5, 6, 7, 8];
        m.handle(
            owner,
            &send_request(chan, 0x500, 8, 9, false, &payload),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (1, 0));

        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.data[1], 0x500);
        assert_eq!(frames[0].0.data[2] & 0xFF, 8);
        assert_eq!(frames[0].1, payload);

        let tx_done = frames[1].0;
        assert_eq!(tx_done.data[1], 0x500 | CAN_BRS);
        assert_eq!(tx_done.data[2] & 0xFF, 0, "tx-done DLC is zero");
        assert_eq!((tx_done.data[2] >> 8) & 0xFF, 9, "seq echo");
        assert_eq!(batch_count(&tx_done), 2);
        assert!(frames[1].1.is_empty());

        let mut status = request(M_CAN_GET_STATUS);
        status.data[0] = chan;
        m.handle(owner, &status, &mut cap);
        let st = cap.last(M_CAN_STATUS);
        assert_eq!(st.data[4], 1, "loopback Rx frame counted");
        assert_eq!(st.data[5], 1, "Tx frame counted");
    }

    #[test]
    fn remote_send_carries_no_payload() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 51;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        subscribe(&mut m, &mut cap, owner, chan, 0x510, 0x7FF, 0b01);
        configure(&mut m, &mut cap, owner, chan);
        cap.clear();

        m.handle(
            owner,
            &send_request(chan, 0x510 | CAN_RTR, 4, 2, false, &[]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (1, 0));

        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.data[1], 0x510 | CAN_RTR);
        assert_eq!(frames[0].0.data[2] & 0xFF, 4);
        assert!(frames[0].1.is_empty());
        assert_eq!(frames[1].0.data[1], 0x510 | CAN_RTR | CAN_BRS);
    }

    #[test]
    fn long_frame_is_reassembled_from_continuations() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 52;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        subscribe(&mut m, &mut cap, owner, chan, 0x600, 0x7FF, 0);
        configure(&mut m, &mut cap, owner, chan);
        cap.clear();

        let mut payload = [0u8; 64];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = i as u8;
        }
        let id = 0x600 | CAN_BRS;

        m.handle(
            owner,
            &send_request(chan, id, 15, 5, true, &payload[..FIRST_CHUNK]),
            &mut cap,
        );
        let d = cap.last(M_CAN_DONE);
        assert_eq!((d.data[0], d.data[1], d.data[3]), (1, 5, 1));

        // A second first-fragment while one is in flight is rejected.
        m.handle(
            owner,
            &send_request(chan, id, 15, 6, true, &payload[..FIRST_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BUSY));

        m.handle(
            owner,
            &cont_request(chan, 5, FIRST_CHUNK, true, &payload[20..44]),
            &mut cap,
        );
        let d = cap.last(M_CAN_DONE);
        assert_eq!((d.data[0], d.data[1], d.data[3]), (1, 5, 1));

        m.handle(
            owner,
            &cont_request(chan, 5, FIRST_CHUNK + CONT_CHUNK, false, &payload[44..64]),
            &mut cap,
        );
        let d = cap.last(M_CAN_DONE);
        assert_eq!((d.data[0], d.data[1], d.data[3]), (1, 5, 0));

        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert_eq!(frames.len(), 2);
        let data = &frames[0];
        assert_eq!(data.1, payload);
        assert_eq!(data.0.data[1], 0x600);
        assert_eq!(batch_count(&data.0), 2);
        assert!(fd_bit(&data.0));
        // Two continuation messages: 24 bytes and the final 20 bytes.
        assert_eq!(frames[0].1.len(), 64);

        let tx_done = frames[1].0;
        assert_eq!(tx_done.data[1], 0x600 | CAN_BRS);
        assert_eq!((tx_done.data[2] >> 8) & 0xFF, 5);
    }

    #[test]
    fn malformed_continuations_are_rejected() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 53;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        configure(&mut m, &mut cap, owner, chan);
        cap.clear();

        // No pending send.
        m.handle(
            owner,
            &cont_request(chan, 1, FIRST_CHUNK, false, &[0; CONT_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_CONT));

        // Wrong sequence number clears the pending state.
        let first20 = [0u8; FIRST_CHUNK];
        m.handle(
            owner,
            &send_request(chan, 0x610 | CAN_BRS, 15, 1, true, &first20),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (1, 0));
        m.handle(
            owner,
            &cont_request(chan, 2, FIRST_CHUNK, false, &[0; CONT_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_CONT));

        // Wrong byte offset also clears it.
        m.handle(
            owner,
            &send_request(chan, 0x610 | CAN_BRS, 15, 2, true, &first20),
            &mut cap,
        );
        m.handle(
            owner,
            &cont_request(chan, 2, FIRST_CHUNK + 1, false, &[0; CONT_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_CONT));

        // Missing MORE before the frame is complete.
        m.handle(
            owner,
            &send_request(chan, 0x610 | CAN_BRS, 15, 3, true, &first20),
            &mut cap,
        );
        m.handle(
            owner,
            &cont_request(chan, 3, FIRST_CHUNK, false, &[0; CONT_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_CONT));

        // A long first fragment without MORE, and a short one with MORE.
        m.handle(
            owner,
            &send_request(chan, 0x610, 15, 4, false, &first20),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_LENGTH));
        m.handle(
            owner,
            &send_request(chan, 0x610, 2, 5, true, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_LENGTH));

        // Invalid ID/DLC/length combinations.
        m.handle(
            owner,
            &send_request(chan, 0x610, 9, 6, false, &[0; 12]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_LENGTH));
        m.handle(
            owner,
            &send_request(chan, 0x800, 2, 7, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_LENGTH));
        m.handle(
            owner,
            &send_request(chan, 0x610, 16, 8, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_LENGTH));

        // Invalid channel.
        m.handle(
            owner,
            &send_request(chan + 100, 0x610, 2, 9, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_INVALID_CHAN));
    }

    #[test]
    fn send_requires_tx_permission_and_configuration() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 54;

        let rx_only = open(&mut m, &mut cap, owner, 0);
        m.handle(
            owner,
            &send_request(rx_only, 0x620, 2, 1, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_NO_TX_PERMISSION));

        let tx = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        m.handle(
            owner,
            &send_request(tx, 0x620, 2, 2, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_NOT_CONFIGURED));

        // Invalid CONFIG leaves the bus stopped.
        let mut cfg = request(M_CAN_CONFIG);
        cfg.data[0] = tx;
        cfg.data[1] = 0;
        m.handle(owner, &cfg, &mut cap);
        assert_eq!(cap.last(M_CAN_STATUS).data[1], CAN_BUS_STOPPED);
        m.handle(
            owner,
            &send_request(tx, 0x620, 2, 3, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_NOT_CONFIGURED));

        // A second CONFIG is idempotent.
        cfg.data[1] = 500;
        cfg.data[2] = 2000;
        m.handle(owner, &cfg, &mut cap);
        assert_eq!(cap.last(M_CAN_STATUS).data[1], CAN_BUS_ERROR_ACTIVE);
        cfg.data[1] = 250;
        m.handle(owner, &cfg, &mut cap);
        assert_eq!(
            cap.last(M_CAN_STATUS).data[1],
            CAN_BUS_ERROR_ACTIVE,
            "idempotent"
        );
    }

    // ── Status, errors, reset ──────────────────────────────────────────────

    #[test]
    fn error_and_status_frames_update_counters_and_notify() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 60;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_ERROR_NOTIFY);
        let quiet = open(&mut m, &mut cap, owner + 1, 0);
        let _ = quiet;
        cap.clear();

        m.handle_device_frame(
            &mut cap,
            WireFrame::Error {
                flags: 0x81,
                tx_err: 3,
                rx_err: 4,
                bus_state: CAN_BUS_ERROR_PASSIVE as u8,
            },
        );
        let err = cap.last(M_CAN_ERROR);
        assert_eq!(err.data[0], chan);
        assert_eq!(err.data[1], 0x81);
        assert_eq!(err.data[2], 3);
        assert_eq!(err.data[3], 4);
        assert_eq!(err.data[4], CAN_BUS_ERROR_PASSIVE);
        let status = cap.last(M_CAN_STATUS);
        assert_eq!(status.data[0], chan);
        assert_eq!(status.data[1], CAN_BUS_ERROR_PASSIVE);
        assert_eq!(cap.count(M_CAN_STATUS), 1, "only ERROR_NOTIFY channel");

        // Same state: error notification, but no status transition push.
        cap.clear();
        m.handle_device_frame(
            &mut cap,
            WireFrame::Error {
                flags: 0x01,
                tx_err: 5,
                rx_err: 6,
                bus_state: CAN_BUS_ERROR_PASSIVE as u8,
            },
        );
        assert_eq!(cap.count(M_CAN_ERROR), 1);
        assert_eq!(cap.count(M_CAN_STATUS), 0);

        // STATUS frame overwrites counters and pushes on state change.
        cap.clear();
        m.handle_device_frame(
            &mut cap,
            WireFrame::Status {
                bus_state: CAN_BUS_OFF as u8,
                tx_err: 7,
                rx_err: 8,
                rx_frames: 9,
                tx_frames: 10,
                error_count: 11,
            },
        );
        assert_eq!(cap.count(M_CAN_ERROR), 0);
        assert_eq!(cap.last(M_CAN_STATUS).data[1], CAN_BUS_OFF);

        let mut st = request(M_CAN_GET_STATUS);
        st.data[0] = 0;
        m.handle(owner, &st, &mut cap);
        let s = cap.last(M_CAN_STATUS);
        assert_eq!(
            (s.data[2], s.data[3], s.data[4], s.data[5], s.data[6]),
            (7, 8, 9, 10, 11)
        );
    }

    #[test]
    fn non_ok_ack_raises_error_and_bus_off() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 61;
        let chan = open(
            &mut m,
            &mut cap,
            owner,
            CAN_OPEN_TX_ENABLE | CAN_OPEN_ERROR_NOTIFY,
        );
        configure(&mut m, &mut cap, owner, chan);
        cap.clear();

        // Arm an in-flight Tx without running the loopback ACK path.
        let ch = &mut m.state.channels[0];
        ch.last_tx_seq = 4;
        ch.last_tx_id = 0x630;
        ch.awaiting_ack = true;

        m.handle_device_frame(
            &mut cap,
            WireFrame::Ack {
                can_id: 0x630,
                seq: 4,
                result: ACK_RESULT_BUS_OFF,
            },
        );
        let err = cap.last(M_CAN_ERROR);
        assert_eq!(err.data[1], 0);
        assert_eq!(err.data[4], CAN_BUS_OFF);
        assert_eq!(cap.last(M_CAN_STATUS).data[1], CAN_BUS_OFF);

        m.handle(
            owner,
            &send_request(chan, 0x630, 2, 5, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BUS_OFF));

        // Non-OK ACK must not queue a Tx-done entry.
        let frames = parse_recv(&poll(&mut m, &mut cap, owner, chan, 4));
        assert!(frames.is_empty());
    }

    #[test]
    fn reset_clears_configuration_queues_and_pending_tx() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 62;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        configure(&mut m, &mut cap, owner, chan);
        subscribe(&mut m, &mut cap, owner, chan, 0x640, 0x7FF, 0);
        cap.clear();

        // Leave a queued frame and a partial long send.
        inject_data(&mut m, &mut cap, 0x640, &[1], false);
        m.handle(
            owner,
            &send_request(chan, 0x640 | CAN_BRS, 15, 1, true, &[0; FIRST_CHUNK]),
            &mut cap,
        );
        assert_eq!(cap.last(M_CAN_DONE).data[3], 1);

        let mut reset = request(M_CAN_RESET);
        reset.data[0] = chan;
        m.handle(owner, &reset, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[0], 1);

        // Pending continuation is gone, queue is empty, link is stopped.
        m.handle(
            owner,
            &cont_request(chan, 1, FIRST_CHUNK, false, &[0; CONT_CHUNK]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_BAD_CONT));
        assert!(parse_recv(&poll(&mut m, &mut cap, owner, chan, 4)).is_empty());

        let mut st = request(M_CAN_GET_STATUS);
        st.data[0] = chan;
        m.handle(owner, &st, &mut cap);
        let s = cap.last(M_CAN_STATUS);
        assert_eq!(s.data[1], CAN_BUS_STOPPED);
        assert_eq!((s.data[4], s.data[5], s.data[6], s.data[7]), (0, 0, 0, 0));

        m.handle(
            owner,
            &send_request(chan, 0x640, 2, 2, false, &[0; 2]),
            &mut cap,
        );
        assert_eq!(done_reason(&cap), (0, CAN_REASON_NOT_CONFIGURED));

        // RX-only channels cannot reset the link.
        let rx_only = open(&mut m, &mut cap, owner, 0);
        reset.data[0] = rx_only;
        m.handle(owner, &reset, &mut cap);
        assert_eq!(done_reason(&cap), (0, CAN_REASON_NO_TX_PERMISSION));

        // After a reset the bus can be configured again.
        configure(&mut m, &mut cap, owner, chan);
        assert_eq!(cap.last(M_CAN_STATUS).data[1], CAN_BUS_ERROR_ACTIVE);
    }

    // ── Sink failures and unknown messages ─────────────────────────────────

    #[test]
    fn failed_push_destination_closes_the_channel() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 70;
        let chan = open(&mut m, &mut cap, owner, 0);
        subscribe(&mut m, &mut cap, owner, chan, 0x700, 0x7FF, 0b10);
        cap.fail_dst = Some(owner);
        cap.clear();

        inject_data(&mut m, &mut cap, 0x700, &[1], false);
        assert_eq!(cap.count(M_CAN_RECV), 1, "attempted push");

        cap.fail_dst = None;
        let mut st = request(M_CAN_GET_STATUS);
        st.data[0] = chan;
        m.handle(owner, &st, &mut cap);
        assert_eq!(cap.last(M_CAN_DONE).data[2], CAN_REASON_INVALID_CHAN);
    }

    #[test]
    fn unknown_request_is_dropped_without_a_reply() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        m.handle(1, &request(0xDEAD_BEEF), &mut cap);
        assert!(cap.sent.is_empty());
        assert!(cap.logs.is_empty());
    }

    #[test]
    fn logging_is_forwarded_to_the_sink() {
        let mut m = Machine::new();
        let mut cap = Capture::new();
        let owner = 71;
        let chan = open(&mut m, &mut cap, owner, CAN_OPEN_TX_ENABLE);
        configure(&mut m, &mut cap, owner, chan);
        assert!(cap
            .logs
            .iter()
            .any(|(_, text)| text.contains("bus configured")));
        let mut reset = request(M_CAN_RESET);
        reset.data[0] = chan;
        cap.logs.clear();
        m.handle(owner, &reset, &mut cap);
        assert!(cap.logs.iter().any(|(_, text)| text.contains("link reset")));
    }
}
