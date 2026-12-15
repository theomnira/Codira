# Receivers and in-place parameters

**Status:** stable since 26.12 (on by default; no flag). Codira as a whole
is not yet suitable for production use; see the release notes.

**Implementation:** `crates/codira_syntax/src/parsing/grammar/params.rs`
(syntax), `crates/codira_hir/src/ty/infer/inout.rs` (call-site rules),
`crates/codira_hir/src/expr/validator/inout.rs` (declaration rules),
`crates/codira_hir/src/expr/validator/lost_writes.rs` (lost receiver
writes), `crates/codira_hir/src/unsupported_syntax.rs` (refused forms),
`crates/codira_codegen/src/ir/ty.rs` and `src/code_gen/symbols/mod.rs`
(exported signatures). User guide: `agents/USING_CODIRA.md`, "In-place
parameters".

## 1. Syntax

```
param       ::= convention? NAME ':' Type ('=' Expr)?
convention  ::= 'inout' | 'mut' | 'read' | 'out' | 'consuming' | 'borrowing'
receiver    ::= 'self' | 'inout self'
```

- `inout x: T` and `mut x: T` are the same thing: an **in-place
  parameter**.
- The convention words are contextual. A convention word followed by `:`,
  `,`, `)` or `=` is the parameter's *name*, so `func f(inout: i64, read:
  bool, out: i64)` declares three ordinary parameters named `inout`, `read`
  and `out`.
- A call passes an in-place argument with no marker: `bump(n)`, not
  `bump(&n)`.

## 2. Semantics

An in-place parameter *is* the caller's variable for the duration of the
call. The callee reads and assigns it; when the call returns, the caller's
variable holds the last value the callee assigned.

Because of the aliasing rule (section 3), a call with in-place arguments is
exactly equivalent to copying each such argument in, running the callee,
and copying the final value back out. Every analysis treats it that way:

- **Verifier.** After the call, nothing is known about a variable passed
  in place; everything known about the caller's other variables is kept.
- **Information flow.** A `secret` in-place parameter carries its taint
  back to the caller's variable. A non-`secret` in-place parameter may not
  be left holding anything that depends on a secret, directly or through a
  branch ("the in-place parameter `out` is not `secret`").
- **Escape analysis.** What a callee writes into an in-place parameter
  escapes.

All other arguments are passed by copy. A class instance is a reference,
so the callee and the caller share its fields whatever the convention.
`consuming`, `borrowing` and `read` are accepted and mean a copy (there is
no move checking), and `&T` is accepted as `T`.

### 2.1 `inout self`

A method of a **value struct** may take its receiver in place: `func
bump(inout self)`. `c.bump()` then changes the caller's `var c`. The
receiver is an argument passed in place like any other, under the same
rules, and is listed first among the call's operands.

A plain `self` receiver of a method on a value type is a copy of the
caller's value.

## 3. Static rules

### 3.1 The aliasing rule (checked at every call site)

An argument passed in place, and an `inout self` receiver, must be:

1. **A place of the caller's own storage:** a local variable, or a field
   of a value struct or tuple held in one. Not a value, a class field or an
   array element.
   > `argument 1 of `bump` is passed in place, so it must be a local
   > variable or a field of a value struct held in one (not a value, a
   > class field or an array element)`
   (for a receiver: `the receiver of `add` is passed in place, ...`)
2. **Mutable:** a `var` or a parameter, with no `let` field on the way.
   > `` `n` is passed in place to `bump`, which may change it, but it is
   > bound with `let`; declare it with `var n` ``
3. **Not a closure's captured copy.**
4. **Of exactly the parameter's type:** no `str`-to-`String`, `T`-to-`T?`
   or trait-object conversion.
   > `argument 1 of `grow` is passed in place, so its type must be exactly
   > the parameter's: the call would convert it (to a `String`, an optional
   > or a trait object), and a converted copy is not the variable`
5. **Exclusive within the call:** no other argument, and not the receiver,
   mentions its variable. `swap(a, a)` and `d.add(d.n)` are rejected.
   > `` `n` is passed in place to `add`, so no other operand of the call
   > may use it: the callee must be the only code that can reach `n` while
   > it runs ``

The rule is checked in the caller's module, so it holds for calls across
modules too.

There are no module-level variables (a module-level `var` is refused) and
closures capture by value, so rules 1 to 5 leave the callee as the only
code that can reach the variable while it runs.

### 3.2 Declaration rules

A function with an in-place parameter (or an `inout self` receiver):

- may be `public` and called from other modules;
- may not be `extern` or `@asm`:
  > `` `fill` takes a parameter in place, so it cannot be `extern` or
  > `@asm`: foreign code and inline assembly take values, not places ``
- may not be a trait method (declared in a trait or in an `extend T:
  Trait` block):
  > `` `bump` takes a parameter in place, so it cannot be a trait method
  > yet: a call through a trait or a trait object cannot pass a place ``
- may not be used as a function value:
  > `` `bump` takes a parameter in place, so it cannot be used as a
  > function value: a function type cannot say which parameters are in
  > place ``
- may not be `spawn`ed:
  > `` `bump` takes a parameter in place, so it cannot be `spawn`ed: the
  > spawning code keeps running and could use the variable while the task
  > changes it ``

`inout self` is allowed only on a method of a value struct:

> `` `clear` takes its receiver in place (`inout self`), which only a
> method of a value struct can: a class's instance is already shared with
> the caller, so plain `self` changes it ``

### 3.3 Refused forms

| form | diagnostic (start) |
|---|---|
| `out x: T` | `` `out` parameters are not supported yet: declare the parameter `inout` ... `` |
| `x: mut T`, `x: &mut T` | `mutable references (`mut T`, `&mut T`) are not supported: ...` |
| `mut self`, `var self` | `` `mut self` is not supported: `mut` means in place, and this receiver would be a copy whose changes the caller never sees; declare `inout self` ... or take `self` and write `var s = self` in the body ... `` |

`mut self` and `var self` were accepted before 26.12 as a mutable copy of
the receiver. They are errors now because `mut` on any other parameter
means in place.

### 3.4 Lost writes to a value receiver

A method whose receiver is a copy (plain `self` on a value struct, tuple,
number or enum) is rejected when it assigns to the receiver and nothing
observes the assignment. Definitions:

- An assignment is **to the receiver** when its target is `self`, or a
  field of `self` reached through value structs and tuples only. A write
  into a class field or an array element is a write to shared storage and
  is not considered.
- A read of `self` that only computes a new value for the receiver
  (`self.n = self.n + 1`: through fields and operators, with no call on the
  way, into the right-hand side of an assignment to the receiver) is not an
  observation.
- Every other read (returning `self`, passing it or a field to a function,
  binding it, a condition) is an observation if it comes after the first
  assignment in the source, or sits in a loop that also assigns.

If the method assigns to the receiver and no read observes it, every one
of its assignments to the receiver is reported:

> `this assignment is lost: the receiver of `reset` is a copy of the
> caller's `S`, and nothing reads the copy afterwards; declare the receiver
> `inout self` to change the caller's variable, or return the changed value
> (`-> S`, ending with `self`)`

The check is skipped for `inout self` and for class receivers. It found
real defects in the standard library: `Range`, `RangeInclusive` and
`SteppedRange`'s `next`/`next_back` advanced a copy, and `OwnedPointer`'s
`destroy`, `move`, `leak`, `into_inner` and `swap_with` (and the
`ArcPointer` methods of the time) cleared a copy of the handle. The range
iterators and `OwnedPointer` take `inout self` now
(`std/builtin/range.code`, `std/memory/owned_pointer.code`).

## 4. Runtime behaviour and ABI

- Code generation passes the address of the caller's storage.
- The exported signature, and the dispatch-table slot a hot reload checks,
  give an in-place parameter as a mutable pointer to its type. A method's
  exported prototype lists its receiver as the first argument type, as a
  mutable pointer when it is `inout self` (for `Counter.bump(inout self)`:
  `["*mut foo::Counter"]`; for `bump(self)`: `["foo::Counter"]`).
- So adding or removing `inout` on a parameter or on `self` changes the
  function's signature. The runtime links a dispatch-table slot only to a
  function with the same prototype; a reload never calls a function with
  the old convention.
- `codira run --jit` (Cranelift) does not compile in-place parameters. It
  names the construct ("an in-place parameter") and the program runs on
  LLVM.

## 5. Examples

From `in_place_parameters_change_the_callers_variable`
(`crates/codira/tests/language_fixes.rs`):

```codira
struct Point { x: i64, y: i64 }
struct Line { from: Point, to: Point }

