// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 14, 2026
//
// Functionality:
// - The Codira runtime C API (`cpp/include/codira/runtime_capi.h`) bound
//   through `bun:ffi`, thin enough to read next to the header.
//
// Two facts about the ABI make this possible without a native shim:
// - a handle (`CodiraRuntime`, `CodiraFunction`, `CodiraErrorHandle`) is a
//   struct of one pointer, passed and returned in a register exactly like
//   the pointer itself;
// - `CodiraType` and `CodiraRuntimeOptions` are 16-byte structs of two
//   integer-class fields, which both the System V and the AArch64 calling
//   conventions pass in two consecutive integer registers: two arguments.

import { CFunction, dlopen, FFIType, ptr, read, type Pointer } from "bun:ffi";

const P = FFIType.ptr;

export function openRuntime(libraryPath: string) {
  const lib = dlopen(libraryPath, {
    codira_runtime_create: { args: [P, P, FFIType.u32, P], returns: P },
    codira_runtime_destroy: { args: [P], returns: P },
    codira_runtime_update: { args: [P, P], returns: P },
    codira_runtime_find_function_definition: { args: [P, P, FFIType.u64, P, P], returns: P },
    codira_function_fn_ptr: { args: [P, P], returns: P },
    codira_function_release: { args: [P], returns: P },
    codira_thread_enter: { args: [], returns: FFIType.void },
    codira_thread_leave: { args: [], returns: FFIType.bool },
    codira_gc_root: { args: [P, P], returns: P },
    codira_gc_unroot: { args: [P, P], returns: P },
    codira_gc_collect: { args: [P, P], returns: P },
    codira_error_destroy: { args: [P], returns: FFIType.void },
    codira_runtime_set_update_policy: { args: [P, FFIType.bool], returns: P },
    codira_runtime_set_update_min_prover_revision: { args: [P, FFIType.u32], returns: P },
    codira_runtime_update_decisions: { args: [P, P], returns: P },
    codira_runtime_last_update_refusal: { args: [P, P], returns: P },
    codira_string_destroy: { args: [P], returns: FFIType.void },
  });
  return lib.symbols;
}

export type CApi = ReturnType<typeof openRuntime>;

const cstr = (s: string) => Buffer.from(s + "\0");

/** Throws the message of a non-null error handle, after destroying it. */
export function check(api: CApi, handle: Pointer | null, what: string): void {
  if (!handle) return;
  const message = new (require("bun:ffi").CString)(handle).toString();
  api.codira_error_destroy(handle);
  throw new Error(`${what}: ${message}`);
}

export class Runtime {
  readonly handle: Pointer;
  private constructor(
    readonly api: CApi,
    handle: Pointer,
  ) {
    this.handle = handle;
  }

  static create(api: CApi, libraryPath: string): Runtime {
    const out = new BigUint64Array(1);
    check(api, api.codira_runtime_create(ptr(cstr(libraryPath)), 0, 0, ptr(out)), "runtime_create");
    return new Runtime(api, Number(out[0]) as unknown as Pointer);
  }

  /** Attaches to a runtime another thread created (the handle is a plain address). */
  static attach(api: CApi, handle: number): Runtime {
    return new Runtime(api, handle as unknown as Pointer);
  }

  destroy() {
    check(this.api, this.api.codira_runtime_destroy(this.handle), "runtime_destroy");
  }

  /** Reloads the library if it changed on disk. `false` while Codira code is running. */
  update(): boolean {
    const out = new Uint8Array(1);
    check(this.api, this.api.codira_runtime_update(this.handle, ptr(out)), "runtime_update");
    return out[0] !== 0;
  }

  /** Requires (or stops requiring) an update certificate before a reload. */
  requireUpdateCertificate(on: boolean) {
    check(this.api, this.api.codira_runtime_set_update_policy(this.handle, on), "runtime_set_update_policy");
  }

  /** Refuses a certificate written at a prover revision below `revision` (0 admits every one). */
  requireProverRevision(revision: number) {
    check(
      this.api,
      this.api.codira_runtime_set_update_min_prover_revision(this.handle, revision),
      "runtime_set_update_min_prover_revision",
    );
  }

  /** How many reloads were decided (admitted or refused) under the certificate policy. */
  updateDecisions(): number {
    const out = new BigUint64Array(1);
    check(this.api, this.api.codira_runtime_update_decisions(this.handle, ptr(out)), "runtime_update_decisions");
    return Number(out[0]);
  }

  /** Why the last reload was refused, one reason per line; `undefined` when it was admitted. */
  lastUpdateRefusal(): string | undefined {
    const out = new BigUint64Array(1);
    check(this.api, this.api.codira_runtime_last_update_refusal(this.handle, ptr(out)), "runtime_last_update_refusal");
    if (out[0] === 0n) return undefined;
    const text = Number(out[0]) as unknown as Pointer;
    const reasons = new (require("bun:ffi").CString)(text).toString();
    this.api.codira_string_destroy(text);
    return reasons;
  }

  /** A function's address, for calling through `CFunction`; `undefined` when absent. */
  lookup(name: string): { fn: Pointer; release(): void } | undefined {
    const bytes = Buffer.from(name);
    const found = new Uint8Array(1);
    const fn = new BigUint64Array(1);
    check(
      this.api,
      this.api.codira_runtime_find_function_definition(this.handle, ptr(bytes), bytes.length, ptr(found), ptr(fn)),
      `find_function_definition(${name})`,
    );
    if (!found[0]) return undefined;
    const def = Number(fn[0]) as unknown as Pointer;
    const addr = new BigUint64Array(1);
    check(this.api, this.api.codira_function_fn_ptr(def, ptr(addr)), "function_fn_ptr");
    return {
      fn: Number(addr[0]) as unknown as Pointer,
      release: () => check(this.api, this.api.codira_function_release(def), "function_release"),
    };
  }

  root(obj: Pointer) {
    check(this.api, this.api.codira_gc_root(this.handle, obj), "gc_root");
  }
  unroot(obj: Pointer) {
    check(this.api, this.api.codira_gc_unroot(this.handle, obj), "gc_unroot");
  }
  collect(): boolean {
    const out = new Uint8Array(1);
    check(this.api, this.api.codira_gc_collect(this.handle, ptr(out)), "gc_collect");
    return out[0] !== 0;
  }

  /** Runs `body` as Codira code: the runtime defers a reload until it returns. */
  run<T>(body: () => T): T {
    this.api.codira_thread_enter();
    try {
      return body();
    } finally {
      this.api.codira_thread_leave();
    }
  }
}

export { CFunction, read };
