// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - The client's week-2 spike, as a program: the runtime C API driven from
//   Bun with many workers, clean shutdown and restart, and
//   `codira_runtime_update` while calls are in flight.
//
//   bun spike/run.ts --library <libcodira_runtime.so> --package <dir> [--workers 8]
//        [--iterations 200] [--cycles 5]
//
// `--package` is a package built with `codira build` whose `src/mod.code` is
// `bindings/bun/spike/fixture/src/mod.code` (see `spike.test.ts`).

import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { openRuntime, Runtime } from "./capi";

const arg = (name: string, def?: string) => {
  const i = process.argv.indexOf(`--${name}`);
  return i >= 0 ? process.argv[i + 1] : def;
};
const library = arg("library")!;
const pkg = arg("package")!;
const workers = Number(arg("workers", "8"));
const iterations = Number(arg("iterations", "200"));
const cycles = Number(arg("cycles", "5"));
const n = 40;

const api = openRuntime(library);
const modLib = join(pkg, "target", "mod.codiralib");

function startWorkers(runtime: Runtime, count: number, collectEvery: number, shared?: SharedArrayBuffer) {
  return Array.from({ length: count }, (_, index) => {
    const w = new Worker(new URL("./worker.ts", import.meta.url).href);
    const done = new Promise<{ calls: number; versions: number[]; errors: string[] }>((resolve, reject) => {
      w.onmessage = (e) => resolve(e.data);
      w.onerror = (e) => reject(new Error(String(e.message)));
    });
    w.postMessage({
      library, runtime: Number(runtime.handle), n, collectEvery, shared, index,
      iterations: shared ? Infinity : iterations,
    });
    return { w, done };
  });
}

// 1. Many workers, clean shutdown, restart -----------------------------------
for (let cycle = 0; cycle < cycles; cycle++) {
  const rt = Runtime.create(api, modLib);
  const started = startWorkers(rt, workers, 10);
  const results = await Promise.all(started.map((s) => s.done));
  started.forEach((s) => s.w.terminate());
  const calls = results.reduce((a, r) => a + r.calls, 0);
  const errors = results.flatMap((r) => r.errors);
  if (errors.length) throw new Error(`cycle ${cycle}: ${errors.slice(0, 3).join("; ")}`);
  if (calls !== workers * iterations) throw new Error(`cycle ${cycle}: ${calls} calls`);
  rt.destroy();
  console.log(`cycle ${cycle}: ${workers} workers x ${iterations} calls ok, runtime destroyed and recreated`);
}

// 2. runtime_update while calls are in flight --------------------------------
{
  const src = join(pkg, "src", "mod.code");
  const original = readFileSync(src, "utf8");
  const rt = Runtime.create(api, modLib);
  // [stop flag, the version each worker saw last]: the workers run until told
  // to stop, which is once every one of them has run version 2.
  const shared = new SharedArrayBuffer(4 * (1 + workers));
  const flags = new Int32Array(shared);
  const started = startWorkers(rt, workers, 25, shared);
  const finished = Promise.all(started.map((s) => s.done));
  let updates = 0;
  let deferred = 0;
  let built = false;
  const t0 = Date.now();
  try {
    while (!Array.from({ length: workers }, (_, i) => Atomics.load(flags, 1 + i)).every((v) => v === 2)) {
      if (Date.now() - t0 > 120_000) throw new Error(`update: the workers never ran version 2 (${updates} reloads, ${deferred} deferred, built=${built})`);
      if (!built && updates + deferred > 20) {
        // Version 2, written over the library the runtime loaded version 1 from.
        writeFileSync(src, original.replace("version() -> i64 { 1 }", "version() -> i64 { 2 }"));
        const b = Bun.spawnSync([process.env.CODIRA ?? "codira", "build", "--manifest-path", join(pkg, "codira.toml")], {
          env: process.env,
          stderr: "pipe",
        });
        if (b.exitCode !== 0) throw new Error(b.stderr.toString());
        built = true;
      }
      if (rt.update()) updates++;
      else deferred++;
      await Bun.sleep(1);
    }
  } finally {
    writeFileSync(src, original);
    Atomics.store(flags, 0, 1);
  }
  const results = await finished;
  started.forEach((s) => s.w.terminate());
  writeFileSync(src, original);
  const errors = results.flatMap((r) => r.errors);
  if (errors.length) throw new Error(`update: ${errors.slice(0, 3).join("; ")}`);
  const versions = new Set(results.flatMap((r) => r.versions));
  console.log(`update: ${updates} reloads, ${deferred} deferred while calls were in flight, versions seen ${[...versions]}`);
  rt.destroy();
}
console.log("ok");
