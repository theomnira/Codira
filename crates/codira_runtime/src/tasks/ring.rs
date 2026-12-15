//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The storage of a channel: a bounded multi-producer, multi-consumer ring of
//!   fixed-size elements with no lock (Dmitry Vyukov's bounded MPMC queue, with
//!   crossbeam's lap-stamped positions so that any capacity works). Waiting for
//!   room or for an element is the channel's business (`tasks`); the ring only
//!   tries.
//!
//! # The algorithm
//!
//! The scheme of crossbeam's `ArrayQueue`, after Dmitry Vyukov's bounded
//! MPMC queue. A position is a *stamp*: a lap number and a slot index,
//! `lap * one_lap + index`, where `one_lap` is the smallest power of two
//! above the capacity, so that a full ring (`tail` one lap past `head`) and an
//! empty one (`tail == head`) are told apart at any capacity, one included.
//! Every slot has a stamp too, initially its index. A sender reads `tail`;
//! the slot is free for it when the slot's stamp equals `tail`. It claims the
//! position by moving `tail` on (a compare-and-swap), writes the element and
//! publishes it by storing `tail + 1` into the slot's stamp (release). A
//! receiver does the same at `head`: the slot holds its element when the
//! slot's stamp is `head + 1`; it claims the position, copies the element
//! out and frees the slot for the next lap by storing `head + one_lap`
//! (release). When the stamps say otherwise, a fence and a look at the other
//! end tell full (or empty) from a race with another thread, which is retried.
//! The acquire load of a slot's stamp pairs with the release store that
//! published it, so the element's bytes -- and everything the sender wrote
//! before -- are visible to the one thread that claimed it.
//!
//! # Layout
//!
//! A slot is its stamp followed by the element's words, so a hand-over
//! touches one stretch of memory, not a stamp array and a data array. Slots
//! are a power of two of words (16 bytes for an 8-byte element, 32 for 16 or
//! 24 bytes) in memory aligned to 128 bytes, so no slot straddles a cache
//! line. Measured on 1,000,000 elements between two threads: slots of 24
//! bytes from an 8-byte-aligned buffer took 75-105 ms, padded and aligned
//! 31-37 ms; with stamps in an array of their own, strings through a
//! channel were 1.1-1.3x slower than with the mutex-guarded queue this ring
//! replaced, and with stamps in the slots they were not.
//!
//! # The collector
//!
//! For a channel whose elements hold references the slots' words are a
//! [`RootSpan`]: the collector reads them in place, conservatively, with the
//! world stopped. Only running mutators write them (a channel operation
//! transfers outside its blocking region; see `tasks`), and a running mutator
//! is never stopped in the middle of `try_push` or `try_pop` (there is no
//! safepoint inside), so the collector never sees a half-written element. A
//! receiver zeroes the words it took, so a slot that is free holds no stale
//! reference.
use std::sync::atomic::{AtomicUsize, Ordering};

use codira_memory::gc::root_region::RootSpan;

/// An atomic on a cache line of its own, so the head and the tail do not
/// share one.
#[repr(align(128))]
struct Padded(AtomicUsize);

/// Zeroed words on a 128-byte boundary (two cache lines, the unit the
/// adjacent-line prefetcher fetches).
struct Slots {
    start: std::ptr::NonNull<usize>,
    layout: std::alloc::Layout,
}

impl Slots {
    fn new(words: usize) -> Slots {
        let layout =
            std::alloc::Layout::from_size_align(words.max(1) * std::mem::size_of::<usize>(), 128)
                .expect("a channel's ring fits in memory");
        // SAFETY: the layout has a non-zero size.
        let start = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<usize>();
        let start =
            std::ptr::NonNull::new(start).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        Slots { start, layout }
    }

    /// The address of word `index`; in bounds by the callers' arithmetic.
    fn word(&self, index: usize) -> *mut usize {
        debug_assert!(index * std::mem::size_of::<usize>() < self.layout.size());
        // SAFETY: within the allocation (above).
        unsafe { self.start.as_ptr().add(index) }
    }

