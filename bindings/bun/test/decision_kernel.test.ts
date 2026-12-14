// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - Differential test of `examples/decision_kernel`: each exported decision
//   is called through `bun:ffi` and compared against its TypeScript twin on
//   random inputs, edge cases and malformed graphs. Also runs the package's
//   own gates (`fmt --check`, `check`, `envelope --check`, `build --certify`
//   and `certify`).
//
// Run from `bindings/bun` with `bun test` (the `codira` executable comes
// from `$CODIRA`, then PATH).

import { describe, expect, test, beforeAll, setDefaultTimeout } from "bun:test";
import { dlopen, FFIType, ptr } from "bun:ffi";
import { join, resolve } from "node:path";
import { accessCheck, mandateCheck, reach as reachTwin, rng } from "../../../examples/decision_kernel/twin";

const codira = process.env.CODIRA ?? "codira";
const pkg = resolve(import.meta.dir, "../../../examples/decision_kernel");

function run(...args: string[]) {
  const r = Bun.spawnSync([codira, ...args], { cwd: pkg, stdout: "pipe", stderr: "pipe" });
  return { ok: r.exitCode === 0, out: r.stdout.toString() + r.stderr.toString() };
}

// Building a certified library takes longer than bun's default timeout.
setDefaultTimeout(180_000);

describe("the package gates", () => {
  test("codira fmt --check", () => {
    const r = run("fmt", "--check");
    expect(r.ok, r.out).toBe(true);
  });
  test("codira check", () => {
    const r = run("check");
    expect(r.ok, r.out).toBe(true);
  });
  test("codira envelope --check", () => {
    const r = run("envelope", "--check");
    expect(r.ok, r.out).toBe(true);
    expect(r.out).toContain("met by every public function");
  });
  test("codira build --certify, then codira certify", () => {
    const b = run("build", "--certify");
    expect(b.ok, b.out).toBe(true);
    const c = run("certify", join(pkg, "target", "mod.codiralib"));
    expect(c.ok, c.out).toBe(true);
    expect(c.out).toContain("certificate holds");
  });
});

let k: any;
beforeAll(() => {
  const b = run("build", "--certify");
  if (!b.ok) throw new Error(b.out);
  k = dlopen(join(pkg, "target", "mod.codiralib"), {
    kernel_abi_version: { args: [], returns: FFIType.i32 },
    access_check: {
      args: [FFIType.i32, FFIType.u64_fast, FFIType.u64_fast, FFIType.u64_fast, FFIType.u64_fast],
      returns: FFIType.i32,
    },
    mandate_check: {
      args: [FFIType.i32, ...Array(10).fill(FFIType.i64_fast)],
      returns: FFIType.i32,
    },
    reach: {
      args: [
        FFIType.i32, FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr,
        FFIType.u32, FFIType.u32, FFIType.u32, FFIType.u32,
      ],
      returns: FFIType.i32,
    },
  }).symbols;
});

const N = 20000;

describe("access_check", () => {
  test("the ABI version", () => expect(k.kernel_abi_version()).toBe(1));

  test("agrees with its twin on random capability sets", () => {
    const g = rng(1);
    for (let i = 0; i < N; i++) {
      const has = g.u64();
      // Half the time `needs` is a subset of `has`, so both outcomes occur.
      const needs = g.below(2) ? has & g.u64() : g.u64();
      const cleared = g.u64();
      const marked = g.below(2) ? cleared & g.u64() : g.u64();
      const abi = g.below(50) === 0 ? g.below(5) : 1;
      const want = accessCheck(abi, has, needs, cleared, marked);
      const got = k.access_check(abi, has, needs, cleared, marked);
      expect(got, `${abi} ${has} ${needs} ${cleared} ${marked}`).toBe(want);
    }
  });

  test("edge values", () => {
    const max = (1n << 64n) - 1n;
    for (const [h, n, c, m] of [
      [0n, 0n, 0n, 0n], [max, max, max, max], [max, 0n, 0n, max], [0n, 1n, 0n, 0n],
      [1n << 63n, 1n << 63n, 0n, 1n << 63n], [max - 1n, 1n, max, max],
    ] as bigint[][]) {
      expect(k.access_check(1, h, n, c, m)).toBe(accessCheck(1, h, n, c, m));
    }
  });
});

