//! Pure, host-testable core of the Tanix CAN server.
//!
//! The wire codec (`slcan`) and the IPC state machine (`machine`) live here
//! without any syscall, heap, hardware, or linker-script dependency.  The
//! `tanix-can` server binary binds the state machine to Tanix IPC via
//! [`machine::Sink`], and `cargo test -p tanix-can-core` exercises both on
//! the host.
#![cfg_attr(not(test), no_std)]

pub mod abi;
pub mod machine;
pub mod slcan;
