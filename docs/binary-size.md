<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: December 21, 2026

Functionality: A measured audit of the size of Codira's release artifacts:
what is in them, by section and by crate, and a reduction plan with the
measured or estimated gain of each step.
-->

# Binary size audit

## Where it stands

Steps 1 and 2 of the plan below are done (December 30, 2026; x86-64 Linux,
LLVM 22, `cargo build --release -p codira -p codira_runtime_capi`):

| Artifact | Before | Launcher split | Split and release profile | Change |
|---|---:|---:|---:|---:|
| hello-world `--exe` | 28.4 MB | 7.1 MB | 4.69 MB | -83% |
| `codira-launcher` | 28.4 MB | 7.1 MB | 4.68 MB | -83% |
| `libcodira_runtime.so` | 8.7 MB | | 5.69 MB | -35% |
| `codira` (CLI) | 131.7 MB | | 105.8 MB | -20% |

- The launcher's code is in `crates/codira_launcher`, which depends on the
  runtime and not on the compiler. An executable no longer needs `libstdc++`
  or `libffi` on the machine it runs on; both came with LLVM.
- The release profile is `lto = "fat"`, `codegen-units = 1`,
  `strip = "symbols"`. A panic's backtrace in a release build therefore has
  no function names. `panic = "abort"` is not set: the runtime's database,
  file and AI services and the language server recover from panics with
  `catch_unwind`.
- `scripts/size_budget.py` holds a limit for each artifact and runs in the
  release workflow. A test (`crates/codira/tests/exe.rs`) fails if the
  launcher contains LLVM.

### Programs that do not need the runtime

On x86-64 Linux, `codira build --exe` first tries to build the program without
the launcher (December 30, 2026): one static executable, made of the program's
machine code and the functions it calls from a tiny runtime
(`crates/codira_nano`, raw system calls, no C library).

| Program | Executable |
|---|---:|
| hello world | 2,704 bytes |
| `main` returning a `Result`, with an error message | 3,168 bytes |
| integer division with its panic report | 3,600 bytes |
| `examples/hello` (prints floats) | 20,728 bytes |

The dispatch table becomes a constant, so the optimizer sees through it, and
what the optimized program still calls decides. When all of it is in the tiny
runtime, the program is linked with that. When something is not -- an
allocation on the garbage-collected heap (`String`, arrays, classes, closures),
a task, a file -- the executable carries the full runtime as before and the
build prints the reason. Two things to know:

- `--frame-alloc` moves arrays and class instances that never leave their
  function to the stack, and so lets more programs qualify. It is experimental.
- A stack overflow in a small executable ends it with `SIGSEGV` and no message.

`--full-runtime` always carries the runtime. `--fuel`, `--enforce-budgets`,
`--certify`, `--check-constant-time`, `--superoptimize` and `--sanitize` imply
it. `crates/codira/tests/exe.rs` compares output, error output and exit status
of the two kinds, and `crates/codira/tests/differential.rs` runs its random
programs as executables too.

### The full runtime

What is left in the launcher is the runtime with every service in it (TLS,
cryptography, database, time zones, AI), whether or not the program uses
them. Step 3 is the next one, and the one an executable under 1 MB depends on.

The rest of this page is the audit from before those steps.

Release build (`cargo build --release -p codira -p codira_runtime_capi`, the
workspace's release profile: no strip, no LTO, default codegen units,
unwinding) of main at `27afead056`, x86-64 Linux, LLVM 22. `size -A` for the
sections, `nm -S -C` for the symbols. A symbol is attributed to the first
path segment of its demangled name (`core::`, `rustls::`, `llvm::`, ...);
C and C++ symbols that carry no crate name (`c/c++:` rows) are counted
under their first word. The attribution covers symbols (text and data), not
unwind tables or relocations, so the crate sums are lower than the file.

## The four artifacts

| Artifact | File | Stripped | `.text` | `.rodata` | `.eh_frame` + `.gcc_except_table` | `.rela.dyn` |
|---|---:|---:|---:|---:|---:|---:|
| `codira` (CLI) | 131.7 MB | 110.3 MB | 62.4 MB | 35.4 MB | 6.5 MB | 3.2 MB |
| `codira-launcher` | 28.4 MB | 23.0 MB | 11.3 MB | 8.2 MB | 2.2 MB | 0.65 MB |
| hello-world `--exe` | 28.4 MB | 23.0 MB | the launcher's | | | |
| `libcodira_runtime.so` | 8.7 MB | 6.6 MB | 4.9 MB | 0.6 MB | 0.5 MB | |

A hello-world executable (`codira build --exe`) is the launcher plus the
package: 28,365,393 bytes against the launcher's 28,353,440, so the program
itself is 12 KB. Everything else is the launcher.

## Where the bytes are

**`codira` CLI** (96.1 MB of attributed symbols): `llvm::` 43.5 MB (45%), C and
C++ without a crate name 13.6 MB (14%, mostly LLVM's generated tables:
`MatchTable` 1.6 MB, `IntrinsicName` 0.5 MB, static initialisers 0.5 MB),
`core` 3.0 MB, `codira_hir` 2.4 MB, `std` 2.3 MB, `alloc` 1.8 MB,
Cranelift (`cranelift_assembler_x64` 1.6 MB, `cranelift_codegen` 1.5 MB),
`salsa` 1.3 MB, `codira_codegen` 0.9 MB, `rustls` 0.45 MB, `iced_x86`
0.36 MB, `toml_edit` 0.3 MB, `serde_json` 0.27 MB, `ark_ff` 0.25 MB. The
symbol table and string table are 21.4 MB of the 131.7 MB file.

