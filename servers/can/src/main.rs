//! CAN server (`can`).
//!
//! Bridges a UART link to the Arduino VENTUNO Q's STM32 co-processor
//! (SLCAN-binary wire format, `docs/CAN_PROTOCOL.md`) and exposes a
//! subscription-based IPC interface (`M_CAN_*`) to Tanix servers and apps.
//!
//! The protocol logic lives in `tanix-can-core` (host-testable, no syscalls).
//! This binary is the thin IPC binding: it receives `Message`s, forwards
//! them to the state machine, and turns the machine's outbound messages into
//! `sys::send` calls.
//!
//! ## Link backend
//!
//! `Machine`'s loopback backend (today's default until the board wiring is
//! confirmed) encodes every transmitted frame, decodes it through the same
//! byte-level codec the UART will use, delivers it to matching subscribers,
//! and synthesises the STM32's ACK frame.  This exercises the complete
//! M_CAN_SEND → encode → decode → filter → M_CAN_RECV pipeline without any
//! hardware, and is what CI boots against.
//!
//! The real GENI SE UART backend is deliberately not wired yet: it needs
//! the QCS6490 UART-to-STM32 pin mapping and a UART capability grant (see
//! the hardware questions in `docs/CAN_PROTOCOL.md`).  The wire codec and
//! IPC protocol are complete independently of that backend.

#![no_std]
#![no_main]

use tanix_can_core::machine::{Machine, Message as CoreMessage, Sink};
use tanix_can_core::slcan;
use tanix_libsys::abi::{BootInfo, Message, M_ANY};
use tanix_libsys::sync::SyncUnsafeCell;
use tanix_libsys::sys;

/// The state machine is large (channel + Rx tables), so it lives in `.bss`
/// rather than the 16 KiB user stack.  The server is single-threaded: only
/// `server_main` touches it, and it hands out one `&mut` at a time.
static MACHINE: SyncUnsafeCell<Machine> = SyncUnsafeCell::new(Machine::new());

fn machine() -> &'static mut Machine {
    // SAFETY: single-threaded cooperative server; see MACHINE.
    unsafe { &mut *MACHINE.get() }
}

/// Bind the pure state machine to the Tanix IPC syscalls.
struct IpcSink;

impl Sink for IpcSink {
    fn send(&mut self, dst: u32, msg: &CoreMessage) -> bool {
        let mut m = Message::new(msg.mtype);
        m.data = msg.data;
        sys::send(dst, &m) == 0
    }

    fn log(&mut self, level: u32, text: &str) {
        sys::log(level, text);
    }
}

// The core crate mirrors libtanix-sys's CAN ABI so it can be tested on the
// host; fail the build if either side drifts.
macro_rules! assert_can_abi {
    ($($name:ident),+ $(,)?) => {
        const _: () = {
            $( assert!(tanix_can_core::abi::$name == tanix_libsys::abi::$name); )+
        };
    };
}
assert_can_abi!(
    M_CAN_OPEN,
    M_CAN_OPEN_REPLY,
    M_CAN_CLOSE,
    M_CAN_DONE,
    M_CAN_SEND,
    M_CAN_RECV,
    M_CAN_SUBSCRIBE,
    M_CAN_UNSUBSCRIBE,
    M_CAN_STATUS,
    M_CAN_GET_STATUS,
    M_CAN_CONFIG,
    M_CAN_ERROR,
    M_CAN_SEND_CONT,
    M_CAN_RECV_CONT,
    M_CAN_RESET,
    CAN_OPEN_TX_ENABLE,
    CAN_OPEN_ERROR_NOTIFY,
    CAN_ID_MASK,
    CAN_IDE,
    CAN_RTR,
    CAN_BRS,
    CAN_BUS_ERROR_ACTIVE,
    CAN_BUS_ERROR_PASSIVE,
    CAN_BUS_OFF,
    CAN_BUS_STOPPED,
    CAN_REASON_INVALID_CHAN,
    CAN_REASON_BUS_OFF,
    CAN_REASON_TX_FULL,
    CAN_REASON_NOT_CONFIGURED,
    CAN_REASON_NO_TX_PERMISSION,
    CAN_REASON_BAD_LENGTH,
    CAN_REASON_BUSY,
    CAN_REASON_BAD_CONT,
);

// ── Server main ────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn server_main(_info: *const BootInfo) -> ! {
    sys::log(0, "can: up (SLCAN-binary loopback)");

    // Exercise the codec round trip so a boot log shows the wire format
    // working before any client connects.
    if slcan::self_test() {
        sys::log(
            0,
            "can: codec self-test OK (classic, FD-64, ACK/STATUS/ERROR, CRC reject)",
        );
    } else {
        sys::log(1, "can: codec self-test FAILED");
    }

    let machine = machine();
    loop {
        let (src, msg) = sys::receive(M_ANY);
        let request = CoreMessage {
            mtype: msg.mtype,
            data: msg.data,
        };
        machine.handle(src, &request, &mut IpcSink);
    }
}
