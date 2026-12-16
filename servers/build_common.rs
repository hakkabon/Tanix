//! Shared build-script logic for the Tanix embedded servers.
//!
//! Used by two Cargo build scripts:
//!
//!   * `kernel/build.rs` — parses `servers/manifest` to generate the
//!     kernel's `SERVER_BASES` / `SERVER_PRIOS` / `SERVER_LINK_SHIFTS` /
//!     `SERVER_BINS` tables and the `TANIX_<NAME>_BIN_PATH` env vars.
//!   * `servers/server-build.rs` — the single build script referenced by
//!     every server crate's `Cargo.toml` (`build = "../server-build.rs"`).
//!     It looks up the crate's fixed link base in the same manifest and
//!     emits the linker args, applying the machine-specific link shift.
//!
//! Everything here is std-only so it works inside a build script without
//! extra build-dependencies.

#![allow(dead_code)] // each consumer uses only part of this module

use std::path::{Path, PathBuf};

/// One embedded-server row from `servers/manifest`.
pub struct ServerEntry {
    pub name: String,
    /// Fixed link/runtime base on QEMU `virt` (machine `virt`, shift 0).
    pub base: u64,
    /// Kernel scheduling priority (lower runs first).
    pub prio: u8,
}

/// One machine row from `servers/manifest`.
pub struct MachineEntry {
    /// Kernel machine identifier (`MACHINE_*` in kernel machine.rs).
    pub id: u32,
    /// Name accepted by `TANIX_LINK_MACHINE` / used in the manifest.
    pub name: String,
    /// Offset added to every server link base for this machine.
    pub shift: u64,
}

/// Parsed contents of `servers/manifest`.
pub struct Manifest {
    pub servers: Vec<ServerEntry>,
    pub machines: Vec<MachineEntry>,
}

fn parse_u64(field: &str, path: &Path, lineno: usize, what: &str) -> u64 {
    let cleaned = field.replace('_', "");
    let parsed = if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        cleaned.parse::<u64>()
    };
    parsed.unwrap_or_else(|_| {
        panic!(
            "{}:{}: invalid {} '{}'",
            path.display(),
            lineno,
            what,
            field
        )
    })
}

/// Parse `servers/manifest`, validating record shape, uniqueness and
/// alignment so a typo fails the build with a clear message.
pub fn parse_manifest(path: &Path) -> Manifest {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read server manifest {}: {}", path.display(), e));
    let mut servers: Vec<ServerEntry> = Vec::new();
    let mut machines: Vec<MachineEntry> = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lineno = idx + 1;
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.first().copied() {
            Some("server") => {
                if fields.len() != 4 {
                    panic!(
                        "{}:{}: expected 'server <name> <base> <priority>'",
                        path.display(),
                        lineno
                    );
                }
                let name = fields[1];
                let base = parse_u64(fields[2], path, lineno, "link base");
                let prio: u8 = fields[3].parse().unwrap_or_else(|_| {
                    panic!(
                        "{}:{}: invalid priority '{}'",
                        path.display(),
                        lineno,
                        fields[3]
                    )
                });
                if base == 0 || !base.is_multiple_of(0x1000) {
                    panic!(
                        "{}:{}: link base {:#x} must be non-zero and page-aligned",
                        path.display(),
                        lineno,
                        base
                    );
                }
                if servers.iter().any(|s| s.name == name) {
                    panic!(
                        "{}:{}: duplicate server name '{}'",
                        path.display(),
                        lineno,
                        name
                    );
                }
                if servers.iter().any(|s| s.base == base) {
                    panic!(
                        "{}:{}: link base {:#x} already used",
                        path.display(),
                        lineno,
                        base
                    );
                }
                servers.push(ServerEntry {
                    name: name.to_string(),
                    base,
                    prio,
                });
            }
            Some("machine") => {
                if fields.len() != 4 {
                    panic!(
                        "{}:{}: expected 'machine <id> <name> <shift>'",
                        path.display(),
                        lineno
                    );
                }
                let id: u32 = fields[1].parse().unwrap_or_else(|_| {
                    panic!(
                        "{}:{}: invalid machine id '{}'",
                        path.display(),
                        lineno,
                        fields[1]
                    )
                });
                let name = fields[2];
                let shift = parse_u64(fields[3], path, lineno, "machine link shift");
                if !shift.is_multiple_of(0x1000) {
                    panic!(
                        "{}:{}: machine link shift {:#x} must be page-aligned",
                        path.display(),
                        lineno,
                        shift
                    );
                }
                if machines.iter().any(|m| m.id == id) {
                    panic!("{}:{}: duplicate machine id {}", path.display(), lineno, id);
                }
                if machines.iter().any(|m| m.name == name) {
                    panic!(
                        "{}:{}: duplicate machine name '{}'",
                        path.display(),
                        lineno,
                        name
                    );
                }
                machines.push(MachineEntry {
                    id,
                    name: name.to_string(),
                    shift,
                });
            }
            _ => panic!(
                "{}:{}: expected a 'server' or 'machine' record, got '{}'",
                path.display(),
                lineno,
                line
            ),
        }
    }

    if servers.is_empty() {
        panic!("server manifest {} has no server records", path.display());
    }
    manifest_path_checks(path, &machines);
    Manifest { servers, machines }
}