**`codira-launcher`** (19.4 MB attributed): `llvm::` 11.3 MB (58%), C/C++
tables and initialisers about 2.5 MB, then the runtime's own dependencies
(`std`, `core`, `rustls`, `codira_runtime`, `alloc`, `ring`,
`codira_memory`, `codira_db`, ...). The linker map shows why: of 30.7 MB of
input sections, `libllvm_sys.rlib` is 16.1 MB (52.6%), 1.9 MB more is
LLVM objects, and `libcodira_runtime.rlib` is 1.5 MB. **A program launcher
that only loads a library carries the whole code generator.**

**`libcodira_runtime.so`** (5.2 MB attributed): `core` 0.76 MB, `rustls` 0.45
MB, `codira_runtime` 0.42 MB, `alloc` 0.40 MB, `codira_memory` 0.26 MB,
`std` 0.22 MB, `ring` (C and Rust) 0.48 MB, `toml_edit` 0.17 MB,
`codira_update` 0.12 MB, `codira_db` 0.11 MB, `hashbrown` 0.11 MB,
`curve25519_dalek` 0.09 MB, `ml_kem` 0.07 MB, `jiff` 0.07 MB, `codira_ai`
0.06 MB, `ml_dsa` 0.06 MB. The garbage collector (`codira_memory`) is 5%; TLS,
certificates, TOML, the updater, the database, the AI client and the
post-quantum crypto are about 35%.

## Why the launcher contains LLVM

`codira-launcher` is a `[[bin]]` of the `codira` package and calls
`codira::ops::exe::run_embedded`. That function lives in the package's
library, which is one crate and, in a release build, a few object files.
Linking pulls an archive member in when any symbol it defines is referenced;
the library's object file references LLVM (the compile and build commands are
in the same crate), so every LLVM member it names is pulled in, and
`--gc-sections` only drops code afterwards, not members, so the static
initialisers and tables stay. Putting the launcher's code in a crate that
does not depend on the code generator removes the references.

To measure what a launcher needs, a stand-alone binary was built that depends
only on `codira_runtime`, loads a library, and calls its `main`:

| Build of that binary | Size |
|---|---:|
| release profile of the workspace | 6.79 MB |
| the same, stripped | 5.24 MB |
| `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip` | 4.21 MB |
| the same with `opt-level = "s"` | 3.20 MB |

That is 28.4 MB to 6.8 MB (-76%) by splitting the launcher out, with no
other change; 4.2 MB with the profile changes (-85%).

## Reduction plan, in order of gain

1. **Done. Split the launcher from the `codira` library** (measured, 28.4 to 6.8 MB
   for every `--exe`). Move `exe::run_embedded`, payload unpacking and the
   heap settings it needs into a small crate that depends on
   `codira_runtime` and `codira_project` only, and make `codira-launcher` a
   binary of that crate. The CLI keeps `ops::exe::bundle`, which only reads
   the launcher's bytes. Risk: low; the payload format does not change.
2. **Done, without `panic = "abort"` and `opt-level = "s"`. Release profile
   for shipped artifacts** (measured on the launcher stand-in,
   6.8 to 4.2 MB; the CLI's strip alone is 131.7 to 110.3 MB, -16%).
   `strip = "symbols"` is free. `lto = "fat"` with `codegen-units = 1` costs
   build time. `panic = "abort"` needs a check first: the runtime's tasks and
   host calls may rely on unwinding (`catch_unwind`); do not enable it until
   that is shown not to be so. `opt-level = "s"` (4.2 to 3.2 MB) should be
   applied per package, not to `codira_memory` and the runtime's hot paths,
   whose speed is measured by AURORA.
3. **Feature-gate the runtime's optional parts** (estimated -1.5 to -2 MB of
   `.text` in `libcodira_runtime.so` and the launcher, 30% of the runtime):
   `rustls`, `ring`, `webpki-roots`, `rustls-native-certs` (about 1.2 MB with
   the C parts of `ring`), `codira_update` and `toml_edit`, `codira_db`,
   `codira_ai`, `ml-kem`, `ml-dsa`, `curve25519-dalek`. A program that does
   not call a networking, update, database or AI function should not carry
   them; the features would be on in the CLI and in the default runtime
   library, and off in the launcher unless the package's manifest asks.
4. **Shrink LLVM in the CLI** (estimated, not measured: 43 MB of `llvm::` plus
   13.6 MB of tables). Link only the LLVM components and targets the
   compiler uses (the targets it can emit for, not every backend in the
   distribution's static libraries), and check whether the Cranelift backend
   (3.1 MB with its assembler) and `iced_x86` (0.4 MB) both need to ship.
   This needs a build of LLVM with fewer targets; the gain is measured by
   re-linking, so it is last.
5. **Stop shipping the symbol table and unwind data where not needed**: the CLI's
   `.symtab` and `.strtab` are 21.4 MB; `.eh_frame` 5.4 MB and
   `.gcc_except_table` 1.1 MB would go with `panic = "abort"` in the
   launcher only if the C++ code in it is also built without exceptions
   (it is not, so this one is for the launcher stand-in only).

## Not measured here

Debug-info size (the release profile has none), compressed distribution size,
the effect of `opt-level = "s"` on AURORA kernels, and whether `panic =
"abort"` is safe for the runtime. Each of the gains above marked "measured"
is for the stand-alone launcher stand-in or for `strip`; the others are
estimates from the symbol sizes.
