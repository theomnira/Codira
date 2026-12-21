# Update certificates and the prover revision

**Status:** early, on `main`. `codira update prove|check` is available in
the `codira` tool. The runtime gate is **opt-in**
(`UpdatePolicy::RequireCertificate`) and needs the `update-certificates`
feature of `codira_runtime` (which links Z3; on in the `codira` tool).

**Implementation:** `crates/codira_update/src/cert.rs` (the format and
`PROVER_REVISION`), `crates/codira_update/src/check.rs` (the checker),
`crates/codira_hir/src/update.rs` and `crates/codira_hir/src/update/relational.rs`
(the provers), `crates/codira/src/ops/update.rs` (the CLI),
`crates/codira_runtime/src/update_gate.rs` and `src/lib.rs` (the gate),
`crates/codira_runtime_capi/src/runtime.rs` (C API). User guide:
`agents/USING_CODIRA.md`, "Proof-gated live updates".

## 1. Format

A certificate is a JSON document with `format` equal to
`codira-update-certificate/1`. Its fields:

| field | meaning |
|---|---|
| `format` | always `codira-update-certificate/1` |
| `header` | the two libraries, the intent and the solver (section 1.1) |
| `intent` | the intent file (`update.toml`), verbatim |
| `level` | the highest relational-verifier level an equivalence needed |
| `functions` | one entry per function of either version: name, declared relation, old and new version records, effect attributes, `external`, `uncontracted` |
| `facts`, `affected` | the old program's call graph and type uses, and the affected set computed from them |
| `changed_types`, `layouts`, `migrations` | types whose layout differs, both field lists, and the migration records |
| `obligations` | the proof obligations, as queries the checker re-decides |
| `rejections` | why the update cannot be admitted; empty for an admissible certificate |
| `notes` | what the certificate does not cover and a reader should know |
| `body_sha256` | SHA-256 over the rest of the certificate (an integrity check, not a signature) |

### 1.1 Header

| field | meaning |
|---|---|
| `compiler` | the compiler (and so verification-condition generator) that wrote it |
| `solver` | the Z3 that decided the obligations at proof time |
| `rlimit` | the `rlimit` budget each query was decided under |
| `old`, `new` | the two libraries: file name, size, SHA-256, target triple |
| `intent_sha256` | SHA-256 of the embedded intent |
| `prover_revision` | the revision of the prover's premises the certificate was written at (section 2); **omitted when 0** |

## 2. Prover revision

`codira_update::PROVER_REVISION` is an integer that increases whenever what
the update prover assumes gets stronger or more sound, or what it proves
changes meaning. It was **1** in 26.12 and is **2** now. The format does not change with it: a query means what it says at
every revision.

| revision | meaning |
|---|---|
| 0 | certificates written before the field existed (the field is absent) |
| 1 | the premises of section 4 |
| 2 | revision 1, and trap-equivalence and the wider fragment of section 4.6 |

A certificate written before the field existed reads as revision 0. Because
the field is not written at 0, such a certificate keeps its body hash.

### 2.1 The minimum-revision gate

A checker or host can require a minimum revision (default **0**, which
admits every certificate):

| where | how |
|---|---|
| checker | `CheckOptions { min_prover_revision, .. }` |
| Rust host | `RuntimeBuilder::update_min_prover_revision(n)`, `Runtime::set_update_min_prover_revision(n)` |
| C host | `codira_runtime_set_update_min_prover_revision(runtime, revision)` |

Rules, applied by `codira_update::check` before the hash and the
obligations:

1. If `prover_revision < min_prover_revision`, the check **fails**:
   > `the certificate was written at prover revision 0, below the required
   > 1: re-prove the update`
   A runtime that requires certificates refuses such an update like one
   that does not re-check; code and heap are unchanged and
   `Runtime::last_update_refusal()` says why.
2. Otherwise, if `prover_revision < PROVER_REVISION`, the check passes with
   a note:
   > `warning: the certificate was written at prover revision 0, below the
   > current 1: its proofs rest on weaker premises (see `PROVER_REVISION`);
   > re-prove the update to be sure`
