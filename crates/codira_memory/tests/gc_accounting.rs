//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The collector tests that check exact heap accounting (everything
//!   reclaimed, nothing left), in a binary of their own, one test at a time. A
//!   collection scans conservatively the stack of every thread of the process
//!   parked in an allocation, whatever heap it allocates in: in the `tests`
//!   binary another test's stale word could keep garbage of this test's heap
//!   alive, and its leak assertions failed about once in a full parallel run
//!   ("n = 30: something leaked"). Retention is safe; the assertions need no
//!   other test allocating meanwhile.

#[path = "gc/faults.rs"]
mod faults;
#[path = "gc/heap.rs"]
mod heap;
#[path = "gc/snapshot.rs"]
mod snapshot;

/// Serializes the tests of this binary (see the module comment).
pub(crate) fn serial() -> parking_lot::MutexGuard<'static, ()> {
    static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    SERIAL.lock()
}
