//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Mark-sweep garbage collector over the segregated size-class heap
//!   (`gc::heap`): host-rooted tracing, sweeping, and hot-reload memory
//!   migration.
use std::{
    alloc::Layout,
    collections::HashMap,
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    cast,
    gc::{
        array::ArrayHeader,
        cascade::{Cascade, CascadeConfig, CascadeHost, Mutator, StepReport},
        frames,
        heap::{
            array_payload_layout, handle_of, header_of, AllocError, Heap, HeapInner, ObjectHeader,
            PayloadMigration, SweepOutcome, COLOR_BLACK, COLOR_WHITE, FLAG_OLD,
        },
        parallel_mark::{mark_parallel, PARALLEL_MIN_LIVE_BYTES},
        policy::GcPolicy,
        safepoint,
        stats::{CollectionCounts, CollectionReport, GcStats, PauseHistogram, Trigger},
        Array as GcArray, Event, GcPtr, GcRuntime, Observer, Stats, TypeTrace,
    },
    mapping::{self, resolve_struct_to_struct_edit, Action, FieldMapping, Mapping, MemoryMapper},
    r#type::{Type, TypeData},
};

/// Returns the offset of the first element of an array whose elements are of
/// type `element`, relative to the start of the array payload.
pub(crate) fn array_data_offset(element: &TypeData) -> usize {
    Layout::new::<ArrayHeader>()
        .extend(element.reference_layout())
        .expect("error creating combined layout of header and element")
        .1
}

/// Calls `f` for every non-null GC reference stored in the payload of
/// `header`.
///
/// # Safety
///
/// `header` must be an allocated object whose payload matches its type.
#[inline]
pub(crate) unsafe fn for_each_reference(
    header: &ObjectHeader,
    mut f: impl FnMut(NonNull<ObjectHeader>),
) {
    for_each_reference_slot(header, |slot| {
        if let Some(child) = NonNull::new(*slot) {
            f(child);
        }
    });
}

/// Calls `f` with the address of every slot of `header`'s payload that
/// holds a GC reference (null or not).
///
/// # Safety
///
/// `header` must be an allocated object whose payload matches its type.
#[inline]
pub(crate) unsafe fn for_each_reference_slot(
    header: &ObjectHeader,
    mut f: impl FnMut(*mut *mut ObjectHeader),
) {
    let ty = header.type_data();
    let payload = header.data;
    let mut visit = |slot: *mut u8| f(slot.cast::<*mut ObjectHeader>());

    if let Some(element) = ty.array_element() {
        let length = (*payload.cast::<ArrayHeader>()).length;
        if length == 0 {
            return;
        }
        let elements = payload.add(array_data_offset(element));
        let stride = element.reference_layout().pad_to_align().size();
        if element.is_reference() {
            for index in 0..length {
                visit(elements.add(index * stride));
            }
        } else {
            let offsets = element.ref_offsets();
            if offsets.is_empty() {
                return;
            }
            for index in 0..length {
                let element_ptr = elements.add(index * stride);
                for &offset in offsets {
                    visit(element_ptr.add(offset as usize));
                }
            }
        }
    } else {
        for &offset in ty.ref_offsets() {
            visit(payload.add(offset as usize));
        }
    }
}

/// Whether an object of `header`'s type can hold references at all. A
/// marker only needs to color an object that cannot: it has nothing to
/// trace.
///
/// # Safety
///
/// `header` must be an allocated object.
#[inline]
pub(crate) unsafe fn may_hold_references(header: &ObjectHeader) -> bool {
    let ty = header.type_data();
    match ty.array_element() {
        Some(element) => element.is_reference() || !element.ref_offsets().is_empty(),
        None => !ty.ref_offsets().is_empty(),
    }
}

/// The length of `header` if it is an array whose elements may hold
/// references, else `None`.
///
/// # Safety
///
/// `header` must be an allocated object.
pub(crate) unsafe fn reference_array_length(header: &ObjectHeader) -> Option<usize> {
    let element = header.type_data().array_element()?;
    (element.is_reference() || !element.ref_offsets().is_empty())
        .then(|| (*header.data.cast::<ArrayHeader>()).length)
}

/// [`for_each_reference`] over the elements `lo..hi` of the array `header`
/// only (see [`reference_array_length`]).
///
/// # Safety
///
/// `header` must be an allocated array, `hi` at most its length, and no
/// thread may write it meanwhile.
pub(crate) unsafe fn for_each_reference_in(
    header: &ObjectHeader,
    lo: usize,
    hi: usize,
    mut f: impl FnMut(NonNull<ObjectHeader>),
) {
    let element = header
        .type_data()
        .array_element()
        .expect("for_each_reference_in takes an array");
    let elements = header.data.add(array_data_offset(element));
    let stride = element.reference_layout().pad_to_align().size();
    let mut visit = |slot: *mut u8| {
        if let Some(child) = NonNull::new(*slot.cast::<*mut ObjectHeader>()) {
            f(child);
        }
    };
    if element.is_reference() {
        for index in lo..hi {
            visit(elements.add(index * stride));
        }
    } else {
        let offsets = element.ref_offsets();
        for index in lo..hi {
            let element_ptr = elements.add(index * stride);
            for &offset in offsets {
                visit(element_ptr.add(offset as usize));
            }
        }
    }
}

/// An iterator over all GC objects referenced by another object.
pub struct Trace {
    references: std::vec::IntoIter<GcPtr>,
}

impl Iterator for Trace {
    type Item = GcPtr;

    fn next(&mut self) -> Option<Self::Item> {
        self.references.next()
    }
}

impl TypeTrace for Type {
    type Trace = Trace;

    fn trace(&self, obj: GcPtr) -> Self::Trace {
        let header = header_of(obj);
        let mut references = Vec::new();
        // Safety: the caller provides a handle to an allocated object.
        unsafe {
            for_each_reference(header.as_ref(), |child| references.push(handle_of(child)));
        }
        Trace {
            references: references.into_iter(),
        }
    }
}

/// Implements a mark-sweep garbage collector.
///
/// Objects live in a segregated size-class heap with inline headers (see the
/// `gc::heap` module). Roots are the objects the host rooted through
/// [`GcRuntime::root`], plus -- because generated code has no stack maps --
/// every word on the stack of every thread that runs Codira code, scanned
/// conservatively. A collection stops the world first: it waits until every
/// such thread has parked at a safepoint (an allocation) or in a blocking
/// runtime call, scans their stacks, collects, and resumes them (see
/// [`safepoint`]).
///
/// A collection starts in one of four ways (see [`Trigger`]):
///
/// - **pacing**: the heap grew by the [`GcPolicy`]'s percentage over what the
///   previous collection left live; the next allocation by a thread running
///   Codira code collects;
/// - **the heap limit**: an allocation would exceed it; it collects and retries
///   once, and fails with [`AllocError::LimitExceeded`] if the memory is still
///   not there;
/// - [`MarkSweep::request_collection`]: returns at once; the collection runs on
///   a thread of the collector's own;
/// - [`MarkSweep::collect_blocking`]: returns when the collection is done.
///
/// The last two are requests from outside. They wait until Codira code has
/// run for the policy's mutator window since the previous collection, and a
/// request is folded into any collection that starts after it was made, so
/// no loop of requests can starve the threads running Codira code.
pub struct MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    pub(crate) heap: Arc<Heap>,
    pub(crate) core: Arc<Core<O>>,
    /// Requests for [`MarkSweep::request_collection`]'s thread.
    requests: Arc<Requests>,
    /// That thread, once started.
    request_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Says where the heap limit came from, for the diagnostic of a failed
    /// allocation (see [`MarkSweep::set_heap_limit_note`]).
    limit_note: Mutex<Option<String>>,
    /// Test-only fault injection: 0 when disarmed; otherwise the number of
    /// allocations, this one included, until one fails (see
    /// [`MarkSweep::fail_nth_allocation`]).
    fault_countdown: AtomicU64,
    /// Allocations that fault injection made fail.
    injected_failures: AtomicU64,
    /// What the last hot-reload migration replaced, while an update may
    /// still be rolled back (see [`MarkSweep::arm_update_undo`]).
    update_undo: Mutex<UpdateUndo>,
}

/// The undo log of a hot-reload migration: every replaced payload with the
/// object's old type, every object whose type pointer alone changed, and the
/// objects kept alive (rooted) so that none of them, and nothing the old
/// payloads refer to, is freed before the update is committed or rolled back.
#[derive(Default)]
struct UpdateUndo {
    armed: bool,
    payloads: Vec<(usize, Type, PayloadMigration)>,
    retypes: Vec<(usize, Type)>,
    rooted: Vec<GcPtr>,
}

// Safety: the raw addresses in the log are only dereferenced with the world
// stopped, by the thread that holds the stop.
unsafe impl Send for UpdateUndo {}

/// What a collection needs, shared with [`MarkSweep::request_collection`]'s
/// thread.
pub(crate) struct Core<O> {
    heap: Arc<Heap>,
    observer: O,
    policy: Mutex<GcPolicy>,
    accounting: Mutex<Accounting>,
    /// Collections started, ever. Written with the world stopped.
    started: AtomicU64,
    /// What region arenas did. See `gc::region`.
    pub(crate) regions: super::region::RegionCounters,
    /// The Cascade engine, once a host enabled it (experimental, off by
    /// default; see `CASCADE.md`).
    cascade: OnceLock<Arc<Cascade>>,
    /// Whether collections evacuate sparse blocks (see
    /// [`MarkSweep::set_compaction`]).
    compaction: AtomicBool,
    /// What the last collection's relocation did.
    last_relocation: Mutex<RelocationReport>,
    /// Objects every relocation so far moved.
    moved_total: AtomicU64,
    /// Objects made once per heap and rooted for its lifetime, by key
    /// ([`MarkSweep::permanent`]).
    permanent: RwLock<Vec<(usize, GcPtr)>>,
    /// The next collection must be full: none ran yet, or something
    /// rewrote objects outside a collection (migration, rollback).
    pub(crate) force_full: AtomicBool,
    /// Payload bytes live after the last full collection.
    live_after_full: AtomicU64,
    /// Minor collections run so far.
    minor_collections: AtomicU64,
    /// [`MarkSweep::collect_minor_blocking`] asked for the next explicit
    /// collection to be minor.
    minor_requested: AtomicBool,
}

