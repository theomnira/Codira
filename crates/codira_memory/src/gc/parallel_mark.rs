//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Parallel marking for the stop-the-world collector: the transitive closure
//!   of the roots computed by several threads at once while the world is
//!   stopped, for heaps large enough that a collection is spent re-marking a
//!   big live set.
//!
//! # Why it is sound
//!
//! The world is stopped and the heap's write lock is held, so no mutator
//! changes a reference while the markers run: the graph is fixed. Each
//! marker claims an object by flipping its color from white to black with
//! one atomic compare-exchange; only the winner pushes it, so every reached
//! object is traced exactly once, by one thread. The collector reads the
//! colors only after `std::thread::scope` has joined every marker, which
//! orders all their writes before the sweep. Nothing else in the header is
//! written. The result is the same set of black objects as the sequential
//! loop: marking is a closure, independent of the order objects are visited
//! in.
//!
//! # Work sharing
//!
//! A unit of work is an object to trace, or a range of the elements of a
//! large array: an array of more than [`SPLIT`] references is cut into
//! ranges, so one big array (a million objects behind one array is the
//! common shape of a large live set) is scanned by every marker at once.
//! An object without references is only colored, never pushed. Each marker
//! keeps a local stack. When it holds more than two chunks of work it hands
//! one chunk to a shared pool; when it runs dry it takes a chunk from the
//! pool. A marker that finds the pool empty counts itself
//! idle and waits; marking ends when every marker is idle with the pool
//! empty, which no marker can change any more (an idle marker holds no
//! work, and only a marker holding work adds to the pool).

use std::{
    ptr::NonNull,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use parking_lot::Mutex;

use super::{
    heap::{ObjectHeader, COLOR_BLACK, COLOR_WHITE, FLAG_OLD},
    mark_sweep::{
        for_each_reference, for_each_reference_in, may_hold_references, reference_array_length,
    },
};

/// Work items per chunk handed between markers.
const CHUNK: usize = 512;

/// The most elements of an array one work item scans.
const SPLIT: usize = 4096;

/// Below this many roots and an estimated this many live bytes, marking
/// stays on the collecting thread: starting markers costs more than it
/// saves.
pub(crate) const PARALLEL_MIN_LIVE_BYTES: usize = 16 << 20;

/// Claims `header` for this marker: true if it was white and is now black.
///
/// # Safety
///
/// `header` must be an allocated object of the heap being collected, while
/// the world is stopped.
#[inline]
unsafe fn claim(header: *mut ObjectHeader) -> bool {
    let color = AtomicU8::from_ptr(std::ptr::addr_of_mut!((*header).color));
    color.load(Ordering::Relaxed) == COLOR_WHITE
        && color
            .compare_exchange(
                COLOR_WHITE,
                COLOR_BLACK,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
}

/// One unit of marking work: trace `object`, or, for a large array, only
/// its elements `lo..hi` (`hi == 0`: the whole object).
#[derive(Clone, Copy)]
struct Task {
    object: usize,
    lo: usize,
    hi: usize,
}

impl Task {
    fn whole(object: usize) -> Self {
        Task {
            object,
            lo: 0,
            hi: 0,
        }
    }
}

/// Work shared between markers.
struct Pool {
    /// A minor collection: old objects are neither claimed nor traced.
    minor: bool,
    chunks: Mutex<Vec<Vec<Task>>>,
    /// Markers waiting for work.
    idle: AtomicUsize,
    markers: usize,
}

/// Marks everything reachable from `roots` (already black) with `markers`
/// threads, the calling thread among them. `check` validates each traced
/// reference (debug builds).
///
/// # Safety
///
/// The world must be stopped and the heap's write lock held; every root
/// must be an allocated object of the heap, already colored black.
pub(crate) unsafe fn mark_parallel(
    roots: Vec<NonNull<ObjectHeader>>,
    markers: usize,
    minor: bool,
    check: &(dyn Fn(usize) + Sync),
) {
    let roots: Vec<Task> = roots
        .into_iter()
        .map(|r| Task::whole(r.as_ptr() as usize))
        .collect();
    let pool = Pool {
        minor,
        chunks: Mutex::new(roots.chunks(CHUNK).map(<[Task]>::to_vec).collect()),
        idle: AtomicUsize::new(0),
        markers,
    };
    std::thread::scope(|scope| {
        for _ in 1..markers {
            scope.spawn(|| run(&pool, check));
        }
        run(&pool, check);
    });
}

/// Traces one task, pushing the children that need tracing.
///
/// # Safety
///
/// As [`mark_parallel`]; `task.object` was claimed by this marker (or is a
/// range of an array that was).
unsafe fn trace(task: Task, stack: &mut Vec<Task>, pool: &Pool, check: &(dyn Fn(usize) + Sync)) {
    let header = &*(task.object as *const ObjectHeader);
    let mut visit = |child: NonNull<ObjectHeader>| {
        let child = child.as_ptr();
        check(child as usize);
        // A minor collection keeps old objects without marking them.
        if pool.minor && (*child).flags & FLAG_OLD != 0 {
            return;
        }
        if claim(child) && may_hold_references(&*child) {
            stack.push(Task::whole(child as usize));
        }
    };
    if task.hi != 0 {
        for_each_reference_in(header, task.lo, task.hi, &mut visit);
        return;
    }
    match reference_array_length(header) {
        Some(length) if length > SPLIT => {
            // Hand all but the first range to the pool, in chunks.
            let ranges: Vec<Task> = (SPLIT..length)
                .step_by(SPLIT)
                .map(|lo| Task {
                    object: task.object,
                    lo,
                    hi: (lo + SPLIT).min(length),
                })
                .collect();
            pool.chunks
                .lock()
                .extend(ranges.chunks(CHUNK.min(16)).map(<[Task]>::to_vec));
            for_each_reference_in(header, 0, SPLIT, &mut visit);
        }
        _ => for_each_reference(header, visit),
    }
}

/// One marker's loop.
fn run(pool: &Pool, check: &(dyn Fn(usize) + Sync)) {
    let mut stack: Vec<Task> = Vec::with_capacity(4 * CHUNK);
    loop {
        while let Some(task) = stack.pop() {
            // Safety: the caller of `mark_parallel` stopped the world; every
            // task names an allocated object this marker or another claimed.
            unsafe { trace(task, &mut stack, pool, check) };
            if stack.len() >= 2 * CHUNK {
                let share = stack.split_off(stack.len() - CHUNK);
                pool.chunks.lock().push(share);
            }
        }
        // Out of local work: take a chunk, or wait until there is one or
        // everyone is done.
        if let Some(chunk) = pool.chunks.lock().pop() {
            stack = chunk;
            continue;
        }
        pool.idle.fetch_add(1, Ordering::AcqRel);
        loop {
            let chunk = pool.chunks.lock().pop();
            if let Some(chunk) = chunk {
                pool.idle.fetch_sub(1, Ordering::AcqRel);
                stack = chunk;
                break;
            }
            if pool.idle.load(Ordering::Acquire) == pool.markers {
                return;
            }
            std::hint::spin_loop();
            std::thread::yield_now();
        }
    }
}
