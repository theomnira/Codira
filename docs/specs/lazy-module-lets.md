# Lazily initialised module-level `let`s

**Status:** stable since 26.12 (on by default) on the LLVM back end.
`codira run --jit` (Cranelift) refuses it by name and the program runs on
LLVM.

**Implementation:** `crates/codira_hir/src/code_model/const.rs` (constant
or lazy; the lazy rules), `crates/codira_hir/src/lazy_derive.rs` (the
initializer function, the reload hash, diagnostic placement),
`crates/codira_hir/src/realtime.rs` (effects of a read),
`crates/codira_codegen/src/ir/body/lazy.rs` (reads),
`crates/codira_runtime/src/lazy.rs` (cells and the state machine),
`std/collections/frozen.code` (frozen containers). User guide:
`agents/USING_CODIRA.md`, "Module-level `let`: constants" and "Lazily
initialised `let`s".

## 1. Syntax

No new syntax. A module-level `let` with a type and an initializer:

```codira
let ROUTES: Routes = build_routes()     // runs once, at the first read
let GREETING: String = "hello" + ", world"
public let LIMIT: i64 = compute_limit() // importable like a constant
```

The type is required. Visibility (`public`, `internal`, private) and
imports (`import limits.{LIMIT}`) work as for any item. A module-level
`var` stays an error, by design: ``module-level `var` is not supported:
`spawn`ed tasks run in parallel, ...``.

## 2. Classification

Every module-level `let` is one of:

- **A constant**, when its initializer is a constant expression of an
  integer, float, `bool` or `str` type: literals, other constants, unary
  and binary operators, numeric `as`, parentheses and `if`/`else`. The
  compiler evaluates it with the run-time rules (wrapping `+ - *`,
  truncating `/ %`, masked shifts, saturating float-to-integer `as`), and
  every read is that value. A division by zero in it is a compile-time
  error. A constant has no storage and reading it has no effect.
- **Lazily initialised**, when the initializer calls a function or its type
  needs storage at run time (`String`, a record, an optional, an enum, a
  frozen class). This document specifies these.

## 3. Semantics

1. The compiler writes the initializer into an ordinary function,
   `__lazy_init_NAME`, whose body is the initializer.
2. The value is stored in a runtime-owned **cell**. It is initialised **at
   the first read**, once per process. Every read returns the value that
   one run produced.
3. A program that never reads the `let` never runs its initializer.
4. If the initializer panics, the panic ends the process at the first read
   (every panic ends the process today). The runtime has a *poisoned* state
   for initializers that fail without ending the process; a later read of a
   poisoned cell reports: ``the initializer of `X` failed on an earlier read,
   so its value does not exist``.

### 3.1 Concurrency

- Exactly one reader runs the initializer. Readers that arrive meanwhile
  wait, then read the same value. A waiting reader never spins and never
  holds up a garbage collection (it waits in a blocking region).
- A read of an initialised `let` is one acquire load of the cell's state
  and a load of the value; a field of a record `let` is read in place.
- Because the value is shared by every task, its type must be
  **shareable** (section 4.1).
- **With tasks as fibers** (the default on Linux x86-64 and AArch64): a reader
  that finds the initialisation running elsewhere *suspends* (its worker
  runs other fibers) instead of blocking its worker, and an initialisation
  is owned by the running fiber, not by the thread. See
  [tasks-sending-and-fibers.md](tasks-sending-and-fibers.md).

### 3.2 Cycles

