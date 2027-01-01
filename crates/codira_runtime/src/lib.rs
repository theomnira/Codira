//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! The Codira Runtime
//!
//! The Codira Runtime provides functionality for automatically hot reloading
//! Codira C ABI compliant shared libraries.
#![warn(missing_docs)]

mod assembly;
#[macro_use]
mod garbage_collector;
mod adt;
mod array;
mod builtins;
#[cfg(test)]
mod catalogue_tests;
mod dispatch_table;
pub mod domain;
mod fn_cells;
mod fuel;
mod function_info;
pub mod heap_policy;
mod lazy;
mod marshal;
pub mod memtag;
pub mod native_aead;
pub mod native_ai;
mod native_array;
pub mod native_compress;
pub mod native_crypto;
pub mod native_db;
pub mod native_env;
pub mod native_fs;
mod native_handles;
pub mod native_hash;
pub mod native_json;
pub mod native_memory;
pub mod native_net;
pub mod native_pq;
mod native_process;
pub mod native_random;
pub mod native_sign;
pub mod native_spawn;
pub mod native_sync;
pub mod native_time;
pub mod native_tls;
pub mod native_zone;
mod probation;
mod reflection;
pub mod string;
pub mod tasks;
pub mod update_gate;
mod utils;

use std::{
    cmp,
    collections::{BTreeMap, HashMap, VecDeque},
    ffi,
    ffi::c_void,
    fmt::{Debug, Display, Formatter},
    mem::ManuallyDrop,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        mpsc::{channel, Receiver},
        Arc,
    },
    time::{Duration, Instant},
};

use assembly::LoadError;
use codira_abi as abi;
use codira_memory::{
    gc::{self, Array, GcRuntime},
    type_table::TypeTable,
};
// Re-export some useful types so crates dont have to depend on codira_memory as
// well.
pub use codira_memory::{
    gc::{
        format_bytes, format_duration, preempt,
        safepoint::{self, blocking, MutatorGuard},
        AllocError, CollectRefused, CollectionCounts, CollectionReport, GcPolicy, PauseSummary,
    },
    Field, FieldData, HasStaticType, PointerType, StructType, Type,
};

/// Statistics of a runtime's garbage-collected heap, from
/// [`Runtime::stats`]: its size now and at its peak, allocation totals,
/// collections by cause, what they reclaimed, time with the world stopped,
/// and the pause distribution. Its `Display` is the report `codira run
/// --runtime-stats` prints.
pub type RuntimeStats = gc::GcStats;
use codira_project::LOCKFILE_NAME;
use dispatch_table::DispatchTable;
pub use domain::{CancelHandle, FaultKind, Limits};
pub use garbage_collector::GarbageCollector;
use log::{debug, error, info};
use notify::{
    event::{ModifyKind, RenameMode},
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
pub use probation::{Fault, Probation};
pub use update_gate::{certificate_path as update_certificate_path, UpdatePolicy};

pub use crate::{
    adt::{RootedStruct, StructRef},
    array::{ArrayRef, RawArray, RootedArray},
    assembly::{Assembly, LinkError, LinkFunctionsError},
    builtins::capture_output,
    fuel::FUEL_EXHAUSTED_EXCEPTION_CODE,
    function_info::{
        FunctionDefinition, FunctionPrototype, FunctionSignature, IntoFunctionDefinition,
    },
    marshal::Marshal,
    reflection::{ArgumentReflection, ReturnTypeReflection},
    string::{RootedString, StringRef},
};

/// Registers the current thread as running Codira code until the guard is
/// dropped, so a collection on another thread stops it at a safepoint and
/// scans its stack instead of freeing objects only it refers to.
///
/// [`Runtime::invoke`] and the worker pool that runs `spawn`ed tasks take
/// this guard themselves. Take it around a call through a raw function
/// pointer (a [`FunctionDefinition`]'s `fn_ptr`), and while the host holds
/// unrooted references ([`StructRef`], [`ArrayRef`]) that must survive a
/// collection started by another thread. Guards nest.
///
/// A thread holding a guard must not block on something only a collecting
/// thread can release; wrap such waits in [`blocking`], which parks the
/// thread for their duration.
pub fn enter_codira() -> MutatorGuard {
    gc::safepoint::enter()
}

/// Options for the construction of a [`Runtime`].
pub struct RuntimeOptions {
    /// Path to the entry point library
    pub library_path: PathBuf,
    /// Custom type table used for the runtime
    pub type_table: TypeTable,
    /// Custom user injected functions
    pub user_functions: Vec<FunctionDefinition>,
    /// The most bytes the garbage-collected heap may hold from the system, or
    /// `None` for no limit. See [`RuntimeBuilder::heap_limit`].
    pub heap_limit: Option<usize>,
    /// Where the heap limit came from, for the diagnostic of a failed
    /// allocation. See [`RuntimeBuilder::heap_limit_note`].
    pub heap_limit_note: Option<String>,
    /// When the collector runs besides at the heap limit. See
    /// [`RuntimeBuilder::gc_policy`].
    pub gc_policy: GcPolicy,
    /// Whether collections relocate objects out of sparse blocks
    /// (experimental). See [`RuntimeBuilder::compaction`].
    pub compaction: bool,
    /// The fuel budget of fuel-instrumented code, or `None` for no limit. See
    /// [`RuntimeBuilder::fuel`].
    pub fuel: Option<u64>,
    /// Test-only: the GC allocation that fails, counted from 1 once the
    /// library is loaded. See [`RuntimeBuilder::fail_nth_allocation`].
    pub fail_nth_allocation: Option<u64>,
    /// What a rebuilt library needs before it is swapped in. See
    /// [`RuntimeBuilder::update_policy`].
    pub update_policy: UpdatePolicy,
    /// The lowest prover revision an update certificate may have been
    /// written at. See [`RuntimeBuilder::update_min_prover_revision`].
    pub update_min_prover_revision: u32,
    /// Whether a swap can be rolled back until it is committed. See
    /// [`RuntimeBuilder::update_rollback`].
    pub update_rollback: bool,
    /// The probation window of every swap. See
    /// [`RuntimeBuilder::update_probation`].
    pub update_probation: Option<Probation>,
}

/// Environment variable that arms test-only allocation fault injection in
/// every [`Runtime`] the process builds: set to `N`, the `N`th GC allocation
/// after the library is loaded fails (see
/// [`RuntimeBuilder::fail_nth_allocation`]). For fault-injection harnesses
/// that run whole programs (`codira run`, `codira start`, standalone
/// executables); never set it in production.
pub const FAIL_NTH_ALLOCATION_ENV: &str = "CODIRA_TEST_FAIL_NTH_ALLOCATION";

/// Retrieve the allocator using the provided handle.
///
/// # Safety
///
/// The allocator must have been set using the `set_allocator_handle` call -
/// exposed by the Codira library.
unsafe fn get_allocator(alloc_handle: *mut ffi::c_void) -> Arc<GarbageCollector> {
    Arc::from_raw(alloc_handle as *const GarbageCollector)
}

/// Retrieve the `TypeInfo` using the provided handle.
///
/// # Safety
///
/// The type handle must have been returned from a call to
/// [`Arc<TypeInfo>::into_raw`][into_raw].
unsafe fn get_type_info(type_handle: *const ffi::c_void) -> Type {
    Type::from_raw(type_handle)
}

extern "C" fn new(
    type_handle: *const ffi::c_void,
    alloc_handle: *mut ffi::c_void,
) -> *const *mut ffi::c_void {
    domain::safe_point();
    // SAFETY: The runtime always constructs and uses `Arc<TypeInfo>::into_raw`
    // to set the type type handles in the type LUT.
    let type_info = unsafe { Type::view_raw(type_handle) };

    // Safety: `new` is only called from within Codira assemblies' core logic,
    // so we are guaranteed that the `Runtime` and its `GarbageCollector` still
    // exist if this function is called, and will continue to do so for the
    // duration of this function.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });

    // Safety: the Codira Compiler guarantees that `new` is never called with
    // `ptr::null()`.
    match allocator.as_ref().try_alloc(&type_info) {
        Ok(handle) => handle.into(),
        Err(err) => heap_exhausted(
            &allocator,
            &type_info,
            Some(type_info.value_layout().size()),
            &err,
        ),
    }
}

/// The exit status of a program the runtime ends because it ran out of
/// memory: an allocation would exceed the heap limit even after a full
/// collection, or the system could not provide the memory. It sits next to
/// a panic's 101, so a script can tell the two apart.
pub const HEAP_EXHAUSTED_EXIT_STATUS: i32 = 102;

/// Memory set aside when the first runtime starts and given back to the
/// system allocator when one runs out of memory, so that reporting it and
/// shutting down (formatting the diagnostic, flushing standard output,
/// at-exit handlers) still has some even if the failure was the system
/// allocator's. Its pages are written once, so they are really held.
static EMERGENCY_RESERVE: parking_lot::Mutex<Option<Box<[u8]>>> = parking_lot::const_mutex(None);

/// The size of [`EMERGENCY_RESERVE`].
/// How long [`Runtime::update`] holds back new calls to let the ones in
/// flight finish, when a reload finds threads inside Codira code. A call
/// that runs longer than this defers the reload to the next update.
pub const RELOAD_DRAIN: Duration = Duration::from_millis(100);

const EMERGENCY_RESERVE_BYTES: usize = 256 * 1024;

fn ensure_emergency_reserve() {
    let mut reserve = EMERGENCY_RESERVE.lock();
    if reserve.is_none() {
        let mut memory = vec![0u8; EMERGENCY_RESERVE_BYTES].into_boxed_slice();
        for page in memory.chunks_mut(4096) {
            // Volatile, so the writes that make the pages resident stay.
            unsafe { std::ptr::write_volatile(page.as_mut_ptr(), 1) };
        }
        *reserve = Some(memory);
    }
}

/// Formats the diagnostic of an allocation the runtime cannot satisfy.
/// `bytes` is the size of the object, when known.
pub(crate) fn exhaustion_message(
    type_name: &str,
    bytes: Option<usize>,
    err: &gc::AllocError,
    note: Option<&str>,
) -> String {
    let what = match bytes {
        Some(bytes) => format!("`{type_name}` ({bytes} bytes)"),
        None => format!("`{type_name}`"),
    };
    match err {
        gc::AllocError::LimitExceeded {
            limit,
            committed,
            requested,
            live,
        } => {
            let mut message = format!(
                "fatal: out of memory: cannot allocate {what}\n  heap limit: {limit} bytes \
                 ({})\n  committed:  {committed} bytes; the allocation needed {requested} more\n  \
                 live:       {live} bytes after a full collection",
                gc::format_bytes(*limit as u64),
            );
            match note {
                Some(note) => {
                    for line in note.lines() {
                        message.push_str("\n  ");
                        message.push_str(line);
                    }
                }
                None => {
                    message.push_str("\n  the host set the limit with `RuntimeBuilder::heap_limit`")
                }
            }
            message
        }
        gc::AllocError::SystemOutOfMemory { requested } => format!(
            "fatal: out of memory: cannot allocate {what}: the system allocator could not \
             provide {requested} bytes"
        ),
        gc::AllocError::TooLarge => {
            format!("fatal: cannot allocate {what}: the object is too large to describe")
        }
        gc::AllocError::Injected => format!(
            "fatal: out of memory: cannot allocate {what}: injected allocation failure \
             ({FAIL_NTH_ALLOCATION_ENV} or `fail_nth_allocation`, test-only)"
        ),
    }
}

/// Ends the process when Codira code cannot get memory for an object.
///
/// Generated code has no way to observe a failed allocation (it would
/// dereference the null handle), and unwinding out of an `extern "C"`
/// function through Codira frames is not defined, so a running program
/// that runs out of memory ends like a panic: what was printed so far is
/// flushed, the diagnostic names the type, the size, the limit and what was
/// live after the collection the allocation ran, and the process exits with
/// [`HEAP_EXHAUSTED_EXIT_STATUS`]. Memory is never handed out past the
/// limit, and the failed allocation never returns.
#[cold]
pub(crate) fn heap_exhausted(
    gc: &GarbageCollector,
    ty: &Type,
    bytes: Option<usize>,
    err: &gc::AllocError,
) -> ! {
    let message = {
        let note = gc.heap_limit_note();
        exhaustion_message(ty.name(), bytes, err, note.as_deref())
    };
    // A contained call ends here and the process goes on.
    let message = domain::raise(FaultKind::OutOfMemory, message);
    exit_out_of_memory(message)
}

/// [`heap_exhausted`] for an allocation the host's own code can reach, which
/// ends a contained call only while its arguments are being marshalled: a
/// host function's frames must not be jumped over.
#[cold]
pub(crate) fn host_heap_exhausted(
    gc: &GarbageCollector,
    ty: &Type,
    bytes: Option<usize>,
    err: &gc::AllocError,
) -> ! {
    if domain::marshalling() {
        heap_exhausted(gc, ty, bytes, err)
    }
    let message = {
        let note = gc.heap_limit_note();
        exhaustion_message(ty.name(), bytes, err, note.as_deref())
    };
    exit_out_of_memory(message)
}

fn exit_out_of_memory(message: String) -> ! {
    drop(EMERGENCY_RESERVE.lock().take());
    use std::io::Write;
    let _ignored = std::io::stdout().flush();
    eprintln!("{message}");
    fatal_exit(HEAP_EXHAUSTED_EXIT_STATUS)
}

/// Ends the process from any thread while others run, after the caller has
/// flushed what it wrote.
///
/// On Windows the ordinary exit stops the other threads wherever they are and
/// then runs every library's detach code, which waits for ever if one of them
/// held a lock that code takes. A program that is out of memory or has
/// panicked has nothing left for that code to do, so it is terminated
/// outright.
pub(crate) fn fatal_exit(status: i32) -> ! {
    #[cfg(windows)]
    {
        extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn TerminateProcess(process: *mut core::ffi::c_void, status: u32) -> i32;
        }
        // Safety: the pseudo-handle of this process is always valid.
        unsafe { TerminateProcess(GetCurrentProcess(), status as u32) };
    }
    std::process::exit(status)
}

