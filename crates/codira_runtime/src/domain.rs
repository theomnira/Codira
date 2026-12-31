//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Fault domains: a call into Codira code that ends with an error, instead of
//!   ending the process, when it panics, runs out of memory, overflows its
//!   stack, passes its deadline or is cancelled
//!   ([`crate::Runtime::invoke_contained`], [`Limits`]). The design is in
//!   `docs/specs/fault-domains.md`.
//!
//! # How a call is ended
//!
//! Every end is the same jump: back to a `sigsetjmp` around the call
//! (`native/fault_guard.c`), abandoning the Codira frames, which own nothing
//! that has to be released. What differs is who decides, and where the
//! thread is when it goes:
//!
//! - a panic or a failed allocation, on the thread itself, in the runtime
//!   function that reports it;
//! - a deadline or a cancellation, by the caller, which waits for the call's
//!   thread and then asks it to end at its next safe instant: an allocation, a
//!   poll of a loop (armed for the purpose), or the preemption signal finding
//!   it in compiled code;
//! - a stack overflow, at an allocation that finds too little stack left, or at
//!   the fault on the protected zone under the call's own stack.
//!
//! A jump is taken only when nothing but Codira frames, and Rust frames that
//! hold nothing, lie above the guard: the mutator guard depth says so, as in
//! `probation`.
// Windows has no guard yet: the limits are accepted by the types and
// `invoke_contained` refuses the call.
#![cfg_attr(not(unix), allow(dead_code))]

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// What ended a contained call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// A panic: an index out of bounds, a division by zero, `panic(..)`.
    Panic,
    /// An allocation did not fit under the heap limit, or the system had no
    /// memory for it.
    OutOfMemory,
    /// The call used up its stack.
    StackOverflow,
    /// The call ran past its deadline.
    Deadline,
    /// The call was cancelled through its [`CancelHandle`].
    Cancelled,
    /// A `@budget` the code declares was used up.
    Budget,
}

impl FaultKind {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            FaultKind::Panic => "a panic",
            FaultKind::OutOfMemory => "out of memory",
            FaultKind::StackOverflow => "stack overflow",
            FaultKind::Deadline => "the deadline passed",
            FaultKind::Cancelled => "the call was cancelled",
            FaultKind::Budget => "a `@budget` was used up",
        }
    }

    #[cfg(unix)]
    fn code(self) -> u8 {
        self as u8 + 1
    }

    #[cfg(unix)]
    fn of(code: u8) -> Option<FaultKind> {
        [
            FaultKind::Panic,
            FaultKind::OutOfMemory,
            FaultKind::StackOverflow,
            FaultKind::Deadline,
            FaultKind::Cancelled,
            FaultKind::Budget,
        ]
        .into_iter()
        .find(|kind| kind.code() == code)
    }
}

/// Cancels a contained call from another thread. Cancelling is permanent: a
/// call started with a handle already cancelled ends at once.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle(Arc<AtomicBool>);

impl CancelHandle {
    /// A handle that has not been cancelled.
    pub fn new() -> CancelHandle {
        CancelHandle::default()
    }

    /// Cancels the calls made with this handle.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether [`CancelHandle::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Whether this platform ends a call that overflows its stack. Elsewhere an
/// overflow ends the process.
pub const STACK_CONTAINED: bool = cfg!(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
));

/// The stack a contained call gets unless [`Limits::stack`] says otherwise.
pub const DEFAULT_STACK: usize = 8 << 20;

/// What a contained call may use. A panic and a failed allocation are
/// contained whatever the limits are.
///
/// With a stack limit, a deadline or a [`CancelHandle`] the call runs on a
/// thread of its own and the caller waits for it; starting the thread costs
/// some tens of microseconds. [`Limits::on_this_thread`] has none of the
/// three and no such cost.
#[derive(Debug, Clone)]
pub struct Limits {
    pub(crate) stack: Option<usize>,
    pub(crate) deadline: Option<Duration>,
    pub(crate) cancel: Option<CancelHandle>,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            stack: STACK_CONTAINED.then_some(DEFAULT_STACK),
            deadline: None,
            cancel: None,
        }
    }
}

impl Limits {
    /// [`DEFAULT_STACK`] bytes of stack where overflow is contained, no
    /// deadline, not cancellable.
    pub fn new() -> Limits {
        Limits::default()
    }

