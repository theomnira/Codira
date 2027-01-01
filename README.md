<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: November 5, 2026

Functionality: Codira Programming Language
-->

# Codira Programming Language
### Stable Version: 26.12
### Preview: 27.0 Preview 1
### Build: January 1, 2027.

Release notes: [27.0 Preview 1](RELEASE_NOTES_27.0.md),
[26.12](RELEASE_NOTES_26.12.md), [26.11](RELEASE_NOTES_26.11.md)

Specifications of the language and runtime features added in 26.12:
[`docs/specs/`](docs/specs/README.md)

_Codira_ is an ahead-of-time compiled, statically typed language for high
performance systems, built around three ideas: the compiler proves what it
can about your code, a running program can be changed without restarting
it, and one source can target CPUs, GPUs, quantum processors and more.

## Features

- **Proven contracts** - `requires`, `ensures`, loop `invariant`/`decreases`,
  `ghost` state and refinement types are discharged by Z3 at compile time.
  A proven clause costs nothing at run time; a refuted one fails the build
  with a counterexample, which `codira test` can turn into a runnable test.

- **Synthesis** - `??` holes and `choose x where p` are filled only with
  expressions Z3 proves against the contract (`codira synth`).

- **Constant-time code** - `secret` values and `oblivious` functions: the
  compiler rejects any branch, index or loop bound that depends on a secret,
  and `ct_select` compiles to a select, never a branch.

- **Allocation-, panic- and block-free code** - `@noalloc`, `@nopanic`,
  `@noblock` and `@realtime` are proven over the whole call graph; a broken
  promise is reported with the chain of calls behind it.

- **Semantic envelopes** (experimental) - `@envelope(allocation: none,
  foreign: none, concurrency: none, secrecy: none, ..)` states what a
  function may do and is checked through its whole call graph;
  `codira envelope --json` reports every function's inferred envelope.
  Keys the compiler cannot check yet are rejected, not ignored.

- **Native storage and AI engines** (experimental) - `codira_db`: a
  write-ahead-logged, snapshot-isolation transactional store tested by
  crashing a workload at every storage operation; `codira_ai`: strided
  tensors, tape-based reverse-mode autodiff with every gradient rule checked
  numerically, attention and transformer layers, Adam/AdamW, INT8 weights
  and a BPE tokenizer. Programs reach the database and a first slice of the
  tensor engine through runtime services wrapped by `std/db` and
  `std/ai/runtime.code`. Limits and measurements:
  [`crates/codira_db/README.md`](crates/codira_db/README.md),
  [`crates/codira_ai/README.md`](crates/codira_ai/README.md).

- **Units of measure** - `f64 unit(m / s)` is checked at compile time and
  erased, so it costs nothing at run time.

- **Algebraic effects and structured concurrency** - `effect`, `perform`,
  `handle`, `resume`; `scope`, `spawn` and bounded channels on a worker pool,
  with every task joined before its scope ends.

- **First class hot reloading** - change code and data layouts of a live
  program. Objects survive layout changes (renamed fields with
  `@renamed(from:)`, retyped fields with defined conversions), and the whole
  GC heap can be saved and restored into another runtime.

- **Proof-gated live updates (early)** - `codira update prove old new`
  writes a certificate that unchanged functions still return the same results,
  changed ones keep their declared contracts, and live objects migrate under
  declared invariants. A runtime built with
  `UpdatePolicy::RequireCertificate` re-checks it with Z3 and swaps only
  then. The prover covers integer and `bool` code and reads and writes of
  class fields and array elements, including allocation, calls to unchanged
  heap functions and loops over the heap, with inferred loop invariants and
  renamed fields related through the declared migration relation. A swapped
  update can be rolled back until it is committed.

- **A verifying optimizer** - Eidos optimizes with equality saturation and
  checks its transformations by translation validation; library authors can
  ship `@rewrite` rules that are proven before they are used.

- **Many targets from one source** - fourteen native targets held to LLVM's
  data layouts, standalone executables (`codira build --exe`,
  from 3 KB for a program that needs no garbage collector), freestanding
  WebAssembly, NVIDIA GPUs (`@target(gpu)`, PTX), quantum kernels
  (`@target(qpu)`, QIR and OpenQASM), inline assembly (`@asm`), and a
  Cranelift backend that runs a program without LLVM or a linker
  (`codira run --jit`).

- **Interop** - C, C++ and assembly sources in a package, with C inlined into
  the Codira that calls it; `codira import-c` reads C headers through Clang;
  `codira bindgen` writes C, Rust, Go and TypeScript bindings and compiles
  Node-API addons for Node.js and Bun; Bun imports a `.code` file directly.

- **Bounded execution** - fuel meters native code (`--fuel`), a runtime can
  cap its GC heap, and region arenas have byte quotas.

- **Tooling** - a language server, a build daemon that keeps the compiler
  warm, `codira test`, `codira query` (search by what code returns) and
  `codira quantum`.

What runs end to end today, and what is parsed but not yet compiled, is
listed precisely in [`agents/USING_CODIRA.md`](agents/USING_CODIRA.md)
("End-to-end status today"). Traits with static dispatch, generic traits,
trait objects, in-place parameters, lazily initialised module-level `let`s,
standard-library imports, semantic envelopes, `select`, session types and
the native database and tensor services are on `main`. The standard-library
modules that cannot be imported yet (34 of 120; see
[`std/STATUS.md`](std/STATUS.md)), proof-carrying executables, and
experimental hardware memory safety (ARM MTE is built but never run on MTE
hardware; CHERI targets are refused) are in progress.

## Compiler architecture

Each stage is a group of crates in `crates/`. Arrows into `codira_smt` (Z3)
and `codira_tv` are proofs the compiler asks for before it trusts a
contract, a transformation, a rewrite rule or a replacement instruction
sequence. This is the compiler as of 1 January 2027, at 27.0 Preview 1.
Plain outlines mark what was already in 26.12; amber outlines mark what was
added or changed since (web builds and `import-ts`, contained calls and
self-guarding libraries, small executables, channel arrays and timeouts,
range patterns, the standard library and the example services); dashed
outlines mark parts that are experimental, opt-in, off by default or
unfinished (amber and dashed: added since 26.12 and unfinished or opt-in).
Grey dashed nodes are roadmap items that are not on `main`, and sections 9
to 16 (violet) are a proposed architecture, not code. Stage 8 works on machine code: it reads the instructions the back
ends produce.

