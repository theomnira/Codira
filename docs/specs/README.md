# Codira specifications

This directory specifies the language and runtime features that are new or
changed in release 26.12 (build of December 15, 2026). Each document states
its status, where it is implemented, the syntax, the semantics, the exact
diagnostics, the runtime behaviour, examples taken from the tests, the known
limitations, and the tests that cover it.

The user guide, `agents/USING_CODIRA.md`, remains the reference for the rest
of the language. Where a specification and the code disagree, the code and
its tests are authoritative, and the specification is wrong.

See also: [release notes for 26.12](../../RELEASE_NOTES_26.12.md) and the
[README](../../README.md).

| Specification | Covers | Status |
|---|---|---|
| [Receivers and in-place parameters](receivers-and-in-place-parameters.md) | `inout x: T` / `mut x: T`, `inout self`, the aliasing rule at a call, lost writes to a value receiver, exported signatures | stable, on by default |
| [Record visibility and struct invariants](record-visibility-and-invariants.md) | record literals and private fields across modules, table rows, struct `@invariant`, calls in contracts and unfolding of one-expression functions | stable, on by default |
| [Lazily initialised module-level `let`s](lazy-module-lets.md) | `let`s whose value needs code, the runtime cells, cycles, hot reload, heap snapshots, the verifier's view | stable on the LLVM back end; refused by `codira run --jit` |
| [Tasks: what crosses, `send func`, and fibers](tasks-sending-and-fibers.md) | the crossing rules, `Send`/`Share`, moves, frozen containers, pointer crossing rules, `send func`, tasks as fibers | stable, except tasks as fibers: **experimental, off by default** (`CODIRA_TASK_FIBERS=1`, Linux x86-64 and AArch64 only) |
| [Raw-memory intrinsics](raw-memory-intrinsics.md) | `__intrinsic_load`, `__intrinsic_store`, `__intrinsic_zeroed` and the plain-data rule | stable on the LLVM back end; unchecked addresses |
| [Update certificates and the prover revision](update-certificates.md) | `codira-update-certificate/1`, `prover_revision`, the minimum-revision gate, the premises the prover assumes | early; the runtime gate is **opt-in** |
| [Fault domains](fault-domains.md) | `invoke_contained`: panic, out of memory, stack overflow, deadline, cancellation and `@budget` end one call, not the process | added after the 26.12 build; Rust hosts, Linux in full, **not on Windows** |
| [Tensor shapes and `@shape_op`](tensor-shapes.md) | `T shape(..)`, dimension variables, the shape operations, unknown shapes, strict mode | stable front-end check; strict mode **opt-in**; the tensor engine it describes is **experimental** |

Codira as a whole is not yet suitable for production use. The release notes
say why, item by item.
