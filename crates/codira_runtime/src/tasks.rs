//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - The runtime half of Codira's structured concurrency: the worker pool that
//!   runs `spawn`ed tasks, the `scope`s that join them, and the bounded
//!   blocking channels they talk through. Compiled code reaches these through
//!   the dispatch table under the `codira.scope_*` / `codira.channel_*` names
//!   `codira_codegen::intrinsics::task_functions` declares.
//!
//! # Scheduling
//!
//! Tasks run on the work-stealing scheduler in `scheduler` (per-worker
//! deques, priority classes, join helping, compensation for waits); see its
//! documentation. A `group` (see `group`) is a set of tasks whose results
//! come back when it ends.
//!
//! # The task tree and cancellation
//!
//! Every `scope` and `group` is a [`TaskSet`] that records the task that
//! opened it, so the sets form a tree rooted at the host call (or at a
//! [`CancelToken`]). A task is cancelled when its set cancels it or any
//! task above it is cancelled; `cancelled()` reads that. Only a group
//! cancels on its own (the tasks after a failed one); a `scope` never does,
//! and never skips a task -- its tasks talk through channels, and skipping
//! one could leave another waiting forever. Nothing is interrupted: a
//! cancelled task stops where its code checks `cancelled()`, and every
//! `scope` and `group` on its way out is joined and freed as usual, which is
//! what releases its channels and buffers.
//!
//! In every build, starting a task of a set that has already been joined,
//! or freeing a group before joining it, stops the process with a message;
//! debug builds also check, when each task ends, that its set was not
//! joined while it ran ("a task outlived its scope").
//!
//! # Scopes and channels
//!
//! A scope counts its unfinished tasks; `codira.scope_end` waits for the
//! count to reach zero (helping first, see the scheduler). A channel belongs to
//! the scope that created it and is freed with it, after every task of the
//! scope has finished -- the compiler guarantees no code can name the channel
//! after that (see `codira_hir::expr::validator::tasks`).
//!
//! Elements are values of any size that may cross between tasks
//! (`codira_hir::send`), copied in and out by value; the compiler has already
//! copied the arrays in them, so tasks share nothing mutable. The elements
//! live in a lock-free bounded ring (`ring`); a send or receive takes no lock
//! unless it has to sleep. A channel whose elements hold references
//! registers the ring's words, once, as a root span the collector scans in
//! place. A channel whose senders and receivers do not
//! match up blocks forever, as in any language with blocking channels: a
//! `scope` waiting for such a task never ends.
//!
//! # `select`
//!
//! `codira.channel_select` waits on several channel operations at once and
//! performs exactly one. It tries them, lock-free, starting from one chosen
//! uniformly at random -- so a select that keeps finding several ready arms
//! serves each of them, and none starves. If none can proceed it returns
//! "default" when the select has a `default` arm; otherwise it registers one
//! waiter on every channel, tries once more, and sleeps. Every change to a
//! channel's ring (a send or receive, plain or by a select) wakes the select
//! waiters registered on it (`Channel::wake` says why no wake-up is lost),
//! so the select sleeps until something it waits on changes -- it never
//! polls. Woken, it tries again; another task may have taken the value
//! first, in which case it sleeps again. Before it returns it removes its
//! registration from every channel. A sleeping select counts as blocked for
//! the scheduler, exactly like a blocked send or receive.
//!
//! `codira.channel_select_timeout` is the same with a deadline: a thread
//! sleeps until then at the latest, a fiber sets an alarm (`timer`). The
//! operations are tried once more after the deadline, so one that became
//! possible at the last moment still wins.
//!
//! # Collections
//!
//! A task runs Codira code, so it holds a mutator guard
//! (`codira_memory::gc::safepoint`) for as long as its entry runs: a
//! collection stops it at its next allocation and scans its stack. Every
//! wait here -- a channel operation, a `select`, a scope join -- runs inside a
//! blocking region, so a waiting task is already parked and never holds up a
//! collection (nor can a collection deadlock with it). The *transfer* of an
//! element -- from the sender's stack slot into the ring, from the ring into
//! the receiver's -- always runs on a running thread, outside the blocking
//! region (see `transfer`): an element may hold references, and a collection
//! must never look at the slot and the ring while one of them is being
//! written, or it could miss the value in both. A channel's lock (taken only
//! to sleep or to wake sleepers) is only ever held for a few instructions --
//! never across an allocation or a safepoint -- so a running thread that
//! takes it delays a collection by no more than that. A task's arguments that
//! hold references are kept in a root region from `spawn` until the task has
//! finished.
//!
//! # Sessions
//!
//! `codira.session_open` makes the two endpoints of a session: two channels
//! of capacity one, one each way, and two endpoint records naming them
//! crosswise. Everything belongs to the scope, like a channel. A session
//! operation passes its payload's size, because one session carries
//! different types at different steps; the compiler has checked that both
//! sides agree on every step (`codira_hir::expr::session`).
mod fiber;
mod group;
mod in_flight;
#[cfg(target_os = "linux")]
mod reactor;
/// Fibers, and so the sockets they wait on, are Linux only.
#[cfg(not(target_os = "linux"))]
mod reactor {
    pub(super) fn active() -> bool {
        false
    }
    pub(super) fn poll(_wait: bool) {}
    pub(super) fn wake_poller() {}
}
mod ring;
mod scheduler;
mod timer;

use std::{
    cell::{Cell, RefCell},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use codira_memory::gc::safepoint::blocking;
pub(crate) use fiber::{identity as fiber_identity, WaitQueue};
#[cfg(target_os = "linux")]
pub(crate) use fiber::{on_fiber, yield_now as fiber_yield};
use parking_lot::Mutex;
#[cfg(target_os = "linux")]
pub(crate) use reactor::{Interest, Source};
use scheduler::scheduler;
pub use scheduler::{blocking_io, stats, with_priority, Priority, SchedulerStats};

/// Whether tasks run as fibers in this process (`CODIRA_TASK_FIBERS=1`,
/// read once; see `fiber`).
pub fn fibers_enabled() -> bool {
    fiber::enabled()
}

use crate::{FunctionDefinition, IntoFunctionDefinition};

/// The largest session payload, in bytes: an `i128`.
const MAX_ELEMENT_SIZE: usize = 16;

/// A `scope` task's entry point: a compiler-generated trampoline that
/// unpacks its arguments and calls the spawned function.
type TaskEntry = extern "C" fn(*mut u8);

/// A queued task.
pub(crate) struct Job {
    /// The trampoline: a [`TaskEntry`] for a scope's task, a
    /// [`group::GroupEntry`] for a group's.
    entry: usize,
    /// The task's argument bytes, 16-byte aligned like any scalar needs.
    args: Box<[u128]>,
    /// When the arguments hold references: a copy of them the collector
    /// scans, until the task has finished (see `in_flight`). Boxed, so a
    /// task of scalars pays one null word for it.
    roots: Option<Box<in_flight::RootedArgs>>,
    owner: Owner,
    /// The task's position among its set's tasks, in spawn order.
    index: usize,
    priority: Priority,
}

/// What a task belongs to. Holding it keeps the set's channels (or result
/// storage) alive while the task runs.
enum Owner {
    Scope(Arc<ScopeState>),
    Group(Arc<group::GroupState>),
}

impl Job {
    fn set(&self) -> &Arc<TaskSet> {
        match &self.owner {
            Owner::Scope(scope) => &scope.set,
            Owner::Group(group) => &group.set,
        }
    }

    /// Identifies the set the task belongs to (see `take_own_child`).
    fn owner_id(&self) -> usize {
        Arc::as_ptr(self.set()) as usize
    }
}

/// The tasks of one `scope` or `group`, and its place in the task tree.
///
/// # Cancellation
///
/// A task is *cancelled* when its index is at least its set's `cancel_from`,
/// or when the task that opened its set is cancelled (and so on up the
/// tree). Only a group lowers `cancel_from`: when its task `i` fails, every
/// task after it is cancelled. Cancellation is cooperative: `cancelled()`
/// reports it, and a group does not start a task it has cancelled; nothing
/// is interrupted (see `group` for why that is what makes it safe).
pub(crate) struct TaskSet {
    /// Tasks spawned and not yet finished.
    pending: AtomicUsize,
    lock: Mutex<()>,
    finished: WaitQueue,
    /// The task that opened the set; `None` on a thread that is not running
    /// a task (the host), unless a [`CancelToken`] is in force.
    parent: Option<Arc<TaskCtx>>,
    /// Tasks with this index or above are cancelled.
    cancel_from: AtomicUsize,
    /// The next task's index.
    next_index: AtomicUsize,
    /// The set has been joined; no task of it may run any more.
    ended: AtomicBool,
    /// Where the arguments of its tasks that hold references are kept
    /// while they run; made by the first such spawn.
    arg_roots: std::sync::OnceLock<Arc<in_flight::ArgRoots>>,
}

/// A running task: which set it belongs to, and its index there.
pub(crate) struct TaskCtx {
    set: Arc<TaskSet>,
    index: usize,
}

thread_local! {
    /// The task running on this thread, innermost (a joining worker that
    /// runs one of its children replaces it for the duration).
    static CURRENT: RefCell<Option<Arc<TaskCtx>>> = const { RefCell::new(None) };
    /// The scopes and groups this thread has begun and not ended, in order.
    static OPEN: RefCell<Vec<Open>> = const { RefCell::new(Vec::new()) };
}

/// [`CURRENT`], through a function that is never inlined: a task's code
/// may suspend between two accesses and resume on another thread, and an
/// inlined access could reuse the address of the previous thread's slot
/// (see `fiber`).
#[inline(never)]
fn with_current<R>(f: impl FnOnce(&RefCell<Option<Arc<TaskCtx>>>) -> R) -> R {
    CURRENT.with(f)
}

/// [`OPEN`], as [`with_current`].
#[inline(never)]
fn with_open<R>(f: impl FnOnce(&RefCell<Vec<Open>>) -> R) -> R {
    OPEN.with(f)
}

impl TaskCtx {
    fn is_cancelled(&self) -> bool {
        let mut task = self;
        loop {
            if task.index >= task.set.cancel_from.load(Ordering::Acquire) {
                return true;
            }
            match &task.set.parent {
                Some(parent) => task = parent,
                None => return false,
            }
        }
    }
}

impl TaskSet {
    /// A set opened by the task running on this thread.
    fn new() -> Arc<TaskSet> {
        Arc::new(TaskSet {
            pending: AtomicUsize::new(0),
            lock: Mutex::new(()),
            finished: WaitQueue::new(),
            parent: with_current(|current| current.borrow().clone()),
            cancel_from: AtomicUsize::new(usize::MAX),
            next_index: AtomicUsize::new(0),
            ended: AtomicBool::new(false),
            arg_roots: std::sync::OnceLock::new(),
        })
    }

    /// The rooted copy of a new task's arguments, when they hold
    /// references (`rooted`); called by the spawning, running mutator.
    fn hold_args(
        &self,
        args: &[u128],
        size: usize,
        rooted: bool,
    ) -> Option<Box<in_flight::RootedArgs>> {
        rooted.then(|| {
            Box::new(
                self.arg_roots
                    .get_or_init(in_flight::ArgRoots::new)
                    .hold(args, size),
            )
        })
    }

    /// Accounts for a new task and returns its index.
    fn add(&self) -> usize {
        if self.ended.load(Ordering::Relaxed) {
            fatal("a task was spawned into a scope that has ended");
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.next_index.fetch_add(1, Ordering::Relaxed)
    }

    fn finish_one(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _lock = self.lock.lock();
            self.finished.notify_all();
        }
    }

    /// Waits until every task of the set has finished, running the ones
    /// still on top of this worker's deque itself (see the scheduler's
    /// "Joining"), and marks the set ended.
    fn join(self: &Arc<Self>) {
        let id = Arc::as_ptr(self) as usize;
        while self.pending.load(Ordering::Acquire) > 0 {
            let Some(job) = scheduler().take_own_child(id) else {
                break;
            };
            run(job);
        }
        if self.pending.load(Ordering::Acquire) > 0 {
            blocking(|| {
                let mut lock = self.lock.lock();
                wait_while(&self.finished, &mut lock, |_| {
                    self.pending.load(Ordering::Acquire) > 0
                });
            });
        }
        self.ended.store(true, Ordering::Release);
    }
}

/// Where task-local allocation regions plug in; today it does nothing.
///
/// A region would hold every object a task allocates that escape analysis
/// (the compiler's, not this module's) proves does not outlive the task,
/// and be released in one step when the task ends -- the end of
/// [`run`], after the task's body returned and, for a group's task, after
/// its result was copied into the group's root region. What a region must
/// never contain: anything reachable from a task's *result* (a group hands
/// it to the joining task) or from a channel (values that hold references
/// cross them). Until the compiler can prove that, no task allocates in a
/// region, so this stays empty and costs nothing.
struct TaskRegion;

impl TaskRegion {
    /// Called as a task's body starts, with a mutator guard held.
    #[inline(always)]
    fn begin() -> TaskRegion {
        TaskRegion
    }

    /// Called once the task's body (and, in a group, the copy of its
    /// result) is done, still with the mutator guard held.
    #[inline(always)]
    fn end(self) {}
}

/// Runs `job` on the current thread, as the current task.
fn run(job: Job) {
    let set = Arc::clone(job.set());
    if set.ended.load(Ordering::Acquire) {
        // The compiler joins every set before leaving it; a task that
        // starts after that is a runtime bug, and running it could touch
        // freed channels.
        fatal("a task outlived its scope");
    }
    if job.index >= set.cancel_from.load(Ordering::Acquire) {
        // A group cancelled it before it started: its result is never read
        // (see `group`).
        scheduler::note_skipped();
    } else {
        let task = Arc::new(TaskCtx {
            set: Arc::clone(&set),
            index: job.index,
        });
        let previous = with_current(|current| current.replace(Some(task)));
        let previous_priority = scheduler::set_current_priority(job.priority);
        {
            let _guard = codira_memory::gc::safepoint::enter();
            let region = TaskRegion::begin();
            let roots = job.roots;
            let mut args = job.args;
            match &job.owner {
                Owner::Scope(_) => {
                    // SAFETY: `scope_spawn` was given a trampoline of this
                    // signature.
                    let entry: TaskEntry =
                        unsafe { std::mem::transmute::<usize, TaskEntry>(job.entry) };
                    entry(args.as_mut_ptr().cast::<u8>());
                }
                Owner::Group(group) => group.run_task(job.entry, &mut args, job.index),
            }
            drop(roots);
            region.end();
        }
        scheduler::set_current_priority(previous_priority);
        with_current(|current| *current.borrow_mut() = previous);
        #[cfg(debug_assertions)]
        if set.ended.load(Ordering::Acquire) {
            fatal("a task outlived its scope");
        }
    }
    set.finish_one();
}

/// Whether the task running on this thread has been cancelled (see
/// [`TaskSet`]). False outside any task, unless a [`CancelToken`] in force
/// on the thread was cancelled.
pub fn is_cancelled() -> bool {
    with_current(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|task| task.is_cancelled())
    })
}

