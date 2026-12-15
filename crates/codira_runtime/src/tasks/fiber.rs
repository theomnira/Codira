//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Tasks as fibers (`CODIRA_TASK_FIBERS=1`; off by default): each task a
//!   stack of its own, switched in user space on the worker it started on, so a
//!   task that waits gives its worker to another task instead of parking an OS
//!   thread, and a task readied by a send runs next on the sender's worker.
//! - [`WaitQueue`], the wait primitive of channels, `select` and joins in both
//!   modes: a fiber suspends on it, a thread waits on its condition variable.
//! - The fiber's guard page, which turns a stack overflow into the same error
//!   as on a thread, and the offload of `blocking_io` to I/O threads.
//!
//! # Model
//!
//! A task still runs to completion on one OS thread: a fiber is created by
//! the worker that starts its task and is only ever resumed there (it is
//! *pinned*). The runtime keeps state in thread-local storage that is the
//! running task's -- the collector's mutator record (`FiberMutator`), the
//! current task, the scopes and groups it has open, its priority, its
//! run-time budgets, database scopes and transactions, and the last errors
//! of its file, network, TLS and database calls -- and a switch exchanges
//! all of it, so code on a fiber sees its own. Code that tracks *who* does
//! something (a lazy global's initialisation) uses the fiber's
//! [`identity`], not the thread's. `agents/FIBERS_TLS_AUDIT.md` lists every
//! thread-local and why each is swapped or left per thread.
//! Moving a suspended fiber to another thread would need every such access
//! re-read after a switch; that is not done.
//!
//! A worker runs, in order: the fiber in its *run-next* slot, the fibers in
//! its ready queue, then new tasks (its deque, the injectors, stealing).
//! Every 61st pick takes a new task first, so tasks waiting to start are
//! never starved by a worker's own fibers.
//!
//! # Run-next and its bound
//!
//! A send or receive that readies a fiber suspended on the same worker
//! puts it in the run-next slot (a fiber already there moves to the back
//! of the ready queue); one suspended on another worker goes to that
//! worker's inbox, which wakes it if it sleeps. A ping-pong pair -- two
//! fibers that keep readying each other -- would otherwise keep a worker to
//! itself: after [`RUN_NEXT_STREAK`] picks from the slot in a row, or
//! [`RUN_NEXT_SLICE`] of them, the next pick comes from the ready queue.
//!
//! # Waiting
//!
//! A fiber waits on a [`WaitQueue`]: it marks itself *parking*, adds itself
//! to the queue under the lock the caller holds, releases the lock and
//! suspends -- inside a `safepoint::blocking` region, so it is parked for
//! the collector with its stack scanned, exactly like a waiting thread. A
//! waker takes it off the queue and readies it: a fiber that is still
//! parking (its worker has not finished switching away from it) is marked
//! *notified* and put back in the ready queue by its worker right after
//! the switch. Every wait re-checks its condition, so an early or spurious
//! wake-up only costs a look.
//!
//! # Blocking calls
//!
//! A fiber that blocked its OS thread would block every fiber pinned to
//! it, and a fiber waiting for one of those would deadlock. So
//! `blocking_io` on a fiber runs its function on an I/O thread and suspends
//! the fiber until it returns (the function touches neither the GC heap
//! nor Codira values, which is what makes moving it sound). Foreign code
//! that blocks without `blocking_io` still blocks the worker.
use std::{
    cell::{Cell, RefCell, UnsafeCell},
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use codira_memory::gc::safepoint::{self, FiberMutator};
use corosensei::{
    stack::{DefaultStack, Stack},
    Coroutine, CoroutineResult, Yielder,
};
use parking_lot::{Condvar, Mutex, MutexGuard};

use super::{scheduler, Job, TaskCtx};

/// Stack size of a fiber: a worker thread's (`scheduler`), so a task
/// recurses as deep as it would on a thread.
const STACK_SIZE: usize = 8 * 1024 * 1024;

/// Stacks a worker keeps for its next fibers.
const STACK_POOL: usize = 16;

/// Picks from the run-next slot in a row before the ready queue gets one.
pub(super) const RUN_NEXT_STREAK: u32 = 64;

/// The longest a streak of run-next picks lasts.
pub(super) const RUN_NEXT_SLICE: Duration = Duration::from_millis(1);

/// Every this many picks, a worker looks for a new task before its fibers.
const NEW_TASK_EVERY: u32 = 61;

/// Whether tasks run as fibers: `CODIRA_TASK_FIBERS=1`, read once.
pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = std::env::var("CODIRA_TASK_FIBERS").is_ok_and(|value| value == "1");
        if on && !supported() {
            log::warn!(
                "CODIRA_TASK_FIBERS=1 is not supported on this platform; tasks run on threads"
            );
        }
        on && supported()
    })
}