```mermaid
flowchart TD
    %% ---------------------------------------------------------------- legend
    subgraph LEGEND [" Legend "]
        direction LR
        L1["in 26.12<br/>(plain outline)"]
        L2["added or changed in 27.0 Preview 1<br/>(amber outline)"]
        L3["experimental, opt-in<br/>or unfinished (dashed)"]
        L5["added in 27.0 Preview 1,<br/>unfinished or opt-in (amber dashed)"]
        L4["roadmap: not on main yet<br/>(grey dashed node + links)"]
        L6["proposal: sections 9-16<br/>(violet dashed)"]
    end

    %% ---------------------------------------------------------------- 5
    subgraph TOOLS [" 5. Tooling and interop "]
        direction LR
        CLI["codira CLI<br/>new, build, check, run, start,<br/>test, query, synth, quantum,<br/>infer, update"]
        InferCLI["codira infer, check --infer<br/>loop invariants from Horn clauses<br/>(Spacer) and Houdini, re-proved;<br/>--suggest-requires, --suggest-ensures;<br/>refuses code whose imports do not resolve"]
        ProofOps["proof cache and stability sweep<br/>(codira check), --portfolio (cvc5,<br/>Bitwuzla), certify --independent<br/>(cvc5 proofs checked by Carcara)"]
        UpdateCLI["codira update prove, check<br/>update certificates with<br/>prover_revision"]
        DevTools["codira fmt, doc, lint,<br/>bench (Mann-Whitney regression check),<br/>audit (licences, hashes, externs)"]
        RunFlags["run / start / test flags<br/>--heap-limit, --gc-growth,<br/>--runtime-stats, --explain-alloc"]
        Daemon["codira_compiler_daemon<br/>warm salsa + LLVM, token-authenticated"]
        LSP["codira_language_server"]
        ImportC["codira import-c<br/>C headers via Clang"]
        EnvCLI["codira envelope<br/>inferred envelope of every function,<br/>--json, --check"]
        Certify["codira certify<br/>re-checks proofs with Z3 alone,<br/>re-derives recorded envelopes"]
        ApiDiff["codira api-diff<br/>breaking-change check, Z3 implication,<br/>a widened envelope is major"]
        Attest["codira attest<br/>zero-knowledge proof of an oblivious function"]
        Ueval["codira_ueval<br/>evaluation harness scaffolding (paper)"]
    end
    TOOLS ==>|drive| FRONTEND
    CLI --> Daemon
    CLI --> LSP
    CLI --> DevTools
    Daemon --> Infer
    LSP -.->|diagnostics and navigation| Infer
    RunFlags --> Policy
    ImportC -.-> Native
    EnvCLI --> Envelope
    Certify --> CERT
    ApiDiff --> CERT
    Attest --> Circuits
    CLI -.-> Ueval
    CLI --> InferCLI
    CLI --> UpdateCLI
    InferCLI --> Contracts
    ProofOps --> SMT
    UpdateCLI --> N6
    Ueval -.-> TestGen
    Ueval -.-> Bench

    %% ---------------------------------------------------------------- 1
    subgraph FRONTEND [" 1. Front end: codira_syntax, codira_hir (salsa) "]
        direction TB
        Src["Codira source<br/>*.code, codira.toml"] --> Parse["codira_syntax<br/>lexer, parser, lossless CST<br/>contextual keywords, f-strings"]
        StdLib["std package: 117 of 138 modules importable<br/>std.regex, std.http.router, std.resilience (retry,<br/>breaker, limiter), LRU cache, logging, metrics,<br/>std.core.prelude, std.json, std.collections (map, set,<br/>frozen, ...), std.net (TCP, UDP, TLS), std.http<br/>(HTTP/1.1, HTTPS), std.process, std.env, std.time.date,<br/>std.crypto (AEAD, HMAC, HKDF, Ed25519, X25519;<br/>ML-KEM and ML-DSA unaudited), std.atomic,<br/>std.hashlib.hasher, std.memory pointers, std.ai, ...;<br/>ratchet tests record which modules check clean"]
        StdLib --> Parse
        Parse --> ItemTree["Item tree and name resolution<br/>modules, visibility, imports,<br/>names across packages"]
        ItemTree --> Infer["Type inference<br/>generics, optionals, generic enums,<br/>closures, effect rows"]
        Infer --> Mono["codira_hir::mono<br/>one instance per type argument"]
        Traits["Traits and bounds<br/>trait, extend T: Trait, T: A + B,<br/>defaults, supertraits; generic traits;<br/>dyn Trait through vtables of code cells;<br/>associated types: dyn Source[Item = i64]"]
        Traits --> Mono
        Infer --- Traits
        Comptime["codira_comptime<br/>compile-time interpreter<br/>fuel + depth limits"] <-->|folds comptime blocks| Infer

        Enums["enum, match, optionals<br/>exhaustiveness checker; a nested name<br/>binds an optional whole, nil included"]
        Closures["function values and closures<br/>capture by value, hot-reload safe;<br/>send func crosses to tasks"]
        InPlace["In-place parameters<br/>inout x: T (mut x: T), inout self;<br/>aliasing rule at every call site,<br/>across modules and on public functions"]
        ModLets["Module-level let<br/>constants folded at compile time;<br/>other initializers run once, at first read;<br/>FrozenArray and FrozenMap"]
        Loops["for loops, ranges, continue<br/>bounds-checked indexing"]
        Results["Result and ?<br/>wraps into the one variant that holds<br/>the error; @error_conversion into AnyError;<br/>main may return a Result"]
        Strings["String and [T]<br/>built-in UTF-8 String, growable arrays<br/>with builtin methods; f-string format specs<br/>checked at compile time; {x:?} for every type"]
        Pipelines["Lazy pipelines<br/>xs.iter().map(..).filter(..).sum()<br/>one fused loop, no intermediate arrays;<br/>lines() / split() read lazily"]
        Infer --- Enums
        Infer --- Closures
        Infer --- Loops
        Infer --- Results
        Infer --- Strings
        Infer --- Pipelines
        Infer --- InPlace
        Infer --- ModLets

        subgraph CHECKS [" Static checks, every one a diagnostic, never a crash "]
            direction LR
            Effects["Effect obligations<br/>uses / handle"]
            Tasks["Structured concurrency<br/>scope, group (results in spawn order),<br/>spawn, cancelled(), channels, select,<br/>session types (deadlock freedom checked);<br/>what crosses: Send, Share, moves,<br/>frozen classes, pointer rules"]
            Flow["Information flow<br/>secret, oblivious, ct_select"]
            Units["Units of measure<br/>f64 unit(m / s)"]
            Realtime["@noalloc @nopanic<br/>@noblock @realtime<br/>call-graph fixpoint over 8 effects;<br/>runtime calls read from the catalogue"]
            Envelope["Semantic envelopes<br/>@envelope(allocation: none, ...)<br/>package envelope in codira.toml;<br/>unchecked keys rejected"]
            Codegen_ok["Codegen support<br/>honest refusals"]
            Bindings["Binding rules<br/>assigning to a let is an error; module-level<br/>var refused by design; transfer x^;<br/>a record literal needs every field visible;<br/>lost writes to a value receiver,<br/>mut self and var self are errors"]
            RawMem["Raw-memory intrinsics<br/>__intrinsic_load, store, zeroed at T<br/>only for plain data, checked<br/>at every instance"]
            Escape["Escape analysis (ALI)<br/>per-allocation placement, escape summaries;<br/>@region: an escape is a compile error;<br/>string_escape sizes kept format results"]

            %% Landed in 26.12 (they were roadmap nodes at 26.11).
            N8Budget["@budget(alloc, fuel, stack)<br/>proved from a static cost bound<br/>through the call graph; check: runtime<br/>with --enforce-budgets"]
            N8Table["table declarations<br/>typed tables over codira_db: indexes,<br/>composite keys, joins, migrate blocks,<br/>transact"]
            N8Shape["Tensor shapes: T shape(..)<br/>dimension variables, @shape_op rules;<br/>unknown is not a mismatch;<br/>[shapes] strict = true"]
            N8Domain["Memory domains: T domain(..)<br/>host, device, region, secret;<br/>explicit moves"]
            N8Cap["Capability types<br/>@capability, @gated, @mints;<br/>opt-in package mode gates file, clock,<br/>process, env, network, foreign code"]

            Realtime --> Envelope
        end
        Infer --> CHECKS

        subgraph VERIFY [" Contract verification: codira_hir::verify "]
            direction LR
            Contracts["requires / ensures<br/>invariant / decreases / ghost<br/>refinement types, bit-exact;<br/>heap: fields, arrays, old, modifies,<br/>quantifiers, inferred frames;<br/>for-loop invariants; memory regions;<br/>struct @invariant"]
            Synth["?? holes and choose x where p"]
            TestGen["Counterexample to test<br/>codira test, codira query"]
            InferEngine["Invariant inference<br/>Horn clauses over Spacer, Houdini;<br/>quantified candidates, two binders;<br/>certificates mark inferred invariants"]

            %% Roadmap: advanced effects.
            N3["Multi-shot continuations<br/>sample / observe; posterior checks<br/>currently fail"]
            %% On main (early): proof-gated live updates.
            N6["Proof-gated live updates (early)<br/>codira_hir::update + codira_update:<br/>relational prover over integers, bools<br/>and the heap; heap requires, frame axiom;<br/>prover_revision, host-set minimum"]
        end
        Infer --> VERIFY
    end

    SMT["codira_smt<br/>Z3, deterministic rlimit"]
    VERIFY <==>|bit-vector proof obligations| SMT
    CERT["codira_certificate<br/>codira-certificate/2: proofs as SMT-LIB2,<br/>code hashes, inferred envelopes"]
    VERIFY --> CERT
    Envelope --> CERT
    CERT <--> SMT

    %% Type-system checks that landed in 26.12.
    Infer --> N8Budget
    Realtime --- N8Budget
    N8Budget -.->|"check: runtime"| Fuel
    ItemTree --> N8Table
    N8Table -->|expanded to Codira, served by the runtime| DbSvc
    Infer --> N8Shape
    N8Shape -->|"@shape_op rules"| AiSvc
    Infer --> N8Domain
    Flow --- N8Domain
    Infer --> N8Cap
    Envelope --- N8Cap
    N8Cap -.->|"gated services (opt-in mode)"| FsSvc
    N8Cap -.-> NetSvc
    InPlace --> Bindings
    ModLets --> LazyCells
    RawMem -.->|plain data only| Regions
    Contracts --> InferEngine

    %% ---------------------------------------------------------------- 2
    subgraph EIDOS [" 2. Eidos mid-end: codira_mir, codira_egraph, codira_tv "]
        direction TB
        MirLower["mir_lower<br/>HIR to region SSA"] --> MIR["Eidos MIR<br/>typed region SSA, memory states"]
        MIR --> Passes["MIR passes<br/>const_fold, cse, dce, inline,<br/>unroll, simplify, rewrite"]
        Passes --> EGraph["codira_egraph<br/>equality saturation<br/>hard node cap, exact extractor"]
        Rewrite["@rewrite rules<br/>library equations"] -->|admitted only when proven| EGraph
        EGraph --> Fold["eidos_fold<br/>whole-function constant result,<br/>only for effect-free functions"]
        TV["codira_tv<br/>translation validation<br/>counterexamples re-executed"]

        %% Roadmap: make scheduling decisions proof-aware.
        N2["Loop schedules (LLVM hints)<br/>currently blocked by a dependence-safety test"]
        %% Landed in 26.12 behind a flag.
        N1["Cascade in the compiler (--cascade)<br/>uniqueness analysis; a unique object<br/>is released after its binding's last mention;<br/>every other object is traced"]

        Passes <==>|each transform checked| TV
        Rewrite <==>|proof before use| TV
    end
    Mono ==>|"--mode=release"| MirLower
    TV <==> SMT
    Realtime -.->|effect summary gates the fold| Fold
    Effects --> N3
    N3 -.->|posterior obligations| SMT
    N3 -.->|multi-shot continuation frames| EffRT
    Contracts --> N6
    N6 <==>|relational queries| SMT
    N6 -->|"certificate re-checked, then swap"| Reload
    N6 -->|"prototype check per slot"| Loader

    %% Cascade lowering (opt-in) and the unfinished loop schedules.
    Infer --> N1
    N1 -.->|"cascade.new, release_unique"| LLVMGen
    N1 -.->|runtime protocol| Cascade

    Loops --> N2
    N2 -.->|dependence proof before scheduling| TV
    N2 -.->|emit only validated loop hints| LLVMGen


    %% ---------------------------------------------------------------- 3
    subgraph BACKENDS [" 3. Back ends: codira_codegen and friends "]
        direction TB
        LLVMGen["codira_codegen<br/>HIR instance to LLVM IR via inkwell<br/>bounds checks, effects, tasks, fuel,<br/>checked integer division, masked shifts,<br/>saturating float casts, value-struct host wrappers,<br/>ct_select stays a cmov at every -O level;<br/>methods link as module::Type::method, @inline;<br/>in-place arguments by address, lazy-let cells,<br/>trait-object vtables"]
        Fabric["String Fabric<br/>inline append into a buffer the thread owns;<br/>compile-time format plans, digits written in place;<br/>kept results sized to what they hold"]
        Roots["Precise stack roots<br/>frame records only where a reference is live<br/>across a call; one-load back-edge polls;<br/>calls of a function with a record are notail;<br/>a frame without a record is scanned conservatively"]
        FrameAlloc["--frame-alloc (experimental)<br/>non-escaping objects in the stack frame;<br/>@region functions allocate in an arena"]
        Catalogue["codira_abi runtime catalogue<br/>every runtime function: signature, alloc,<br/>panic, block, safepoint, shared state;<br/>read by LLVM, Cranelift and the effects"]
        ArrayAlias["alias classes<br/>TBAA tags for array lengths, elements,<br/>handles, class fields; on by default<br/>(CODIRA_ARRAY_TBAA=0 turns them off)"]
        Targets["codira_target<br/>14 targets held to LLVM data layouts<br/>--target-cpu"]
        Native["[native] C, C++, asm in a package<br/>bitcode linked before optimization;<br/>C++ static constructors and destructors run<br/>(.init_array / .fini_array on ELF)"]
        Image["codira_image<br/>direct PE writer (default on Windows),<br/>ELF opt-in, declines what it cannot model"]
        LLD["codira_lld<br/>in-process LLD (fallback);<br/>macOS libraries ad-hoc signed by LLD"]
        Lib[".codiralib<br/>hot-reloadable shared library;<br/>imported std modules get their own"]
        Exe["codira build --exe<br/>standalone executable"]
        Wasm["wasm32-unknown-unknown<br/>module that imports nothing"]
        PTX["@target(gpu)<br/>NVPTX, launched by codira_gpu"]
        CL["codira_cranelift<br/>codira run --jit, no LLVM, no linker<br/>scalar core and arrays (literals, indexing,<br/>push, for); String, regions, groups, pipelines,<br/>in-place parameters, constants and trait objects<br/>refused by name, run on LLVM"]
        Quantum["codira_quantum<br/>@target(qpu): circuit IR, simulator,<br/>QIR, OpenQASM 2/3"]
        Circuits["codira_circuits<br/>oblivious function to R1CS, Circom,<br/>Groth16 (attest); Verilog (@target(fpga))"]
        Asm["@asm inline assembly<br/>machine memory intrinsics"]
        MTE["--sanitize=memtag (AArch64)<br/>experimental, never run on MTE hardware;<br/>CHERI / Morello targets refused"]
        Funis["funis_* crates (mold fork, MIT)<br/>ELF + Mach-O linker; library mode unfinished,<br/>not used by the compiler yet"]
        Bindgen["codira bindgen<br/>C, Rust, Go, TypeScript, Node-API addons;<br/>bun:ffi calls guarded exports, so a panic<br/>is an exception without an addon"]
        Web["codira build --target web<br/>.wasm, .js and .d.ts for browsers, Node, Bun;<br/>extern js; codira import-ts"]
        Nano["codira_nano<br/>executables of a few KB on x86-64 Linux<br/>when a program needs no runtime"]
        SelfGuard["self-guarded exports<br/>a second entry that a panic or a<br/>failed check returns from; not on Windows"]
        Bun["Bun plugin<br/>import a .code file"]

        Fabric --> LLVMGen
        Roots --> LLVMGen
        FrameAlloc -.-> LLVMGen
        Catalogue --- LLVMGen
        Catalogue --- CL
        LLVMGen --> Targets
        ArrayAlias --> LLVMGen
        Native --> LLVMGen
        Asm --> LLVMGen
        Targets --> Image
        Image --> Lib
        Targets -.->|"declined or other formats"| LLD
        Targets -.->|"planned compiler integration"| Funis
        Funis -.->|"library mode unfinished"| Lib
        Funis -.-> Exe
        LLD --> Lib
        LLD --> Exe
        Targets --> Wasm
        Targets -.-> MTE
        LLVMGen --> PTX
        Lib --> Bindgen
        Lib --> Bun
    end
    Mono ==> LLVMGen
    Escape ==>|placements| FrameAlloc
    Escape -.->|kept or temporary| Fabric
    Fold -.->|constant shortcut| LLVMGen
    Mono ==>|dev JIT| CL
    Infer ==>|"qpu kernels"| Quantum
    Flow ==>|"oblivious subset"| Circuits
    Realtime --- Catalogue

    %% ---------------------------------------------------------------- 4
    subgraph RUNTIME [" 4. Runtime: codira_runtime, codira_memory, codira_healing "]
        direction TB
        Loader["codira_libloader + codira_abi<br/>type info, GUIDs, dispatch table"]
        Reload["Hot reload<br/>relink dispatch table, migrate heap<br/>@renamed, saturating retypes;<br/>world stopped, only with no thread in Codira code;<br/>rollback until commit, probation window;<br/>a method's prototype includes its receiver"]
        Snap["Heap snapshots<br/>save and restore the whole GC heap"]
        Cells["Function-value code cells<br/>repointed on every reload"]
        GC["codira_memory GC<br/>mark-sweep, size-class blocks, stop-the-world;<br/>precise frame roots, conservative elsewhere;<br/>SIGURG preemption of a thread that never polls<br/>(Linux x86-64 and AArch64); reference-free objects<br/>not traced, large heaps marked in parallel"]
        Minor["Minor collections<br/>(off by default, CODIRA_GC_MINOR=1)<br/>no write barrier; the sweep records<br/>old objects that hold references"]
        Policy["Heap policy<br/>finite default limit (50% of available memory),<br/>GOGC-style pacing from Codira allocations,<br/>collect_blocking / request_collection with a<br/>fairness window; controlled OOM exit (102);<br/>Runtime::stats(): heap, pauses p50/p99/max"]
        Relocate["Relocation (opt-in, CODIRA_GC_COMPACT=1)<br/>evacuates sparse blocks chosen from the<br/>sweep's live counts, only when it pays;<br/>anything a stack, root, pin or root region<br/>refers to stays; runs while Cascade is attached"]
        Cascade["Cascade (opt-in)<br/>deferred reference counting, epochs,<br/>bounded cycle collection; compiled code<br/>releases unique objects with --cascade"]
        Arenas["@region arenas<br/>per-thread chunk cache, released at once;<br/>registered as root spans; close-time check<br/>in debug builds"]
        RootRegion["root_region<br/>conservatively scanned words: task-group<br/>results, region chunks"]
        StringRT["String runtime<br/>owner word per buffer (thread pointer);<br/>views, Rust str algorithms, ryu floats"]
        Sched["Fabric scheduler<br/>per-worker deques, work stealing,<br/>blocking-I/O pool, task tree with<br/>cooperative cancellation, group results;<br/>lock-free bounded channel rings"]
        Fibers["Tasks as fibers<br/>(off by default, CODIRA_TASK_FIBERS=1;<br/>Linux x86-64 and AArch64): pinned to<br/>their worker, run-next slot; no migration"]
        LazyCells["Lazy let cells<br/>one initializer run per process; readers wait<br/>(fibers suspend); cycles are panics;<br/>kept across a reload by hash"]
        Regions["Region arenas with quotas<br/>W^X OS pages (std.memory)"]
        EffRT["Effect handlers<br/>resume, abort across frames"]
        Fuel["Fuel metering<br/>--fuel"]
        Heracles["codira_healing (HERACLES)<br/>fault interception (Windows only),<br/>@heal strategies"]

        subgraph SERVICES [" Native services, extern C, generation-checked handles, negative error codes "]
            direction LR
            FsSvc["codira_fs_*<br/>open, read, write, seek,<br/>fsync, rename, sync_dir<br/>(std.fs.fs)"]
            HashSvc["codira_hash_*<br/>SHA-256, SHA-512, BLAKE3<br/>via sha2 / blake3 crates<br/>(std.crypto.hash)"]
            RandSvc["codira_random_*<br/>OS entropy (getrandom),<br/>per-process hash-table key<br/>(std.random.rng, Map's SipHash-1-3)"]
            DbSvc["codira_db_*<br/>open, begin, get, put, delete,<br/>commit (conflict code), checkpoint;<br/>the tables of table declarations<br/>(std/db/db.code)"]
            AiSvc["codira_ai_*<br/>f32 tensors, matmul, add, sub, mul, div,<br/>neg, exp, relu, softmax, transpose, reshape,<br/>sum, mean, max, min, concat, slice,<br/>Linear + MSE + SGD step (std/ai/runtime.code)"]
            NetSvc["codira_net_*, codira_tls_*<br/>TCP, UDP; TLS 1.2 and 1.3 via rustls<br/>(ring), verification always on<br/>(std.net, std.http)"]
            CryptoSvc["codira_aead_*, codira_ed25519_*,<br/>codira_x25519_*, codira_mlkem_*,<br/>codira_mldsa_* (ML-KEM, ML-DSA<br/>unaudited) (std.crypto)"]
            OsSvc["codira_env_*, process, time zones<br/>(std.env, std.process, std.time.date)"]
        end

        Loader --> Reload
        Reload --> GC
        Reload --> Snap
        Reload --> Cells
        Policy --> GC
        Relocate -.-> GC
        Minor -.-> GC
        Cascade -.-> GC
        Cascade -.- Relocate
        Fibers -.-> Sched
        LazyCells --> GC
        RootRegion --> GC
        Arenas --> RootRegion
        Sched --> RootRegion
        Fuel --> Heracles
    end
    Lib ==> Loader
    Exe ==> Loader
    Fabric ==> StringRT
    FrameAlloc ==> Arenas
    Tasks ==> Sched
    LLVMGen ==>|lazy-let slots| LazyCells
    Roots ==>|frame records| GC

    %% ---------------------------------------------------------------- engines
    subgraph ENGINES [" 6. Native engines (pure Rust, no Python, no BLAS) "]
        direction LR
        DbEngine["codira_db<br/>checksummed WAL, MVCC snapshot isolation<br/>(not serializable), atomic checkpoints,<br/>typed tables, add-column migrations;<br/>crash injected at every storage operation"]
        AiEngine["codira_ai<br/>strided tensors, broadcasting, blocked matmul,<br/>tape reverse-mode autodiff (gradient-checked),<br/>attention, transformer block, Adam/AdamW,<br/>INT8 weights, byte-level BPE"]
    end
    DbSvc ==> DbEngine
    AiSvc ==> AiEngine

    %% ---------------------------------------------------------------- quality
    subgraph QUALITY [" 7. Quality "]
        direction LR
        Diff["Differential testing<br/>seeded random programs on LLVM -O2,<br/>LLVM -O0 and Cranelift, arrays included;<br/>frame-alloc and @region differentials"]
        Bench["AURORA benchmark suite (benches/aurora)<br/>Codira vs Rust and C/C++, bootstrap intervals,<br/>heap floor tracked per commit; regression gate<br/>refuses a baseline from another machine"]
        Gates["AURORA gates (TESTING.md)<br/>GC stress with shadow models, fault injection<br/>at every allocation, loom models of the safepoint<br/>protocol, ASan / TSan, fuzzers, soak; gc-modes<br/>with minor collections; cascade; proofs"]
        CI["CI on Linux, Windows and macOS<br/>plus opt-in aurora-gates and aurora-bench<br/>workflows"]
        Contain["Runtime::invoke_contained<br/>a failed call returns its reason<br/>and the process goes on"]
        Services["examples/services: ledger, cache<br/>Load relay: load and injected faults<br/>in segments; no 72-hour run yet"]
        Supply["Supply chain<br/>cargo audit: 1 open advisory<br/>(tracing-subscriber 0.2 via arkworks)"]
    end
    Diff -.->|checks| LLVMGen
    Diff -.->|checks| CL
    Gates -.->|stresses| GC
    Bench -.->|gates| LLVMGen
    CI -.->|runs| Gates
    CI -.->|runs| Bench
    CI -.->|audits| Supply
    DevTools -->|audit| Supply
    Profiles -.->|measured cost model| Superopt

    %% ---------------------------------------------------------------- 8
    subgraph MCODE [" 8. Machine code: codira_ctcheck, codira_mcode, codira_superopt "]
        direction TB
        CTCheck["codira_ctcheck<br/>codira build --check-constant-time:<br/>no secret branch, no variable-time instruction,<br/>no unchecked call, no secret address (x86-64);<br/>x86-64 and AArch64 machine code"]
        MCodeIR["codira_mcode<br/>x86-64 and AArch64 integer instructions,<br/>one semantics run concretely and as Z3 bit-vectors,<br/>checked against the CPU it runs on"]
        Profiles["cost profiles<br/>x86-64 latencies and throughputs measured<br/>on the host; AArch64 from the Neoverse N1<br/>optimization guide, never measured"]
        Superopt["codira_superopt<br/>codira build --superoptimize (experimental):<br/>the integer tail of each function, up to 3 instructions,<br/>proven equal by Z3, patched in place and re-proven;<br/>refuses constant-time code; cached"]
        N7["Superoptimization in loop bodies<br/>extend beyond the integer tail and<br/>cover additional targets"]
        MCodeIR --> Superopt
        Superopt --> N7
        Profiles --> Superopt
    end
    Lib -.->|"oblivious functions"| CTCheck
    Lib -.->|"--superoptimize"| Superopt
    Superopt <==>|"replacement proven"| SMT
    Flow -.->|"constant-time code refused"| Superopt
    N7 -.->|bit-vector equivalence proof| SMT
    N7 -.->|target-specific lowering| Targets
    N7 -.->|loop-region candidates| Passes


    %% ========================================================================
    %% 9. PIETÀ ARCHITECTURE EXTENSION — every node below is a proposal unless
    %% its label explicitly says it extends an existing 26.12 component.
    %% ========================================================================
    subgraph PIETA_SPINE [" 9. Pietà semantic spine: one meaning, many compiler views "]
        direction TB
        Atlas["codira_atlas · PROPOSED<br/>incremental semantic fact graph<br/>stable IDs · dependency graph · source provenance"]
        AtlasFacts["Semantic fact services<br/>type · layout · effects · contracts · alias<br/>escape · ownership · range · shape · ABI"]
        Loom["codira_loom · PROPOSED canonical IR<br/>Value SSA · Memory SSA · Effect tokens<br/>ownership / region facts · proof handles · cost metadata"]
        LoomVerifier["Loom verifier · PROPOSED<br/>dominance · token linearity · memory consistency<br/>ownership-state legality · provenance completeness"]
        AtlasFacts <--> Atlas
        Atlas --> Loom --> LoomVerifier
    end

    subgraph PIETA_VERITAS [" 10. Veritas: proof-carrying compilation "]
        direction LR
        ProofBroker["codira_proof_broker · PROPOSED<br/>SMT · bit-vector · interval · SAT routing"]
        ProofKernel["codira_proof_kernel · PROPOSED<br/>small independent certificate checker"]
        ProofCache["Proof cache · PROPOSED<br/>content-addressed by obligation + assumptions + target"]
        OptReceipt["Optimisation receipt · PROPOSED<br/>preconditions · proof · hashes · target · cost delta"]
        ProofBroker --> ProofKernel --> OptReceipt
        ProofCache <--> ProofBroker
    end

    subgraph PIETA_AURORA [" 11. Aurora + Eidos: optimisation with a reason "]
        direction LR
        Aurora["codira_aurora · PROPOSED<br/>hardware cost model + profile-guided optimisation<br/>latency · code size · allocations · compile-time budget"]
        LoopIntel["Loop intelligence · PROPOSED<br/>dependence proofs · interchange · fusion / fission<br/>tiling · vectorisation · reductions · parallel schedules"]
        GuardedSpec["Guarded specialisation · PROPOSED<br/>profile-guided versions + guards + baseline fallback"]
        PassContracts["Pass contracts · PROPOSED<br/>each pass declares effects read / written<br/>memory lanes changed · proof obligation · fallback"]
        Aurora --> LoopIntel --> GuardedSpec
        PassContracts --> Passes
    end

    subgraph PIETA_AEGIS [" 12. Aegis: evidence-driven memory architecture "]
        direction TB
        Aegis["codira_aegis · PROPOSED<br/>ownership lattice + allocation planner"]
        Ownership["Ownership states<br/>unique · shared · borrowed · frozen · pinned · unknown"]
        Allocate["Allocation decision<br/>one authoritative reclamation protocol per allocation"]
        FramePath["Frame / stack path<br/>proven non-escape + frame-bounded lifetime"]
        RegionPath["Region path<br/>bounded scope + quota + bulk close"]
        CascadePath["Cascade path<br/>compiler retain / release insertion<br/>epoch reclamation + bounded cycle collection"]
        TracePath["Tracing fallback<br/>unknown / opaque / untracked graphs<br/>precise roots; conservative native boundary"]
        PinnedPath["Pinned / FFI path<br/>generation-checked handles + explicit pin scope"]
        CompactPolicy["Relocation eligibility<br/>only with precise references or handles<br/>unknown raw pointers remain pinned"]
        Aegis --> Ownership --> Allocate
        Allocate --> FramePath
        Allocate --> RegionPath
        Allocate --> CascadePath
        Allocate --> TracePath
        Allocate --> PinnedPath
        TracePath --> CompactPolicy
        PinnedPath --> CompactPolicy
    end

    subgraph PIETA_FABRIC [" 13. Fabric: coherent heterogeneous execution "]
        direction LR
        PietaFabric["codira_fabric · PROPOSED<br/>target-independent Kernel IR<br/>memory spaces · launch graph · dependencies"]
        Placement["Target placement planner · PROPOSED<br/>capabilities · shape · locality · transfer cost<br/>latency / throughput / determinism constraints"]
        Transfer["Explicit transfer graph · PROPOSED<br/>DMA / copy nodes · async fences · overlap proofs"]
        CpuExec["CPU execution<br/>LLVM · Cranelift · native"]
        GpuExec["GPU execution<br/>PTX + future target back ends"]
        QpuExec["QPU execution<br/>QIR · OpenQASM · sampling effects"]
        FpgaExec["FPGA execution<br/>Verilog / R1CS routes"]
        WasmExec["WASM / sandboxed execution"]
        PietaFabric --> Placement --> Transfer
        Transfer --> CpuExec
        Transfer --> GpuExec
        Transfer --> QpuExec
        Transfer --> FpgaExec
        Transfer --> WasmExec
    end

    subgraph PIETA_DX [" 14. Developer experience: make compiler intelligence visible "]
        direction LR
        Lens["codira_lens · PROPOSED<br/>IDE + terminal pipeline explorer<br/>source ↔ CST ↔ HIR ↔ Loom ↔ native code"]
        Explain["codira explain / why · PROPOSED<br/>why not inline / vectorise / stack-allocate?<br/>show failed obligation + safe remedy"]
        Forge["codira_forge · PROPOSED<br/>hermetic builds · lockfiles · content-addressed cache<br/>verified remote cache · signed provenance"]
        Chronicle["codira_chronicle · PROPOSED<br/>trace + deterministic replay<br/>seed · inputs · schedule · build hash"]
        Lens --> Explain
    end

    subgraph PIETA_PHOENIX [" 15. Phoenix: transactional hot updates "]
        direction LR
        Phoenix["codira_phoenix · PROPOSED<br/>prepare → prove compatibility → quiesce<br/>migrate state → swap dispatch epoch → health-check"]
        Rollback["Rollback / abort path<br/>retain old dispatch + state snapshot until commit"]
        Phoenix --> Rollback
    end

    subgraph PIETA_QUALITY [" 16. Pietà validation and observability "]
        direction LR
        Property["Property + metamorphic testing · PROPOSED<br/>generated programs + shrinking"]
        FuzzIR["Grammar / IR / ABI / certificate fuzzers · PROPOSED"]
        ModelCheck["Concurrency model checks · PROPOSED<br/>safepoints · cancellation · epochs · barriers"]
        ShadowHeap["Shadow heap mode · PROPOSED<br/>compare Cascade + tracing against reference model"]
        Deterministic["Deterministic scheduler mode · PROPOSED<br/>replayable task ordering in tests"]
        Telemetry["Unified runtime telemetry · PROPOSED<br/>allocations · GC pauses · task events · cache misses"]
    end

    %% Semantic spine replaces direct HIR-to-MIR knowledge gradually.
    Infer -.-> Atlas
    Mono -.-> Atlas
    Escape -.-> AtlasFacts
    Effects -.-> AtlasFacts
    Contracts -.-> AtlasFacts
    Envelope -.-> AtlasFacts
    N8Budget -.-> AtlasFacts
    N8Shape -.-> AtlasFacts
    N8Cap -.-> AtlasFacts
    Atlas -.->|future canonical lowering route| Loom
    Loom -.->|future Eidos input| MirLower
    MIR -.->|export memory / effect facts| Loom
    LoomVerifier -.->|reject malformed or inconsistent IR| TV

    %% Proof system is a shared service, not a box attached only to contracts.
    SMT <--> ProofBroker
    CERT --> ProofKernel
    TV <--> ProofBroker
    Contracts -.-> ProofBroker
    Envelope -.-> ProofBroker
    Superopt -.-> ProofBroker
    N6 -.-> ProofBroker
    LoopIntel -.-> ProofBroker
    Passes -.-> PassContracts
    PassContracts -.->|proof obligation per transform| ProofBroker
    OptReceipt -.-> CERT
    OptReceipt -.-> Lens
    ProofCache -.-> CERT

    %% Aurora feeds optimisation and memory policy from measured evidence.
    Bench -.-> Aurora
    Profiles -.-> Aurora
    CI -.->|reproducible profile and benchmark manifests| Aurora
    Aurora -.->|target-aware extraction cost| EGraph
    Aurora -.->|bounded candidate ranking| Superopt
    Aurora -.->|compaction only when net benefit is positive| Relocate
    LoopIntel -.->|dependence-proven loop transformations| TV
    LoopIntel -.->|validated loop lowering| LLVMGen
    GuardedSpec -.->|guarded machine versions| LLVMGen

    %% Aegis consumes facts and selects exactly one memory protocol per site.
    Escape -.-> Aegis
    N1 -.->|compiler retain / release lowering| CascadePath
    Aegis -.->|frame placement| FrameAlloc
    Aegis -.->|region placement| Arenas
    Aegis -.->|tracked shared ownership| Cascade
    Aegis -.->|unknown / cyclic fallback| GC
    CompactPolicy -.->|eligibility gate| Relocate
    N8Domain -.-> Aegis
    N8Cap -.-> PinnedPath
    Roots -.->|precise-root metadata| TracePath
    RootRegion -.->|registered conservative boundary| TracePath
    Relocate -.-> CompactPolicy

    %% Fabric routes existing back ends without pretending transfers are free.
    Loom -.-> PietaFabric
    Targets -.-> Placement
    Placement -.-> LLVMGen
    Placement -.-> CL
    Placement -.-> PTX
    Placement -.-> Quantum
    Placement -.-> Circuits
    Placement -.-> Wasm
    Transfer -.-> Sched
    N8Shape -.->|shape constraints| Placement
    N8Budget -.->|resource budgets| Placement
    Realtime -.->|real-time constraints| Placement
    Flow -.->|constant-time restrictions| Placement

    %% Developer tools share the compiler's actual semantic and runtime facts.
    CLI --> Lens
    LSP -.-> Lens
    Daemon -.-> Lens
    Lens -.-> Atlas
    Lens -.-> Loom
    Lens -.-> Passes
    Explain -.-> Escape
    Explain -.-> OptReceipt
    Explain -.-> ProofBroker
    Forge -.-> Daemon
    Forge -.-> CI
    Forge -.-> Supply
    Chronicle -.-> Sched
    Chronicle -.-> Telemetry
    Chronicle -.-> Diff
    Telemetry -.-> Aurora

    %% Transactional live update extends, rather than bypasses, current loader.
    N6 -.-> Phoenix
    Phoenix -.-> Loader
    Phoenix -.-> Reload
    Phoenix -.-> CERT
    Phoenix -.-> Rollback

    %% Validation feeds the compiler/runtime continuously.
    Property -.-> Infer
    Property -.-> Passes
    FuzzIR -.-> Parse
    FuzzIR -.-> LoomVerifier
    FuzzIR -.-> CERT
    ModelCheck -.-> Sched
    ModelCheck -.-> GC
    ShadowHeap -.-> Cascade
    ShadowHeap -.-> GC
    Deterministic -.-> Sched
    Chronicle -.-> Deterministic
    Telemetry -.-> Policy
    Telemetry -.-> Bench

    classDef frontend fill:#1e293b,stroke:#38bdf8,color:#f8fafc,stroke-width:2px;
    classDef mid fill:#172554,stroke:#60a5fa,color:#f8fafc,stroke-width:2px;
    classDef backend fill:#064e3b,stroke:#34d399,color:#f8fafc,stroke-width:2px;
    classDef runtime fill:#3b0764,stroke:#c084fc,color:#f8fafc,stroke-width:2px;
    classDef tools fill:#422006,stroke:#fbbf24,color:#f8fafc,stroke-width:2px;
    classDef engines fill:#0c4a6e,stroke:#22d3ee,color:#f8fafc,stroke-width:2px;
    classDef quality fill:#1c1917,stroke:#a8a29e,color:#f8fafc,stroke-width:2px;
    classDef mcode fill:#3f1d1d,stroke:#f87171,color:#f8fafc,stroke-width:2px;
    classDef inner fill:#0f172a,stroke:#64748b,color:#f8fafc,stroke-width:1px;
    classDef smt fill:#581c87,stroke:#e879f9,color:#f8fafc,stroke-width:2px;
    classDef next fill:#1f2937,stroke:#9ca3af,color:#e5e7eb,stroke-width:1.5px,stroke-dasharray:5 5;
    classDef legend fill:#0f172a,stroke:#94a3b8,color:#f8fafc,stroke-width:1px;
    classDef added fill:#1f2937,stroke:#f59e0b,color:#fef3c7,stroke-width:3px;
    classDef wip fill:#111827,stroke:#9ca3af,color:#d1d5db,stroke-width:2px,stroke-dasharray:5 5;
    classDef addedwip fill:#111827,stroke:#f59e0b,color:#fef3c7,stroke-width:3px,stroke-dasharray:5 5;
    classDef old fill:#1f2937,stroke:#64748b,color:#f1f5f9,stroke-width:1px;

    class FRONTEND frontend;
    class EIDOS mid;
    class BACKENDS backend;
    class RUNTIME runtime;
    class TOOLS tools;
    class ENGINES engines;
    class QUALITY quality;
    class MCODE mcode;
    class CHECKS,VERIFY,SERVICES inner;
    class SMT,TV smt;
    class LEGEND legend;
    class L1 old;
    class L3 wip;
    class L4 next;
    class L5 addedwip;
    class StdLib,Tasks,Bindgen,Web,Nano,Contain,CI added;
    class SelfGuard,Services addedwip;
    class L6 pieta;
    class N2,N3,N7 next;
    class MTE,Funis,Ueval,Superopt,Profiles wip;
    class FrameAlloc,Relocate,Cascade,N1,N6,N8Cap,Minor,Fibers,ProofOps wip;
    classDef pieta fill:#241b3c,stroke:#bd9bff,color:#f6f0ff,stroke-width:2px,stroke-dasharray:6 4;
    class Atlas,AtlasFacts,Loom,LoomVerifier,ProofBroker,ProofKernel,ProofCache,OptReceipt,Aurora,LoopIntel,GuardedSpec,PassContracts,Aegis,Ownership,Allocate,FramePath,RegionPath,CascadePath,TracePath,PinnedPath,CompactPolicy,PietaFabric,Placement,Transfer,CpuExec,GpuExec,QpuExec,FpgaExec,WasmExec,Lens,Explain,Forge,Chronicle,Phoenix,Rollback,Property,FuzzIR,ModelCheck,ShadowHeap,Deterministic,Telemetry pieta;
    linkStyle default stroke:#94a3b8,stroke-width:1.5px;
```