/// The collector's statistics and the state its fairness rule needs.
#[derive(Default)]
struct Accounting {
    counts: CollectionCounts,
    bytes_reclaimed: u64,
    objects_reclaimed: u64,
    time_to_safepoint: Duration,
    pauses: PauseHistogram,
    /// When the previous collection ended, and how long it paused.
    last_end: Option<Instant>,
    last_pause: Duration,
    last_report: CollectionReport,
}

/// Pending [`MarkSweep::request_collection`] calls.
#[derive(Default)]
struct Requests {
    state: Mutex<RequestState>,
    wake: Condvar,
}

#[derive(Default)]
struct RequestState {
    /// A request is waiting for a collection to start.
    pending: bool,
    /// [`Core::started`] when the first pending request was made: a
    /// collection that starts after that satisfies it.
    started_at_request: u64,
    /// The collector is being dropped.
    shutdown: bool,
}

/// What the relocation of one collection did, for measurements (see
/// [`MarkSweep::set_compaction`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelocationReport {
    /// How long the world was stopped for the collection itself (marking,
    /// moving, sweeping), excluding the wait for threads to park.
    pub pause: std::time::Duration,
    /// Objects moved out of sparse blocks.
    pub moved: usize,
    /// Objects the stacks referred to (which could not move); rooted and
    /// pinned objects are not counted.
    pub pinned: usize,
    /// Bytes the heap held from the system after the collection.
    pub committed: usize,
}

/// Blocks at most this full (in percent of their cells) are evacuated.
const EVACUATE_LIVE_PERCENT: usize = 25;

impl<O> Default for MarkSweep<O>
where
    O: Observer<Event = Event> + Default,
{
    fn default() -> Self {
        Self::with_observer(O::default())
    }
}