describe("mandate_check", () => {
  const edges = [0n, 1n, (1n << 53n) - 1n, 1n << 53n, (1n << 62n), -1n, -2n, 1000n];
  test("agrees with its twin on random mandates", () => {
    const g = rng(2);
    const pick = (): bigint => {
      switch (g.below(6)) {
        case 0: return edges[g.below(edges.length)];
        case 1: return BigInt(g.below(1000));
        case 2: return -1n; // no limit
        case 3: return BigInt(g.below(1_000_000));
        case 4: return g.u64() & ((1n << 53n) - 1n);
        default: return BigInt.asIntN(64, g.u64());
      }
    };
    let allowed = 0;
    for (let i = 0; i < N; i++) {
      const a = Array.from({ length: 10 }, pick);
      const abi = g.below(100) === 0 ? 2 : 1;
      const want = mandateCheck(abi, a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9]);
      const got = k.mandate_check(abi, ...a);
      expect(got, `${abi} ${a}`).toBe(want);
      if (want === 0) allowed++;
    }
    expect(allowed).toBeGreaterThan(30); // the allowing path is exercised
  });

  test("boundaries of every limit", () => {
    const base = [100n, 0n, 0n, 0n, 0n];
    const none = -1n;
    for (let which = 0; which < 5; which++) {
      for (const delta of [-1n, 0n, 1n]) {
        const limits = [none, none, none, none, none];
        limits[which] = 100n + delta; // the amount is 100 and every counter 0
        const a = [...base, ...limits];
        expect(k.mandate_check(1, ...a)).toBe(mandateCheck(1, ...(a as [bigint, ...bigint[]]) as any));
      }
    }
    // The largest counters: no overflow however they are combined.
    const top = (1n << 53n) - 1n;
    expect(k.mandate_check(1, top, top, top, top, top, -1n, 1n << 62n, 1n << 62n, 1n << 62n, 1n << 62n))
      .toBe(mandateCheck(1, top, top, top, top, top, -1n, 1n << 62n, 1n << 62n, 1n << 62n, 1n << 62n));
  });
});

describe("reach", () => {
  function randomGraph(g: ReturnType<typeof rng>, malformed: boolean) {
    const nodes = 1 + g.below(40);
    const rows = new Uint32Array(nodes + 1);
    const cols: number[] = [];
    for (let u = 0; u < nodes; u++) {
      const deg = g.below(5) === 0 ? 0 : g.below(4);
      for (let d = 0; d < deg; d++) cols.push(g.below(nodes));
      rows[u + 1] = cols.length;
    }
    // A buffer may be larger than `edges` says; padding is never read.
    const colIdx = new Uint32Array(cols.length + g.below(3));
    colIdx.set(cols);
    let edges = cols.length;
    if (malformed) {
      switch (g.below(4)) {
        case 0: rows[g.below(nodes + 1)] = g.below(edges + 5); break;
        case 1: if (edges) colIdx[g.below(edges)] = nodes + g.below(3); break;
        case 2: rows[nodes] = edges + 1 + g.below(3); break;
        case 3: if (edges > 1) { rows[1 + g.below(nodes)] = 0; } break;
      }
    }
    return { nodes, edges, rows, colIdx };
  }

  function call(abi: number, gr: ReturnType<typeof randomGraph>, src: number, dst: number) {
    const queue = new Uint32Array(Math.max(gr.nodes, 1));
    const seen = new Uint8Array(Math.max(gr.nodes, 1));
    // `ptr` of an empty array can be null; keep every buffer non-empty.
    const colIdx = gr.colIdx.length ? gr.colIdx : new Uint32Array(1);
    return k.reach(abi, ptr(gr.rows), ptr(colIdx), ptr(queue), ptr(seen), gr.nodes, gr.edges, src, dst);
  }

  test("agrees with its twin on random well-formed graphs", () => {
    const g = rng(3);
    let reachable = 0;
    for (let i = 0; i < 4000; i++) {
      const gr = randomGraph(g, false);
      const src = g.below(gr.nodes);
      const dst = g.below(gr.nodes);
      const want = reachTwin(1, gr.rows, gr.colIdx, gr.nodes, gr.edges, src, dst);
      const got = call(1, gr, src, dst);
      expect(got, `seed case ${i}`).toBe(want);
      if (want > 0) reachable++;
    }
    expect(reachable).toBeGreaterThan(200);
  });

  test("agrees with its twin on malformed graphs and bad arguments", () => {
    const g = rng(4);
    let errors = 0;
    for (let i = 0; i < 4000; i++) {
      const gr = randomGraph(g, true);
      const src = g.below(gr.nodes + (g.below(10) === 0 ? 2 : 0));
      const dst = g.below(gr.nodes + (g.below(10) === 0 ? 2 : 0));
      const abi = g.below(60) === 0 ? 0 : 1;
      const want = reachTwin(abi, gr.rows, gr.colIdx, gr.nodes, gr.edges, src, dst);
      const got = call(abi, gr, src, dst);
      expect(got, `case ${i}`).toBe(want);
      if (want >= 900) errors++;
    }
    expect(errors).toBeGreaterThan(50);
  });

  test("a path graph has the distance its length says", () => {
    const n = 5000;
    const rows = new Uint32Array(n + 1);
    const cols = new Uint32Array(n - 1);
    for (let u = 0; u < n; u++) {
      rows[u + 1] = u + 1 < n ? u + 1 : n - 1;
      if (u + 1 < n) cols[u] = u + 1;
    }
    const gr = { nodes: n, edges: n - 1, rows, colIdx: cols };
    expect(call(1, gr, 0, n - 1)).toBe(n - 1);
    expect(call(1, gr, n - 1, 0)).toBe(-1);
    expect(call(1, gr, 7, 7)).toBe(0);
  });
});
