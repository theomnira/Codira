//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - The locks behind the shared containers of `std` (`std.sync.lock`): a fixed
//!   set, handed out in turn, so a container owns no memory that would have to
//!   be freed.
//! - A holder can also wait, giving the lock up, until another holder wakes the
//!   waiters.
//! - A task that waits is parked for the collector and releases its worker, as
//!   for any blocking call, so a collection that stops the holder never waits
//!   for the waiters.

use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::{Condvar, Mutex};

use crate::{FunctionDefinition, IntoFunctionDefinition};

/// Locks of containers, and after them the leaf locks: ones taken while a
/// container lock is held.
const OBJECT_LOCKS: usize = 256;
const LEAF_LOCKS: usize = 16;

#[allow(clippy::declare_interior_mutable_const)]
const UNLOCKED: Mutex<()> = Mutex::new(());
static LOCKS: [Mutex<()>; OBJECT_LOCKS + LEAF_LOCKS] = [UNLOCKED; OBJECT_LOCKS + LEAF_LOCKS];
#[allow(clippy::declare_interior_mutable_const)]
const QUIET: Condvar = Condvar::new();
static CHANGED: [Condvar; OBJECT_LOCKS + LEAF_LOCKS] = [QUIET; OBJECT_LOCKS + LEAF_LOCKS];

fn slot(id: u64) -> usize {
    (id % LOCKS.len() as u64) as usize
}

/// The lock of a new container: a leaf lock when `leaf` is not 0.
pub extern "C" fn codira_lock_new(leaf: u64) -> u64 {
    static OBJECTS: AtomicUsize = AtomicUsize::new(0);
    static LEAVES: AtomicUsize = AtomicUsize::new(0);
    let id = if leaf == 0 {
        OBJECTS.fetch_add(1, Ordering::Relaxed) % OBJECT_LOCKS
    } else {
        OBJECT_LOCKS + LEAVES.fetch_add(1, Ordering::Relaxed) % LEAF_LOCKS
    };
    id as u64
}

/// Waits until the lock is free and takes it. It is not reentrant.
pub extern "C" fn codira_lock_acquire(id: u64) {
    let mutex = &LOCKS[slot(id)];
    // The guard is forgotten: `codira_lock_release` frees the lock.
    if let Some(guard) = mutex.try_lock() {
        std::mem::forget(guard);
    } else {
        crate::tasks::blocking_io(|| std::mem::forget(mutex.lock()));
    }
}

/// Frees a lock the caller holds. A lock nobody holds is left as it is.
pub extern "C" fn codira_lock_release(id: u64) {
    let mutex = &LOCKS[slot(id)];
    if mutex.is_locked() {
        // SAFETY: the lock is held, and `std.sync.lock` releases only what
        // its caller acquired. A `parking_lot` mutex keeps no owner, so the
        // thread the caller runs on now does not matter.
        unsafe { mutex.force_unlock() };
    }
}

/// Gives up a lock the caller holds, waits to be woken, and takes it again.
/// It may also return without being woken, so the caller checks what it
/// waits for in a loop.
pub extern "C" fn codira_lock_wait(id: u64) {
    let i = slot(id);
    crate::tasks::blocking_io(move || {
        // SAFETY: the caller holds the lock and gives it to this call, which
        // hands it back held when it returns.
        let mut guard = unsafe { LOCKS[i].make_guard_unchecked() };
        CHANGED[i].wait(&mut guard);
        std::mem::forget(guard);
    });
}

/// Wakes everything waiting on the lock. The caller holds it.
pub extern "C" fn codira_lock_notify(id: u64) {
    CHANGED[slot(id)].notify_all();
}

/// Returns the definitions of every function in this module, for the
/// runtime's dispatch table.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_lock_new as extern "C" fn(u64) -> u64,
            "codira_lock_new",
        ),
        IntoFunctionDefinition::into(
            codira_lock_acquire as extern "C" fn(u64),
            "codira_lock_acquire",
        ),
        IntoFunctionDefinition::into(
            codira_lock_release as extern "C" fn(u64),
            "codira_lock_release",
        ),
        IntoFunctionDefinition::into(codira_lock_wait as extern "C" fn(u64), "codira_lock_wait"),
        IntoFunctionDefinition::into(
            codira_lock_notify as extern "C" fn(u64),
            "codira_lock_notify",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_excludes_and_is_freed() {
        let id = codira_lock_new(0);
        codira_lock_acquire(id);
        assert!(LOCKS[slot(id)].try_lock().is_none());
        codira_lock_release(id);
        // Releasing what nobody holds changes nothing.
        codira_lock_release(id);
        codira_lock_acquire(id);
        codira_lock_release(id);
        assert!(!LOCKS[slot(id)].is_locked());
    }

    #[test]
    fn a_waiter_gives_up_the_lock_and_gets_it_back() {
        // A slot of its own, so that no other test wakes or blocks it.
        let id = (OBJECT_LOCKS - 1) as u64;
        static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let waiter = std::thread::spawn(move || {
            codira_lock_acquire(id);
            while !READY.load(Ordering::SeqCst) {
                codira_lock_wait(id);
            }
            assert!(LOCKS[slot(id)].is_locked());
            codira_lock_release(id);
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        codira_lock_acquire(id);
        READY.store(true, Ordering::SeqCst);
        codira_lock_notify(id);
        codira_lock_release(id);
        waiter.join().unwrap();
    }

    #[test]
    fn leaf_locks_are_apart_from_container_locks() {
        for _ in 0..1000 {
            assert!(codira_lock_new(0) < OBJECT_LOCKS as u64);
            assert!(codira_lock_new(1) >= OBJECT_LOCKS as u64);
        }
    }
}