extern "C" fn new_array(
    type_handle: *const ffi::c_void,
    length: usize,
    alloc_handle: *mut ffi::c_void,
) -> *const *mut ffi::c_void {
    domain::safe_point();
    // SAFETY: The runtime always constructs and uses `Arc<TypeInfo>::into_raw`
    // to set the type type handles in the type LUT.
    let type_info = unsafe { Type::view_raw(type_handle) };

    // Safety: `new` is only called from within Codira assemblies' core logic,
    // so we are guaranteed that the `Runtime` and its `GarbageCollector` still
    // exist if this function is called, and will continue to do so for the
    // duration of this function.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });

    match allocator.as_ref().try_alloc_array(&type_info, length) {
        Ok(handle) => handle.as_raw().into(),
        Err(err) => heap_exhausted(&allocator, &type_info, None, &err),
    }
}

/// The Cascade engine of `allocator`, attached the first time code built
/// with `--cascade` allocates through it.
fn cascade_engine(allocator: &GarbageCollector) -> &gc::cascade::Cascade {
    if allocator.cascade().is_none() {
        allocator.enable_cascade(gc::cascade::CascadeConfig::default());
    }
    allocator.cascade().expect("the engine was just attached")
}

/// `new` for an object the compiler may release at its last use (`codira
/// build --cascade`; see `codira_memory::gc::cascade::compiled`).
extern "C" fn cascade_new(
    type_handle: *const ffi::c_void,
    alloc_handle: *mut ffi::c_void,
) -> *const *mut ffi::c_void {
    let handle = new(type_handle, alloc_handle);
    // Safety: see `new`.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    // Safety: allocated by this thread just now; nothing refers to it.
    unsafe { cascade_engine(&allocator).adopt_compiled(gc::GcPtr::from(handle)) };
    handle
}

/// `new_array` for an array the compiler may release at its last use.
extern "C" fn cascade_new_array(
    type_handle: *const ffi::c_void,
    length: usize,
    alloc_handle: *mut ffi::c_void,
) -> *const *mut ffi::c_void {
    let handle = new_array(type_handle, length, alloc_handle);
    // Safety: see `new`.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    // Safety: allocated by this thread just now; nothing refers to it.
    unsafe { cascade_engine(&allocator).adopt_compiled(gc::GcPtr::from(handle)) };
    handle
}

/// Marks an array a runtime function has just built and returned as a
/// unique Cascade object (see `codira_hir::uniqueness`).
extern "C" fn cascade_adopt(object: *const *mut ffi::c_void, alloc_handle: *mut ffi::c_void) {
    // Safety: see `new`.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    // Safety: generated code adopts only the result of `split`, `lines`,
    // `chars` or `bytes`, which allocate a new array on every call, right
    // after the call returns and before anything else can refer to it.
    unsafe { cascade_engine(&allocator).adopt_compiled(gc::GcPtr::from(object)) };
}

/// Releases a unique object at the last use the compiler proved (see
/// `codira_hir::uniqueness`); the runtime re-checks its ownership word.
extern "C" fn cascade_release_unique(
    object: *const *mut ffi::c_void,
    alloc_handle: *mut ffi::c_void,
) {
    // Safety: see `new`.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    // Safety: generated code releases each object it allocated through
    // `cascade_new*` at most once, after its last use. Without an engine
    // nothing was adopted, so there is nothing to release.
    if let Some(cascade) = allocator.cascade() {
        unsafe { cascade.release_compiled(gc::GcPtr::from(object)) };
    }
}

/// Opens a region arena for a `@region` function.
extern "C" fn region_open(alloc_handle: *mut ffi::c_void) -> *mut ffi::c_void {
    // Safety: see `new`.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    let region: *mut ffi::c_void = Box::into_raw(allocator.region_open()).cast();
    REGIONS.with(|regions| {
        regions
            .borrow_mut()
            .push((region as usize, alloc_handle as usize));
    });
    region
}

thread_local! {
    /// The regions open on this thread, outermost first, with the allocator
    /// handle of each.
    static REGIONS: std::cell::RefCell<Vec<(usize, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// How many regions this thread has open.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn open_regions() -> usize {
    REGIONS.with(|regions| regions.borrow().len())
}

/// Closes, innermost first, the regions opened since [`open_regions`]
/// returned `mark`, for a call whose frames were abandoned.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn close_regions_since(mark: usize) {
    let abandoned = REGIONS.with(|regions| {
        let mut regions = regions.borrow_mut();
        let at = mark.min(regions.len());
        regions.split_off(at)
    });
    for (region, alloc_handle) in abandoned.into_iter().rev() {
        region_close(region as *mut ffi::c_void, alloc_handle as *mut ffi::c_void);
    }
}

/// Allocates an object with a zeroed `size`-byte payload in `region`.
extern "C" fn region_alloc(
    region: *mut ffi::c_void,
    size: usize,
    align: usize,
    alloc_handle: *mut ffi::c_void,
) -> *const *mut ffi::c_void {
    // Safety: see `new`; `region` came from `region_open` and is open.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    let region = unsafe { &mut *region.cast::<gc::Region>() };
    let layout = std::alloc::Layout::from_size_align(size, align.max(1))
        .expect("generated code passes a valid layout");
    allocator.region_alloc(region, layout).into()
}

/// Closes `region`. With region checks on, ends the process if anything
/// still refers into it: that would be a compiler bug, and the memory is
/// about to be freed.
extern "C" fn region_close(region: *mut ffi::c_void, alloc_handle: *mut ffi::c_void) {
    // Safety: see `new`; `region` came from `region_open`, and generated
    // code closes it exactly once.
    let allocator = ManuallyDrop::new(unsafe { get_allocator(alloc_handle) });
    REGIONS.with(|regions| {
        let mut regions = regions.borrow_mut();
        if let Some(at) = regions.iter().rposition(|&(r, _)| r == region as usize) {
            regions.remove(at);
        }
    });
    let region = unsafe { Box::from_raw(region.cast::<gc::Region>()) };
    if let Err(leak) = allocator.region_close(region) {
        use std::io::Write;
        let _ignored = std::io::stdout().flush();
        eprintln!("fatal: {leak}");
        std::process::abort()
    }
}

/// Every function generated code calls on its own: `new`, `new_array` and
/// the `codira.*` functions of `codira_abi::runtime_functions::CATALOGUE`,
/// which lists exactly these (see `catalogue_matches_registration`). A
/// runtime registers them in its dispatch table; the Cranelift backend
/// resolves its imports to the same functions.
pub fn generated_code_functions() -> Vec<FunctionDefinition> {
    let mut functions = vec![
        IntoFunctionDefinition::into(
            new as extern "C" fn(*const ffi::c_void, *mut ffi::c_void) -> *const *mut ffi::c_void,
            "new",
        ),
        IntoFunctionDefinition::into(
            new_array
                as extern "C" fn(
                    *const ffi::c_void,
                    usize,
                    *mut ffi::c_void,
                ) -> *const *mut ffi::c_void,
            "new_array",
        ),
    ];
    // Cascade's ownership operations (`codira build --cascade`).
    functions.push(IntoFunctionDefinition::into(
        cascade_new
            as extern "C" fn(*const ffi::c_void, *mut ffi::c_void) -> *const *mut ffi::c_void,
        "codira.cascade.new",
    ));
    functions.push(IntoFunctionDefinition::into(
        cascade_new_array
            as extern "C" fn(
                *const ffi::c_void,
                usize,
                *mut ffi::c_void,
            ) -> *const *mut ffi::c_void,
        "codira.cascade.new_array",
    ));
    functions.push(IntoFunctionDefinition::into(
        cascade_release_unique as extern "C" fn(*const *mut ffi::c_void, *mut ffi::c_void),
        "codira.cascade.release_unique",
    ));
    functions.push(IntoFunctionDefinition::into(
        cascade_adopt as extern "C" fn(*const *mut ffi::c_void, *mut ffi::c_void),
        "codira.cascade.adopt",
    ));
    // The functions compiled `print`/`println` calls lower to.
    functions.extend(builtins::definitions());
    // Growing arrays, and the array operations generated code delegates.
    functions.extend(native_array::functions());
    // The functions compiled `String` operations lower to.
    functions.extend(string::definitions());
    // What fuel-instrumented code calls when its budget runs out
    functions.push(IntoFunctionDefinition::into(
        fuel::fuel_exhausted as extern "C" fn(),
        abi::FUEL_EXHAUSTED_FN_NAME,
    ));
    // Run-time `@budget`s (`--enforce-budgets`).
    functions.push(IntoFunctionDefinition::into(
        fuel::budget_enter as extern "C" fn(*const u8, usize, i64),
        "codira.budget_enter",
    ));
    functions.push(IntoFunctionDefinition::into(
        fuel::budget_exit as extern "C" fn(),
        "codira.budget_exit",
    ));
    // Reads of lazily initialised module-level `let`s.
    functions.push(IntoFunctionDefinition::into(
        lazy::lazy_enter as extern "C" fn(*mut u8) -> u32,
        "codira.lazy_enter",
    ));
    functions.push(IntoFunctionDefinition::into(
        lazy::lazy_done as extern "C" fn(*mut u8),
        "codira.lazy_done",
    ));
    functions.push(IntoFunctionDefinition::into(
        fuel::budget_alloc as extern "C" fn(),
        "codira.budget_alloc",
    ));
    // `scope`, `spawn` and channels.
    functions.extend(tasks::functions());
    // `@region` arenas.
    functions.push(IntoFunctionDefinition::into(
        region_open as extern "C" fn(*mut ffi::c_void) -> *mut ffi::c_void,
        "codira.region_open",
    ));
    functions.push(IntoFunctionDefinition::into(
        region_alloc
            as extern "C" fn(
                *mut ffi::c_void,
                usize,
                usize,
                *mut ffi::c_void,
            ) -> *const *mut ffi::c_void,
        "codira.region_alloc",
    ));
    functions.push(IntoFunctionDefinition::into(
        region_close as extern "C" fn(*mut ffi::c_void, *mut ffi::c_void),
        "codira.region_close",
    ));
    // Foreign transitions around calls to `@noalloc` extern functions
    functions.push(IntoFunctionDefinition::into(
        gc::safepoint::codira_gc_foreign_enter as extern "C" fn(*const u8),
        "codira.gc.foreign_enter",
    ));
    functions.push(IntoFunctionDefinition::into(
        gc::safepoint::codira_gc_foreign_leave as extern "C" fn(),
        "codira.gc.foreign_leave",
    ));
    functions
}