fn manifest_path_checks(path: &Path, machines: &[MachineEntry]) {
    if !machines.iter().any(|m| m.name == "virt") {
        panic!(
            "server manifest {} must define a 'virt' machine record",
            path.display()
        );
    }
}

/// Fixed `virt` link base for a server, if present.
pub fn lookup_base(manifest: &Manifest, name: &str) -> Option<u64> {
    manifest
        .servers
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.base)
}

/// Environment variable carrying the absolute path of `name`'s binary to
/// the kernel crate.
pub fn bin_path_env(name: &str) -> String {
    format!("TANIX_{}_BIN_PATH", name.to_uppercase().replace('-', "_"))
}

/// Machine-specific link shift for the server map.
///
/// `TANIX_LINK_SHIFT` (hex) is an explicit override kept for existing
/// workflows; otherwise `TANIX_LINK_MACHINE` selects a `machine` record
/// (default `virt`, shift 0).  The kernel derives the same shift at runtime
/// from the generated `SERVER_LINK_SHIFTS` table.
fn link_shift(manifest: &Manifest, manifest_path: &Path) -> u64 {
    if let Ok(raw) = std::env::var("TANIX_LINK_SHIFT") {
        if !raw.trim().is_empty() {
            let trimmed = raw.trim();
            let hex = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            return u64::from_str_radix(hex, 16).unwrap_or_else(|_| {
                panic!("invalid TANIX_LINK_SHIFT '{}' (expected hexadecimal)", raw)
            });
        }
    }
    let wanted = std::env::var("TANIX_LINK_MACHINE").unwrap_or_else(|_| "virt".to_string());
    let name = wanted.trim();
    manifest
        .machines
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.shift)
        .unwrap_or_else(|| {
            panic!(
                "unknown TANIX_LINK_MACHINE '{}' (not a machine record in {})",
                wanted,
                manifest_path.display()
            )
        })
}

/// Entry point for `servers/server-build.rs` (shared Cargo build script of
/// every embedded server crate).
pub fn configure_server() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let servers_dir = manifest_dir.join("..");
    let manifest_path = servers_dir.join("manifest");
    let linker_script = servers_dir.join("link.ld");

    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!(
        "cargo:rerun-if-changed={}",
        servers_dir.join("build_common.rs").display()
    );
    println!("cargo:rerun-if-changed={}", linker_script.display());
    println!("cargo:rerun-if-env-changed=TANIX_LINK_SHIFT");
    println!("cargo:rerun-if-env-changed=TANIX_LINK_MACHINE");

    let manifest = parse_manifest(&manifest_path);
    let pkg = std::env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME is set for build scripts");
    let name = pkg.strip_prefix("tanix-").unwrap_or(&pkg);
    let base = lookup_base(&manifest, name).unwrap_or_else(|| {
        panic!(
            "server crate '{}' has no 'server {}' record in {}",
            pkg,
            name,
            manifest_path.display()
        )
    });

    println!("cargo:rustc-link-arg=-T{}", linker_script.display());
    println!("cargo:rustc-link-arg=--entry=_start");
    println!("cargo:rustc-link-arg=--no-dynamic-linker");
    println!(
        "cargo:rustc-link-arg=--defsym=LINK_BASE=0x{:x}",
        base + link_shift(&manifest, &manifest_path)
    );
}