- **Compile time.** An initializer that reads its own `let`, directly, through
  functions it calls, or through other lazy `let`s that read it, is an error
  naming the `let` ("no initialization cycle, but its initializer reads this
  `let` again ..."). A cycle among constant initializers is a dependency-cycle
  error.
- **Run time.** The runtime checks the same at the first read and ends the
  program with a panic that names the chain instead of hanging:
  - ``recursive initialisation: the initializer of `X` reads `X` ``
  - ``initialisation cycle across tasks: `A` -> `B` -> `A` ``

### 3.3 Hot reload and heap snapshots

- The compiler gives each cell a hash of the `let`'s type, its initializer
  and every function the initializer reaches.
- On a reload the value is kept while that hash is unchanged. When any of
  them changed, however deep, the cell is reset and the next read computes
  the value again with the new code. Readers that already hold the old value
  keep it.
- Heap snapshots do not save these values; they are computed again at the
  first read after a restore.

## 4. Static rules

A diagnostic for a lazy `let` has the form:

```
the module-level `let` `NAME` is lazily initialised (its initializer is not
a constant: <why>), which needs <requirement>
```

### 4.1 Type

The type must be shareable: scalars, `str`, `String`, frozen classes (every
field `let`, of shareable types), standard-library frozen containers, and
records, tuples, optionals and enums of those.

> `` ... which needs a shareable type, because every task reads the same
> value (scalars, `str`, `String`, frozen classes, and records, tuples,
> optionals and enums of those); `[i64]` is not (arrays and maps are not
> supported yet) ``

Arrays and maps are held through `std.collections.frozen`:
`freeze_array(xs)` and `freeze_map(m)` copy the data once into a
`FrozenArray[E]` or `FrozenMap[K, V]`, whose methods only read it
(`len`, `get`, `first`, `last`, `contains_key`, `get_or`, `iter`;
`to_array`, `keys`, `values`, `entries` return fresh copies). These classes
are declared `@frozen_container`, an attribute the compiler trusts and
honours only in the standard library. A frozen container is shareable when
its type arguments are: `FrozenArray[[i64]]` is not,
`FrozenArray[FrozenArray[i64]]` is.

### 4.2 What an initializer may do

An initializer may **compute**: allocate, panic (`panic`, `assert`,
`unwrap`, `expect`, `!`), loop, call functions, and read constants and other
lazy `let`s. It may not:

- block;
- call runtime services (files, network, processes, environment, clock);
- call `extern` code (except what the standard library's `panic`, `assert`
  and a new `Map`'s hash key use);
- call function values, `spawn`, perform effects, need a capability, or
  handle secrets.

Each is an error naming the call:

> `` ... which needs an initializer that only computes (it may allocate,
> panic and loop, and read other lazy `let`s), but it does this: <what>
> (<effects>) ``

So an initializer needs no capability in `enforce` mode, and starting a
program does the same thing every time. Load configuration in `main` and
pass it down.

### 4.3 Effects of a read

A read has the effects of the initializer plus **may block** (it can wait
for another task). So `@noblock` and `@realtime` code cannot read a lazy
`let`; the effect source is named "a read of a lazily initialised `let`,
which may wait for another task to initialise it". Read it into a local
outside that code first.

### 4.4 What the verifier knows

The verifier knows the type. When the initializer is exactly a call `f()`
of a function with no parameters and no `requires` (and the `let`'s type
as its result), every read carries `f`'s verified `ensures` and result
refinement, and nothing more: the read is not unfolded into `f`'s body.
About any other initializer it knows nothing.

### 4.5 Where errors are reported

What the checks of a function body find in an initializer (a precondition
the verifier cannot prove, a literal out of range, an effect, a
capability) is reported at the node of the initializer it was found in, as
the programmer wrote it, with the generated name replaced by the `let`'s:

```
error: precondition of `make` might not hold: `n > 0` (counterexample: the
initializer of `S` ...
 --> mod.code:5:17
5 | let S: String = make(0)
```

The `let` itself reports type errors.

## 5. Examples

From `lazily_initialised_lets_hold_computed_strings_records_and_numbers`
(`crates/codira/tests/lazy_globals.rs`):

```codira
struct Pair { a: i64, b: i64 }

func answer() -> i64 { 6 * 7 }
func greeting() -> String { "hello" + ", world" }
func pair() -> Pair { Pair { a: 3, b: 4 } }

let ANSWER: i64 = answer()
let GREETING: String = greeting()
let POINT: Pair = pair()
let TOTAL: i64 = ANSWER + POINT.a + POINT.b     // 49

public func main() {
    println(f"{ANSWER} {GREETING} {POINT.a} {POINT.b} {TOTAL}")
}
```

From `noblock_and_realtime_code_cannot_read_a_lazy_let`:

```codira
func compute() -> i64 { 1 + 2 }
let ANSWER: i64 = compute()

@noblock
func hot() -> i64 { ANSWER }     // error: a read of a lazily initialised `let` may block
```

## 6. Limitations

- Arrays and maps are not supported directly; use frozen containers.
- An initializer cannot do I/O or read the environment.
- The Cranelift JIT does not compile lazy `let`s.
- Heap snapshots do not save the values.
- Poisoning is implemented, but no panic today returns control to the
  runtime, so a panicking initializer ends the process.

## 7. Tested by

- `crates/codira/tests/lazy_globals.rs`:
  `lazily_initialised_lets_hold_computed_strings_records_and_numbers`,
  `many_tasks_reading_one_lazy_let_all_see_the_one_value`,
  `a_public_lazy_let_is_read_from_another_module`,
  `noblock_and_realtime_code_cannot_read_a_lazy_let`,
  `an_initializer_that_panics_ends_the_program_at_the_first_read`,
  `a_program_that_never_reads_a_lazy_let_never_runs_its_initializer`,
  `frozen_arrays_and_maps_are_lazily_initialised_and_shared_by_tasks`,
  `only_the_standard_librarys_containers_are_shareable`,
  `a_frozen_array_is_passed_to_tasks_without_a_copy`,
  `the_verifier_uses_the_initializers_verified_postconditions_and_nothing_more`,
  `freezing_copies_the_outer_array_and_nested_arrays_are_not_shareable`,
  `what_a_frozen_value_hands_out_is_a_fresh_copy_and_it_iterates`,
  `an_initializers_errors_are_reported_where_it_is_written`.
- `crates/codira/tests/task_values.rs`:
  `lazy_lets_read_by_sibling_tasks_are_computed_once` (threads, and fibers
  with one and four workers).
- `crates/codira_hir/src/lazy_derive.rs` unit tests (the generated
  functions, the refusals, cycles, the hash).
- `crates/codira_runtime/src/lazy.rs` unit tests:
  `one_reader_initialises_and_the_others_wait_for_the_value`,
  `a_cycle_is_an_error_not_a_hang`,
  `a_poisoned_cell_is_reported_on_every_read`,
  `a_relink_keeps_the_value_for_the_same_hash_and_resets_it_for_another`.
- `crates/codira_runtime/tests/lazy_globals.rs`:
  `the_value_is_kept_until_something_the_initializer_reaches_changes`,
  `a_restored_heap_computes_its_lazy_values_again`.
- `crates/codira/tests/module_constants.rs` (constants).
