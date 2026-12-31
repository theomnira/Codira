//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The probation window of a swap ([`Probation`]): for a number of calls or a
//!   span of time after an update, a panic in a function the update replaced
//!   does not end the process. The faulting call fails, and the runtime rolls
//!   the update back at its next [`crate::Runtime::update`].
//! - The guarded call ([`guarded`]) and the decision, taken at the panic, of
//!   whether it escapes to the guard ([`codira_fault_escapes`]).
//!
//! # What happens to a faulting call
//!
//! A panic does not unwind (see `builtins::report_panic`). During the
//! window, every call the host makes through [`crate::Runtime::invoke`]
//! runs behind a `sigsetjmp` (`native/fault_guard.c`). The runtime's panic
//! entry points take their return address -- inside the Codira function
//! that panicked -- and look it up among the function starts the dispatch
//! table knows: the nearest one at or below it names the function (code the
//! table does not list, such as a closure, counts as the function before
//! it). If that function is one the update replaced, the panic is reported
//! as usual and the guard's `siglongjmp` abandons the Codira frames of the
//! call. The call returns an error marked as a fault and is not retried;
//! its arguments are not dropped, what it did before the panic stays done,
//! and memory its frames held for themselves is leaked. A panic anywhere
//! else (in a function the update did not replace, outside the window, or
//! on a thread that is not inside a guarded call) ends the process as it
//! always does.
//!
//! # What the jump skips
//!
//! The `siglongjmp` abandons every frame between the guard and the panic
//! without running anything in them. What that may leave behind, and how
//! each is handled:
//!
//! - *Rust frames.* Only the guard's thunk, the closure it runs and
//!   `InvokeArgs::invoke` lie between the guard and the first Codira frame;
//!   none owns anything with a destructor (a compile-time assertion on the
//!   closure; a hard rule for `InvokeArgs::invoke`). A Rust frame further up --
//!   runtime code that calls back into Codira code, such as a task run inline
//!   or a host mutator -- takes a mutator guard; a panic with more guards held
//!   than at the guard is not taken (it ends the process). Runtime builtins
//!   called from Codira code take their locks (allocator, collector, tables,
//!   the blocking-I/O pool, channel waits) and release them before they return,
//!   and none calls back into Codira code, so no such lock is held where a
//!   Codira frame can panic.
//! - *Thread-local runtime state* compiled code changes in pairs: the safepoint
//!   record (mode, guard depth, stack bound) and the head of the frame-record
//!   chain the collector scans (`safepoint::restore`), the `@budget` stack, the
//!   debug-format cycle stack, the `transact` marks, and the task and priority
//!   the thread runs. Each is saved when the guarded call starts and put back
//!   after the jump. Cascade keeps no per-thread state compiled code changes
//!   (its mutators and epoch slots belong to host code above the guard).
//! - *Tasks.* A task scope or group the call opened is ended before the jump,
//!   while the call's frames still exist (a task may borrow from them): its
//!   tasks are cancelled -- one not started never starts, one running sees
//!   `cancelled()` -- and joined, so a running task finishes on the code it
//!   runs, the new code. A panic inside such a task, on its own thread, is not
//!   guarded: it ends the process.
//! - *Transactions.* A transaction the call began and did not finish is aborted
//!   before the jump.
//! - *Memory* the call's frames held for themselves (frame and region
//!   allocations, handles they owned) is leaked.
//!
//! # What happens next
//!
//! From the fault on, calls through `invoke` are refused until the update
//! is rolled back, so no new call starts on the faulty code. The rollback
//! itself needs the world stopped with no Codira frame live (it is
//! [`crate::Runtime::rollback_update`]): calls already running on other
//! threads finish on the new code, and the next `update` that finds none
//! running rolls back. A window that ends without a fault commits the swap
//! at the next `update`.

#[cfg(unix)]
use std::{cell::RefCell, ffi::c_void};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use crate::domain::FaultKind;

/// How long a swap stays on probation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probation {
    /// The first this many calls through [`crate::Runtime::invoke`] after
    /// the swap.
    Calls(u64),
    /// Calls that start within this long after the swap.
    Duration(Duration),
}