/// Fibers need the guard-page handler, which is written for these.
fn supported() -> bool {
    cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}

/// [`Fiber::state`]: running, or ready to run.
const RUNNING: u8 = 0;
/// [`Fiber::state`]: suspending to wait; its worker has not yet switched
/// away from it.
const PARKING: u8 = 1;
/// [`Fiber::state`]: suspended, waiting for a wake-up.
const PARKED: u8 = 2;
/// [`Fiber::state`]: woken while it was still parking.
const NOTIFIED: u8 = 3;

/// One task's fiber.
pub(super) struct Fiber {
    /// Unique for the process's life: the identity of the task it runs
    /// (`identity`).
    id: u64,
    state: AtomicU8,
    /// The worker it is pinned to.
    owner: Arc<Inbox>,
    /// Touched only by the owner's thread, while the fiber is not running
    /// or by the switch itself.
    body: UnsafeCell<Option<Body>>,
}

// SAFETY: `body` is only touched on the owner's thread (see `resume`);
// everything else is atomic or locked.
unsafe impl Send for Fiber {}
// SAFETY: as above.
unsafe impl Sync for Fiber {}

struct Body {
    coroutine: Coroutine<(), (), (), DefaultStack>,
    mutator: FiberMutator,
    task: TaskTls,
    /// The fiber's yielder, once it has started.
    yielder: *const Yielder<(), ()>,
    /// The fiber's guard page, `[low, high)`.
    guard: (usize, usize),
}

/// The task-level thread-local state a switch exchanges: whatever a task
/// sets in one runtime call and reads in a later one (between which it may
/// suspend).
#[derive(Default)]
struct TaskTls {
    current: Option<Arc<TaskCtx>>,
    priority: scheduler::Priority,
    budgets: crate::fuel::FiberBudgets,
    db_scopes: Vec<i64>,
    db_transactions: Vec<i64>,
    open: Vec<super::Open>,
    tls_error: String,
    db_error: i32,
    db_schema_error: String,
    fs_error: i32,
    net_error: i32,
    huge_pages: u32,
}

impl TaskTls {
    /// Exchanges `self` with the thread's.
    fn swap(&mut self) {
        super::CURRENT
            .with(|current| std::mem::swap(&mut *current.borrow_mut(), &mut self.current));
        self.priority = scheduler::set_current_priority(self.priority);
        crate::fuel::swap_fiber_budgets(&mut self.budgets);
        crate::native_db::swap_fiber_scopes(&mut self.db_scopes);
        crate::native_db::swap_fiber_transactions(&mut self.db_transactions);
        super::swap_fiber_open(&mut self.open);
        crate::native_tls::swap_fiber_last_error(&mut self.tls_error);
        crate::native_db::swap_fiber_os_error(&mut self.db_error);
        crate::native_db::table::swap_fiber_schema_error(&mut self.db_schema_error);
        crate::native_fs::swap_fiber_os_error(&mut self.fs_error);
        crate::native_net::swap_fiber_os_error(&mut self.net_error);
        crate::native_memory::swap_fiber_huge_pages(&mut self.huge_pages);
    }
}

/// A worker's inbox: fibers readied by other threads.
pub(super) struct Inbox {
    queue: Mutex<VecDeque<Arc<Fiber>>>,
    pending: AtomicUsize,
    /// The worker is asleep (or about to be) and must be woken for a push.
    asleep: AtomicBool,
}

/// The fiber side of a worker.
struct FiberWorker {
    inbox: Arc<Inbox>,
    ready: VecDeque<Arc<Fiber>>,
    run_next: Option<Arc<Fiber>>,
    streak: u32,
    streak_started: Instant,
    picks: u32,
    /// Fibers created here and not yet finished.
    live: usize,
    stacks: Vec<DefaultStack>,
}