impl<O> MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    /// Creates a `MarkSweep` memory collector with the specified `Observer`
    /// and the default [`GcPolicy`] (pacing on, no heap limit).
    pub fn with_observer(observer: O) -> Self {
        let heap = Heap::new(None);
        let policy = GcPolicy::default();
        heap.inner
            .write()
            .set_pacing(policy.growth_percent, policy.min_heap);
        Self {
            heap: heap.clone(),
            core: Arc::new(Core {
                heap,
                observer,
                policy: Mutex::new(policy),
                accounting: Mutex::new(Accounting::default()),
                started: AtomicU64::new(0),
                regions: super::region::RegionCounters::new(),
                cascade: OnceLock::new(),
                compaction: AtomicBool::new(matches!(
                    std::env::var("CODIRA_GC_COMPACT").as_deref(),
                    Ok("1")
                )),
                last_relocation: Mutex::new(RelocationReport::default()),
                moved_total: AtomicU64::new(0),
                permanent: RwLock::new(Vec::new()),
                force_full: AtomicBool::new(true),
                live_after_full: AtomicU64::new(0),
                minor_collections: AtomicU64::new(0),
                minor_requested: AtomicBool::new(false),
            }),
            requests: Arc::new(Requests::default()),
            request_thread: Mutex::new(None),
            limit_note: Mutex::new(None),
            fault_countdown: AtomicU64::new(0),
            injected_failures: AtomicU64::new(0),
            update_undo: Mutex::new(UpdateUndo::default()),
        }
    }

    /// **Test-only fault injection.** Makes the `n`th GC allocation from now
    /// fail with [`AllocError::Injected`] (`n` counts from 1); every other
    /// allocation is unaffected, and injection disarms itself once it fired.
    /// `None` (or `Some(0)`) disarms it.
    ///
    /// Every allocation point of the collector counts, on every thread:
    /// [`MarkSweep::try_alloc`], [`MarkSweep::try_alloc_array`] and
    /// [`MarkSweep::try_grow_array`] (so objects, arrays, strings and array
    /// growth from generated code, the runtime and the host, and heap
    /// snapshot restores). Hot-reload migration allocates under the heap
    /// lock without going through these and is not counted.
    ///
    /// A harness runs a program with `n = 1, 2, ...` until it no longer
    /// fails, which checks every allocation point the program reaches. When
    /// disarmed this costs one relaxed load per allocation.
    pub fn fail_nth_allocation(&self, n: Option<u64>) {
        self.fault_countdown.store(n.unwrap_or(0), Ordering::SeqCst);
    }

    /// Returns how many allocations fault injection made fail.
    pub fn injected_failures(&self) -> u64 {
        self.injected_failures.load(Ordering::SeqCst)
    }

    /// Counts one allocation against [`MarkSweep::fail_nth_allocation`].
    #[inline]
    fn check_fault(&self) -> Result<(), AllocError> {
        if self.fault_countdown.load(Ordering::Relaxed) == 0 {
            Ok(())
        } else {
            self.count_fault()
        }
    }

    #[cold]
    #[inline(never)]
    fn count_fault(&self) -> Result<(), AllocError> {
        let previous =
            self.fault_countdown
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
        if previous == Ok(1) {
            self.injected_failures.fetch_add(1, Ordering::SeqCst);
            Err(AllocError::Injected)
        } else {
            Ok(())
        }
    }

    /// Returns the observer
    pub fn observer(&self) -> &O {
        &self.core.observer
    }

    /// Enables the experimental Cascade reclamation engine on this heap
    /// (`crates/codira_memory/CASCADE.md`) and returns it; if it is already
    /// enabled, returns the existing engine and ignores `config`.
    ///
    /// Only objects allocated through a Cascade [`Mutator`] are managed by
    /// it; every other object, and every object while no mutator runs, is
    /// reclaimed by tracing exactly as before. Tracing collections become
    /// slightly more expensive: they treat the mutators' local references
    /// as roots and resynchronise the reference counts afterwards.
    pub fn enable_cascade(&self, config: CascadeConfig) -> Arc<Cascade> {
        self.core
            .cascade
            .get_or_init(|| Arc::new(Cascade::new(self.heap.clone(), config)))
            .clone()
    }

    /// Returns the Cascade engine, if it was enabled.
    pub fn cascade(&self) -> Option<&Arc<Cascade>> {
        self.core.cascade.get()
    }

    /// Runs one bounded step of Cascade collector work (see
    /// [`Cascade::step`]); `None` if Cascade is not enabled.
    pub fn cascade_step(&self, budget: usize) -> Option<StepReport> {
        let cascade = self.core.cascade.get()?;
        Some(cascade.step(self, budget))
    }

    /// The bytes of objects Cascade has found or suspects to be garbage but
    /// not reclaimed yet (0 if Cascade is not enabled). Not included in
    /// [`Stats::allocated_memory`], which counts them as live until they
    /// are reclaimed.
    pub fn cascade_deferred_bytes(&self) -> usize {
        self.core.cascade.get().map_or(0, |c| c.deferred_bytes())
    }

    /// Returns the bytes the heap currently holds from the system:
    /// size-class blocks (including cached empty blocks), individually
    /// allocated large objects and out-of-line payloads. This is larger than
    /// [`Stats::allocated_memory`], which only counts live payload bytes.
    pub fn committed_bytes(&self) -> usize {
        self.heap.committed()
    }

    /// Limits the bytes the heap may hold from the system (size-class blocks,
    /// large objects and out-of-line payloads; see
    /// [`MarkSweep::committed_bytes`]). `None` removes the limit. Lowering
    /// the limit below the current size releases nothing; the heap simply
    /// stops growing.
    ///
    /// This caps the garbage-collected heap only: raw allocations a program
    /// makes outside the GC (arenas, `codira_alloc`, pages) are not counted.
    pub fn set_heap_limit(&self, limit: Option<usize>) {
        self.heap.inner.write().set_limit(limit);
    }

    /// Returns the heap limit, if any.
    pub fn heap_limit(&self) -> Option<usize> {
        self.heap.inner.read().limit()
    }

    /// Records where the heap limit came from (a flag, a setting, a
    /// default), in words a user can act on. The runtime prints it with the
    /// diagnostic of an allocation that fails at the limit.
    pub fn set_heap_limit_note(&self, note: Option<String>) {
        *self.limit_note.lock() = note;
    }

    /// Returns what [`MarkSweep::set_heap_limit_note`] recorded.
    pub fn heap_limit_note(&self) -> Option<String> {
        self.limit_note.lock().clone()
    }

    /// Sets when the collector runs besides at the heap limit (pacing) and
    /// how requests from outside share time with Codira code (see
    /// [`GcPolicy`]).
    pub fn set_policy(&self, policy: GcPolicy) {
        self.heap
            .inner
            .write()
            .set_pacing(policy.growth_percent, policy.min_heap);
        *self.core.policy.lock() = policy;
    }

    /// Returns the current [`GcPolicy`].
    pub fn policy(&self) -> GcPolicy {
        self.core.policy.lock().clone()
    }

    /// Returns how many collections were started because an allocation hit
    /// the heap limit.
    pub fn emergency_collections(&self) -> usize {
        self.core.accounting.lock().counts.at_limit as usize
    }

    /// Returns the heap's statistics: its size, allocation totals,
    /// collections by cause, what they reclaimed and how long they paused.
    ///
    /// Counting costs a load and a store of two thread-local counters per
    /// allocation, and a few clock readings per collection; reading the
    /// statistics takes the heap lock briefly. Allocation totals of threads
    /// that are allocating at the moment may be a few objects behind.
    pub fn heap_stats(&self) -> GcStats {
        let counters = self.heap.inner.read().counters();
        let accounting = self.core.accounting.lock();
        let pauses = accounting.pauses.summary();
        GcStats {
            heap_bytes: counters.committed,
            peak_heap_bytes: counters.peak_committed,
            heap_limit: counters.limit,
            live_bytes: counters.live,
            live_bytes_after_last_collection: counters.live_after_sweep,
            next_paced_collection_at: counters.trigger,
            bytes_allocated: counters.bytes_allocated,
            objects_allocated: counters.objects_allocated,
            collections: accounting.counts,
            bytes_reclaimed: accounting.bytes_reclaimed,
            objects_reclaimed: accounting.objects_reclaimed,
            collection_time: pauses.total,
            time_to_safepoint: accounting.time_to_safepoint,
            pauses,
        }
    }

    /// Allocates an object of type `ty`, or returns why the heap could not
    /// provide the memory.
    ///
    /// Every allocation is a safepoint: a thread running Codira code parks
    /// here while another thread collects. An allocation also collects first
    /// when pacing asked for a collection (see [`GcPolicy`]).
    ///
    /// When the allocation would exceed the heap limit, the collector runs
    /// first (stopping the world, so every thread running Codira code is
    /// parked and its stack scanned conservatively, this thread's included)
    /// and the allocation is retried once. If the collection cannot run
    /// safely -- the current thread is exiting, is itself collecting or
    /// migrating, or some thread's stack cannot be scanned on this platform
    /// -- the allocation fails with [`AllocError::LimitExceeded`] without
    /// collecting. After a collection, the error's `live` is what survived
    /// it.
    pub fn try_alloc(&self, ty: &Type) -> Result<GcPtr, AllocError> {
        assert!(ty.is_concrete());

        let header = self.alloc_payload(ty, ty.value_layout())?;
        let handle = handle_of(header);
        self.core.observer.event(Event::Allocation(handle));
        Ok(handle)
    }

    /// Allocates an array of type `ty` with `n` elements, or returns why the
    /// heap could not provide the memory. See [`MarkSweep::try_alloc`].
    pub fn try_alloc_array(&self, ty: &Type, n: usize) -> Result<ArrayHandle, AllocError> {
        let element = unsafe { ty.data_ptr().as_ref() }
            .array_element()
            .expect("array type doesnt have an element type");
        let layout = array_payload_layout(element, n).ok_or(AllocError::TooLarge)?;
        let header = self.alloc_payload(ty, layout)?;
        unsafe { init_array_header(header.as_ref().data, n) };
        self.core
            .observer
            .event(Event::Allocation(handle_of(header)));
        Ok(ArrayHandle { obj: header })
    }

    /// Makes room in the array `handle` for at least `min_capacity`
    /// elements, or returns why the heap could not provide the memory.
    ///
    /// The capacity at least doubles (and is at least 4), so pushing `n`
    /// elements one at a time copies O(n) elements in total. The array keeps
    /// its handle; its elements move to a new buffer (see
    /// `HeapInner::grow_array`). Like an allocation this is a safepoint, a
    /// paced collection may run first, and at the heap limit it collects
    /// once and retries, the array being reachable from the caller's stack.
    ///
    /// # Safety
    ///
    /// `handle` must be a live array of this heap that no other thread
    /// accesses during the call.
    pub unsafe fn try_grow_array(
        &self,
        handle: GcPtr,
        min_capacity: usize,
    ) -> Result<(), AllocError> {
        let header = header_of(handle);
        let capacity = (*header.as_ref().data.cast::<ArrayHeader>()).capacity;
        if min_capacity <= capacity {
            return Ok(());
        }
        self.check_fault()?;
        let new_capacity = min_capacity.max(capacity.saturating_mul(2)).max(4);
        let grow = || unsafe { self.heap.inner.write().grow_array(header, new_capacity) };
        let grow_or_collect = || match grow() {
            Err(err @ AllocError::LimitExceeded { .. }) if safepoint::is_running() => self
                .core
                .collect_stopped_then(Trigger::HeapLimit, |_| false, grow)
                .map_err(|CollectRefused| err)
                .and_then(|(_, result)| result)
                .map_err(|err| self.core.refresh_live(err)),
            result => result,
        };
        if safepoint::is_running() {
            safepoint::poll();
            if frames::stress_due() {
                // Stress mode: allocations collect.
                self.stress_collect();
            }
            if self.heap.collection_due() {
                self.core.collect_for_pacing();
            }
            grow_or_collect()
        } else if safepoint::holds_stop() {
            grow()
        } else {
            safepoint::with_allocation_section(grow_or_collect)
        }
    }

    /// Moves the out-of-line elements of the array `from` to the empty
    /// array `to` without copying them, leaving `from` empty (see
    /// `HeapInner::take_array_payload`; a buffer with much room to spare is
    /// shrunk, keeping room for `room` more elements). Returns `false`,
    /// changing nothing,
    /// when `from` keeps its elements inline (a small array that never
    /// grew), which the caller then copies. Not a safepoint: nothing is
    /// allocated.
    ///
    /// # Safety
    ///
    /// Both must be live arrays of this heap with the same element type,
    /// which holds no references; `to` must be freshly allocated with
    /// length and capacity 0; no other thread may access either during the
    /// call.
    pub unsafe fn try_take_array_payload(&self, from: GcPtr, to: GcPtr, room: usize) -> bool {
        let (from, to) = (header_of(from), header_of(to));
        self.heap.inner.write().take_array_payload(from, to, room)
    }

    /// Allocates an object with a payload of `layout`, collecting first if
    /// pacing asked for it, and once more if the heap limit is hit, when
    /// that is safe.
    #[inline]
    fn alloc_payload(
        &self,
        ty: &Type,
        layout: Layout,
    ) -> Result<NonNull<ObjectHeader>, AllocError> {
        self.check_fault()?;
        if safepoint::is_running() {
            safepoint::poll();
            if frames::stress_due() {
                // Stress mode: allocations collect.
                self.stress_collect();
            }
            if self.heap.collection_due() {
                self.core.collect_for_pacing();
            }
            self.alloc_or_collect(ty, layout)
        } else if safepoint::holds_stop() {
            // Every other thread is parked, and this one must not start a
            // collection in the middle of its own stop.
            self.heap.alloc(ty, layout)
        } else {
            // Not running Codira code: allocate in a brief running section,
            // so no collection can sweep the cell while it is initialized.
            //
            // A host allocation never starts a paced collection. A host
            // thread is scanned only while it is inside such a section, so a
            // collection started here could free an object another host
            // thread holds unrooted between two of its allocations, which
            // a host may do as long as it never collects itself. Pacing
            // stays due and the next allocation by Codira code collects.
            // The heap limit still collects here, as it always has.
            safepoint::with_allocation_section(|| self.alloc_or_collect(ty, layout))
        }
    }

    fn alloc_or_collect(
        &self,
        ty: &Type,
        layout: Layout,
    ) -> Result<NonNull<ObjectHeader>, AllocError> {
        match self.heap.alloc(ty, layout) {
            Err(err @ AllocError::LimitExceeded { .. }) => {
                // Collecting needs this thread to be able to park; a thread
                // that is exiting cannot.
                if !safepoint::is_running() {
                    return Err(err);
                }
                // Retry while the world is still stopped: otherwise the
                // other threads, resumed first, could use up what the
                // collection freed before this thread gets any of it.
                //
                // The new object is rooted until this thread runs again: on
                // the way out of the stop it is held in frames below the
                // part of the stack a collection would scan, and another
                // thread may collect before this one resumes.
                let (_, result) = self
                    .core
                    .collect_stopped_then(
                        Trigger::HeapLimit,
                        |_| false,
                        || {
                            let result = self.heap.alloc(ty, layout);
                            if let Ok(header) = result {
                                self.heap.add_roots(header, 1);
                            }
                            result
                        },
                    )
                    .map_err(|CollectRefused| err)?;
                match result {
                    Ok(header) => {
                        unsafe { header.as_ref() }
                            .roots
                            .fetch_sub(1, Ordering::AcqRel);
                        Ok(header)
                    }
                    Err(err) => Err(self.core.refresh_live(err)),
                }
            }
            result => result,
        }
    }

    /// Turns relocation on or off (experimental; off unless
    /// `CODIRA_GC_COMPACT=1`). With it on, a collection moves the live
    /// objects out of size-class blocks that are at most a quarter full and
    /// releases those blocks, rewriting every reference to a moved object
    /// stored in the heap. An object a stack refers to (precisely or
    /// conservatively), a rooted object, a pinned object and an object a
    /// Cascade mutator holds locally never moves: stacks and host-held
    /// handles are not rewritten. With Cascade attached, the addresses its
    /// queues keep are rewritten (`CASCADE.md`, section 10).
    pub fn set_compaction(&self, on: bool) {
        self.core.compaction.store(on, Ordering::Relaxed);
    }

    /// Returns whether collections relocate (see
    /// [`MarkSweep::set_compaction`]).
    pub fn compaction(&self) -> bool {
        self.core.compaction.load(Ordering::Relaxed)
    }

    /// Pins `handle` until the matching [`MarkSweep::unpin`]: the object
    /// stays alive and never moves, so foreign code may keep its address
    /// (and the address of its payload). Pins nest. A pin is a root: an
    /// object rooted through [`GcRuntime::root`] is pinned as well.
    pub fn pin(&self, handle: GcPtr) {
        GcRuntime::root(self, handle);
    }

    /// Ends one [`MarkSweep::pin`] of `handle`.
    pub fn unpin(&self, handle: GcPtr) {
        GcRuntime::unroot(self, handle);
    }

    /// Returns what the last collection's relocation did.
    pub fn last_relocation(&self) -> RelocationReport {
        *self.core.last_relocation.lock()
    }

    /// Collects like [`MarkSweep::collect_blocking`], but minor if it may
    /// be: only objects allocated since the previous collection are swept,
    /// and every object that survived one is kept. The collection is full
    /// when no full one ran yet, after a migration, rollback or snapshot
    /// restore, when live bytes doubled since the last full collection, or
    /// with `CODIRA_GC_MINOR=0`.
    pub fn collect_minor_blocking(&self) -> Result<CollectionReport, CollectRefused> {
        self.core.minor_requested.store(true, Ordering::Release);
        let report = self.collect_blocking();
        self.core.minor_requested.store(false, Ordering::Release);
        report
    }

    /// Returns how many minor collections ran (each also counts in
    /// [`GcStats::collections`]).
    pub fn minor_collections(&self) -> u64 {
        self.core.minor_collections.load(Ordering::Relaxed)
    }

    /// Returns how many objects all relocations so far moved, whichever
    /// thread's collection ran them.
    pub fn objects_moved(&self) -> u64 {
        self.core.moved_total.load(Ordering::Relaxed)
    }

    /// The object this heap keeps for `key`, made by `make` the first time
    /// and rooted from then on, so it lives (and, rooted, never moves) as
    /// long as the heap. For shared immutable values, such as the buffer
    /// every empty `String` views. The objects count as allocated memory.
    pub fn permanent(
        &self,
        key: usize,
        make: impl FnOnce() -> Result<GcPtr, AllocError>,
    ) -> Result<GcPtr, AllocError> {
        let find = |list: &[(usize, GcPtr)]| {
            list.iter()
                .find(|&&(k, _)| k == key)
                .map(|&(_, object)| object)
        };
        if let Some(object) = find(&self.core.permanent.read()) {
            return Ok(object);
        }
        // Made outside the lock (an allocation is a safepoint); a thread
        // that loses the race below leaves its object unrooted, for the
        // collector.
        let made = make()?;
        let mut list = self.core.permanent.write();
        if let Some(object) = find(&list) {
            return Ok(object);
        }
        self.heap.add_roots(header_of(made), 1);
        list.push((key, made));
        Ok(made)
    }

    /// Collects right away, without waiting for the mutator window: what
    /// stress mode (`frames::set_stress`) does at a safepoint. Counted as an
    /// explicit collection. With `CODIRA_GC_MINOR=1`, three in four are
    /// minor where they may be (see [`MarkSweep::collect_minor_blocking`]),
    /// so stress mode exercises both kinds; with relocation on all are full,
    /// since minor collections never relocate.
    #[doc(hidden)]
    pub fn stress_collect(&self) {
        static STRESS_COLLECTIONS: AtomicU64 = AtomicU64::new(0);
        if minor_mode() == MinorMode::Paced
            && !self.compaction()
            && STRESS_COLLECTIONS.fetch_add(1, Ordering::Relaxed) % 4 != 3
        {
            self.core.minor_requested.store(true, Ordering::Release);
        }
        let _refused = self
            .core
            .collect_stopped_then(Trigger::Explicit, |_| false, || ());
        self.core.minor_requested.store(false, Ordering::Release);
    }

    /// Returns true if `address` points into an object the heap holds (its
    /// header, its inline payload, or its out-of-line payload). For tests
    /// and diagnostics: it takes the heap lock and searches every block.
    pub fn holds_object_at(&self, address: usize) -> bool {
        let inner = self.heap.inner.read();
        !inner.objects_referenced_by(&mut [address]).is_empty()
    }

    /// Collects all memory that is no longer referenced by rooted objects
    /// or from the stack of a thread running Codira code, and returns what
    /// was reclaimed once the collection is done.
    ///
    /// Safe to call from any thread at any time: the collection stops the
    /// world first. Before that it waits until Codira code has run for the
    /// [`GcPolicy`]'s mutator window since the previous collection (if some
    /// other thread is inside Codira code), so calling this in a loop cannot
    /// starve the threads running Codira code; the wait happens parked, so
    /// it never holds up another thread's collection. A call is folded into
    /// a collection that another thread starts after the call began
    /// ([`CollectionReport::coalesced`]). The stop itself waits for every
    /// thread running Codira code to reach a safepoint, so it can take as
    /// long as the longest stretch of Codira code that neither allocates nor
    /// blocks.
    ///
    /// Fails with [`CollectRefused`] when some thread inside Codira code is
    /// parked on a platform whose stacks cannot be scanned, so collecting
    /// could free objects only it refers to.
    pub fn collect_blocking(&self) -> Result<CollectionReport, CollectRefused> {
        let started_at_call = self.core.started.load(Ordering::SeqCst);
        self.core.wait_for_window(started_at_call, |wait| {
            safepoint::blocking(|| std::thread::sleep(wait));
            true
        });
        self.core
            .collect_external(Trigger::Explicit, started_at_call)
    }
}