/// What ended a call: a panic in replaced code during a probation window, or
/// any fault of a contained call (see [`crate::domain`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// What happened.
    pub kind: FaultKind,
    /// The function the panic was in; for a contained call, the function
    /// that was called.
    pub function: String,
    /// The panic or exhaustion report, as it would have been printed; for
    /// the other kinds, a description.
    pub report: String,
}

/// The probation window of the last swap.
pub(crate) struct Window {
    limit: Probation,
    started: Instant,
    calls: AtomicU64,
    /// Every function start the dispatch table knows, sorted, with the
    /// function's name and whether the update replaced it.
    #[cfg_attr(not(unix), allow(dead_code))]
    starts: Vec<(usize, String, bool)>,
    /// The first fault, if any.
    pub(crate) fault: Mutex<Option<Fault>>,
}

impl Window {
    pub(crate) fn new(limit: Probation, mut starts: Vec<(usize, String, bool)>) -> Window {
        starts.sort_by_key(|(start, _, _)| *start);
        Window {
            limit,
            started: Instant::now(),
            calls: AtomicU64::new(0),
            starts,
            fault: Mutex::new(None),
        }
    }

    /// Counts a call that is about to start; whether it is inside the
    /// window.
    pub(crate) fn admit_call(&self) -> bool {
        match self.limit {
            Probation::Calls(n) => self.calls.fetch_add(1, Ordering::SeqCst) < n,
            Probation::Duration(d) => self.started.elapsed() < d,
        }
    }

    /// Whether the window is over.
    pub(crate) fn expired(&self) -> bool {
        match self.limit {
            Probation::Calls(n) => self.calls.load(Ordering::SeqCst) >= n,
            Probation::Duration(d) => self.started.elapsed() >= d,
        }
    }

    pub(crate) fn faulted(&self) -> Option<Fault> {
        self.fault.lock().ok().and_then(|f| f.clone())
    }

    /// The replaced function `pc` is in, if it is in one.
    #[cfg(unix)]
    fn replaced_at(&self, pc: usize) -> Option<&str> {
        let idx = self.starts.partition_point(|(start, _, _)| *start <= pc);
        let (_, name, replaced) = self.starts.get(idx.checked_sub(1)?)?;
        replaced.then_some(name.as_str())
    }
}

/// The thread's runtime state when a guarded call starts: what a fault's
/// jump back to the guard must put back or end. See "What the jump skips"
/// in the module documentation.
#[cfg(unix)]
pub(crate) struct ThreadMark {
    /// Mutator mode and guard depth, stack bound, frame-record chain.
    pub(crate) safepoint: codira_memory::gc::safepoint::ThreadCheckpoint,
    /// Open task scopes and groups.
    pub(crate) tasks: usize,
    /// `transact` marks and open transactions.
    pub(crate) db: (usize, usize),
    /// Lazy cells being initialised.
    pub(crate) lazy: usize,
    /// Open `@region` arenas.
    regions: usize,
    /// `@budget` frames.
    pub(crate) budgets: usize,
    /// Debug forms in progress.
    debug: usize,
}

#[cfg(unix)]
impl ThreadMark {
    pub(crate) fn save() -> ThreadMark {
        ThreadMark {
            safepoint: codira_memory::gc::safepoint::checkpoint(),
            tasks: crate::tasks::open_depth(),
            db: crate::native_db::mark(),
            lazy: crate::lazy::claimed(),
            regions: crate::open_regions(),
            budgets: crate::fuel::budget_depth(),
            debug: crate::string::format::debug_depth(),
        }
    }

    /// Puts back the state compiled code changes in pairs, and releases
    /// what only the abandoned frames would have: the `let`s they were
    /// initialising and the regions they opened. The task scopes and
    /// transactions are ended before the jump, not here.
    ///
    /// # Safety
    ///
    /// The frames entered since the mark must be gone for good.
    pub(crate) unsafe fn restore(&self) {
        // Safety: the caller's.
        unsafe { codira_memory::gc::safepoint::restore(self.safepoint) };
        crate::fuel::truncate_budgets(self.budgets);
        crate::string::format::truncate_debug(self.debug);
        crate::lazy::abandon_since(self.lazy);
        crate::close_regions_since(self.regions);
    }
}