    fn bytes(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.start.as_ptr().cast(), self.layout) };
    }
}

pub(super) struct Ring {
    /// Registered first so that it is unregistered (dropped) before the
    /// words it covers are freed.
    _span: Option<RootSpan>,
    capacity: usize,
    /// The smallest power of two above `capacity`: one lap of stamps.
    one_lap: usize,
    /// Words per element.
    stride: usize,
    /// Words per slot: a stamp word followed by `stride` element words,
    /// rounded up to a power of two so that no slot straddles a cache line.
    slot_words: usize,
    /// The slots, on cache-line boundaries.
    words: Slots,
    head: Padded,
    tail: Padded,
}

// SAFETY: a slot's words are written only by the thread that claimed its
// position, and read only after the release/acquire pair on its sequence
// (see the module documentation).
unsafe impl Sync for Ring {}
// SAFETY: as above; nothing in it is tied to a thread.
unsafe impl Send for Ring {}

impl Ring {
    /// A ring of `capacity` elements of `stride` words; with `rooted`, the
    /// words are scanned by the collector.
    pub(super) fn new(capacity: usize, stride: usize, rooted: bool) -> Ring {
        let slot_words = (stride + 1).next_power_of_two();
        let words = Slots::new(capacity * slot_words);
        // Every slot's stamp starts as its index.
        for index in 0..capacity {
            // SAFETY: in bounds; nothing else sees the words yet.
            unsafe { *words.word(index * slot_words) = index };
        }
        let span = rooted.then(|| {
            // SAFETY: the words stay allocated (they are never resized) until
            // the ring is dropped, which drops the span first; they are
            // word-aligned. The stamps among them are small integers, which
            // a conservative scan ignores.
            unsafe { RootSpan::register(words.word(0).cast::<u8>(), words.bytes()) }
        });
        Ring {
            _span: span,
            capacity,
            one_lap: (capacity + 1).next_power_of_two(),
            stride,
            slot_words,
            words,
            head: Padded(AtomicUsize::new(0)),
            tail: Padded(AtomicUsize::new(0)),
        }
    }

    /// Whether the collector scans the slots: a slot that is free must
    /// then hold no stale reference.
    fn rooted(&self) -> bool {
        self._span.is_some()
    }

    fn stamp(&self, index: usize) -> &AtomicUsize {
        // SAFETY: the word is aligned, lives as long as `self`, and is only
        // ever accessed atomically.
        unsafe { AtomicUsize::from_ptr(self.words.word(index * self.slot_words)) }
    }

    fn slot(&self, index: usize) -> *mut usize {
        self.words.word(index * self.slot_words + 1)
    }

    /// The stamp after `stamp`: the next index, or index 0 of the next lap.
    fn next(&self, stamp: usize) -> usize {
        let index = stamp & (self.one_lap - 1);
        if index + 1 < self.capacity {
            stamp + 1
        } else {
            (stamp & !(self.one_lap - 1)).wrapping_add(self.one_lap)
        }
    }

