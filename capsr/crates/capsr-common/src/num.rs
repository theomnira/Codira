//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Checked arithmetic and page helpers for untrusted 64-bit values.

use crate::{
    consts::{PAGE_SHIFT, PAGE_SIZE},
    error::{Error, Result},
};

/// `a + b`, or an overflow error naming `what`.
pub fn add(a: u64, b: u64, what: &'static str) -> Result<u64> {
    a.checked_add(b).ok_or(Error::Overflow(what))
}

/// `a - b`, or an overflow error naming `what`.
pub fn sub(a: u64, b: u64, what: &'static str) -> Result<u64> {
    a.checked_sub(b).ok_or(Error::Overflow(what))
}

/// `a * b`, or an overflow error naming `what`.
pub fn mul(a: u64, b: u64, what: &'static str) -> Result<u64> {
    a.checked_mul(b).ok_or(Error::Overflow(what))
}

/// Converts to `usize` (for buffer lengths), or errors.
pub fn to_usize(v: u64, what: &'static str) -> Result<usize> {
    usize::try_from(v).map_err(|_e: std::num::TryFromIntError| Error::Overflow(what))
}

/// Page index containing byte `addr`.
pub const fn page_of(addr: u64) -> u64 {
    addr >> PAGE_SHIFT
}

/// Offset of `addr` inside its page.
pub const fn page_off(addr: u64) -> u64 {
    addr & (PAGE_SIZE - 1)
}

/// Rounds `v` up to the next page boundary.
pub fn page_ceil(v: u64, what: &'static str) -> Result<u64> {
    Ok(add(v, PAGE_SIZE - 1, what)? & !(PAGE_SIZE - 1))
}

/// Number of pages touched by `[addr, addr + len)`; 0 when `len == 0`.
pub fn pages_spanned(addr: u64, len: u64, what: &'static str) -> Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    let end = add(addr, len, what)?;
    Ok(page_of(sub(end, 1, what)?) - page_of(addr) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_math() {
        assert_eq!(pages_spanned(0, 0, "t").unwrap(), 0);
        assert_eq!(pages_spanned(0, 1, "t").unwrap(), 1);
        assert_eq!(pages_spanned(4095, 2, "t").unwrap(), 2);
        assert_eq!(pages_spanned(4096, 4096, "t").unwrap(), 1);
        assert!(pages_spanned(u64::MAX, 2, "t").is_err());
        assert!(page_ceil(u64::MAX, "t").is_err());
        assert_eq!(page_ceil(1, "t").unwrap(), 4096);
    }
}