impl<O> MarkSweep<O>
where
    O: Observer<Event = Event> + 'static,
{
    /// Asks for a collection without waiting for it. Returns `true` if this
    /// call queued a request, `false` if one was already pending (the
    /// requests are coalesced into one collection).
    ///
    /// The collection runs on a thread of the collector's own (started by
    /// the first request), as soon as Codira code has run for the
    /// [`GcPolicy`]'s mutator window since the previous collection; a
    /// collection of any kind that starts after the request satisfies it.
    /// [`GcStats::collections`] counts the requests served.
    pub fn request_collection(&self) -> bool {
        let queued = {
            let mut state = self.requests.state.lock();
            if state.shutdown {
                return false;
            }
            let queued = !state.pending;
            if queued {
                state.pending = true;
                state.started_at_request = self.core.started.load(Ordering::SeqCst);
            }
            queued
        };
        self.requests.wake.notify_all();
        if queued {
            self.ensure_request_thread();
        }
        queued
    }

    fn ensure_request_thread(&self) {
        let mut thread = self.request_thread.lock();
        if thread.is_some() {
            return;
        }
        let core = Arc::downgrade(&self.core);
        let requests = self.requests.clone();
        match std::thread::Builder::new()
            .name("codira-gc-requests".to_string())
            .spawn(move || serve_requests(&core, &requests))
        {
            Ok(handle) => *thread = Some(handle),
            Err(_spawn_error) => {
                // No thread to serve it: let the next allocation by Codira
                // code collect instead, as pacing would.
                self.heap.due.store(true, Ordering::Relaxed);
                self.requests.state.lock().pending = false;
            }
        }
    }
}

/// The loop of [`MarkSweep::request_collection`]'s thread.
fn serve_requests<O: Observer<Event = Event>>(core: &Weak<Core<O>>, requests: &Requests) {
    loop {
        let started_at_request = {
            let mut state = requests.state.lock();
            while !state.pending && !state.shutdown {
                requests.wake.wait(&mut state);
            }
            if state.shutdown {
                return;
            }
            state.started_at_request
        };
        let Some(core) = core.upgrade() else {
            return;
        };
        let waited = core.wait_for_window(started_at_request, |wait| {
            let mut state = requests.state.lock();
            if !state.shutdown {
                requests.wake.wait_for(&mut state, wait);
            }
            !state.shutdown
        });
        if !waited {
            return;
        }
        // Requests made from here on wait for the next collection.
        requests.state.lock().pending = false;
        // A refusal (an unscannable thread) leaves nothing to do but wait
        // for the next request.
        let _refused = core.collect_external(Trigger::Requested, started_at_request);
    }
}

impl<O> Drop for MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    fn drop(&mut self) {
        self.requests.state.lock().shutdown = true;
        self.requests.wake.notify_all();
        if let Some(thread) = self.request_thread.get_mut().take() {
            // The thread may be stopping the world; park while waiting for
            // it, in case this thread runs Codira code.
            safepoint::blocking(|| {
                let _ = thread.join();
            });
        }
    }
}

