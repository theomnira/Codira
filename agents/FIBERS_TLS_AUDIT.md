# Tasks as fibers: the thread-local state audit

What a task run as a fiber (`CODIRA_TASK_FIBERS=1`; see "Tasks as fibers"
in `USING_CODIRA.md`) may find in thread-local storage, and whether each
piece stays right if a suspended fiber resumes on another worker (a
*migration*, which the runtime does not do yet). It covers every
`thread_local!` in codira_runtime, codira_memory, codira_runtime_capi and
codira_healing, what generated code reaches, and the OS and standard-library
state a migration would carry across. Today fibers are *pinned* to the worker
that started them, and every switch exchanges the task-level state
(`tasks::fiber::TaskTls`, `codira_memory::gc::safepoint::FiberMutator`).

Verdicts:
- OK-M: correct under migration as is.
- SWAP: per-task state, already swapped at each switch, so it moves with
  the fiber. Correct under migration.
- FIXED: state the first version of fiber mode left per thread, with the
  consequence described; now swapped (or, for `lazy`, keyed by the fiber).
- NEEDS-MIGRATION: correct pinned, wrong after a migration unless changed
  (section 6).

## 1. Generated code

| what | how compiled code reaches it | verdict |
|---|---|---|
| GC poll byte | a module-local global (`codira.gc.poll_byte`), not TLS | OK-M |
| frame-record chain | calls `codira_gc_chain_slot()` once at function entry and links/unlinks through the address it got. On a fiber that address is the fiber's own head (`frames::SLOT` override), not the thread's TLS. | OK-M: an activation keeps the fiber's slot whatever thread it resumes on |
| dispatch table, fn cells, type tables | globals of the loaded library | OK-M |
| `thread_local` globals in LLVM IR | none: codegen never sets a TLS mode (no `set_thread_local*` anywhere in codegen) | OK-M |

Generated code reads no TLS, so the hazard is entirely in the Rust runtime
(section 5).

## 2. codira_memory