thread_local! {
    /// The fiber side of this worker, while it runs in fiber mode.
    static WORKER: RefCell<Option<FiberWorker>> = const { RefCell::new(None) };
    /// The fiber running on this thread, null between fibers.
    static RUNNING_FIBER: Cell<*const Fiber> = const { Cell::new(std::ptr::null()) };
    /// The running fiber's yielder.
    static YIELDER: Cell<*const Yielder<(), ()>> = const { Cell::new(std::ptr::null()) };
    /// The running fiber's guard page, read by the fault handler.
    static GUARD_PAGE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Whether code is running on a fiber on this thread.
#[inline]
pub(super) fn on_fiber() -> bool {
    !RUNNING_FIBER.with(Cell::get).is_null()
}

/// The identity of the fiber running on this thread, if any: what code
/// that tracks *who* is doing something (a lazy global's initialisation)
/// must use instead of the thread, which runs other fibers meanwhile.
pub(crate) fn identity() -> Option<u64> {
    let fiber = RUNNING_FIBER.with(Cell::get);
    // SAFETY: the worker holds an `Arc` of the running fiber while it runs.
    (!fiber.is_null()).then(|| unsafe { (*fiber).id })
}

/// The fiber running on this thread.
fn current() -> Arc<Fiber> {
    let fiber = RUNNING_FIBER.with(Cell::get);
    assert!(!fiber.is_null(), "not on a fiber");
    // SAFETY: the worker holds an `Arc` of the running fiber for as long
    // as it runs (see `resume`).
    unsafe {
        Arc::increment_strong_count(fiber);
        Arc::from_raw(fiber)
    }
}

/// Makes the current worker thread a fiber worker.
pub(super) fn register_worker() {
    install_fault_handler();
    ensure_alternate_signal_stack();
    WORKER.with(|worker| {
        *worker.borrow_mut() = Some(FiberWorker {
            inbox: Arc::new(Inbox {
                queue: Mutex::new(VecDeque::new()),
                pending: AtomicUsize::new(0),
                asleep: AtomicBool::new(false),
            }),
            ready: VecDeque::new(),
            run_next: None,
            streak: 0,
            streak_started: Instant::now(),
            picks: 0,
            live: 0,
            stacks: Vec::new(),
        });
    });
}

/// Fibers created on this worker and not yet finished.
pub(super) fn live() -> usize {
    WORKER.with(|worker| worker.borrow().as_ref().map_or(0, |worker| worker.live))
}

/// Whether this worker has a fiber to run (or one waiting in its inbox).
pub(super) fn has_work() -> bool {
    WORKER.with(|worker| {
        worker.borrow().as_ref().is_some_and(|worker| {
            worker.run_next.is_some()
                || !worker.ready.is_empty()
                || worker.inbox.pending.load(Ordering::SeqCst) > 0
        })
    })
}

/// Whether this worker has another fiber ready besides the running one.
pub(super) fn others_ready() -> bool {
    WORKER.with(|worker| {
        worker.borrow().as_ref().is_some_and(|worker| {
            worker.run_next.is_some()
                || !worker.ready.is_empty()
                || worker.inbox.pending.load(Ordering::Relaxed) > 0
        })
    })
}

/// Marks this worker asleep (or awake): a push to its inbox must (need not)
/// wake it. `SeqCst`, against the pusher's count-then-flag (see `schedule`).
pub(super) fn set_asleep(asleep: bool) {
    WORKER.with(|worker| {
        if let Some(worker) = worker.borrow().as_ref() {
            worker.inbox.asleep.store(asleep, Ordering::SeqCst);
        }
    });
}

/// The next fiber to run on this worker, by run-next, then the ready
/// queue. `None` when there is none, or when it is time to look for a new
/// task first (every [`NEW_TASK_EVERY`] picks).
pub(super) fn next() -> Option<Arc<Fiber>> {
    WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        let worker = worker.as_mut()?;
        if worker.inbox.pending.load(Ordering::SeqCst) > 0 {
            let mut inbox = worker.inbox.queue.lock();
            worker
                .inbox
                .pending
                .fetch_sub(inbox.len(), Ordering::SeqCst);
            worker.ready.extend(inbox.drain(..));
        }
        worker.picks = worker.picks.wrapping_add(1);
        if worker.picks % NEW_TASK_EVERY == 0 {
            return None;
        }
        if let Some(fiber) = worker.run_next.take() {
            if worker.streak == 0 {
                worker.streak_started = Instant::now();
            }
            if worker.streak < RUN_NEXT_STREAK && worker.streak_started.elapsed() < RUN_NEXT_SLICE {
                worker.streak += 1;
                return Some(fiber);
            }
            // The streak is used up: the ready queue goes first.
            worker.ready.push_back(fiber);
        }
        worker.streak = 0;
        worker.ready.pop_front()
    })
}