/// The native services the standard library reaches through `extern`
/// declarations (`std/fs/fs.code`, `std/time/time.code`, ...).
fn native_services() -> Vec<FunctionDefinition> {
    let mut functions = Vec::new();
    // Raw memory services for `std/memory/{region,page}.code`
    functions.extend(native_memory::functions());
    // File services for `std/fs/fs.code`, hashing for `std/crypto/hash.code`
    functions.extend(native_fs::functions());
    functions.extend(native_hash::functions());
    // Streaming hashes, HMAC and HKDF for `std/crypto/{stream,mac,kdf}.code`
    functions.extend(native_crypto::functions());
    // Authenticated encryption for `std/crypto/aead.code`
    functions.extend(native_aead::functions());
    // Signatures and key exchange for `std/crypto/{ed25519,x25519}.code`
    functions.extend(native_sign::functions());
    functions.extend(native_pq::functions());
    // Environment variables, current directory and process identity for
    // `std/env/env.code`
    functions.extend(native_env::functions());
    // Child processes for `std/process/process.code`
    functions.extend(native_spawn::functions());
    // Calendar fields and time zones for `std/time/date.code`
    functions.extend(native_zone::functions());
    // TCP and UDP for `std/net/net.code`
    functions.extend(native_net::functions());
    // TLS over those connections for `std/net/tls.code`
    functions.extend(native_tls::functions());
    // Entropy for `std/random/rng.code` and hash-table keys for
    // `std/hashlib/hash.code`
    functions.extend(native_random::functions());
    // Float formatting for `std/json/json.code`
    functions.extend(native_json::functions());
    // Termination for `std/sys/terminate.code`, clocks and sleeping for
    // `std/time/time.code`
    functions.extend(native_process::functions());
    functions.extend(native_compress::functions());
    functions.extend(native_sync::functions());
    functions.extend(native_time::functions());
    // The storage engine for `std/db/db.code`, tensors for
    // `std/ai/runtime.code`
    functions.extend(native_db::functions());
    functions.extend(native_db::table::functions());
    functions.extend(native_ai::functions());
    functions
}

/// A builder for the [`Runtime`].
pub struct RuntimeBuilder {
    options: RuntimeOptions,
}

impl RuntimeBuilder {
    /// Constructs a new `RuntimeBuilder` for the shared library at
    /// `library_path`.
    fn new<P: Into<PathBuf>>(library_path: P) -> Self {
        Self {
            options: RuntimeOptions {
                library_path: library_path.into(),
                type_table: TypeTable::default(),
                user_functions: Vec::default(),
                heap_limit: None,
                heap_limit_note: None,
                gc_policy: GcPolicy::default(),
                compaction: false,
                fuel: None,
                fail_nth_allocation: None,
                update_policy: UpdatePolicy::Unchecked,
                update_rollback: false,
                update_probation: None,
                update_min_prover_revision: 0,
            },
        }
    }

    /// Bounds how much fuel-instrumented code (`codira build --fuel`) may
    /// run: every function entry and every loop iteration costs one unit.
    /// When the budget is used up the runtime reports it and ends the call
    /// (see [`Runtime::fuel_remaining`] and the `fuel` module docs for how a
    /// HERACLES guard observes it). Code built without instrumentation is
    /// not metered.
    pub fn fuel(mut self, units: u64) -> Self {
        self.options.fuel = Some(units);
        self
    }

    /// Caps the bytes the garbage-collected heap may hold from the system.
    /// Without a call there is no cap (`codira run` and the other commands
    /// of the `codira` tool always set one; see [`heap_policy`]).
    ///
    /// When an allocation would exceed the cap, the collector runs first and
    /// the allocation is retried. That collection stops the world like
    /// [`Runtime::collect_blocking`]: every thread running Codira code parks
    /// at a safepoint and its stack is scanned conservatively (generated code
    /// has no stack maps), the allocating thread's included. If the memory
    /// still is not there, an allocation by Codira code ends the process with
    /// a diagnostic and exit status [`HEAP_EXHAUSTED_EXIT_STATUS`]; one made
    /// through the collector's `try_alloc` API returns
    /// [`AllocError::LimitExceeded`].
    ///
    /// This is a cap on the GC heap only, not a memory quota for the program:
    /// raw allocations (`codira_alloc`, region arenas, OS pages) and the
    /// runtime's own bookkeeping are not counted.
    pub fn heap_limit(mut self, bytes: usize) -> Self {
        self.options.heap_limit = Some(bytes);
        self
    }

    /// Says where the heap limit came from and how to change it, in words
    /// for the user of the program. It is printed, one line per line, with
    /// the diagnostic of an allocation that fails at the limit.
    pub fn heap_limit_note(mut self, note: impl Into<String>) -> Self {
        self.options.heap_limit_note = Some(note.into());
        self
    }

    /// Sets when the collector runs besides at the heap limit (pacing), and
    /// how collections requested from outside share time with Codira code.
    /// The default paces at 100% growth over the live data, from 32 MiB; see
    /// [`GcPolicy`].
    pub fn gc_policy(mut self, policy: GcPolicy) -> Self {
        self.options.gc_policy = policy;
        self
    }

    /// Sets pacing's growth percentage (see [`GcPolicy::growth_percent`]),
    /// keeping the rest of the policy; `None` collects only at the heap
    /// limit and on request.
    pub fn gc_growth(mut self, percent: Option<u32>) -> Self {
        self.options.gc_policy.growth_percent = percent;
        self
    }

    /// Requires every rebuilt library to carry a valid update certificate
    /// before hot reload swaps it in (proof-gated live updates; see
    /// [`UpdatePolicy`] and `codira update prove`). The certificate is read
    /// from `<library>.update.json` beside the new library and re-checked with
    /// Z3 against the library running now; at the swap, with the world
    /// stopped, the quiescence condition and the certificate's heap checks
    /// are verified. A refused update leaves the process on the old version
    /// ([`Runtime::last_update_refusal`] says why). Checking needs the
    /// `update-certificates` feature; without it every gated update is
    /// refused.
    pub fn update_policy(mut self, policy: UpdatePolicy) -> Self {
        self.options.update_policy = policy;
        self
    }

    /// Refuses an update whose certificate was written at a prover revision
    /// below `revision` (`codira_update::PROVER_REVISION` says what each
    /// revision assumes). 0, the default, admits every revision.
    pub fn update_min_prover_revision(mut self, revision: u32) -> Self {
        self.options.update_min_prover_revision = revision;
        self
    }

    /// Keeps every hot reload reversible until the host commits it: the
    /// replaced libraries stay loaded, the old dispatch and type tables are
    /// kept, and the migration of the heap keeps the old payload and type of
    /// every object it changes (those objects, and everything their old
    /// payloads refer to, stay alive). [`Runtime::rollback_update`] then puts
    /// the old code and those objects back exactly as they were at the swap;
    /// [`Runtime::commit_update`] (or the next swap) releases it all. This is
    /// the host's watch window: it decides, after the swap, whether the new
    /// version behaves, and how long to wait. The cost is the old payloads
    /// and libraries kept alive until then.
    pub fn update_rollback(mut self, keep: bool) -> Self {
        self.options.update_rollback = keep;
        self
    }

    /// Puts every swap on probation for `window` (implies
    /// [`RuntimeBuilder::update_rollback`]). During the window, a panic in a
    /// function the update replaced fails that call and the update is
    /// rolled back at the next [`Runtime::update`]; a window that ends
    /// without one commits the swap there. A gated update's replaced
    /// functions are those its certificate does not prove by identity; an
    /// ungated one replaces every function of the reloaded libraries. See
    /// the `probation` module for what happens to the faulting call. Only
    /// Unix targets guard calls; elsewhere a panic ends the process as
    /// always and the window only delays the commit.
    pub fn update_probation(mut self, window: Probation) -> Self {
        self.options.update_probation = Some(window);
        self.options.update_rollback = true;
        self
    }

    /// **Test-only fault injection.** Makes the `n`th GC allocation after
    /// the library is loaded fail, as if the heap had no memory left (`n`
    /// counts from 1; see `MarkSweep::fail_nth_allocation` for what counts).
    /// Generated code then takes the runtime's out-of-memory exit, exactly as
    /// for an exhausted heap limit; the host API returns or reports the
    /// error. Overrides [`FAIL_NTH_ALLOCATION_ENV`].
    pub fn fail_nth_allocation(mut self, n: u64) -> Self {
        self.options.fail_nth_allocation = Some(n);
        self
    }

    /// Turns on relocation (experimental, also `CODIRA_GC_COMPACT=1`): a
    /// collection moves the live objects out of size-class blocks that are
    /// at most a quarter full and releases the blocks. Objects a stack, a
    /// root or a pin refers to never move. See
    /// `codira_memory::gc::MarkSweep::set_compaction`.
    pub fn compaction(mut self, on: bool) -> Self {
        self.options.compaction = on;
        self
    }

    /// Adds a custom user function to the dispatch table.
    pub fn insert_fn<S: Into<String>, F: IntoFunctionDefinition>(
        mut self,
        name: S,
        func: F,
    ) -> Self {
        self.options.user_functions.push(func.into(name));
        self
    }

    /// Constructs a [`Runtime`] with the builder's options.
    ///
    /// # Safety
    ///
    /// A codiralib is simply a shared object. When a library is loaded,
    /// initialisation routines contained within it are executed. For the
    /// purposes of safety, the execution of these routines is conceptually
    /// the same calling an unknown foreign function and may impose
    /// arbitrary requirements on the caller for the call to be sound.
    ///
    /// Additionally, the callers of this function must also ensure that
    /// execution of the termination routines contained within the library
    /// is safe as well. These routines may be executed when the library is
    /// unloaded.
    ///
    /// See [`Assembly::load`] for more information.
    pub unsafe fn finish(self) -> Result<Runtime, InitError> {
        Runtime::new(self.options)
    }
}

/// An error that occurs upon construction of a [`Runtime`].
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// Failed to link assembly
    #[error(transparent)]
    LinkAssembly(#[from] LinkError),
    /// Failed to construct watcher
    #[error(transparent)]
    Watcher(#[from] notify::Error),
}

/// A runtime for the Codira language.
///
/// # Logging
///
/// The runtime uses [log] as a logging facade, but does not install a logger.
/// To produce log output, you have to use a [logger implementation][log-impl]
/// compatible with the facade.
///
/// [log]: https://docs.rs/log
/// [log-impl]: https://docs.rs/log/0.4.13/log/#available-logging-implementations
pub struct Runtime {
    assemblies: HashMap<PathBuf, Assembly>,
    /// Assemblies that have changed and thus need to be relinked. Maps the old
    /// to the (potentially) new path.
    assemblies_to_relink: BTreeMap<PathBuf, PathBuf>,
    dispatch_table: DispatchTable,
    type_table: TypeTable,
    watcher: RecommendedWatcher,
    watcher_rx: Receiver<notify::Result<Event>>,
    renamed_files: HashMap<usize, PathBuf>,
    /// A relink was due but deferred because Codira code was running.
    relink_deferred: bool,
    gc: Arc<GarbageCollector>,
    fuel: fuel::FuelCounter,
    /// The code cells function values call through (see `fn_cells`).
    fn_cells: fn_cells::FnCells,
    /// What a rebuilt library needs before it is swapped in.
    update_policy: UpdatePolicy,
    /// See [`RuntimeBuilder::update_min_prover_revision`].
    update_min_prover_revision: u32,
    /// The bytes of each loaded library as it was loaded (or last updated):
    /// what the next update's certificate is checked against, since the
    /// file on disk may already have been overwritten by the new build.
    library_bytes: HashMap<PathBuf, Vec<u8>>,
    /// Why the last gated update was refused, if it was.
    last_update_refusal: Option<Vec<String>>,
    /// How many gated updates were decided (admitted or refused).
    update_decisions: u64,
    /// Whether a swap keeps what it replaced until it is committed or
    /// rolled back (see [`RuntimeBuilder::update_rollback`]).
    update_rollback: bool,
    /// What the last swap replaced, while it can still be rolled back.
    pending_rollback: Option<PendingRollback>,
    /// What a committed swap replaced, until it can be released: releasing
    /// needs the world stopped with no Codira code running anywhere in the
    /// process, which a commit cannot always have at once. A committed swap
    /// is final either way.
    committed: Option<PendingRollback>,
    /// The probation window every swap gets, if any.
    update_probation: Option<Probation>,
    /// The window of the last swap, while it lasts.
    probation: Option<Arc<probation::Window>>,
    /// The last fault that rolled an update back.
    last_fault: Option<Fault>,
    /// How many updates a fault rolled back.
    fault_rollbacks: u64,
}

/// Why [`Runtime::rollback_update`] did not roll back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackError {
    /// No swap is pending a rollback (none happened, or it was committed or
    /// already rolled back).
    NothingPending,
    /// Codira code is running somewhere in the process (the safepoint is
    /// process-wide, so another runtime's threads count): nothing changed,
    /// and the rollback can be retried.
    Busy,
    /// The rollback is not possible, for the reason given; nothing changed.
    Refused(String),
}