    /// The call runs on the caller's thread, with the caller's stack: a
    /// stack overflow there ends the process.
    pub fn on_this_thread() -> Limits {
        Limits {
            stack: None,
            deadline: None,
            cancel: None,
        }
    }

    /// Gives the call `bytes` of stack of its own. Where
    /// [`STACK_CONTAINED`] is false the call is refused.
    #[must_use]
    pub fn stack(mut self, bytes: usize) -> Limits {
        self.stack = Some(bytes);
        self
    }

    /// Ends the call once it has run for `time`.
    #[must_use]
    pub fn deadline(mut self, time: Duration) -> Limits {
        self.deadline = Some(time);
        self
    }

    /// Ends the call when `handle` is cancelled.
    #[must_use]
    pub fn cancel_with(mut self, handle: &CancelHandle) -> Limits {
        self.cancel = Some(handle.clone());
        self
    }

    /// Whether the call needs a thread of its own.
    pub(crate) fn supervised(&self) -> bool {
        self.stack.is_some() || self.deadline.is_some() || self.cancel.is_some()
    }
}

#[cfg(unix)]
pub(crate) use unix::{
    compiled_code_starts, contained, marshalling, raise, safe_point, supervise, take_panic, Ended,
};

#[cfg(not(unix))]
pub(crate) fn raise(_kind: FaultKind, report: String) -> String {
    report
}

#[cfg(not(unix))]
pub(crate) fn safe_point() {}

#[cfg(not(unix))]
pub(crate) fn compiled_code_starts() {}

#[cfg(not(unix))]
pub(crate) fn marshalling() -> bool {
    false
}

#[cfg(unix)]
mod unix {
    use std::{
        cell::{Cell, RefCell},
        ffi::c_void,
        sync::{
            atomic::{AtomicU8, AtomicUsize, Ordering},
            mpsc, Once,
        },
        time::Instant,
    };

    use codira_memory::gc::{frames, preempt, safepoint};

    use super::{FaultKind, Limits};
    use crate::probation::ThreadMark;

    /// Half of the protected zone under a call's own stack. The upper half is
    /// room for runtime functions: the first of them to reach it gets it
    /// opened. The lower half stays protected, so the next compiled frame to
    /// get that far ends the call.
    const HALF_ZONE: usize = 64 << 10;

    /// The protected zone under a call's own stack.
    const ZONE: usize = 2 * HALF_ZONE;

    /// How much stack above the zone an allocation insists on, so that the
    /// runtime's own frames do not run into it.
    const MARGIN: usize = 96 << 10;

