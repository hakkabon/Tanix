//! CAN server end-to-end IPC demo.
//!
//! Exercises the public `M_CAN_*` protocol the same way an HMI or automotive
//! app will: open a TX-enabled channel, subscribe to an ID, configure the
//! bus once, transmit a classic CAN frame, receive the loopback echo and the
//! asynchronous Tx-done notification, read the bus status, then close.
//!
//! This is deliberately a client of the server rather than a server-side
//! self-test: it proves the protocol crosses the IPC boundary (message
//! layouts, channel ownership, filtering, sequencing and status replies).

#![no_std]
#![no_main]

use tanix_libsys::abi::{
    BootInfo, Message, CAN_BRS, CAN_BUS_ERROR_ACTIVE, CAN_ID_MASK, CAN_OPEN_ERROR_NOTIFY,
    CAN_OPEN_TX_ENABLE, M_ANY, M_CAN_CLOSE, M_CAN_CONFIG, M_CAN_DONE, M_CAN_GET_STATUS, M_CAN_OPEN,
    M_CAN_OPEN_REPLY, M_CAN_RECV, M_CAN_SEND, M_CAN_STATUS, M_CAN_SUBSCRIBE,
};
use tanix_libsys::fmt::StrBuf;
use tanix_libsys::sys;

const DEMO_ID: u32 = 0x0C0;
const DEMO_SEQ: u32 = 1;
const PAYLOAD_LO: u32 = 0x4433_2211;
const PAYLOAD_HI: u32 = 0x8877_6655;

fn send(can: u32, m: Message) -> i32 {
    sys::send(can, &m)
}

fn recv_type(mtype: u32) -> Message {
    loop {
        let (_, m) = sys::receive(M_ANY);
        if m.mtype == mtype {
            return m;
        }
    }
}

fn log(level: u32, text: &str) {
    sys::log(level, text);
}

#[no_mangle]
pub extern "C" fn server_main(_info: *const BootInfo) -> ! {
    // The kernel spawns `can` immediately before this demo, but resolution
    // only needs the registry entry, which exists as soon as it is spawned.
    let can = loop {
        let id = sys::who("can");
        if id > 0 {
            break id as u32;
        }
        sys::yield_cpu();
    };

    // 1. Open a channel that may transmit and receive error notifications.
    let mut open = Message::new(M_CAN_OPEN);
    open.data[0] = CAN_OPEN_TX_ENABLE | CAN_OPEN_ERROR_NOTIFY;
    if send(can, open) != 0 {
        log(1, "can-demo: open send failed");
        sys::exit();
    }
    let reply = recv_type(M_CAN_OPEN_REPLY);
    if reply.data[1] != 1 {
        log(1, "can-demo: open rejected");
        sys::exit();
    }
    let chan = reply.data[0];

    // 2. Subscribe to the demo ID (poll mode, exact 11-bit match).
    let mut sub = Message::new(M_CAN_SUBSCRIBE);
    sub.data[0] = chan;
    sub.data[1] = DEMO_ID;
    sub.data[2] = 0x7FF;
    sub.data[3] = 0;
    let _ = send(can, sub);
    let reply = recv_type(M_CAN_DONE);
    if reply.data[0] != 1 {
        log(1, "can-demo: subscribe failed");
        sys::exit();
    }

    // 3. Configure the bus once (500 kbit/s nominal, 2 Mbit/s data phase).
    let mut cfg = Message::new(M_CAN_CONFIG);
    cfg.data[0] = chan;
    cfg.data[1] = 500;
    cfg.data[2] = 2000;
    cfg.data[3] = 0;
    let _ = send(can, cfg);
    let reply = recv_type(M_CAN_STATUS);
    if reply.data[1] != CAN_BUS_ERROR_ACTIVE {
        log(1, "can-demo: configure did not bring the bus up");
        sys::exit();
    }

    // 4. Transmit one 8-byte classic frame.  DLC in bits 7:0, seq in 15:8.
    let mut tx = Message::new(M_CAN_SEND);
    tx.data[0] = chan;
    tx.data[1] = DEMO_ID;
    tx.data[2] = 8 | (DEMO_SEQ << 8);
    tx.data[3] = PAYLOAD_LO;
    tx.data[4] = PAYLOAD_HI;
    let _ = send(can, tx);
    let reply = recv_type(M_CAN_DONE);
    if reply.data[0] != 1 || reply.data[1] != DEMO_SEQ {
        log(1, "can-demo: send rejected");
        sys::exit();
    }

    // 5. Poll the receive queue: the loopback echo arrives first, then the
    //    asynchronous Tx-done notification (can_id bit 31 set).
    let mut poll = Message::new(M_CAN_RECV);
    poll.data[0] = chan;
    poll.data[1] = 4;
    let _ = send(can, poll);

    let mut got_echo = false;
    let mut got_tx_done = false;
    for _ in 0..2 {
        let m = recv_type(M_CAN_RECV);
        if m.data[1] & CAN_BRS != 0 {
            got_tx_done =
                (m.data[1] & CAN_ID_MASK) == DEMO_ID && ((m.data[2] >> 8) & 0xFF) == DEMO_SEQ;
        } else if m.data[1] == DEMO_ID {
            got_echo = m.data[2] & 0xFF == 8 && m.data[3] == PAYLOAD_LO && m.data[4] == PAYLOAD_HI;
        }
    }

    // 6. Read global bus health (chan = 0).
    let mut status = Message::new(M_CAN_GET_STATUS);
    status.data[0] = 0;
    let _ = send(can, status);
    let status = recv_type(M_CAN_STATUS);
    let counters_ok =
        status.data[1] == CAN_BUS_ERROR_ACTIVE && status.data[4] >= 1 && status.data[5] >= 1;

    // 7. Close cleanly and report.
    let mut close = Message::new(M_CAN_CLOSE);
    close.data[0] = chan;
    let _ = send(can, close);
    let _ = recv_type(M_CAN_DONE);

    if got_echo && got_tx_done && counters_ok {
        log(0, "can-demo: IPC round trip OK (echo + tx-done + status)");
    } else {
        let mut b = StrBuf::new();
        b.push_str("can-demo: FAILED echo=");
        b.push_dec32(got_echo as u32);
        b.push_str(" tx_done=");
        b.push_dec32(got_tx_done as u32);
        b.push_str(" counters=");
        b.push_dec32(counters_ok as u32);
        log(1, b.as_str());
    }
    sys::exit();
}
