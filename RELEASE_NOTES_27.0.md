<!--
Copyright (c) 2027 Omnira CJSC. All rights reserved.
Author: Tunjay Akbarli
Date: January 1, 2027

Functionality: Release notes of Codira 27.0 Preview 1.
-->

# Codira 27.0 Preview 1 release notes

Build of January 1, 2027. The changes are those since 26.12 (`2612`); 26.12.1
and 26.12.2 shipped some of them without notes.

**This is a preview.** It is for trying and reporting problems. Codira is not
ready for production or mission-critical use; see
[Status for production use](#status-for-production-use).

The workspace version in `Cargo.toml` is still `0.6.0-dev`; "27.0 Preview 1"
is the release label used by the README.

## Highlights

- **Web builds.** `codira build --target web` writes WebAssembly, JavaScript
  and TypeScript declarations that load in a browser, Node and Bun, and
  `extern "js"` declares JavaScript for Codira to call.
- **A failure no longer has to end the process.**
  `Runtime::invoke_contained` returns a failed call's reason to the host, and
  a panic under Bun or in a Node addon is an exception.
- **Small executables.** A program that needs no runtime is a few kilobytes on
  x86-64 Linux; a program that does is 4.7 MB rather than 28.4 MB.
- **More of the standard library imports:** 117 of 138 modules, against 86 of
  120 in 26.12 (`std/STATUS.md`).

## Licence

Codira is now declared under the GNU Affero General Public License, version 3,
throughout: 26.12 carried the AGPL text while its package manifests said
Apache-2.0. A [runtime exception](RUNTIME-EXCEPTION.md) lets programs written
in Codira, or hosting it, use a licence of your choice; changes to the runtime
and standard library themselves stay under the AGPL. [NOTICE](NOTICE) keeps the notices of Mun,
Funis and the other third-party work.

## Language

- Inclusive range patterns: `match x { 1..=9 -> ..., }` (integers and floats;
  `crates/codira_runtime/tests/range_patterns.rs`).
- Contract clauses may read constants and call functions whose body is one
  expression (`crates/codira/tests/contracts.rs`).
- `channels(count, capacity)` makes an array of channels, and `select` takes an
  `after(millis)` arm.
- A library whose public functions take a channel or a session now loads.

## Interop: TypeScript, JavaScript, Bun and Node

- `codira build --target web` ([docs/web.md](docs/web.md), with what does not
  work yet).
- `codira import-ts` writes Codira declarations for a JavaScript module from
  its `.d.ts`.
- `codira bindgen --runtime node` builds a Node-API addon for Node and Bun.
- **Self-guarding libraries.** An exported function of scalars that can only
  panic has a second entry that returns the failure, and the `bun:ffi`
  bindings call it: no addon and no C compiler
  (`crates/codira/tests/self_guard.rs`). Not on Windows.

## Standard library

- New: regular expressions in linear time, an HTTP router, retry, a circuit
  breaker, a rate limiter, an LRU cache, a clock, single flight, health checks,
  logging with redaction, metrics, compression and HTTP content encoding,
  request targets from path templates, a child process with time and output
  limits, and `std.crypto.xwing` (ML-KEM-768 with X25519).
- `std.http.server` has `serve_concurrently` and `serve_tls_concurrently`, a
  task per connection.
- Clock, limiter, breaker, cache and router can be shared between tasks.
- `std.fs` takes a `String` path as well as a `str`.
- `std.builtin`, `std.os`, `std.pathlib` and `std.testing` modules that did not
  import now do.

## Tooling

- The language server loads the standard library modules a program imports,
  and completes built-in functions. 26.12 listed the first as missing.
- `codira-launcher` ships beside `codira` on every platform.
- Two builds of one program are the same bytes, and a failed link is an error.
- A getting-started guide in [`docs/guide/`](docs/guide/).
- The fuzzers now cover the prover and the Cranelift backend, and compare LLVM
  with Cranelift and with web builds.

## Services under load

[`examples/services`](examples/services/README.md) has two long-running
services, a ledger and a cache. `scripts/loadrun.py` drives them with ordinary
and hostile requests, and the `Load relay` workflow runs it in segments on
hosted runners. In one eight-minute segment on x86-64 Linux (a debug build of
the runtime, 1.43 million requests) there was no crash, hang or unexpected
status and the ledger kept its total. **No 72-hour run has been made.**

## Fixes

- Garbage collector: a race, a leak and failures under stress mode.
- Cascade (experimental): two ways a referenced object was reclaimed.
- A built executable caps glibc's allocator at two arenas: under the same load
  the example cache held 379 MiB rather than 1.3 GiB.
- Large stack frames are probed, so none steps over a guard page.
- Fibers: a woken task runs on the waker's worker, and idle workers steal.
- A channel receive no longer makes a send forget the receivers asleep.
- Casts through a type alias, and certifying a lazy `let`, no longer panic.
- A misdeclared intrinsic, or a term the solver refuses, no longer crashes the
  compiler.
- Update prover: a changed constant is a changed function.
- Several dependencies with published advisories were updated.

## Experimental

- **CAPSR** (`capsr/`): content-addressed, page-shared runtimes, as a
  specification and a prototype.
- Fibers, minor collections, relocation and Cascade are as experimental as in
  26.12.

## Known limitations

- **Failure containment:**
  - A stack overflow ends the process.
  - Through `bun:ffi`, a function that allocates or calls another library needs
    the addon (`bindgen --addon`), and so a C compiler.
  - Self-guarding libraries are not built on Windows.
- **Language:**
  - Integer arithmetic wraps without a word.
  - There is no module-level mutable state, and no operators on your own types.
  - What else twenty realistic programs showed is in
    [docs/language-gaps.md](docs/language-gaps.md).
- **Standard library:** 20 modules fail, 1 checks but cannot be imported and 47
  are planned.
- **Memory:** a server can hold several times its live data; `codira run` and
  libraries in a host do not get the arena cap ([docs/limits.md](docs/limits.md)).
- **Web:** no typed DOM bindings, no tasks or channels, no source maps.
- **Security:** ML-KEM and ML-DSA are unaudited, and no part of the compiler or
  runtime has had an independent security review.
