// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - Proof-gated reloads driven from `bun:ffi`: a runtime that requires an
//   update certificate (`codira_runtime_set_update_policy`) refuses a rebuilt
//   library without one, keeping the old code, and swaps in one whose
//   certificate (`codira update prove`) re-checks; the refusal's reasons
//   come back through `codira_runtime_last_update_refusal`.
//
// Needs `codira` (`$CODIRA`, or `target/debug/codira`) and the runtime
// library (`$CODIRA_RUNTIME_LIB`, or `target/debug/libcodira_runtime.so`).
// The certified reload needs that library built with the certificate
// checker: `cargo build -p codira_runtime_capi --features update-certificates`;
// without it the test of the certified reload is skipped and the library's
// refusal says why.

import { describe, expect, test, setDefaultTimeout } from "bun:test";
import { copyFileSync, existsSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { CFunction, FFIType } from "bun:ffi";
import { openRuntime, Runtime } from "../spike/capi";

setDefaultTimeout(600_000);

const repo = resolve(import.meta.dir, "../../..");
const library =
  process.env.CODIRA_RUNTIME_LIB ??
  ["release", "debug"].map((p) => join(repo, "target", p, "libcodira_runtime.so")).find(existsSync) ??
  join(repo, "target/debug/libcodira_runtime.so");
const codira =
  process.env.CODIRA ?? ["debug", "release"].map((p) => join(repo, "target", p, "codira")).find(existsSync) ?? "codira";
const std = process.env.CODIRA_STD_PATH ?? join(repo, "std");
const examples = join(repo, "examples/updates/rate_limiter");
const have = existsSync(library);

/** `codira update prove old new`: the directory with the libraries and the certificate. */
function prove(oldVersion: string, newVersion: string): string {
  const out = mkdtempSync(join(tmpdir(), "codira-update-"));
  const r = Bun.spawnSync([codira, "update", "prove", join(examples, oldVersion), join(examples, newVersion), "-o", out], {
    env: { ...process.env, CODIRA_STD_PATH: std },
    stdout: "pipe",
    stderr: "pipe",
  });
  expect(r.exitCode, r.stdout.toString() + r.stderr.toString()).toBe(0);
  return out;
}

/** A running v1 of the rate limiter, from its own directory, requiring certificates. */
function start(proof: string) {
  const dir = mkdtempSync(join(tmpdir(), "codira-deploy-"));
  copyFileSync(join(proof, "old/mod.codiralib"), join(dir, "mod.codiralib"));
  const api = openRuntime(library);
  const runtime = Runtime.create(api, join(dir, "mod.codiralib"));
  runtime.requireUpdateCertificate(true);
  return { dir, runtime };
}

/** Installs `lib` (and `certificate`) as the compiler would, then waits for the decision. */
function deploy(dir: string, runtime: Runtime, lib: string, certificate?: string): string | undefined {
  const target = join(dir, "mod.codiralib");
  const sidecar = `${target}.update.json`;
  const lock = join(dir, ".codiralock");
  const decided = runtime.updateDecisions();
  writeFileSync(lock, "");
  rmSync(sidecar, { force: true });
  if (certificate) copyFileSync(certificate, sidecar);
  copyFileSync(lib, `${target}.codira-tmp`);
  renameSync(`${target}.codira-tmp`, target);
  rmSync(lock);
  const deadline = Date.now() + 20_000;
  while (runtime.updateDecisions() === decided) {
    runtime.update();
    if (Date.now() > deadline) throw new Error("the runtime neither swapped nor refused");
    Bun.sleepSync(20);
  }
  return runtime.lastUpdateRefusal();
}

/** `refill(0, 65536, 65536, 1000)`: 0 in v1 (65536 * 65536 wraps to 0), 1000 in v2. */
function refill(runtime: Runtime): number {
  const f = runtime.lookup("refill")!;
  try {
    const call = CFunction({ ptr: f.fn, args: [FFIType.i32, FFIType.i32, FFIType.i32, FFIType.i32], returns: FFIType.i32 });
    return runtime.run(() => call(0, 65536, 65536, 1000));
  } finally {
    f.release();
  }
}

// Whether this runtime library can check certificates: a probe refusal says.
const gating = (() => {
  if (!have) return false;
  const proof = prove("v1", "v2");
  const { dir, runtime } = start(proof);
  const reasons = deploy(dir, runtime, join(proof, "new/mod.codiralib"), join(proof, "update.cert.json")) ?? "";
  runtime.destroy();
  return !reasons.includes("update-certificates");
})();

describe.skipIf(!have)("proof-gated reloads from bun:ffi", () => {
  test("a rebuild without a certificate is refused and the old code keeps running", () => {
    const proof = prove("v1", "v2");
    const { dir, runtime } = start(proof);
    expect(refill(runtime)).toBe(0);
    const reasons = deploy(dir, runtime, join(proof, "new/mod.codiralib"));
    expect(reasons).toBeDefined();
    expect(reasons!).toContain("certificate");
    expect(refill(runtime)).toBe(0);
    runtime.destroy();
  });

  test.skipIf(!gating)("a certified rebuild is swapped in, and a certificate for another update is refused", () => {
    const fix = prove("v1", "v2");
    const cosmetic = prove("v2", "v4_cosmetic");
    const { dir, runtime } = start(fix);
    // A valid certificate, but for v2 -> v4, while v1 runs.
    const reasons = deploy(dir, runtime, join(cosmetic, "new/mod.codiralib"), join(cosmetic, "update.cert.json"));
    expect(reasons ?? "").toContain("not the file this certificate was made for");
    expect(refill(runtime)).toBe(0);
    // A host that requires a newer prover than the one that wrote it.
    runtime.requireProverRevision(1_000_000);
    expect(deploy(dir, runtime, join(fix, "new/mod.codiralib"), join(fix, "update.cert.json")) ?? "").toContain(
      "prover revision",
    );
    expect(refill(runtime)).toBe(0);
    runtime.requireProverRevision(0);
    // The certified fix.
    expect(deploy(dir, runtime, join(fix, "new/mod.codiralib"), join(fix, "update.cert.json"))).toBeUndefined();
    expect(refill(runtime)).toBe(1000);
    runtime.destroy();
  });
});
