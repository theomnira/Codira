// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - Per-call cost of the decision kernel from Bun, as a latency
//   distribution rather than a mean: for each function, `bun:ffi` direct and
//   through a thin typed wrapper, the median, p99 and p99.9 of
//   - single calls, each timed on its own with `Bun.nanoseconds()` (the
//     timer's own cost, measured with an empty body, is subtracted), and
//   - batches of 1000 calls, divided by 1000, which shows the cost without
//     the timer in the way.
//
//   codira build --certify --manifest-path ../../examples/decision_kernel/codira.toml
//   bun bench/decision_kernel.ts

import { dlopen, FFIType, ptr } from "bun:ffi";
import { join, resolve } from "node:path";

const pkg = resolve(import.meta.dir, "../../../examples/decision_kernel");
const k = dlopen(join(pkg, "target", "mod.codiralib"), {
  access_check: {
    args: [FFIType.i32, FFIType.u64_fast, FFIType.u64_fast, FFIType.u64_fast, FFIType.u64_fast],
    returns: FFIType.i32,
  },
  mandate_check: { args: [FFIType.i32, ...Array(10).fill(FFIType.i64_fast)], returns: FFIType.i32 },
  reach: {
    args: [FFIType.i32, FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr,
           FFIType.u32, FFIType.u32, FFIType.u32, FFIType.u32],
    returns: FFIType.i32,
  },
}).symbols as any;

const ABI = 1;
// The wrapper a product would put in front: fixed ABI, named arguments.
const wrapped = {
  accessCheck: (has: number, needs: number, cleared: number, marked: number): number =>
    k.access_check(ABI, has, needs, cleared, marked),
  mandateCheck: (a: number, h: number, d: number, m: number, s: number,
                 t: number, ph: number, pd: number, pm: number, l: number): number =>
    k.mandate_check(ABI, a, h, d, m, s, t, ph, pd, pm, l),
};

// A 64-node ring with chords: the search visits every node.
const NODES = 64;
const rows = new Uint32Array(NODES + 1);
const cols = new Uint32Array(NODES * 2);
for (let u = 0; u < NODES; u++) {
  cols[2 * u] = (u + 1) % NODES;
  cols[2 * u + 1] = (u * 7 + 3) % NODES;
  rows[u + 1] = 2 * (u + 1);
}
const queue = new Uint32Array(NODES);
const seen = new Uint8Array(NODES);
const [pRows, pCols, pQueue, pSeen] = [ptr(rows), ptr(cols), ptr(queue), ptr(seen)];

const cases: [string, () => number][] = [
  ["access_check (raw)", () => k.access_check(1, 0xffff, 0x00ff, 0xf0f0, 0x0f0f)],
  ["access_check (wrapper)", () => wrapped.accessCheck(0xffff, 0x00ff, 0xf0f0, 0x0f0f)],
  // Masks above 2^53 are passed as BigInt, which allocates on every call.
  ["access_check, bigint masks (raw)", () =>
    k.access_check(1, 0xffff_ffff_ffff_ffffn, 0xf000_0000_0000_00ffn, 0xf0f0_f0f0_f0f0_f0f0n, 0x0f0f_0f0f_0f0f_0f0fn & 0xf0f0_f0f0_f0f0_f0f0n)],
  ["mandate_check (raw)", () => k.mandate_check(1, 500, 100, 200, 300, 400, 1000, 5000, 9000, 20000, -1)],
  ["mandate_check (wrapper)", () => wrapped.mandateCheck(500, 100, 200, 300, 400, 1000, 5000, 9000, 20000, -1)],
  ["reach, 64-node graph (raw)", () => k.reach(1, pRows, pCols, pQueue, pSeen, NODES, NODES * 2, 0, 33)],
];

const pct = (sorted: Float64Array, p: number) =>
  sorted[Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))];
const fmt = (ns: number) => ns.toFixed(ns < 100 ? 1 : 0).padStart(7) + " ns";

function timerCost(): number {
  const n = 200_000;
  const t = new Float64Array(n);
  for (let i = 0; i < n; i++) {
    const a = Bun.nanoseconds();
    t[i] = Bun.nanoseconds() - a;
  }
  t.sort();
  return pct(t, 50);
}

const overhead = timerCost();
console.log(`timer overhead (median, subtracted from single calls): ${overhead} ns\n`);
console.log("function".padEnd(30), "single p50", " single p99", "single p99.9", " batch p50", "  batch p99");

for (const [name, f] of cases) {
  for (let i = 0; i < 200_000; i++) f(); // warm up: JIT the trampoline and the wrapper
  const n = 500_000;
  const single = new Float64Array(n);
  for (let i = 0; i < n; i++) {
    const a = Bun.nanoseconds();
    f();
    single[i] = Math.max(0, Bun.nanoseconds() - a - overhead);
  }
  single.sort();

  const batches = 2000;
  const per = new Float64Array(batches);
  for (let b = 0; b < batches; b++) {
    const a = Bun.nanoseconds();
    for (let i = 0; i < 1000; i++) f();
    per[b] = (Bun.nanoseconds() - a) / 1000;
  }
  per.sort();
  console.log(
    name.padEnd(30),
    fmt(pct(single, 50)), fmt(pct(single, 99)), fmt(pct(single, 99.9)),
    fmt(pct(per, 50)), fmt(pct(per, 99)),
  );
}