/// A guarded call in progress on this thread.
#[cfg(unix)]
#[derive(Clone)]
struct Active {
    window: Arc<Window>,
    /// The mutator guard depth inside the guard (`invoke` took one).
    depth: usize,
    tasks: usize,
    db: (usize, usize),
}

#[cfg(unix)]
thread_local! {
    /// The guarded call this thread is in.
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    /// The fault that escaped the guard, for the guard to collect.
    static ESCAPED: RefCell<Option<Fault>> = const { RefCell::new(None) };
}

/// Runs `call` (a call into Codira code) so that a panic in a function
/// `window` counts as replaced ends it instead of the process.
///
/// `call` must hold nothing with a destructor that matters: when a fault
/// escapes, it and every frame it called are abandoned, not unwound.
///
/// # Safety
///
/// As for calling into Codira code.
#[cfg(unix)]
pub(crate) unsafe fn guarded<F: FnOnce()>(window: &Arc<Window>, call: F) -> Result<(), Fault> {
    extern "C" {
        fn codira_guard_run(thunk: unsafe extern "C" fn(*mut c_void), data: *mut c_void) -> i32;
    }
    // HARD RULE: the Rust frames a fault's jump skips are this thunk, the
    // closure `call` and what it calls before entering Codira code (in
    // `invoke`, `InvokeArgs::invoke`). None may own anything with a
    // destructor, because the jump runs none. The closure (with the
    // arguments it moved in) is checked here at compile time; keep
    // `InvokeArgs::invoke` free of locals with destructors.
    #[allow(clippy::let_unit_value)]
    let () = NoDrop::<F>::ASSERTED;
    unsafe extern "C" fn thunk<F: FnOnce()>(data: *mut c_void) {
        // Safety: `data` is the `Option<F>` below, alive for the call.
        let slot = unsafe { &mut *(data.cast::<Option<F>>()) };
        if let Some(call) = slot.take() {
            call();
        }
    }
    let mark = ThreadMark::save();
    let mut slot = Some(call);
    let previous = ACTIVE.with(|active| {
        active.replace(Some(Active {
            window: Arc::clone(window),
            depth: mark.safepoint.depth(),
            tasks: mark.tasks,
            db: mark.db,
        }))
    });
    let task_context = crate::tasks::task_context();
    let escaped =
        unsafe { codira_guard_run(thunk::<F>, std::ptr::addr_of_mut!(slot).cast::<c_void>()) };
    ACTIVE.with(|active| *active.borrow_mut() = previous);
    if escaped == 0 {
        return Ok(());
    }
    // Back from the jump. Scopes, groups and transactions the call opened
    // were ended before it (`escapes`); put back the rest.
    // Safety: the frames entered since the mark are gone and are never
    // returned to.
    unsafe { mark.restore() };
    crate::tasks::restore_task_context(task_context);
    // The closure was taken and abandoned mid-call: nothing to drop.
    std::mem::forget(slot);
    let fault = ESCAPED
        .with(|e| e.borrow_mut().take())
        .unwrap_or_else(|| Fault {
            kind: FaultKind::Panic,
            function: "?".to_string(),
            report: "a panic".to_string(),
        });
    if let Ok(mut first) = window.fault.lock() {
        first.get_or_insert_with(|| fault.clone());
    }
    Err(fault)
}

/// A compile-time check that a guarded call owns nothing with a
/// destructor (see [`guarded`]): naming `ASSERTED` fails to compile
/// otherwise.
#[cfg(unix)]
struct NoDrop<F>(std::marker::PhantomData<F>);

#[cfg(unix)]
impl<F> NoDrop<F> {
    const ASSERTED: () = assert!(
        !std::mem::needs_drop::<F>(),
        "a guarded call must own nothing with a destructor (see `probation`)"
    );
}