## Example

<!-- inline HTML is intentionally used to add the id. This allows retrieval of the HTML -->
<pre language="codira">
<code id="code-sample">// A contract the compiler proves with Z3: no runtime check is emitted.
func clamp(x: i64, lo: i64, hi: i64) -&gt; i64
    requires lo &lt;= hi
    ensures lo &lt;= result &amp;&amp; result &lt;= hi
{
    if x &lt; lo { lo } else if x &gt; hi { hi } else { x }
}

// Units of measure are checked at compile time and erased.
type Speed = f64 unit(m / s);

func speed(d: f64 unit(m), t: f64 unit(s)) -&gt; Speed {
    d / t
}

// Structured concurrency: every spawned task is joined before `scope` ends.
func square(jobs: Channel[i64], results: Channel[i64]) {
    let x = &lt;-jobs
    results &lt;- x * x
}

public func sum_of_squares(n: i64) -&gt; i64 {
    scope {
        let jobs = channel(64)
        let results = channel(64)
        for _ in 0..n { spawn square(jobs, results) }
        for i in 0..n { jobs &lt;- i }
        var sum = 0
        for _ in 0..n { sum += &lt;-results }
        sum
    }
}

// Proven allocation-, panic- and block-free, with bounded loops.
@realtime
func triangle(n: i64) -&gt; i64 {
    var total = 0
    for i in 0..n { total += i }
    total
}