impl std::fmt::Display for RollbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RollbackError::NothingPending => f.write_str("no swap is pending a rollback"),
            RollbackError::Busy => f.write_str("another thread is running Codira code; retry"),
            RollbackError::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for RollbackError {}

/// What a swap replaced, kept for [`Runtime::rollback_update`].
struct PendingRollback {
    dispatch_table: DispatchTable,
    type_table: TypeTable,
    /// The replaced assemblies, by the path they were loaded from; their
    /// code stays mapped while they are kept.
    retired: Vec<(PathBuf, Assembly)>,
    /// The paths the new assemblies are registered under.
    replaced: Vec<PathBuf>,
    library_bytes: HashMap<PathBuf, Vec<u8>>,
}

/// Why a relink inside the stop did not happen.
enum Swap {
    Link(LinkError),
    Refused(Vec<String>),
}

impl Runtime {
    /// Constructs a new [`RuntimeBuilder`] to construct a new [`Runtime`]
    /// instance.
    pub fn builder<P: Into<PathBuf>>(library_path: P) -> RuntimeBuilder {
        RuntimeBuilder::new(library_path)
    }

    /// Constructs a new `Runtime` that loads the library at `library_path` and
    /// its dependencies. The `Runtime` contains a file watcher that is
    /// triggered with an interval of `dur`.
    ///
    /// # Safety
    ///
    /// A codiralib is simply a shared object. When a library is loaded,
    /// initialisation routines contained within it are executed. For the
    /// purposes of safety, the execution of these routines is conceptually
    /// the same calling an unknown foreign function and may impose
    /// arbitrary requirements on the caller for the call to be sound.
    ///
    /// Additionally, the callers of this function must also ensure that
    /// execution of the termination routines contained within the library
    /// is safe as well. These routines may be executed when the library is
    /// unloaded.
    ///
    /// See [`Assembly::load`] for more information.
    pub unsafe fn new(mut options: RuntimeOptions) -> Result<Runtime, InitError> {
        let (tx, rx) = channel();

        let mut dispatch_table = DispatchTable::default();
        let type_table = options.type_table;

        // What generated code calls, then the native services the standard
        // library declares `extern`.
        options.user_functions.extend(generated_code_functions());
        options.user_functions.extend(native_services());

        options.user_functions.into_iter().for_each(|fn_def| {
            dispatch_table.insert_fn(fn_def.prototype.name.clone(), Arc::new(fn_def));
        });

        let watcher: RecommendedWatcher = notify::recommended_watcher(move |res| {
            // This runs on the watcher's own thread, which can still be
            // delivering an event while the `Runtime` -- and with it the
            // receiving end -- is being dropped. This used to `expect` the
            // send, which turned an ordinary shutdown into a panic on that
            // thread. With no runtime left there is nobody to reload for, so
            // the event is simply not needed.
            if tx.send(res).is_err() {
                debug!("Discarding a filesystem event, the runtime no longer exists.");
            }
        })?;
        let mut runtime = Runtime {
            assemblies: HashMap::new(),
            assemblies_to_relink: BTreeMap::new(),
            dispatch_table,
            type_table,
            watcher,
            watcher_rx: rx,
            renamed_files: HashMap::new(),
            relink_deferred: false,
            gc: Arc::new(self::garbage_collector::GarbageCollector::default()),
            fuel: fuel::FuelCounter::new(options.fuel),
            fn_cells: fn_cells::FnCells::default(),
            update_policy: options.update_policy,
            update_min_prover_revision: options.update_min_prover_revision,
            library_bytes: HashMap::new(),
            last_update_refusal: None,
            update_decisions: 0,
            update_rollback: options.update_rollback,
            update_probation: options.update_probation,
            probation: None,
            last_fault: None,
            fault_rollbacks: 0,
            pending_rollback: None,
            committed: None,
        };
        runtime.gc.set_heap_limit(options.heap_limit);
        runtime.gc.set_heap_limit_note(options.heap_limit_note);
        runtime.gc.set_policy(options.gc_policy);
        ensure_emergency_reserve();
        if options.compaction {
            runtime.gc.set_compaction(true);
        }
        if gc::frames::stress() {
            // Stress mode: polls of compiled code collect too.
            let collector = Arc::downgrade(&runtime.gc);
            gc::frames::add_stress_collector(Arc::new(move |collect| {
                collector.upgrade().is_some_and(|collector| {
                    if collect {
                        collector.stress_collect();
                    }
                    true
                })
            }));
        }

        runtime.add_assembly(&options.library_path)?;

        let fail_nth_allocation = options.fail_nth_allocation.or_else(|| {
            std::env::var(FAIL_NTH_ALLOCATION_ENV)
                .ok()
                .and_then(|value| value.trim().parse().ok())
        });
        if fail_nth_allocation.is_some() {
            runtime.gc.fail_nth_allocation(fail_nth_allocation);
        }
        Ok(runtime)
    }

    /// Adds an assembly corresponding to the library at `library_path`.
    ///
    /// # Safety
    ///
    /// A codiralib is simply a shared object. When a library is loaded,
    /// initialisation routines contained within it are executed. For the
    /// purposes of safety, the execution of these routines is conceptually
    /// the same calling an unknown foreign function and may impose
    /// arbitrary requirements on the caller for the call to be sound.
    ///
    /// Additionally, the callers of this function must also ensure that
    /// execution of the termination routines contained within the library
    /// is safe as well. These routines may be executed when the library is
    /// unloaded.
    ///
    /// See [`Assembly::load`] for more information.
    unsafe fn add_assembly(&mut self, library_path: &Path) -> Result<(), LinkError> {
        let library_path = library_path
            .canonicalize()
            .map_err(|e| LinkError::LoadAssembly(LoadError::Other(e)))?;

        if self.assemblies.contains_key(&library_path) {
            return Err(LoadError::AlreadyExists.into());
        }

        let mut loaded = HashMap::new();
        let mut to_load = VecDeque::new();
        to_load.push_back(library_path);

        // Load all assemblies and their dependencies
        while let Some(library_path) = to_load.pop_front() {
            // A dependency can be added by multiple dependants, so check that
            // we didn't load it yet
            if loaded.contains_key(&library_path) {
                continue;
            }

            let assembly = Assembly::load(&library_path, self.gc.clone(), self.fuel.as_ptr())?;

            let parent = library_path.parent().expect("Invalid library path");
            let extension = library_path.extension();

            let dependencies: Vec<String> =
                assembly.info().dependencies().map(From::from).collect();
            loaded.insert(library_path.clone(), assembly);

            for dependency in dependencies {
                let mut library_path = parent.join(dependency);
                if let Some(extension) = extension {
                    library_path = library_path.with_extension(extension);
                }

                if !loaded.contains_key(&library_path) {
                    to_load.push_back(library_path);
                }
            }
        }

        (self.dispatch_table, self.type_table) = Assembly::link_all(
            loaded.values_mut(),
            &self.dispatch_table,
            &self.type_table,
            &mut self.fn_cells,
        )?;

        for (library_path, assembly) in loaded {
            // What a later update is checked against: the file on disk
            // may be overwritten by the next build before it is checked.
            let bytes = std::fs::read(&library_path)
                .map_err(|e| LinkError::LoadAssembly(LoadError::Other(e)))?;
            self.library_bytes.insert(library_path.clone(), bytes);
            self.watcher
                .watch(library_path.parent().unwrap(), RecursiveMode::NonRecursive)
                .expect("Path must exist as we just loaded the library");

            self.assemblies.insert(library_path, assembly);
        }
        self.fn_cells.refresh(self.assemblies.values());

        Ok(())
    }

    /// Retrieves the function definition corresponding to `function_name`, if
    /// available.
    pub fn get_function_definition(&self, function_name: &str) -> Option<Arc<FunctionDefinition>> {
        // TODO: Verify that when someone tries to invoke a non-public function,
        // it should fail.
        self.dispatch_table.get_fn(function_name)
    }

