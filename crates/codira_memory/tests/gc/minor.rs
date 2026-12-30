//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Minor collections (`MarkSweep::collect_minor_blocking`): an old object
//!   that gets a reference to a young one between collections keeps it (the
//!   scan of old objects that may hold references), unreachable young objects
//!   are freed, old ones are kept until a full collection, and a minor
//!   collection is full when no full one ran yet.

use codira_memory::{
    gc::{GcPtr, GcRuntime, HasIndirectionPtr, MarkSweep, NoopObserver},
    HasStaticType, StructTypeBuilder, Type,
};

type Gc = MarkSweep<NoopObserver<codira_memory::gc::Event>>;

/// `struct Node { id: i64, next: Leaf }`; any node is stored in `next`
/// (the tracer only reads its offset).
fn node_type() -> (Type, usize) {
    let leaf = StructTypeBuilder::new("MinorLeaf")
        .add_field("value", i64::type_info().clone())
        .finish();
    let node = StructTypeBuilder::new("MinorNode")
        .add_field("id", i64::type_info().clone())
        .add_field("next", leaf)
        .finish();
    let offset = node.as_struct().unwrap().fields().get(1).unwrap().offset();
    (node, offset)
}

fn new_node(gc: &Gc, node: &Type, id: i64) -> GcPtr {
    let mut handle = gc.alloc(node);
    unsafe { *handle.deref_mut::<i64>() = id };
    handle
}

unsafe fn set_next(node: GcPtr, offset: usize, target: Option<GcPtr>) {
    let mut node = node;
    let slot = node.deref_mut::<u8>().add(offset).cast::<usize>();
    *slot = target.map_or(0, |t| <*const *mut std::ffi::c_void>::from(t) as usize);
}

unsafe fn id(node: GcPtr) -> i64 {
    *node.deref::<i64>()
}

/// Whether minor collections are on (`CODIRA_GC_MINOR=0` turns them off;
/// these tests then check the same heaps under full collections).
fn minor_on() -> bool {
    std::env::var("CODIRA_GC_MINOR").as_deref() != Ok("0")
}

/// Asserts that `n` minor collections ran, or none with them off.
fn assert_minor(gc: &Gc, n: u64) {
    assert_eq!(gc.minor_collections(), if minor_on() { n } else { 0 });
}

/// Objects the heap holds, counted in cells of `node`.
fn objects(gc: &Gc, cell: usize) -> usize {
    gc.stats().allocated_memory / cell
}

/// The case the scan of old objects exists for: no barrier records the
/// store, so without the scan the minor collection would free `young`
/// (and `younger`, reachable only through it) while `old` refers to them.
#[test]
fn an_old_object_given_a_young_reference_keeps_it_across_a_minor_collection() {
    let (node, next) = node_type();
    let gc = Gc::default();
    let old = new_node(&gc, &node, 1);
    let cell = gc.stats().allocated_memory;
    gc.root(old);
    // An old object only reachable from another old one.
    let old_tail = new_node(&gc, &node, 2);
    unsafe { set_next(old, next, Some(old_tail)) };
    gc.collect_blocking().unwrap();
    assert_eq!(gc.minor_collections(), 0);

    // Between collections: young objects, one chain of them stored into
    // the old tail, the rest garbage.
    let young = new_node(&gc, &node, 3);
    let younger = new_node(&gc, &node, 4);
    unsafe { set_next(young, next, Some(younger)) };
    unsafe { set_next(old_tail, next, Some(young)) };
    for i in 0..1000 {
        new_node(&gc, &node, 100 + i);
    }
    gc.collect_minor_blocking().unwrap();
    assert_minor(&gc, 1);

    let kept = objects(&gc, cell);
    // The conservative stack scan may retain a few garbage nodes.
    assert!(
        (4..=4 + 64).contains(&kept),
        "kept {kept} objects, 4 reachable"
    );
    // Reuse every freed cell, then read the chain.
    for i in 0..1000 {
        new_node(&gc, &node, -i);
    }
    assert_eq!(
        unsafe { (id(old), id(old_tail), id(young), id(younger)) },
        (1, 2, 3, 4)
    );
    gc.unroot(old);
}

#[test]
fn a_minor_collection_frees_young_garbage_and_keeps_old_garbage_until_a_full_one() {
    let (node, _) = node_type();
    let gc = Gc::default();
    let first = new_node(&gc, &node, 0);
    let cell = gc.stats().allocated_memory;
    // 1000 objects survive a full collection (rooted), so they are old.
    let old: Vec<GcPtr> = std::iter::once(first)
        .chain((1..1000).map(|i| new_node(&gc, &node, i)))
        .collect();
    for &o in &old {
        gc.root(o);
    }
    gc.collect_blocking().unwrap();
    for &o in &old {
        gc.unroot(o);
    }
    for i in 0..2000 {
        new_node(&gc, &node, -i);
    }
    gc.collect_minor_blocking().unwrap();
    assert_minor(&gc, 1);
    let kept = objects(&gc, cell);
    let old_kept = if minor_on() { 1000 } else { 0 };
    assert!(
        (old_kept..=old_kept + 64).contains(&kept),
        "the minor collection kept {kept}: the 1000 old objects, freed the 2000 young"
    );
    gc.collect_blocking().unwrap();
    let kept = objects(&gc, cell);
    assert!(
        kept <= 64,
        "the full collection freed the old garbage, kept {kept}"
    );
}

