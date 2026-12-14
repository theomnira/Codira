// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - The runtime C API driven from `bun:ffi` (`spike/run.ts`): eight workers
//   building strings and a map under `codira_thread_enter`/`leave`, rooted
//   with `codira_gc_root`, a clean shutdown and restart three times over,
//   and `codira_runtime_update` while calls are in flight -- with the
//   preemption signal at its default, moved to SIGUSR2, and off.
//
// Needs the runtime library: `cargo build -p codira_runtime_capi` (or
// `$CODIRA_RUNTIME_LIB`), and `codira` from `$CODIRA` or PATH.

import { describe, expect, test, setDefaultTimeout } from "bun:test";
import { cpSync, existsSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

setDefaultTimeout(600_000);

const repo = resolve(import.meta.dir, "../../..");
const library =
  process.env.CODIRA_RUNTIME_LIB ??
  ["release", "debug"].map((p) => join(repo, "target", p, "libcodira_runtime.so")).find(existsSync) ??
  join(repo, "target/debug/libcodira_runtime.so");
const codira = process.env.CODIRA ?? "codira";
const std = process.env.CODIRA_STD_PATH ?? join(repo, "std");
const have = existsSync(library);

function spike(preemptSignal: string) {
  // The harness rewrites the fixture's source to build a second version.
  const dir = mkdtempSync(join(tmpdir(), "codira-spike-"));
  cpSync(join(import.meta.dir, "../spike/fixture"), dir, { recursive: true });
  const env = { ...process.env, CODIRA: codira, CODIRA_STD_PATH: std, CODIRA_PREEMPT_SIGNAL: preemptSignal };
  const build = Bun.spawnSync([codira, "build", "--manifest-path", join(dir, "codira.toml")], { env, stderr: "pipe" });
  expect(build.exitCode, build.stderr.toString()).toBe(0);
  const run = Bun.spawnSync(
    ["bun", join(import.meta.dir, "../spike/run.ts"), "--library", library, "--package", dir,
     "--workers", "8", "--iterations", "200", "--cycles", "3"],
    { env, stdout: "pipe", stderr: "pipe" },
  );
  return { code: run.exitCode, out: run.stdout.toString(), err: run.stderr.toString() };
}

describe.skipIf(!have)("the runtime C API from bun:ffi", () => {
  for (const [name, signal] of [["the default signal (SIGURG)", ""], ["SIGUSR2", "SIGUSR2"], ["preemption off", "off"]]) {
    test(`workers, restart and reload in flight with ${name}`, () => {
      const r = spike(signal);
      expect(r.code, r.out + r.err).toBe(0);
      expect(r.out).toContain("cycle 2: 8 workers x 200 calls ok");
      expect(r.out).toMatch(/update: [1-9]\d* reloads, \d+ deferred while calls were in flight, versions seen 1,2/);
      expect(r.out.trim().endsWith("ok")).toBe(true);
    });
  }
});
