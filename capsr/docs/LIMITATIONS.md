<!--
Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Known limitations of the CAPSR prototype and the kernel caveats that affect it.
-->

# CAPSR limitations and kernel caveats

This is the honest list of what the prototype does not do, where it is weaker
than it looks, and which kernel behaviour it depends on. SPEC.md S12 is the
requirement-by-requirement status table; this file explains the gaps.

## Status

This is a working prototype, not a production component. It builds, its
tests pass and `capsr-verify all` passes on the reference machine (see
README.md, Measured results). It has **not** had an independent security
review: the broker protocol, the loader's handling of hostile manifests and
the side-channel analysis in SPEC.md S7 were written and tested by their
author only. Treat the threat model as a design, not as an assurance. Do not
expose the broker socket to untrusted users before such a review.

## Scope

* **No Codira integration yet.** The runtimes are a mock (`rt/`): a C core
  plus versioned shims. The plan for the real compiler, launcher and runtime
  crates is SPEC.md S13; none of it is implemented.
* **Foreign code (Bun / JS) rules are design only.** SPEC.md S8 states that
  shared pages never contain or call foreign code and that foreign runtimes
  run behind an unsafe FFI bridge or in an IPC/worker process that loads
  privately (R8.2). The prototype has no foreign runtime, so nothing enforces
  or tests this beyond the core's build rules (freestanding, no imports).
* **x86_64 and 4 KiB pages only.** `rt/build.sh` and the loader refuse other
  architectures and page sizes. The ARM64 port (16K/64K map units,
  instruction-cache maintenance after hot patching, BTI/PAC landing pads, a
  different thunk encoding) is specified in SPEC.md S11 but not written.
  The x86-isms are listed in SPEC.md S11.5.
* **Not implemented:** page garbage collection, pinning and store
  generations (S5.5); perf maps or debugger integration for shared pages
  (S5.7; only `base` and `build_id` are reported, and the `.debug` files carry
  DWARF); seccomp or namespace profiles (S7.4); a broker serving several
  pools at once (one broker per pool); 2 MiB huge-page backing (S4.10); the
  `sha256` hash option (only `blake3-256`); an automated check that the core
  jump table stays append-only across releases (review rule only).

## Memory and performance

* **The whole store is resident.** The broker's memfd is shmem: every unique
  page of every packed version stays in RAM (or swap) for as long as the
  broker runs, whether or not a process maps it. In the 1 GiB big-binary run
  the system's Shmem grew by 1126 MiB. Sharing pays off only when several
  versions actually run.
* **Startup is a little slower, not faster.** A capsr load adds a broker
  connect and page verification; on the reference machine that was about
  0.2 to 0.5 ms per process over a naive load (see README "Measured
  results"). The gain is memory.
* **Store updates are a new generation.** `F_SEAL_GROW` stops a running
  memfd from growing, so adding a version means packing a new store and
  starting a new broker.
* **The VMA estimate is conservative.** The loader budgets 2 VMAs per shared
  extent; a fragmented image whose extents tile its range used about 1 per
  extent (4204 VMAs for 4201 extents). The default budget of 4096 per image
  therefore falls back earlier than necessary. It is tunable with
  `--vma-budget`.
* **Relocations are inlined in the manifest** as `[offset, addend]` pairs.
  An image with millions of relocations would make `manifest.json` large;
  the GB-scale test images carry almost none.
* **Bench numbers are process wall times** of a few milliseconds, dominated
  by `exec`, and move with machine load (two runs on the reference machine
  differed by a factor of about 2.5). Page counts are stable; differences
  below about 1 ms are noise.

## Security and trust

* **Only `--verify full` is safe against a tampering broker.** `sample` and
  `none` skip hashing some or all shared pages. With a deliberately
  corrupted store page that the sample missed, `--verify sample` crashed with
  SIGILL in 3 of 6 runs and `--verify none` crashed. `full` is the default
  and is what the fallback checks use (SPEC S7.5 residual risk).
* **The manifest is trusted as packer output.** The loader checks that every
  shared page matches `store.hashes` and the Merkle root, and that segments,
  relocations and the entry point match the ELF file's own headers. It does
  not check that store page X holds the canonical bytes of file page Y,
  because that would mean reading the whole file at load time. A malicious
  manifest produced by a compromised packer could therefore swap code pages.
* **No byte comparison on hash hits.** SPEC S3.7 says the packer SHOULD
  compare bytes when a BLAKE3 hash is seen again; it relies on hash equality
  alone.
* **Cross-process side channels remain.** Shared physical code pages enable
  Flush+Reload on the shared core, and `mincore` lets same-uid clients see
  which store pages are resident (SPEC S7.3). Per-uid pools (`--pool`, one
  broker per uid by default) limit who shares with whom; Rowhammer on a
  shared page is not prevented, because seals do not stop hardware faults and
  verification happens only at load.
* **Hot patching is copy-on-write and per process.** It never alters the
  shared frame, but in the mock core only page 0 (jump-table padding) has a
  byte that can be changed without changing behaviour; on other pages the
  test rewrites a byte with its own value, which still takes the private
  copy.

## Kernel caveats

* **memfd and seals** need Linux 3.17 or newer. Without them the broker
  exits with status 3 and clients fall back to private loading
  (`memfd_unsupported` / `broker_unavailable`). This path was tested only
  with a fake host, not on a kernel that really lacks the feature.
* **`MFD_EXEC` and `vm.memfd_noexec`.** On 6.3+ kernels the broker asks for
  `MFD_EXEC`; with `vm.memfd_noexec = 2` that fails with `EACCES`, and the
  broker retries without the flag. The sysctl governs `execve` of the memfd,
  not `mmap(PROT_EXEC)`, so shared read+exec mappings still work (measured
  in a fresh PID namespace on 6.18). A future kernel or LSM policy that
  forbids executable shared memfd mappings would turn every load into a
  private fallback.
* **A sealed memfd cannot be mapped writable and shared** (`EPERM`), which
  is what the design relies on; a private writable mapping works and gets
  its own frame after the first write.
* **PFN visibility.** `/proc/PID/pagemap` shows PFNs only to
  `CAP_SYS_ADMIN`, and `/proc/kpagecount` is root only. As a normal user the
  verifier skips the PFN checks and compares `Pss` instead; it says so in a
  SKIP line.
* **`vm.max_map_count`** (65530 here) caps VMAs per process. Each isolated
  mapping inside a reservation costs about two VMAs, so a heavily fragmented
  image could exhaust it; the per-image VMA budget exists for this reason.
* **THP and KSM.** Measured settings were THP `madvise`, shmem THP `never`
  and KSM off, so all sharing is at 4 KiB granularity. KSM would not merge
  the file-backed naive mappings anyway, and CAPSR does not depend on it.
* **Non-x86_64 hosts** and kernels with a page size other than 4 KiB are
  refused by `rt/build.sh` and by the loader's checks.

## Test coverage gaps

* A broker reply carrying more than one fd is handled (all but the first are
  closed) but not exercised by a test.
* The loader was run on GB-scale images only through the generated
  `gen-big` images (minimal ELF without section headers and a hand-assembled
  `capsr_entry`), not on a real multi-GB runtime.
* The end-to-end test `broker_survives_hostile_clients` failed once in one
  full `cargo test --workspace` run (a valid HELLO got no status 0) right
  after stray brokers had been killed; it did not recur in later runs and the
  cause is not known. The test now logs a short read if it happens again.
* The naive comparison in `bigbin` is skipped above `--naive-limit`
  (default 2 GiB per image), because naive mapping of both images would put
  twice the image size into the page cache.
