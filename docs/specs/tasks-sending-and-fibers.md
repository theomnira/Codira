# Tasks: what crosses, `send func`, and fibers

**Status:**

| part | status |
|---|---|
| crossing rules, `Send`/`Share`, moves | stable since 26.12 (on by default) |
| `send func` | stable since 26.12 |
| frozen containers (`FrozenArray`, `FrozenMap`) | stable since 26.12 |
| pointer crossing rules (`std.memory`) | stable since 26.12 |
| tasks as fibers | **off by default** (`CODIRA_TASK_FIBERS=1`; Linux x86-64 and AArch64 only) |

**Implementation:** `crates/codira_hir/src/send.rs` (the crossing judgement),
`crates/codira_hir/src/moves.rs` (moves), `crates/codira_hir/src/ty.rs` and
`ty/infer.rs` (`send func`), `std/task/send.code` (`Send`, `Share`),
`std/collections/frozen.code`, `std/memory/{pointer,unsafe_pointer,arc_pointer}.code`,
`crates/codira_runtime/src/tasks/fiber.rs` (fibers). User guide:
`agents/USING_CODIRA.md`, "What crosses between tasks", "Function values
and closures" and "Tasks as fibers"; thread-local audit:
`agents/FIBERS_TLS_AUDIT.md`.

## 1. Crossings

A value **crosses** to another task when it is a `spawn`ed task's argument,
a value sent on a channel or a session endpoint, or a `group` task's
result. Every crossing is a *snapshot*: neither side can change what the
other holds afterwards.

| type | crosses | cost |
|---|---|---|
| integers, floats, `bool`, `str` | copied | the bytes |
| `String` | shared | 24 bytes; no copy of the text |
| `[T]`, `T` crossing | copied by the sender | one allocation and copy per array, nested arrays too |
| records, tuples, `T?`, enums of crossing types | copied as values | the bytes, plus their arrays' copies |
| a *frozen* class (every field `let`, of shareable types) | shared | 8 bytes |
| a class with a `var` (or unmarked) field | **moved** when fresh and the crossing is its last use (section 1.3); otherwise rejected | 8 bytes |
| channels, session endpoints | only as a task's parameter | -- |
| `send func(A) -> R` (section 2) | shared | 8 bytes |
| plain `func` values, lazy pipelines, unbounded generic `T` | rejected | -- |
| `FrozenArray[E]`, `FrozenMap[K, V]` with shareable arguments | shared | 8 bytes |
| `Pointer[T]`, `UnsafePointer[T]` | **never** | -- |
| `ArcPointer[T]` | shared, when `T` is shareable | 8 bytes |

**Shareable** means "crosses without a copy": scalars, `str`, `String`,
frozen classes, shareable frozen containers, `ArcPointer[T]` of a shareable
`T`, `send func` values, and records, tuples, optionals and enums of those.
Arrays are not shareable.

### 1.1 Frozen classes

A class all of whose fields are declared `let` is frozen. A `let` field is
set only when the value is built and never assigned again (the checker
rejects `t.weight = 2` anywhere). A frozen class may not hold an array (it
would share a mutable array); the error names the field.

**Data-race argument.** Every write to a frozen object happens before any
reference to it exists; every crossing synchronises (the channel, the
scheduler's queue, a group's join); no write happens after. So no two
threads ever access one of its fields with one of them writing.

### 1.2 Frozen containers

`std.collections.frozen` declares `FrozenArray[E]` and `FrozenMap[K, V]`
with `@frozen_container`. The compiler treats such a class as shareable
when its type arguments are, **trusting** the attribute and honouring it
only in the standard library. The trust rests on three properties written
out in the source: the field holding the data is private; the only
constructor (`freeze_array`, `freeze_map`) stores a fresh copy no other
code references; and no method returns, stores, passes on or writes it
(methods that hand out data return fresh copies). A class that loses one
of these properties must lose the attribute.

### 1.3 Moves

An object of a class with `var` fields may be given to a `spawn`ed task, or
sent on a channel, when it is **moved**: the argument is a binding made in
the same block (`let c = Counter { .. }`, or an array built there), whose
every other mention never copies the reference, and the crossing is its
last use (not inside a loop, closure or handler of that block, and nothing
mentions it afterwards). The class's fields must all hold shareable values.
A channel may carry such objects when every value sent on it is moved. A
received array or object (`let j = <-inbox`) counts as a fresh binding and
may be moved on. Anything else is rejected, with a note saying where a move
would work.