impl<O> Core<O>
where
    O: Observer<Event = Event>,
{
    /// Runs the collection pacing asked for, unless another thread ran one
    /// since.
    #[cold]
    #[inline(never)]
    fn collect_for_pacing(&self) {
        let outcome =
            self.collect_stopped_then(Trigger::Pacing, |core| !core.heap.collection_due(), || ());
        if outcome.is_err() {
            // Collecting is not possible right now; do not retry on every
            // allocation (the next slow path asks again).
            self.heap.due.store(false, Ordering::Relaxed);
        }
    }

    /// Waits until Codira code has had its mutator window since the
    /// previous collection, no other thread is inside Codira code, or a
    /// collection started after [`Core::started`] was `started_at_request`
    /// (which satisfies the request). `sleep` waits (parked) for up to the
    /// given time and returns false to give up; then this returns false too.
    fn wait_for_window(
        &self,
        started_at_request: u64,
        mut sleep: impl FnMut(Duration) -> bool,
    ) -> bool {
        /// Waits are cut into slices of at most this, to notice a collection
        /// that satisfies the request.
        const SLICE: Duration = Duration::from_millis(1);
        loop {
            if self.started.load(Ordering::SeqCst) > started_at_request {
                return true;
            }
            let remaining = {
                let accounting = self.accounting.lock();
                let Some(last_end) = accounting.last_end else {
                    return true;
                };
                let window = self.policy.lock().mutator_window(accounting.last_pause);
                (last_end + window).checked_duration_since(Instant::now())
            };
            match remaining {
                Some(wait) if !wait.is_zero() && safepoint::other_threads_in_codira() => {
                    if !sleep(wait.min(SLICE)) {
                        return false;
                    }
                }
                _ => return true,
            }
        }
    }

    /// Collects for a request from outside made when [`Core::started`] was
    /// `started_at_request`, unless a collection started since.
    fn collect_external(
        &self,
        trigger: Trigger,
        started_at_request: u64,
    ) -> Result<CollectionReport, CollectRefused> {
        let (report, ()) = self.collect_stopped_then(
            trigger,
            |core| core.started.load(Ordering::SeqCst) > started_at_request,
            || (),
        )?;
        Ok(report.unwrap_or_else(|| CollectionReport {
            coalesced: true,
            ..self.accounting.lock().last_report
        }))
    }

    /// Fills in the live bytes of a [`AllocError::LimitExceeded`] after the
    /// collection that preceded it.
    fn refresh_live(&self, err: AllocError) -> AllocError {
        match err {
            AllocError::LimitExceeded {
                limit,
                committed,
                requested,
                ..
            } => AllocError::LimitExceeded {
                limit,
                committed,
                requested,
                live: self.heap.allocated_bytes(),
            },
            other => other,
        }
    }

    /// Stops the world and, unless `skip` says a collection is no longer
    /// needed, collects; then runs `then` before resuming the other
    /// threads. Returns what the collection did (`None` if skipped) and
    /// what `then` returned.
    fn collect_stopped_then<R>(
        &self,
        trigger: Trigger,
        skip: impl FnOnce(&Self) -> bool,
        then: impl FnOnce() -> R,
    ) -> Result<(Option<CollectionReport>, R), CollectRefused> {
        safepoint::stop_the_world(|world| {
            if skip(self) {
                return Ok((None, then()));
            }
            if world.has_unscannable_threads() {
                return Err(CollectRefused);
            }
            self.started.fetch_add(1, Ordering::SeqCst);
            let roots = world.stack_roots();
            let mut words = roots.conservative;
            words.extend(roots.precise);
            let minor = self.minor_due(trigger);
            let swept = if words.is_empty() {
                self.collect_impl(None, minor)
            } else {
                self.collect_impl(Some(&mut words), minor)
            };
            let value = then();
            let end = Instant::now();
            let report = CollectionReport {
                reclaimed_objects: swept.objects,
                reclaimed_bytes: swept.bytes,
                pause: end.saturating_duration_since(world.requested_at),
                coalesced: false,
            };
            let mut accounting = self.accounting.lock();
            accounting.counts.count(trigger);
            accounting.counts.minor += u64::from(minor);
            accounting.bytes_reclaimed += swept.bytes as u64;
            accounting.objects_reclaimed += swept.objects as u64;
            accounting.time_to_safepoint += world
                .stopped_at
                .saturating_duration_since(world.requested_at);
            accounting.pauses.record(report.pause);
            accounting.last_end = Some(end);
            accounting.last_pause = report.pause;
            accounting.last_report = report;
            Ok((Some(report), value))
        })
    }

    /// Whether a collection for `trigger` may be minor (see
    /// [`MarkSweep::minor_collections`]): a paced one with
    /// `CODIRA_GC_MINOR=1`, or an explicit one asked for as minor unless
    /// `CODIRA_GC_MINOR=0`; and then only after a full one established which
    /// objects are old, while the live bytes have not doubled since that
    /// full collection.
    fn minor_due(&self, trigger: Trigger) -> bool {
        let mode = minor_mode();
        let requested =
            trigger == Trigger::Explicit && self.minor_requested.swap(false, Ordering::AcqRel);
        let wanted = (trigger == Trigger::Pacing && mode == MinorMode::Paced)
            || (requested && mode != MinorMode::Never);
        if !wanted || self.force_full.load(Ordering::Acquire) {
            return false;
        }
        let live = self.heap.inner.read().live_after_sweep() as u64;
        live < 2 * self.live_after_full.load(Ordering::Relaxed).max(1)
    }

    fn collect_impl(&self, stack_words: Option<&mut Vec<usize>>, minor: bool) -> SweepOutcome {
        self.observer.event(Event::Start);
        let start = std::time::Instant::now();

        let mut inner = self.heap.inner.write();

        // In debug builds, validate every traced reference before following it.
        #[cfg(debug_assertions)]
        let known: FxHashSet<usize> = {
            let mut known = FxHashSet::default();
            inner.for_each_object(|o| {
                known.insert(o.as_ptr() as usize);
            });
            known
        };

        // Mark all roots. A minor collection keeps old objects without
        // marking them: an old root needs no mark, and if it may hold a
        // reference to a young object it is scanned below with every other
        // old object that may.
        let mut stack: Vec<NonNull<ObjectHeader>> = Vec::new();
        let push_root = |stack: &mut Vec<NonNull<ObjectHeader>>, object: NonNull<ObjectHeader>| {
            let header = object.as_ptr();
            unsafe {
                if minor && (*header).flags & FLAG_OLD != 0 {
                    return;
                }
                if (*header).color == COLOR_WHITE {
                    (*header).color = COLOR_BLACK;
                    stack.push(object);
                }
            }
        };
        // Kept for the minor collections' verification mode.
        let mut all_roots: Vec<NonNull<ObjectHeader>> = Vec::new();
        let verify = minor && minor_verify();
        // Safety: the world is stopped and the heap's lock held.
        unsafe {
            self.heap
                .rooted_objects(&inner, |object| push_root(&mut stack, object));
        }

        // With Cascade attached, the objects its API mutators hold are
        // pinned like stack-referenced ones, and every other address it
        // keeps is rewritten through the forwarding table after evacuation
        // (`CASCADE.md`, section 8).
        let compaction = self.compaction.load(Ordering::Relaxed);
        // Objects that must not move: rooted (and so pinned) ones, whose
        // headers say so, and those a stack refers to, kept here (sorted)
        // so that relocation can look them up without building a set.
        let mut stack_objects: Vec<usize> = Vec::new();

        // Objects the scanned stack may refer to are roots too
        if let Some(words) = stack_words {
            let referenced = inner.objects_referenced_by(words);
            if compaction {
                // Sorted and without duplicates already.
                stack_objects = referenced.iter().map(|o| o.as_ptr() as usize).collect();
            }
            for object in referenced {
                if verify {
                    all_roots.push(object);
                }
                push_root(&mut stack, object);
            }
        }

        // Objects Cascade mutators hold locally are roots too, and never move
        if let Some(cascade) = self.cascade.get() {
            if compaction {
                // Safety: the world is stopped.
                unsafe { cascade.pinned(&mut stack_objects) };
                stack_objects.sort_unstable();
                stack_objects.dedup();
            }
            // Safety: the world is stopped.
            unsafe {
                cascade.trace_roots(|object| {
                    if verify {
                        all_roots.push(object);
                    }
                    push_root(&mut stack, object);
                });
            }
        }

        // The remembered set of a minor collection: every old object that
        // may hold a reference, scanned for references to young objects. An
        // old object whose type holds no reference cannot refer to a young
        // one (a type does not change outside a migration, after which the
        // next collection is full). The last sweep recorded them.
        if minor {
            // Safety: the world is stopped and the lock held.
            unsafe {
                inner.for_each_old_referrer(|object| {
                    if verify {
                        all_roots.push(object);
                    }
                    // Traced like a root, on the markers' threads when the
                    // heap is large (big arrays split into ranges), without
                    // marking it: old children are skipped, young ones
                    // marked.
                    stack.push(object);
                });
            }
        }

        // Trace everything reachable from the roots: on several threads when
        // the heap is large (see `parallel_mark`), the result is the same.
        let markers = if inner.allocated_bytes() >= PARALLEL_MIN_LIVE_BYTES {
            marker_threads()
        } else {
            1
        };
        if markers > 1 {
            #[cfg(debug_assertions)]
            let check = |child: usize| assert!(known.contains(&child), "found invalid reference");
            #[cfg(not(debug_assertions))]
            let check = |_: usize| {};
            // Safety: the world is stopped, the lock held, and every object
            // on `stack` is an allocated object already colored black.
            unsafe { mark_parallel(std::mem::take(&mut stack), markers, minor, &check) };
        }
        while let Some(object) = stack.pop() {
            unsafe {
                for_each_reference(object.as_ref(), |child| {
                    #[cfg(debug_assertions)]
                    assert!(
                        known.contains(&(child.as_ptr() as usize)),
                        "found invalid reference"
                    );
                    let child_header = child.as_ptr();
                    if minor && (*child_header).flags & FLAG_OLD != 0 {
                        return;
                    }
                    if (*child_header).color == COLOR_WHITE {
                        (*child_header).color = COLOR_BLACK;
                        // Nothing to trace in an object without references.
                        if may_hold_references(child.as_ref()) {
                            stack.push(child);
                        }
                    }
                });
            }
        }

        if verify {
            // Safety: the world is stopped and the lock held.
            unsafe { verify_minor_marks(&inner, &all_roots) };
        }

        let swept = inner.sweep(minor, |handle| {
            self.observer.event(Event::Deallocation(handle))
        });
        if minor {
            self.minor_collections.fetch_add(1, Ordering::Relaxed);
        } else {
            self.live_after_full
                .store(inner.live_after_sweep() as u64, Ordering::Relaxed);
            self.force_full.store(false, Ordering::Release);
        }
        if let Some(cascade) = self.cascade.get() {
            // Safety: the world is stopped and `inner` is this heap's state.
            unsafe { cascade.resync(&inner) };
        }

        let mut moved = 0;
        // Relocation runs only in full collections: a minor one does not
        // know which old objects are still reachable.
        if compaction && !minor {
            // Safety: the world is stopped and the heap was just swept.
            let forwarded = unsafe { inner.evacuate(&stack_objects, EVACUATE_LIVE_PERCENT) };
            moved = forwarded.len();
            if moved > 0 {
                inner.for_each_object(|object| unsafe {
                    for_each_reference_slot(object.as_ref(), |slot| {
                        if let Some(&new) = forwarded.get(&(*slot as usize)) {
                            *slot = new as *mut ObjectHeader;
                        }
                    });
                });
                if let Some(cascade) = self.cascade.get() {
                    // Safety: the world is stopped, the lock held, and
                    // `forwarded` is the relocation that just ran.
                    unsafe { cascade.forward(&forwarded) };
                }
            }
        }

        let committed = inner.committed();
        drop(inner);
        self.moved_total.fetch_add(moved as u64, Ordering::Relaxed);
        *self.last_relocation.lock() = RelocationReport {
            pause: start.elapsed(),
            moved,
            pinned: stack_objects.len(),
            committed,
        };

        self.observer.event(Event::End);

        swept
    }
}

impl<O> MarkSweep<O>
where
    O: Observer<Event = Event> + 'static,
{
    /// Creates a Cascade [`Mutator`] for the current thread; `None` if
    /// Cascade is not enabled. The thread counts as running Codira code
    /// while the mutator lives.
    pub fn cascade_mutator(self: &Arc<Self>) -> Option<Mutator> {
        let cascade = self.core.cascade.get()?.clone();
        Some(Mutator::new(cascade, self.clone()))
    }
}

impl<O> CascadeHost for MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    fn cascade_alloc(&self, ty: &Type) -> Result<GcPtr, AllocError> {
        self.try_alloc(ty)
    }

    fn cascade_alloc_array(&self, ty: &Type, n: usize) -> Result<GcPtr, AllocError> {
        self.try_alloc_array(ty, n).map(|array| array.as_raw())
    }

    fn cascade_collect(&self) -> bool {
        self.collect_blocking().is_ok()
    }
}

