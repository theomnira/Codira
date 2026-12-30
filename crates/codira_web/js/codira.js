// What the JavaScript module of a Codira program is made of. The compiler
// copies the sections a program needs (`codira_codegen::web::glue`): each
// starts with a line that names what it defines, and a section is needed when
// something needed mentions one of its names. Comment lines are left out.

//@ M start
let M;
const start = (exports) => {
  M = exports;
  view = new DataView(M.memory.buffer);
  bytes = new Uint8Array(M.memory.buffer);
};

//@ view bytes V U
// The module's memory; growing it replaces the buffer.
let view, bytes;
const V = () => {
  if (view.buffer !== M.memory.buffer) {
    view = new DataView(M.memory.buffer);
    bytes = new Uint8Array(M.memory.buffer);
  }
  return view;
};
const U = () => (V(), bytes);

//@ CodiraPanic
/** A failed check, an overflow, an index out of bounds: a bug in the program. */
class CodiraPanic extends Error {
  constructor(message, file, line, column) {
    super(file ? `${message} (${file}:${line}:${column})` : message);
    this.name = "CodiraPanic";
    this.code = "CODIRA_PANIC";
    this.file = file;
    this.line = line;
    this.column = column;
  }
}

//@ CodiraError
/** The error of a Codira function that returned an `Err`. */
class CodiraError extends Error {
  constructor(error) {
    super(typeof error === "string" ? error : (error?.message ?? error?.type ?? show(error)));
    this.name = "CodiraError";
    this.error = error;
  }
}

//@ show
const show = (v) => {
  if (typeof v === "string") return JSON.stringify(v.length > 40 ? v.slice(0, 40) + "…" : v);
  if (typeof v === "object" && v !== null) return Array.isArray(v) ? "an array" : `a ${v.constructor?.name ?? "object"}`;
  return typeof v === "function" ? "a function" : String(v);
};

//@ at bad place
// What is being converted, for the message when it cannot be.
let at = "";
const place = (name) => (at = name);
const bad = (wanted, value) => {
  throw new TypeError(`${at}: expected ${wanted}, got ${show(value)}`);
};

//@ inside dirty HOME LOW ready home
// How many calls from Codira into JavaScript are running, and whether the
// module's stack pointer may be anywhere: a call that failed left it there
// (1), or calls that waited leave it wherever they are, any time (2).
let inside = 0;
let dirty = 0;
let broken;
let HOME;
const LOW = 8192;
const ready = () => {
  if (broken) throw broken;
  if (dirty && !inside) {
    M.__stack_pointer.value = HOME;
    M.codira_enter(0, LOW);
    dirty &= 2;
  }
};
const home = () => {
  HOME = M.__stack_pointer.value;
  M.codira_enter(0, LOW);
};

//@ saved enter leave
const saved = [];
// Space for `size` bytes (a multiple of 16) on the module's stack.
const enter = (size) => {
  ready();
  if (inside) {
    const chain = M.codira_chain();
    const limit = M.codira_limit();
    saved.push(chain, limit);
    // JavaScript is between this call and one that waits.
    if (limit & 1) M.codira_enter(chain, limit - 1);
  }
  const frame = (M.__stack_pointer.value -= size);
  if (size) U().fill(0, frame, frame + size);
  return frame;
};
const leave = (frame, size) => {
  M.__stack_pointer.value = frame + size;
  if (inside) {
    const limit = saved.pop();
    M.codira_enter(saved.pop(), limit);
  }
};

//@ left
// What to throw for an exception that ended a call into the module.
const left = (e) => {
  dirty |= 1;
  const overflow = e instanceof Error && /call stack|too much recursion/i.test(e.message);
  if (overflow || e instanceof WebAssembly.RuntimeError) {
    // It may have stopped the runtime half way through something.
    broken = new CodiraPanic(overflow ? "stack overflow: the call depth used up the stack" : e.message);
    broken.cause = e;
    return broken;
  }
  return e;
};

//@ paused
// Stops collections while `write` makes several objects.
const paused = (write) => {
  M.codira_pause(1);
  try {
    write();
  } finally {
    M.codira_pause(-1);
  }
};