    /// For a given `fn_name`, find the most similar name in `fn_names`
    fn find_best_match_for_fn_name<'a>(
        fn_name: &'a str,
        fn_names: impl Iterator<Item = &'a str>,
        dist: Option<usize>,
    ) -> Option<&'a str> {
        // As a loose rule to avoid the obviously incorrect suggestions, it
        // takes an optional limit for the maximum allowable edit distance,
        // which defaults to one-third of the given word.
        let max_dist = dist.unwrap_or_else(|| cmp::max(fn_name.len(), 3) / 3);

        let found_match = fn_names
            .filter_map(|name| {
                let dist = utils::lev_distance(fn_name, name);
                if dist <= max_dist {
                    Some((name, dist))
                } else {
                    None
                }
            })
            // Ties are broken by name: the dispatch table is a hash map, so
            // without this the suggestion depended on its iteration order.
            .min_by(|(name1, dist1), (name2, dist2)| {
                dist1.cmp(dist2).then_with(|| name1.cmp(name2))
            });
        found_match.map(|(closest_name, _)| closest_name)
    }

    /// Retrieves the type definition corresponding to `type_name`, if
    /// available.
    pub fn get_type_info_by_name(&self, type_name: &str) -> Option<Type> {
        self.type_table.find_type_info_by_name(type_name)
    }

    /// Retrieve the type information corresponding to the `type_id`, if
    /// available.
    pub fn get_type_info_by_id(&self, type_id: &abi::TypeId<'_>) -> Option<Type> {
        self.type_table.find_type_info_by_id(type_id)
    }

    /// Updates the state of the runtime. This includes checking for file
    /// changes, and reloading compiled assemblies.
    /// # Safety
    ///
    /// A codiralib is simply a shared object. When a library is loaded,
    /// initialisation routines contained within it are executed. For the
    /// purposes of safety, the execution of these routines is conceptually
    /// the same calling an unknown foreign function and may impose
    /// arbitrary requirements on the caller for the call to be sound.
    ///
    /// Additionally, the callers of this function must also ensure that
    /// execution of the termination routines contained within the library
    /// is safe as well. These routines may be executed when the library is
    /// unloaded.
    ///
    /// See [`Assembly::load`] for more information.
    ///
    /// A reload never races with running code: it happens with the world
    /// stopped, and only while no thread (in this process) is inside Codira
    /// code. If one is -- a host thread in a call made through the C API or
    /// a raw function pointer, or a call on the current thread -- the reload
    /// is deferred and `update` returns `false`; a later `update` retries it
    /// even without new file events.
    pub unsafe fn update(&mut self) -> bool {
        self.settle_probation();
        unsafe fn relink_assemblies(
            runtime: &mut Runtime,
            retired: &mut Vec<(PathBuf, Assembly)>,
        ) -> Result<(DispatchTable, TypeTable), LinkError> {
            let mut loaded = HashMap::new();
            let to_load = &mut runtime.assemblies_to_relink;

            info!("Relinking assemblies:");
            for (old_path, new_path) in to_load.iter() {
                info!(
                    "{} -> {}",
                    old_path.to_string_lossy(),
                    new_path.to_string_lossy()
                );
            }

            // Load all assemblies and their dependencies
            while let Some((old_path, new_path)) = to_load.pop_first() {
                // A dependency can be added by multiple dependants, so check
                // that we didn't load it yet
                if loaded.contains_key(&old_path) {
                    continue;
                }

                let assembly =
                    Assembly::load(&new_path, runtime.gc.clone(), runtime.fuel.as_ptr())?;

                let parent = new_path.parent().expect("Invalid library path");
                let extension = new_path.extension();

                let dependencies: Vec<String> =
                    assembly.info().dependencies().map(From::from).collect();
                loaded.insert(old_path.clone(), assembly);

                for dependency in dependencies {
                    let mut library_path = parent.join(dependency);
                    if let Some(extension) = extension {
                        library_path = library_path.with_extension(extension);
                    }

                    if !loaded.contains_key(&library_path)
                        && !runtime.assemblies.contains_key(&library_path)
                    {
                        // A certificate covers the libraries it names; a
                        // gated update may not bring a new one along.
                        if runtime.update_policy == UpdatePolicy::RequireCertificate {
                            return Err(LinkError::LoadAssembly(LoadError::Other(
                                std::io::Error::other(format!(
                                    "the update brings a new dependency '{}', which no \
                                     certificate covers",
                                    library_path.display()
                                )),
                            )));
                        }
                        to_load.insert(old_path.clone(), library_path);
                    }
                }
            }

            Assembly::relink_all(
                &mut loaded,
                &mut runtime.assemblies,
                &runtime.dispatch_table,
                &runtime.type_table,
                &mut runtime.fn_cells,
                retired,
            )
        }

        let requires_relink = drain_watcher_events(
            &self.watcher_rx,
            &mut self.renamed_files,
            &mut self.assemblies_to_relink,
        ) || self.relink_deferred;

        // The compiler writes every module's library, also those this
        // runtime never loaded (a module nothing it runs imports). Such a
        // file is not an assembly to relink: it is loaded if a reloaded
        // assembly starts depending on it, and ignored until then.
        let loaded = &self.assemblies;
        self.assemblies_to_relink
            .retain(|old_path, _| loaded.contains_key(old_path));

        if requires_relink {
            if self.assemblies_to_relink.is_empty() {
                debug!("The compiler didn't write a codiralib.");
            } else {
                // A gated update is checked first, outside the stop: a
                // certificate check runs Z3 and must not stall other threads.
                if self.update_policy == UpdatePolicy::RequireCertificate {
                    // Other files that changed beside a library are not
                    // updates of anything this process runs.
                    let assemblies = &self.assemblies;
                    self.assemblies_to_relink
                        .retain(|old_path, _| assemblies.contains_key(old_path));
                    if self.assemblies_to_relink.is_empty() {
                        return false;
                    }
                }
                let admitted = if self.update_policy == UpdatePolicy::RequireCertificate {
                    match self.admit_pending_update() {
                        Ok(admitted) => Some(admitted),
                        Err(reasons) => {
                            self.refuse_update(reasons);
                            return false;
                        }
                    }
                } else {
                    None
                };
                // Relinking swaps the code and migrates the heap in place, so
                // no frame of the old code may be live anywhere: it runs with
                // the world stopped, and only when no thread is inside Codira
                // code. Otherwise it is retried by the next `update`. A gated
                // update's heap checks run in the same stop, before anything
                // changes.
                let gc = Arc::clone(&self.gc);
                let mut attempt = || {
                    gc::safepoint::exclusive(|| {
                        if let Some(admitted) = &admitted {
                            let mut refusals = Vec::new();
                            for (_, admitted) in admitted {
                                if let Err(reasons) = update_gate::at_swap(admitted, &gc) {
                                    refusals.extend(reasons);
                                }
                            }
                            if !refusals.is_empty() {
                                return Err(Swap::Refused(refusals));
                            }
                        }
                        let to_commit: Vec<(PathBuf, PathBuf)> = self
                            .assemblies_to_relink
                            .iter()
                            .map(|(old, new)| (old.clone(), new.clone()))
                            .collect();
                        // A rollback needs what this swap replaces: the
                        // tables, the old assemblies (their code stays
                        // mapped) and the old payloads of every migrated
                        // object.
                        let keep = self.update_rollback.then(|| {
                            self.commit_update_in_stop();
                            gc.arm_update_undo();
                            (
                                self.dispatch_table.clone(),
                                self.type_table.clone(),
                                self.library_bytes.clone(),
                            )
                        });
                        let mut retired = Vec::new();
                        let relinked = relink_assemblies(self, &mut retired);
                        gc.disarm_update_undo();
                        relinked
                            .map(|(dispatch_table, type_table)| {
                                self.dispatch_table = dispatch_table;
                                self.type_table = type_table;
                                self.assemblies_to_relink.clear();
                                // Function values created before the reload now
                                // call the reloaded code.
                                self.fn_cells.refresh(self.assemblies.values());
                                if let Some((dispatch_table, type_table, library_bytes)) = keep {
                                    self.pending_rollback = Some(PendingRollback {
                                        dispatch_table,
                                        type_table,
                                        retired: std::mem::take(&mut retired),
                                        replaced: to_commit
                                            .iter()
                                            .map(|(_, new)| new.clone())
                                            .collect(),
                                        library_bytes,
                                    });
                                }
                                to_commit
                            })
                            .map_err(|e| {
                                // Nothing was migrated: linking fails before
                                // the heap is touched.
                                gc.commit_update();
                                Swap::Link(e)
                            })
                    })
                };
                let mut relinked = attempt();
                if relinked.is_none() {
                    // Threads are inside Codira code. On a host that keeps
                    // them busy there is never a moment with none, so close
                    // the gate: the calls in flight finish, no new one
                    // starts, and the reload goes through -- or, if a call
                    // outlasts `RELOAD_DRAIN`, it is deferred as before.
                    let gate = gc::safepoint::drain_gate();
                    let deadline = Instant::now() + RELOAD_DRAIN;
                    while relinked.is_none() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_micros(200));
                        relinked = attempt();
                    }
                    drop(gate);
                }
                self.relink_deferred = relinked.is_none();
                match relinked {
                    Some(Ok(committed)) => {
                        self.start_probation(&admitted, &committed);
                        // The next update is checked against what runs now.
                        for (old_path, new_path) in committed {
                            if let Ok(bytes) = std::fs::read(&new_path) {
                                self.library_bytes.insert(old_path, bytes);
                            }
                        }
                        if self.update_policy == UpdatePolicy::RequireCertificate {
                            self.last_update_refusal = None;
                            self.update_decisions += 1;
                        }
                        info!("Succesfully reloaded assemblies.");
                        return true;
                    }
                    Some(Err(Swap::Link(e))) => error!("Failed to relink assemblies: {e}"),
                    Some(Err(Swap::Refused(reasons))) => self.refuse_update(reasons),
                    None => info!(
                        "Deferring the reload: another thread is running Codira code; the next \
                         update retries."
                    ),
                }
            }
        }

        false
    }

    /// Checks the certificate of every library waiting to be relinked
    /// against the bytes running now (see [`UpdatePolicy`]).
    fn admit_pending_update(&self) -> Result<Vec<(PathBuf, update_gate::Admitted)>, Vec<String>> {
        let mut admitted = Vec::new();
        for (old_path, new_path) in &self.assemblies_to_relink {
            let Some(old) = self.library_bytes.get(old_path) else {
                return Err(vec![format!(
                    "'{}' was not loaded under the certificate policy, so there are no bytes to \
                     check an update of it against",
                    old_path.display()
                )]);
            };
            let min = self.update_min_prover_revision;
            let admission = update_gate::admit(old, new_path, min).map_err(|reasons| {
                reasons
                    .into_iter()
                    .map(|r| format!("{}: {r}", new_path.display()))
                    .collect::<Vec<_>>()
            })?;
            admitted.push((old_path.clone(), admission));
        }
        Ok(admitted)
    }

    /// Changes what a rebuilt library needs before it is swapped in (see
    /// [`RuntimeBuilder::update_policy`]). The runtime keeps the bytes of
    /// every library it loads, so the policy can be set after it started.
    pub fn set_update_policy(&mut self, policy: UpdatePolicy) {
        self.update_policy = policy;
    }

    /// Changes the lowest prover revision an update certificate may have
    /// been written at (see [`RuntimeBuilder::update_min_prover_revision`]).
    pub fn set_update_min_prover_revision(&mut self, revision: u32) {
        self.update_min_prover_revision = revision;
    }

    /// Whether the last swap can still be rolled back (see
    /// [`RuntimeBuilder::update_rollback`]).
    pub fn has_pending_rollback(&self) -> bool {
        self.pending_rollback.is_some()
    }

    /// Puts back the code and the heap as they were just before the last
    /// swap: the replaced libraries, the dispatch and type tables, and every
    /// object the migration changed, with its old layout and the contents it
    /// had at the swap. Objects of unchanged types keep whatever the new code
    /// did to them, and objects allocated since stay allocated (reachable
    /// only if something still refers to them). Returns how many objects were
    /// restored.
    ///
    /// Like a reload, it runs with the world stopped and only when no thread
    /// in the process is in Codira code; otherwise it returns
    /// [`RollbackError::Busy`] and can be retried.
    ///
    /// # Safety
    ///
    /// As for [`Runtime::update`]: the restored libraries were already loaded
    /// once, and the host must not keep raw pointers into the code it
    /// replaces.
    pub unsafe fn rollback_update(&mut self) -> Result<usize, RollbackError> {
        let Some(pending) = self.pending_rollback.take() else {
            return Err(RollbackError::NothingPending);
        };
        // Only reachable objects should count against a rollback.
        if let Err(refused) = self.gc.collect_blocking() {
            debug!("No collection before the rollback: {refused:?}");
        }
        // The swap's forward mapping, from the kept and the current tables.
        let forward = {
            let mut old_table = pending.type_table.clone();
            let old_types: Vec<Type> = pending
                .retired
                .iter()
                .flat_map(|(_, assembly)| assembly.info().symbols.types().iter())
                .filter_map(|ty| old_table.remove_type_by_type_info(ty))
                .collect();
            let mut new_table = self.type_table.clone();
            let new_types: Vec<Type> = pending
                .replaced
                .iter()
                .filter_map(|path| self.assemblies.get(path))
                .flat_map(|assembly| assembly.info().symbols.types().iter())
                .filter_map(|ty| new_table.remove_type_by_type_info(ty))
                .collect();
            codira_memory::mapping::Mapping::new(&old_types, &new_types)
        };
        let gc = Arc::clone(&self.gc);
        let mut pending = Some(pending);
        let restored = gc::safepoint::exclusive(|| {
            let restored = gc.rollback_update(&forward)?;
            let pending = pending.take().expect("taken once");
            for path in &pending.replaced {
                self.assemblies.remove(path);
            }
            for (path, assembly) in pending.retired {
                self.assemblies.insert(path, assembly);
            }
            self.dispatch_table = pending.dispatch_table;
            self.type_table = pending.type_table;
            self.fn_cells.refresh(self.assemblies.values());
            self.library_bytes = pending.library_bytes;
            Ok(restored)
        });
        match restored {
            Some(Ok(restored)) => {
                info!("Rolled back the last update: {restored} object(s) restored.");
                self.probation = None;
                Ok(restored)
            }
            Some(Err(refused)) => {
                self.pending_rollback = pending;
                Err(RollbackError::Refused(refused))
            }
            None => {
                self.pending_rollback = pending;
                Err(RollbackError::Busy)
            }
        }
    }

    /// Opens the probation window of a swap that just happened (when the
    /// runtime puts swaps on probation and the swap can be rolled back).
    fn start_probation(
        &mut self,
        admitted: &Option<Vec<(PathBuf, update_gate::Admitted)>>,
        committed: &[(PathBuf, PathBuf)],
    ) {
        self.probation = None;
        let Some(limit) = self.update_probation else {
            return;
        };
        if self.pending_rollback.is_none() {
            return;
        }
        // The functions the update replaced: the certificate's, or every
        // function of the libraries just loaded.
        let replaced: std::collections::HashSet<String> = match admitted {
            Some(admitted) => admitted
                .iter()
                .flat_map(|(_, a)| update_gate::replaced_functions(a))
                .collect(),
            None => committed
                .iter()
                .filter_map(|(_, new_path)| self.assemblies.get(new_path))
                .flat_map(|assembly| {
                    assembly
                        .info()
                        .symbols
                        .functions()
                        .iter()
                        .map(|f| f.prototype.name().to_string())
                        .collect::<Vec<_>>()
                })
                .collect(),
        };
        let starts: Vec<(usize, String, bool)> = self
            .dispatch_table
            .get_fn_names()
            .filter_map(|name| {
                let f = self.dispatch_table.get_fn(name)?;
                Some((f.fn_ptr as usize, name.to_string(), replaced.contains(name)))
            })
            .collect();
        info!(
            "The update is on probation ({limit:?}) for {} replaced function(s).",
            starts.iter().filter(|s| s.2).count()
        );
        self.probation = Some(Arc::new(probation::Window::new(limit, starts)));
    }

    /// Rolls back an update that faulted during its window, or commits one
    /// whose window ended without a fault.
    fn settle_probation(&mut self) {
        let Some(window) = self.probation.clone() else {
            return;
        };
        if let Some(fault) = window.faulted() {
            // Safety: the restored libraries were loaded once already, and
            // the runtime keeps no raw pointers into the code it replaces.
            match unsafe { self.rollback_update() } {
                Ok(restored) => {
                    error!(
                        "Rolled back the last update after a fault in `{}` during its probation                          window ({restored} object(s) restored): {}",
                        fault.function, fault.report
                    );
                    self.fault_rollbacks += 1;
                    self.last_fault = Some(fault);
                }
                // Calls still running finish on the new code; the next
                // update retries.
                Err(RollbackError::Busy) => {}
                Err(why) => {
                    error!(
                        "The last update faulted in `{}` during its probation window, but it                          cannot be rolled back ({why}); it stays.",
                        fault.function
                    );
                    self.last_fault = Some(fault);
                    self.probation = None;
                }
            }
        } else if window.expired() {
            info!("The last update's probation window ended without a fault: committing it.");
            self.commit_update();
        }
    }

    /// The fault that last rolled an update back (see
    /// [`RuntimeBuilder::update_probation`]).
    pub fn last_fault(&self) -> Option<&Fault> {
        self.last_fault.as_ref()
    }

    /// How many updates a fault during their probation window rolled back.
    pub fn fault_rollbacks(&self) -> u64 {
        self.fault_rollbacks
    }

    /// Whether the last swap is still on probation.
    pub fn on_probation(&self) -> bool {
        self.probation.is_some()
    }

    /// Sets the probation window of later swaps (see
    /// [`RuntimeBuilder::update_probation`]); `None` turns it off. A window
    /// implies keeping swaps reversible.
    pub fn set_update_probation(&mut self, window: Option<Probation>) {
        self.update_probation = window;
        if window.is_some() {
            self.update_rollback = true;
        }
    }

    /// Makes the last swap final: from now on it cannot be rolled back. The
    /// replaced libraries, tables and old payloads are released as soon as
    /// no Codira code runs anywhere in the process (the safepoint is
    /// process-wide, so another runtime's threads count): now if possible,
    /// otherwise by a later commit or the next swap. A no-op when nothing is
    /// pending.
    pub fn commit_update(&mut self) {
        self.probation = None;
        if let Some(pending) = self.pending_rollback.take() {
            self.committed = Some(pending);
        }
        if self.committed.is_none() {
            return;
        }
        // Releasing old payloads and unloading the old libraries must not
        // race with running code either.
        let released = gc::safepoint::exclusive(|| self.commit_update_in_stop());
        if released.is_none() {
            debug!("Deferring the release of a committed update: Codira code is running.");
        }
    }

    /// Releases what a pending or committed swap kept; the world is stopped.
    fn commit_update_in_stop(&mut self) {
        let pending = self.pending_rollback.take().is_some();
        let committed = self.committed.take().is_some();
        if pending || committed {
            self.gc.commit_update();
        }
    }

    /// Records a refused update; the process stays on the old version.
    fn refuse_update(&mut self, reasons: Vec<String>) {
        for reason in &reasons {
            error!("Refusing the update: {reason}");
        }
        self.assemblies_to_relink.clear();
        self.relink_deferred = false;
        self.last_update_refusal = Some(reasons);
        self.update_decisions += 1;
    }

    /// How many updates were decided under
    /// [`UpdatePolicy::RequireCertificate`], admitted or refused: a host
    /// that deployed a library waits for this to grow, then reads
    /// [`Runtime::last_update_refusal`].
    pub fn update_decisions(&self) -> u64 {
        self.update_decisions
    }

    /// Why the last update was refused under
    /// [`UpdatePolicy::RequireCertificate`], or `None` when the last
    /// gated update was admitted (or none was refused yet).
    pub fn last_update_refusal(&self) -> Option<&[String]> {
        self.last_update_refusal.as_deref()
    }

    /// Returns a shared reference to the runtime's garbage collector.
    ///
    /// We cannot return an `Arc` here, because the lifetime of data contained
    /// in `GarbageCollector` is dependent on the `Runtime`.
    pub fn gc(&self) -> &GarbageCollector {
        self.gc.as_ref()
    }

    /// What the region arenas of `@region` functions did: regions opened
    /// and closed, the objects and bytes allocated in them, and the chunks
    /// registered with the collector now.
    pub fn region_stats(&self) -> gc::RegionStats {
        self.gc.region_stats()
    }

    /// Collects all memory that is no longer referenced by rooted objects or
    /// by a thread running Codira code, and returns what was reclaimed once
    /// the collection is done.
    ///
    /// Safe to call from any thread, including while other threads run
    /// Codira code: the collection asks every such thread to stop at its
    /// next safepoint (an allocation, or a blocking runtime call such as a
    /// channel operation or a scope join), scans their stacks
    /// conservatively, collects and resumes them. It therefore waits for the
    /// longest stretch of Codira code that neither allocates nor blocks.
    /// Called from a host function that Codira code called, it scans the
    /// calling thread's Codira frames too.
    ///
    /// It is fair to Codira code: when another thread is inside Codira code,
    /// it first waits (parked) until that code has run for the
    /// [`GcPolicy`]'s mutator window since the previous collection, so a host
    /// thread calling it in a loop cannot starve Codira threads; and a call
    /// is folded into a collection another thread starts after it.
    /// [`Runtime::request_collection`] asks without waiting.
    pub fn collect_blocking(&self) -> Result<CollectionReport, CollectRefused> {
        self.gc.collect_blocking()
    }

    /// Asks for a collection and returns at once: `true` if this call queued
    /// a request, `false` if one was already pending (requests coalesce).
    /// The collection runs on a thread of the collector's own once Codira
    /// code has had its mutator window (see
    /// [`Runtime::collect_blocking`]); [`RuntimeStats::collections`] counts
    /// the requests served.
    pub fn request_collection(&self) -> bool {
        self.gc.request_collection()
    }

    /// Returns the statistics of the garbage-collected heap: its size now
    /// and at its peak, the bytes and objects allocated, collections by
    /// cause, what they reclaimed, the time spent with the world stopped and
    /// the pause distribution. Counting is always on; it costs two
    /// thread-local counter updates per allocation and a few clock readings
    /// per collection.
    pub fn stats(&self) -> RuntimeStats {
        self.gc.heap_stats()
    }

    /// Returns the fuel left for fuel-instrumented code, or `None` if it is
    /// unlimited. Each function entry and loop iteration of instrumented code
    /// costs one unit; with several threads running instrumented code the
    /// count is approximate.
    pub fn fuel_remaining(&self) -> Option<u64> {
        self.fuel.remaining()
    }

    /// Returns true if any loaded assembly was built with fuel
    /// instrumentation, i.e. if [`Runtime::fuel_remaining`] meters anything.
    pub fn is_fuel_instrumented(&self) -> bool {
        self.assemblies.values().any(Assembly::is_fuel_instrumented)
    }

    /// Sets the fuel left for fuel-instrumented code (`None`: unlimited).
    pub fn set_fuel(&self, fuel: Option<u64>) {
        self.fuel.set(fuel);
    }

    /// Writes every object of the GC heap -- types, contents, references and
    /// root counts -- to `path`, so [`Runtime::restore_heap`] can rebuild it
    /// in a runtime that loaded the same assembly, in this process or
    /// another. Returns the number of objects written.
    ///
    /// Like a collection, this stops the world while it reads the heap, so
    /// the snapshot is consistent. Objects whose types hold raw pointers
    /// cannot be saved.
    pub fn save_heap(&self, path: impl AsRef<Path>) -> Result<usize, gc::SnapshotError> {
        let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
        self.gc.write_snapshot(&mut file)
    }

    /// Rebuilds the objects of a snapshot written by [`Runtime::save_heap`]
    /// in this runtime's heap, resolving types by GUID through the loaded
    /// assemblies (a type whose layout changed is refused). Returns a
    /// [`RootedStruct`] for every struct that was rooted when the snapshot
    /// was taken, in snapshot order; that is how the host gets its state
    /// back. Rooted arrays come back rooted with their original root counts.
    pub fn restore_heap(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<Vec<RootedStruct>, gc::SnapshotError> {
        let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
        let restored = self.gc.read_snapshot(&mut file, |guid| {
            self.type_table
                .find_type_info_by_id(&abi::TypeId::Concrete(*guid))
        })?;
        let mut roots = Vec::new();
        for (handle, count) in restored.roots {
            if self.gc.ptr_type(handle).is_struct() {
                // Hand the root over to a `RootedStruct`.
                roots.push(RootedStruct::new(&self.gc, adt::RawStruct(handle)));
                for _ in 0..count {
                    self.gc.unroot(handle);
                }
            }
        }
        Ok(roots)
    }

    /// Returns statistics about the garbage collector.
    pub fn gc_stats(&self) -> gc::Stats {
        self.gc.stats()
    }

    /// Constructs an array with a predefined element type.
    pub fn construct_typed_array<
        't,
        T: 't + Marshal<'t> + ArgumentReflection,
        I: IntoIterator<Item = T>,
    >(
        &'t self,
        element_type: &Type,
        iter: I,
    ) -> ArrayRef<'t, T>
    where
        I::IntoIter: ExactSizeIterator,
    {
        let iter = iter.into_iter();
        let array_type = element_type.array_type();
        let array_capacity = iter
            .size_hint()
            .1
            .expect("iterator doesn't return upper bound");
        let mut array_handle = self.gc.alloc_array(&array_type, array_capacity);

        let mut element_ptr = array_handle.data().as_ptr();
        let element_stride = array_handle.element_stride();
        let mut size = 0;
        for (idx, element) in iter.enumerate() {
            debug_assert!(
                idx < array_capacity,
                "looks like the size_hint was not properly implemented"
            );
            assert_eq!(&element.type_info(self), element_type);

            // Safety: the element_ptr came from NonNull and is only moved
            // forward.
            T::marshal_to_ptr(
                element,
                unsafe { NonNull::new_unchecked(element_ptr).cast() },
                element_type,
            );

            // Safety: we trust the element stride
            element_ptr = unsafe { element_ptr.add(element_stride) };

            // Count the number of elements written
            size = idx + 1;
        }

        // Safety: we just initialized all the elements, so this operation is
        // safe.
        unsafe {
            array_handle.set_length(size);
        }

        ArrayRef::new(RawArray(array_handle.as_raw()), self)
    }

    /// Constructs an array from an iterator
    pub fn construct_array<'t, T: 't + Marshal<'t> + HasStaticType, I: IntoIterator<Item = T>>(
        &'t self,
        iter: I,
    ) -> ArrayRef<'t, T>
    where
        I::IntoIter: ExactSizeIterator,
    {
        let iter = iter.into_iter();
        let element_type = T::type_info();
        let array_type = element_type.array_type();
        let array_capacity = iter
            .size_hint()
            .1
            .expect("iterator doesn't return upper bound");
        let mut array_handle = self.gc.alloc_array(&array_type, array_capacity);

        let mut element_ptr = array_handle.data().as_ptr();
        let element_stride = array_handle.element_stride();
        let mut size = 0;
        for (idx, element) in iter.enumerate() {
            debug_assert!(
                idx < array_capacity,
                "looks like the size_hint was not properly implemented"
            );

            // Safety: the element_ptr came from NonNull and is only moved
            // forward.
            T::marshal_to_ptr(
                element,
                unsafe { NonNull::new_unchecked(element_ptr).cast() },
                element_type,
            );

            // Safety: we trust the element stride
            element_ptr = unsafe { element_ptr.add(element_stride) };

            // Count the number of elements written
            size = idx + 1;
        }

        // Safety: we just initialized all the elements, so this operation is
        // safe.
        unsafe {
            array_handle.set_length(size);
        }

        ArrayRef::new(RawArray(array_handle.as_raw()), self)
    }
}

