//! Shared Cargo build script for every embedded server crate.
//!
//! Each server's `Cargo.toml` points `build` here
//! (`build = "../server-build.rs"`); the crate's link base and link-shift
//! handling live once in `build_common.rs` + `manifest`.

#[path = "build_common.rs"]
mod build_common;

fn main() {
    build_common::configure_server();
}