//@ calls numbers settle go
const calls = new Map();
let numbers = 0;
const settle = (id) => calls.get(id)();
// Runs an export that may wait, on a stack of its own.
const go = (run, size, write, read) => {
  ready();
  const stack = M.codira_stack_new();
  const frame = stack + 65536 - size;
  const id = ++numbers;
  const before = M.__stack_pointer.value;
  const outer = before - 32;
  const free = () => {
    calls.delete(id);
    if (!broken) M.codira_stack_free(stack);
  };
  let result, promise;
  M.codira_wait_begin(outer);
  M.codira_enter(0, stack + LOW + 1);
  M.__stack_pointer.value = frame;
  U().fill(0, frame, frame + size);
  try {
    if (write) paused(() => write(frame));
    calls.set(id, () => (result = read?.(frame)));
    promise = run(id, frame);
  } catch (e) {
    promise = Promise.reject(e);
  }
  M.__stack_pointer.value = before;
  M.codira_wait_end(outer);
  return promise.then(
    () => (free(), result),
    (e) => {
      e = left(e);
      ready();
      free();
      throw e;
    },
  );
};

//@ promising
const promising = (f) =>
  WebAssembly.promising?.(f) ??
  (() => {
    throw new CodiraPanic("this engine has no WebAssembly.promising, which `@async` functions need");
  });

//@ failures throw_ waiting
const failures = new Map();
const throw_ = (id) => {
  const e = failures.get(id);
  failures.delete(id);
  throw e;
};
// An import whose promise the call waits for; `write` stores the result and
// `refuse`, if the function returns a `Result`, the error.
const waiting = (call, write, refuse) => {
  if (!WebAssembly.Suspending) {
    return () => {
      throw new CodiraPanic("this engine has no WebAssembly.Suspending, which `@async` functions need");
    };
  }
  return new WebAssembly.Suspending(async (...args) => {
    const out = args[args.length - 1];
    const failed = (e) => {
      if (refuse?.(out, e)) return 0;
      const id = ++numbers;
      failures.set(id, e);
      return id;
    };
    let promise;
    inside++;
    try {
      promise = call(...args);
    } catch (e) {
      promise = Promise.reject(e);
    } finally {
      inside--;
    }
    let status = 0;
    try {
      const value = await promise;
      ready();
      if (write) paused(() => write(out, value));
    } catch (e) {
      ready();
      status = failed(e);
    }
    dirty |= 2;
    return status;
  });
};

//@ out
// Runs JavaScript that Codira called.
const out = (call) => {
  inside++;
  try {
    return call();
  } finally {
    inside--;
  }
};

//@ D
// Entry `index` of the module's table of descriptors.
const D = (index) => V().getUint32(M.codira_types.value + 4 * index, true);

//@ r_bool w_bool c_bool n_bool
const c_bool = (v) => (typeof v === "boolean" ? v : bad("a boolean", v));
const n_bool = (v) => v !== 0;
const r_bool = (p) => V().getUint8(p) !== 0;
const w_bool = (p, v) => V().setUint8(p, c_bool(v));

//@ int
const int = (v, low, high) =>
  Number.isInteger(v) && v >= low && v <= high ? v : bad(`an integer from ${low} to ${high}`, v);

//@ big
const big = (v, low, high) => {
  const n = typeof v === "bigint" ? v : Number.isSafeInteger(v) ? BigInt(v) : bad("an integer", v);
  return n >= low && n <= high ? n : bad(`an integer from ${low} to ${high}`, v);
};

//@ c_i8 r_i8 w_i8
const c_i8 = (v) => int(v, -128, 127);
const r_i8 = (p) => V().getInt8(p);
const w_i8 = (p, v) => V().setInt8(p, c_i8(v));

//@ c_u8 r_u8 w_u8
const c_u8 = (v) => int(v, 0, 255);
const r_u8 = (p) => V().getUint8(p);
const w_u8 = (p, v) => V().setUint8(p, c_u8(v));

//@ c_i16 r_i16 w_i16
const c_i16 = (v) => int(v, -32768, 32767);
const r_i16 = (p) => V().getInt16(p, true);
const w_i16 = (p, v) => V().setInt16(p, c_i16(v), true);

//@ c_u16 r_u16 w_u16
const c_u16 = (v) => int(v, 0, 65535);
const r_u16 = (p) => V().getUint16(p, true);
const w_u16 = (p, v) => V().setUint16(p, c_u16(v), true);

//@ c_i32 r_i32 w_i32
const c_i32 = (v) => int(v, -2147483648, 2147483647);
const r_i32 = (p) => V().getInt32(p, true);
const w_i32 = (p, v) => V().setInt32(p, c_i32(v), true);

//@ c_u32 r_u32 w_u32 n_u32
const c_u32 = (v) => int(v, 0, 4294967295);
const n_u32 = (v) => v >>> 0;
const r_u32 = (p) => V().getUint32(p, true);
const w_u32 = (p, v) => V().setUint32(p, c_u32(v), true);