public func main() -&gt; i64 {
    let v = speed(100.0, 8.0)
    clamp(sum_of_squares(10) + triangle(4), 0, 1000)
}</code>
</pre>


## Building from Source

Make sure you have the following dependencies installed on your machine:

* Rust (the version pinned in `rust-toolchain`; `rustup` picks it up
  automatically)
* LLVM 22.1 (a full dev distribution with `llvm-config` and the LLD static
  libraries). Codira reaches it through `llvm-sys` 221, so point
  `LLVM_SYS_221_PREFIX` at its install root, the directory whose `bin` holds
  `llvm-config`:
  * Debian/Ubuntu: `sudo bash scripts/install-llvm.sh` installs LLVM 22 from
    apt.llvm.org; then `export LLVM_SYS_221_PREFIX=/usr/lib/llvm-22`.
  * macOS: `brew install llvm@22`; then
    `export LLVM_SYS_221_PREFIX="$(brew --prefix llvm@22)"`.
  * Windows: extract the LLVM project's
    `clang+llvm-22.1.8-x86_64-pc-windows-msvc.tar.xz` release archive (for
    example to `C:\llvm22`) and set `LLVM_SYS_221_PREFIX` to that directory,
    or build LLVM 22.1 with MLIR and LLD from source with
    `pwsh build-llvm/build.ps1 -InstallDir C:\llvm22\built`.
