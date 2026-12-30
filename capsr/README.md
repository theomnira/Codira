<!--
Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: What CAPSR is, how to build, run, verify and benchmark it, kernel requirements, and the results measured on the reference machine.
-->

# CAPSR: content-addressed page-shared runtimes

CAPSR lets several Codira runtime versions (here a mock v22 and v30, plus K
synthetic versions) run side by side on one Linux machine while the physical
pages of their **identical, immutable code** exist only once in RAM.

* A packer (`capsr-pack`) splits every non-writable `PT_LOAD` segment of each
  runtime `.so` into 4 KiB pages, hashes each canonical page with
  domain-separated BLAKE3-256, and writes each unique page once into a store
  (`store.pages`, `store.hashes`, `manifest.json`). Writable segments,
  `.bss`, and any page that carries a relocation are always private.
* A broker (`capsr-host serve`) copies the store into one sealed memfd
  (`F_SEAL_SHRINK|GROW|WRITE|SEAL`), re-hashes every page, and hands a
  read-only fd to local clients over a unix socket (`SO_PEERCRED`, 0700
  socket directory).
* A loader (`capsr-host run`) reserves the image's address range
  `PROT_NONE`, maps every shared extent `MAP_SHARED` read+exec from the memfd
  and every private part `MAP_PRIVATE` from the original `.so`, applies the
  `R_X86_64_RELATIVE` relocations, verifies the shared pages, and calls the
  runtime's `capsr_entry`.
* Every failure (broker down, hash mismatch, seals missing, kernel without
  memfd or seals, VMA budget exceeded, hostile manifest) degrades to a
  private mapping of the original `.so` and is reported in `fallbacks`.
  It never produces a wrong result.
* A verifier (`capsr-verify`) checks behaviour against a plain `dlopen`
  oracle, physical sharing through `/proc/PID/pagemap` and
  `/proc/kpagecount`, every fallback path, and GB-scale images.

The normative description is [SPEC.md](SPEC.md). Known limits and kernel
caveats are in [docs/LIMITATIONS.md](docs/LIMITATIONS.md).

## Tree

```
capsr/
  Cargo.toml, Cargo.lock    self-contained cargo workspace (not part of the enclosing one)
  .cargo/config.toml        keeps builds warning-free under an enclosing cargo config
  SPEC.md                   normative specification (requirements R1.1 .. R10.4)
  docs/LIMITATIONS.md       honest limitations and kernel caveats
  rt/                       mock runtime in C
    core.c core.h           immutable core: freestanding, no .rodata, no globals, no relocations,
                            64-slot core jump table at the start of its first page
    shim_v22.c shim_v30.c   versioned shims (only export: capsr_entry)
    shim_synth.c            template for synthetic versions rt_s01 .. rt_sKK
    shim_glue.h exports.map capsr.ld.in   shared shim code, export list, linker script
    build.sh check.sh       build and static proofs (core at the same offset and bytes everywhere)
    dlopen_check.c          the plain-dlopen oracle
    README.md               runtime ABI summary
  crates/
    capsr-common            #![forbid(unsafe_code)] ELF64 parser, hashing, Merkle tree, manifest, store
    capsr-pack              streaming packer (bin)
    capsr-host              broker + loader (bin + lib); all unsafe/libc code is in src/sys.rs
    capsr-verify            verification harness, gen-big, bigbin, bench (bin)
  scripts/
    build_all.sh            runtime + static proofs + cargo build --release
    run_all.sh              everything: build, tests, capsr-verify all, bigbin smoke, quick bench
    bench.sh                K = 2, 8, 32 synthetic versions, capsr vs naive
    bigbin.sh               two generated GB-scale images, packed, served, loaded, measured
```

## Requirements

* Linux x86_64 with 4 KiB pages. Kernel 3.17+ for memfd and seals; the
  `MFD_EXEC` flag (6.3+) is used when the kernel knows it and dropped
  otherwise. Without memfd or seals every image loads privately and the
  verifier reports the related checks as SKIP.
* gcc and binutils (`ld`, `objcopy`, `objdump`, `readelf`, `nm`, `strip`),
  `cmp` and `sha256sum` (or `b3sum` if installed), and Rust 1.87 or newer (tested with gcc 13 and rustc 1.97).