//@ c_i64 r_i64 w_i64
const c_i64 = (v) => big(v, -(1n << 63n), (1n << 63n) - 1n);
const r_i64 = (p) => V().getBigInt64(p, true);
const w_i64 = (p, v) => V().setBigInt64(p, c_i64(v), true);

//@ c_u64 r_u64 w_u64 n_u64
const c_u64 = (v) => big(v, 0n, (1n << 64n) - 1n);
const n_u64 = (v) => BigInt.asUintN(64, v);
const r_u64 = (p) => V().getBigUint64(p, true);
const w_u64 = (p, v) => V().setBigUint64(p, c_u64(v), true);

//@ r_i128 w_i128
const r_i128 = (p) => (V().getBigInt64(p + 8, true) << 64n) | V().getBigUint64(p, true);
const w_i128 = (p, v) => {
  v = big(v, -(1n << 127n), (1n << 127n) - 1n);
  V().setBigUint64(p, BigInt.asUintN(64, v), true);
  V().setBigInt64(p + 8, v >> 64n, true);
};

//@ r_u128 w_u128
const r_u128 = (p) => (V().getBigUint64(p + 8, true) << 64n) | V().getBigUint64(p, true);
const w_u128 = (p, v) => {
  v = big(v, 0n, (1n << 128n) - 1n);
  V().setBigUint64(p, BigInt.asUintN(64, v), true);
  V().setBigUint64(p + 8, v >> 64n, true);
};

//@ c_f64 r_f64 w_f64
const c_f64 = (v) => (typeof v === "number" ? v : bad("a number", v));
const r_f64 = (p) => V().getFloat64(p, true);
const w_f64 = (p, v) => V().setFloat64(p, c_f64(v), true);

//@ r_f32 w_f32
const r_f32 = (p) => V().getFloat32(p, true);
const w_f32 = (p, v) => V().setFloat32(p, c_f64(v), true);

//@ r_unit w_unit
const r_unit = () => undefined;
const w_unit = () => {};

//@ decoder text
const decoder = new TextDecoder("utf-8", { ignoreBOM: true });
const text = (p, length) => {
  const b = U();
  if (length < 24) {
    let s = "";
    let i = 0;
    for (; i < length && b[p + i] < 128; i++) s += String.fromCharCode(b[p + i]);
    if (i === length) return s;
  }
  return decoder.decode(b.subarray(p, p + length));
};

//@ r_str
const r_str = (p) => {
  const v = V();
  return text(v.getUint32(p, true), v.getUint32(p + 4, true));
};

//@ r_string
// A buffer (the address of a word that points at a length, a capacity and
// the bytes), a start and a length.
const r_string = (p) => {
  const v = V();
  const length = v.getUint32(p + 8, true);
  return length ? text(v.getUint32(v.getUint32(p, true), true) + 8 + v.getUint32(p + 4, true), length) : "";
};

//@ encoder w_string
const encoder = new TextEncoder();
// The first 8 bytes of a buffer are its owner's.
const w_string = (p, v) => {
  if (typeof v !== "string") bad("a string", v);
  let length = v.length;
  let buffer = M.new_array(D(BYTES), length + 8, 0);
  let data = V().getUint32(buffer, true) + 16;
  if (encoder.encodeInto(v, bytes.subarray(data, data + length)).read < length) {
    const encoded = encoder.encode(v);
    length = encoded.length;
    buffer = M.new_array(D(BYTES), length + 8, 0);
    data = V().getUint32(buffer, true) + 16;
    bytes.set(encoded, data);
  }
  const m = V();
  m.setUint32(p, buffer, true);
  m.setUint32(p + 4, 8, true);
  m.setUint32(p + 8, length, true);
};

//@ r_array
const r_array = (p, first, size, read) => {
  const v = V();
  const data = v.getUint32(v.getUint32(p, true), true);
  const array = new Array(v.getUint32(data, true));
  for (let i = 0, q = data + first; i < array.length; i++, q += size) array[i] = read(q);
  return array;
};

//@ w_array
const w_array = (p, v, type, first, size, write) => {
  if (!Array.isArray(v) && !ArrayBuffer.isView(v)) bad("an array", v);
  const length = v.length;
  const array = M.new_array(D(type), length, 0);
  V().setUint32(p, array, true);
  let q = V().getUint32(array, true) + first;
  for (let i = 0; i < length; i++, q += size) write(q, v[i]);
};

//@ r_typed
const r_typed = (p, first, Type) => {
  const v = V();
  const data = v.getUint32(v.getUint32(p, true), true);
  const start = data + first;
  return new Type(v.buffer.slice(start, start + v.getUint32(data, true) * Type.BYTES_PER_ELEMENT));
};

