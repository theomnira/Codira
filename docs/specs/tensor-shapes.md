# Tensor shapes and `@shape_op`

**Status:** stable since 26.12 as a front-end check (on for every function
that writes a shape). The `std.ai` runtime services it describes belong to
the native tensor engine, which is **experimental**. Strict mode is opt-in
(`[shapes] strict = true`).

**Implementation:** `crates/codira_hir/src/verify/shapes.rs`; the
declarations in `std/ai/runtime.code`; the runtime operations in
`crates/codira_runtime/src/native_ai.rs` over `crates/codira_ai`. User
guide: `agents/USING_CODIRA.md`, "Tensor shapes: `T shape(..)`".

## 1. Syntax

```
ShapedType ::= Type 'shape' '(' Dims? ')'
Dims       ::= ('..' NAME ',')? Dim (',' Dim)*
Dim        ::= INTEGER | NAME | Dim '+' Dim | Dim '*' Dim | '(' Dim ')'
ShapeOp    ::= '@shape_op' '(' OpName ')'
OpName     ::= 'matmul' | 'broadcast' | 'same' | 'softmax' | 'reshape'
             | 'transpose' | 'reduce' | 'reduce_keep' | 'concat' | 'slice'
```

`T shape(..)` is a `T` (an `i64` tensor handle, a `[f32]`, a struct view)
with the given dimensions. It erases to `T`: shapes cost nothing at run
time. `shape()` is a scalar (rank 0).

## 2. Dimensions

- A dimension is an integer literal, a name, or a sum or product of those.
  Anything else is an error: ``... is not a dimension: a dimension is an
  integer, a name, or a sum or product of those``.
- Dimensions are compared as canonical polynomials: `shape(N + N)` equals
  `shape(2 * N)`, `shape(K * M)` equals `shape(M * K)`; `shape(N, K)` is not
  `shape(K, N)`.
- A leading `..S` stands for any number of leading dimensions.
- **Dimension variables.** In a signature, a name that is not a parameter is
  a variable. Each call binds it from the arguments' shapes and requires
  every other use to agree; the result's shape is the declared one with the
  variables replaced. Inside the function its own variables are *rigid*:
  equal to themselves and to nothing else.
- **Parameter dimensions.** A name that *is* a parameter (`func zeros(rows:
  usize, cols: usize) -> i64 shape(rows, cols)`) is that argument's value,
  which must be an integer literal at the call to be checked.

## 3. Known, unknown and strict

- A dimension is **known** when it is a constant or a declared variable.
- A value whose shape the checker cannot establish is **unknown**: read from
  a field or an array, returned by an unshaped function, an unrecognised
  expression, a non-literal dimension or axis, or a rank hidden behind
  `..S`.
- A **mismatch** is reported only between two known dimensions. Unknown
  never turns into a mismatch.
- **Default mode** does not report unknown shapes; the runtime still checks
  every operation.
- **Strict mode** (`[shapes] strict = true` in `codira.toml`) makes each
  place where a required shape is unknown an error:
  > `unknown shape: argument `a` of `matmul` must have shape `(N, K)`, but
  > the shape of this value is not known here`
  A misspelt key in `[shapes]` is an error.

**What is checked.** Every function that writes a shape itself, on a
parameter, its result or a `let`. Calling a shaped or `@shape_op` function
does not opt a caller in, so a library can add shapes without breaking
programs that never mention them. A shape is *required* where a shaped
parameter, `let` or result takes a value.

## 4. Operations: `@shape_op`

`@shape_op(name)` on a function gives it a shape rule the signature cannot
express. The literal arguments it names (axes, ranges, dimensions) must be
integer literals to be checked; otherwise the result is unknown. An unknown
operation name is an error listing the operations; a rule that does not fit
the function's parameters is ``@shape_op` of `f` does not fit its N
parameters``.

| op | arguments | result shape | errors |
|---|---|---|---|
| `same` | `(t, ..)` | `t`'s shape | -- |
| `broadcast` | `(a, b)` | dimensions aligned from the right; each pair equal or one of them `1`; the result takes the other | ``` `2` and `4` are not equal and neither is `1`, so they cannot be broadcast ``` |
| `matmul` | `(a: (..A, M, K), b: (..B, K, N))` | `(..batch, M, N)`, batch dimensions broadcasting | ``the inner dimensions are `3` and `4`, which must be equal``; ``` `matmul` needs matrices ``` |
| `softmax` | `(t, axis)` | `t`'s shape; a literal `axis` must be within the rank | ``softmax axis 2 is out of range for shape `(2, 3)` of rank 2`` |
| `reshape` | `(t, d0, d1, ..)` | `(d0, d1, ..)`; the product must equal `t`'s element count | ``from `(2, 3)` (6 elements) to `(4, 2)` (8 elements)`` |
| `transpose` | `(t, a, b)` | `t`'s shape with the dimensions at literal axes `a` and `b` swapped; both within the rank | axis out of range |
| `reduce` | `(t, axis)` | `t`'s shape without the dimension at `axis` | ``` `rsum` axis 2 is out of range for shape `(2, 3)` of rank 2 ``` |
| `reduce_keep` | `(t, axis)` | `t`'s shape with the dimension at `axis` set to `1` | as `reduce` |
| `concat` | `(a, b, axis)` | the other dimensions must be equal; the extent along `axis` is the sum (`N + M`) | ``dimension 1 is `3` and `4`, which must be equal``; ``the ranks differ``; axis out of range |
| `slice` | `(t, axis, start, end)` | `t`'s shape with extent `end - start` at `axis` | ``range 3..2 is not a range (start must not exceed end)``; ``range 3..6 does not fit dimension 0 of `(5, 3)` (extent 5)``; a symbolic dimension is unknown (strict: ``... which is not a constant``) |