#[test]
fn the_first_collection_is_full_even_when_minor_is_asked_for() {
    let (node, _) = node_type();
    let gc = Gc::default();
    for i in 0..100 {
        new_node(&gc, &node, i);
    }
    gc.collect_minor_blocking().unwrap();
    assert_eq!(gc.minor_collections(), 0);
    gc.collect_minor_blocking().unwrap();
    assert_minor(&gc, 1);
}

/// A minor collection of a heap above the 16 MiB at which marking runs in
/// parallel: the markers must stop at old objects and still reach every
/// young object an old one refers to.
#[test]
fn a_parallel_minor_collection_keeps_young_objects_old_ones_refer_to() {
    let (node, next) = node_type();
    let gc = Gc::default();
    // 600,000 old nodes in one chain (about 19 MiB with headers).
    let n = 600_000;
    let first = new_node(&gc, &node, 0);
    let cell = gc.stats().allocated_memory;
    let mut old = Vec::with_capacity(n);
    old.push(first);
    for i in 1..n {
        let o = new_node(&gc, &node, i as i64);
        unsafe { set_next(old[i - 1], next, Some(o)) };
        old.push(o);
    }
    gc.root(first);
    gc.collect_blocking().unwrap();

    // Every 10th old node gets a young chain of two in place of its
    // successor; the old successor stays reachable through the young chain.
    // Plus young garbage.
    let mut young = Vec::new();
    for i in (0..n - 1).step_by(10) {
        let a = new_node(&gc, &node, -(i as i64) - 1);
        let b = new_node(&gc, &node, -(i as i64) - 2);
        unsafe {
            set_next(a, next, Some(b));
            set_next(b, next, Some(old[i + 1]));
            set_next(old[i], next, Some(a));
        }
        young.push((i, a, b));
    }
    for i in 0..100_000 {
        new_node(&gc, &node, i);
    }
    gc.collect_minor_blocking().unwrap();
    assert_minor(&gc, 1);
    let reachable = n + 2 * young.len();
    let kept = objects(&gc, cell);
    assert!(
        (reachable..=reachable + 64).contains(&kept),
        "kept {kept} objects, {reachable} reachable"
    );
    for i in 0..100_000 {
        new_node(&gc, &node, -1_000_000 - i);
    }
    for &(i, a, b) in &young {
        assert_eq!(
            unsafe { (id(a), id(b)) },
            (-(i as i64) - 1, -(i as i64) - 2),
            "young chain {i}"
        );
    }
    for (i, &o) in old.iter().enumerate() {
        assert_eq!(unsafe { id(o) }, i as i64, "old node {i}");
    }
    gc.unroot(first);
}

unsafe fn next_of(node: GcPtr, offset: usize) -> Option<GcPtr> {
    let address = *node.deref::<u8>().add(offset).cast::<usize>();
    (address != 0).then(|| GcPtr::from(address as codira_memory::gc::RawGcPtr))
}

/// Relocation moves old objects after the sweep recorded which old objects
/// a minor collection scans; the record must follow them. Here the old
/// node that gets a young reference is one that moved.
#[test]
fn a_minor_collection_scans_old_objects_at_the_address_relocation_moved_them_to() {
    let (node, next) = node_type();
    let gc = Gc::default();
    gc.set_compaction(true);
    let head = new_node(&gc, &node, -1);
    let cell = gc.stats().allocated_memory;
    gc.root(head);
    // Sparse blocks: 40,000 nodes, every 400th linked into a chain from the
    // rooted head, so the chain is reachable only through the heap and may
    // move.
    let address = |n: GcPtr| <*const *mut std::ffi::c_void>::from(n) as usize;
    let mut tail = head;
    let mut before = Vec::new();
    for i in 0..40_000 {
        let n = new_node(&gc, &node, i);
        if i % 400 == 0 {
            unsafe { set_next(tail, next, Some(n)) };
            before.push(address(n));
            tail = n;
        }
    }
    gc.collect_blocking().unwrap();
    assert!(gc.last_relocation().moved > 0, "{:?}", gc.last_relocation());
    // Walk the chain to a node that moved.
    let mut moved = None;
    let mut n = head;
    for (index, &old_address) in before.iter().enumerate() {
        n = unsafe { next_of(n, next) }.expect("chain");
        assert_eq!(unsafe { id(n) }, index as i64 * 400);
        if address(n) != old_address && moved.is_none() {
            moved = Some((index, n));
        }
    }
    let (index, moved) = moved.expect("a chain node moved");
    // Splice a young node in after it: the rest of the chain stays old and
    // kept, but the young node is reachable only from the moved one.
    let young = new_node(&gc, &node, 7);
    unsafe {
        set_next(young, next, next_of(moved, next));
        set_next(moved, next, Some(young));
    }
    for i in 0..1000 {
        new_node(&gc, &node, 100_000 + i);
    }
    gc.collect_minor_blocking().unwrap();
    assert_minor(&gc, 1);
    let reachable = 1 + 100 + 1;
    let kept = objects(&gc, cell);
    assert!(
        (reachable..=reachable + 64).contains(&kept),
        "kept {kept} objects, {reachable} reachable (young node after chain node {index})"
    );
    for i in 0..1000 {
        new_node(&gc, &node, -i);
    }
    assert_eq!(unsafe { id(young) }, 7);
    gc.unroot(head);
}
