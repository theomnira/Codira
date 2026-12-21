//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The entry points of Cascade that compiled code calls (`CASCADE.md`,
//!   section 9): adopting a fresh object as `UNIQUE`, and releasing it at the
//!   last use the compiler's uniqueness analysis proved
//!   (`codira_hir::uniqueness`).
//!
//! # The contract
//!
//! Compiled code holds its references in stack slots and registers, which
//! Cascade does not see between collections, so compiled code may only ask
//! for what needs no knowledge of them:
//!
//! - [`Cascade::adopt_compiled`] marks an object the calling thread has just
//!   allocated, and that nothing refers to yet, `UNIQUE`. Only the allocation
//!   sites whose objects the compiler may later release are adopted; every
//!   other object stays untracked and belongs to tracing.
//! - [`Cascade::release_compiled`] is called once per adopted object, at a
//!   point after which the compiler proved nothing refers to it: no local (the
//!   binding is the only one, and dead), no heap object (it never escaped), no
//!   other thread (it was never sent anywhere). The runtime does not trust the
//!   proof blindly. It reclaims only if the word is exactly that of a fresh
//!   unique object -- `UNIQUE`, unpublished, no count, no borrow, no queue flag
//!   -- the object is allocated, and the host does not root it. Otherwise
//!   nothing happens and tracing reclaims the object when it is garbage. A
//!   wrong proof that the checks catch costs a deferred reclamation, never a
//!   premature one.
//!
//! A release is *shallow*: the objects the released one refers to are not
//! touched. Compiled code emits no write barrier, so their reference
//! counts are not maintained, and reclaiming them is left to tracing.
//!
//! Stale copies of the released reference may stay in dead stack slots or
//! spill words. The collector resolves every stack word through the heap's
//! object lookup (`HeapInner::objects_referenced_by`), precise words
//! included, so such a word names a free cell (ignored) or a reused cell
//! (whose live object it keeps alive one collection longer) -- never a
//! dangling object.

use std::sync::atomic::Ordering;

use super::{host_roots, set_word, word_of, Cascade, OwnershipState, Word};
use crate::gc::{
    heap::{header_of, STATE_ALLOCATED},
    GcPtr,
};

impl Cascade {
    /// Marks `object`, which the calling thread has just allocated and
    /// nothing refers to yet, as a unique object of compiled code.
    ///
    /// # Safety
    ///
    /// `object` must be a live object of this engine's heap that no other
    /// thread can reach, and whose ownership word nothing else writes.
    #[inline]
    pub unsafe fn adopt_compiled(&self, object: GcPtr) {
        set_word(header_of(object).as_ptr() as usize, Word::new_unique());
    }

    /// Releases the adopted `object` at its last use: reclaims it now if
    /// the runtime's checks pass (returns `true`), and otherwise leaves it
    /// to tracing (`false`). See the module documentation.
    ///
    /// # Safety
    ///
    /// `object` must have been adopted by [`Cascade::adopt_compiled`] on
    /// this thread, released at most once, and not be used after the call.
    pub unsafe fn release_compiled(&self, object: GcPtr) -> bool {
        let address = header_of(object).as_ptr() as usize;
        let header = &*header_of(object).as_ptr();
        let fresh = header.state.load(Ordering::Relaxed) == STATE_ALLOCATED
            && word_of(address).bits() == Word::new_unique().bits()
            && host_roots(address) == 0;
        if !fresh {
            self.counters
                .unique_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        set_word(
            address,
            Word::UNTRACKED.with_state(OwnershipState::Reclaimed),
        );
        if self.config.on_reclaim.is_some() {
            self.report_reclaim(address);
        }
        // The common case of a temporary: the last cell this thread
        // allocated, given back to its own run without the lock. Otherwise
        // one cell under the lock.
        // That path counts in the thread's own counters (`Cascade::stats`
        // adds them up); only the locked path touches the shared ones.
        if self.heap.release_last_cell(header_of(object)).is_some() {
            return true;
        }
        let bytes = {
            let mut inner = self.heap.inner.write();
            inner.reclaim_objects(&[address])
        };
        self.counters
            .unique_reclaimed
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .reclaimed_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
        true
    }
}