* Z3 (`libz3` -- used by `codira_smt` for refinement-type checking and
  translation validation). Set `Z3_LIB_DIR` to the directory containing
  `libz3.so` (`libz3.lib` on Windows), or `Z3_ROOT` to a Z3 install prefix.
  On Debian/Ubuntu, `sudo apt install libz3-dev` puts it in the multiarch
  library directory, e.g. `/usr/lib/x86_64-linux-gnu`. On Windows,
  `choco install z3` needs neither variable: Chocolatey's install location is
  searched by default.

Clone the source code:

```bash
git clone https://github.com/theomnira/codira.git
cd codira
```

The doc tests in `crates/codira/tests/book.rs` are generated from the mdbook
in `book/`, which is not part of the repository. Without it the build prints a
warning and skips them.

Use `cargo` to build a release version

```bash
cargo build --release
```

## Language server

Codira contains support for the lsp protocol, start the executable using:

```bash
codira language-server
```

Alternatively, you can install editor-specific extensions.

## Funis

[`crates/funis*`](crates/funis/) is Codira's linker, forked from
[mold](https://github.com/rui314/mold) (MIT licensed, by Rui Ueyama) for the way
Codira links: a Codira library is a few kilobytes, so the cost is fixed overhead
rather than volume. It is part of the Codira workspace (`funis`, `funis_common`,
`funis_elf`, `funis_macho` and one crate per supported target) and keeps mold's
MIT licence; see [`crates/funis/README.md`](crates/funis/README.md) and
[`crates/funis/NOTICE`](crates/funis/NOTICE) for what it is, what has changed
from mold, and what is still only a goal.

## Strings: measured against Rust

`String` (see "Strings" in `agents/USING_CODIRA.md`) against Rust's
`String` on the same algorithms. The programs are now the `strings`
workload of the AURORA benchmark suite, `benches/aurora/strings/`:
`src/mod.code` (Codira), `strings.rs` (Rust) and `strings.cpp` (C++), one
kernel per process, each printing its elapsed nanoseconds and a check
value; the check values are equal for every kernel. The table below was
measured with the earlier programs (the names are now `append_short`,
`append_numbers`, `split_lines`, `lines_lazy`, `split_lazy_count`,
`find_10mb`, `parse_i64`); `benches/aurora/RESULTS.md` has current numbers
with confidence intervals.

| benchmark | before String Fabric | Codira | Rust | Codira / Rust |
|---|---:|---:|---:|---:|
| `concat_1m_short`: 1M appends of `"word "` (`s += ..` / `push_str`) | 17.3 ms | 7.5 ms | 5.3 ms | 1.42x |
| `concat_1m_numbers`: 1M appends of `i.to_string()` and `"\n"` | 112.6 ms | 12.0 ms | 26.1 ms | 0.46x |
| `split_10mb_lines`: `lines()` of a 10.5 MB text (205,600 lines, views) | 10.3 ms | 6.5 ms | 5.7 ms | 1.15x |
| `lines_10mb_lazy`: `for line in text.lines()`, bytes summed | -- | 2.3 ms | 4.2 ms | 0.56x |
| `split_10mb_lazy_count`: `split(",").filter(len > 3).count()` | -- | 16.3 ms | 22.1 ms | 0.74x |
| `find_10mb`: `find("needle")` at the end of 10 MB of `"ab"` | 1.8 ms | 1.4 ms | 1.7 ms | 0.80x |
| `parse_1m_i64`: `parse_i64()` of 1M decimal fields, summed | 11.5 ms | 6.8 ms | 6.5 ms | 1.05x |

Medians of 11 alternating runs, on one machine: Intel Xeon @ 2.10 GHz (4
vCPUs, AVX2 and AVX-512), 16 GB, Linux 6.18; Rust 1.97.1. The machine was
shared with other builds (load average 4 to 5), so single runs vary by up
to 30%. Codira: the program built with `codira build -O 3` and run by
a host (now `benches/aurora/host`; the runtime in release mode, so its string
functions are optimized as in a release `codira`); Rust: `rustc -C
opt-level=3 strings.rs`. Both for the default x86-64 target. (Rust's lazy
split uses a `char` pattern, `split(',')`, its fastest.)

What the numbers say:

- **An append with room is inline**: a check of the buffer's owner word
  against the thread pointer, of the fill and of the room, a copy and a
  plain store of the fill (see "String Fabric" in `agents/USING_CODIRA.md`
  for why no atomic is needed). Most of what is left of the 1.4x is
  memory: nothing is collected during the run, so every buffer is fresh
  memory (Rust's time on 100 strings of 10,000 appends rises from 2.7 ms
  to 5.1 ms when its strings are leaked instead of freed; Codira's is
  6.5 ms), and each doubling copies into a new GC buffer, where Rust's
  `realloc` of a large block remaps pages.
- **Numbers are written into the destination** (`concat_1m_numbers`): the
  digits go into the string's buffer; Rust's `i.to_string()` allocates a
  temporary `String` first.
- **Lazy `lines()`/`split()`** find each piece with `memchr` and make a
  view; the eager `lines()` counts the lines, then fills the `[String]`.
- **Search and parsing** run Rust's own code (`str::find`, `i64::from_str`
  inside the runtime), so they are at parity.
- Not measured: memory use, and GC pause times while strings are built.

To run them:

```bash
cargo build --release -p codira
python3 scripts/bench.py --only strings.
```

## Licence

Codira is licensed under the
[GNU Affero General Public License, version 3](LICENSE) (AGPL-3.0-only), with
a [runtime exception](RUNTIME-EXCEPTION.md): programs written in Codira, and
programs that host or call Codira code, may use a licence of your choice.
Changes to the compiler, the runtime and the standard library themselves stay
under the AGPL. [NOTICE](NOTICE) lists the third-party work it
contains, among it Mun, which Codira began from, and Funis, which stays MIT.
