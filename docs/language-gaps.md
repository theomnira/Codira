# What the twenty programs showed

The programs are in [examples/programs](../examples/programs/README.md). All
twenty build and run. Each gap below was reproduced with a small program on
the Linux build of December 31, 2026. Gaps 1 and 2 have since been closed; the
other proposals are proposals.

## Gaps, worst first

| # | Gap | Seen in | Kind |
|---|---|---|---|
| 1 | **Closed** by `channels(count, capacity)`. The number of channels was fixed in the source. A single channel still cannot be stored in an array or a struct | `pub_sub` | language |
| 2 | **Closed** by `after(millis)` in `select`. A receive could not time out | `fan_out` | language |
| 3 | No operators on your own types: `+` on a `struct` is "cannot apply binary operator", so money or decimals cannot read as arithmetic | `bank_contracts`, `order_matching` | language |
| 4 | Integer overflow wraps without a word | every money program | setting |
| 5 | Units are not checked through struct fields or array elements, and there are no conversions | `units_motion` | checker |
| 6 | No default for an empty optional: `a ?? 2` is not it, so it takes an `if let` | `lru_cache` | syntax |
| 7 | A `String` is not accepted where a `str` is wanted | `config_loader` | conversion |
| 8 | A hole in `f"..."` takes a name or a field, not an expression | `request_router` | syntax |
| 9 | An `if` without `else` must end in `;` or `()` when its last call returns a value | `order_matching`, `lru_cache` | rule |
| 10 | One wrong word (`const`, or `handle` as a name) gives a run of generic errors that never say it is reserved | several | diagnostics |

By design, and stated clearly by the compiler or the guide: no module-level
`var`, and tasks share nothing mutable. A panic cannot be caught from Codira.
`spawn` takes a function of the same module.

## Proposals

### 1 and 2: built

`channels(count, capacity)` and the `after(millis)` arm are described under
"Structured concurrency" in [the guide](../agents/USING_CODIRA.md). Still
missing: a channel in a struct, `len()` of an array of channels in a contract
clause, and an overall deadline across several `select`s without computing
what is left before each.

### 3. Operators from traits, for value types

- Program: adding two amounts of money in different scales.
- Why not a library: operators are not resolved through traits.
- Shape: `Add`, `Sub`, `Mul`, `Neg` and `Ord` implemented by a `struct`;
  `a + b` calls the method. No new operators, and no operators on classes, so
  an operator never mutates.
- Combines with: contracts would need the method to be one a clause can read;
  units stay on plain numbers.
- Cost: compile time only; the call inlines.

### 4. Checked arithmetic as a setting

- Program: any ledger.
- Why not a library: it changes what `+` does.
- Shape: a package setting, `overflow = "panic"`, with `wrapping_add` and
  friends for code that means to wrap. The default stays as it is, so no
  program changes under its author.
- Combines with: the prover already models wrapping; under this setting it
  would instead prove that no overflow happens, or report the input that does.
  A contained call turns the panic into an error.
- Cost: a branch per operation that cannot be proven safe.

### 5 to 10

Smaller, and each needs a decision before a proposal: a default operator
cannot be `??`, which already means a synthesis hole; `String` to `str` should
follow how long the borrowed text stays valid; the diagnostics need no language
change and should be done first.