/// Lets the host cancel the tasks a call into Codira code spawns: inside
/// [`CancelToken::run`], every `scope` and `group` opened on this thread
/// hangs below the token in the task tree, so after
/// [`CancelToken::cancel`] (from any thread) `cancelled()` is true in every
/// task below it.
#[derive(Clone)]
pub struct CancelToken {
    task: Arc<TaskCtx>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// A token below the task running on this thread (if any): cancelling
    /// that task also cancels the token's tasks.
    pub fn new() -> CancelToken {
        let set = Arc::new(TaskSet {
            pending: AtomicUsize::new(0),
            lock: Mutex::new(()),
            finished: WaitQueue::new(),
            parent: with_current(|current| current.borrow().clone()),
            cancel_from: AtomicUsize::new(usize::MAX),
            next_index: AtomicUsize::new(1),
            ended: AtomicBool::new(false),
            arg_roots: std::sync::OnceLock::new(),
        });
        CancelToken {
            task: Arc::new(TaskCtx { set, index: 0 }),
        }
    }

    /// Cancels every task below the token.
    pub fn cancel(&self) {
        self.task.set.cancel_from.store(0, Ordering::Release);
    }

    /// Whether the token, or a task above it, has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.task.is_cancelled()
    }

    /// Runs `f` with the token in force on this thread.
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<Arc<TaskCtx>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                with_current(|current| *current.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(with_current(|current| {
            current.replace(Some(Arc::clone(&self.task)))
        }));
        f()
    }
}

/// Waits on `queue` while `blocked` holds: a fiber suspends; a thread
/// waits, letting the scheduler compensate. Called inside a blocking
/// region.
fn wait_while<T>(
    queue: &WaitQueue,
    guard: &mut parking_lot::MutexGuard<'_, T>,
    mut blocked: impl FnMut(&T) -> bool,
) {
    while blocked(guard) {
        wait_on(queue, guard);
    }
}

/// One wait on `queue` (see [`wait_while`]); a thread that is a worker
/// leaves the cooperative set meanwhile, a fiber does not (its worker runs
/// other fibers).
fn wait_on<T>(queue: &WaitQueue, guard: &mut parking_lot::MutexGuard<'_, T>) {
    if fiber::on_fiber() {
        queue.wait(guard);
    } else {
        scheduler().block_begin();
        queue.wait(guard);
        scheduler().block_end();
    }
}

/// [`wait_while`] that also ends once `deadline` has passed. A fiber needs
/// an alarm set (`timer::Alarm`) that wakes `queue` then; a thread does not.
fn wait_until<T>(
    queue: &WaitQueue,
    guard: &mut parking_lot::MutexGuard<'_, T>,
    deadline: Instant,
    mut blocked: impl FnMut(&T) -> bool,
) {
    while blocked(guard) && Instant::now() < deadline {
        if fiber::on_fiber() {
            queue.wait(guard);
        } else {
            scheduler().block_begin();
            queue.wait_thread_until(guard, deadline);
            scheduler().block_end();
        }
    }
}

/// A runtime error in compiled code's use of tasks: there is no caller to
/// return it to, so the process stops with a message.
fn fatal(message: &str) -> ! {
    eprintln!("codira: {message}");
    std::process::abort()
}

struct ScopeState {
    set: Arc<TaskSet>,
    /// The channels created in the scope, freed with it.
    /// Boxed so each channel keeps its address -- compiled code holds it as
    /// the channel's handle -- while the vector grows.
    #[allow(clippy::vec_box)]
    channels: Mutex<Vec<Box<Channel>>>,
    /// The blocks of the arrays of channels: a count, then that many channel
    /// handles. Compiled code holds a block's address.
    channel_arrays: Mutex<Vec<Box<[usize]>>>,
    /// The session endpoints created in the scope, boxed for the same reason.
    #[allow(clippy::vec_box)]
    endpoints: Mutex<Vec<Box<Endpoint>>>,
}

/// One endpoint of a session: the channel it sends on and the one it
/// receives from (the other endpoint's, crosswise).
struct Endpoint {
    outgoing: usize,
    incoming: usize,
}

struct Channel {
    /// The elements: a lock-free bounded ring (`ring`).
    ring: ring::Ring,
    /// Bytes of one element.
    element_size: usize,
    /// The lock a waiting send or receive sleeps under, and the `select`s
    /// registered on the channel. Taken only to sleep and to wake sleepers,
    /// never to move an element.
    sleepers: Mutex<Vec<Arc<SelectWaiter>>>,
    /// The receives asleep until there is an element.
    not_empty: Side,
    /// The sends asleep until there is room.
    not_full: Side,
    /// `select`s registered on this channel (exact: each removes itself).
    selecting: AtomicUsize,
}

/// The sends, or the receives, asleep on a channel.
///
/// Each side counts its own. With one count for both, a receive that woke the
/// sends also cleared the count of the receives, and the next send, seeing
/// nobody asleep, woke none of them: with several receivers on a channel, the
/// last elements were never received and the program hung.
struct Side {
    queue: WaitQueue,
    /// How many are (about to be) asleep. A waker clears it as it notifies
    /// them all; one that must sleep again raises it again. So a burst of
    /// operations after one sleeper went to sleep notifies once, not once per
    /// operation.
    sleeping: AtomicUsize,
}

impl Side {
    const fn new() -> Side {
        Side {
            queue: WaitQueue::new(),
            sleeping: AtomicUsize::new(0),
        }
    }
}

