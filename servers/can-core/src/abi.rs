//! CAN IPC ABI constants used by the state machine.
//!
//! These mirror the public definitions in `servers/libtanix-sys/src/abi.rs`;
//! `servers/can/src/main.rs` contains compile-time assertions that the two
//! stay identical.  The core crate cannot depend on `tanix-libsys` because
//! that crate defines the kernel's panic handler and AArch64 syscall stubs,
//! neither of which can be linked into a host test binary.

pub const M_CAN_OPEN: u32 = 0x0900;
pub const M_CAN_OPEN_REPLY: u32 = 0x0901;
pub const M_CAN_CLOSE: u32 = 0x0902;
pub const M_CAN_DONE: u32 = 0x0903;
pub const M_CAN_SEND: u32 = 0x0904;
pub const M_CAN_RECV: u32 = 0x0905;
pub const M_CAN_SUBSCRIBE: u32 = 0x0906;
pub const M_CAN_UNSUBSCRIBE: u32 = 0x0907;
pub const M_CAN_STATUS: u32 = 0x0908;
pub const M_CAN_GET_STATUS: u32 = 0x0909;
pub const M_CAN_CONFIG: u32 = 0x090A;
pub const M_CAN_ERROR: u32 = 0x090B;
pub const M_CAN_SEND_CONT: u32 = 0x090C;
pub const M_CAN_RECV_CONT: u32 = 0x090D;
pub const M_CAN_RESET: u32 = 0x090E;

pub const CAN_OPEN_TX_ENABLE: u32 = 1 << 0;
pub const CAN_OPEN_ERROR_NOTIFY: u32 = 1 << 1;

pub const CAN_ID_MASK: u32 = 0x1FFF_FFFF;
pub const CAN_IDE: u32 = 1 << 29;
pub const CAN_RTR: u32 = 1 << 30;
pub const CAN_BRS: u32 = 1 << 31;

pub const CAN_BUS_ERROR_ACTIVE: u32 = 0;
#[allow(dead_code)]
pub const CAN_BUS_ERROR_PASSIVE: u32 = 1;
pub const CAN_BUS_OFF: u32 = 2;
pub const CAN_BUS_STOPPED: u32 = 3;

pub const CAN_REASON_INVALID_CHAN: u32 = 0;
pub const CAN_REASON_BUS_OFF: u32 = 1;
#[allow(dead_code)]
pub const CAN_REASON_TX_FULL: u32 = 2;
pub const CAN_REASON_NOT_CONFIGURED: u32 = 3;
pub const CAN_REASON_NO_TX_PERMISSION: u32 = 4;
pub const CAN_REASON_BAD_LENGTH: u32 = 5;
pub const CAN_REASON_BUSY: u32 = 6;
pub const CAN_REASON_BAD_CONT: u32 = 7;
