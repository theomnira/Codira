//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 4, 2026
//!
//! Functionality:
//! - Registers host threads that call Codira code directly, so collections
//!   started on other threads stop them and scan their stacks.
//!
//! A C host that calls a Codira function through the pointer
//! `codira_function_fn_ptr` returns must bracket the call with
//! [`codira_thread_enter`] and [`codira_thread_leave`] on the calling thread.
//! Between the two, a collection (`codira_gc_collect`, or an allocation at
//! the heap limit, on any thread) waits for the thread to reach a safepoint
//! and treats every word of its stack as a potential reference. Without the
//! bracket, the collector does not know the thread exists and may free
//! objects only that call refers to.
//!
//! While registered, a thread must not wait for another thread that may be
//! collecting (a lock, a join): the collection waits for this thread, and
//! the two would wait for each other.

use std::cell::RefCell;

use codira_runtime::MutatorGuard;

thread_local! {
    static GUARDS: RefCell<Vec<MutatorGuard>> = const { RefCell::new(Vec::new()) };
}

/// Registers the calling thread as running Codira code, until the matching
/// [`codira_thread_leave`]. Calls nest.
#[no_mangle]
pub extern "C" fn codira_thread_enter() {
    let guard = codira_runtime::enter_codira();
    GUARDS.with(|guards| guards.borrow_mut().push(guard));
}

/// Ends the innermost [`codira_thread_enter`] of the calling thread. Returns
/// `false` (and does nothing) if the thread has no registration to end.
#[no_mangle]
pub extern "C" fn codira_thread_leave() -> bool {
    GUARDS.with(|guards| guards.borrow_mut().pop()).is_some()
}

/// Chooses the signal the runtime uses to interrupt a thread that has not
/// reached a safepoint when a collection or a reload is waiting for it:
/// `SIGURG` by default. A host that uses `SIGURG` itself (Go's runtime does)
/// moves it to another signal (`SIGUSR2`, a real-time signal) or passes `0`
/// to turn preemption off, in which case a collection waits for running
/// threads to reach an allocation or a loop poll instead.
///
/// May be called before or after the first runtime is created; the
/// environment variable `CODIRA_PREEMPT_SIGNAL` (`off`, a name or a number)
/// sets the initial choice, and this call overrides it. A handler the host
/// installed for the signal before is kept: it still receives every signal
/// that did not interrupt Codira code, and is restored if the signal is
/// moved away. Preemption is only implemented on Linux (x86-64, AArch64);
/// elsewhere only `0` is accepted.
///
/// If a non-zero error handle is returned, it must be manually destructed
/// using [`codira_error_destroy`].
///
/// [`codira_error_destroy`]: codira_capi_utils::error::codira_error_destroy
#[no_mangle]
pub extern "C" fn codira_set_preemption_signal(
    signal: i32,
) -> codira_capi_utils::error::ErrorHandle {
    match codira_runtime::preempt::set_signal(signal) {
        Ok(()) => codira_capi_utils::error::ErrorHandle::default(),
        Err(message) => codira_capi_utils::error::ErrorHandle::from(format!(
            "invalid argument 'signal': {message}"
        )),
    }
}

/// The signal the runtime interrupts threads with, or `0` when preemption is
/// off. See [`codira_set_preemption_signal`].
#[no_mangle]
pub extern "C" fn codira_preemption_signal() -> i32 {
    codira_runtime::preempt::signal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_preemption_signal_is_set_validated_and_restored() {
        let before = codira_preemption_signal();

        // Off, then a signal other than the default, then back.
        assert!(codira_set_preemption_signal(0).0.is_null());
        assert_eq!(codira_preemption_signal(), 0);
        #[cfg(target_os = "linux")]
        {
            // Used only here: an unused import fails `-D warnings` elsewhere.
            use codira_capi_utils::error::codira_error_destroy;
            let usr2 = 12;
            assert!(codira_set_preemption_signal(usr2).0.is_null());
            assert_eq!(codira_preemption_signal(), usr2);

            // Signals that cannot be caught, and numbers that are no signal.
            for bad in [9, 19, -1, 100_000] {
                let error = codira_set_preemption_signal(bad);
                assert!(!error.0.is_null(), "{bad}");
                let message = unsafe { std::ffi::CStr::from_ptr(error.0) }
                    .to_str()
                    .unwrap()
                    .to_owned();
                assert!(
                    message.starts_with("invalid argument 'signal'"),
                    "{message}"
                );
                unsafe { codira_error_destroy(error) };
                assert_eq!(
                    codira_preemption_signal(),
                    usr2,
                    "a refused call changes nothing"
                );
            }
        }
        assert!(codira_set_preemption_signal(before).0.is_null());
        assert_eq!(codira_preemption_signal(), before);
    }

    #[test]
    fn enter_and_leave_nest() {
        assert!(!codira_thread_leave());
        codira_thread_enter();
        codira_thread_enter();
        assert!(codira_thread_leave());
        assert!(codira_thread_leave());
        assert!(!codira_thread_leave());
    }
}
