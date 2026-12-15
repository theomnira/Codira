# Codira 26.12 release notes

Build of December 15, 2026: 495 commits since 26.11 (`2611`, `62e1667be2`),
including merge commits (484 without them).

26.12 fills the largest gaps the 26.11 notes listed. The language gains
generic traits, trait objects, associated types, in-place parameters and
lazily initialised module-level `let`s. With them, 86 of the 120 standard
library modules can be imported, against 17 of 89 in 26.11. The verifier
gains contract inference, a proof cache and a proof-gated live-update path.
The runtime gains precise stack roots, a work-stealing scheduler with task
groups, and three experimental memory-management paths: relocation, the
Cascade reclamation engine and minor collections.

Everything under the headings before "Experimental" is on `main` and covered
by tests. Experimental and opt-in work, known limitations and the platform
picture are listed plainly at the end. Read them before deploying: **Codira is
not yet suitable for production or mission-critical use.** The
[Status for production use](#status-for-production-use) section says why,
item by item.

The workspace version in `Cargo.toml` is still `0.6.0-dev`; "26.12" is the
release label used by the README. The README's architecture diagram is
re-baselined to this release: plain is what 26.11 had, amber is added or
changed in 26.12, and dashed is experimental, opt-in or unfinished.

**Specifications.** The features new in this release that change what a
program means are specified in [`docs/specs/`](docs/specs/README.md). Each specification
gives the syntax, the rules with their exact diagnostics, the runtime
behaviour, the limits and the tests.

## Highlights

- **Generic traits, trait objects and associated types.** `trait Conv[T]`
  implemented at several arguments, `dyn Trait` with dynamic dispatch through
  vtables that a hot reload repoints, and `type Item` in traits, including
  `dyn Source[Item = i64]` (tests: `crates/codira/tests/traits.rs`,
  `trait_objects.rs`, `crates/codira_runtime/tests/trait_objects.rs`).
- **In-place parameters and `inout self`.** The aliasing rule is checked at
  every call, and a write to a copy of the receiver that the caller never
  sees is an error. See
  [the specification](docs/specs/receivers-and-in-place-parameters.md).
- **Lazily initialised module-level `let`s.** A `let` whose value needs code
  is computed on first read, once, with cycles reported at compile time and
  at run time. See [the specification](docs/specs/lazy-module-lets.md).
- **The standard library is mostly importable:** 86 of 120 modules
  (`std/STATUS.md`). New modules include HTTP/1.1 and HTTPS, TCP, UDP, TLS,
  processes, environment, calendar time, Ed25519, X25519, AEAD, HMAC, HKDF,
  and (unaudited) ML-KEM and ML-DSA.
- **Proof-gated live updates.** `codira update prove|check` proves that a new
  version of a module may replace the running one. An update runs through a
  probation window, and a fault inside the window rolls it back
  automatically. The runtime gate is opt-in. See
  [the specification](docs/specs/update-certificates.md).
- **Contract inference.** `codira infer` and `codira check --infer` propose
  and prove contracts; `--suggest-ensures` proposes provable postconditions
  and edits nothing (`crates/codira/tests/infer_cli.rs`).
- **Precise stack roots.** Code compiled through LLVM records which of its
  stack values hold references. On x86-64 Linux the collector no longer
  scans those frames conservatively (`crates/codira_runtime/tests/precise_roots.rs`).
- **Checked resource and type disciplines:**
  - `@budget` (allocation, fuel and stack limits proved from the source;
    `crates/codira/tests/budgets.rs`);
  - typed `table` declarations over the database engine (`tables.rs`,
    `table_migrations.rs`, `transactions.rs`);
  - tensor shapes (`shapes.rs`; [specification](docs/specs/tensor-shapes.md));
  - memory domains (`domains.rs`);
  - capability types (`capabilities.rs`, `capability_mode.rs`,
    `capability_std.rs`).

## Language

- **Generic traits** (`34af575c8b`, `65fb573c47`): trait parameters, one type
  implementing a trait at several arguments, bounds at arguments
  (`T: Conv[i64]`), generic supertraits, and generic trait methods with their
  own type parameters, statically dispatched.
- **Trait objects** (`dfa6a121c1`): `dyn Trait`, `downcast()`, object-safety
  checks. A trait object or bound may fix associated types:
  `dyn Source[Item = i64]` (`3be1cfd508`; test
  `trait_objects_and_bounds_give_associated_types` in
  `crates/codira/tests/traits.rs`).
- **Associated types** (`6838be5424`, `9074c7804f`): `type Item;` in a trait,
  given exactly once in each `extend` block.
- **In-place parameters** (`inout x: T`, also spelled `mut x: T`) and
  **`inout self`.** Rules and diagnostics are in
  [spec/receivers-and-in-place-parameters.md](docs/specs/receivers-and-in-place-parameters.md).
  A parameter may now be named `inout` or after another convention word
  (`8383d7455c`).
- **Record literals across modules.** A struct literal must be able to see
  every field it names. A struct with a private field is made only by its own
  module. Table rows have columns as visible as the table. Struct
  `@invariant`s are checked by the verifier. See
  [spec/record-visibility-and-invariants.md](docs/specs/record-visibility-and-invariants.md).
- **Lazily initialised module-level `let`s:**
  [spec/lazy-module-lets.md](docs/specs/lazy-module-lets.md).
- **What may cross between tasks.** Shareable values, frozen classes,
  `FrozenArray` and `FrozenMap`, moves, `Send` and `Share`, and `send func`.
  `Pointer` and `UnsafePointer` never cross. `ArcPointer` crosses when what
  it points to is shareable. See
  [spec/tasks-sending-and-fibers.md](docs/specs/tasks-sending-and-fibers.md).
- **Task groups** (`d85aa2d737`): `group { .. }` evaluates to the results of
  its tasks, and `cancelled()` reports cooperative cancellation
  (`crates/codira/tests/task_groups.rs`,
  `crates/codira_runtime/tests/groups.rs`).
- **Raw-memory intrinsics** `__intrinsic_load`, `__intrinsic_store` and
  `__intrinsic_zeroed`, limited to plain data at every instance:
  [spec/raw-memory-intrinsics.md](docs/specs/raw-memory-intrinsics.md).
- **Nested optional bindings** (`e01bd5c5a7`, `4ee4f857a7`). A name nested
  inside a tuple or a variant's payload binds the optional value whole,
  `nil` included. Only at the top of an arm or an `if let` does a name match
  a present payload. One exception remains: after an arm that matched `nil`
  at the same position, the name binds the present value, as before (test
  `a_nested_name_binds_an_optional_whole`).

## Verification and tooling

- **Struct invariants and calls in contracts.** Calls are refused in a
  contract clause or in ghost code. In code, calls to one-expression
  functions are unfolded, at most 4 deep
  ([specification](docs/specs/record-visibility-and-invariants.md)).
- **Inference.** `codira infer` and `codira check --infer` (`b45de04298`)
  infer contracts:
  - quantified candidates, including foralls with two binders
    (`be8516e151`);
  - frames for functions without `modifies` clauses (`7aad7d78bb`);
  - `--suggest-requires` (`2a70c1aa2b`);
  - `--suggest-ensures` (`07ee682c24`; test
    `suggest_ensures_proves_a_bound_and_edits_nothing`).

  `infer` refuses a directory whose imports do not resolve (`1a8aebcea9`;
  test `infer_refuses_a_directory_whose_imports_do_not_resolve`).
- **Proofs:**
  - a persistent proof cache and a proof-stability sweep in `codira check`
    (`c20f6bf05d`; `crates/codira/tests/proof_cache.rs`);
  - a solver portfolio (`--portfolio`);
  - independent certificate checking (`codira certify --independent`;
    `83241dad34`).
- **Verifier soundness and precision:**
  - code passed for a callee to call is treated as the caller's
    (`e239aeaf99`);
  - an array's length fits in `i64` (`248f959885`);
  - a text's bounds hold in every premise (`523e002f92`);
  - a `str` or `String` is a readable region of its length (`780c8a2991`).
- **Proof-gated updates.**
  - `codira update prove|check` (`12ff00383f`).
  - The relational prover reasons about:
    - fields and arrays on the heap (`5271f73b25`);
    - allocation (`9bd93419c2`);
    - calls and loops (`139f4a794a`);
    - coupling invariants and declared type relations (`250453ce5c`).
  - Rollback and the probation window: `aafdd62f26`, `f5e6c94c67`; tests in
    `crates/codira_runtime/tests/update_rollback.rs` and
    `update_probation.rs`.
  - Certificates record the prover revision (`420276d857`). A scalar
    `requires` that divides is assumed only where it is defined
    (`1b4cc3e84d`), a soundness fix. Both are in
    [spec/update-certificates.md](docs/specs/update-certificates.md).
- **Allocation placement.** Escape analysis on typed HIR (`4ea2732350`),
  `--explain-alloc`, `--frame-alloc` and `@region` functions. The last two
  are experimental (see below).

## Runtime and memory (AURORA)

- **Precise stack roots** (`e824722dbf`, `b26405de9c`): frame records from
  an LLVM IR pass, safepoint polls, and precise scanning. A function with a
  frame record no longer makes tail calls (`8b01de76be`). Before that fix,
  optimisation could drop the store that linked a record into the chain, and
  a stress-mode collection then read a corrupt chain (test
  `frame_records_survive_optimization_before_a_call_in_tail_position` in
  `crates/codira_codegen/src/test.rs`). The cost of that change has not been
  measured.
- **GC pacing and a fair collection API** (`169421b48b`): collections paced
  by heap growth from 4 MiB, a mutator window between external requests,
  `Runtime::stats()` and `--runtime-stats`, and a controlled exit (status
  102) when the heap limit is reached.
- **Scheduler and channels.** A work-stealing scheduler with a task tree and
  cooperative cancellation (`d49a2f48fe`). Channels use a lock-free bounded
  ring instead of a mutex-guarded queue (`d9740fc65b`).
- **String Fabric** (`698cddef26`): appends and formatting into a `String`
  owned by a thread, without a call (`crates/codira/tests/string_fabric.rs`).
- **Alias classes** for arrays and class fields are on by default
  (`7775af88f7`); `CODIRA_ARRAY_TBAA=0` turns them off
  (`crates/codira/tests/array_tbaa.rs`).
- **Allocation path** (`4da7fe08df`). The allocator borrows the type instead
  of cloning the store, makes a cheaper `is_concrete` check, checks stress
  mode with one load, and writes small payloads with word stores. No
  measurement of this change is recorded in the repository.
- **Type handles:** a handle to a cached pointer or array type now counts
  its reference (`fb9846897a`; test
  `cached_pointer_and_array_types_survive_dropped_extra_handles`).

## Standard library

86 of 120 modules are importable. 2 check as one package but cannot be
imported by a program, and 32 still fail (`std/STATUS.md`, which lists every
module with its tests and platforms). New or newly importable:

- **Networking:**
  - `std.net.net` and `std.net.socket`: TCP and UDP
    (`crates/codira/tests/net_services.rs`).
  - `std.net.tls`: TLS 1.2 and 1.3 through `rustls` with the `ring`
    provider. Verification is always on.
  - `std.http`: an HTTP/1.1 client and server, with HTTPS (`58760ec958`;
    `http_services.rs`, `https_services.rs`, including
    `curl_and_openssl_talk_to_a_codira_https_server`).
- **System:**
  - `std.process.process`: start, wait, kill and pipe to child processes;
  - `std.env.env`: variables, the current directory, the executable, the
    process id;
  - `std.time.date`: calendar fields, time zones and RFC 3339;
  - `std.os.path`.

  Tests: `process_services.rs`, `env_services.rs`, `date_services.rs`.
- **Cryptography:**
  - `std.crypto.ed25519` and `std.crypto.x25519`;
  - `std.crypto.aead`: ChaCha20-Poly1305 and AES-256-GCM;
  - streaming hashes, HMAC and HKDF.

  These are checked against published vectors
  (`crates/codira/tests/crypto_services.rs`). `std.crypto.mlkem` and
  `std.crypto.mldsa` (FIPS 203, FIPS 204) wrap pinned RustCrypto crates and
  are marked **unaudited**.
- **Memory and concurrency:**
  - `std.atomic.atomic`;
  - `std.hashlib.hasher`;
  - the `std.memory` pointer modules (`Pointer`, `UnsafePointer`,
    `ArcPointer`, `OwnedPointer`), now that in-place parameters exist.
- **Other modules now importable:**
  - `std.math.polynomial`;
  - `std.math.sequence`;
  - `std.ffi.cstring`, `std.ffi.unsafe_union`;
  - `std.testing.suite`;
  - `std.gpu.profiler`;
  - `std.format.repr`;
  - `std.builtin.string_literal`;
  - `std.ai.quantize`.
- **Fixes:**
  - `std.env` refuses a value that grew between its two calls instead of
    reading past the buffer (`401eb847f0`).
  - `std.net` bounds the buffers of `recv_from` and `tls_read_bytes`
    (`fe66756e73`) and clamps the length the runtime reports to the buffer
    it was given (`0a178410d8`).
  - `polynomial_evaluate_estrin` gave wrong results for an odd number of
    coefficients (`32ee05fa36`; test
    `polynomials_are_evaluated_by_every_scheme_and_built_from_roots`).

## Fixes

- An `if` and `else` that both end the function no longer produce invalid
  IR (`94b0a4bc62`; `crates/codira/tests/diverging_branches.rs`).
- A rejected interpolated string says why (`c417356f76`; test
  `interpolation_errors_are_reported` in `crates/codira/tests/strings.rs`).
- The runtime ABI catalogue says `codira.lazy_enter` panics only on a bad
  argument (`dd62303c7d`).
- Windows builds:
  - the probation guard's helpers compile only on Unix (`5cb2227396`);
  - the process-services test compiles on Unix only (`b8f9a1714b`);
  - the C API test imports `codira_error_destroy` only where it uses it
    (`78fa67c210`).

## Experimental

The following are on `main`, opt-in or off by default, and not covered by any
stability promise:

- **Tasks as fibers** (`CODIRA_TASK_FIBERS=1`; `f49c9f3f02`): Linux x86-64
  and AArch64 only.
  - A fiber is pinned to its worker. Fibers do not migrate, and migration
    has not been started.
  - Thread-local state is audited in `agents/FIBERS_TLS_AUDIT.md`.
  - Tests: `crates/codira_runtime/tests/fibers.rs`.
- **Minor collections** (`CODIRA_GC_MINOR=1`; `5f5148020e`, `b40482938e`).
  Measured on the repository's workloads, they did not pay off, so paced
  collections stay full by default (`crates/codira_memory/tests/gc/minor.rs`).
- **Relocation** (`Runtime::builder(lib).compaction(true)` or
  `CODIRA_GC_COMPACT=1`). It now also runs while Cascade is attached
  (`crates/codira_runtime/tests/relocation.rs`).
- **The Cascade reclamation engine** (`309dea33c4`), and the compiler's
  `--cascade` lowering for unique objects (`23f679cf5d`). Both are off by
  default (`crates/codira_memory/CASCADE.md`).
- **`--frame-alloc` and `@region` functions:** tested on x86-64 Linux only.
- **Capability mode** (`[capabilities] mode = "enforce"`): an opt-in package
  mode that gates the runtime's file, clock, process, environment, network
  and foreign-code services (`359e80faab`).
- **Update certificates:** the runtime's certificate gate
  (`UpdatePolicy::RequireCertificate`) is opt-in.
- **Strict shape mode** (`[shapes] strict = true`). The native tensor and
  database engines it relates to remain experimental.
- **Carried over from 26.11:**
  - `--superoptimize`;
  - `--sanitize=memtag`;
  - envelopes;
  - `--check-constant-time`;
  - the GPU target, the quantum and circuit back ends, and Funis.

## Known limitations

- **Language:**
  - `consuming`, `borrowing` and `read` are accepted without move checking.
  - A generic trait cannot yet declare associated types, and a trait with
    associated types cannot yet be a supertrait.
  - Arrays of tuples type-check but do not link.
  - `codira run --jit` (Cranelift) refuses lazy `let`s, `?`, generic enums,
    regions and groups by name.
  - The language server does not load the standard library.
- **Bounds:** `@nopanic` and `@realtime` do not rule out stack overflow.
- **Garbage collection:**
  - Collections stop the world.
  - Outside Linux there is no preemption: counted loops and recursion can
    delay a collection.
  - Frames are left out of the conservative scan only on x86-64 Linux.
- **Updates:** the update prover refuses what it does not model (for
  example value-struct fields, `..` spreads and strings), so such an update
  is refused rather than admitted.
- **Standard library:** 34 of 120 modules still cannot be imported. The
  `std.http.client` row of `std/STATUS.md` still says an `https://` URL is
  refused. That text is out of date: HTTPS works, as
  `crates/codira/tests/https_services.rs` shows.

## Platform picture

- **Development and testing** were on x86-64 Linux. No per-OS CI results
  for this build are recorded in the repository. The last recorded run is
  CI run 98 (commit `a980406deb`), which is described in the 26.11 notes.
- **Windows and macOS:** three Windows build fixes are in this release (see
  Fixes). For the network and TLS modules, `std/STATUS.md` says the runtime
  type-checks for Windows and nothing ran there or on macOS. The
  process-services test compiles on Unix only.
- **Fibers:** Linux x86-64 and AArch64 only.
- **Hardware never run:** as in 26.11, ARM MTE, CHERI (targets are refused)
  and GPU kernel launches.

## Status for production use

Codira 26.12 is **not ready for production or mission-critical use**. What
stands in the way:

- **Platforms:** no recorded CI run of this build on any OS (see above).
- **Standard library:** 34 of 120 modules cannot be imported. ML-KEM and
  ML-DSA are unaudited.
- **Language gaps:** see Known limitations.
- **Runtime:** fibers, minor collections, relocation and Cascade are
  experimental. Hot reload's certificate gate is opt-in.
- **Review:** no part of the compiler or runtime has had an independent
  security review.

## Upgrading

- **Record literals across modules.** A literal of a struct with a private
  field is now an error outside the struct's module. Call a function of that
  module that returns one, or make the fields `public`.
- **`mut self` and `var self`** are now errors. Declare `inout self` to
  change the caller's value, or take `self` and write `var s = self` in the
  body.
- **Lost receiver writes.** An assignment to a field of a value receiver
  that the caller never sees is now an error. Make the receiver
  `inout self`, or return the new value.
- **Exported signatures change when a parameter becomes, or stops being,
  in place.** The exported prototype and the dispatch slot that a hot reload
  checks change too, so hosts that call such a function must be rebuilt.
- **Nested optional bindings:** a name nested in a payload now binds the
  optional whole. Code that used it as the present value gets an error
  naming the fix: match `nil` in an earlier arm, or unwrap with `if let`.
- **`std.math.polynomial`** now takes `[f64]` / `[f32]`, and
  `polynomial_from_roots` returns `[f64]`. Before this release the module
  could not be imported.
- **Update certificates** carry a `prover_revision` header, omitted when it
  is 0. A host can require a minimum revision; the default, 0, accepts every
  certificate.