/// One sleeping `select`, registered on every channel it waits on.
struct SelectWaiter {
    woken: Mutex<bool>,
    wake: WaitQueue,
}

impl Channel {
    /// Wakes everyone asleep on `side`, and every registered `select`, after
    /// a change to the ring.
    ///
    /// No wake-up is lost: a sleeper raises its side's count (or a `select`
    /// `selecting`) and then looks at the ring's positions, under
    /// `sleepers`; this side moved a position (a sequentially consistent
    /// compare-and-swap in the ring) and then reads the counts. All of these
    /// are sequentially consistent, so in their single total order either
    /// the sleeper's look follows the move and sees it, or its raise precedes
    /// this read, which then sees the sleeper -- and takes `sleepers` to
    /// notify it once it waits. No fence is needed on the common path, where
    /// nobody sleeps.
    fn wake(&self, side: &Side) {
        // A load first: the common path, nobody asleep, writes nothing.
        if side.sleeping.load(Ordering::SeqCst) == 0 && self.selecting.load(Ordering::SeqCst) == 0 {
            return;
        }
        let sleepers = side.sleeping.swap(0, Ordering::SeqCst);
        let selects = self.sleepers.lock();
        if sleepers > 0 {
            side.queue.notify_all();
        }
        for waiter in selects.iter() {
            *waiter.woken.lock() = true;
            waiter.wake.notify_one();
        }
    }

    /// Sends the `size` bytes at `value` if there is room. The caller is a
    /// running mutator (see `in_flight`).
    ///
    /// # Safety
    /// `value` points to `size` readable bytes, and `size <= element_size`.
    unsafe fn try_send(&self, value: usize, size: usize) -> bool {
        // SAFETY: guaranteed by the caller.
        let sent = unsafe { self.ring.try_push(value as *const u8, size) };
        if sent {
            self.wake(&self.not_empty);
        }
        sent
    }

    /// Receives the first `size` bytes of the oldest element into `out`, if
    /// there is one. The caller is a running mutator (see `in_flight`).
    ///
    /// # Safety
    /// `out` points to `size` writable bytes, and `size <= element_size`.
    unsafe fn try_receive(&self, out: usize, size: usize) -> bool {
        // SAFETY: guaranteed by the caller.
        let received = unsafe { self.ring.try_pop(out as *mut u8, size) };
        if received {
            self.wake(&self.not_full);
        }
        received
    }

    /// Sleeps on `side` while `blocked` says the ring is still full (or
    /// empty). Called inside a blocking region; moves no element.
    fn sleep_while(&self, side: &Side, blocked: impl Fn(&ring::Ring) -> bool) {
        let mut guard = self.sleepers.lock();
        loop {
            side.sleeping.fetch_add(1, Ordering::SeqCst);
            if !blocked(&self.ring) {
                // Not asleep after all; a waker may have cleared the count
                // already, so never take it below zero.
                let _ = side
                    .sleeping
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                return;
            }
            wait_on(&side.queue, &mut guard);
            // Woken (the waker cleared the count) or spuriously: look again,
            // raising the count again if it must sleep on.
        }
    }
}

/// # Safety
/// `scope` is a live handle returned by `scope_begin` and not yet ended.
unsafe fn scope_ref<'a>(scope: usize) -> &'a ScopeState {
    // SAFETY: guaranteed by the caller.
    unsafe { &*(scope as *const ScopeState) }
}

extern "C" fn scope_begin() -> usize {
    let scope = Arc::into_raw(Arc::new(ScopeState {
        set: TaskSet::new(),
        channels: Mutex::new(Vec::new()),
        channel_arrays: Mutex::new(Vec::new()),
        endpoints: Mutex::new(Vec::new()),
    })) as usize;
    note_opened(Open::Scope(scope));
    scope
}

/// A scope or a group a thread has open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Open {
    Scope(usize),
    Group(usize),
}

/// Exchanges the thread's open scopes and groups with `state`: a switch to
/// or from a fiber (`fiber`), whose scopes are its own.
fn swap_fiber_open(state: &mut Vec<Open>) {
    with_open(|open| std::mem::swap(&mut *open.borrow_mut(), state));
}

fn note_opened(open: Open) {
    with_open(|o| o.borrow_mut().push(open));
}

fn note_closed(handle: usize) {
    with_open(|o| {
        let mut open = o.borrow_mut();
        if let Some(at) = open
            .iter()
            .rposition(|x| matches!(x, Open::Scope(h) | Open::Group(h) if *h == handle))
        {
            open.remove(at);
        }
    });
}

/// How many scopes and groups this thread has open.
#[cfg(unix)]
pub(crate) fn open_depth() -> usize {
    with_open(|o| o.borrow().len())
}

/// Ends, innermost first, the scopes and groups this thread opened after
/// `depth`: their tasks are cancelled (one not yet started never starts;
/// one running sees `cancelled()` and finishes on the code it runs) and
/// joined, then the scope or group is released. For a call a probation
/// fault abandons (see `probation`), before its frames are gone: a task
/// may borrow from them until it is joined.
#[cfg(unix)]
pub(crate) fn abandon_since(depth: usize) {
    let opened = with_open(|o| {
        let mut open = o.borrow_mut();
        let at = depth.min(open.len());
        open.split_off(at)
    });
    for open in opened.into_iter().rev() {
        match open {
            Open::Scope(scope) => {
                // SAFETY: open on this thread: begun, not yet ended.
                unsafe { scope_ref(scope) }
                    .set
                    .cancel_from
                    .fetch_min(0, Ordering::AcqRel);
                scope_end(scope);
            }
            Open::Group(group) => group::abandon(group),
        }
    }
}

/// The task this thread runs and its priority, as saved by
/// [`task_context`].
#[cfg(unix)]
pub(crate) struct TaskContext {
    current: Option<Arc<TaskCtx>>,
    priority: scheduler::Priority,
}

/// Saves which task this thread runs and at what priority.
#[cfg(unix)]
pub(crate) fn task_context() -> TaskContext {
    TaskContext {
        current: with_current(|c| c.borrow().clone()),
        priority: scheduler::current_priority(),
    }
}

/// Puts back what [`task_context`] saved.
#[cfg(unix)]
pub(crate) fn restore_task_context(context: TaskContext) {
    scheduler::set_current_priority(context.priority);
    with_current(|c| *c.borrow_mut() = context.current);
}

/// Copies a task's argument bytes.
fn copy_args(args: usize, size: usize) -> Box<[u128]> {
    let mut copy = vec![0u128; size.div_ceil(16)].into_boxed_slice();
    if size > 0 {
        // SAFETY: the compiler passes the address and size of the stack
        // struct holding the task's arguments, alive for this call.
        unsafe {
            std::ptr::copy_nonoverlapping(args as *const u8, copy.as_mut_ptr().cast::<u8>(), size);
        }
    }
    copy
}

extern "C" fn scope_spawn(scope: usize, entry: usize, args: usize, size: usize) {
    spawn_into_scope(scope, entry, args, size, false);
}

/// `scope_spawn` for a task whose arguments hold references: they stay
/// where the collector sees them until the task has finished.
extern "C" fn scope_spawn_rooted(scope: usize, entry: usize, args: usize, size: usize) {
    spawn_into_scope(scope, entry, args, size, true);
}

fn spawn_into_scope(scope: usize, entry: usize, args: usize, size: usize, rooted: bool) {
    if entry == 0 {
        fatal("spawned a task without an entry point");
    }
    // SAFETY: `scope` came from `scope_begin` and its scope has not ended:
    // the compiler only spawns inside an open scope.
    let scope = unsafe {
        Arc::increment_strong_count(scope as *const ScopeState);
        Arc::from_raw(scope as *const ScopeState)
    };
    let index = scope.set.add();
    let args = copy_args(args, size);
    let roots = scope.set.hold_args(&args, size, rooted);
    scheduler().push(Job {
        entry,
        args,
        roots,
        owner: Owner::Scope(scope),
        index,
        priority: scheduler::current_priority(),
    });
}

extern "C" fn scope_end(scope: usize) {
    note_closed(scope);
    // SAFETY: the compiler ends each scope it began exactly once.
    let scope = unsafe { Arc::from_raw(scope as *const ScopeState) };
    scope.set.join();
    // Every task has finished, so nothing uses the scope's channels any
    // more; they are freed with the last reference to the scope.
}

/// `cancelled()`: 1 if the current task has been cancelled, 0 otherwise.
extern "C" fn task_cancelled() -> usize {
    let cancelled = is_cancelled();
    if !cancelled {
        // A task that polls `cancelled()` waits for another to cancel it:
        // on a fiber, let that one run.
        fiber::yield_now();
    }
    usize::from(cancelled)
}

extern "C" fn channel_new(scope: usize, capacity: usize, element_size: usize) -> usize {
    new_channel(scope, capacity, element_size, false)
}

/// `channel_new` for elements that hold references: queued elements are
/// kept where the collector sees them (see `in_flight`).
extern "C" fn channel_new_rooted(scope: usize, capacity: usize, element_size: usize) -> usize {
    new_channel(scope, capacity, element_size, true)
}

fn new_channel(scope: usize, capacity: usize, element_size: usize, rooted: bool) -> usize {
    if capacity == 0 {
        fatal("a channel needs a capacity of at least 1");
    }
    let stride = element_size.div_ceil(std::mem::size_of::<usize>()).max(1);
    let channel = Box::new(Channel {
        ring: ring::Ring::new(capacity, stride, rooted),
        element_size,
        sleepers: Mutex::new(Vec::new()),
        not_empty: Side::new(),
        not_full: Side::new(),
        selecting: AtomicUsize::new(0),
    });
    let handle = std::ptr::from_ref::<Channel>(&channel) as usize;
    // SAFETY: the compiler creates channels only inside an open scope.
    unsafe { scope_ref(scope) }.channels.lock().push(channel);
    handle
}

/// `channels(count, capacity)`: `count` channels owned by `scope`, and the
/// block compiled code indexes -- their number, then their handles.
extern "C" fn channel_array_new(
    scope: usize,
    count: usize,
    capacity: usize,
    element_size: usize,
    rooted: usize,
) -> usize {
    let mut block = Vec::new();
    if block.try_reserve_exact(count.saturating_add(1)).is_err() {
        fatal(&format!("no memory for {count} channels"));
    }
    block.push(count);
    block.extend((0..count).map(|_| new_channel(scope, capacity, element_size, rooted != 0)));
    let block = block.into_boxed_slice();
    let address = block.as_ptr() as usize;
    // SAFETY: the compiler creates channels only inside an open scope.
    unsafe { scope_ref(scope) }
        .channel_arrays
        .lock()
        .push(block);
    address
}