/// Whether this thread is inside a guarded call. A fiber must never
/// suspend in one: an escaped fault jumps back to the guard's frame, on the
/// thread that took it, and the fiber may resume on another.
#[cfg(unix)]
pub(crate) fn in_guarded_call() -> bool {
    ACTIVE.with(|active| active.borrow().is_some())
}

#[cfg(not(unix))]
pub(crate) fn in_guarded_call() -> bool {
    false
}

/// Without the guard (not a Unix target), a call runs unguarded and a
/// panic ends the process as always.
#[cfg(not(unix))]
pub(crate) unsafe fn guarded<F: FnOnce()>(_window: &Arc<Window>, call: F) -> Result<(), Fault> {
    call();
    Ok(())
}

/// Whether the guard of this thread's call takes a panic at `pc` with
/// `report`: it does when the call is guarded and `pc` is in a function
/// the update replaced. The report is printed either way by the caller or
/// here, so a fault is never silent.
#[cfg(unix)]
fn escapes(report: String, pc: *const c_void) -> u8 {
    // A Rust panic here would have to unwind through Codira frames, which
    // have no unwind tables: the process would abort. One that happens
    // anyway (a bug) declines the jump instead: the panic is reported and
    // ends the process, as without probation.
    let pc = pc as usize;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        // The guard of a contained call takes every panic above it.
        if let Some(taken) = crate::domain::take_panic(&report) {
            return taken;
        }
        decide(report, pc as *const c_void)
    }))
    .unwrap_or(0)
}

#[cfg(unix)]
fn decide(report: String, pc: *const c_void) -> u8 {
    let Some(active) = ACTIVE.with(|active| active.borrow().clone()) else {
        return 0;
    };
    // Only Codira frames may lie between the guard and the panic. A Rust
    // frame that called back into Codira code (a task run inline, a host
    // mutator) took a mutator guard, and it may hold anything: then the
    // panic is not taken, and it ends the process as always.
    if codira_memory::gc::safepoint::checkpoint().depth() != active.depth {
        return 0;
    }
    // A return address: the call may be the function's last instruction,
    // so look up the byte before it.
    let Some(function) = active
        .window
        .replaced_at((pc as usize).wrapping_sub(1))
        .map(str::to_string)
    else {
        return 0;
    };
    let _ignored = std::io::Write::flush(&mut std::io::stdout());
    eprintln!("{report}");
    log::error!(
        "A fault in `{function}`, which the last update replaced, during its probation window: \
         the call fails and the update is rolled back at the next update."
    );
    // While the call's frames still exist: end what it opened. Its tasks
    // may borrow from those frames until they are joined, and its open
    // transactions would keep their databases from closing.
    crate::tasks::abandon_since(active.tasks);
    crate::native_db::abandon_since(active.db);
    ESCAPED.with(|e| {
        *e.borrow_mut() = Some(Fault {
            kind: FaultKind::Panic,
            function,
            report,
        });
    });
    1
}

/// # Safety
///
/// The compiler passes constant strings with their exact lengths.
#[cfg(unix)]
#[no_mangle]
unsafe extern "C" fn codira_fault_escapes(
    message: *const u8,
    message_len: usize,
    file: *const u8,
    file_len: usize,
    line: u32,
    column: u32,
    pc: *const c_void,
) -> u8 {
    let (message, file) = unsafe {
        (
            crate::builtins::embedded_str(message, message_len),
            crate::builtins::embedded_str(file, file_len),
        )
    };
    escapes(format!("panic at {file}:{line}:{column}: {message}"), pc)
}

/// # Safety
///
/// As for [`codira_fault_escapes`].
#[cfg(unix)]
#[no_mangle]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn codira_index_fault_escapes(
    index: u64,
    index_is_signed: u8,
    len: u64,
    file: *const u8,
    file_len: usize,
    line: u32,
    column: u32,
    pc: *const c_void,
) -> u8 {
    let file = unsafe { crate::builtins::embedded_str(file, file_len) };
    let message = crate::builtins::index_message(index, index_is_signed, len);
    escapes(format!("panic at {file}:{line}:{column}: {message}"), pc)
}