//@ w_typed
const w_typed = (p, v, type, first, Type, write) => {
  if (!(v instanceof Type)) return w_array(p, v, type, first, Type.BYTES_PER_ELEMENT, write);
  const array = M.new_array(D(type), v.length, 0);
  V().setUint32(p, array, true);
  U().set(new Uint8Array(v.buffer, v.byteOffset, v.byteLength), V().getUint32(array, true) + first);
};

//@ object
const object = (v, name) => {
  if (typeof v !== "object" || v === null) bad(name, v);
};

//@ index
// The number of the variant `name`.
const index = (names, name, type) => {
  const i = names.indexOf(name);
  return i < 0 ? bad(type, name) : i;
};

//@ refs unused ref forget
// The JavaScript values Codira holds, by handle.
const refs = [undefined];
let unused = 0;
const ref = (v) => {
  const handle = unused || refs.length;
  if (unused) unused = refs[handle];
  refs[handle] = v;
  return handle;
};
const forget = (handle) => {
  refs[handle] = unused;
  unused = handle;
};

//@ r_foreign w_foreign
const r_foreign = (p, handle) => {
  const v = V();
  return refs[v.getUint32(v.getUint32(v.getUint32(p, true), true) + handle, true)];
};
const w_foreign = (p, v, type, handle) => {
  const object = M.new(D(type), 0);
  const m = V();
  m.setUint32(p, object, true);
  m.setUint32(m.getUint32(object, true) + handle, ref(v), true);
};

//@ held state collected release wrap
// The JavaScript objects and functions that stand for a Codira object, by its
// address, so that one object is always the same value.
const held = new Map();
const state = Symbol("codira");
const release = (s) => {
  if (!s.handle || broken) return;
  ready();
  M.codira_release(s.handle);
  s.handle = 0;
  if (held.get(s.object)?.state === s) held.delete(s.object);
};
const collected = new FinalizationRegistry(release);
const wrap = (object, make) => {
  const known = held.get(object)?.value.deref();
  if (known) return known;
  const s = { object, handle: M.codira_hold(object) };
  const value = make(s);
  held.set(object, { state: s, value: new WeakRef(value) });
  collected.register(value, s, s);
  return value;
};

//@ Held r_held w_held
/** A Codira object. It is freed when JavaScript no longer refers to it, or by `free()`. */
class Held {
  constructor(s) {
    if (!s?.object) throw new TypeError("only Codira code can make this object");
    this[state] = s;
  }
  free() {
    collected.unregister(this[state]);
    release(this[state]);
  }
  [Symbol.dispose ?? Symbol.for("dispose")]() {
    this.free();
  }
}
const r_held = (p, Type) => wrap(V().getUint32(p, true), (s) => new Type(s));
const w_held = (p, v, Type) => {
  if (!(v instanceof Type)) bad(`a ${Type.name}`, v);
  if (!v[state].handle) throw new TypeError(`${at}: this ${Type.name} was freed`);
  V().setUint32(p, v[state].object, true);
};

//@ r_function
const r_function = (p, make) =>
  wrap(V().getUint32(p, true), (s) => {
    const call = make(() => {
      if (!s.handle) throw new TypeError("this function was freed");
      return s.object;
    });
    call[state] = s;
    return call;
  });

//@ w_function
const w_function = (p, v, type, cell) => {
  if (typeof v !== "function") bad("a function", v);
  const object = M.new(D(type), 0);
  const m = V();
  m.setUint32(p, object, true);
  const data = m.getUint32(object, true);
  m.setUint32(data, D(cell), true);
  m.setUint32(data + 4, ref(v), true);
};

//@ line print
let line = "";
const write_out = globalThis.process?.stdout?.write?.bind(process.stdout);
const print = (p, length) => {
  const s = text(p, length);
  if (write_out) return void write_out(s);
  line += s;
  const end = line.lastIndexOf("\n");
  if (end >= 0) {
    console.log(line.slice(0, end));
    line = line.slice(end + 1);
  }
};

//@ clock
const clock = (kind) => (kind ? performance.now() : Date.now());

//@ entropy
const entropy = () => crypto.getRandomValues(new Uint32Array(1))[0] | 0;

//@ panic
const panic = (message, length, file, fileLength, lineNumber, column) => {
  throw new CodiraPanic(text(message, length), file ? text(file, fileLength) : undefined, lineNumber, column);
};

