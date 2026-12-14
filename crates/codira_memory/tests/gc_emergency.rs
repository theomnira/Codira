//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - A collection at the heap limit scans every thread running Codira
//!   code, including one blocked in a runtime call.
//!
//! In a test binary of its own: its thread registers as running Codira
//! code, and every collection in the process scans registered threads'
//! stacks conservatively. A stale word on that stack (its memory may be a
//! reused stack of an exited thread) can name a cell that another test's
//! heap reuses and keep one object there alive, which breaks the exact
//! byte counts the tests in `tests/gc` assert. Cargo runs test binaries
//! one at a time.

use std::sync::Arc;

use codira_memory::{
    gc::{GcPtr, GcRuntime, HasIndirectionPtr, MarkSweep, NoopObserver},
    HasStaticType, StructTypeBuilder, Type,
};

type Gc = MarkSweep<NoopObserver<codira_memory::gc::Event>>;

const BLOCK: usize = 64 * 1024;

/// `struct Node { value: i64, leaf: Leaf }` and `struct Leaf { value: i64 }`.
fn node_type() -> (Type, Type) {
    let leaf = StructTypeBuilder::new("Leaf")
        .add_field("value", i64::type_info().clone())
        .finish();
    let node = StructTypeBuilder::new("Node")
        .add_field("value", i64::type_info().clone())
        .add_field("leaf", leaf.clone())
        .finish();
    (node, leaf)
}

unsafe fn write<T>(handle: GcPtr, offset: usize, value: T) {
    let mut handle = handle;
    *handle.deref_mut::<u8>().add(offset).cast::<T>() = value;
}

unsafe fn read<T: Copy>(handle: GcPtr, offset: usize) -> T {
    *handle.deref::<u8>().add(offset).cast::<T>()
}

#[test]
fn emergency_collection_scans_every_thread_in_codira_code() {
    use codira_memory::gc::safepoint;

    let (node, leaf) = node_type();
    let gc = Arc::new(Gc::default());
    gc.set_heap_limit(Some(4 * BLOCK));

    let ready = Arc::new(std::sync::Barrier::new(2));
    let done = Arc::new(std::sync::Barrier::new(2));
    let other = {
        let (gc, leaf, ready, done) = (gc.clone(), leaf.clone(), ready.clone(), done.clone());
        std::thread::spawn(move || {
            // Like a task: inside Codira code, holding an object referenced
            // only from its own stack, and blocked in a runtime call.
            let _guard = safepoint::enter();
            let held = gc.alloc(&leaf);
            unsafe { write(held, 0, 33i64) };
            safepoint::blocking(|| {
                ready.wait();
                done.wait();
            });
            unsafe { read::<i64>(std::hint::black_box(held), 0) }
        })
    };
    ready.wait();

    // Leaves and nodes share a size class, so a wrongly freed `held` would
    // be reused and overwritten here.
    for i in 0..100_000i64 {
        let n = gc.alloc(&node);
        unsafe { write(n, 0, i) };
    }
    assert!(gc.emergency_collections() > 0);
    done.wait();
    assert_eq!(
        other.join().unwrap(),
        33,
        "the other thread's object was freed"
    );
}

