//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - Fuel for ahead-of-time compiled Codira code: the counter that
//!   fuel-instrumented libraries (`codira build --fuel`) decrement at every
//!   function entry and loop back-edge, and what happens when it runs out.
//!
//! A [`Runtime`](crate::Runtime) owns one counter and hands its address to
//! every instrumented assembly it loads (`set_fuel_counter`). Libraries built
//! without instrumentation have no checks and are not metered at all; a
//! budget set on a runtime only bounds the code that was compiled for it.
//!
//! When the counter drops below zero, instrumented code calls
//! `codira.fuel_exhausted`. The runtime reports the exhaustion on standard
//! error and then raises the [`FUEL_EXHAUSTED_EXCEPTION_CODE`] structured
//! exception on Windows, which `codira_healing::trap::protected` turns into a
//! `FaultKind::FuelExhausted` error with control back at the protected call;
//! nothing else catches it, so outside such a guard (and on other platforms)
//! the process aborts. Unwinding through Codira frames is not defined, so
//! there is no Rust-level error return from the middle of a call.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// The structured-exception code the runtime raises when fuel runs out
/// (customer bit set, error severity). `codira_healing::trap` recognizes it.
pub const FUEL_EXHAUSTED_EXCEPTION_CODE: u32 = 0xE0C0_F0E1;

/// The counter instrumented code decrements. Boxed so its address stays
/// valid for as long as the runtime (and the assemblies pointing at it) live.
pub(crate) struct FuelCounter {
    counter: Box<AtomicI64>,
    limited: AtomicBool,
}

impl FuelCounter {
    pub(crate) fn new(fuel: Option<u64>) -> Self {
        let counter = Self {
            counter: Box::new(AtomicI64::new(i64::MAX)),
            limited: AtomicBool::new(false),
        };
        counter.set(fuel);
        counter
    }

    /// The counter as it stands.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn value(&self) -> i64 {
        self.counter.load(Ordering::Relaxed)
    }

    /// Puts back a [`FuelCounter::value`].
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn put_back(&self, value: i64) {
        self.counter.store(value, Ordering::Relaxed);
    }

    /// The address instrumented code reads and writes.
    pub(crate) fn as_ptr(&self) -> *mut i64 {
        self.counter.as_ptr()
    }

    /// Sets the remaining budget; `None` means unlimited.
    pub(crate) fn set(&self, fuel: Option<u64>) {
        if let Some(fuel) = fuel {
            self.limited.store(true, Ordering::Relaxed);
            self.counter
                .store(i64::try_from(fuel).unwrap_or(i64::MAX), Ordering::Relaxed);
        } else {
            self.limited.store(false, Ordering::Relaxed);
            self.counter.store(i64::MAX, Ordering::Relaxed);
        }
    }

    /// Returns the remaining budget, or `None` if it is unlimited.
    pub(crate) fn remaining(&self) -> Option<u64> {
        self.limited
            .load(Ordering::Relaxed)
            .then(|| u64::try_from(self.counter.load(Ordering::Relaxed)).unwrap_or(0))
    }
}

/// Called by instrumented code when the counter drops below zero.
pub(crate) extern "C" fn fuel_exhausted() {
    let report = {
        let open = open_budgets();
        let open = if open.is_empty() {
            String::new()
        } else {
            format!(" (open `@budget`s: {open})")
        };
        format!(
            "codira runtime: fuel exhausted -- the call used up its budget of function entries \
             and loop iterations{open}."
        )
    };
    let report = crate::domain::raise(crate::FaultKind::Budget, report);
    eprintln!("{report}");
    raise_fuel_exhausted();
    // Only reached if something handled the exception and resumed here.
    std::process::abort();
}

#[cfg(windows)]
fn raise_fuel_exhausted() {
    #[link(name = "kernel32")]
    extern "system" {
        fn RaiseException(code: u32, flags: u32, argument_count: u32, arguments: *const usize);
    }
    // Continuable, so a vectored handler (`codira_healing::trap`) may resume
    // at its checkpoint; with no handler the process terminates with this
    // code.
    unsafe { RaiseException(FUEL_EXHAUSTED_EXCEPTION_CODE, 0, 0, std::ptr::null()) };
}

#[cfg(not(windows))]
fn raise_fuel_exhausted() {}