/// When collections may be minor, from `CODIRA_GC_MINOR`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MinorMode {
    /// `1`: paced collections (and three in four stress collections) are
    /// minor where they may be.
    Paced,
    /// Unset (the default): only [`MarkSweep::collect_minor_blocking`]. On
    /// the benchmarks measured, minor collections without a write barrier
    /// cost more than they save (`README.md`, "Minor collections").
    Requested,
    /// `0`: never.
    Never,
}

fn minor_mode() -> MinorMode {
    static MODE: std::sync::OnceLock<MinorMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("CODIRA_GC_MINOR").as_deref() {
        Ok("1") => MinorMode::Paced,
        Ok("0") => MinorMode::Never,
        _ => MinorMode::Requested,
    })
}

/// Whether minor collections check their marks against a full marking
/// (`CODIRA_GC_MINOR_VERIFY=1`; for tests and stress runs).
fn minor_verify() -> bool {
    static VERIFY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VERIFY.get_or_init(|| std::env::var("CODIRA_GC_MINOR_VERIFY").as_deref() == Ok("1"))
}

/// The verification of a minor collection, before it sweeps: marks from
/// the same roots everything a full collection would reach (in a set of
/// its own, without touching colors), and panics if a young object among
/// them is not marked: the minor collection would free it while reachable.
/// `roots` are the collection's roots and the old objects it scanned.
///
/// # Safety
///
/// The world must be stopped and `inner` locked.
unsafe fn verify_minor_marks(inner: &HeapInner, roots: &[NonNull<ObjectHeader>]) {
    let mut rooted: Vec<NonNull<ObjectHeader>> = roots.to_vec();
    // Host roots are found through the registry, which the collection read
    // already; every rooted object is reached from the full set below.
    inner.for_each_object(|object| {
        if object.as_ref().roots.load(Ordering::Acquire) > 0 {
            rooted.push(object);
        }
    });
    let mut seen: FxHashSet<usize> = FxHashSet::default();
    let mut stack = rooted;
    while let Some(object) = stack.pop() {
        if !seen.insert(object.as_ptr() as usize) {
            continue;
        }
        let header = object.as_ref();
        assert!(
            header.flags & FLAG_OLD != 0 || header.color == COLOR_BLACK,
            "minor collection: a reachable young object {:p} is not marked",
            object.as_ptr()
        );
        for_each_reference(header, |child| stack.push(child));
    }
}

/// How many threads mark a large heap: the machine's parallelism, at most
/// 8; `CODIRA_GC_MARKERS` overrides it (1 marks on the collecting thread
/// alone).
fn marker_threads() -> usize {
    static MARKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MARKERS.get_or_init(|| {
        std::env::var("CODIRA_GC_MARKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(8)))
            .max(1)
    })
}

/// [`MarkSweep::collect_blocking`] refused to collect: a thread inside
/// Codira code cannot have its stack scanned on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a thread running Codira code cannot have its stack scanned on this platform")]
pub struct CollectRefused;

/// Helper object to work with [`GcPtr`] that represents an array.
///
/// Arrays are stored in memory with a header which holds the length and
/// capacity. The memory layout of an array looks like this in memory:
///
/// ```text
/// object.data ───►┌──────────────┐
///                 │ ArrayHeader  │
///                 └─┬────────────┘
///                   │ padding to align elements
///                 ┌─┴────────────┐
///                 │ element #1   │
///                 └──────────────┘
///                  :
///                 ┌──────────────┐
///                 │ element #n   │
///                 └──────────────┘
/// ```
pub struct ArrayHandle {
    /// Pointer to the object header.
    obj: NonNull<ObjectHeader>,
}

impl ArrayHandle {
    /// Returns a reference to the header
    pub fn header(&self) -> &ArrayHeader {
        // Safety: the handle refers to an allocated array object.
        unsafe { &*self.obj.as_ref().data.cast::<ArrayHeader>() }
    }

    /// Sets the length of the array.
    ///
    /// # Safety
    ///
    /// This function is unsafe because the array elements might be left
    /// uninitialized.
    pub unsafe fn set_length(&mut self, length: usize) {
        let header = &mut *self.obj.as_ref().data.cast::<ArrayHeader>();
        debug_assert!(header.capacity >= length);
        header.length = length;
    }

    /// Returns the layout of an element stored in the array.
    ///
    /// Note that this may be different from the layout of the
    /// [`Self::element_type`]. If the element type is a garbage collected
    /// type, the array stores references instead of raw elements.
    pub fn element_layout(&self) -> Layout {
        self.element_type().reference_layout()
    }

    /// Returns the stride in bytes between elements.
    ///
    /// The stride is determined by the size of [`Self::element_layout`] padded
    /// to alignment of layout.
    pub fn element_stride(&self) -> usize {
        self.element_layout().pad_to_align().size()
    }

    /// Returns a pointer to the data.
    pub fn data(&self) -> NonNull<u8> {
        unsafe {
            let header = self.obj.as_ref();
            let element = header
                .type_data()
                .array_element()
                .expect("unable to determine element_type, type is not an array");
            NonNull::new_unchecked(header.data.add(array_data_offset(element)))
        }
    }
}

impl GcArray for ArrayHandle {
    type Iterator = ArrayHandleIter;

    fn as_raw(&self) -> GcPtr {
        handle_of(self.obj)
    }

    fn element_type(&self) -> Type {
        let array_ty = unsafe { self.obj.as_ref().type_view() };
        array_ty
            .as_array()
            .expect("unable to determine element_type, type is not an array")
            .element_type()
    }

    fn length(&self) -> usize {
        self.header().length
    }

    fn capacity(&self) -> usize {
        self.header().capacity
    }

    fn elements(&self) -> Self::Iterator {
        ArrayHandleIter {
            remaining: self.length(),
            next: self.data(),
            stride: self.element_stride(),
        }
    }
}

/// An iterator implementation.
///
/// TODO: Note that this iterator is highly non-thread safe. Any operation that
/// modifies the original array could cause undefined behavior.
pub struct ArrayHandleIter {
    /// Pointer to the next element
    next: NonNull<u8>,

    /// The number of remaning elements in the iterator.
    remaining: usize,

    /// The number of bytes to skip to get to the next element
    stride: usize,
}

impl Iterator for ArrayHandleIter {
    type Item = NonNull<u8>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining > 0 {
            let element = self.next;
            self.remaining -= 1;
            self.next = unsafe { NonNull::new_unchecked(self.next.as_ptr().add(self.stride)) };
            Some(element)
        } else {
            None
        }
    }
}

/// Returns the payload layout of an array of type `array_ty` with `length`
/// elements.
fn array_layout(array_ty: &Type, length: usize) -> Layout {
    let element = unsafe { array_ty.data_ptr().as_ref() }
        .array_element()
        .expect("array type doesnt have an element type");
    array_payload_layout(element, length).expect("unable to create memory layout for array")
}

/// Writes the length and capacity of a freshly allocated array payload.
unsafe fn init_array_header(payload: *mut u8, length: usize) {
    let header = &mut *payload.cast::<ArrayHeader>();
    header.length = length;
    header.capacity = length;
}

impl<O> GcRuntime for MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    type Array = ArrayHandle;

    fn alloc(&self, ty: &Type) -> GcPtr {
        self.try_alloc(ty)
            .unwrap_or_else(|err| panic!("GC allocation of `{}` failed: {err}", ty.name()))
    }

    fn alloc_array(&self, ty: &Type, n: usize) -> Self::Array {
        self.try_alloc_array(ty, n)
            .unwrap_or_else(|err| panic!("GC allocation of `{}` failed: {err}", ty.name()))
    }

    fn ptr_type(&self, handle: GcPtr) -> Type {
        let _lock = self.heap.inner.read();
        unsafe { header_of(handle).as_ref().type_view().clone() }
    }

    fn array(&self, handle: GcPtr) -> Option<Self::Array> {
        let _lock = self.heap.inner.read();
        let obj = header_of(handle);
        if unsafe { obj.as_ref().type_data() }.is_array() {
            Some(ArrayHandle { obj })
        } else {
            None
        }
    }

    fn root(&self, handle: GcPtr) {
        self.heap.add_roots(header_of(handle), 1);
    }

    fn unroot(&self, handle: GcPtr) {
        unsafe { header_of(handle).as_ref() }
            .roots
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn stats(&self) -> Stats {
        Stats {
            allocated_memory: self.heap.allocated_bytes(),
        }
    }
}

/// State shared by the migration helpers of [`MarkSweep::map_memory`].
struct MigrationContext<'a> {
    inner: &'a mut HeapInner,
    conversions: &'a HashMap<Type, mapping::StructMapping>,
    /// Payload migrations in flight, keyed by header address, with the type
    /// the object gets once the migration completes.
    migrations: FxHashMap<usize, (PayloadMigration, Type)>,
    /// Objects allocated while migrating, reported to the observer afterwards.
    new_objects: Vec<GcPtr>,
}