3. `codira update check` prints `prover revision N (current M)`.

## 3. What a certificate establishes

The checker re-decides every obligation with Z3 alone (no front end),
re-derives the migration from the recorded layouts, checks that the two
libraries are the files the certificate was made for (SHA-256), and that
the body hash holds. The trusted base is Z3, the verification-condition
generator, the relational verifier, the fingerprints, the fact extractor
and the recorded layouts. The certificate does not show that the intent is
the right intent, nor that machine code matches source, and it is not
signed.

## 4. Premises of the relational prover (revisions 1 and 2)

The relational verifier (`codira_hir::update`) proves that an unchanged
function of the new version returns the same value, and leaves the same
heap, as the old one on every input both versions' `requires` admit. For
functions declared changed it proves the declared contracts. At revision 1
it assumes exactly sections 4.1 to 4.5; revision 2 adds section 4.6.

### 4.1 `requires` that read the heap

A `requires` that reads the heap (`c.n > 0`, `a.len() > 0`) bounds the
relational inputs: each side evaluates it over the shared entry heap.

### 4.2 Clauses assumed only where they are defined

A `requires` that reads the heap, and a scalar `requires` that divides by
anything but a non-zero literal, is assumed only where its own index and
division side conditions hold. So `requires a[0] > 0` says nothing of an
empty array and `requires 10 / k == 5` nothing of `k == 0`. Write
`a.len() > 0 && a[0] > 0` and `k != 0 && 10 / k == 5`.

Before revision 1 a scalar `requires` that divides was assumed
unconditionally, where `10 / k == 5` is false at `k == 0` and so ruled that
input out. That leaned on every caller having been verified; an unverified
caller may still pass 0 to the new version. This was a soundness gap in the
prover and is closed at revision 1. Every other clause keeps its encoding.

### 4.3 Calls to changed heap callees

A heap call to a callee declared changed (`refines`, `replaces`, `added`):
each side havocs its own version's frame (the inferred frame from
`verify::frame_infer`, else the type-level write set), then assumes its own
version's `ensures`, evaluated after the call with `old(e)` read before it.
A clause with an index or a division is assumed where its side conditions
hold (in bounds, no trap), and those conditions are proven at the call.

### 4.4 Heap writers admitted by contract (`refines`), and the frame axiom

A new version that may write the heap is admitted by its contract only if
its frame is within the old version's frame (compared by parameter, field
path, class and field), and only when no class layout changed (otherwise
declare it `replaces`). An extra write is refused and named.

The `post` obligation compares clauses over one heap before and one after
the call, shared by both versions, and assumes the **new frame** between
them (the frame axiom): a component the new version cannot write keeps its
value, and one it writes at named objects keeps it at every other object.
So an old `ensures o.m == old(o.m)` follows when the new version writes only
`c.n`. Where the frame may write a component at any object, or an object
may alias one it writes, nothing is assumed.

### 4.5 Declared relations

A declared type relation (`[[type]]` in the intent) is assumed only at
objects that certainly existed on entry: parameters, and objects reached
before any call or loop summary that may allocate. It is not assumed at an
object a call may have returned.

### 4.6 Revision 2: trap-equivalence and the wider fragment

**Traps.** A trap (a `/` or `%` by zero, a signed `MIN / -1`, an index out of
bounds) ends the run and the process with it. The goal of a query is now
that the two versions trap on the same inputs and that, where neither
traps, they return the same value and leave the same heap; before, no trap
was allowed in either. The coupling query of a loop pair asks the same of
one iteration followed by the shared summary. A trap is compared as an
event, not by its message (which names a source line). What a contract
clause needs to be defined is never a trap -- a clause is not run -- and
stays a goal. A query with no possible trap keeps its revision-1 text.