* For the PFN checks: root (`CAP_SYS_ADMIN` to see PFNs in
  `/proc/PID/pagemap`, and read access to `/proc/kpagecount`). Without root
  the verifier skips them, says so, and uses `Pss` from `/proc/PID/smaps`.
* For `bigbin.sh` at the default 1 GiB: about 3.5 GiB of free disk in
  `$CAPSR_WORK` and about 1.2 GiB of free RAM for the broker's memfd.

## Build

All commands run from the `capsr/` directory.

```sh
cd capsr
scripts/build_all.sh                 # rt_v22.so, rt_v30.so (+ .debug), static proofs, release binaries
scripts/build_all.sh --synthetic 8   # the same plus rt_s01 .. rt_s08.so
```

`rt/check.sh` (run by `build_all.sh`) prints one `PASS` line per static proof
and ends with `rt/check.sh: all checks passed`. The plain cargo commands work
too:

```sh
cargo build --release --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --check
```

Large temporary files (`bigbin`, `bench`) go to `$CAPSR_WORK`
(default `$TMPDIR/capsr-work`, i.e. `/tmp/capsr-work`); point it at a disk
with room:

```sh
export CAPSR_WORK=/path/with/space/capsr-work
```

## Run by hand

```sh
W="${CAPSR_WORK:-/tmp/capsr-work}/demo"
mkdir -p "$W"

# 1. Pack both versions into one store (layout_id and epoch must match the shims).
target/release/capsr-pack --out "$W/store" \
    --image v22=rt/build/rt_v22.so,layout_id=1,epoch=2201 \
    --image v30=rt/build/rt_v30.so,layout_id=2,epoch=3001

# 2. Start the broker (it creates the socket directory with mode 0700).
target/release/capsr-host serve --store "$W/store" --socket "$W/sock/broker.sock" &
BROKER=$!
while [ ! -S "$W/sock/broker.sock" ]; do sleep 0.1; done

# 3. Run each version through the broker, and compare with the dlopen oracle.
target/release/capsr-host run --store "$W/store" --image v22 --socket "$W/sock/broker.sock" --workload 7
target/release/capsr-host run --store "$W/store" --image v30 --socket "$W/sock/broker.sock" --workload 7
rt/build/dlopen_check rt/build/rt_v22.so 7
rt/build/dlopen_check rt/build/rt_v30.so 7

# 4. A private load by request (no broker, so no fallback entry), then a
#    VMA budget that is too small (fallback "vma_budget", same result).
target/release/capsr-host run --store "$W/store" --image v30 --no-broker --workload 7
target/release/capsr-host run --store "$W/store" --image v30 --socket "$W/sock/broker.sock" --workload 7 --vma-budget 1

# 5. Stop the broker (it removes its socket on SIGTERM) and clean up.
kill "$BROKER"; wait "$BROKER"
rm -rf "$W"
```

### Reading the output

`capsr-pack` prints one line per image on stderr and one JSON line on
stdout:

```
{"total_pages":84,"unique_pages":45,"shared_pages":78,"dedup_ratio":1.8666666666666667,"extents":8,"peak_rss_kib":2876,"elapsed_ms":1,...}
```

`total_pages` counts dedup-eligible pages over all images, `unique_pages` the
pages actually stored, `shared_pages` the eligible pages whose store page is
used more than once, `dedup_ratio` = total / unique, `extents` the coalesced
runs in the manifest (SPEC S10.5).

`capsr-host run` prints one JSON line (SPEC S10.5):

```
{"pid":18668,"image":"v30","version":30,"result":8380895171828717660,"base":"0x7fb9025d5000",
 "mapped_extents":4,"shared_pages":42,"private_pages":1,"fallbacks":[],
 "timings_us":{"connect":180,"map":26,"reloc":0,"entry":1,"verify":154,"workload":40}, ...}
```

* `version` and `result` come from the runtime itself; `result` must equal
  the `result` printed by `rt/build/dlopen_check` for the same `.so` and
  seed.
* `shared_pages` are mapped from the broker's memfd; `private_pages` are
  file-backed private pages (writable data, relocated pages).
