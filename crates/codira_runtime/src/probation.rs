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
//! # What happens next
//!
//! From the fault on, calls through `invoke` are refused until the update
//! is rolled back, so no new call starts on the faulty code. The rollback
//! itself needs the world stopped with no Codira frame live (it is
//! [`crate::Runtime::rollback_update`]): calls already running on other
//! threads finish on the new code, and the next `update` that finds none
//! running rolls back. A window that ends without a fault commits the swap
//! at the next `update`.

use std::{
    cell::RefCell,
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// How long a swap stays on probation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probation {
    /// The first this many calls through [`crate::Runtime::invoke`] after
    /// the swap.
    Calls(u64),
    /// Calls that start within this long after the swap.
    Duration(Duration),
}

/// A panic in replaced code during a probation window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// The function the panic was in.
    pub function: String,
    /// The panic report, as printed.
    pub report: String,
}

/// The probation window of the last swap.
pub(crate) struct Window {
    limit: Probation,
    started: Instant,
    calls: AtomicU64,
    /// Every function start the dispatch table knows, sorted, with the
    /// function's name and whether the update replaced it.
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
    fn replaced_at(&self, pc: usize) -> Option<&str> {
        let idx = self.starts.partition_point(|(start, _, _)| *start <= pc);
        let (_, name, replaced) = self.starts.get(idx.checked_sub(1)?)?;
        replaced.then_some(name.as_str())
    }
}

thread_local! {
    /// The window of the guarded call this thread is in.
    static ACTIVE: RefCell<Option<Arc<Window>>> = const { RefCell::new(None) };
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
    unsafe extern "C" fn thunk<F: FnOnce()>(data: *mut c_void) {
        // Safety: `data` is the `Option<F>` below, alive for the call.
        let slot = unsafe { &mut *(data.cast::<Option<F>>()) };
        if let Some(call) = slot.take() {
            call();
        }
    }
    let mut slot = Some(call);
    let previous = ACTIVE.with(|active| active.replace(Some(Arc::clone(window))));
    let escaped =
        unsafe { codira_guard_run(thunk::<F>, std::ptr::addr_of_mut!(slot).cast::<c_void>()) };
    ACTIVE.with(|active| *active.borrow_mut() = previous);
    if escaped == 0 {
        return Ok(());
    }
    // The closure was taken and abandoned mid-call: nothing to drop.
    std::mem::forget(slot);
    let fault = ESCAPED
        .with(|e| e.borrow_mut().take())
        .unwrap_or_else(|| Fault {
            function: "?".to_string(),
            report: "a panic".to_string(),
        });
    if let Ok(mut first) = window.fault.lock() {
        first.get_or_insert_with(|| fault.clone());
    }
    Err(fault)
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
fn escapes(report: String, pc: *const c_void) -> u8 {
    ACTIVE.with(|active| {
        let Some(window) = active.borrow().clone() else {
            return 0;
        };
        // A return address: the call may be the function's last
        // instruction, so look up the byte before it.
        let Some(function) = window.replaced_at((pc as usize).wrapping_sub(1)) else {
            return 0;
        };
        let _ignored = std::io::Write::flush(&mut std::io::stdout());
        eprintln!("{report}");
        log::error!(
            "A fault in `{function}`, which the last update replaced, during its probation \
             window: the call fails and the update is rolled back at the next update."
        );
        ESCAPED.with(|e| {
            *e.borrow_mut() = Some(Fault {
                function: function.to_string(),
                report,
            });
        });
        1
    })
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
