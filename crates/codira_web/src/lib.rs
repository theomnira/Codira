//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Holds the runtime of a program compiled to WebAssembly (`rt/`, compiled by
//!   the build script), which `codira build --target web` links into it.
//! - Holds the JavaScript its loader and glue are made of (`js/`).

/// The functions the runtime defines, by symbol.
pub static FUNCTIONS: &[&str] = include!(concat!(env!("OUT_DIR"), "/exports.rs"));

static ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/web.a"));

/// The runtime as a static library for `wasm32-unknown-unknown`, or `None`
/// when this compiler was built without that target's core library.
pub fn archive() -> Option<&'static [u8]> {
    (!ARCHIVE.is_empty()).then_some(ARCHIVE)
}

/// The sections the JavaScript module of a program is made of (see the start
/// of `js/codira.js`).
pub static JAVASCRIPT: &str = include_str!("../js/codira.js");