* `fallbacks` is empty when everything was shared. Otherwise each entry has
  a `reason` (`broker_unavailable`, `hash_mismatch`, `seal_missing`,
  `vma_budget`, `memfd_unsupported`, `manifest_invalid`, `version_skew`,
  ...; SPEC S9) and the affected range; the result is still correct.
* Extra fields after the contract ones: `mode`, `verify`, `behaviour`,
  `header_size`, `layout_id`, `epoch`, `feature` (v30 only), `build_id`,
  `vma_estimate`, `hotpatch`, ...
* Exit status 0 on success, 2 on a usage error, 3 when the image cannot be
  loaded at all (for example `shim_mismatch`).

`capsr-verify` prints `[PASS|FAIL|SKIP] name: detail` per check, then
`summary: N pass, N fail, N skip`, then one JSON line
`{"checks":[...],"ok":bool,"metrics":{...}}`. It exits 0 only if no check
failed; a SKIP always states its reason.

## Verify, benchmark, big binaries

```sh
target/release/capsr-verify all                        # behaviour, sharing, fallback + 32 MiB bigbin smoke
target/release/capsr-verify all --no-big               # without the bigbin smoke
scripts/bench.sh                                       # K = 2, 8, 32; table on stdout, JSON in target/capsr-bench.json
scripts/bigbin.sh --smoke                              # two 64 MiB images
scripts/bigbin.sh                                      # two 1 GiB images (SIZE=4G scripts/bigbin.sh for more)
scripts/run_all.sh                                     # everything, ends with a per-step summary
```

`bench.sh` and `bigbin.sh` rebuild first unless `CAPSR_SKIP_BUILD=1`.
`bigbin.sh` removes its temporary files when it ends. `capsr-verify all`
uses `--workdir`, then `$CAPSR_WORK`, then the system temp directory.

What the checks mean (SPEC S12):

* **behaviour**: v22 and v30, 3 seeds, 5 load kinds each (shared with
  `--verify full|sample|none`, private, naive) give the same `version` and
  `result` as `dlopen` of the same `.so`; v22 and v30 differ (header 16 vs 24
  bytes, different mixing function, v30 has an extra function).
* **sharing**: two live `--hold` clients (v22 and v30) map every core page to
  the same physical frame (PFN), `kpagecount >= 2`, and the distinct physical
  pages over both are far below naive loading.
* **fallback**: corrupted store page, killed broker, unsealed memfd, missing
  socket, VMA budget and copy-on-write hot patch.
* **bigbin**: generated multi-GB images (90% page overlap), streaming pack with
  bounded memory, PFN identity of all common pages, VMA budget behaviour on a
  fragmented image.

## Measured results

Measured on this machine on December 21, 2026: Linux 6.18.44 x86_64, 4 CPUs,
16 GB RAM, gcc 13, rustc 1.97, running **as root**, `vm.max_map_count`
65530, 4 KiB pages. The machine was shared with other workloads, so the
wall-clock times vary between runs (see the two bench runs below). Every
number here was printed by the commands listed.

**Build and tests** (from an empty `target/` and `rt/build/`):

* `scripts/build_all.sh`: every `rt/check.sh` proof PASS; core 159744 bytes
  (39 pages) at file offset = vaddr = 0x1000 in both images, byte-identical;
  release build 13.1 s wall.
* `cargo test --workspace`: 60 tests pass (capsr-common 25, capsr-host 15 +
  6 end-to-end, capsr-pack 8, capsr-verify 6), 1 ignored (the
  multi-GiB packer test).
* `cargo clippy --workspace --all-targets`: 0 warnings. `cargo fmt --check`:
  clean.

* `scripts/run_all.sh`: all 5 steps ok (build with 8 synthetic versions,
  `cargo test --release --workspace`, `capsr-verify all`, bigbin 64M, bench
  K=2,8 with 7 runs: 1.51 / 1.85 ms and 1.55 / 1.91 ms naive / capsr,
  pages 86 / 47 and 344 / 71), 20.0 s wall.

