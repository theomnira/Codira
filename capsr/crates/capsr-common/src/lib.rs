//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Shared CAPSR library: bounds-checked ELF64 parsing, page canonicalization, BLAKE3 hashing, Merkle tree, manifest and page-store formats.
//!
//! Everything here is safe Rust (`forbid(unsafe_code)`). Every offset read
//! from an input file is bounds-checked and every arithmetic operation on
//! untrusted values is checked, so a hostile file yields an [`Error`], never
//! a panic or an overflow.

#![forbid(unsafe_code)]

pub mod canon;
pub mod consts;
pub mod elf;
#[cfg(test)]
mod elf_tests;
pub mod elfbuild;
pub mod error;
pub mod hash;
pub mod manifest;
pub mod merkle;
pub mod num;
pub mod rss;
pub mod store;

pub use error::{Error, Result};
pub use hash::Hash32;
