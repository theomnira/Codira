// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - A TypeScript twin of each decision in `src/mod.code`, written straight
//   from the contracts (not from the Codira source), for differential
//   testing: the same integers in, the same code out. Every u64 and i64 is
//   a bigint so the twin cannot lose a bit the library keeps.

export const ABI = 1;

export function accessCheck(
  abi: number,
  has: bigint,
  needs: bigint,
  cleared: bigint,
  marked: bigint,
): number {
  if (abi !== ABI) return 900;
  if ((has & needs) !== needs) return 20;
  if ((cleared & marked) !== marked) return 21;
  return 0;
}

const TWO53 = 1n << 53n;
const inRange = (v: bigint) => v >= 0n && v < TWO53;

export function mandateCheck(
  abi: number,
  amount: bigint,
  inHour: bigint,
  inDay: bigint,
  inMonth: bigint,
  spent: bigint,
  perTx: bigint,
  perHour: bigint,
  perDay: bigint,
  perMonth: bigint,
  lifetime: bigint,
): number {
  if (abi !== ABI) return 900;
  if (![amount, inHour, inDay, inMonth, spent].every(inRange)) return 901;
  if ([perTx, perHour, perDay, perMonth, lifetime].some((l) => l < -1n)) return 902;
  if (perTx !== -1n && amount > perTx) return 30;
  if (perHour !== -1n && inHour + amount > perHour) return 31;
  if (perDay !== -1n && inDay + amount > perDay) return 32;
  if (perMonth !== -1n && inMonth + amount > perMonth) return 33;
  if (lifetime !== -1n && spent + amount > lifetime) return 34;
  return 0;
}

/** Shortest hop count from `src` to `dst` over a CSR graph, -1 when
 *  unreachable, or 900/903/904 as the contract of `reach` says. */
export function reach(
  abi: number,
  rowPtr: Uint32Array,
  colIdx: Uint32Array,
  nodes: number,
  edges: number,
  src: number,
  dst: number,
): number {
  if (abi !== ABI) return 900;
  if (nodes > 1 << 24 || edges > 2 ** 28) return 903;
  if (src >= nodes || dst >= nodes) return 903;
  if (src === dst) return 0;
  const seen = new Uint8Array(nodes);
  const queue = new Uint32Array(nodes);
  seen[src] = 1;
  queue[0] = src;
  let head = 0;
  let tail = 1;
  let level = 0;
  let levelEnd = 1;
  while (head < tail) {
    if (head === levelEnd) {
      level += 1;
      levelEnd = tail;
    }
    const u = queue[head++];
    if (u >= nodes) return 904;
    const first = rowPtr[u];
    const last = rowPtr[u + 1];
    if (first > last || last > edges) return 904;
    for (let k = first; k < last; k++) {
      const v = colIdx[k];
      if (v >= nodes) return 904;
      if (seen[v] === 0) {
        if (v === dst) return level + 1;
        if (tail >= nodes) return 904;
        seen[v] = 1;
        queue[tail++] = v;
      }
    }
  }
  return -1;
}

/** A deterministic generator, so a failing case can be replayed from its seed. */
export function rng(seed: number) {
  let s = BigInt(seed) | 1n;
  const next64 = (): bigint => {
    s ^= (s << 13n) & 0xffffffffffffffffn;
    s ^= s >> 7n;
    s ^= (s << 17n) & 0xffffffffffffffffn;
    return s;
  };
  return {
    u64: next64,
    /** an integer in [0, n) */
    below: (n: number) => Number(next64() % BigInt(n)),
  };
}