### 4.1 Declarations in `std.ai`

`std/ai/runtime.code` declares the runtime's tensor services with these
rules:

| rule | functions |
|---|---|
| `matmul` | `ai_matmul` |
| `broadcast` | `ai_add`, `ai_sub`, `ai_mul`, `ai_div` |
| `same` | `ai_neg`, `ai_exp`, `ai_relu` |
| `softmax` | `ai_softmax` |
| `transpose` | `ai_transpose` |
| `reshape` | `ai_reshape2`, `ai_reshape3` |
| `reduce` | `ai_sum`, `ai_mean`, `ai_max`, `ai_min` |
| `reduce_keep` | `ai_sum_keep`, `ai_mean_keep`, `ai_max_keep`, `ai_min_keep` |
| `concat` | `ai_concat` |
| `slice` | `ai_slice` |

The constructors (`ai_tensor_1d`, `ai_tensor_2d`) and the Linear layer
(`ai_linear_new(i, o, seed)` is `shape(i, o)`; `ai_linear_forward` takes
`x: shape(..S, N, i)` and gives `shape(..S, N, o)`) carry their shapes in
their signatures, marked `@shape_trusted`.

## 5. Trust

- An `@shape_op` rule and an `extern`'s shapes are declarations of what a
  service does, trusted as `@noalloc` is on an `extern`. The runtime's
  behaviour is cross-checked against the static rules by tests (section 8).
- `@shape_trusted` on a function with a body believes its signature and
  skips its body: for constructors, whose shape is true by construction.
- Shapes describe valid handles. A negative result of a service is an error
  code (`AI_ERR_SHAPE` -4, `AI_ERR_BROADCAST` -5, `AI_ERR_MATMUL_INNER` -6,
  `AI_ERR_OUT_OF_RANGE` -7, ...), not a tensor.
- A host calling in through `Runtime::invoke` is trusted to pass tensors of
  the declared shapes.

## 6. Examples

From `crates/codira/tests/shapes.rs` (`GOOD`, `BAD`):

```codira
@shape_op(matmul)
func matmul(a: i64, b: i64) -> i64 { codira_ai_matmul(a, b) }
@shape_op(broadcast)
func add(a: i64, b: i64) -> i64 { codira_ai_add(a, b) }
@shape_op(same)
func relu(t: i64) -> i64 { codira_ai_relu(t) }

func layer(x: i64 shape(B, 3), w: i64 shape(3, 4), bias: i64 shape(4)) -> i64 shape(B, 4) {
    relu(add(matmul(x, w), bias))
}

func inner(a: i64 shape(2, 3), b: i64 shape(4, 5)) -> i64 { matmul(a, b) }
// error: the inner dimensions are `3` and `4`, which must be equal
func sym(a: i64 shape(N, K)) -> i64 shape(K, N) { a }
// error: shape `(N, K)` does not fit `(K, N)`
```

From the unit tests in `crates/codira_hir/src/verify/shapes.rs`:

```codira
func rows(a: i64 shape(2, 3), b: i64 shape(4, 3)) -> i64 shape(6, 3) { concat(a, b, 0) }
func symbolic(a: i64 shape(N, K), b: i64 shape(M, K)) -> i64 shape(N + M, K) { concat(a, b, 0) }
func keep(a: i64 shape(5, 2, 3)) -> i64 shape(5, 1, 3) { rsum_keep(a, 1) }
func head(a: i64 shape(5, 3)) -> i64 shape(2, 3) { slice(a, 0, 0, 2) }
```

## 7. Limitations

- No shapes inferred from literals (`[[1, 2], [3, 4]]` has none).
- Dimensions must be polynomials: no `N / 2`, no `max(N, M)`.
- No conditions on dimensions (`requires N > 0`), and no run-time check at
  the host boundary.
- Index contracts on tensor accessors are not written: they would need
  calls in contract clauses, which the front end rejects.
- `ai_linear_mse_sgd_step` takes `y` of exactly the forward result's shape,
  although the runtime also accepts a `y` that broadcasts (the signature is
  stricter on purpose).

## 8. Tested by

- `crates/codira/tests/shapes.rs`:
  `consistent_shapes_build_and_the_runtime_gives_the_promised_values`,
  `check_reports_shape_errors_naming_the_dimensions`,
  `the_runtime_agrees_with_the_static_rules_for_every_shaped_std_ai_call`
  (every shaped `std.ai` call the compiler accepts runs without a shape
  error, and every one it rejects fails at run time with the matching code),
  `an_unknown_shape_is_reported_only_under_strict`.
- `crates/codira_hir/src/verify/shapes.rs` unit tests:
  `dimension_variables_unify_across_a_call`,
  `a_mismatch_names_the_dimensions`,
  `matmul_broadcast_and_reshape_follow_their_rules`,
  `transpose_swaps_known_dimensions`, `slice_keeps_a_literal_range`,
  `concat_adds_the_extents_along_the_axis`,
  `reductions_drop_or_keep_the_axis`,
  `shape_errors_are_reported_where_they_are`,
  `an_unknown_dimension_never_becomes_a_mismatch`,
  `dimensions_are_compared_as_polynomials`,
  `dimensions_that_are_parameters_are_literal_arguments`,
  `a_misused_declaration_is_reported_at_the_function`.