/// Returns whether `path` is the lockfile the compiler holds while it writes
/// its assemblies.
///
/// A path without a final component (a root, or one ending in `..`) is not a
/// lockfile. This used to `expect` a file name, so such a path in an event
/// would have panicked.
fn is_lockfile(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == LOCKFILE_NAME)
}

/// Processes every filesystem event that is queued on `watcher_rx`, recording
/// changed assemblies in `assemblies_to_relink`. Returns `true` if the compiler
/// released its lockfile, which is what triggers a relink.
///
/// This is a free function over the parts of the [`Runtime`] it needs, so that
/// it can be tested with hand-made events instead of real filesystem activity.
///
/// Nothing a filesystem can report is allowed to panic here or to hold back
/// another event:
///
/// * The queue was drained with `while let Ok(Ok(event))`, which also stopped
///   at the first *error* the watcher reported. The error itself was discarded
///   without a trace and everything queued behind it was left for a later call,
///   so a lockfile removal behind an error did not trigger its relink in the
///   `update` that should have seen it.
/// * A path was canonicalized with a panic as its failure mode, but an event
///   only says that a file existed when the event was raised. The compiler's
///   output directory has short-lived files in it, and one that is gone by the
///   time its event is handled took the whole host down.
/// * A rename was `expect`ed to carry a tracker, which not every event does.
fn drain_watcher_events(
    watcher_rx: &Receiver<notify::Result<Event>>,
    renamed_files: &mut HashMap<usize, PathBuf>,
    assemblies_to_relink: &mut BTreeMap<PathBuf, PathBuf>,
) -> bool {
    let mut requires_relink = false;

    // `try_recv` fails once the queue is empty. It also fails if the sender is
    // gone, but that is owned by the watcher, which lives as long as the
    // receiver does; either way there is nothing left to process.
    while let Ok(event) = watcher_rx.try_recv() {
        let event = match event {
            Ok(event) => event,
            Err(e) => {
                error!("The filesystem watcher reported an error: {e}");
                continue;
            }
        };

        for path in event.paths {
            // The compiler writes a library to a temporary file and renames
            // it onto its path; the temporary file is never an assembly.
            if path
                .extension()
                .is_some_and(|extension| extension == abi::OUTPUT_TEMP_EXTENSION)
            {
                continue;
            }
            // An update certificate beside a library is not a library.
            if path.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .ends_with(update_gate::CERTIFICATE_SUFFIX)
            }) {
                continue;
            }
            if is_lockfile(&path) {
                match event.kind {
                    EventKind::Create(_) => debug!("Lockfile created"),
                    EventKind::Remove(_) => {
                        debug!("Lockfile deleted");

                        requires_relink = true;
                    }
                    _ => (),
                }
            } else {
                let path = match path.canonicalize() {
                    Ok(path) => path,
                    Err(e) => {
                        // The file no longer exists, so there is nothing that
                        // could be loaded from it either.
                        debug!(
                            "Ignoring a filesystem event for {}: {e}",
                            path.to_string_lossy()
                        );
                        continue;
                    }
                };

                match event.kind {
                    EventKind::Modify(ModifyKind::Name(mode)) => {
                        let tracker = event.attrs.tracker();
                        let source = tracker.and_then(|tracker| renamed_files.remove(&tracker));
                        match (source, mode, tracker) {
                            (Some(old_path), _, _) => {
                                assemblies_to_relink.insert(old_path, path);
                                // on_file_changed(self, &old_path, &path);
                            }
                            // Something was renamed onto this path from a
                            // file that is not tracked: the compiler writes
                            // a library to a temporary file and renames it
                            // over the old one, and the temporary file is
                            // gone by the time its event is handled. The
                            // file at this path has new contents. Platforms
                            // that report no tracker (Windows) always end up
                            // here.
                            (None, RenameMode::To, _) => {
                                assemblies_to_relink.insert(path.clone(), path);
                            }
                            (None, _, Some(tracker)) => {
                                renamed_files.insert(tracker, path);
                            }
                            // Without a tracker the two halves of a rename
                            // cannot be matched up. macOS's FSEvents reports
                            // every rename so, as `RenameMode::Any` for each
                            // path, the compiler's rename of a new library
                            // onto its path included. The path exists (it was
                            // just canonicalized), so whatever was renamed
                            // onto it, the file there has new contents, as in
                            // the `To` case. The other half, the temporary
                            // file, is gone or skipped above.
                            (None, _, None) => {
                                assemblies_to_relink.insert(path.clone(), path);
                            }
                        }
                    }
                    EventKind::Modify(_) => {
                        // TODO: don't overwrite existing
                        assemblies_to_relink.insert(path.clone(), path);
                    }
                    _ => (),
                }
            }
        }
    }

    requires_relink
}