    /// Appends the `size` bytes at `value` (the rest of the slot zeroed), if
    /// there is room.
    ///
    /// # Safety
    /// `value` points to `size` readable bytes, and `size <= stride * 8`.
    pub(super) unsafe fn try_push(&self, value: *const u8, size: usize) -> bool {
        let mut tail = self.tail.0.load(Ordering::Relaxed);
        loop {
            let index = tail & (self.one_lap - 1);
            let stamp = self.stamp(index).load(Ordering::Acquire);
            if stamp == tail {
                match self.tail.0.compare_exchange_weak(
                    tail,
                    self.next(tail),
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let slot = self.slot(index);
                        // SAFETY: this thread claimed the slot; it has
                        // `stride` words, at least `size` bytes.
                        unsafe {
                            std::ptr::copy_nonoverlapping(value, slot.cast::<u8>(), size);
                            let rest = self.stride * std::mem::size_of::<usize>() - size;
                            if rest > 0 {
                                std::ptr::write_bytes(slot.cast::<u8>().add(size), 0, rest);
                            }
                        }
                        self.stamp(index).store(tail + 1, Ordering::Release);
                        return true;
                    }
                    Err(current) => tail = current,
                }
            } else if stamp.wrapping_add(self.one_lap) == tail + 1 {
                // The slot still holds last lap's element: full, unless a
                // receiver has just taken it.
                std::sync::atomic::fence(Ordering::SeqCst);
                let head = self.head.0.load(Ordering::Relaxed);
                if head.wrapping_add(self.one_lap) == tail {
                    return false;
                }
                std::hint::spin_loop();
                tail = self.tail.0.load(Ordering::Relaxed);
            } else {
                std::hint::spin_loop();
                tail = self.tail.0.load(Ordering::Relaxed);
            }
        }
    }

    /// Moves the first `size` bytes of the oldest element to `out` (and
    /// zeroes its slot when the collector scans it), if there is one.
    ///
    /// # Safety
    /// `out` points to `size` writable bytes, and `size <= stride * 8`.
    pub(super) unsafe fn try_pop(&self, out: *mut u8, size: usize) -> bool {
        let mut head = self.head.0.load(Ordering::Relaxed);
        loop {
            let index = head & (self.one_lap - 1);
            let stamp = self.stamp(index).load(Ordering::Acquire);
            if head + 1 == stamp {
                match self.head.0.compare_exchange_weak(
                    head,
                    self.next(head),
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let slot = self.slot(index);
                        // SAFETY: this thread claimed the slot, which holds a
                        // published element of `stride` words.
                        unsafe {
                            std::ptr::copy_nonoverlapping(slot.cast::<u8>(), out, size);
                            if self.rooted() {
                                std::ptr::write_bytes(slot, 0, self.stride);
                            }
                        }
                        self.stamp(index)
                            .store(head.wrapping_add(self.one_lap), Ordering::Release);
                        return true;
                    }
                    Err(current) => head = current,
                }
            } else if stamp == head {
                // The slot is still free: empty, unless a sender has just
                // claimed it.
                std::sync::atomic::fence(Ordering::SeqCst);
                let tail = self.tail.0.load(Ordering::Relaxed);
                if tail == head {
                    return false;
                }
                std::hint::spin_loop();
                head = self.head.0.load(Ordering::Relaxed);
            } else {
                std::hint::spin_loop();
                head = self.head.0.load(Ordering::Relaxed);
            }
        }
    }

    /// Whether a send would find no room now (a hint: it may change at once).
    pub(super) fn looks_full(&self) -> bool {
        let tail = self.tail.0.load(Ordering::SeqCst);
        let head = self.head.0.load(Ordering::SeqCst);
        head.wrapping_add(self.one_lap) == tail
    }

    /// Whether the slot at the tail is free for this lap: a send would
    /// probably succeed. A hint that reads one slot's stamp and the tail,
    /// which senders write anyway -- nothing a receiver is writing -- so a
    /// sender waiting on it does not take cache lines from the receivers
    /// it is waiting for.
    pub(super) fn may_push(&self) -> bool {
        let tail = self.tail.0.load(Ordering::Relaxed);
        self.stamp(tail & (self.one_lap - 1))
            .load(Ordering::Relaxed)
            == tail
    }

    /// Whether the slot at the head holds this lap's element: a receive
    /// would probably succeed. A hint, as `may_push`: it reads the head
    /// and one slot's stamp, not the tail the senders are moving.
    pub(super) fn may_pop(&self) -> bool {
        let head = self.head.0.load(Ordering::Relaxed);
        self.stamp(head & (self.one_lap - 1))
            .load(Ordering::Relaxed)
            == head + 1
    }

    /// Whether a receive would find nothing now (a hint).
    pub(super) fn looks_empty(&self) -> bool {
        let head = self.head.0.load(Ordering::SeqCst);
        let tail = self.tail.0.load(Ordering::SeqCst);
        head == tail
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Every slot starts on a boundary of its own (power-of-two) size, in
    /// memory aligned to 128 bytes: none straddles a cache line.
    #[test]
    fn slots_do_not_straddle_cache_lines() {
        for stride in 1usize..=9 {
            let ring = Ring::new(5, stride, false);
            let bytes = ring.slot_words * std::mem::size_of::<usize>();
            assert!(ring.slot_words.is_power_of_two() && ring.slot_words > stride);
            for index in 0..5 {
                let start = ring.stamp(index).as_ptr() as usize;
                assert_eq!(start % bytes.min(128), 0, "stride {stride}, slot {index}");
                assert_eq!(ring.slot(index) as usize, start + 8);
            }
        }
    }

    /// The waiting hints follow the ring: a receive may succeed exactly
    /// when there is an element, a send exactly when there is room.
    #[test]
    fn the_hints_say_when_an_operation_may_succeed() {
        for capacity in [1usize, 3, 4] {
            let ring = Ring::new(capacity, 1, false);
            for lap in 0..3u64 {
                assert!(!ring.may_pop() && ring.may_push(), "lap {lap}");
                for k in 0..capacity as u64 {
                    // SAFETY: an 8-byte value into 8-byte elements.
                    assert!(unsafe { ring.try_push((&raw const k).cast(), 8) });
                    assert!(ring.may_pop());
                }
                assert!(!ring.may_push(), "full at capacity {capacity}");
                for _ in 0..capacity {
                    let mut out = 0u64;
                    assert!(ring.may_pop());
                    // SAFETY: as above.
                    assert!(unsafe { ring.try_pop((&raw mut out).cast(), 8) });
                    assert!(ring.may_push());
                }
            }
        }
    }

    #[test]
    fn a_ring_of_any_capacity_is_first_in_first_out() {
        for capacity in [1usize, 2, 3, 7, 64] {
            let ring = Ring::new(capacity, 2, false);
            let mut next = 0u64;
            let mut expected = 0u64;
            for round in 0..500u64 {
                for _ in 0..round % 9 {
                    let value = [next, !next];
                    // SAFETY: 16 bytes in two words.
                    if unsafe { ring.try_push(value.as_ptr().cast(), 16) } {
                        next += 1;
                    } else {
                        assert!(ring.looks_full());
                        break;
                    }
                }
                for _ in 0..round % 5 {
                    let mut out = [0u64; 2];
                    // SAFETY: as above.
                    if unsafe { ring.try_pop(out.as_mut_ptr().cast(), 16) } {
                        assert_eq!(out, [expected, !expected]);
                        expected += 1;
                    } else {
                        assert!(ring.looks_empty());
                        assert_eq!(expected, next);
                        break;
                    }
                }
                assert!(next - expected <= capacity as u64);
            }
        }
    }

    #[test]
    fn many_producers_and_consumers_lose_and_repeat_nothing() {
        const PRODUCERS: u64 = 4;
        const EACH: u64 = 20_000;
        let ring = Arc::new(Ring::new(5, 1, false));
        let total = std::sync::atomic::AtomicU64::new(0);
        let taken = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|s| {
            for p in 0..PRODUCERS {
                let ring = Arc::clone(&ring);
                s.spawn(move || {
                    for i in 0..EACH {
                        let value = p * EACH + i + 1;
                        // SAFETY: one word.
                        while !unsafe { ring.try_push((&raw const value).cast(), 8) } {
                            std::hint::spin_loop();
                        }
                    }
                });
            }
            for _ in 0..3 {
                let ring = Arc::clone(&ring);
                let (total, taken) = (&total, &taken);
                s.spawn(move || loop {
                    if taken.load(Ordering::Relaxed) >= PRODUCERS * EACH {
                        break;
                    }
                    let mut out = 0u64;
                    // SAFETY: one word.
                    if unsafe { ring.try_pop((&raw mut out).cast(), 8) } {
                        total.fetch_add(out, Ordering::Relaxed);
                        taken.fetch_add(1, Ordering::Relaxed);
                    } else {
                        std::hint::spin_loop();
                    }
                });
            }
        });
        let n = PRODUCERS * EACH;
        assert_eq!(taken.load(Ordering::Relaxed), n);
        assert_eq!(total.load(Ordering::Relaxed), n * (n + 1) / 2);
    }
}
