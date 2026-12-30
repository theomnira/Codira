//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Holds the tiny static runtime (`rt/nano.rs`, compiled by the build script)
//!   that `codira build --exe` links into a program instead of the whole Codira
//!   runtime, when the program needs nothing else.

/// The symbol `_start` calls: the compiler defines it, taking nothing and
/// returning the process's exit status.
pub const ENTRY_SYMBOL: &str = "codira.main";

/// The runtime functions it defines, by the names of their dispatch-table
/// slots (`codira.print_str`).
pub static FUNCTIONS: &[&str] = include!(concat!(env!("OUT_DIR"), "/exports.rs"));

static ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nano.a"));

/// The runtime as a static library for the host this compiler was built for,
/// or `None` where there is none (anything but x86-64 Linux).
pub fn archive() -> Option<&'static [u8]> {
    (!ARCHIVE.is_empty()).then_some(ARCHIVE)
}
