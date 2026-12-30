<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: December 21, 2026

Functionality: Why an admitted `@rewrite` rule cannot yet change the code
the compiler generates, what would have to change, and why the narrow
route that is possible today would gain nothing measurable.
-->

# `@rewrite` and generated code

An admitted rule (`@rewrite(from: 3 * a + 2 * a, to: 5 * a)`, proven by
`codira_tv` when the package is built) is offered to the e-graph as a pattern
rule. The e-graph runs only inside the whole-function constant-folding fast
path (`crates/codira_codegen/src/eidos_fold.rs`): the body is lowered to MIR,
optimised, evaluated by the compile-time interpreter, and, if it reduces to
one constant, emitted as `ret <constant>`. The interpreter computes the same
value whichever equivalent form the e-graph extracted, so a rule cannot change
what is generated.

## What blocks the general route

Routing every body through the e-graph and emitting the extracted MIR
(`mir_codegen` already lowers MIR to LLVM) is unsound today for four
reasons, all in the MIR:

1. **MIR integers have no width.** `Attr::Int` is an `i64`; `mir_codegen`
   emits `i64` arithmetic and treats every integer as signed. An `i32`
   function lowered that way would compute in 64 bits and return it from a
   function typed `i32`. The source language has `i8` to `i64`, `u8` to
   `u64`, `f32` and `f64`, and `+ - *` wrap at the type's width.
   `Op::ty` is carried by the passes and used by the typed constant folding
   (`fold_typed_op`, `fold_cast`), but `mir_codegen` does not read it, and
   an e-graph rewrite does not preserve it: a rule proven for `i64` is
   applied to a node whose width the pattern does not constrain.
2. **MIR has no memory model.** `Const(Str)` and `Const(Unit)` as values,
   loops with no carried value, classes, arrays, `String`, bounds checks,
   panics and the GC safepoints (allocation, polls, frame records) have no
   MIR form that `mir_codegen` lowers. A body that uses any of them cannot
   be emitted from MIR, which is nearly every function in the standard
   library and in the AURORA kernels.
3. **No effects in the e-graph.** The e-graph treats every op as pure.
   Division and remainder panic, array indexing panics, calls allocate;
   equality saturation may reorder, duplicate or delete them. Each would
   need an effect token or to be kept out of the e-graph.
4. **Rules are proven over integers only.** The validator decides linear
   integer arithmetic; a rule with a product of parameters, a bitwise
   operator or a float is refused, so the rules that are admitted are ring
   identities and nothing else.

So the general route needs typed MIR (widths and signedness on every op,
read by `mir_codegen`), an effect model for the ops that can panic or
allocate, and a lowering for classes, arrays and strings. That is the
"real type system for `codira_mir`" the header of `eidos_fold.rs` names as
the prerequisite.

## The narrow route, and why it gains nothing today

A sound narrow route exists: apply an admitted rule on the HIR expression
tree where an integer `+`, `-` or `*` expression matches the left side, every
variable binds to a side-effect-free operand (a path, a literal or a field
of a path) that is the same expression at each occurrence, and all operand
types equal one integer type. A ring identity that holds for `i64` holds for
every width modulo 2^n, because reduction is a ring homomorphism, and Codira
wraps at the type's width, so the rewrite does not change behaviour.

It would not change the code, because LLVM already does it. Built with `-O 3`:

| Source | Generated |
|---|---|
| `3 * a + 2 * a` (`i64`) | `mul i64 %a, 5` |
| `(a + b) * (a + b) - a * a - 2 * a * b - b * b` (`i64`) | `ret i64 0` |
| `a * 8 + a * 8 - a * 16 + a` (`i32`) | `ret i32 %a` |

Every rule the validator admits today is one of these identities, which
LLVM's reassociation and instruction combining already apply. A rule only
changes generated code when LLVM does not know the identity, and those are
exactly the rules the validator cannot prove yet: ones over division or
remainder by constants, bitwise operators, floats (where reassociation is not
a ring identity and a rule would be an explicit licence), and calls to a
library's own functions (`@rewrite(from: f(g(a)), to: h(a))`). The work that
makes `@rewrite` change code is therefore in the validator (bit-vector and
float theories, user calls as uninterpreted functions), and then in typed
MIR; the HIR-level matcher is the cheap last step, and it should be written
when there is a rule it helps.