// ---- run-time budgets (`codira build --enforce-budgets`) -----------------

use std::cell::RefCell;

/// The run-time budget of one `@budget(.., check: runtime)` call in progress
/// on this thread.
struct BudgetFrame {
    name: String,
    /// Allocating operations the call may run, or `None` when its `alloc`
    /// is not enforced at run time.
    alloc_limit: Option<u64>,
    alloc_used: u64,
}

thread_local! {
    static BUDGETS: RefCell<Vec<BudgetFrame>> = const { RefCell::new(Vec::new()) };
}

// Accessed only through accessors that are never inlined: a task on a
// fiber may suspend between two accesses and resume on another thread, and
// an inlined access could reuse the previous thread's address (see
// `tasks::fiber`).
#[inline(never)]
fn with_budgets<R>(f: impl FnOnce(&RefCell<Vec<BudgetFrame>>) -> R) -> R {
    BUDGETS.with(f)
}

/// The open budgets of one task run as a fiber (`tasks::fiber`), kept
/// while another fiber runs on the thread.
#[derive(Default)]
pub(crate) struct FiberBudgets(Vec<BudgetFrame>);

/// Exchanges the thread's open budgets with `state`: a switch to or from a
/// fiber, whose budgets are its own.
pub(crate) fn swap_fiber_budgets(state: &mut FiberBudgets) {
    with_budgets(|budgets| std::mem::swap(&mut *budgets.borrow_mut(), &mut state.0));
}

/// The names of the open budgets of this thread, innermost first, for a
/// message.
fn open_budgets() -> String {
    with_budgets(|budgets| {
        let names: Vec<String> = budgets
            .borrow()
            .iter()
            .rev()
            .map(|b| format!("`{}`", b.name))
            .collect();
        names.join(", inside ")
    })
}

/// Opens a budget for the call of `name` (a function with a run-time
/// `@budget`). A negative `alloc_limit` enforces none.
/// How many `@budget` frames this thread is inside.
#[cfg(unix)]
pub(crate) fn budget_depth() -> usize {
    with_budgets(|budgets| budgets.borrow().len())
}

/// Drops the `@budget` frames entered after `depth`: their functions were
/// abandoned by a probation fault (see `probation`) and never exit.
#[cfg(unix)]
pub(crate) fn truncate_budgets(depth: usize) {
    with_budgets(|budgets| budgets.borrow_mut().truncate(depth));
}

pub(crate) extern "C" fn budget_enter(name: *const u8, name_len: usize, alloc_limit: i64) {
    // Safety: the generated code passes the bytes of a string literal.
    let name = unsafe { std::slice::from_raw_parts(name, name_len) };
    with_budgets(|budgets| {
        budgets.borrow_mut().push(BudgetFrame {
            name: String::from_utf8_lossy(name).into_owned(),
            alloc_limit: u64::try_from(alloc_limit).ok(),
            alloc_used: 0,
        });
    });
}

/// Closes the innermost budget.
pub(crate) extern "C" fn budget_exit() {
    with_budgets(|budgets| {
        budgets.borrow_mut().pop();
    });
}

/// Charges one allocating operation to every open budget; ends the call
/// when one is over its limit.
pub(crate) extern "C" fn budget_alloc() {
    let over = with_budgets(|budgets| {
        let mut over = None;
        for frame in budgets.borrow_mut().iter_mut() {
            frame.alloc_used = frame.alloc_used.saturating_add(1);
            if let Some(limit) = frame.alloc_limit {
                if frame.alloc_used > limit && over.is_none() {
                    over = Some((frame.name.clone(), limit));
                }
            }
        }
        over
    });
    if let Some((name, limit)) = over {
        let report = format!(
            "codira runtime: the `@budget(alloc: {limit})` of `{name}` is exhausted -- it ran more \
             than {limit} allocating operations."
        );
        drop(name);
        let report = crate::domain::raise(crate::FaultKind::Budget, report);
        eprintln!("{report}");
        raise_fuel_exhausted();
        std::process::abort();
    }
}

/// Clears this thread's open budgets (a call ended without closing them:
/// a handler caught the exhaustion that ended it).
#[allow(dead_code)]
pub(crate) fn reset_budgets() {
    with_budgets(|budgets| budgets.borrow_mut().clear());
}
