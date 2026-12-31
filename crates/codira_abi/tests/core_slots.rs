//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Holds `core_slots.lock` to its rule: every runtime function has one slot
//!   with its present signature, slots are numbered without gaps, and the lines
//!   already released are as they were.

use std::collections::HashSet;

use codira_abi::runtime_functions::{core_slots, CATALOGUE};

/// How many slots have been released, and a digest of their lines. Editing,
/// removing or reordering one of them changes the digest. Appending does not:
/// raise the two when a release freezes what was appended.
const RELEASED: usize = 97;
const RELEASED_DIGEST: u64 = 0x5c42_4dd1_9bdc_cb1d;

/// 64-bit FNV-1a over the fields, so that line endings do not matter.
fn digest(lines: usize) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for (slot, symbol, signature) in core_slots().take(lines) {
        for byte in format!("{slot} {symbol} {signature}\n").bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[test]
fn released_slots_are_as_they_were() {
    assert!(
        core_slots().count() >= RELEASED,
        "a released slot was removed"
    );
    assert_eq!(
        digest(RELEASED),
        RELEASED_DIGEST,
        "one of the first {RELEASED} lines of core_slots.lock changed; a slot's number, name \
         and signature never do (give a new signature a new name and append it)"
    );
}

#[test]
fn every_function_has_its_slot() {
    let mut names = HashSet::new();
    for (index, (slot, symbol, _)) in core_slots().enumerate() {
        assert_eq!(
            usize::from(slot),
            index,
            "slots are numbered in order, without gaps"
        );
        assert!(names.insert(symbol), "`{symbol}` has two slots");
    }
    let next = names.len();
    let missing: Vec<String> = CATALOGUE
        .iter()
        .filter(|f| !names.contains(f.symbol))
        .enumerate()
        .map(|(i, f)| format!("{} {} {}", next + i, f.symbol, f.signature()))
        .collect();
    assert!(
        missing.is_empty(),
        "append to crates/codira_abi/core_slots.lock:\n{}",
        missing.join("\n")
    );
    for (slot, symbol, signature) in core_slots() {
        let f = CATALOGUE.iter().find(|f| f.symbol == symbol);
        let f = f.unwrap_or_else(|| {
            panic!("slot {slot}: `{symbol}` left the catalogue, but its slot stays")
        });
        assert_eq!(
            f.signature(),
            signature,
            "the signature of `{symbol}` changed"
        );
        assert_eq!(f.slot(), Some(slot));
    }
}