    /// The domain of the call a thread is in.
    struct Domain<'a> {
        /// Set by the caller to end the call: a [`FaultKind::code`], or 0.
        ended: &'a AtomicU8,
        /// The thread's state when the call started.
        depth: usize,
        tasks: usize,
        db: (usize, usize),
        /// The call's protected zone, `0..0` without one.
        zone: (usize, usize),
        /// The arguments are still being marshalled: no host frame can be
        /// above the guard yet.
        marshalling: Cell<bool>,
        /// Why the call is being left.
        kind: Cell<u8>,
        /// Where the stack was when it was left.
        left_at: Cell<usize>,
        /// The panic or exhaustion report.
        report: RefCell<String>,
    }

    thread_local! {
        static CURRENT: Cell<*const Domain<'static>> = const { Cell::new(std::ptr::null()) };
    }

    extern "C" {
        fn codira_guard_run(thunk: unsafe extern "C" fn(*mut c_void), data: *mut c_void) -> i32;
        fn codira_guard_throw();
    }

    /// The domain of this thread's innermost contained call, if only frames
    /// that may be abandoned lie above its guard.
    fn current<'a>() -> Option<&'a Domain<'a>> {
        let domain = CURRENT.with(Cell::get);
        // Safety: set by `contained` for as long as the domain lives, and
        // cleared before it returns.
        let domain = unsafe { domain.as_ref() }?;
        (safepoint::checkpoint().depth() == domain.depth).then_some(domain)
    }

    impl Domain<'_> {
        /// Ends what the call opened, while its frames still exist.
        fn abandon(&self) {
            crate::tasks::abandon_since(self.tasks);
            crate::native_db::abandon_since(self.db);
        }

        /// Whether the call may be left from a signal handler: it has no
        /// tasks to join and no transaction to roll back.
        fn nothing_open(&self) -> bool {
            crate::tasks::open_depth() == self.tasks && crate::native_db::mark() == self.db
        }

        /// Leaves the call. Does not return.
        fn throw(&self, kind: FaultKind) {
            self.kind.set(kind.code());
            self.left_at.set(stack_address());
            // Safety: `current` checked that only frames that may be
            // abandoned are above the guard.
            unsafe { codira_guard_throw() };
        }
    }

    /// An address in the current stack frame.
    #[inline(never)]
    fn stack_address() -> usize {
        let here = 0u8;
        std::hint::black_box(std::ptr::addr_of!(here)) as usize
    }

    /// Ends the call if it has been asked to, or has too little stack left.
    /// Called where the thread holds nothing: on entry to the runtime's
    /// allocation functions, and at armed polls.
    pub(crate) fn safe_point() {
        if CURRENT.with(Cell::get).is_null() {
            return;
        }
        let Some(domain) = current() else {
            return;
        };
        let kind = if domain.zone.1 != 0 && stack_address() < domain.zone.1 + MARGIN {
            Some(FaultKind::StackOverflow)
        } else {
            FaultKind::of(domain.ended.load(Ordering::SeqCst))
        };
        if let Some(kind) = kind {
            domain.abandon();
            domain.throw(kind);
        }
    }

    /// The preemption signal found the thread in compiled code. It may have
    /// interrupted anything there, so only a call with nothing open is left
    /// from here; one with open tasks or transactions waits for a poll.
    fn interrupted() {
        let Some(domain) = current() else {
            return;
        };
        if let Some(kind) = FaultKind::of(domain.ended.load(Ordering::SeqCst)) {
            if domain.nothing_open() {
                domain.throw(kind);
            }
        }
    }

    /// The arguments of the contained call are marshalled and compiled code
    /// starts. From here a host function may be running, which raises no
    /// guard depth and whose frames must not be jumped over.
    pub(crate) fn compiled_code_starts() {
        if let Some(domain) = current() {
            domain.marshalling.set(false);
        }
    }

    /// Whether this thread is marshalling a contained call's arguments.
    pub(crate) fn marshalling() -> bool {
        current().is_some_and(|domain| domain.marshalling.get())
    }

    /// Ends the contained call with a fault of `kind`, if there is one to
    /// leave. Gives the report back when there is none. It is taken by value
    /// so that the caller holds nothing when the call is left.
    pub(crate) fn raise(kind: FaultKind, report: String) -> String {
        let Some(domain) = current() else {
            return report;
        };
        domain.report.borrow_mut().push_str(&report);
        drop(report);
        domain.abandon();
        domain.throw(kind);
        String::new()
    }

    /// A panic in compiled code: 1 when the contained call takes it, in which
    /// case the caller jumps to the guard.
    pub(crate) fn take_panic(report: &str) -> Option<u8> {
        let domain = current()?;
        domain.report.borrow_mut().push_str(report);
        domain.abandon();
        domain.kind.set(FaultKind::Panic.code());
        Some(1)
    }

    fn install_hooks() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            frames::set_poll_hook(safe_point);
            preempt::set_interrupt_hook(interrupted);
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            overflow::install();
        });
    }

    /// How a contained call ended.
    pub(crate) struct Ended {
        pub(crate) kind: FaultKind,
        pub(crate) report: String,
        /// It was inside a `@budget` function, which may have lowered the
        /// shared fuel counter and will not now put it back.
        pub(crate) in_budget: bool,
    }

    /// Refuses, at compile time, a `call` with a destructor. (An inline
    /// `const` block would say it in place, but the C header generator cannot
    /// parse one.)
    struct OwnsNothing<F>(std::marker::PhantomData<F>);

    impl<F> OwnsNothing<F> {
        const CHECKED: () = assert!(
            !std::mem::needs_drop::<F>(),
            "a contained call must own nothing with a destructor"
        );
    }

    /// Runs `call` in a fault domain on this thread. `zone` is the protected
    /// part of this thread's stack, `0..0` if it has none.
    ///
    /// # Safety
    ///
    /// As for calling into Codira code; `call` must hold nothing with a
    /// destructor, because a fault abandons it.
    pub(crate) unsafe fn contained<F: FnOnce()>(
        ended: &AtomicU8,
        zone: (usize, usize),
        call: F,
    ) -> Result<(), Ended> {
        let () = OwnsNothing::<F>::CHECKED;
        unsafe extern "C" fn thunk<F: FnOnce()>(data: *mut c_void) {
            // Safety: `data` is the `Option<F>` below, alive for the call.
            let slot = unsafe { &mut *(data.cast::<Option<F>>()) };
            if let Some(call) = slot.take() {
                call();
            }
        }
        install_hooks();
        let mark = ThreadMark::save();
        let domain = Domain {
            ended,
            depth: mark.safepoint.depth(),
            tasks: mark.tasks,
            db: mark.db,
            zone,
            marshalling: Cell::new(true),
            kind: Cell::new(0),
            left_at: Cell::new(0),
            report: RefCell::new(String::new()),
        };
        let previous = CURRENT
            .with(|current| current.replace(std::ptr::addr_of!(domain).cast::<Domain<'static>>()));
        let task_context = crate::tasks::task_context();
        let mut slot = Some(call);
        // Safety: the thunk and its data match.
        let escaped =
            unsafe { codira_guard_run(thunk::<F>, std::ptr::addr_of_mut!(slot).cast::<c_void>()) };
        CURRENT.with(|current| current.set(previous));
        if escaped == 0 {
            return Ok(());
        }
        let in_budget = crate::fuel::budget_depth() > mark.budgets;
        // Safety: the frames entered since the mark are gone and are never
        // returned to.
        unsafe { mark.restore() };
        crate::tasks::restore_task_context(task_context);
        // The closure was taken and abandoned mid-call: nothing to drop.
        std::mem::forget(slot);
        let kind = FaultKind::of(domain.kind.get()).unwrap_or(FaultKind::Panic);
        scrub_abandoned(domain.left_at.get(), zone);
        Err(Ended {
            kind,
            report: domain.report.take(),
            in_budget,
        })
    }

    /// Zeroes the stack the abandoned call used. The collector scans stacks
    /// conservatively, so a reference left there could keep everything the
    /// call built alive through the next one, which reuses the same stack.
    ///
    /// On Linux the whole unused part of the stack goes back to the system,
    /// which reads as zero afterwards: a collection run for a failed
    /// allocation reaches well below the allocation, so no fixed depth below
    /// the fault is enough.
    #[cfg(target_os = "linux")]
    fn scrub_abandoned(_left_at: usize, zone: (usize, usize)) {
        let Some((low, size)) = stack_bounds() else {
            return;
        };
        let here = stack_address();
        // A host may call on a stack of its own, which is not this one.
        if here < low || here >= low + size {
            return;
        }
        // Safety: only reads a value of the system's configuration.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        let end = if zone.1 != 0 {
            zone.1
        } else {
            low + (16 << 10)
        };
        let bottom = end.next_multiple_of(page);
        let top = here.saturating_sub(page) & !(page - 1);
        if top <= bottom {
            return;
        }
        // The part of the range never touched is not mapped, on the first
        // thread of a process; the advice applies to the rest regardless.
        // Safety: the range is this thread's stack below every live frame.
        unsafe {
            libc::madvise(
                bottom as *mut libc::c_void,
                top - bottom,
                libc::MADV_DONTNEED,
            )
        };
        clear_down_to(top);
    }

    /// Zeroes the stack the abandoned call used, as far below the fault as a
    /// collection is likely to have reached.
    #[cfg(not(target_os = "linux"))]
    fn scrub_abandoned(left_at: usize, zone: (usize, usize)) {
        /// How far below the fault to clear.
        const SCRUB_BELOW: usize = 256 << 10;

        // A panic jumps from the guard in C, and records no place.
        let from = if left_at == 0 {
            stack_address()
        } else {
            left_at
        };
        // Without knowing where the stack ends, clearing it could overrun.
        let end = if zone.1 != 0 {
            Some(zone.1)
        } else {
            stack_bounds().map(|(low, _)| low)
        };
        if let Some(end) = end {
            clear_down_to(
                from.saturating_sub(SCRUB_BELOW)
                    .max(end.saturating_add(16 << 10)),
            );
        }
    }

    /// Writes zeroes over the stack below the caller, down to `floor`.
    #[inline(never)]
    fn clear_down_to(floor: usize) {
        let mut block = [0usize; 512];
        // Volatile, so that the writes to a dying frame are made.
        for word in &mut block {
            // Safety: a reference to this frame's own array.
            unsafe { std::ptr::write_volatile(word, 0) };
        }
        if std::ptr::addr_of!(block) as usize > floor {
            clear_down_to(floor);
        }
        std::hint::black_box(&block);
    }

    /// The stack of the current thread, `(lowest address, size)`.
    #[cfg(target_os = "linux")]
    fn stack_bounds() -> Option<(usize, usize)> {
        // Safety: the attributes are initialized by `pthread_getattr_np`
        // before they are read, and destroyed once.
        unsafe {
            let mut attributes: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attributes) != 0 {
                return None;
            }
            let mut low = std::ptr::null_mut();
            let mut size = 0;
            let got = libc::pthread_attr_getstack(&attributes, &mut low, &mut size);
            libc::pthread_attr_destroy(&mut attributes);
            (got == 0).then_some((low as usize, size))
        }
    }

    #[cfg(target_os = "macos")]
    fn stack_bounds() -> Option<(usize, usize)> {
        // Safety: both only read the current thread's attributes. The
        // address is the high end of the stack.
        let (high, size) = unsafe {
            let this = libc::pthread_self();
            (
                libc::pthread_get_stackaddr_np(this) as usize,
                libc::pthread_get_stacksize_np(this),
            )
        };
        Some((high.checked_sub(size)?, size))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn stack_bounds() -> Option<(usize, usize)> {
        None
    }

    /// The protected zone at the bottom of a thread's stack; made writable
    /// again when dropped, since a stack may be reused for another thread.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    struct Zone((usize, usize));

    impl Zone {
        #[cfg(target_os = "linux")]
        fn protect() -> Option<Zone> {
            let (low, _) = stack_bounds()?;
            // Safety: asks for the page size.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            let start = low.next_multiple_of(page);
            // Safety: the lowest part of this thread's own stack, which
            // nothing uses yet: the thread has only just started.
            let protected = unsafe { libc::mprotect(start as *mut c_void, ZONE, libc::PROT_NONE) };
            (protected == 0).then_some(Zone((start, start + ZONE)))
        }

        #[cfg(not(target_os = "linux"))]
        fn protect() -> Option<Zone> {
            None
        }
    }

    impl Drop for Zone {
        fn drop(&mut self) {
            // Safety: puts back what `protect` took.
            unsafe {
                libc::mprotect(
                    (self.0).0 as *mut c_void,
                    ZONE,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            };
        }
    }

    /// An alternate signal stack for a thread that has none, so that the
    /// overflow handler can run. A Rust program's threads have one; a thread
    /// started inside a C or Node host does not.
    struct SignalStack(Option<Box<[u8]>>);

    impl SignalStack {
        #[cfg(target_os = "linux")]
        fn ensure() -> SignalStack {
            // Safety: queries and sets this thread's alternate stack, whose
            // memory lives until `drop` has taken it away again.
            unsafe {
                let mut current: libc::stack_t = std::mem::zeroed();
                if libc::sigaltstack(std::ptr::null(), &mut current) != 0
                    || current.ss_flags & libc::SS_DISABLE == 0
                {
                    return SignalStack(None);
                }
                let mut memory = vec![0u8; libc::SIGSTKSZ.max(64 << 10)].into_boxed_slice();
                let stack = libc::stack_t {
                    ss_sp: memory.as_mut_ptr().cast(),
                    ss_flags: 0,
                    ss_size: memory.len(),
                };
                let set = libc::sigaltstack(&stack, std::ptr::null_mut()) == 0;
                SignalStack(set.then_some(memory))
            }
        }

        #[cfg(not(target_os = "linux"))]
        fn ensure() -> SignalStack {
            SignalStack(None)
        }
    }

    impl Drop for SignalStack {
        fn drop(&mut self) {
            if self.0.is_some() {
                let disabled = libc::stack_t {
                    ss_sp: std::ptr::null_mut(),
                    ss_flags: libc::SS_DISABLE,
                    ss_size: 0,
                };
                // Safety: stops using the memory before it is freed.
                unsafe { libc::sigaltstack(&disabled, std::ptr::null_mut()) };
            }
        }
    }

    /// Runs `body` on a thread of its own with the stack `limits` asks for,
    /// and ends the call it makes when the deadline passes or it is
    /// cancelled. `body` is given the word to hand to [`contained`] and the
    /// stack's protected zone.
    pub(crate) fn supervise<T: Send>(
        limits: &Limits,
        body: impl FnOnce(&AtomicU8, (usize, usize)) -> T + Send,
    ) -> std::io::Result<T> {
        install_hooks();
        let ended = AtomicU8::new(0);
        let thread = AtomicUsize::new(0);
        if limits.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            ended.store(FaultKind::Cancelled.code(), Ordering::SeqCst);
        }
        let mut builder = std::thread::Builder::new().name("codira-call".to_string());
        if let Some(stack) = limits.stack {
            builder = builder.stack_size(stack.saturating_add(ZONE + MARGIN));
        }
        let protect = limits.stack.is_some();
        let started = Instant::now();
        let (done, finished) = mpsc::sync_channel::<()>(1);
        // The caller may itself be running Codira code (a host function that
        // makes a contained call): park it while it waits.
        safepoint::blocking(|| {
            std::thread::scope(|scope| {
                let (ended, thread) = (&ended, &thread);
                let worker = builder.spawn_scoped(scope, move || {
                    let _signal_stack = SignalStack::ensure();
                    let zone = if protect { Zone::protect() } else { None };
                    thread.store(preempt::current_thread(), Ordering::SeqCst);
                    let result = body(ended, zone.as_ref().map_or((0, 0), |z| z.0));
                    thread.store(0, Ordering::SeqCst);
                    let _ = done.send(());
                    result
                })?;
                let mut armed = false;
                loop {
                    let mut wait = if armed || limits.cancel.is_some() {
                        std::time::Duration::from_millis(1)
                    } else {
                        std::time::Duration::from_secs(3600)
                    };
                    if let Some(deadline) = limits.deadline {
                        let left = deadline.saturating_sub(started.elapsed());
                        if !left.is_zero() {
                            wait = wait.min(left);
                        }
                    }
                    match finished.recv_timeout(wait) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        // Sent, or the worker is gone.
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    let kind = if limits.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                        Some(FaultKind::Cancelled)
                    } else if limits.deadline.is_some_and(|d| started.elapsed() >= d) {
                        Some(FaultKind::Deadline)
                    } else {
                        None
                    };
                    if let Some(kind) = kind {
                        if !armed {
                            ended.store(kind.code(), Ordering::SeqCst);
                            frames::arm_polls();
                            armed = true;
                        }
                        // The signal does nothing unless it finds the thread
                        // in compiled code, so it is sent until the call ends.
                        preempt::interrupt(thread.load(Ordering::SeqCst));
                    }
                }
                let result = worker.join();
                if armed {
                    frames::disarm_polls();
                }
                match result {
                    Ok(result) => Ok(result),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            })
        })
    }

    /// The fault on a call's protected zone, and the trap compiled code
    /// executes where a run-time check fails.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    mod overflow {
        use std::sync::atomic::{AtomicPtr, Ordering};

        use codira_memory::gc::preempt;

        use super::{current, FaultKind, HALF_ZONE};

        /// `si_code` of a fault the kernel raised itself.
        const SI_KERNEL: libc::c_int = 0x80;

        /// More than any signal frame the kernel pushes.
        const SIGNAL_FRAME: usize = 16 << 10;

        /// The signal `llvm.trap` raises.
        #[cfg(target_arch = "x86_64")]
        const TRAP_SIGNAL: libc::c_int = libc::SIGILL;
        #[cfg(target_arch = "aarch64")]
        const TRAP_SIGNAL: libc::c_int = libc::SIGTRAP;

        type Handler = extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void);

        /// The handlers ours replaced, which get every other fault. Never
        /// freed.
        static PREVIOUS_SEGV: AtomicPtr<libc::sigaction> = AtomicPtr::new(std::ptr::null_mut());
        static PREVIOUS_TRAP: AtomicPtr<libc::sigaction> = AtomicPtr::new(std::ptr::null_mut());

        pub(super) fn install() {
            install_one(libc::SIGSEGV, segv, &PREVIOUS_SEGV);
            install_one(TRAP_SIGNAL, trap, &PREVIOUS_TRAP);
        }

        fn install_one(signal: libc::c_int, handler: Handler, keep: &AtomicPtr<libc::sigaction>) {
            // Safety: a plain `sigaction`; the handlers read atomics and
            // thread-locals this thread has already initialized, and pass
            // what is not their own on.
            unsafe {
                let previous = Box::into_raw(Box::new(std::mem::zeroed::<libc::sigaction>()));
                libc::sigaction(signal, std::ptr::null(), previous);
                keep.store(previous, Ordering::SeqCst);
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }

        /// Gives a fault that is not ours to the handler before ours.
        fn pass_on(
            keep: &AtomicPtr<libc::sigaction>,
            signal: libc::c_int,
            info: *mut libc::siginfo_t,
            context: *mut libc::c_void,
        ) {
            let previous = keep.load(Ordering::SeqCst);
            // Safety: stored before our handler was installed; what it names
            // was a valid disposition of this signal.
            unsafe {
                let action = &*previous;
                if action.sa_sigaction == libc::SIG_DFL || action.sa_sigaction == libc::SIG_IGN {
                    libc::sigaction(signal, previous, std::ptr::null_mut());
                } else if action.sa_flags & libc::SA_SIGINFO != 0 {
                    let chained: Handler = std::mem::transmute(action.sa_sigaction);
                    chained(signal, info, context);
                } else {
                    let chained: extern "C" fn(libc::c_int) =
                        std::mem::transmute(action.sa_sigaction);
                    chained(signal);
                }
            }
        }

        extern "C" fn trap(
            signal: libc::c_int,
            info: *mut libc::siginfo_t,
            context: *mut libc::c_void,
        ) {
            // Safety: the kernel passes a valid `ucontext_t`.
            let pc = unsafe {
                let context = &*context.cast::<libc::ucontext_t>();
                #[cfg(target_arch = "x86_64")]
                let pc = context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
                #[cfg(target_arch = "aarch64")]
                let pc = context.uc_mcontext.pc as usize;
                pc
            };
            if let Some(domain) = current() {
                // As for an overflow: joining tasks or rolling back is more
                // than a signal stack has room for.
                if preempt::in_codira_code(pc) && domain.nothing_open() {
                    domain
                        .report
                        .borrow_mut()
                        .push_str("a run-time check failed: compiled code executed a trap");
                    domain.throw(FaultKind::Panic);
                }
            }
            pass_on(&PREVIOUS_TRAP, signal, info, context);
        }

        extern "C" fn segv(
            signal: libc::c_int,
            info: *mut libc::siginfo_t,
            context: *mut libc::c_void,
        ) {
            // Safety: the kernel passes a valid `siginfo_t` and `ucontext_t`.
            let (address, code, pc, sp) = unsafe {
                let context = &*context.cast::<libc::ucontext_t>();
                #[cfg(target_arch = "x86_64")]
                let (pc, sp) = (
                    context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                    context.uc_mcontext.gregs[libc::REG_RSP as usize] as usize,
                );
                #[cfg(target_arch = "aarch64")]
                let (pc, sp) = (
                    context.uc_mcontext.pc as usize,
                    context.uc_mcontext.sp as usize,
                );
                ((*info).si_addr() as usize, (*info).si_code, pc, sp)
            };
            if let Some(domain) = current() {
                // Another signal whose frame would reach into the zone cannot
                // be delivered, and the kernel reports that as this fault,
                // with no address: the stack pointer says where it happened.
                let undeliverable =
                    code == SI_KERNEL && sp >= domain.zone.0 && sp < domain.zone.1 + SIGNAL_FRAME;
                let address = if undeliverable { sp } else { address };
                if undeliverable || (address >= domain.zone.0 && address < domain.zone.1) {
                    if preempt::in_codira_code(pc) && domain.nothing_open() {
                        domain.throw(FaultKind::StackOverflow);
                    }
                    // Not a place to leave from: open the upper half and let
                    // the faulting instruction run again.
                    let upper = domain.zone.0 + HALF_ZONE;
                    if address >= upper && domain.zone.1 != 0 {
                        // Safety: part of this thread's own protected zone.
                        let opened = unsafe {
                            libc::mprotect(
                                upper as *mut libc::c_void,
                                HALF_ZONE,
                                libc::PROT_READ | libc::PROT_WRITE,
                            )
                        };
                        if opened == 0 {
                            return;
                        }
                    }
                }
            }
            pass_on(&PREVIOUS_SEGV, signal, info, context);
        }
    }
}
