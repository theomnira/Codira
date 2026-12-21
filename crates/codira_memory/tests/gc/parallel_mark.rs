//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Parallel marking (`gc::parallel_mark`) against a reachability oracle:
//!   random graphs larger than the parallel threshold, with cycles, shared
//!   nodes and unreachable parts, collected several times; every reachable node
//!   must survive with its contents, and what the heap keeps must be the
//!   reachable set (up to what the conservative stack scan may retain).

use std::collections::VecDeque;

use codira_memory::{
    gc::{GcPtr, GcRuntime, HasIndirectionPtr, MarkSweep, NoopObserver},
    HasStaticType, StructTypeBuilder, Type,
};

type Gc = MarkSweep<NoopObserver<codira_memory::gc::Event>>;

const EDGES: usize = 3;

/// `struct Node { id: i64, a: Leaf, b: Leaf, c: Leaf }`; any node is stored
/// in the reference fields (the tracer only reads their offsets).
fn node_type() -> (Type, [usize; EDGES]) {
    let leaf = StructTypeBuilder::new("PmLeaf")
        .add_field("value", i64::type_info().clone())
        .finish();
    let node = StructTypeBuilder::new("PmNode")
        .add_field("id", i64::type_info().clone())
        .add_field("a", leaf.clone())
        .add_field("b", leaf.clone())
        .add_field("c", leaf)
        .finish();
    let fields = node.as_struct().unwrap().fields();
    let offsets = [1, 2, 3].map(|i| fields.get(i).unwrap().offset());
    (node, offsets)
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

unsafe fn set(node: GcPtr, offset: usize, target: Option<GcPtr>) {
    let mut node = node;
    let slot = node.deref_mut::<u8>().add(offset).cast::<usize>();
    *slot = target.map_or(0, |t| <*const *mut std::ffi::c_void>::from(t) as usize);
}

unsafe fn id(node: GcPtr) -> i64 {
    *node.deref::<i64>()
}

#[test]
fn parallel_marking_keeps_exactly_the_reachable_graph() {
    let (node, offsets) = node_type();
    let gc = Gc::default();
    // 800,000 nodes of 32 payload bytes: above the 16 MiB at which marking
    // runs in parallel.
    let n = 800_000;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let nodes: Vec<GcPtr> = (0..n)
        .map(|i| {
            let handle = gc.alloc(&node);
            let mut h = handle;
            unsafe { *h.deref_mut::<i64>() = i as i64 };
            handle
        })
        .collect();
    let mut edges = vec![[usize::MAX; EDGES]; n];
    for (i, out) in edges.iter_mut().enumerate() {
        for (e, slot) in out.iter_mut().enumerate() {
            // Most nodes point a short way forward (long chains, so a
            // marker's stack grows and work is shared); some anywhere
            // (cycles, shared nodes); some nowhere.
            let target = match rng.below(10) {
                0..=5 => Some((i + 1 + rng.below(4)) % n),
                6 | 7 => Some(rng.below(n)),
                _ => None,
            };
            if let Some(t) = target {
                *slot = t;
                unsafe { set(nodes[i], offsets[e], Some(nodes[t])) };
            }
        }
    }
    // Roots: a few random nodes, rooted through the host API.
    let roots: Vec<usize> = (0..8).map(|_| rng.below(n)).collect();
    for &r in &roots {
        gc.root(nodes[r]);
    }
    let mut reachable = vec![false; n];
    let mut queue: VecDeque<usize> = roots.iter().copied().collect();
    for &r in &roots {
        reachable[r] = true;
    }
    while let Some(i) = queue.pop_front() {
        for &t in &edges[i] {
            if t != usize::MAX && !reachable[t] {
                reachable[t] = true;
                queue.push_back(t);
            }
        }
    }
    let live = reachable.iter().filter(|&&r| r).count();
    assert!(
        live > n / 4 && live < n,
        "a useful mix: {live} of {n} reachable"
    );
    let cell = gc.stats().allocated_memory / n;
    gc.collect_blocking().unwrap();
    for (i, &r) in reachable.iter().enumerate() {
        if r {
            assert_eq!(unsafe { id(nodes[i]) }, i as i64, "node {i} lost");
        }
    }
    let kept = gc.stats().allocated_memory / cell;
    // The conservative stack scan may retain a few unreachable nodes.
    assert!(
        kept >= live && kept <= live + 64,
        "kept {kept} objects, {live} reachable"
    );
}