**Pack, v22 + v30**: 84 eligible pages -> 45 unique, dedup ratio 1.867,
8 extents, peak RSS 2876 KiB, 1 ms. The 39 core pages are one extent in both
images; v30 adds 3 unique pages.

**`capsr-verify all`** (root): `summary: 29 pass, 0 fail, 0 skip`, 0.9 s.

* behaviour: 15 runs per version all equal the oracle (v22 seed 7:
  7046640460932832338, header 16; v30 seed 7: 8380895171828717660, header 24,
  feature 13420814590912688447); 6 distinct load bases in 6 runs.
* sharing: 39/39 core pages have the same PFN in the v22 and v30 processes,
  minimum kpagecount 2; Rss 160 kB / Pss 82 kB (v22) and 156 kB / 78 kB
  (v30); distinct physical pages over both processes **47 with capsr vs 86
  naive**; Pss total 188 kB vs 344 kB.
* fallback: corrupted core page -> 1 `hash_mismatch` entry per client,
  result correct; broker SIGKILL -> running client unaffected, new client
  `broker_unavailable`; `--no-seal` -> `seal_missing`; `--vma-budget 1` ->
  `vma_budget` (10 VMAs needed); hot patch of byte 15 of core page 0 (0xcc ->
  0xf4) in A only: B unchanged, A's page on a different PFN, the other 38
  core pages still shared.
* As uid 65534 (`setpriv`, `--no-big`): `summary: 17 pass, 0 fail, 1 skip`;
  the PFN check skips ("pagemap does not reveal PFNs here") and the Pss
  comparison passes (188 kB vs 344 kB).

**`scripts/bench.sh`** (median of 21 loads, wall time of the whole
`capsr-host run` process, warm cache; distinct physical pages over K live
processes). Second run, on a quieter machine:

| K | naive ms | capsr ms | capsr ms (no verify) | naive pages | capsr pages | saved | unique pages | dedup ratio |
|---|---|---|---|---|---|---|---|---|
| 2  | 1.55 | 1.91 | 1.79 | 86   | 47  | 45.3% | 45  | 1.87 |
| 8  | 1.60 | 2.10 | 1.93 | 344  | 71  | 79.4% | 63  | 5.33 |
| 32 | 1.91 | 2.15 | 2.42 | 1376 | 167 | 87.9% | 135 | 9.96 |

The first run, while another heavy test suite ran on the machine, gave 3.95
/ 7.94 ms (K=2), 3.96 / 7.92 ms (K=8) and 3.93 / 7.93 ms (K=32) naive /
capsr, with identical page counts. The page counts are stable; startup
differences of a few tenths of a millisecond are noise. capsr costs a broker
connect and page verification at startup and saves memory, not time.

**`scripts/bigbin.sh --smoke`** (2 x 64 MiB): 11 pass, 0 fail, 0 skip;
32772 eligible -> 18025 unique pages, 22 extents, peak RSS 8312 KiB, 189 ms;
14746/14746 common pages share a PFN, 0/1638 differing pages do; capsr 18027
vs naive 32774 distinct physical pages; 3.0 s wall in total.

**`scripts/bigbin.sh`** (2 x 1 GiB, 90% overlap, 8 islands): 11 pass, 0 fail,
0 skip, 9.8 s wall in total.

* generate: 0.95 s (2160 MiB/s).
* pack: 2048 MiB input, 524292 eligible -> 288361 unique pages (ratio 1.818),
  22 extents, **peak RSS 39104 KiB**, 2761 ms, manifest 6589 bytes, store
  1135.2 MiB.
* broker: verified, sealed and serving after 1.43 s; system Shmem +1126.2
  MiB.
* load: 4 ms each; image A 4 VMAs, image B 20 VMAs; RssShmem right after
  load 0.6 MiB and 10.1 MiB of 1024 MiB (demand paged).
* 235930/235930 common pages share a PFN, 0/26214 differing pages do;
  distinct physical pages capsr 288363 (1126.4 MiB) vs naive 524294 (2048.0
  MiB).
* fragmented image (4201 extents): the default budget 4096 falls back
  (`8408 VMAs needed`) to a private load with a correct result; with the
  budget raised to 16868 all 4201 extents map shared in 58 ms using 4204
  VMAs.