| TLS | meaning | verdict |
|---|---|---|
| `safepoint::MODE`, `DEPTH`, `CURRENT` | mutator state of the running code | SWAP (`MutatorState` via `FiberMutator::switch_in/out`) |
| `safepoint::HOLDER` | owns the *thread's* record | OK-M: per thread by design; fiber records are separate |
| `Record::thread` (field, not TLS) | preemption handle captured when the `FiberMutator` is created | NEEDS-MIGRATION: after a migration SIGURG would go to the old thread. `switch_in` must store the current thread's handle (an atomic store) |
| `Record::high` / `chain` | fiber stack base, fiber head cell | OK-M (the fiber's own) |
| `frames::CHAIN` | the thread's own head | OK-M |
| `frames::SLOT` | the override pointing at the running fiber's head | SWAP (part of `MutatorState`) |
| `frames::STRESS_COUNT` | GC-stress counter | OK-M (any thread's count will do) |
| `heap::THREAD_CACHES` | per-thread allocation runs | OK-M for allocation: no allocation spans a suspend. Cascade's `release_last_cell` checks the run by address and falls back to the locked release when the cell is not that thread's last one (Cascade session confirmed), so a fiber migrating between allocation and release is sound, only slower |
| `region::CACHE` | per-thread cache of zeroed region chunks | OK-M: chunks are not owned by the thread, only cached there |

## 3. codira_runtime

| TLS | meaning | verdict |
|---|---|---|
| `tasks::CURRENT` | running task (cancellation tree) | SWAP |
| `scheduler::PRIORITY` | running task's class | SWAP |
| `scheduler::LOCAL`, `IS_WORKER` | the worker's deques | OK-M: per thread by design, read fresh by each call |
| `fiber::WORKER`, `RUNNING_FIBER`, `YIELDER`, `GUARD_PAGE` | the worker's fiber queues; the running fiber, its yielder and guard page | OK-M for `WORKER` (per thread). The other three are set by the worker around each resume; under migration they must be set by the *resuming* worker, which they already are |
| `fuel::BUDGETS` | open `@budget` frames | SWAP |
| `native_db::SCOPES` | open `transact` scopes | SWAP |
| `native_db::OPEN_TXNS` | transactions begun, not finished | FIXED (was: fiber A begins a transaction and suspends; fiber B on the same worker saw it among "this thread's", which probation's `ThreadMark` counts): swapped like `SCOPES` |
| `native_db::LAST_OS_ERROR`, `native_db::table::LAST_SCHEMA_ERROR`, `native_fs::LAST_OS_ERROR`, `native_net::LAST_OS_ERROR`, `native_memory::LAST_HUGE_PAGES` | set by one call, read by a later one | SWAP |
| `native_tls::LAST_ERROR` | last TLS-library error | FIXED: swapped |
| `tasks::OPEN` | scopes/groups this thread opened | FIXED: swapped. Per task in meaning; before, entries of two fibers interleaved on one worker (harmless: `note_closed` removes by handle and `abandon_since` runs on host threads only), now `open_depth` is the task's |
| `lazy::me()` (`ME`) | the identity that owns a lazy global's initialisation | FIXED (was: a reader that found the initialisation running on another worker waited on a plain condition variable, blocking its whole worker and every fiber pinned there until the value was ready. Not a deadlock and not a wrong result: the compiler lets a lazy initializer only compute -- no tasks, no channels, no joins -- so an initializing fiber never suspended, and the thread was the right identity). Readers now wait through `tasks::fiber::WaitQueue`, so their worker runs other fibers; since an initializer that reads another lazy `let` can then suspend while it waits, the identity is the running fiber (`tasks::fiber::identity`). Test: `lazy_lets_read_by_sibling_tasks_are_computed_once` (crates/codira/tests/task_values.rs), threads with four workers and fibers with one and with four |
| `tasks::...::STATE` | xorshift state for `select` | OK-M |
| `string::format::IN_PROGRESS` | debug-format cycle guard | OK-M: formatting never suspends |
| `builtins::CAPTURE` | host output capture (tests) | OK-M: host-side; tasks on workers are not captured in either mode |
| `probation::ACTIVE`, `ESCAPED` | a guarded host call and its escaped fault | OK-M: host threads only. A probation fault's `siglongjmp` never runs on a worker; a task's panic aborts as in thread mode |

## 4. codira_runtime_capi and codira_healing

| TLS | verdict |
|---|---|
| `capi::thread::GUARDS` (host-held mutator guards) | OK-M: host API, never on a fiber |
| `healing::trap::CHECKPOINT`, `LAST_FAULT` | OK-M: `protected` wraps host calls only (codira run/test/start/bench). A worker has no checkpoint, so a fault on a fiber ends the process as on a thread. If a checkpoint were ever taken on a fiber, migration would make the `siglongjmp` target another thread's stack; that must stay forbidden (assert it when migration lands) |

## 5. Rust std, LLVM and libc

- **LLVM caches TLS addresses.** It treats the address of a thread-local as
  constant within a function (`llvm.threadlocal.address`), and may compute
  it once and reuse it after a call. Any Rust function that touches a
  `thread_local!` both before and after a suspension would, after a
  migration, read and write the *previous* thread's slot. The functions in
  that position:
  - `safepoint::blocking`: `record()` before `f()`; `make_running`
    (`MODE.with`) and the resume guard after.
  - `fiber::WaitQueue::wait`: `current()` before.
  - `fiber::suspend`: `YIELDER` before.
  - every caller of `wait_on` / `sleep_while` / `transfer` / `select`
    that touches TLS after the wait (`scheduler().block_end` is not TLS;
    `channel.try_*` is not TLS).

  Fix for migration: suspension stays `#[inline(never)]`. Every TLS access
  *after* a suspension goes through `#[inline(never)]` accessor functions
  that compute the address afresh. A test runs the suite under
  `-C opt-level=3` with migration forced (a debug switch that moves every
  resumed fiber to another worker). The safepoint code needs the most care:
  `blocking`'s `Resume` drop reads `MODE`.
- **parking_lot.** A `MutexGuard` is never held across a suspension:
  `WaitQueue::wait` unlocks first (`MutexGuard::unlocked`). parking_lot's
  raw mutexes may be unlocked from another thread (no `deadlock_detection`
  feature in the workspace), so a relock on the new thread is fine.
- **`RefCell` borrows across a suspension:** none. `WORKER` and `LOCAL`
  borrows end before `resume`.
- **errno:** read right after each syscall, before any suspension. OK-M.
- **Signal state per thread:** sigaltstack (needed for the guard-page
  handler) is installed by `register_worker` on every worker. OK-M. The
  signal mask is untouched.
- **corosensei:** supports resuming a coroutine on another thread when
  the coroutine's closure is `Send`. Ours captures a `Job`, which is
  `Send`, but `Coroutine` itself is `!Send`, so migration needs
  `unsafe impl Send` on a wrapper, justified by this audit.

## 6. What migration needs beyond the above

1. `Record::thread` updated in `switch_in`.
2. TLS-after-suspend accessors made `#[inline(never)]` (section 5), and a
   debug mode that forces every resumed fiber onto another worker, run over
   the whole suite at `-O3`: that run is the gate for migration.
3. Where a woken fiber runs: wake it into the *waker's* worker (run-next
   there). The fiber's `Inbox` owner and the worker's `live` count move with
   it.
4. A `Send` wrapper for corosensei's `Coroutine` (its closure captures a
   `Send` job), justified by this audit.
5. Cascade: compiled code holds no borrows or epoch slots across a call
   into the runtime, so a suspension needs no quiescence change; assert
   that no host `Mutator` is live inside a fiber.
6. Healing and probation: assert that no checkpoint or guarded call is
   active on a worker when a fiber suspends.