/// An error that might occur when calling a codira function from Rust.
pub struct InvokeErr<'name, T> {
    msg: String,
    function_name: &'name str,
    /// `None` after a fault: the call consumed them.
    arguments: Option<T>,
    fault: Option<Fault>,
}

impl<T> InvokeErr<'_, T> {
    /// The fault that ended the call, when a panic in code the last update
    /// replaced ended it during the update's probation window. Such a call
    /// is not retried.
    pub fn fault(&self) -> Option<&Fault> {
        self.fault.as_ref()
    }
}

impl<T> Debug for InvokeErr<'_, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}

impl<T> Display for InvokeErr<'_, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}

impl<T: InvokeArgs> InvokeErr<'_, T> {
    /// Retries a function invocation once, resulting in a potentially
    /// successful invocation.
    // FIXME: `unwrap_or_else` does not compile for `StructRef`, due to
    // https://doc.rust-lang.org/nomicon/lifetime-mismatch.html#improperly-reduced-borrows
    pub fn retry<'r, 'o, Output>(self, runtime: &'r mut Runtime) -> Result<Output, Self>
    where
        Output: 'o + ReturnTypeReflection + Marshal<'o>,
        'r: 'o,
    {
        // Safety: The output of `retry_impl` is guaranteed to only contain a
        // shared reference.
        unsafe { self.retry_impl(runtime) }
    }

    /// Retries the function invocation until it succeeds, resulting in an
    /// output.
    // FIXME: `unwrap_or_else` does not compile for `StructRef`, due to
    // https://doc.rust-lang.org/nomicon/lifetime-mismatch.html#improperly-reduced-borrows
    pub fn wait<'r, 'o, Output>(mut self, runtime: &'r mut Runtime) -> Output
    where
        Output: 'o + ReturnTypeReflection + Marshal<'o>,
        'r: 'o,
    {
        if let Some(fault) = &self.fault {
            panic!("a call that faulted is not retried: {}", fault.report);
        }
        loop {
            self = match unsafe { self.retry_impl(runtime) } {
                Ok(output) => return output,
                Err(e) => e,
            };
        }
    }

    /// Inner implementation that retries a function invocation once, resulting
    /// in a potentially successful invocation. This is a workaround for:
    /// <https://doc.rust-lang.org/nomicon/lifetime-mismatch.html>
    ///
    /// # Safety
    ///
    /// When calling this function, you have to guarantee that `runtime` can be
    /// dereferenced and is valid for `'o`. The `Output` value can only
    /// contain a shared borrow of `runtime`.
    unsafe fn retry_impl<'o, Output>(self, runtime: *mut Runtime) -> Result<Output, Self>
    where
        Output: 'o + ReturnTypeReflection + Marshal<'o>,
    {
        // Safety: Guaranteed by the caller to be valid to dereference.
        let runtime = &mut *runtime;

        if self.fault.is_some() {
            return Err(self);
        }
        eprintln!("{}", self.msg);
        while !runtime.update() {
            // Wait until there has been an update that might fix the error
        }

        let arguments = self.arguments.expect("only a fault consumes the arguments");
        runtime.invoke(self.function_name, arguments)
    }
}

/// A trait that handles calling a certain function with a set of arguments.
/// This trait is implemented for tuples up to and including 20 elements.
pub trait InvokeArgs {
    /// Determines whether the specified function can be called with these
    /// arguments
    fn can_invoke(&self, runtime: &Runtime, signature: &FunctionSignature) -> Result<(), String>;

    /// Calls the specified function with these function arguments
    ///
    /// # Safety
    ///
    /// The `fn_ptr` is cast and invoked which might result in undefined
    /// behavior.
    unsafe fn invoke<ReturnType>(self, fn_ptr: *const c_void) -> ReturnType;
}

// Implement `InvokeTraits` for tuples up to and including 20 elements
seq_macro::seq!(N in 0..=20 {#(
seq_macro::seq!(I in 0..N {
    #[allow(clippy::extra_unused_lifetimes)]
    impl<'arg, #(T~I: ArgumentReflection + Marshal<'arg>,)*> InvokeArgs for (#(T~I,)*) {
        #[allow(unused_variables)]
        fn can_invoke(&self, runtime: &Runtime, signature: &FunctionSignature) -> Result<(), String> {
            let arg_types = &signature.arg_types;

            // Ensure the number of arguments match
            #[allow(clippy::len_zero)]
            if N != arg_types.len() {
                return Err(format!("Invalid argument count. Expected {} arguments, got {}", arg_types.len(), N))
            }

            #(
            if arg_types[I] != self.I.type_info(runtime) {
                return Err(format!(
                    "Invalid argument type at index {}. Expected: {}. Found: {}.",
                    I,
                    self.I.type_info(runtime).name(),
                    arg_types[I].name(),
                ));
            }
            )*

            Ok(())
        }

        unsafe fn invoke<ReturnType>(self, fn_ptr: *const c_void) -> ReturnType {
            #[allow(clippy::type_complexity)]
            let function: fn(#(T~I::CodiraType,)*) -> ReturnType = core::mem::transmute(fn_ptr);
            #(let a~I = self.I.marshal_into();)*
            domain::compiled_code_starts();
            function(#(a~I,)*)
        }
    }
});
)*});

