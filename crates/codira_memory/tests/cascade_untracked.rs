//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Objects allocated outside any Cascade mutator stay untracked, and the
//!   tracing collector frees them like any other garbage. In a binary of its
//!   own: a collection scans conservatively the stack of every thread of the
//!   process parked in an allocation, and in the `cascade` binary other tests'
//!   mutator threads could hold a stale word that keeps the object alive (about
//!   one run in 60 of that binary).

use std::sync::Arc;

use codira_memory::{
    gc::{
        cascade::{CascadeConfig, OwnershipState},
        Event, GcPolicy, GcPtr, GcRuntime, MarkSweep, Observer,
    },
    HasStaticType, StructTypeBuilder, Type,
};
use parking_lot::Mutex;

#[derive(Default, Clone)]
struct DeallocLog {
    log: Arc<Mutex<Vec<GcPtr>>>,
}

impl Observer for DeallocLog {
    type Event = Event;

    fn event(&self, event: Event) {
        if let Event::Deallocation(handle) = event {
            self.log.lock().push(handle);
        }
    }
}

type Gc = MarkSweep<DeallocLog>;

/// Masks an object's address so that no word of this thread's stack looks
/// like a pointer to it to the conservative stack scan.
const ADDRESS_MASK: usize = 0x5a5a_5a5a_5a5a_5a5a;

/// Allocates an object outside any mutator, checks that it is untracked,
/// and returns its masked address: the frame that held the pointer is gone
/// (below the stack pointer, so not scanned) once this returns.
#[inline(never)]
fn alloc_untracked(gc: &Gc, ty: &Type) -> usize {
    let object = gc.alloc(ty);
    assert_eq!(
        gc.cascade().unwrap().word(object).state(),
        OwnershipState::Untracked
    );
    <*const *mut std::ffi::c_void>::from(object) as usize ^ ADDRESS_MASK
}

#[test]
fn objects_outside_mutators_stay_untracked() {
    let node = StructTypeBuilder::new("UntrackedNode")
        .add_field("canary", i64::type_info().clone())
        .finish();
    let log = DeallocLog::default();
    let gc = Arc::new(Gc::with_observer(log.clone()));
    gc.enable_cascade(CascadeConfig::default());
    gc.set_policy(GcPolicy::default().without_pacing());
    let masked = alloc_untracked(&gc, &node);
    for _ in 0..64 {
        gc.cascade_step(1 << 20).unwrap();
    }
    gc.collect_blocking().unwrap();
    let address = masked ^ ADDRESS_MASK;
    assert!(log
        .log
        .lock()
        .iter()
        .any(|&freed| <*const *mut std::ffi::c_void>::from(freed) as usize == address));
}