func bump(inout n: i64) { n += 1 }
func shift(mut p: Point, by: i64) { p.x += by; p.y = p.y * 2 }
func swap(inout a: i64, inout b: i64) { let t = a; a = b; b = t }

public func main() {
    var n: i64 = 1
    bump(n)                 // n == 2
    var line = Line { from: Point { x: 1, y: 2 }, to: Point { x: 10, y: 20 } }
    shift(line.to, 5)       // a field of a value struct held in a `var`
    var a: i64 = 3
    var b: i64 = 4
    swap(a, b)              // a == 4, b == 3
}
```

From `in_place_receivers`:

```codira
struct Span { lo: i64, hi: i64 }
extend Span {
    func next(inout self) -> i64? {
        if self.lo >= self.hi { return nil }
        let v = self.lo
        self.lo += 1
        v
    }
}
```

## 6. Limitations

- In-place parameters cannot be trait methods, `extern`, `@asm`, function
  values or `spawn`ed (section 3.2).
- `out` parameters and mutable reference types are not supported.
- `inout self` is not available on classes (not needed) or trait methods.
- The Cranelift JIT does not compile in-place parameters.
- The lost-write check reasons about source order and loops; it does not
  follow values through calls.

## 7. Tested by

- `crates/codira/tests/language_fixes.rs`:
  `in_place_parameters_change_the_callers_variable`,
  `in_place_arguments_must_be_exclusive_mutable_places`,
  `in_place_parameters_cross_modules`, `in_place_receivers`,
  `in_place_parameters_in_the_analyses`,
  `lost_writes_to_a_receiver_are_errors`,
  `convention_words_can_name_parameters`,
  `mutable_reference_types_and_out_parameters_are_rejected`,
  `the_std_hasher_takes_the_hasher_in_place`.
- `crates/codira_runtime/tests/hot_reloading.rs`:
  `in_place_parameters_across_a_reloaded_module`,
  `in_place_receiver_is_part_of_the_signature`.
- `crates/codira_hir/src/unsupported_syntax.rs` unit tests (`var self`,
  `mut self`, `out`).
- `crates/codira_syntax/src/tests/parser.rs` (convention words as names,
  `inout self`).