/// Starts `job` as a fiber on this worker and runs it until it first
/// suspends or finishes.
pub(super) fn start(job: Job) {
    let (stack, owner) = WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        let worker = worker.as_mut().expect("fibers start on fiber workers");
        worker.live += 1;
        scheduler::scheduler()
            .counters()
            .fibers
            .fetch_add(1, Ordering::Relaxed);
        let stack = worker.stacks.pop();
        (stack, Arc::clone(&worker.inbox))
    });
    let stack = match stack {
        Some(stack) => stack,
        None => DefaultStack::new(STACK_SIZE)
            .unwrap_or_else(|e| super::fatal(&format!("could not allocate a task stack: {e}"))),
    };
    let base = stack.base().get();
    let limit = stack.limit().get();
    let page = page_size();
    let mutator = FiberMutator::new(base);
    let coroutine = Coroutine::with_stack(stack, move |yielder: &Yielder<(), ()>, ()| {
        YIELDER.with(|current| current.set(std::ptr::from_ref(yielder)));
        super::run(job);
    });
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let fiber = Arc::new(Fiber {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        state: AtomicU8::new(RUNNING),
        owner,
        body: UnsafeCell::new(Some(Body {
            coroutine,
            mutator,
            task: TaskTls::default(),
            yielder: std::ptr::null(),
            // `limit` is the lowest address of the mapping, guard page
            // included.
            guard: (limit, limit + page),
        })),
    });
    resume(&fiber);
}

/// Runs `fiber` (pinned to this worker, ready) until it suspends or
/// finishes, and files it accordingly.
pub(super) fn resume(fiber: &Arc<Fiber>) {
    // SAFETY: only the owner's thread touches the body, and the fiber is
    // not running (it is ready, and this thread is in its scheduler loop).
    let body = unsafe { &mut *fiber.body.get() }
        .as_mut()
        .expect("a finished fiber was resumed");
    RUNNING_FIBER.with(|running| running.set(Arc::as_ptr(fiber)));
    GUARD_PAGE.with(|guard| guard.set(body.guard));
    // SAFETY: this thread is the fiber's, and is in its scheduler loop,
    // outside any guard.
    let thread = unsafe { body.mutator.switch_in() };
    body.task.swap();
    YIELDER.with(|yielder| yielder.set(body.yielder));
    let result = body.coroutine.resume(());
    body.yielder = YIELDER.with(|yielder| yielder.replace(std::ptr::null()));
    body.task.swap();
    // SAFETY: the fiber suspended inside a blocking region, or finished;
    // `thread` is what `switch_in` returned.
    unsafe { body.mutator.switch_out(thread) };
    GUARD_PAGE.with(|guard| guard.set((0, 0)));
    RUNNING_FIBER.with(|running| running.set(std::ptr::null()));
    match result {
        CoroutineResult::Yield(()) => {
            match fiber
                .state
                .compare_exchange(PARKING, PARKED, Ordering::AcqRel, Ordering::Acquire)
            {
                // Parked: a waker readies it.
                Ok(_) => {}
                // Woken while it was parking, or yielding: ready again.
                Err(_) => {
                    fiber.state.store(RUNNING, Ordering::Release);
                    WORKER.with(|worker| {
                        if let Some(worker) = worker.borrow_mut().as_mut() {
                            worker.ready.push_back(Arc::clone(fiber));
                        }
                    });
                }
            }
        }
        CoroutineResult::Return(()) => finish(fiber),
    }
}

/// Releases a finished fiber's stack (to the pool) and its registration.
fn finish(fiber: &Arc<Fiber>) {
    // SAFETY: as in `resume`; the fiber has finished.
    let body = unsafe { &mut *fiber.body.get() }
        .take()
        .expect("a fiber finished twice");
    let Body {
        coroutine, mutator, ..
    } = body;
    drop(mutator);
    let stack = coroutine.into_stack();
    WORKER.with(|worker| {
        if let Some(worker) = worker.borrow_mut().as_mut() {
            worker.live -= 1;
            if worker.stacks.len() < STACK_POOL {
                worker.stacks.push(stack);
            }
        }
    });
}

