//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Keeps values that are crossing between tasks where the collector sees
//!   them: a task's arguments from `spawn` until the task has finished, and
//!   the elements queued in a channel that carries references.
//!
//! # Why
//!
//! A task's argument bytes are copied into runtime memory when it is
//! spawned, and a channel's elements wait in runtime memory between a send
//! and a receive. When the value holds GC references (a `String`, an array,
//! a frozen object; see `codira_hir::send`), that memory is the only place
//! the references live for a while -- the sender's frame may be gone, the
//! receiver has not read them yet -- so it must be scanned. Both live in a
//! [`RootRegion`] (scanned conservatively, so what they refer to is also
//! never moved by relocation while in flight).
//!
//! # The rule for writers
//!
//! A region's words are read by the collector with every running mutator
//! parked. A thread inside a blocking region is *not* parked for this
//! purpose: it may run while the collector reads. So references are moved
//! into or out of these words only by a running mutator -- the spawning
//! task, a task running its body, or a channel operation that has left its
//! blocking region (see `tasks`' channels) -- never by a waiting one. A
//! value is then always somewhere the collector sees when it looks: on the
//! sender's stack, in the region, or on the receiver's stack.
use std::sync::Arc;

use codira_memory::gc::root_region::RootRegion;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

/// The argument words of a set's tasks that are spawned and not finished,
/// one slot per task, reused once the task is done.
pub(super) struct ArgRoots {
    region: Arc<RootRegion>,
    /// Free slots, by their length in words.
    free: Mutex<FxHashMap<usize, Vec<usize>>>,
}

impl ArgRoots {
    pub(super) fn new() -> Arc<ArgRoots> {
        Arc::new(ArgRoots {
            region: RootRegion::new(),
            free: Mutex::new(FxHashMap::default()),
        })
    }

    /// Copies the first `size` bytes of `args` into a slot, which stays
    /// scanned until the returned value is dropped. The caller is a running
    /// mutator (it spawns from compiled code).
    pub(super) fn hold(self: &Arc<Self>, args: &[u128], size: usize) -> RootedArgs {
        let words = size.div_ceil(std::mem::size_of::<usize>());
        let reused = self.free.lock().get_mut(&words).and_then(Vec::pop);
        let offset = self.region.with(|region| {
            let offset = reused.unwrap_or_else(|| {
                let offset = region.len();
                region.resize(offset + words, 0);
                offset
            });
            // SAFETY: the slot has `words * 8 >= size` bytes and `args` at
            // least `size`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    args.as_ptr().cast::<u8>(),
                    region[offset..offset + words].as_mut_ptr().cast::<u8>(),
                    size,
                );
            }
            offset
        });
        RootedArgs {
            roots: Arc::clone(self),
            offset,
            words,
        }
    }
}

/// A task's arguments held in an [`ArgRoots`] slot.
pub(crate) struct RootedArgs {
    roots: Arc<ArgRoots>,
    offset: usize,
    words: usize,
}

impl Drop for RootedArgs {
    /// Clears the slot (dropping references needs no running mutator: the
    /// task that needed them has finished, or will never run) and frees it.
    fn drop(&mut self) {
        let (offset, words) = (self.offset, self.words);
        self.roots
            .region
            .with(|region| region[offset..offset + words].fill(0));
        self.roots
            .free
            .lock()
            .entry(words)
            .or_default()
            .push(offset);
    }
}

/// A FIFO of fixed-size elements stored as words, for a channel's queue.
/// Popped words are zeroed, and the front is cut off once it is at least
/// half the storage, so the storage is at most about twice the most
/// elements ever queued at once.
pub(super) struct WordQueue {
    words: Vec<usize>,
    head: usize,
}

impl WordQueue {
    pub(super) const fn new() -> WordQueue {
        WordQueue {
            words: Vec::new(),
            head: 0,
        }
    }

    /// Appends the `size` bytes at `value` as `stride` words.
    ///
    /// # Safety
    /// `value` points to `size` readable bytes, and `size <= stride * 8`.
    pub(super) unsafe fn push(words: &mut Vec<usize>, stride: usize, value: usize, size: usize) {
        let at = words.len();
        words.resize(at + stride, 0);
        // SAFETY: guaranteed by the caller.
        unsafe {
            std::ptr::copy_nonoverlapping(
                value as *const u8,
                words[at..].as_mut_ptr().cast::<u8>(),
                size,
            );
        }
    }

    /// Moves the first element (`size` bytes in `stride` words) to `out`.
    ///
    /// # Safety
    /// The queue holds an element, `out` points to `size` writable bytes, and
    /// `size <= stride * 8`.
    pub(super) unsafe fn pop(
        words: &mut Vec<usize>,
        head: &mut usize,
        stride: usize,
        out: usize,
        size: usize,
    ) {
        let at = *head;
        // SAFETY: guaranteed by the caller.
        unsafe {
            std::ptr::copy_nonoverlapping(
                words[at..].as_ptr().cast::<u8>(),
                out as *mut u8,
                size,
            );
        }
        words[at..at + stride].fill(0);
        *head = at + stride;
        if *head * 2 >= words.len() {
            words.drain(..*head);
            *head = 0;
        }
    }

    /// The storage and the front, for [`WordQueue::push`] and
    /// [`WordQueue::pop`].
    pub(super) fn parts(&mut self) -> (&mut Vec<usize>, &mut usize) {
        (&mut self.words, &mut self.head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_queue_is_first_in_first_out_and_stays_small() {
        let mut queue = WordQueue::new();
        let mut next = 0u64;
        let mut expected = 0u64;
        for round in 0..1000u64 {
            for _ in 0..(round % 7) {
                let value = [next, !next, next * 3];
                let (words, _) = queue.parts();
                // SAFETY: 24 bytes in three words.
                unsafe { WordQueue::push(words, 3, value.as_ptr() as usize, 24) };
                next += 1;
            }
            for _ in 0..(round % 5) {
                if expected == next {
                    break;
                }
                let mut out = [0u64; 3];
                let (words, head) = queue.parts();
                // SAFETY: the queue holds an element; `out` has 24 bytes.
                unsafe { WordQueue::pop(words, head, 3, out.as_mut_ptr() as usize, 24) };
                assert_eq!(out, [expected, !expected, expected * 3]);
                expected += 1;
            }
            let (words, head) = queue.parts();
            assert!(*head * 2 < words.len().max(1));
            assert!(words.len() <= 3 * 2 * (next - expected + 1) as usize + 3);
        }
    }

    #[test]
    fn held_arguments_are_seen_until_released_and_slots_are_reused() {
        let roots = ArgRoots::new();
        let args = [0x5eed_c0de_u128];
        let held = roots.hold(&args, 8);
        let first = held.offset;
        roots
            .region
            .with(|words| assert_eq!(words[first], 0x5eed_c0de));
        drop(held);
        roots.region.with(|words| assert_eq!(words[first], 0));
        let again = roots.hold(&args, 8);
        assert_eq!(again.offset, first);
    }
}