**Strings.** A string is its address and count, read as its content: the
address stands for an injective id of the content (strings are never
changed in place). Equal pairs are equal strings and strings of different
counts differ; otherwise `==` and `<` are uninterpreted functions of the
two pairs that both versions share (`str!eq`, assumed symmetric, and
`str!lt`; `>`, `<=` and `>=` follow from `<` because the order of bytes is
total). `a + b` has the sum of the counts, its bytes `str!cat` of the two;
`len()` of a `str` or `String` is the count. One constant names each literal
content in both versions.

**Value structs** (non-generic, with fields of integers, `bool`s, strings
or such structs) are inputs, locals, results and call arguments field by
field. A parameter or result whose layout changed is a changed type.

**Loops.** A value-struct or string loop local is one summary column per
scalar, and two loops pair only if those shapes agree. An assignment to a
field of a local inside a loop is a write of the local. A loop body may
allocate: each iteration's objects are paired by their order within the
iteration, under names that carry the loop's id.

**Branches.** After branches that allocate different numbers of a type,
the next index is an `ite` of the counts and the object the element at it
of an array both versions share; two allocations of a type are one object
exactly when their indices are equal. No object of such a type is reset as
garbage before the heaps are compared.

## 5. Example

From `a_certificate_records_its_prover_revision_and_a_host_can_require_one`
(`crates/codira/tests/update.rs`), in outline:

```rust
let (dir, _, certificate) = prove("rate_limiter/v1", "rate_limiter/v2");
assert_eq!(certificate.header.prover_revision, codira_update::PROVER_REVISION);

// Requiring a newer revision than the certificate's fails the check.
let above = CheckOptions {
    min_prover_revision: codira_update::PROVER_REVISION + 1,
    ..CheckOptions::default()
};
assert!(check(&certificate, &old, &new, &above)
    .failures.iter().any(|f| f.contains("below the required")));
```

From C:

```c
codira_runtime_set_update_policy(runtime, true);
codira_runtime_set_update_min_prover_revision(runtime, 1);
```

## 6. Limitations

- The relational fragment is limited (no `match`, methods other than
  `len()`, closures, `for`, or value structs holding references; see the
  user guide for the full list). Updates outside it are refused as
  unsupported.
- Two strings of one length whose bytes the prover cannot relate are not
  known to be equal or different: `s == t` vs `false` is not proven.
- 64-bit multiplication and division often exhaust the `rlimit`; such an
  update is refused as undecided.
- The certificate is not signed; `body_sha256` detects accidents, not
  forgery.
- The revision number records premises, not a proof-checker version: a
  host that sets a minimum must know what each revision means (the docs of
  `PROVER_REVISION`).

## 7. Tested by

- `crates/codira/tests/update.rs`:
  `a_certificate_records_its_prover_revision_and_a_host_can_require_one`,
  `the_runtime_swaps_only_a_certified_update` (a host minimum above the
  certificate's revision refuses the update).
- `crates/codira_hir/src/update/tests.rs`:
  `a_requires_that_reads_the_heap_bounds_the_inputs`,
  `an_ill_defined_requires_does_not_rule_out_where_it_is_undefined`,
  `a_scalar_requires_that_divides_is_assumed_where_it_is_defined`,
  `an_ensures_with_a_division_or_an_index_is_assumed_where_it_is_defined`,
  `an_ill_defined_ensures_does_not_hide_its_own_side_condition`,
  `what_the_new_frame_leaves_alone_keeps_its_value_in_post`,
  `versions_that_trap_alike_are_equivalent`,
  `string_comparisons_concatenation_and_length_are_by_content`,
  `value_struct_and_string_loop_locals_are_their_scalars`,
  `value_structs_are_inputs_and_results_field_by_field`,
  `branches_that_allocate_differently_pair_later_allocations_by_index`,
  `a_loop_may_allocate_and_its_objects_are_paired_by_iteration`.
- Case studies: `examples/updates/rate_limiter`, `examples/updates/ledger`
  (`v6_audited` to `v7_audited_wider`, admitted, and `v8_audited_leak`,
  refused).