//@ parse
const parse = (p, length) => {
  const s = text(p, length).toLowerCase();
  return /^[+-]?(inf|infinity)$/.test(s) ? (s[0] === "-" ? -Infinity : Infinity) : Number(s);
};

//@ exact
// `x` times a power of ten, as an integer, ties to even; `x` is finite and
// not negative.
const exact = (x, power) => {
  let exponent = 0;
  while (!Number.isInteger(x)) (x *= 2), exponent++;
  let n = BigInt(x) * 10n ** BigInt(Math.max(power, 0));
  const d = (1n << BigInt(exponent)) * 10n ** BigInt(Math.max(-power, 0));
  const q = n / d;
  const twice = 2n * (n - q * d);
  return twice > d || (twice === d && q & 1n) ? q + 1n : q;
};

//@ shortest
// The shortest digits that read back as `x`, in exponent form; `single` for
// an `f32`.
const shortest = (x, single) => {
  if (!single) return x.toExponential();
  for (let digits = 0; ; digits++) {
    const s = x.toExponential(digits);
    if (Math.fround(s) === x) return s;
    // Below a power of two the neighbours are closer than above it, and the
    // nearest short number may be on the wrong side.
    const [m, e] = s.split("e");
    const up = Number(`${m}e${e}`) + Number(`1e${e - digits}`);
    const above = up.toExponential(digits);
    if (Number(s) < x && Math.fround(above) === x) return above;
  }
};

//@ kept number take
let kept = "";
const number = (x, kind, precision) => {
  const single = (kind & 8) !== 0;
  kind &= 7;
  const sign = x < 0 || Object.is(x, -0) ? "-" : "";
  const a = Math.abs(x);
  if (kind === 4 && !Number.isFinite(x)) kept = "null";
  else if (Number.isNaN(x)) kept = "NaN";
  else if (a === Infinity) kept = `${sign}inf`;
  else if (kind === 1) {
    const doubled = a * 2 ** (precision + 1);
    const tie = Number.isInteger(doubled) && doubled % 2 === 1;
    if (a < 1e21 && precision <= 100 && !tie) kept = sign + a.toFixed(precision);
    else {
      const digits = exact(a, precision).toString().padStart(precision + 1, "0");
      const point = digits.length - precision;
      kept = sign + digits.slice(0, point) + (precision ? `.${digits.slice(point)}` : "");
    }
  } else if (kind === 3) {
    let e = a ? Number(a.toExponential(100).split("e")[1]) : 0;
    let digits = exact(a, precision - e).toString();
    if (digits.length > precision + 1) {
      e++;
      digits = digits.slice(0, -1);
    }
    digits = digits.padEnd(precision + 1, "0");
    kept = `${sign}${digits[0]}${precision ? `.${digits.slice(1)}` : ""}e${e}`;
  } else {
    const [m, e] = shortest(a, single).split("e");
    const power = Number(e);
    const small = kind === 4 ? -5 : -4;
    if (kind === 2 || (a && (power < small || power > 15))) kept = `${sign}${m}e${power}`;
    else {
      const digits = m.replace(".", "");
      if (power < 0) kept = `${sign}0.${"0".repeat(-power - 1)}${digits}`;
      else {
        const whole = digits.slice(0, power + 1).padEnd(power + 1, "0");
        kept = `${sign}${whole}.${digits.slice(power + 1) || "0"}`;
      }
    }
  }
  return kept.length;
};
const take = (p) => {
  const b = U();
  for (let i = 0; i < kept.length; i++) b[p + i] = kept.charCodeAt(i);
};

//@ load
const load = async (url, imports) => {
  const fs = url.protocol === "file:" && globalThis.process?.getBuiltinModule?.("node:fs");
  if (fs) return (await WebAssembly.instantiate(fs.readFileSync(url), imports)).instance.exports;
  const response = await fetch(url);
  if (!response.ok) throw new Error(`could not load ${url}: ${response.status}`);
  const { instance } =
    response.headers.get("content-type") === "application/wasm"
      ? await WebAssembly.instantiateStreaming(response, imports)
      : await WebAssembly.instantiate(await response.arrayBuffer(), imports);
  return instance.exports;
};

//@ developer
// In builds with `--mode dev` only, exported as `codira`: for tests.
const developer = {
  memory() {
    ready();
    M.codira_collect();
    let free = 0;
    for (let handle = unused; handle; handle = refs[handle]) free++;
    return { bytes: M.codira_statistic(0), held: M.codira_statistic(3), values: refs.length - 1 - free };
  },
  stress(on) {
    ready();
    M.codira_stress(on ? 1 : 0);
  },
};
