<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: December 14, 2026

Functionality: A decision kernel: proven integer decisions over caller-owned buffers, for Bun.
 -->

# decision_kernel

Pure Codira decisions, exported with the C ABI and called from Bun through
`bun:ffi`:

| function | what it decides |
|----------|-----------------|
| `access_check(abi, has, needs, cleared, marked)` | capabilities and clearances include what is needed; 0 allows |
| `mandate_check(abi, amount, in_hour, in_day, in_month, spent, per_tx, per_hour, per_day, per_month, lifetime)` | a spend fits five limits (-1: no limit) given running counters in `[0, 2^53)` |
| `reach(abi, row_ptr, col_idx, queue, seen, nodes, edges, src, dst)` | shortest hop count over a CSR graph, -1 if unreachable |
| `kernel_abi_version()` | the ABI version (1) every other function takes as its first argument |

Each function is proven against its contract (`codira check`), the package
`[envelope]` forbids allocation, blocking, panics, foreign calls and
unbounded loops (`codira envelope --check`), and `codira build --certify`
writes a proof certificate next to the library.

```bash
codira fmt --check && codira check && codira envelope --check
codira build --certify --out-dir dist/linux-x64 --target x86_64-unknown-linux-gnu
codira build --certify --out-dir dist/linux-arm64 --target aarch64-unknown-linux-gnu
codira build --certify --out-dir dist/darwin-arm64 --target aarch64-apple-darwin
codira certify dist/darwin-arm64/mod.codiralib

cd ../../bindings/bun && bun test          # each function against twin.ts
bun bench/decision_kernel.ts               # per-call latency distribution
```

`twin.ts` is the TypeScript twin the tests compare against; see "Embedding
Codira decision kernels from Bun" in `agents/USING_CODIRA.md`.
