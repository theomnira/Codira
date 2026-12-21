# Raw-memory intrinsics: `__intrinsic_load`, `__intrinsic_store`, `__intrinsic_zeroed`

**Status:** stable since 26.12 on the LLVM back end. These are low-level,
unchecked operations: nothing checks the address (see "Memory regions and
raw loads" in `agents/USING_CODIRA.md` for what the verifier can prove
about addresses).

**Implementation:** `crates/codira_hir/src/expr/validator/raw_memory.rs`
(the plain-data rule), `crates/codira_codegen/src/ir/body.rs`
(`gen_raw_memory_intrinsic`). Users in the standard library:
`std/memory/pointer.code`, `std/memory/unsafe_pointer.code`,
`std/memory/arc_pointer.code`.

## 1. Declarations

The intrinsics are declared in an `extern "codira-intrinsic"` block:

```codira
extern "codira-intrinsic" {
    func __intrinsic_load[T](addr: usize) -> T;
    func __intrinsic_store[T](addr: usize, value: T);
    func __intrinsic_zeroed[T]() -> T;
}
```

The `__intrinsic_` prefix is optional, as for every intrinsic (`load`,
`store`, `zeroed`). `T` is inferred from the call's expected type (for a
load and `zeroed`) or from the stored value.

## 2. Plain data

**Definition.** A type is *plain data* when it holds no reference the
garbage collector must see:

- integers, floats and `bool`;
- records (value structs), tuples, optionals and enums whose fields,
  elements and payloads are plain data.

Not plain data: `str` (an address and a length that may point into a
collected string), `String`, arrays, classes, channels, function values,
trait objects, and anything containing one of them.

**Why.** Raw memory (what `std.memory`'s pointers address, allocated by the
system allocator) is not scanned by the collector. A reference stored there
is invisible to it: the object it names can be freed or moved, and the
reference read back later dangles.

## 3. Semantics

- `__intrinsic_load[T](addr)` loads a whole `T` (its full layout: a record,
  an optional or an enum with payloads as much as a scalar) from `addr`, at
  `T`'s ABI alignment.
- `__intrinsic_store[T](addr, value)` stores a whole `T` at `addr`, at
  `T`'s ABI alignment.
- `__intrinsic_zeroed[T]()` is `T`'s all-zero value. It performs no memory
  access. For plain data that is a valid value: integers and floats are
  zero, `bool` is `false`, an optional is absent (its presence flag is
  `false`), and an enum is its **first declared variant** (the tag is the
  declaration index) with a zero payload.

**Alignment.** The load or store is emitted with `T`'s ABI alignment as
given by the target's LLVM data layout. An address that is not aligned for
`T`, or that does not point to memory of at least `T`'s size the program
owns, is undefined behaviour; the intrinsics do not check it.

## 4. Static rules

The check runs for each non-generic function over **every instance it
reaches** (the same walk that finds the instances to generate), so a `T`
reached only through generic callers is checked too. A refusal is reported
at the non-generic function that reaches it.

Diagnostic:

```
`__intrinsic_store` at `Named` would put a value the collector cannot see
in raw memory: `Named`'s field `name`: `String` holds a reference to
garbage-collected bytes. Raw memory holds only plain data (integers,
floats, `bool`, and records, tuples, optionals and enums of those)
```

When the call is reached through generic functions, the message names
where: ``... at `String`, in `cell_get` at the types this function calls it
with ...``. The reason names the part that is not plain data:

| part | reason text |
|---|---|
| a field | `` `S`'s field `f`: ... `` |
| an enum payload | `` `E`'s variant `V`: ... `` |
| a tuple element | `` element 1 of `(A, B)`: ... `` |
| `str` | `` `str` is an address and a length that may point into a garbage-collected string `` |
| `String` | `` `String` holds a reference to garbage-collected bytes `` |
| an array | `` `[i64]` is an array, a reference to a garbage-collected object `` |
| a class | `` `Box` is a class, a reference to a garbage-collected object `` |
| anything else | `` `T` holds a reference or a handle the collector must see `` |

`__intrinsic_zeroed` is also refused at a type with no value at all:

- `` `Never` has no value ``
- `` `Empty` has no variants, so no value, zero or otherwise ``

## 5. Examples

From `records_optionals_and_enums_go_through_raw_memory_intact`
(`crates/codira/tests/raw_memory.rs`):

```codira
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func __intrinsic_load[T](addr: usize) -> T;
    func __intrinsic_store[T](addr: usize, value: T);
    func __intrinsic_zeroed[T]() -> T;
}

struct Mixed { a: u8, b: u64, c: u16 }
enum Shape { Dot, Circle(f64), Rect(i32, i32) }

public func main() {
    let buffer = stack_alloc(256, 16)
    __intrinsic_store(buffer, Mixed { a: 7, b: 0x0102030405060708, c: 513 })
    let m: Mixed = __intrinsic_load(buffer)

    // A tuple aligned to 4, at an offset no u64 could use.
    __intrinsic_store(buffer + 52, (3u8, 70000u32))
    let t: (u8, u32) = __intrinsic_load(buffer + 52)

    __intrinsic_store(buffer + 128, Shape.Circle(1.5))
    let c: Shape = __intrinsic_load(buffer + 128)

    let s: Shape = __intrinsic_zeroed()   // Shape.Dot, the first variant
    let o: i64? = __intrinsic_zeroed()    // nil
}
```

Refused, from `values_the_collector_must_see_are_refused`:

```codira
struct Cell[T] { addr: usize }
func cell_get[T](c: Cell[T]) -> T { __intrinsic_load(c.addr) }
func first[T](cells: [Cell[T]]) -> T { cell_get(cells[0]) }

public func main() {
    let c: Cell[String] = Cell { addr: stack_alloc(32, 8) }
    let s = first([c])     // error: `__intrinsic_load` at `String`, in `cell_get` ...
}
```

## 6. The standard library's pointers

`std.memory.pointer` (`Pointer[T]`), `std.memory.unsafe_pointer`
(`UnsafePointer[T]`) and `std.memory.arc_pointer` (`ArcPointer[T]`) are
written over these intrinsics and the runtime's aligned allocator. They
take the size and alignment of `T` from a zero value of `T`. So the
compiler refuses any of them at a `T` that is not plain data, also through
a generic wrapper (`a_pointer_to_a_string_is_refused_through_a_generic_wrapper`).
How they cross between tasks is in
[tasks-sending-and-fibers.md](tasks-sending-and-fibers.md).

## 7. Limitations

- No address, bounds, alignment or lifetime checking.
- Only plain data; there is no way to keep a collected reference in raw
  memory.
- `__intrinsic_zeroed` gives an enum's first declared variant, which may not
  be a meaningful default.

## 8. Tested by

- `crates/codira/tests/raw_memory.rs`:
  `records_optionals_and_enums_go_through_raw_memory_intact`,
  `values_the_collector_must_see_are_refused` (directly, through two
  generic callers, and for an array, a class and an optional class),
  `a_type_with_no_value_has_no_zero`.
- `crates/codira/tests/task_values.rs`:
  `a_pointer_to_a_string_is_refused_through_a_generic_wrapper`.