/// # Safety
/// `channel` is a handle from `channel_new` whose scope has not ended.
unsafe fn channel_ref<'a>(channel: usize) -> &'a Channel {
    // SAFETY: guaranteed by the caller.
    unsafe { &*(channel as *const Channel) }
}

/// Tries `attempt` until it succeeds or a short backoff is used up: spins
/// of 1, 2, 4, .. 64 iterations, then a few yields (as crossbeam's
/// `Backoff` does). A partner on another worker usually makes room, or a
/// value, within that, and waiting instead costs a sleep and a wake-up --
/// two system calls and microseconds of latency -- on each side. Returns
/// whether `attempt` succeeded. The caller is a running thread: the
/// backoff is bounded, so it delays a collection by microseconds at most.
///
/// Between attempts it looks only at `ready`, a hint that reads what the
/// partner writes anyway (`Ring::may_push`, `Ring::may_pop`), and attempts
/// again only when the hint says it may succeed. A full attempt reads the
/// other end's position too, and a waiting receiver that kept reading the
/// tail took its cache line from the sender on every element: a source
/// that allocated an object per element and sent its id took 59 ms for
/// 200,000 elements that way, 30-32 ms with the hint.
fn with_backoff(ready: impl Fn() -> bool, mut attempt: impl FnMut() -> bool) -> bool {
    const SPIN_STEPS: u32 = 6;
    const YIELD_STEPS: u32 = 4;
    if attempt() {
        return true;
    }
    // On a fiber whose worker has other fibers ready, the partner is
    // likely one of them: suspending lets it run, spinning only delays it.
    if fiber::on_fiber() && fiber::others_ready() {
        return false;
    }
    for step in 0..=SPIN_STEPS + YIELD_STEPS {
        if step <= SPIN_STEPS {
            for _ in 0..1u32 << step {
                std::hint::spin_loop();
            }
        } else {
            std::thread::yield_now();
        }
        if ready() && attempt() {
            return true;
        }
    }
    attempt()
}

/// Runs `attempt` until it succeeds: first as a running thread with a short
/// backoff, then -- between attempts -- sleeping on `side` inside a
/// blocking region while `blocked` says the ring is still full (or empty).
/// The attempt itself always runs on a running thread, never inside the
/// blocking region: it moves an element, which may hold references, between
/// a stack slot and the ring (see `in_flight`), and a collection must not be
/// able to look at either while that happens.
fn transfer(
    channel: &Channel,
    side: &Side,
    ready: impl Fn(&ring::Ring) -> bool,
    blocked: impl Fn(&ring::Ring) -> bool,
    mut attempt: impl FnMut() -> bool,
) {
    if with_backoff(|| ready(&channel.ring), &mut attempt) {
        return;
    }
    loop {
        blocking(|| channel.sleep_while(side, &blocked));
        // Running again: another thread may have taken the room (or the
        // element) since the sleep ended, in which case sleep again.
        if attempt() {
            return;
        }
    }
}

extern "C" fn channel_send(channel: usize, value: usize) {
    // SAFETY: the compiler only names a channel inside the scope that owns it.
    let channel = unsafe { channel_ref(channel) };
    // SAFETY: `value` is the address of a stack slot of the element type.
    unsafe { send_sized(channel, value, channel.element_size) };
}

extern "C" fn channel_receive(channel: usize, out: usize) {
    // SAFETY: the compiler only names a channel inside the scope that owns it.
    let channel = unsafe { channel_ref(channel) };
    // SAFETY: `out` is the address of a stack slot of the element type.
    unsafe { receive_sized(channel, out, channel.element_size) };
}

/// Sends the `size` bytes at `value`.
///
/// # Safety
/// `value` points to `size` readable bytes, and `size <= element_size`.
unsafe fn send_sized(channel: &Channel, value: usize, size: usize) {
    transfer(
        channel,
        &channel.not_full,
        ring::Ring::may_push,
        ring::Ring::looks_full,
        || {
            // SAFETY: guaranteed by the caller.
            unsafe { channel.try_send(value, size) }
        },
    );
}

/// Receives the first `size` bytes of the next element into `out`.
///
/// # Safety
/// `out` points to `size` writable bytes, and `size <= element_size`.
unsafe fn receive_sized(channel: &Channel, out: usize, size: usize) {
    transfer(
        channel,
        &channel.not_empty,
        ring::Ring::may_pop,
        ring::Ring::looks_empty,
        || {
            // SAFETY: guaranteed by the caller.
            unsafe { channel.try_receive(out, size) }
        },
    );
}

/// Creates the two endpoints of a session in `scope` and writes their
/// handles to the two `usize`s at `out`. Its payloads are scalars of at most
/// 16 bytes.
extern "C" fn session_open(scope: usize, out: usize) {
    open_session(scope, out, MAX_ELEMENT_SIZE, false);
}

/// `session_open` for a protocol whose largest payload has
/// `payload_size` bytes, and whose payloads hold references when `rooted`
/// is not zero (they are then kept where the collector sees them while in
/// flight).
extern "C" fn session_open_sized(scope: usize, out: usize, payload_size: usize, rooted: usize) {
    open_session(scope, out, payload_size.max(8), rooted != 0);
}

fn open_session(scope: usize, out: usize, payload_size: usize, rooted: bool) {
    let forth = new_channel(scope, 1, payload_size, rooted);
    let back = new_channel(scope, 1, payload_size, rooted);
    let first = Box::new(Endpoint {
        outgoing: forth,
        incoming: back,
    });
    let second = Box::new(Endpoint {
        outgoing: back,
        incoming: forth,
    });
    let handles = [
        std::ptr::from_ref::<Endpoint>(&first) as usize,
        std::ptr::from_ref::<Endpoint>(&second) as usize,
    ];
    // SAFETY: the compiler creates sessions only inside an open scope.
    let scope = unsafe { scope_ref(scope) };
    scope.endpoints.lock().extend([first, second]);
    // SAFETY: `out` is the address of two `usize`s on the caller's stack.
    unsafe { std::ptr::copy_nonoverlapping(handles.as_ptr(), out as *mut usize, 2) };
}

/// # Safety
/// `endpoint` is a handle from `session_open` whose scope has not ended.
unsafe fn endpoint_ref<'a>(endpoint: usize) -> &'a Endpoint {
    // SAFETY: guaranteed by the caller.
    unsafe { &*(endpoint as *const Endpoint) }
}

/// Sends the `size` bytes at `value` to the other endpoint.
extern "C" fn session_send(endpoint: usize, value: usize, size: usize) {
    // SAFETY: the compiler only names an endpoint inside its scope.
    let endpoint = unsafe { endpoint_ref(endpoint) };
    // SAFETY: as for the endpoint.
    let channel = unsafe { channel_ref(endpoint.outgoing) };
    if size > channel.element_size {
        fatal("a session payload is larger than the session's largest");
    }
    // SAFETY: `value` is the address of a stack slot of `size` bytes.
    unsafe { send_sized(channel, value, size) };
}

/// Receives the other endpoint's next message into the `size` bytes at
/// `out`.
extern "C" fn session_receive(endpoint: usize, out: usize, size: usize) {
    // SAFETY: the compiler only names an endpoint inside its scope.
    let endpoint = unsafe { endpoint_ref(endpoint) };
    // SAFETY: as for the endpoint.
    let channel = unsafe { channel_ref(endpoint.incoming) };
    if size > channel.element_size {
        fatal("a session payload is larger than the session's largest");
    }
    // SAFETY: `out` is the address of a stack slot of `size` bytes.
    unsafe { receive_sized(channel, out, size) };
}

/// One operation of a `select`, as compiled code lays it out: three
/// `usize`s.
#[repr(C)]
#[derive(Clone, Copy)]
struct SelectCase {
    channel: usize,
    /// [`SELECT_RECEIVE`] or [`SELECT_SEND`].
    kind: usize,
    /// For a send, the address of the value; for a receive, of the slot
    /// the value is received into.
    data: usize,
}

const SELECT_RECEIVE: usize = 0;
const SELECT_SEND: usize = 1;

/// A uniformly distributed number below `n` (which is not zero), from a
/// per-thread splitmix64 stream. Fairness needs no more than that.
fn random_below(n: usize) -> usize {
    static SEEDS: AtomicU64 = AtomicU64::new(0);
    thread_local! {
        static STATE: Cell<u64> = Cell::new({
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            SEEDS.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ u64::from(time)
        });
    }
    let x = STATE.with(|state| {
        let next = state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        state.set(next);
        let mut z = next;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    });
    // Multiply-shift maps 64 random bits onto `0..n`, with a bias below
    // `n / 2^64`.
    let scaled = (u128::from(x) * n as u128) >> 64;
    usize::try_from(scaled).expect("below n, so it fits")
}

/// How long a `select` waits for one of its operations to become possible.
#[derive(Clone, Copy)]
enum Patience {
    Forever,
    /// It has a `default` arm.
    Never,
    /// It has an `after` arm.
    Until(Instant),
}

/// `select`: performs one of the `count` operations described at `cases`,
/// waiting until one can proceed, and returns its index -- or, when
/// `has_default` is set and none can proceed right now, returns `count`
/// without waiting.
extern "C" fn channel_select(cases: usize, count: usize, has_default: usize) -> usize {
    let patience = if has_default == 0 {
        Patience::Forever
    } else {
        Patience::Never
    };
    select_cases(cases, count, patience)
}

/// `select` with an `after` arm: as [`channel_select`], but returns `count`
/// when none of the operations could proceed within `millis` milliseconds.
extern "C" fn channel_select_timeout(cases: usize, count: usize, millis: u64) -> usize {
    // A time too far off to represent is never reached.
    let patience = Instant::now()
        .checked_add(Duration::from_millis(millis))
        .map_or(Patience::Forever, Patience::Until);
    select_cases(cases, count, patience)
}

