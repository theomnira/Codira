# Fault domains: a call that fails without taking the process with it

Status: built. Linux x86-64 and AArch64 in full; other Unix systems without
the stack limit and with weaker deadlines; Windows not at all. Rust hosts
only: the C API and the Node and Bun bindings do not offer it yet.

Implemented in `crates/codira_runtime/src/domain.rs`, with the guard in
`native/fault_guard.c`. Tested by `crates/codira_runtime/tests/fault_domains.rs`.

## Requirements

A host that runs Codira code in a long-lived process needs one bad request to
fail and the rest to carry on.

Functional:

- A panic, a failed run-time check, running out of memory, stack overflow, a
  passed deadline and a cancellation each end the call they happen in with an error that says which.
- The same runtime answers the next call.
- Calls made with plain `invoke` behave as before.

Non-functional:

- No compiler change, so libraries already built are covered.
- No cost to code that is not running a contained call.
- Never a wrong result. Where a call cannot be ended safely, it is not ended
  there; at worst the process stops, as it did before.

Constraints: compiled Codira code does not unwind, the collector scans stacks
conservatively, and the runtime's Rust frames hold locks and owned values that
must not be jumped over.

## Design

```text
  host thread                              call thread ("codira-call")
  -----------                              ---------------------------
  invoke_contained(name, args, limits)
    | resolve the function
    | spawn ------------------------------> protect the low end of the stack
    |                                       sigsetjmp            <---------.
    |                                         Codira code                  |
    |   deadline passed, or cancelled           |                          |
    |     set the "ended" word                  |  panic                   |
    |     arm the loop polls  ------------>     |  failed allocation       | siglongjmp
    |     send the preemption signal ---->      |  low stack / guard fault |
    |       every millisecond                   |  poll / signal ----------'
    |                                       release what the frames held
    | <------------------------------------ Ok(value) or Fault { kind, .. }
```

There is one way out, a jump to a guard around the call, and several ways of
deciding to take it.

| Fault | Who notices | Where the thread is |
|---|---|---|
| Panic in compiled code | the guarded panic entry | the panic |
| Panic raised by a runtime function, `@budget` exhausted | `report_panic`, the fuel hooks | the runtime function, which owns nothing by then |
| Trap: a `@runtime_checked` precondition that fails (reported as a panic; Linux) | the handler of the trap signal | the trap |
| Out of memory | the allocator, after a full collection | the failed allocation |
| Stack overflow | an allocation with under 96 KiB of stack left, or the fault on the protected zone | the allocation, or the faulting frame |
| Deadline, cancellation | the caller, then the call thread | its next safe instant |

A safe instant is one where only compiled frames, and runtime frames holding
nothing, lie above the guard. The thread is at one when it enters an
allocating runtime function, when a loop polls, and when the preemption signal
finds its program counter inside a loaded Codira library. The runtime knows
those ranges already, to stop threads for collection.

The stack zone has two halves. The runtime's own functions use more stack
than a compiled frame, so one of them may reach the zone first. The upper
half is then opened to let it finish, and the lower half stays protected for
the recursion that follows.

## Interface

```rust
use std::time::Duration;
use codira_runtime::{CancelHandle, FaultKind, Limits};

let handle = CancelHandle::new();          // handle.cancel() from any thread
let limits = Limits::new()                 // 8 MiB of stack
    .stack(1 << 20)                        // or another size
    .deadline(Duration::from_millis(250))
    .cancel_with(&handle);

match runtime.invoke_contained::<i64, _>("handle_request", (id,), &limits) {
    Ok(status) => respond(status),
    Err(error) => match error.fault().map(|fault| fault.kind) {
        Some(FaultKind::Deadline) => respond_timeout(),
        Some(_) => respond_failed(&error),
        None => return Err(error),         // no such function, wrong types
    },
}
```

`Limits::on_this_thread()` contains panics, memory exhaustion and `@budget`
exhaustion on the caller's own thread.

`FaultKind`: `Panic`, `OutOfMemory`, `StackOverflow`, `Deadline`, `Cancelled`,
`Budget`. The arguments are consumed by a call that faulted.

## What is put back, and what is not

Put back by the runtime: task scopes and groups (their tasks cancelled and
joined), database transactions, `@region` arenas, lazily initialised `let`s
(back to not computed, so the next reader runs the initializer), `@budget`
frames and the fuel counter they capped, collector bookkeeping.

Not put back:

- Writes to objects, files or the network that already happened.
- `defer` blocks and other code the abandoned frames would have run: a lock
  taken through `std.sync` stays held, a handle stays open.
- With a runtime fuel limit and a `@budget(fuel:)` function, the fuel a
  faulted call used inside it is not charged.

Treat state the failed call was changing as suspect. Change it in a
transaction, or build the new value and publish it last.

## Limits

- A panic in a task the call spawned still ends the process, on whichever
  thread the task ran.
- `exit` ends the process, and so does a failed run-time check while the call
  has a scope or transaction open, or away from Linux.
- The collector scans stacks conservatively. The unused stack is cleared after
  a fault, but a stale word elsewhere could still keep what the failed call
  built alive until it is overwritten.
- A deadline or cancellation does not wake a thread blocked in a channel or
  I/O operation; the call ends when the operation returns. A call that has
  spawned tasks waits for them: a task that never checks `cancelled()` holds
  it up. A call that finishes before reaching a safe instant returns its
  value.
- The preemption signal is Linux only. Elsewhere on Unix a deadline ends a
  call at an allocation or at the poll of a loop with no known bound, so a
  long counted loop or a recursion that allocates nothing is not ended.
- Stack overflow is not contained while the call has a scope or transaction
  open and the frame that overflows does not allocate, or when a single frame
  is larger than the 128 KiB zone.
- With `CODIRA_PREEMPT_SIGNAL=off` there is no signal; with
  `CODIRA_GC_FRAMES=0` at build time there are no polls.
- A string formatted into more than a few hundred bytes by `to_string` and
  then failing to allocate leaks that buffer.

## Cost

Measured on a 4-core x86-64 virtual machine, release build, calling a function
that adds two integers:

| Call | Time |
|---|---:|
| `invoke` | 0.07 µs |
| `invoke_contained`, `Limits::on_this_thread()` | 0.2 µs |
| `invoke_contained` with a thread of its own | 60 µs |

Code outside a contained call pays one atomic load at each poll while some
call is past its deadline, and nothing otherwise.

## Trade-offs

| Decision | Instead of | Why | Cost |
|---|---|---|---|
| Jump past compiled frames | unwinding tables | works on libraries already built; no code size | nothing those frames would have done happens |
| A thread per limited call | switching stacks in place | the stack limit is the thread's own, and a second thread can watch the deadline | 60 µs a call |
| Preemption signal and polls | a check in every loop and call | costs nothing until a call is cancelled | Linux only for code with no polls |
| Refuse on Windows | accept and not contain | a limit that silently does nothing is worse than an error | no containment there |

## To revisit

- Keep call threads for reuse, if 60 µs matters to a caller.
- Offer the limits through the C API and the bindings.
- Windows: a guard over structured exception handling, and the stack guard
  page the system already provides.
- macOS: suspend the thread and read its program counter, in place of the
  signal.
- Contain a panic in a spawned task by failing its scope.