impl Runtime {
    /// The function `function_name`, once its signature is checked against
    /// the arguments and the return type.
    fn resolve<'name, ReturnType: ReturnTypeReflection, ArgTypes: InvokeArgs>(
        &self,
        function_name: &'name str,
        arguments: ArgTypes,
    ) -> Result<(Arc<FunctionDefinition>, ArgTypes), InvokeErr<'name, ArgTypes>> {
        // Get the function information from the runtime
        let function_info = match self.get_function_definition(function_name).ok_or_else(|| {
            format!("failed to obtain function '{function_name}', no such function exists.")
        }) {
            Ok(function_info) => function_info,
            Err(msg) => {
                // Runtime-provided functions (`codira.print_str`, ...) are
                // not something a caller could have meant to invoke.
                let available_names = self
                    .dispatch_table
                    .get_fn_names()
                    .filter(|name| !name.contains('.'));
                let suggested_name =
                    Self::find_best_match_for_fn_name(function_name, available_names, None);

                let suggested_message = suggested_name.map_or_else(
                    || msg.clone(),
                    |name| format!("{msg} There is a function with a similar name: {name}"),
                );

                return Err(InvokeErr {
                    msg: suggested_message,
                    function_name,
                    arguments: Some(arguments),
                    fault: None,
                });
            }
        };

        // Validate the arguments
        match arguments.can_invoke(self, &function_info.prototype.signature) {
            Ok(_) => {}
            Err(msg) => {
                return Err(InvokeErr {
                    msg,
                    function_name,
                    arguments: Some(arguments),
                    fault: None,
                })
            }
        };

        // Validate the return type
        if !ReturnType::accepts_type(&function_info.prototype.signature.return_type) {
            return Err(InvokeErr {
                msg: format!(
                    "unexpected return type, got '{}', expected '{}",
                    function_info.prototype.signature.return_type.name(),
                    ReturnType::type_hint()
                ),
                function_name,
                arguments: Some(arguments),
                fault: None,
            });
        }

        Ok((function_info, arguments))
    }

    /// Invokes the Codira function called `function_name` with the specified
    /// `arguments`.
    pub fn invoke<
        'runtime,
        'ret,
        'name,
        ReturnType: ReturnTypeReflection + Marshal<'ret> + 'ret,
        ArgTypes: InvokeArgs,
    >(
        &'runtime self,
        function_name: &'name str,
        arguments: ArgTypes,
    ) -> Result<ReturnType, InvokeErr<'name, ArgTypes>>
    where
        'runtime: 'ret,
    {
        let (function_info, arguments) =
            self.resolve::<ReturnType, ArgTypes>(function_name, arguments)?;

        // The thread runs Codira code until the result is marshalled: a
        // collection on another thread scans its stack meanwhile.
        let window = self.probation.clone();
        if let Some(fault) = window.as_ref().and_then(|w| w.faulted()) {
            return Err(InvokeErr {
                msg: format!(
                    "refused: the last update faulted in `{}` during its probation window and is \
                     rolled back at the next update",
                    fault.function
                ),
                function_name,
                arguments: Some(arguments),
                fault: None,
            });
        }
        let _guard = enter_codira();
        match window.filter(|w| w.admit_call()) {
            None => {
                let result: ReturnType::CodiraType =
                    unsafe { arguments.invoke(function_info.fn_ptr) };
                Ok(Marshal::marshal_from(result, self))
            }
            Some(window) => {
                let fn_ptr = function_info.fn_ptr;
                let mut result: Option<ReturnType::CodiraType> = None;
                let slot = &mut result;
                // The closure holds the arguments and a reference: nothing
                // a fault's jump past it must drop.
                let guarded = unsafe {
                    probation::guarded(&window, move || {
                        *slot = Some(arguments.invoke(fn_ptr));
                    })
                };
                match guarded {
                    Ok(()) => Ok(Marshal::marshal_from(
                        result.expect("a guarded call that returned has a result"),
                        self,
                    )),
                    Err(fault) => Err(InvokeErr {
                        msg: format!(
                            "`{function_name}` faulted in `{}`, which the last update replaced, \
                             during the update's probation window ({}); the update is rolled \
                             back at the next update",
                            fault.function, fault.report
                        ),
                        function_name,
                        arguments: None,
                        fault: Some(fault),
                    }),
                }
            }
        }
    }

    /// [`Runtime::invoke`] in a fault domain: a panic, running out of memory,
    /// a stack overflow, a passed deadline or a cancellation ends the call
    /// with an error whose [`InvokeErr::fault`] says which, and the process
    /// goes on. See [`Limits`] and [`domain`] for what each needs.
    ///
    /// What the call did before it ended stays done, objects it was changing
    /// included, and a lock it held stays held. A panic in a task the call
    /// spawned on another thread still ends the process. On Windows the call
    /// is refused: no guard exists there yet.
    pub fn invoke_contained<
        'runtime,
        'ret,
        'name,
        ReturnType: ReturnTypeReflection + Marshal<'ret> + 'ret,
        ArgTypes: InvokeArgs,
    >(
        &'runtime self,
        function_name: &'name str,
        arguments: ArgTypes,
        limits: &Limits,
    ) -> Result<ReturnType, InvokeErr<'name, ArgTypes>>
    where
        'runtime: 'ret,
    {
        let refuse = |msg: String, arguments| InvokeErr {
            msg,
            function_name,
            arguments: Some(arguments),
            fault: None,
        };
        if !cfg!(unix) {
            return Err(refuse(
                "contained calls are not available on this platform".to_string(),
                arguments,
            ));
        }
        if limits.stack.is_some() && !domain::STACK_CONTAINED {
            return Err(refuse(
                "a stack limit needs Linux on x86-64 or AArch64".to_string(),
                arguments,
            ));
        }
        let (function_info, arguments) =
            self.resolve::<ReturnType, ArgTypes>(function_name, arguments)?;
        self.run_contained(function_name, function_info.fn_ptr, arguments, limits)
    }

    #[cfg(unix)]
    fn run_contained<'runtime, 'ret, 'name, ReturnType, ArgTypes>(
        &'runtime self,
        function_name: &'name str,
        fn_ptr: *const std::ffi::c_void,
        arguments: ArgTypes,
        limits: &Limits,
    ) -> Result<ReturnType, InvokeErr<'name, ArgTypes>>
    where
        'runtime: 'ret,
        ReturnType: ReturnTypeReflection + Marshal<'ret> + 'ret,
        ArgTypes: InvokeArgs,
    {
        /// Moves a value to the call's thread and back.
        struct Carried<T>(T);
        // Safety: the thread that owns the value waits, running nothing,
        // until the call's thread is done with it.
        unsafe impl<T> Send for Carried<T> {}
        impl<T> Carried<T> {
            fn take(self) -> T {
                self.0
            }
        }

        let run = move |ended: &std::sync::atomic::AtomicU8, zone| {
            let _guard = enter_codira();
            let mut result: Option<ReturnType::CodiraType> = None;
            let slot = &mut result;
            let fuel = self.fuel.value();
            // Safety: the closure holds the arguments and a reference.
            let outcome = unsafe {
                domain::contained(ended, zone, move || {
                    *slot = Some(arguments.invoke(fn_ptr));
                })
            };
            if matches!(&outcome, Err(ended) if ended.in_budget) {
                self.fuel.put_back(fuel);
            }
            outcome.map(|()| {
                let result = result.expect("a call that returned has a result");
                ReturnType::marshal_from(result, self)
            })
        };
        let outcome = if limits.supervised() {
            let run = Carried(run);
            domain::supervise(limits, move |ended, zone| Carried(run.take()(ended, zone)))
                .map(Carried::take)
        } else {
            Ok(run(&std::sync::atomic::AtomicU8::new(0), (0, 0)))
        };
        let failed = |msg, fault| InvokeErr {
            msg,
            function_name,
            arguments: None,
            fault,
        };
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(domain::Ended { kind, report, .. })) => {
                let report = if report.is_empty() {
                    kind.describe().to_string()
                } else {
                    report
                };
                Err(failed(
                    format!("`{function_name}` faulted: {report}"),
                    Some(Fault {
                        kind,
                        function: function_name.to_string(),
                        report,
                    }),
                ))
            }
            Err(error) => Err(failed(
                format!("could not start a thread for `{function_name}`: {error}"),
                None,
            )),
        }
    }

    #[cfg(not(unix))]
    fn run_contained<'runtime, 'ret, 'name, ReturnType, ArgTypes>(
        &'runtime self,
        _function_name: &'name str,
        _fn_ptr: *const std::ffi::c_void,
        _arguments: ArgTypes,
        _limits: &Limits,
    ) -> Result<ReturnType, InvokeErr<'name, ArgTypes>>
    where
        'runtime: 'ret,
        ReturnType: ReturnTypeReflection + Marshal<'ret> + 'ret,
        ArgTypes: InvokeArgs,
    {
        unreachable!("refused in `invoke_contained`")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fs,
        path::{Path, PathBuf},
        sync::mpsc::channel,
    };

    use codira_project::LOCKFILE_NAME;
    use notify::{
        event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode},
        Event, EventKind,
    };

    use crate::drain_watcher_events;

    /// What `drain_watcher_events` leaves behind for a queue of events.
    struct Drained {
        requires_relink: bool,
        renamed_files: HashMap<usize, PathBuf>,
        assemblies_to_relink: BTreeMap<PathBuf, PathBuf>,
        /// Whether every queued event was taken off the queue.
        queue_is_empty: bool,
    }

    fn drain(events: Vec<notify::Result<Event>>) -> Drained {
        let (tx, rx) = channel();
        for event in events {
            tx.send(event).unwrap();
        }

        let mut renamed_files = HashMap::new();
        let mut assemblies_to_relink = BTreeMap::new();
        let requires_relink =
            drain_watcher_events(&rx, &mut renamed_files, &mut assemblies_to_relink);

        Drained {
            requires_relink,
            renamed_files,
            assemblies_to_relink,
            queue_is_empty: rx.try_recv().is_err(),
        }
    }

    fn modified(path: &Path) -> Event {
        Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(path.into())
    }

    fn renamed(path: &Path, mode: RenameMode) -> Event {
        Event::new(EventKind::Modify(ModifyKind::Name(mode))).add_path(path.into())
    }

    fn lockfile_removed(dir: &Path) -> Event {
        Event::new(EventKind::Remove(RemoveKind::File)).add_path(dir.join(LOCKFILE_NAME))
    }

    /// Creates a file in `dir`. Returns the path an event would report for it
    /// and the canonical path the runtime tracks it by.
    fn existing_file(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
        let path = dir.join(name);
        fs::write(&path, []).unwrap();
        let canonical = path.canonicalize().unwrap();
        (path, canonical)
    }

    #[test]
    fn modified_assembly_and_released_lockfile_require_relink() {
        let dir = tempfile::tempdir().unwrap();
        let (path, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![Ok(modified(&path)), Ok(lockfile_removed(dir.path()))]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(canonical.clone(), canonical)])
        );
    }

    #[test]
    fn lockfile_creation_does_not_require_relink() {
        let dir = tempfile::tempdir().unwrap();
        let lockfile = dir.path().join(LOCKFILE_NAME);

        let drained = drain(vec![Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(lockfile)
        )]);

        assert!(!drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert!(drained.assemblies_to_relink.is_empty());
    }

    /// An error used to end the drain: the lockfile removal behind it stayed on
    /// the queue, and the `update` that should have relinked did not.
    #[test]
    fn error_event_does_not_stop_draining() {
        let dir = tempfile::tempdir().unwrap();
        let (path, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![
            Err(notify::Error::generic("first")),
            Ok(modified(&path)),
            Err(notify::Error::generic("second")),
            Ok(lockfile_removed(dir.path())),
            Err(notify::Error::generic("third")),
        ]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(canonical.clone(), canonical)])
        );
    }

    /// Canonicalizing the path of a file that is already gone used to panic.
    #[test]
    fn vanished_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let vanished = dir.path().join("vanished.codiralib");
        let (path, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![
            Ok(modified(&vanished)),
            // One event can name several paths; one of them being gone must
            // not cost the others.
            Ok(modified(&vanished).add_path(path)),
            Ok(renamed(&vanished, RenameMode::From).set_tracker(1)),
            Ok(lockfile_removed(dir.path())),
        ]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert!(drained.renamed_files.is_empty());
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(canonical.clone(), canonical)])
        );
    }

    /// A rename event without a tracker used to panic. Its destination is
    /// still a file that changed, and a source that is not a file of ours
    /// cannot be told apart from the compiler's temporary file.
    #[test]
    fn rename_onto_a_path_without_tracker_is_a_change_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let (untracked, untracked_canonical) = existing_file(dir.path(), "untracked.codiralib");
        let (path, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![
            Ok(renamed(&untracked, RenameMode::To)),
            Ok(renamed(&path, RenameMode::From)),
            Ok(modified(&path)),
        ]);

        assert!(!drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert!(drained.renamed_files.is_empty());
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([
                (untracked_canonical.clone(), untracked_canonical),
                (canonical.clone(), canonical)
            ])
        );
    }

    /// Two rename events that share a tracker are the two halves of one
    /// rename, and that pairing is not what the fixes above were about.
    #[test]
    fn tracked_rename_maps_old_path_to_new_path() {
        let dir = tempfile::tempdir().unwrap();
        let (old, old_canonical) = existing_file(dir.path(), "old.codiralib");
        let (new, new_canonical) = existing_file(dir.path(), "new.codiralib");

        let drained = drain(vec![
            Ok(renamed(&old, RenameMode::From).set_tracker(7)),
            Ok(renamed(&new, RenameMode::To).set_tracker(7)),
        ]);

        assert!(drained.queue_is_empty);
        assert!(drained.renamed_files.is_empty());
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(old_canonical, new_canonical)])
        );
    }

    /// The compiler writes a library to a temporary file and renames it onto
    /// its path. The first half of that rename names a file that is already
    /// gone; the second half is the library changing.
    #[test]
    fn rename_onto_an_assembly_is_a_change_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(format!(
            ".mod.codiralib.1.{}",
            codira_abi::OUTPUT_TEMP_EXTENSION
        ));
        let (new, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![
            Ok(modified(&temp)),
            Ok(renamed(&temp, RenameMode::From).set_tracker(3)),
            Ok(renamed(&new, RenameMode::To).set_tracker(3)),
            Ok(lockfile_removed(dir.path())),
        ]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert!(drained.renamed_files.is_empty());
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(canonical.clone(), canonical)])
        );
    }

    /// The same rename as the platform reports it on Windows: no trackers.
    #[test]
    fn rename_onto_an_assembly_without_trackers_is_a_change_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(format!(
            ".mod.codiralib.1.{}",
            codira_abi::OUTPUT_TEMP_EXTENSION
        ));
        let (new, canonical) = existing_file(dir.path(), "mod.codiralib");

        let drained = drain(vec![
            Ok(renamed(&temp, RenameMode::From)),
            Ok(renamed(&new, RenameMode::To)),
            Ok(lockfile_removed(dir.path())),
        ]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert_eq!(
            drained.assemblies_to_relink,
            BTreeMap::from([(canonical.clone(), canonical)])
        );
    }

    /// While the compiler is still writing its temporary file, events about
    /// the file itself must not make the runtime try to load it.
    #[test]
    fn an_update_certificate_is_never_an_assembly() {
        let dir = tempfile::tempdir().unwrap();
        let (library, canonical) = existing_file(dir.path(), "mod.codiralib");
        let (certificate, _) = existing_file(dir.path(), "mod.codiralib.update.json");
        let drained = drain(vec![Ok(modified(&certificate)), Ok(modified(&library))]);
        assert_eq!(drained.assemblies_to_relink.len(), 1);
        assert!(drained.assemblies_to_relink.contains_key(&canonical));
    }

    #[test]
    fn compiler_temporary_files_are_never_assemblies() {
        let dir = tempfile::tempdir().unwrap();
        let (temp, _) = existing_file(
            dir.path(),
            &format!(".mod.codiralib.1.{}", codira_abi::OUTPUT_TEMP_EXTENSION),
        );

        let drained = drain(vec![Ok(modified(&temp)), Ok(lockfile_removed(dir.path()))]);

        assert!(drained.requires_relink);
        assert!(drained.assemblies_to_relink.is_empty());
    }

    /// A path without a final component used to panic when it was compared to
    /// the lockfile's name.
    #[test]
    fn path_without_file_name_is_not_a_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("..");

        let drained = drain(vec![
            Ok(Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(parent)),
            Ok(lockfile_removed(dir.path())),
        ]);

        assert!(drained.requires_relink);
        assert!(drained.queue_is_empty);
        assert!(drained.assemblies_to_relink.is_empty());
    }
}