fn select_cases(cases: usize, count: usize, patience: Patience) -> usize {
    let cases: &[SelectCase] = if count == 0 {
        &[]
    } else {
        // SAFETY: the compiler passes the address of an array of `count`
        // cases that lives for the duration of the call.
        unsafe { std::slice::from_raw_parts(cases as *const SelectCase, count) }
    };
    // SAFETY: the compiler only names a channel inside the scope that owns
    // it, and the select runs inside that scope.
    let channel_of = |case: &SelectCase| unsafe { channel_ref(case.channel) };
    // The distinct channels, each registered on once while the select sleeps.
    let mut channels: Vec<&Channel> = cases.iter().map(channel_of).collect();
    channels.sort_by_key(|channel| std::ptr::from_ref::<Channel>(channel) as usize);
    channels.dedup_by_key(|channel| std::ptr::from_ref::<Channel>(channel) as usize);
    if channels.is_empty() && matches!(patience, Patience::Forever) {
        fatal("a `select` with no arms waits forever");
    }
    let waiter = Arc::new(SelectWaiter {
        woken: Mutex::new(false),
        wake: WaitQueue::new(),
    });
    // The attempts run on a running thread, the sleeps inside a blocking
    // region: an operation moves an element, which may hold references,
    // between a stack slot and a ring (see `transfer`).
    let mut registered = false;
    // Set for a fiber that sleeps with a deadline; cancelled on return.
    let mut alarm = None;
    let deregister = |registered: bool| {
        if registered {
            for channel in &channels {
                channel.sleepers.lock().retain(|w| !Arc::ptr_eq(w, &waiter));
                channel.selecting.fetch_sub(1, Ordering::SeqCst);
            }
        }
    };
    loop {
        if registered {
            // Any change after this point wakes the sleep below.
            *waiter.woken.lock() = false;
        }
        // Every operation, from a random one on: a select that keeps finding
        // several ready arms serves each of them, and none starves.
        let start = random_below(count.max(1));
        for k in 0..count {
            let chosen = (start + k) % count;
            let case = cases[chosen];
            let channel = channel_of(&case);
            // SAFETY: `data` is the address of a stack slot of the element
            // type, as the compiler lays a case out.
            let done = unsafe {
                match case.kind {
                    SELECT_SEND => channel.try_send(case.data, channel.element_size),
                    SELECT_RECEIVE => channel.try_receive(case.data, channel.element_size),
                    _ => fatal("a `select` case of an unknown kind"),
                }
            };
            if done {
                deregister(registered);
                return chosen;
            }
        }
        // Looked at only after the operations were tried, so one that became
        // possible at the last moment still wins over the timer.
        let out_of_patience = match patience {
            Patience::Forever => false,
            Patience::Never => true,
            Patience::Until(deadline) => Instant::now() >= deadline,
        };
        if out_of_patience {
            deregister(registered);
            // A loop that polls with `default` or `after(0)` must not keep
            // its worker from the fibers it waits for.
            fiber::yield_now();
            return count;
        }
        if !registered {
            // Register on every channel, then try once more before sleeping
            // (see `Channel::wake` for why no wake-up is lost).
            for channel in &channels {
                channel.sleepers.lock().push(Arc::clone(&waiter));
                channel.selecting.fetch_add(1, Ordering::SeqCst);
            }
            std::sync::atomic::fence(Ordering::SeqCst);
            registered = true;
            continue;
        }
        if let Patience::Until(deadline) = patience {
            if alarm.is_none() && fiber::on_fiber() {
                let waiter = Arc::clone(&waiter);
                alarm = Some(timer::Alarm::at(deadline, move || {
                    // Under the lock, so the fiber is either already in the
                    // queue or has yet to look at the time.
                    let _woken = waiter.woken.lock();
                    waiter.wake.notify_all();
                }));
            }
        }
        blocking(|| {
            let mut woken = waiter.woken.lock();
            match patience {
                Patience::Until(deadline) => {
                    wait_until(&waiter.wake, &mut woken, deadline, |woken| !*woken);
                }
                _ => wait_while(&waiter.wake, &mut woken, |woken| !*woken),
            }
        });
    }
}