impl MigrationContext<'_> {
    /// Allocates a new object during migration.
    fn alloc(&mut self, ty: &Type, layout: Layout) -> NonNull<ObjectHeader> {
        let header = self
            .inner
            .alloc_locked(ty, layout)
            .unwrap_or_else(|err: AllocError| panic!("allocation during migration failed: {err}"));
        self.new_objects.push(handle_of(header));
        header
    }

    /// Returns the payload of `header` as it was before migration started.
    fn old_payload(&self, header: NonNull<ObjectHeader>) -> NonNull<u8> {
        match self.migrations.get(&(header.as_ptr() as usize)) {
            Some((migration, _)) => migration.src,
            None => unsafe { NonNull::new_unchecked(header.as_ref().data) },
        }
    }

    /// Starts migrating `header` to `new_ty` with a payload of `layout`.
    /// Returns `(old payload, new payload)`.
    fn begin(
        &mut self,
        header: NonNull<ObjectHeader>,
        layout: Layout,
        new_ty: &Type,
    ) -> (NonNull<u8>, NonNull<u8>) {
        let migration = unsafe { self.inner.begin_payload_migration(header, layout) }
            .unwrap_or_else(|err| panic!("migrating an object failed: {err}"));
        let pair = (migration.src, migration.dest);
        self.migrations
            .insert(header.as_ptr() as usize, (migration, new_ty.clone()));
        pair
    }

    /// Migrates an array object to `new_ty`, mapping every element with
    /// `element_action`. Arrays that are already being migrated are left
    /// alone.
    fn migrate_array(
        &mut self,
        header: NonNull<ObjectHeader>,
        element_action: &Action,
        new_ty: &Type,
    ) {
        if self.migrations.contains_key(&(header.as_ptr() as usize)) {
            return;
        }
        let old_ty = unsafe { header.as_ref().type_view().clone() };
        let old_element = unsafe { old_ty.data_ptr().as_ref() }
            .array_element()
            .expect("migrating an array that is not an array");
        let length = unsafe { (*header.as_ref().data.cast::<ArrayHeader>()).length };

        let (src, dest) = self.begin(header, array_layout(new_ty, length), new_ty);
        unsafe { init_array_header(dest.as_ptr(), length) };

        let new_element_ty = new_ty.as_array().expect("Must be an array.").element_type();
        let new_element = unsafe { new_ty.data_ptr().as_ref() }
            .array_element()
            .expect("Must be an array.");
        let src_stride = old_element.reference_layout().pad_to_align().size();
        let dest_stride = new_element.reference_layout().pad_to_align().size();
        let src_elements = unsafe { src.as_ptr().add(array_data_offset(old_element)) };
        let dest_elements = unsafe { dest.as_ptr().add(array_data_offset(new_element)) };
        for index in 0..length {
            unsafe {
                self.map_type(
                    NonNull::new_unchecked(src_elements.add(index * src_stride)),
                    NonNull::new_unchecked(dest_elements.add(index * dest_stride)),
                    element_action,
                    &new_element_ty,
                );
            }
        }
    }

    fn map_struct(&mut self, mapping: &[FieldMapping], src: NonNull<u8>, dest: NonNull<u8>) {
        for FieldMapping {
            new_ty,
            new_offset,
            action,
        } in mapping.iter()
        {
            let field_dest = unsafe { NonNull::new_unchecked(dest.as_ptr().add(*new_offset)) };
            self.map_type(src, field_dest, action, new_ty);
        }
    }

    fn conversion(&self, old_ty: &Type) -> &'_ mapping::StructMapping {
        self.conversions.get(old_ty).unwrap_or_else(|| {
            panic!("If the struct changed, there must also be a conversion for type: {old_ty:#?}.")
        })
    }

    fn map_type(&mut self, src: NonNull<u8>, dest: NonNull<u8>, action: &Action, new_ty: &Type) {
        unsafe fn field(ptr: NonNull<u8>, offset: usize) -> NonNull<u8> {
            NonNull::new_unchecked(ptr.as_ptr().add(offset))
        }
        unsafe fn write_handle(dest: NonNull<u8>, header: NonNull<ObjectHeader>) {
            *dest.cast::<GcPtr>().as_ptr() = handle_of(header);
        }
        unsafe fn read_header(src: NonNull<u8>) -> Option<NonNull<ObjectHeader>> {
            NonNull::new(*src.cast::<*mut ObjectHeader>().as_ptr())
        }

        match action {
            Action::ArrayAlloc => {
                let header = self.alloc(new_ty, array_layout(new_ty, 0));
                unsafe {
                    init_array_header(header.as_ref().data, 0);
                    write_handle(dest, header);
                }
            }
            Action::ArrayFromValue {
                element_action,
                old_offset,
            } => {
                let header = self.alloc(new_ty, array_layout(new_ty, 1));
                let element_ty = new_ty.as_array().expect("Must be an array.").element_type();
                let element = unsafe { element_ty.data_ptr().as_ref() };
                unsafe {
                    let payload = header.as_ref().data;
                    init_array_header(payload, 1);
                    let data = NonNull::new_unchecked(payload.add(array_data_offset(element)));
                    self.map_type(field(src, *old_offset), data, element_action, &element_ty);
                    write_handle(dest, header);
                }
            }
            Action::ArrayMap {
                element_action,
                old_offset,
            } => unsafe {
                let src_ptr = field(src, *old_offset);
                if let Some(array) = read_header(src_ptr) {
                    self.migrate_array(array, element_action, new_ty);
                }
                std::ptr::copy_nonoverlapping(
                    src_ptr.as_ptr(),
                    dest.as_ptr(),
                    std::mem::size_of::<GcPtr>(),
                );
            },
            Action::Cast { old_offset, old_ty } => {
                // A failed cast leaves the zero-initialized value in place.
                let _ = cast::try_cast_from_to(
                    old_ty.clone(),
                    new_ty.clone(),
                    unsafe { field(src, *old_offset) },
                    dest,
                );
            }
            Action::Copy { old_offset, size } => unsafe {
                std::ptr::copy_nonoverlapping(
                    field(src, *old_offset).as_ptr(),
                    dest.as_ptr(),
                    *size,
                );
            },
            Action::ElementFromArray {
                element_action,
                old_offset,
            } => unsafe {
                if let Some(array) = read_header(field(src, *old_offset)) {
                    let payload = self.old_payload(array);
                    if (*payload.as_ptr().cast::<ArrayHeader>()).length > 0 {
                        let old_element_ty = array.as_ref().type_view();
                        let old_element = old_element_ty
                            .data_ptr()
                            .as_ref()
                            .array_element()
                            .expect("Must be an array.");
                        let data = NonNull::new_unchecked(
                            payload.as_ptr().add(array_data_offset(old_element)),
                        );
                        self.map_type(data, dest, element_action, new_ty);
                    }
                }
            },
            Action::StructAlloc => {
                let header = self.alloc(new_ty, new_ty.value_layout());
                unsafe { write_handle(dest, header) };
            }
            Action::StructMapFromGc { old_ty, old_offset } => unsafe {
                if let Some(object) = read_header(field(src, *old_offset)) {
                    let payload = self.old_payload(object);
                    let mapping =
                        &self.conversion(old_ty).field_mapping as *const Vec<FieldMapping>;
                    self.map_struct(&*mapping, payload, dest);
                }
            },
            Action::StructMapFromValue { old_ty, old_offset } => {
                let header = self.alloc(new_ty, new_ty.value_layout());
                let mapping = &self.conversion(old_ty).field_mapping as *const Vec<FieldMapping>;
                unsafe {
                    let payload = NonNull::new_unchecked(header.as_ref().data);
                    self.map_struct(&*mapping, field(src, *old_offset), payload);
                    write_handle(dest, header);
                }
            }
            Action::StructMapInPlace { old_ty, old_offset } => {
                let mapping = &self.conversion(old_ty).field_mapping as *const Vec<FieldMapping>;
                unsafe { self.map_struct(&*mapping, field(src, *old_offset), dest) };
            }
            Action::ZeroInitialize => {
                // The destination is already zero-initialized.
            }
        }
    }
}

impl<O> MemoryMapper for MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    #[allow(clippy::mutable_key_type)]
    fn map_memory(&self, mapping: Mapping) -> Vec<GcPtr> {
        // Rewriting objects in place while another thread runs Codira code
        // would race with it; stop the world (a no-op for the thread that
        // already holds the stop, as a reload does).
        safepoint::stop_the_world(|_| self.map_memory_stopped(mapping))
    }
}