/// Readies `fiber` if it is suspended waiting; does nothing if it is
/// running or already ready (its wait re-checks its condition).
fn wake(fiber: Arc<Fiber>) {
    loop {
        match fiber.state.load(Ordering::Acquire) {
            PARKED => {
                if fiber
                    .state
                    .compare_exchange(PARKED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    schedule(fiber);
                    return;
                }
            }
            PARKING => {
                if fiber
                    .state
                    .compare_exchange(PARKING, NOTIFIED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// Puts a readied fiber where its worker runs it: this worker's run-next
/// slot when it is pinned here, its own worker's inbox otherwise.
fn schedule(fiber: Arc<Fiber>) {
    let local = WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        match worker.as_mut() {
            Some(worker) if Arc::ptr_eq(&worker.inbox, &fiber.owner) => {
                if let Some(previous) = worker.run_next.replace(fiber) {
                    worker.ready.push_back(previous);
                }
                None
            }
            _ => Some(fiber),
        }
    });
    let Some(fiber) = local else {
        return;
    };
    let owner = Arc::clone(&fiber.owner);
    owner.queue.lock().push_back(fiber);
    owner.pending.fetch_add(1, Ordering::SeqCst);
    if owner.asleep.load(Ordering::SeqCst) {
        scheduler::scheduler().wake_sleepers();
    }
}

/// Suspends the running fiber, which has marked itself parking (or not, to
/// just let others run), inside a blocking region so the collector scans
/// it while it is away.
fn suspend() {
    let yielder = YIELDER.with(Cell::get);
    assert!(!yielder.is_null(), "a fiber without a yielder suspended");
    safepoint::blocking(|| {
        // SAFETY: the yielder belongs to the running fiber's coroutine,
        // which is alive while it runs.
        unsafe { (*yielder).suspend(()) }
    });
}

/// Lets the worker's other ready fibers -- and tasks waiting to start --
/// run before the current one goes on: for loops that wait by polling
/// (`select` with `default`, `cancelled()`), which would otherwise keep a
/// worker from the tasks they wait for.
pub(super) fn yield_now() {
    if on_fiber() && (others_ready() || scheduler::scheduler().has_queued()) {
        suspend();
    }
}

/// Where tasks wait: the fibers suspended on it and a condition variable
/// for threads. Used with a mutex the caller holds; wake-ups happen under
/// it.
pub(crate) struct WaitQueue {
    condvar: Condvar,
    fibers: Mutex<Vec<Arc<Fiber>>>,
}

impl WaitQueue {
    pub(crate) const fn new() -> WaitQueue {
        WaitQueue {
            condvar: Condvar::new(),
            fibers: parking_lot::const_mutex(Vec::new()),
        }
    }

    /// Wakes every waiter.
    pub(crate) fn notify_all(&self) {
        self.condvar.notify_all();
        let fibers = std::mem::take(&mut *self.fibers.lock());
        for fiber in fibers {
            wake(fiber);
        }
    }

    /// Wakes one waiter: a fiber if one waits, else a thread.
    pub(crate) fn notify_one(&self) {
        let fiber = {
            let mut fibers = self.fibers.lock();
            (!fibers.is_empty()).then(|| fibers.remove(0))
        };
        match fiber {
            Some(fiber) => wake(fiber),
            None => {
                self.condvar.notify_one();
            }
        }
    }

    /// Waits until woken, with `guard`'s lock released meanwhile: a fiber
    /// suspends (inside a blocking region), a thread waits on the
    /// condition variable -- inside the blocking region the caller holds,
    /// as the scheduler's compensation (`block_begin`) is the caller's.
    /// Returns with the lock held again. Wake-ups may be spurious.
    pub(crate) fn wait<T>(&self, guard: &mut MutexGuard<'_, T>) {
        if on_fiber() {
            let fiber = current();
            scheduler::scheduler()
                .counters()
                .fiber_suspends
                .fetch_add(1, Ordering::Relaxed);
            fiber.state.store(PARKING, Ordering::Release);
            self.fibers.lock().push(fiber);
            MutexGuard::unlocked(guard, suspend);
        } else {
            self.condvar.wait(guard);
        }
    }
}

// ---- the guard page -----------------------------------------------------

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use guard::{ensure_alternate_signal_stack, install_fault_handler, page_size};

/// Elsewhere fiber mode is never on (`supported`); these only keep the
/// module building.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod guard_stubs {
    pub(super) fn page_size() -> usize {
        4096
    }
    pub(super) fn install_fault_handler() {}
    pub(super) fn ensure_alternate_signal_stack() {}
}
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
use guard_stubs::{ensure_alternate_signal_stack, install_fault_handler, page_size};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod guard {
    use std::{cell::Cell, sync::OnceLock};

    use super::GUARD_PAGE;
    pub(super) fn page_size() -> usize {
        // SAFETY: `sysconf` has no preconditions.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(size).unwrap_or(4096)
    }

    /// The handler that was installed before [`install_fault_handler`]'s.
    static PREVIOUS_SEGV: OnceLock<libc::sigaction> = OnceLock::new();

    /// Installs, once, a `SIGSEGV`/`SIGBUS` handler that reports a fault in
    /// the running fiber's guard page as a stack overflow -- the message and
    /// abort the standard library gives a thread that overflows its stack --
    /// and hands every other fault to the handler installed before it.
    pub(super) fn install_fault_handler() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            for signal in [libc::SIGSEGV, libc::SIGBUS] {
                // SAFETY: a plain `sigaction` whose handler only reads
                // thread-local cells, writes to stderr and aborts or chains.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = fault_handler as *const () as usize;
                    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut previous: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(signal, &action, &mut previous);
                    if signal == libc::SIGSEGV {
                        let _ = PREVIOUS_SEGV.set(previous);
                    } else {
                        let _ = PREVIOUS_BUS.set(previous);
                    }
                }
            }
        });
    }

    static PREVIOUS_BUS: OnceLock<libc::sigaction> = OnceLock::new();

    extern "C" fn fault_handler(
        signal: libc::c_int,
        info: *mut libc::siginfo_t,
        context: *mut libc::c_void,
    ) {
        // SAFETY: the kernel passes a valid `siginfo_t` to an `SA_SIGINFO`
        // handler.
        let address = unsafe { (*info).si_addr() } as usize;
        let (low, high) = GUARD_PAGE.with(Cell::get);
        if address >= low && address < high {
            report_overflow();
        }
        let previous = if signal == libc::SIGSEGV {
            PREVIOUS_SEGV.get()
        } else {
            PREVIOUS_BUS.get()
        };
        match previous {
            Some(previous)
                if previous.sa_sigaction != libc::SIG_DFL
                    && previous.sa_sigaction != libc::SIG_IGN =>
            {
                if previous.sa_flags & libc::SA_SIGINFO != 0 {
                    // SAFETY: the previous handler was installed for this
                    // signal with this signature.
                    let handler: extern "C" fn(
                        libc::c_int,
                        *mut libc::siginfo_t,
                        *mut libc::c_void,
                    ) = unsafe { std::mem::transmute(previous.sa_sigaction) };
                    handler(signal, info, context);
                } else {
                    // SAFETY: as above, the one-argument form.
                    let handler: extern "C" fn(libc::c_int) =
                        unsafe { std::mem::transmute(previous.sa_sigaction) };
                    handler(signal);
                }
            }
            _ => {
                // Default action: restore it and return, so the fault happens
                // again and kills the process as it would have.
                // SAFETY: resetting a signal's disposition.
                unsafe {
                    let mut default: libc::sigaction = std::mem::zeroed();
                    default.sa_sigaction = libc::SIG_DFL;
                    libc::sigaction(signal, &default, std::ptr::null_mut());
                }
            }
        }
    }

    /// Writes the standard library's stack-overflow message and aborts; only
    /// async-signal-safe calls.
    fn report_overflow() -> ! {
        let mut name = [0u8; 64];
        // SAFETY: `pthread_getname_np` writes at most `len` bytes, terminated.
        let named = unsafe {
            libc::pthread_getname_np(libc::pthread_self(), name.as_mut_ptr().cast(), name.len())
        } == 0;
        let length = if named {
            name.iter().position(|&b| b == 0).unwrap_or(0)
        } else {
            0
        };
        let parts: [&[u8]; 4] = [
            b"\nthread '",
            if length > 0 {
                &name[..length]
            } else {
                b"<unknown>"
            },
            b"' has overflowed its stack\n",
            b"fatal runtime error: stack overflow, aborting\n",
        ];
        for part in parts {
            // SAFETY: writing a valid buffer to stderr.
            unsafe { libc::write(2, part.as_ptr().cast(), part.len()) };
        }
        std::process::abort()
    }

    /// Gives the current thread an alternate signal stack if it has none, so
    /// the fault handler can run when the fiber's stack is exhausted.
    pub(super) fn ensure_alternate_signal_stack() {
        // SAFETY: querying and setting this thread's alternate stack; the
        // memory is leaked on purpose (it lives as long as the thread, and a
        // worker in fiber mode never exits while it has fibers).
        unsafe {
            let mut current: libc::stack_t = std::mem::zeroed();
            if libc::sigaltstack(std::ptr::null(), &mut current) != 0 {
                return;
            }
            if current.ss_flags & libc::SS_DISABLE == 0 {
                return;
            }
            let size = libc::SIGSTKSZ.max(64 * 1024);
            let memory = Box::leak(vec![0u8; size].into_boxed_slice());
            let stack = libc::stack_t {
                ss_sp: memory.as_mut_ptr().cast(),
                ss_flags: 0,
                ss_size: size,
            };
            libc::sigaltstack(&stack, std::ptr::null_mut());
        }
    }
}