/// The task functions every runtime registers.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            scope_begin as extern "C" fn() -> usize,
            "codira.scope_begin",
        ),
        IntoFunctionDefinition::into(
            scope_spawn as extern "C" fn(usize, usize, usize, usize),
            "codira.scope_spawn",
        ),
        IntoFunctionDefinition::into(
            scope_spawn_rooted as extern "C" fn(usize, usize, usize, usize),
            "codira.scope_spawn_rooted",
        ),
        IntoFunctionDefinition::into(scope_end as extern "C" fn(usize), "codira.scope_end"),
        IntoFunctionDefinition::into(
            channel_new as extern "C" fn(usize, usize, usize) -> usize,
            "codira.channel_new",
        ),
        IntoFunctionDefinition::into(
            channel_new_rooted as extern "C" fn(usize, usize, usize) -> usize,
            "codira.channel_new_rooted",
        ),
        IntoFunctionDefinition::into(
            channel_send as extern "C" fn(usize, usize),
            "codira.channel_send",
        ),
        IntoFunctionDefinition::into(
            channel_receive as extern "C" fn(usize, usize),
            "codira.channel_receive",
        ),
        IntoFunctionDefinition::into(
            channel_select as extern "C" fn(usize, usize, usize) -> usize,
            "codira.channel_select",
        ),
        IntoFunctionDefinition::into(
            channel_select_timeout as extern "C" fn(usize, usize, u64) -> usize,
            "codira.channel_select_timeout",
        ),
        IntoFunctionDefinition::into(
            channel_array_new as extern "C" fn(usize, usize, usize, usize, usize) -> usize,
            "codira.channel_array_new",
        ),
        IntoFunctionDefinition::into(
            session_open as extern "C" fn(usize, usize),
            "codira.session_open",
        ),
        IntoFunctionDefinition::into(
            session_open_sized as extern "C" fn(usize, usize, usize, usize),
            "codira.session_open_sized",
        ),
        IntoFunctionDefinition::into(
            session_send as extern "C" fn(usize, usize, usize),
            "codira.session_send",
        ),
        IntoFunctionDefinition::into(
            session_receive as extern "C" fn(usize, usize, usize),
            "codira.session_receive",
        ),
        IntoFunctionDefinition::into(
            task_cancelled as extern "C" fn() -> usize,
            "codira.task_cancelled",
        ),
    ]
    .into_iter()
    .chain(group::functions())
    .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn add(args: *mut u8) {
        // SAFETY: the test passes a `usize`.
        let amount = unsafe { *args.cast::<usize>() };
        COUNTER.fetch_add(amount, Ordering::SeqCst);
    }

    /// Every task of a scope has run when `scope_end` returns.
    #[test]
    fn scope_end_joins_every_task() {
        let scope = scope_begin();
        for amount in 1..=100usize {
            scope_spawn(
                scope,
                add as TaskEntry as usize,
                std::ptr::from_ref(&amount) as usize,
                std::mem::size_of::<usize>(),
            );
        }
        scope_end(scope);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 5050);
    }

    extern "C" fn producer(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        for value in 0..1000i64 {
            channel_send(channel, std::ptr::from_ref(&value) as usize);
        }
    }

    /// A bounded channel delivers every element, in order, to a receiver
    /// that is slower than the sender.
    #[test]
    fn channel_delivers_in_order_through_a_small_buffer() {
        let scope = scope_begin();
        let channel = channel_new(scope, 2, std::mem::size_of::<i64>());
        scope_spawn(
            scope,
            producer as TaskEntry as usize,
            std::ptr::from_ref(&channel) as usize,
            std::mem::size_of::<usize>(),
        );
        for expected in 0..1000i64 {
            let mut value = -1i64;
            channel_receive(channel, std::ptr::from_mut(&mut value) as usize);
            assert_eq!(value, expected);
        }
        scope_end(scope);
    }

    extern "C" fn receive_then_send(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (from, to) = unsafe { *args.cast::<(usize, usize)>() };
        let mut value = 0i32;
        channel_receive(from, std::ptr::from_mut(&mut value) as usize);
        let doubled = value * 2;
        channel_send(to, std::ptr::from_ref(&doubled) as usize);
    }

    /// More tasks blocked waiting than there are workers: the pool starts
    /// replacements, so the task that unblocks them still runs.
    #[test]
    fn blocked_workers_are_compensated() {
        let workers = scheduler().target();
        let scope = scope_begin();
        let input = channel_new(scope, 1, 4);
        let output = channel_new(scope, 1024, 4);
        let tasks = workers * 2 + 1;
        for _ in 0..tasks {
            let channels = (input, output);
            scope_spawn(
                scope,
                receive_then_send as TaskEntry as usize,
                std::ptr::from_ref(&channels) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
        }
        let mut sum = 0;
        for value in 0..i32::try_from(tasks).unwrap() {
            channel_send(input, std::ptr::from_ref(&value) as usize);
        }
        for _ in 0..tasks {
            let mut value = 0i32;
            channel_receive(output, std::ptr::from_mut(&mut value) as usize);
            sum += value;
        }
        scope_end(scope);
        let n = i32::try_from(tasks).unwrap();
        assert_eq!(sum, n * (n - 1));
    }

    /// Runs `test` on its own thread and fails if it takes longer than ten
    /// seconds: a `select` that never wakes must fail the test, not hang
    /// the suite.
    fn with_timeout(test: impl FnOnce() + Send + 'static) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            test();
            let _ = done.send(());
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the test did not finish within ten seconds");
    }

    fn receive_case(channel: usize, out: &mut i64) -> SelectCase {
        SelectCase {
            channel,
            kind: SELECT_RECEIVE,
            data: std::ptr::from_mut(out) as usize,
        }
    }

    fn send_case(channel: usize, value: &i64) -> SelectCase {
        SelectCase {
            channel,
            kind: SELECT_SEND,
            data: std::ptr::from_ref(value) as usize,
        }
    }

    fn select(cases: &[SelectCase], has_default: bool) -> usize {
        channel_select(
            cases.as_ptr() as usize,
            cases.len(),
            usize::from(has_default),
        )
    }

    fn send(channel: usize, value: i64) {
        channel_send(channel, std::ptr::from_ref(&value) as usize);
    }

    fn receive(channel: usize) -> i64 {
        let mut value = 0i64;
        channel_receive(channel, std::ptr::from_mut(&mut value) as usize);
        value
    }

    extern "C" fn send_seven(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        send(channel, 7);
    }

    /// A select with nothing ready sleeps, is woken by a send from another
    /// task on one of its channels, receives that value, and leaves no
    /// registration behind on the channel that stayed quiet.
    #[test]
    fn select_sleeps_until_a_channel_is_ready() {
        with_timeout(|| {
            let scope = scope_begin();
            let quiet = channel_new(scope, 1, 8);
            let busy = channel_new(scope, 1, 8);
            scope_spawn(
                scope,
                send_seven as TaskEntry as usize,
                std::ptr::from_ref(&busy) as usize,
                std::mem::size_of::<usize>(),
            );
            let (mut a, mut b) = (0i64, 0i64);
            let chosen = select(
                &[receive_case(quiet, &mut a), receive_case(busy, &mut b)],
                false,
            );
            assert_eq!((chosen, b), (1, 7));
            // SAFETY: the scope, and with it the channel, is still open.
            let quiet = unsafe { channel_ref(quiet) };
            assert_eq!(
                quiet.sleepers.lock().len(),
                0,
                "the cancelled registration was removed"
            );
            assert_eq!(quiet.selecting.load(Ordering::SeqCst), 0);
            scope_end(scope);
        });
    }

    /// `default` is taken exactly when no operation can proceed.
    #[test]
    fn select_default_only_when_nothing_is_ready() {
        with_timeout(|| {
            let scope = scope_begin();
            let channel = channel_new(scope, 1, 8);
            let mut out = 0i64;
            assert_eq!(select(&[receive_case(channel, &mut out)], true), 1);
            send(channel, 5);
            assert_eq!(select(&[receive_case(channel, &mut out)], true), 0);
            assert_eq!(out, 5);
            // A send arm is ready while there is room, then not.
            let value = 9i64;
            assert_eq!(select(&[send_case(channel, &value)], true), 0);
            assert_eq!(select(&[send_case(channel, &value)], true), 1);
            assert_eq!(receive(channel), 9);
            scope_end(scope);
        });
    }

    /// Two operations that are always ready are chosen about equally often:
    /// the choice is random, not first-listed-wins.
    #[test]
    fn select_chooses_fairly_among_ready_operations() {
        with_timeout(|| {
            let scope = scope_begin();
            let first = channel_new(scope, 1, 8);
            let second = channel_new(scope, 1, 8);
            send(first, 1);
            send(second, 2);
            let mut counts = [0usize; 2];
            for _ in 0..10_000 {
                let (mut a, mut b) = (0i64, 0i64);
                let chosen = select(
                    &[receive_case(first, &mut a), receive_case(second, &mut b)],
                    false,
                );
                counts[chosen] += 1;
                // Refill whichever one was taken, so both stay ready.
                if chosen == 0 {
                    send(first, a);
                } else {
                    send(second, b);
                }
            }
            assert!(
                counts.iter().all(|&n| n > 4_000),
                "unfair choice: {counts:?}"
            );
            scope_end(scope);
        });
    }

    extern "C" fn select_then_forward(args: *mut u8) {
        // SAFETY: the test passes three channel handles.
        let (left, right, results) = unsafe { *args.cast::<(usize, usize, usize)>() };
        let (mut a, mut b) = (0i64, 0i64);
        let value = match select(
            &[receive_case(left, &mut a), receive_case(right, &mut b)],
            false,
        ) {
            0 => a,
            _ => b,
        };
        send(results, value);
    }

    extern "C" fn session_peer(args: *mut u8) {
        // SAFETY: the test passes an endpoint handle.
        let endpoint = unsafe { *args.cast::<usize>() };
        let mut request = 0i64;
        session_receive(endpoint, std::ptr::from_mut(&mut request) as usize, 8);
        let reply = request > 10;
        session_send(endpoint, std::ptr::from_ref(&reply) as usize, 1);
        let small = 7i8;
        session_send(endpoint, std::ptr::from_ref(&small) as usize, 1);
    }

    /// The two endpoints of a session talk both ways, with payloads of
    /// different sizes at different steps.
    #[test]
    fn session_endpoints_talk_both_ways() {
        with_timeout(|| {
            let scope = scope_begin();
            let mut ends = [0usize; 2];
            session_open(scope, ends.as_mut_ptr() as usize);
            scope_spawn(
                scope,
                session_peer as TaskEntry as usize,
                std::ptr::from_ref(&ends[1]) as usize,
                std::mem::size_of::<usize>(),
            );
            let request = 42i64;
            session_send(ends[0], std::ptr::from_ref(&request) as usize, 8);
            let mut reply = false;
            session_receive(ends[0], std::ptr::from_mut(&mut reply) as usize, 1);
            let mut small = 0i8;
            session_receive(ends[0], std::ptr::from_mut(&mut small) as usize, 1);
            assert!(reply);
            assert_eq!(small, 7);
            scope_end(scope);
        });
    }

    static ORDER: Mutex<Vec<u8>> = parking_lot::const_mutex(Vec::new());

    extern "C" fn record_class(args: *mut u8) {
        // SAFETY: the test passes a `u8`.
        let class = unsafe { *args };
        ORDER.lock().push(class);
        // Long enough that the workers keep finding all three classes
        // queued while the first starts are recorded.
        std::thread::sleep(std::time::Duration::from_micros(50));
    }

    /// While every class has work queued, starts follow the 4 : 2 : 1
    /// weighted round robin, and background work is not starved.
    #[test]
    fn priority_classes_share_starts_four_two_one() {
        with_timeout(|| {
            ORDER.lock().clear();
            let per_class = 3000usize;
            let scope = scope_begin();
            for i in 0..per_class * 3 {
                let class = (i % 3) as u8;
                let priority =
                    [Priority::High, Priority::Normal, Priority::Background][class as usize];
                with_priority(priority, || {
                    scope_spawn(
                        scope,
                        record_class as TaskEntry as usize,
                        std::ptr::from_ref(&class) as usize,
                        1,
                    );
                });
            }
            scope_end(scope);
            let order = ORDER.lock().clone();
            assert_eq!(order.len(), per_class * 3);
            // The first 1400 starts: the high class runs out after 3000, so
            // all three classes are still queued throughout.
            let window = &order[..1400];
            let count =
                |c: u8| window.iter().filter(|&&x| x == c).count() as f64 / window.len() as f64;
            let (high, normal, background) = (count(0), count(1), count(2));
            eprintln!("starts: high {high:.3}, normal {normal:.3}, background {background:.3}");
            assert!(
                (high - 4.0 / 7.0).abs() < 0.08,
                "high {high:.3}, normal {normal:.3}, background {background:.3}"
            );
            assert!(
                (normal - 2.0 / 7.0).abs() < 0.08,
                "high {high:.3}, normal {normal:.3}, background {background:.3}"
            );
            assert!(
                background > 1.0 / 7.0 - 0.06,
                "background starved: {background:.3}"
            );
        });
    }

    static HELPED_SUM: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn add_to_helped_sum(args: *mut u8) {
        // SAFETY: the test passes a `usize`.
        let amount = unsafe { *args.cast::<usize>() };
        HELPED_SUM.fetch_add(amount, Ordering::SeqCst);
    }

    extern "C" fn nested_scope(args: *mut u8) {
        // SAFETY: the test passes a `usize`.
        let width = unsafe { *args.cast::<usize>() };
        let scope = scope_begin();
        for amount in 0..width {
            scope_spawn(
                scope,
                add_to_helped_sum as TaskEntry as usize,
                std::ptr::from_ref(&amount) as usize,
                std::mem::size_of::<usize>(),
            );
        }
        scope_end(scope);
    }

    /// A worker that joins runs its own children: helping shows in the
    /// counters, and the result is the same.
    #[test]
    fn joining_workers_run_their_own_children() {
        with_timeout(|| {
            let before = stats();
            let scope = scope_begin();
            let width = 64usize;
            for _ in 0..32 {
                scope_spawn(
                    scope,
                    nested_scope as TaskEntry as usize,
                    std::ptr::from_ref(&width) as usize,
                    std::mem::size_of::<usize>(),
                );
            }
            scope_end(scope);
            let after = stats();
            assert_eq!(
                HELPED_SUM.load(Ordering::SeqCst),
                32 * (width * (width - 1) / 2)
            );
            assert!(after.helped > before.helped, "{after:?}");
            assert!(after.spawned - before.spawned >= 32 * 65);
        });
    }

    /// The process-level checks: run in a child process (they abort), which
    /// runs this test binary again with `CODIRA_TASKS_PROBE` set.
    fn aborts_with(probe: &str, message: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tasks::tests::probes",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("CODIRA_TASKS_PROBE", probe)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "the probe `{probe}` did not stop the process"
        );
        assert!(stderr.contains(message), "{stderr}");
    }

    /// Runs the probe named by `CODIRA_TASKS_PROBE`; does nothing without it.
    #[test]
    fn probes() {
        match std::env::var("CODIRA_TASKS_PROBE").as_deref() {
            Ok("spawn_after_end") => {
                let scope = scope_begin();
                // SAFETY: the scope is open.
                let set = Arc::clone(&unsafe { scope_ref(scope) }.set);
                scope_end(scope);
                set.add();
            }
            Ok("start_after_end") => {
                let scope = Arc::new(ScopeState {
                    set: TaskSet::new(),
                    channels: Mutex::new(Vec::new()),
                    channel_arrays: Mutex::new(Vec::new()),
                    endpoints: Mutex::new(Vec::new()),
                });
                scope.set.join();
                run(Job {
                    entry: add_to_helped_sum as TaskEntry as usize,
                    args: copy_args(0, 0),
                    roots: None,
                    owner: Owner::Scope(scope),
                    index: 0,
                    priority: Priority::Normal,
                });
            }
            Ok("free_unjoined_group") => group::group_free(group::group_begin(8)),
            _ => {}
        }
    }

    /// No task can be added to, or started in, a set that has been joined,
    /// and a group cannot be freed before it is joined: each stops the
    /// process with a message instead of touching freed memory.
    #[test]
    fn a_task_cannot_outlive_its_scope() {
        aborts_with(
            "spawn_after_end",
            "a task was spawned into a scope that has ended",
        );
        aborts_with("start_after_end", "a task outlived its scope");
        aborts_with(
            "free_unjoined_group",
            "a group was freed before its tasks were joined",
        );
    }

    /// More sleeping selects than workers: the pool compensates for them as
    /// for any blocked task, so all of them are eventually served.
    #[test]
    fn sleeping_selects_are_compensated() {
        with_timeout(|| {
            let workers = scheduler().target();
            let scope = scope_begin();
            let left = channel_new(scope, 1, 8);
            let right = channel_new(scope, 1, 8);
            let results = channel_new(scope, 1024, 8);
            let tasks = workers * 2 + 1;
            for _ in 0..tasks {
                let channels = (left, right, results);
                scope_spawn(
                    scope,
                    select_then_forward as TaskEntry as usize,
                    std::ptr::from_ref(&channels) as usize,
                    std::mem::size_of::<(usize, usize, usize)>(),
                );
            }
            let mut expected = 0;
            for i in 0..tasks {
                let value = i64::try_from(i).unwrap();
                send(if i % 2 == 0 { left } else { right }, value);
                expected += value;
            }
            let total: i64 = (0..tasks).map(|_| receive(results)).sum();
            assert_eq!(total, expected);
            scope_end(scope);
        });
    }

    /// Every receive of a channel with many receivers ends: a receive that
    /// makes room must not make a send forget the receives still asleep.
    /// Hung within a few hundred rounds when both sides shared one count.
    #[test]
    fn many_receivers_on_one_channel_all_finish() {
        extern "C" fn receive_some(args: *mut u8) {
            // SAFETY: the test passes a channel handle and a count.
            let (channel, count) = unsafe { *args.cast::<(usize, usize)>() };
            for _ in 0..count {
                let _ = receive(channel);
            }
        }
        with_timeout(|| {
            for _ in 0..400 {
                let scope = scope_begin();
                let channel = channel_new(scope, 1, 8);
                let args = (channel, 20usize);
                for _ in 0..4 {
                    scope_spawn(
                        scope,
                        receive_some as TaskEntry as usize,
                        std::ptr::from_ref(&args) as usize,
                        std::mem::size_of::<(usize, usize)>(),
                    );
                }
                for value in 0..4 * 20 {
                    send(channel, value);
                }
                scope_end(scope);
            }
        });
    }

    // ---- fiber mode (`fiber`) ----------------------------------------------
    //
    // The `fiber_*` tests need `CODIRA_TASK_FIBERS=1`, read once per
    // process, one worker (so every fiber shares it) and the process to
    // themselves: `fiber_tests_run_in_fiber_mode` runs them in such a child
    // process (`CODIRA_FIBER_TESTS=1`), and each one does nothing in any
    // other.

    /// Runs the `fiber_*` tests of this module in a child process with
    /// fibers on and one worker.
    #[test]
    fn fiber_tests_run_in_fiber_mode() {
        if std::env::var_os("CODIRA_FIBER_TESTS").is_some() || !fiber_mode_supported() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["tasks::tests::fiber_", "--test-threads=1"])
            .env("CODIRA_TASK_FIBERS", "1")
            .env("CODIRA_TASK_WORKERS", "1")
            .env("CODIRA_FIBER_TESTS", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "fiber-mode tests failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Six tests, and this one (which returns at once there).
        assert!(stdout.contains("test result: ok. 7 passed"), "{stdout}");
    }

    /// Runs the `migration_*` tests of this module in a child process with
    /// fibers on, four workers and every readied fiber moved to another
    /// worker (`CODIRA_FIBER_MIGRATE=always`).
    #[test]
    fn migration_tests_run_with_forced_migration() {
        if std::env::var_os("CODIRA_FIBER_TESTS").is_some() || !fiber_mode_supported() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["tasks::tests::migration_", "--test-threads=1"])
            .env("CODIRA_TASK_FIBERS", "1")
            .env("CODIRA_TASK_WORKERS", "4")
            .env("CODIRA_FIBER_MIGRATE", "always")
            .env("CODIRA_FIBER_TESTS", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "migration tests failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Two tests, and this one (which returns at once there).
        assert!(stdout.contains("test result: ok. 3 passed"), "{stdout}");
    }

    /// Tasks that ran on more than one thread, and waits that saw a wrong
    /// task, priority or fiber identity after resuming.
    static MOVED: AtomicUsize = AtomicUsize::new(0);
    static WRONG: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn receive_many(args: *mut u8) {
        // SAFETY: the test passes a channel handle and a count.
        let (channel, count) = unsafe { *args.cast::<(usize, usize)>() };
        let me = with_current(|current| current.borrow().as_ref().map(|task| task.index));
        let fiber = fiber::identity();
        let priority = scheduler::current_priority();
        let mut threads = std::collections::HashSet::new();
        for _ in 0..count {
            threads.insert(std::thread::current().id());
            let _ = receive(channel);
            let now = with_current(|current| current.borrow().as_ref().map(|task| task.index));
            if now != me
                || fiber::identity() != fiber
                || scheduler::current_priority() != priority
                || is_cancelled()
            {
                WRONG.fetch_add(1, Ordering::SeqCst);
            }
        }
        threads.insert(std::thread::current().id());
        if threads.len() > 1 {
            MOVED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Under forced migration a waiting task resumes on other threads, and
    /// after every resume sees its own task, priority and fiber identity.
    #[test]
    fn migration_a_task_resumes_elsewhere_and_keeps_its_state() {
        fiber_test(|| {
            MOVED.store(0, Ordering::SeqCst);
            WRONG.store(0, Ordering::SeqCst);
            let before = stats().fiber_migrations;
            let suspends = stats().fiber_suspends;
            let scope = scope_begin();
            let channel = channel_new(scope, 1, 8);
            let args = (channel, 200usize);
            for _ in 0..8 {
                scope_spawn(
                    scope,
                    receive_many as TaskEntry as usize,
                    std::ptr::from_ref(&args) as usize,
                    std::mem::size_of::<(usize, usize)>(),
                );
            }
            // Nothing is sent until every task waits: a task that always
            // finds an element never suspends, and then never moves.
            while stats().fiber_suspends < suspends + 8 {
                std::thread::yield_now();
            }
            for value in 0..8 * 200 {
                send(channel, value);
            }
            scope_end(scope);
            assert_eq!(WRONG.load(Ordering::SeqCst), 0, "{:?}", stats());
            assert!(MOVED.load(Ordering::SeqCst) > 0, "{:?}", stats());
            assert!(stats().fiber_migrations > before, "{:?}", stats());
        });
    }

    extern "C" fn relay(args: *mut u8) {
        // SAFETY: the test passes two channel handles and a count.
        let (from, to, count) = unsafe { *args.cast::<(usize, usize, usize)>() };
        for _ in 0..count {
            let value = receive(from);
            send(to, value + 1);
        }
    }

    /// Values pass intact through a chain of tasks that keep moving between
    /// workers.
    #[test]
    fn migration_a_relay_chain_delivers_every_value() {
        fiber_test(|| {
            const STAGES: usize = 6;
            const COUNT: usize = 2000;
            let scope = scope_begin();
            let channels: Vec<usize> = (0..=STAGES).map(|_| channel_new(scope, 2, 8)).collect();
            let args: Vec<(usize, usize, usize)> = (0..STAGES)
                .map(|i| (channels[i], channels[i + 1], COUNT))
                .collect();
            for stage in &args {
                scope_spawn(
                    scope,
                    relay as TaskEntry as usize,
                    std::ptr::from_ref(stage) as usize,
                    std::mem::size_of::<(usize, usize, usize)>(),
                );
            }
            let feeder = std::thread::spawn({
                let first = channels[0];
                move || {
                    for value in 0..COUNT as i64 {
                        send(first, value);
                    }
                }
            });
            let mut sum = 0i64;
            for _ in 0..COUNT {
                sum += receive(channels[STAGES]);
            }
            feeder.join().unwrap();
            scope_end(scope);
            let n = COUNT as i64;
            assert_eq!(sum, n * (n - 1) / 2 + n * STAGES as i64);
        });
    }

    fn fiber_mode_supported() -> bool {
        cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    }

    fn fiber_test(test: impl FnOnce() + Send + 'static) {
        if std::env::var_os("CODIRA_FIBER_TESTS").is_none() || !fiber::enabled() {
            return;
        }
        with_timeout(test);
    }

    extern "C" fn receive_one(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        let _ = receive(channel);
    }

    /// Fibers suspended on a channel count as inside Codira code: what a
    /// reload, the drain gate and an update need (`exclusive`) is refused
    /// until their tasks have ended, as for parked threads.
    #[test]
    fn fiber_suspended_tasks_count_as_inside_codira() {
        fiber_test(|| {
            let before = stats().fiber_suspends;
            let scope = scope_begin();
            let channel = channel_new(scope, 8, 8);
            for _ in 0..4 {
                scope_spawn(
                    scope,
                    receive_one as TaskEntry as usize,
                    std::ptr::from_ref(&channel) as usize,
                    std::mem::size_of::<usize>(),
                );
            }
            while stats().fiber_suspends < before + 4 {
                std::thread::yield_now();
            }
            assert!(
                codira_memory::gc::safepoint::exclusive(|| ()).is_none(),
                "exclusive ran while fibers were suspended inside their tasks"
            );
            for value in 0..4 {
                send(channel, value);
            }
            scope_end(scope);
            assert!(
                codira_memory::gc::safepoint::exclusive(|| ()).is_some(),
                "exclusive refused after every task ended"
            );
        });
    }

    static PING_STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn ping(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (to, from) = unsafe { *args.cast::<(usize, usize)>() };
        loop {
            let stop = PING_STOP.load(Ordering::SeqCst);
            send(to, if stop { -1 } else { 1 });
            if stop {
                return;
            }
            let _ = receive(from);
        }
    }

    extern "C" fn pong(args: *mut u8) {
        // SAFETY: as in `ping`.
        let (from, to) = unsafe { *args.cast::<(usize, usize)>() };
        while receive(from) >= 0 {
            send(to, 1);
        }
    }

    extern "C" fn stopper(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        let _ = receive(channel);
        PING_STOP.store(true, Ordering::SeqCst);
    }

    /// Two fibers that keep readying each other through run-next do not
    /// keep their worker from a third that became ready meanwhile: the
    /// run-next streak is bounded. With one worker, an unbounded streak
    /// would never run the stopper, and the pair would never end.
    #[test]
    fn fiber_ping_pong_pair_does_not_starve_its_worker() {
        fiber_test(|| {
            PING_STOP.store(false, Ordering::SeqCst);
            let scope = scope_begin();
            let a = channel_new(scope, 1, 8);
            let b = channel_new(scope, 1, 8);
            let start = channel_new(scope, 1, 8);
            scope_spawn(
                scope,
                stopper as TaskEntry as usize,
                std::ptr::from_ref(&start) as usize,
                std::mem::size_of::<usize>(),
            );
            let suspends = stats().fiber_suspends;
            while stats().fiber_suspends == suspends {
                std::thread::yield_now();
            }
            let pair = (a, b);
            scope_spawn(
                scope,
                ping as TaskEntry as usize,
                std::ptr::from_ref(&pair) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
            scope_spawn(
                scope,
                pong as TaskEntry as usize,
                std::ptr::from_ref(&pair) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
            // Let the pair get going, then ready the stopper from here.
            std::thread::sleep(std::time::Duration::from_millis(20));
            send(start, 1);
            scope_end(scope);
            assert!(PING_STOP.load(Ordering::SeqCst));
        });
    }

    extern "C" fn sleep_briefly(_args: *mut u8) {
        blocking_io(|| std::thread::sleep(std::time::Duration::from_millis(50)));
    }

    /// `blocking_io` on a fiber runs on an I/O thread: forty 50 ms sleeps
    /// on one worker overlap instead of taking two seconds, and the worker
    /// is not replaced (it never blocks).
    #[test]
    fn fiber_blocking_calls_do_not_block_the_worker() {
        fiber_test(|| {
            let started = stats().threads_started;
            let begin = std::time::Instant::now();
            let scope = scope_begin();
            for _ in 0..40 {
                scope_spawn(scope, sleep_briefly as TaskEntry as usize, 0, 0);
            }
            scope_end(scope);
            let elapsed = begin.elapsed();
            assert!(
                elapsed < std::time::Duration::from_millis(1000),
                "forty 50 ms sleeps took {elapsed:?} on one worker"
            );
            assert!(
                stats().threads_started <= started.max(1),
                "a worker was started for a blocked fiber: {:?}",
                stats()
            );
        });
    }

    extern "C" fn poll_until_value(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (input, output) = unsafe { *args.cast::<(usize, usize)>() };
        let mut value = 0i64;
        // Waits by polling with `default`, as a loop that also does
        // something else between looks would.
        while select(&[receive_case(input, &mut value)], true) != 0 {}
        send(output, value);
    }

    extern "C" fn send_seven_later(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        send(channel, 7);
    }

    fn select_within(cases: &[SelectCase], millis: u64) -> usize {
        channel_select_timeout(cases.as_ptr() as usize, cases.len(), millis)
    }

    /// The timer arm: it wins when nothing can proceed, only after the time
    /// has passed, and loses to an operation that can.
    #[test]
    fn select_gives_up_after_its_timeout() {
        with_timeout(|| {
            let scope = scope_begin();
            let channel = channel_new(scope, 1, 8);
            let mut value = 0i64;
            let cases = [receive_case(channel, &mut value)];
            let started = Instant::now();
            assert_eq!(select_within(&cases, 40), 1);
            assert!(started.elapsed() >= Duration::from_millis(40));
            assert_eq!(select_within(&cases, 0), 1);
            send(channel, 5);
            assert_eq!(select_within(&cases, 0), 0);
            assert_eq!(value, 5);
            // With no operation at all it is a sleep; a time too far off to
            // represent is not one that has passed.
            assert_eq!(select_within(&[], 5), 0);
            send(channel, 6);
            assert_eq!(select_within(&cases, u64::MAX), 0);
            scope_end(scope);
        });
    }

    #[test]
    fn select_takes_a_value_that_arrives_before_the_timeout() {
        with_timeout(|| {
            let scope = scope_begin();
            let channel = channel_new(scope, 1, 8);
            scope_spawn(
                scope,
                send_seven_later as TaskEntry as usize,
                std::ptr::from_ref(&channel) as usize,
                std::mem::size_of::<usize>(),
            );
            let mut value = 0i64;
            let cases = [receive_case(channel, &mut value)];
            assert_eq!(select_within(&cases, 60_000), 0);
            assert_eq!(value, 7);
            scope_end(scope);
        });
    }

    /// Fibers have no thread to sleep on: the timer thread wakes them.
    #[test]
    fn fiber_select_with_a_timeout_wakes() {
        fiber_test(|| {
            let scope = scope_begin();
            let input = channel_new(scope, 1, 8);
            let output = channel_new(scope, 1, 8);
            let pair = (input, output);
            scope_spawn(
                scope,
                time_out_then_report as TaskEntry as usize,
                std::ptr::from_ref(&pair) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
            // 2 is "timed out": nothing was ever sent on `input`.
            assert_eq!(receive(output), 2);
            send(input, 9);
            assert_eq!(receive(output), 9);
            scope_end(scope);
        });
    }

    extern "C" fn time_out_then_report(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (input, output) = unsafe { *args.cast::<(usize, usize)>() };
        let mut value = 0i64;
        let cases = [receive_case(input, &mut value)];
        assert_eq!(select_within(&cases, 20), 1);
        send(output, 2);
        assert_eq!(select_within(&cases, 60_000), 0);
        send(output, value);
    }

    /// A fiber that polls with `select`/`default` lets the fiber it waits
    /// for run on the same worker.
    #[test]
    fn fiber_polling_select_lets_others_run() {
        fiber_test(|| {
            let scope = scope_begin();
            let input = channel_new(scope, 1, 8);
            let output = channel_new(scope, 1, 8);
            let pair = (input, output);
            scope_spawn(
                scope,
                poll_until_value as TaskEntry as usize,
                std::ptr::from_ref(&pair) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
            scope_spawn(
                scope,
                send_seven_later as TaskEntry as usize,
                std::ptr::from_ref(&input) as usize,
                std::mem::size_of::<usize>(),
            );
            assert_eq!(receive(output), 7);
            scope_end(scope);
        });
    }

    extern "C" fn relay_many(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (from, to) = unsafe { *args.cast::<(usize, usize)>() };
        for _ in 0..10_000 {
            let value = receive(from);
            send(to, value + 1);
        }
    }

    extern "C" fn source_many(args: *mut u8) {
        // SAFETY: the test passes a channel handle.
        let channel = unsafe { *args.cast::<usize>() };
        for value in 0..10_000i64 {
            send(channel, value);
        }
    }

    extern "C" fn check_many(args: *mut u8) {
        // SAFETY: the test passes two channel handles.
        let (from, report) = unsafe { *args.cast::<(usize, usize)>() };
        let mut bad = 0i64;
        for expected in 0..10_000i64 {
            if receive(from) != expected + 2 {
                bad += 1;
            }
        }
        send(report, bad);
    }

    /// A pipeline of fibers on one worker -- source, two relays, checker --
    /// delivers every element in order, its stages suspending and readying
    /// each other.
    #[test]
    fn fiber_pipeline_on_one_worker_delivers_in_order() {
        fiber_test(|| {
            let before = stats();
            let scope = scope_begin();
            let a = channel_new(scope, 4, 8);
            let b = channel_new(scope, 4, 8);
            let c = channel_new(scope, 4, 8);
            let report = channel_new(scope, 1, 8);
            scope_spawn(
                scope,
                source_many as TaskEntry as usize,
                std::ptr::from_ref(&a) as usize,
                std::mem::size_of::<usize>(),
            );
            for pair in [(a, b), (b, c)] {
                scope_spawn(
                    scope,
                    relay_many as TaskEntry as usize,
                    std::ptr::from_ref(&pair) as usize,
                    std::mem::size_of::<(usize, usize)>(),
                );
            }
            let checker = (c, report);
            scope_spawn(
                scope,
                check_many as TaskEntry as usize,
                std::ptr::from_ref(&checker) as usize,
                std::mem::size_of::<(usize, usize)>(),
            );
            assert_eq!(
                receive(report),
                0,
                "elements arrived out of order or changed"
            );
            scope_end(scope);
            let after = stats();
            assert_eq!(after.fibers - before.fibers, 4);
            assert!(after.fiber_suspends > before.fiber_suspends);
            assert_eq!(after.threads, 1, "one worker: {after:?}");
        });
    }

    /// Recurses until the stack runs out.
    #[inline(never)]
    fn recurse(depth: u64) -> u64 {
        let frame = [depth; 64];
        std::hint::black_box(&frame);
        if std::hint::black_box(depth) == u64::MAX {
            return 0;
        }
        recurse(depth + 1).wrapping_add(frame[3])
    }

    extern "C" fn recurse_forever(_args: *mut u8) {
        std::hint::black_box(recurse(0));
    }

    /// In a child process (`CODIRA_TEST_STACK_OVERFLOW=1`): a task that
    /// recurses without end.
    #[test]
    fn stack_overflow_child() {
        if std::env::var_os("CODIRA_TEST_STACK_OVERFLOW").is_none() {
            return;
        }
        let scope = scope_begin();
        scope_spawn(scope, recurse_forever as TaskEntry as usize, 0, 0);
        scope_end(scope);
    }

    /// A task that overflows its stack ends the process with the standard
    /// library's stack-overflow error, on a fiber (its guard page) as on a
    /// thread -- not with a bare segmentation fault.
    #[test]
    fn a_task_overflowing_its_stack_reports_it_in_both_modes() {
        if std::env::var_os("CODIRA_TEST_STACK_OVERFLOW").is_some() || !fiber_mode_supported() {
            return;
        }
        for fibers in ["0", "1"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "tasks::tests::stack_overflow_child",
                    "--exact",
                    "--test-threads=1",
                ])
                .env("CODIRA_TEST_STACK_OVERFLOW", "1")
                .env("CODIRA_TASK_FIBERS", fibers)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "fibers={fibers}: the child did not fail"
            );
            assert!(
                stderr.contains("has overflowed its stack")
                    && stderr.contains("fatal runtime error: stack overflow"),
                "fibers={fibers}: {stderr}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(
                    output.status.signal(),
                    Some(libc::SIGABRT),
                    "fibers={fibers}: {:?}",
                    output.status
                );
            }
        }
    }
}