impl<O> MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    /// Makes the next hot-reload migrations keep an undo log: the old payload
    /// and type of every object they change, with every such object and
    /// everything its old payload refers to rooted, so that
    /// [`MarkSweep::rollback_update`] can put the heap back. A log still
    /// pending from an earlier update is committed first. Call
    /// [`MarkSweep::disarm_update_undo`] once the migrations of this update
    /// are done.
    pub fn arm_update_undo(&self) {
        self.commit_update();
        self.update_undo.lock().armed = true;
    }

    /// Stops recording; the log, if any, stays for a rollback.
    pub fn disarm_update_undo(&self) {
        self.update_undo.lock().armed = false;
    }

    /// Whether a migration can be rolled back.
    pub fn has_update_undo(&self) -> bool {
        let undo = self.update_undo.lock();
        !undo.payloads.is_empty() || !undo.retypes.is_empty() || !undo.rooted.is_empty()
    }

    /// Discards the undo log: the old payloads are freed and the objects it
    /// kept alive are unrooted.
    pub fn commit_update(&self) {
        let mut undo = std::mem::take(&mut *self.update_undo.lock());
        let mut inner = self.heap.inner.write();
        for (_, _, migration) in undo.payloads.drain(..) {
            inner.finish_payload_migration(migration);
        }
        drop(inner);
        for handle in undo.rooted.drain(..) {
            self.unroot(handle);
        }
    }

    /// Puts every object the logged migrations changed back to its old type
    /// and its old payload, as it was at the swap, frees the new payloads,
    /// and unroots the objects the log kept alive. `forward` is the mapping
    /// of the swap being undone (old types to new): an object allocated since
    /// the swap whose type is unchanged (or an array of one) is given the
    /// old version's type again; one whose type changed layout cannot be
    /// read by the old code, so its presence refuses the rollback with
    /// nothing changed. Objects of unchanged types otherwise keep what the
    /// new code did to them. Returns how many logged objects were restored.
    ///
    /// The caller should collect first, so that only reachable objects
    /// count; an object kept alive through a migrated object's *new*
    /// payload still counts, which can refuse a rollback that would have
    /// been safe.
    ///
    /// # Safety
    ///
    /// The world must be stopped (`safepoint::exclusive`) and no code that
    /// expects the new layouts may run afterwards: the caller puts the old
    /// code back in the same stop.
    // `Type` holds interior-mutable state that is not part of its hash or
    // equality.
    #[allow(clippy::mutable_key_type)]
    pub unsafe fn rollback_update(&self, forward: &Mapping) -> Result<usize, String> {
        self.core.force_full.store(true, Ordering::Release);
        let changed: HashMap<Type, ()> = forward
            .struct_mappings
            .values()
            .map(|m| (m.new_ty.clone(), ()))
            .collect();
        let identical: HashMap<Type, Type> = forward
            .identical
            .iter()
            .map(|(old, new)| (new.clone(), old.clone()))
            .collect();
        let innermost = |ty: &Type| {
            let mut element = ty.clone();
            let mut depth = 0;
            while let Some(array) = element.as_array() {
                element = array.element_type();
                depth += 1;
            }
            (element, depth)
        };

        let mut undo = self.update_undo.lock();
        let mut inner = self.heap.inner.write();
        let logged: FxHashSet<usize> = undo.payloads.iter().map(|(a, _, _)| *a).collect();
        let objects = inner.objects();
        let mut refusing: Vec<String> = Vec::new();
        let mut retype: Vec<(NonNull<ObjectHeader>, Type)> = Vec::new();
        for &object in &objects {
            if logged.contains(&(object.as_ptr() as usize)) {
                continue;
            }
            let ty: Type = (*object.as_ref().type_view()).clone();
            let (element, depth) = innermost(&ty);
            if changed.contains_key(&element) {
                let name = element.name().to_string();
                if !refusing.contains(&name) {
                    refusing.push(name);
                }
            } else if let Some(old) = identical.get(&element) {
                let mut old = old.clone();
                for _ in 0..depth {
                    old = old.array_type();
                }
                retype.push((object, old));
            }
        }
        if !refusing.is_empty() {
            return Err(format!(
                "objects of the new layout of {} are still reachable; the old code could not \
                 read them",
                refusing
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        let undo = std::mem::take(&mut *undo);
        let UpdateUndo {
            payloads,
            retypes,
            rooted,
            ..
        } = undo;
        let restored = payloads.len() + retypes.len();
        for (address, old_ty, migration) in payloads.into_iter().rev() {
            let header = NonNull::new_unchecked(address as *mut ObjectHeader);
            inner.undo_payload_migration(header, migration);
            inner.register_type(&old_ty);
            (*header.as_ptr()).ty = old_ty.data_ptr().as_ptr();
        }
        for (address, old_ty) in retypes.into_iter().rev() {
            inner.register_type(&old_ty);
            (*(address as *mut ObjectHeader)).ty = old_ty.data_ptr().as_ptr();
        }
        for (object, old_ty) in retype {
            inner.register_type(&old_ty);
            (*object.as_ptr()).ty = old_ty.data_ptr().as_ptr();
        }
        if let Some(cascade) = self.core.cascade.get() {
            cascade.resync(&inner);
        }
        drop(inner);
        self.heap.bump_type_epoch();
        for handle in rooted {
            self.unroot(handle);
        }
        Ok(restored)
    }

    /// The type and payload address of every allocated object whose type is
    /// the struct named `type_name`, for a check of the live heap before a
    /// hot reload (`codira_update`'s heap checks). `Err` when values of the
    /// type can also live inline in other objects (a value struct), where a
    /// scan of objects would miss them.
    ///
    /// The caller must hold the world stopped (`safepoint::exclusive`):
    /// the addresses are valid only until a mutator runs again.
    pub fn struct_objects(&self, type_name: &str) -> Result<Vec<(Type, NonNull<u8>)>, String> {
        let inner = self.heap.inner.read();
        let mut found = Vec::new();
        for object in inner.objects() {
            let ty = unsafe { object.as_ref().type_view() };
            if !ty.is_struct() || ty.name() != type_name {
                continue;
            }
            if ty.is_value_type() {
                return Err(format!(
                    "`{type_name}` is a value struct: its values also live inline in other \
                     objects, which a scan of objects does not reach"
                ));
            }
            let payload = unsafe { crate::gc::HasIndirectionPtr::deref::<u8>(&handle_of(object)) };
            if let Some(payload) = NonNull::new(payload.cast_mut()) {
                found.push(((*ty).clone(), payload));
            }
        }
        Ok(found)
    }
}

impl<O> MarkSweep<O>
where
    O: Observer<Event = Event>,
{
    #[allow(clippy::mutable_key_type)]
    fn map_memory_stopped(&self, mapping: Mapping) -> Vec<GcPtr> {
        // Objects change type and contents in place: ages no longer say
        // which objects may refer to young ones.
        self.core.force_full.store(true, Ordering::Release);
        let mut inner = self.heap.inner.write();
        let objects = inner.objects();

        // Determine which objects still use deleted types
        let deleted = objects
            .iter()
            .filter(|o| {
                mapping
                    .deletions
                    .contains(&*unsafe { o.as_ref().type_view() })
            })
            .map(|o| handle_of(*o))
            .collect();

        let mut undo = self.update_undo.lock();
        let recording = undo.armed;
        let mut retyped_objects = Vec::new();

        // Update the types of objects whose type didn't change
        let identical: HashMap<Type, Type> = mapping.identical.iter().cloned().collect();
        for object in &objects {
            let header = object.as_ptr();
            let new_ty = identical.get(&*unsafe { (*header).type_view() });
            if let Some(new_ty) = new_ty {
                if recording {
                    let old_ty: Type = (*unsafe { (*header).type_view() }).clone();
                    undo.retypes.push((header as usize, old_ty));
                    retyped_objects.push(*object);
                }
                inner.register_type(new_ty);
                unsafe { (*header).ty = new_ty.data_ptr().as_ptr() };
            }
        }

        // Plan the struct and array migrations
        let mut struct_migrations = Vec::new();
        let mut array_migrations = Vec::new();
        let mut retyped_arrays = Vec::new();
        for &object in &objects {
            let ty = unsafe { object.as_ref().type_view() };
            if ty.is_struct() {
                if let Some(conversion) = mapping.struct_mappings.get(&*ty) {
                    struct_migrations.push((object, conversion));
                }
            } else if ty.is_array() {
                // Find the innermost element type
                let mut element_ty = ty.clone();
                let mut depth = 0;
                while let Some(array) = element_ty.as_array() {
                    element_ty = array.element_type();
                    depth += 1;
                }

                if let Some(conversion) = mapping.struct_mappings.get(&element_ty) {
                    let mut new_ty = conversion.new_ty.clone();
                    for _ in 0..depth {
                        new_ty = new_ty.array_type();
                    }

                    // Only arrays containing structs need to be mapped, as an
                    // array of arrays merely contains `GcPtr`s.
                    let new_element_ty = new_ty.as_array().unwrap().element_type();
                    if new_element_ty.is_struct() {
                        // Conversion between ADTs are already handled in struct
                        // mappings
                        assert!(element_ty.is_struct());
                        let element_action =
                            resolve_struct_to_struct_edit(&element_ty, &new_element_ty, 0);
                        array_migrations.push((object, element_action, new_ty));
                    } else {
                        retyped_arrays.push((object, new_ty));
                    }
                }
            }
        }

        // With an undo log armed, every object this migration touches, and
        // everything its old payload refers to, stays alive until the update
        // is committed or rolled back.
        if recording {
            let touched = struct_migrations
                .iter()
                .map(|(object, _)| *object)
                .chain(array_migrations.iter().map(|(object, _, _)| *object))
                .chain(retyped_arrays.iter().map(|(object, _)| *object))
                .chain(retyped_objects.iter().copied());
            for object in touched {
                let handle = handle_of(object);
                self.root(handle);
                undo.rooted.push(handle);
                unsafe {
                    for_each_reference(object.as_ref(), |child| {
                        let child = handle_of(child);
                        self.root(child);
                        undo.rooted.push(child);
                    });
                }
            }
        }

        let mut ctx = MigrationContext {
            inner: &mut inner,
            conversions: &mapping.struct_mappings,
            migrations: FxHashMap::default(),
            new_objects: Vec::new(),
        };

        // Detach every struct payload first, so that mapping one object can
        // read the old payload of any other object regardless of order.
        let mut struct_payloads = Vec::with_capacity(struct_migrations.len());
        for (object, conversion) in &struct_migrations {
            let (src, dest) = ctx.begin(
                *object,
                conversion.new_ty.value_layout(),
                &conversion.new_ty,
            );
            struct_payloads.push((src, dest, *conversion));
        }
        for (src, dest, conversion) in struct_payloads {
            ctx.map_struct(&conversion.field_mapping, src, dest);
        }
        for (object, element_action, new_ty) in &array_migrations {
            ctx.migrate_array(*object, element_action, new_ty);
        }

        // Complete the migrations: switch types and release the old payloads
        let migrations = std::mem::take(&mut ctx.migrations);
        let new_objects = std::mem::take(&mut ctx.new_objects);
        let migrated: FxHashSet<usize> = migrations.keys().copied().collect();
        for (address, (migration, new_ty)) in migrations {
            inner.register_type(&new_ty);
            let old_ty: Option<Type> = recording
                .then(|| (*unsafe { (*(address as *const ObjectHeader)).type_view() }).clone());
            unsafe { (*(address as *mut ObjectHeader)).ty = new_ty.data_ptr().as_ptr() };
            if let Some(old_ty) = old_ty {
                undo.payloads.push((address, old_ty, migration));
            } else {
                inner.finish_payload_migration(migration);
            }
        }
        for (object, new_ty) in retyped_arrays {
            // An array whose element type changed shape (e.g. `[[T]]` to
            // `[T]`) was migrated through its owner's field mapping; that
            // migration decides its type, not the element-type rename.
            if migrated.contains(&(object.as_ptr() as usize)) {
                continue;
            }
            if recording {
                let old_ty: Type = (*unsafe { object.as_ref().type_view() }).clone();
                undo.retypes.push((object.as_ptr() as usize, old_ty));
            }
            inner.register_type(&new_ty);
            unsafe { (*object.as_ptr()).ty = new_ty.data_ptr().as_ptr() };
        }
        drop(undo);

        // Types no live object uses anymore no longer need to be kept alive
        inner.prune_types();
        if let Some(cascade) = self.core.cascade.get() {
            // Migration may have dropped or duplicated reference fields.
            // Safety: the world is stopped and `inner` is this heap's state.
            unsafe { cascade.resync(&inner) };
        }
        drop(inner);
        self.heap.bump_type_epoch();

        for handle in new_objects {
            self.core.observer.event(Event::Allocation(handle));
        }

        deleted
    }
}