// ---- blocking calls on a fiber -------------------------------------------

/// The I/O threads that run `blocking_io` functions for fibers.
struct IoPool {
    jobs: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
    work: Condvar,
    idle: AtomicUsize,
}

fn io_pool() -> &'static IoPool {
    static POOL: OnceLock<IoPool> = OnceLock::new();
    POOL.get_or_init(|| IoPool {
        jobs: Mutex::new(VecDeque::new()),
        work: Condvar::new(),
        idle: AtomicUsize::new(0),
    })
}

/// How long an idle I/O thread waits for work before it exits.
const IO_IDLE: Duration = Duration::from_secs(10);

fn submit(job: Box<dyn FnOnce() + Send>) {
    let pool = io_pool();
    let mut jobs = pool.jobs.lock();
    jobs.push_back(job);
    if pool.idle.load(Ordering::SeqCst) >= jobs.len() {
        pool.work.notify_one();
        return;
    }
    drop(jobs);
    // Every I/O thread is busy: start another. A blocking call may wait for
    // another task, so the pool is not bounded (as compensation is not).
    std::thread::Builder::new()
        .name("codira-io".to_string())
        .spawn(|| io_thread(io_pool()))
        .unwrap_or_else(|e| super::fatal(&format!("could not start an I/O thread: {e}")));
}

