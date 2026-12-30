<!--
Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: How the mock runtime is built, what its ABI is, how its properties are checked, and where its x86_64 specifics live.
-->

# Mock runtime (`rt/`)

Two (or K synthetic) runtime versions that share one immutable core. The
normative description is SPEC.md S2.2 to S2.3, S4.8 and S11; this file is the
practical summary.

## Files

| File | Role |
|---|---|
| `core.h` | ABI: `struct capsr_ctx`, `struct capsr_host_api`, `struct capsr_shim_table`, `struct core_params`, CJT slot symbols |
| `core.c` | immutable core: CJT (64 x 16-byte slots), real functions, 256 generated bulk functions (~156 KiB of text) |
| `shim_glue.h` | host-API validation, private `.bss` state, context construction |
| `shim_v22.c`, `shim_v30.c` | the two real versions |
| `shim_synth.c` | template for `--synthetic K` |
| `capsr.ld.in` | linker script (`@PAGE@` substituted by `build.sh`) |
| `exports.map` | version script: only `capsr_entry` is exported |
| `dlopen_check.c` | plain-`dlopen` oracle printing one JSON line |
| `build.sh` | build (`22 30` or `--synthetic K`) |
| `check.sh` | static and dynamic proofs over `build/` |

## Building

```
rt/build.sh 22 30          # build/rt_v22.so rt_v30.so (+ .debug)
rt/build.sh --synthetic 8  # build/rt_s01.so .. rt_s08.so (+ .debug)
rt/check.sh                # readelf/objdump/cmp/dlopen proofs
```

The build is reproducible and independent of the caller's directory
(`-ffile-prefix-map`), so the build-id only changes when sources or flags
do. `build.sh` refuses to finish if `core.o` has any non-empty allocated
section other than code, references an external symbol, if a `.capsr_core`
is not at vaddr == file offset == one page, is not page-sized, is smaller
than 128 KiB, if an image has a GOT/PLT, or if two images of one run carry
different core bytes.

## Versions

| | v22 | v30 |
|---|---|---|
| `layout_id` / `epoch` | 1 / 2201 | 2 / 3001 |
| object header | 16 bytes | 24 bytes |
| mixing | xorshift-multiply | rotate-add-xor |
| objects | 64 x 48 B payload | 80 x 40 B payload |
| bulk rounds | 3 | 4 |
| `feature` | NULL | `fold30` (CJT slot 6) |

`dlopen_check build/rt_v22.so 7` and `... rt_v30.so 7` print different
`behaviour` strings and results; those are the ground truth for the loader.

## Layout of every image

```
0x0000 hdr  R    ELF header, program headers, build-id note
0x1000 core R X  .capsr_core = CJT + core text, int3-padded to a page
       text R X  shim .text
       meta R    .gnu.hash .dynsym .dynstr .rela.dyn .rodata
       data R W  .data.rel.ro (shim table) .dynamic .bss
```

Only the data segment carries relocations, all `R_X86_64_RELATIVE`.

## x86_64 specifics and what an ARM64 port changes

| Item | Where | ARM64 |
|---|---|---|
| CJT slot `E9 rel32` + 11 x `CC` | `core.c` (inline asm macro) | `b imm26` + `brk #0` fill, `bti c` first when BTI is on |
| trap fill `0xcc` | `capsr.ld.in` (`=0xcccccccc`) | `brk #0` word |
| page 4096 | `build.sh` `CAPSR_PAGE`, `@PAGE@` | build with `CAPSR_PAGE=65536` (fits 4/16/64 KiB kernels) |
| `-fcf-protection=none` | `build.sh` | `-mbranch-protection=none`, or `bti` for every image of a family |
| `-mgeneral-regs-only` (no SSE constant pools) | `build.sh` | same flag (no FP/SIMD literal pools) |
| `R_X86_64_RELATIVE` | images, `capsr-common` | `R_AARCH64_RELATIVE` (1027) |
| icache | none needed on x86_64 | flush after writing code pages |

`build.sh` stops with an error on a non-x86_64 host rather than produce
images that were never checked.