### 1.4 `Send` and `Share`

`std.task.send` declares two marker traits:

- a type implements `Send` when its values can cross, and `Share` when they
  cross without a copy; `Share` has `Send` as a supertrait;
- the compiler decides both from the type; `extend T: Send` is an error;
- a generic function can be `spawn`ed when every parameter crosses, a type
  parameter counting as crossing when bounded by `Send` or `Share`; inside a
  generic function a channel of `T` needs `T: Send`; the copy at a crossing
  is generated per instance.

### 1.5 Pointers

The pointers of `std.memory` hold an address, which the crossing walk would
otherwise treat as a plain integer. They are judged by what they give
access to, through attributes honoured only in the standard library:

- `Pointer[T]` and `UnsafePointer[T]` are `@task_local_pointer`: they
  **never cross**, whatever `T` is, because both write through their
  address:
  > `` `UnsafePointer[i64]` writes through its address, so two tasks
  > holding it would race on what it points to: send the value itself, or
  > share it as a frozen class ``
- `ArcPointer[T]` is `@shared_pointee`: it crosses when `T` is shareable,
  because it only reads its pointee (written once, by `new`) and keeps its
  count with atomic operations:
  > `` `ArcPointer[Counter]` shares what it points to between tasks, and
  > `Counter` cannot be shared: ... ``
- A raw address held as a `usize` is an integer and crosses as one; turning
  it back into a pointer in another task is unchecked code.

All three pointer types hold plain data only; see
[raw-memory-intrinsics.md](raw-memory-intrinsics.md).

### 1.6 Garbage collection of values in flight

A value in flight that holds references (a task's arguments from `spawn`
until the task finishes; elements queued in a channel or session) is kept
where the collector scans it conservatively, so what it refers to stays
alive and is not moved while in flight.

## 2. `send func`

### 2.1 Syntax

```
FunctionType ::= 'send'? 'func' '(' Types ')' ('->' Type)?
```

### 2.2 Semantics

- A **closure** gets the type `send func(..)` where it is created when
  everything it captures is shareable. A closure never writes its captures,
  so the value is then shared like a frozen object.
- A **named function** converts to `send func` as it is (it captures
  nothing).
- A `send func` converts to the plain `func` of its signature. A plain
  `func` value **never** becomes a `send func` (its captures were not
  checked).
- A `send func` may be a task's argument or a value sent on a channel.
  `spawn` still runs a named function: hand the value to it as an
  argument.
- A hot reload repoints the value's code cell as for any function value, so
  a task calls the new code.

### 2.3 Diagnostics

- ``this closure is a `send func`, so it may run in another task, but it
  captures `xs`, a `[i64]`, which cannot cross to a task``
- ``a `send func` is expected, and this is a `func(i64) -> i64` ...``
- ``a task cannot be given a `func(i64) -> i64` ...``

### 2.4 Example

From `send_functions_cross_to_tasks`
(`crates/codira/tests/language_fixes.rs`):

```codira
func double(x: i64) -> i64 { x * 2 }
func serve(h: send func(i64) -> i64, x: i64, results: Channel[i64]) { results <- h(x) }

public func main() {
    let base: i64 = 100
    let label: String = "x"
    let add_base: send func(i64) -> i64 = func(x: i64) -> i64 { x + base + label.len() as i64 }
    scope {
        let results = channel(4)
        spawn serve(add_base, 1, results)
        spawn serve(double, 21, results)
        let a = <-results
        let b = <-results
        println(a + b)          // 144
    }
}
```

## 3. Tasks as fibers

### 3.1 Enabling

`CODIRA_TASK_FIBERS=1` in the environment, read once per process. It is
honoured on Linux on x86-64 and AArch64 only; elsewhere the runtime logs
"CODIRA_TASK_FIBERS=1 is not supported on this platform; tasks run on
threads" and tasks run on threads. **Off by default:** a task readied by a
running one waits in that worker's run-next slot, even with other workers
idle, until the running task waits or ends, so a task that sends and then
computes for long delays its receiver, which on threads runs at once.