fn io_thread(pool: &'static IoPool) {
    let mut jobs = pool.jobs.lock();
    loop {
        if let Some(job) = jobs.pop_front() {
            drop(jobs);
            job();
            jobs = pool.jobs.lock();
            continue;
        }
        pool.idle.fetch_add(1, Ordering::SeqCst);
        let timed_out = pool.work.wait_for(&mut jobs, IO_IDLE).timed_out();
        pool.idle.fetch_sub(1, Ordering::SeqCst);
        if timed_out && jobs.is_empty() {
            return;
        }
    }
}

/// Where an offloaded call reports that it returned.
struct Done {
    returned: Mutex<bool>,
    waiters: WaitQueue,
}

/// Runs `f` on an I/O thread while the current fiber is suspended, and
/// returns its result.
pub(super) fn offload<R: Send, F: FnOnce() -> R + Send>(f: F) -> R {
    let mut call = Some(f);
    let mut result: Option<R> = None;
    let done = Arc::new(Done {
        returned: Mutex::new(false),
        waiters: WaitQueue::new(),
    });
    {
        let call_ptr = std::ptr::from_mut(&mut call) as usize;
        let result_ptr = std::ptr::from_mut(&mut result) as usize;
        let done = Arc::clone(&done);
        let job = move || {
            // SAFETY: the fiber that owns `call` and `result` is suspended
            // until `returned` is set below, and nothing else touches them.
            unsafe {
                let call = (*(call_ptr as *mut Option<F>)).take().expect("called once");
                *(result_ptr as *mut Option<R>) = Some(call());
            }
            let mut returned = done.returned.lock();
            *returned = true;
            done.waiters.notify_all();
        };
        let job: Box<dyn FnOnce() + Send + '_> = Box::new(job);
        // SAFETY: the job only reaches `call` and `result` through the
        // pointers above, which outlive it: this function does not return
        // before the job has set `returned`, its last access to them.
        let job: Box<dyn FnOnce() + Send + 'static> = unsafe { std::mem::transmute(job) };
        submit(job);
    }
    let mut returned = done.returned.lock();
    while !*returned {
        done.waiters.wait(&mut returned);
    }
    drop(returned);
    result.expect("the offloaded call returned")
}
