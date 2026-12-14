// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - One worker of the runtime C API spike: attaches to a runtime the main
//   thread created, and in a loop builds a report (strings and a map) inside
//   `codira_thread_enter`/`codira_thread_leave`, roots it, reads it back
//   through Codira functions, collects now and then and unroots it.

import { CFunction, FFIType } from "bun:ffi";
import { openRuntime, Runtime } from "./capi";

declare const self: Worker;

self.onmessage = (event: MessageEvent) => {
  const job = event.data as {
    library: string; runtime: number; iterations: number; n: number; collectEvery: number;
    /** [stop flag, then the version each worker saw last]; absent for a fixed run. */
    shared?: SharedArrayBuffer;
    index: number;
  };
  const shared = job.shared ? new Int32Array(job.shared) : undefined;
  const api = openRuntime(job.library);
  const rt = Runtime.attach(api, job.runtime);
  let calls = 0;
  const seen = new Set<number>();
  const errors: string[] = [];
  // Compiling a binding is not free: keep one per function address (a reload
  // changes the address, and so gets a new one).
  const bound = new Map<unknown, any>();
  const bind = (fn: unknown, args: FFIType[], returns: FFIType) => {
    let f = bound.get(fn);
    if (!f) bound.set(fn, (f = CFunction({ ptr: fn as any, args, returns })));
    return f;
  };
  for (let i = 0; i < job.iterations && !(shared && Atomics.load(shared, 0)); i++) {
    rt.run(() => {
      // Look the functions up inside the window that calls them. A function
      // pointer is only good until the next reload, and a reload happens
      // exactly when no thread is between `codira_thread_enter` and
      // `codira_thread_leave`: a pointer fetched before the window can be
      // the old library's by the time the call is made.
      const build = rt.lookup("build_report")!;
      const total = rt.lookup("report_total")!;
      const keys = rt.lookup("report_keys")!;
      const version = rt.lookup("version")!;
      const buildFn = bind(build.fn, [FFIType.i64_fast], FFIType.ptr);
      const totalFn = bind(total.fn, [FFIType.ptr], FFIType.i64_fast);
      const keysFn = bind(keys.fn, [FFIType.ptr], FFIType.i64_fast);
      const versionFn = bind(version.fn, [], FFIType.i64_fast);
      const report = buildFn(job.n);
      rt.root(report!);
      const t = Number(totalFn(report));
      const k = Number(keysFn(report));
      const v = Number(versionFn());
      seen.add(v);
      if (shared) Atomics.store(shared, 1 + job.index, v);
      let want = 0;
      for (let j = 0; j < job.n; j++) want += j * j;
      if (t !== want || k !== job.n) errors.push(`iteration ${i}: total ${t} keys ${k} version ${v}`);
      if (job.collectEvery && i % job.collectEvery === 0) rt.collect();
      rt.unroot(report!);
      calls++;
      build.release(); total.release(); keys.release(); version.release();
    });
  }
  postMessage({ calls, versions: [...seen], errors });
};