### 3.2 Behaviour

- A task runs on a stack of its own (8 MiB reserved, committed as used,
  pooled per worker), switched in user space.
- A task that waits (a channel operation, `select`, a join, a lazy `let`
  being initialised elsewhere) suspends, and its worker runs another task.
- A send or receive that readies a waiting task runs it next on the same
  worker (a run-next slot), even if it last ran on another. The slot is
  bounded (64 picks in a row or 1 ms), and every 61st pick starts a new
  task. Idle workers steal ready tasks.
- For the collector a suspended task is a parked mutator of its own: its
  stack and frame records are scanned, it is never waited for, and it counts
  as inside Codira code (a reload or an update waits for it).
- A read or write on a TCP connection is made on the task's own worker with
  `MSG_DONTWAIT`. If it would block, the task suspends until an idle worker,
  waiting in `epoll`, sees the socket ready; busy workers look without
  waiting when their ready queue empties and every 61st pick, and a monitor
  thread looks when nobody has for 10 ms. The connection's timeouts apply,
  and closing or shutting it down ends the wait.
- Every other blocking runtime call (files, `accept`, `connect`, TLS,
  datagrams, sleeps, child processes) runs on an I/O thread while the task
  is suspended. Foreign code that blocks without going through it blocks the
  worker it runs on.
- A stack overflow stops the process with the standard library's
  stack-overflow error (the fiber's guard page).
- Per-task state that the runtime used to keep per thread (open scopes and
  groups, open database transactions, the TLS library's last error) is
  exchanged at every switch. `agents/FIBERS_TLS_AUDIT.md` lists every
  thread-local and how each stays correct when a task changes worker.
- On Linux 6.13 and later the guard page is inside the stack's mapping, and
  the number of waiting tasks is bounded by memory. On older kernels each
  stack takes two of the process's `vm.max_map_count` mappings, and the
  program stops at about 32,000 waiting tasks.

### 3.3 Measured

`agents/USING_CODIRA.md`, "Tasks as fibers", has the measurements against
threads (`examples/fabric_bench`). Spawn/join is 1.08-1.17x slower with
fibers; pipelines whose stages share a worker are faster; with four
workers, pipeline stages spread over workers and stay there.

### 3.4 Limitations

- Linux x86-64 and AArch64 only.
- Foreign code that blocks outside the runtime's blocking calls blocks
  the worker.

## 4. Limitations (crossing)

- A mutable object cannot be moved along a session, through a binding that
  was passed on (a parameter, a field), or when received by `select`.
- An object whose fields hold arrays or other mutable objects cannot be
  moved.
- Trait objects (`dyn Trait`) do not cross.
- `std` maps and other collections are classes with `var` fields and cross
  only by a move of a fresh one, which their array fields rule out; send an
  array of entries, or freeze them.

## 5. Tested by

- `crates/codira/tests/language_fixes.rs`: `send_functions_cross_to_tasks`.
- `crates/codira/tests/task_values.rs`:
  `the_standard_librarys_pointers_declare_how_they_cross`,
  `pointers_that_write_never_cross_between_tasks`,
  `an_arc_pointer_crosses_when_its_pointee_can_be_shared`,
  `a_pointer_to_a_string_is_refused_through_a_generic_wrapper`,
  `lazy_lets_read_by_sibling_tasks_are_computed_once`, and the crossing
  tests of Strings, arrays, records, enums, frozen classes and moves in the
  same file.
- `crates/codira/tests/lazy_globals.rs`:
  `frozen_arrays_and_maps_are_lazily_initialised_and_shared_by_tasks`,
  `only_the_standard_librarys_containers_are_shareable`,
  `a_frozen_array_is_passed_to_tasks_without_a_copy`,
  `freezing_copies_the_outer_array_and_nested_arrays_are_not_shareable`,
  `what_a_frozen_value_hands_out_is_a_fresh_copy_and_it_iterates`.
- `crates/codira_runtime/tests/fabric_crossing.rs` (crossings while a host
  thread collects, relocation off and on) and `fabric_cascade.rs` (moves
  under Cascade).
- `crates/codira_runtime/tests/fibers.rs`:
  `moved_objects_survive_relocation_on_fibers`,
  `a_reload_waits_for_suspended_fibers`.
