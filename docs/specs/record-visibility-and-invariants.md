# Record visibility and struct invariants

**Status:** stable since 26.12 (on by default). Struct invariants are part
of the contract verifier, which runs in `codira check` and `codira build`.

**Implementation:** `crates/codira_hir/src/ty/infer.rs` and
`crates/codira_hir/src/diagnostics.rs` (`PrivateFieldsInLiteral`),
`crates/codira_hir/src/table_derive.rs` (table rows),
`crates/codira_hir/src/verify/exec/invariant.rs` (invariants and
unfolding), `crates/codira_hir/src/verify.rs` (`ObligationKind::StructInvariant`).
User guide: `agents/USING_CODIRA.md`, "Records (value) vs classes
(reference)" and "Contracts and verification" (struct invariants).

## 1. Record literal visibility

### 1.1 Rule

A field without `public` (or `internal`) is private to the module that
declares its struct. Another module can neither read nor write it. Since
26.12 it also cannot **build** the struct with a record literal:

> A record literal `S { f1: e1, ..., fn: en }` is allowed only where every
> field of `S` is visible.

A literal sets every field, so it needs every field visible. Outside the
struct's module, a struct with a private field is made only by calling a
function of that module that returns one. This is what lets a module keep a
promise about its structs' fields (section 2).

Before 26.12 a literal of another module's struct compiled even when its
fields were private, although reading or writing those fields was already
an error.

### 1.2 Diagnostic

```
only the struct's own module can build it with a literal: `secret` is
private to it; call a function of that module that returns one
```

The diagnostic lists every private field (`` `a`, `b` are private to it ``).

### 1.3 Table rows

A `table` declaration expands to a row struct. Its columns are as visible
as the table: the row struct of a `public table` has `public` fields, so
other modules can build and read its rows (`public table Users { key id:
i64, name: String, .. }` expands to `public struct Users { public id: i64,
public name: String, .. }`).

### 1.4 Example

From `a_literal_of_a_struct_with_private_fields_is_its_modules_alone`
(`crates/codira_hir/src/ty/tests.rs`):

```codira
// foo.code
public struct Foo { secret: i32, public open: i32 }
public struct Open { public a: i32 }
public func make_foo() -> Foo { Foo { secret: 0, open: 0 } }   // fine: own module

// mod.code
import foo.{Foo, Open, make_foo}
func forged() -> Foo { Foo { secret: 1, open: 1 } }   // error: `secret` is private
func fine() -> Open { Open { a: 1 } }                 // fine: every field public
func made() -> Foo { make_foo() }                     // fine
```

## 2. Struct invariants: `@invariant`

### 2.1 Syntax

An invariant is a method of the struct, in an `extend` block in the
struct's own module, marked `@invariant`, that takes `self` and no other
parameter. Its `requires` clauses are the invariant. Its body is ignored
(write `{}`).

```codira
public struct View { data: usize, n: usize }

extend View {
    @invariant
    func holds(self)
        requires writable(self.data, self.n)
    {}
}
```

### 2.2 When an invariant is honoured

The verifier honours `@invariant` only on a **value struct whose fields
are all private to its module** (no `public`, no `internal` field). On a
struct with any field visible outside its module, `@invariant` is ignored:
code elsewhere could write that field, so the module cannot keep a promise
about it. A struct has at most one invariant; if several methods carry the
attribute, the first found is used.

Because of section 1, only the struct's module (and its sub-modules, which
see private fields) can build or change a value. That is the soundness
argument: every place a value can be built or changed is checked.

### 2.3 What the verifier checks

The invariant is **proved**:

- at every record literal of the struct;
- after every write to one of its fields in a local (`w.n = k`);

in every function of the program, whether or not the function has a
contract. A failed proof is a verification error of obligation kind
`StructInvariant`, written in certificates as ``invariant of `View` ``.

A field write into such a struct **held in an object or an array** is not
read back by the verifier, so its invariant cannot be proved there: the
write is reported unproven, never passed.

### 2.4 What the verifier assumes

The invariant is **assumed** of every parameter, `self` and call result of
the struct's type, and of every value of the struct among their fields.

### 2.5 Region clauses

An invariant may contain region clauses (`readable(base, len)`,
`writable(base, len)`). A region clause is a promise about memory, not
about the value's fields: whoever built the value promised the region (in
the example in 2.6, `view`'s caller), and the verifier trusts the promise
for as long as the value exists. **It does not check that the memory stays
allocated:** freeing it while a value still points into it is not caught.

### 2.6 Example

From `agents/USING_CODIRA.md` and the tests listed in section 4:

```codira
extern "codira-intrinsic" {
    func writable(base: usize, len: usize) -> bool;
    func load_u8(addr: usize) -> u8;
}

public struct View { data: usize, n: usize }

extend View {
    @invariant
    func holds(self)
        requires writable(self.data, self.n)
    {}

    public func len(self) -> usize { self.n }

    public func get(self, i: usize) -> u8
        requires i < self.n
    {
        load_u8(self.data + i)                // proven from the invariant
    }
}

public func view(data: usize, n: usize) -> View
    requires writable(data, n)                // the builder's promise
{
    View { data: data, n: n }                 // proves the invariant
}
```

### 2.7 Calls in contracts and one-expression functions

- A **contract clause may call a function** whose whole body is one
  expression and which has no side effect and no `inout` parameter, so
  `requires i < self.len()` means the same as `requires i < self.n`. Any other
  call is rejected: clauses are erased before code generation.
- A **call in code** of a function whose whole body is one expression (a
  field read, an `if`/`else` expression, a record literal; not generic,
  not `extern`) has that expression's value in the verifier, unfolded up to
  four calls deep. So `if i < v.len() { v.get(i) }` proves `get`'s
  `requires i < self.n` when `len` is `{ self.n }`.

## 3. Limitations

- Invariants are honoured only when every field is private to the module.
- A field write into an invariant struct stored in an object or an array is
  always reported unproven.
- Region clauses in an invariant are trusted for the value's lifetime; use
  after free is not detected.
- A clause can call only one-expression helpers: not a function with
  statements, a generic one, or one deeper than four calls.

## 4. Tested by

- `crates/codira_hir/src/ty/tests.rs`:
  `a_literal_of_a_struct_with_private_fields_is_its_modules_alone`.
- `crates/codira_hir/src/table_derive.rs` unit tests (row fields as
  visible as the table).
- `crates/codira_hir/src/verify/tests.rs`:
  `an_invariant_is_assumed_of_self`, `a_literal_proves_the_invariant`,
  `a_field_write_proves_the_invariant`,
  `a_call_result_carries_the_invariant_and_unfolds`,
  `a_struct_with_a_public_field_has_no_invariant`,
  `a_field_write_into_an_invariant_struct_in_an_array_is_unproven`.
