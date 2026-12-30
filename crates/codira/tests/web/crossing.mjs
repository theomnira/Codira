// Everything that crosses between JavaScript and Codira, built with
// `--mode dev`: every conversion, then with a collection at every allocation,
// then many times over to see that nothing is left behind.
const eq = (a, b, path = "") => {
  if (Object.is(a, b)) return;
  if (typeof a === "object" && a && b && typeof b === "object" && a.constructor?.name === b.constructor?.name) {
    const ka = Object.keys(a), kb = Object.keys(b);
    if (ka.join() !== kb.join()) throw new Error(`${path}: keys ${ka} / ${kb}`);
    return ka.forEach((k) => eq(a[k], b[k], `${path}.${k}`));
  }
  throw new Error(`${path}: ${String(a)} is not ${String(b)}`);
};
const throws = (f, name, text) => {
  try { f(); } catch (e) { if (e.name !== name || !e.message.includes(text)) throw new Error(`wrong error ${e.name} ${e.message}`); return e; }
  throw new Error(`did not throw: ${text}`);
};
const item = (i, extra = {}) => ({ id: BigInt(i), name: `item ${i} ü🎈`, tags: ["a", "", `t${i}`], parent: i % 2 ? null : `p${i}`, at: [i, `at ${i}`], ...extra });
globalThis.lookup = (name) => { if (name === "no") throw new Error("not found: no"); if (name === "odd") throw "a string"; return name === "null" ? null : item(name.length); };
globalThis.lookupLater = async (names) => { await new Promise((r) => setTimeout(r, 1)); if (names.includes("no")) throw new Error("later: no"); return names.map((n) => item(n.length)); };
const m = await import(globalThis.process?.argv[2] ?? globalThis.CODIRA_MODULE);
const { codira } = m;
class Bus { log = []; emit(name, it) { this.log.push(it); m.nothing(); return [name, it.name, String(it.id)]; } same(o) { return this === o; } }

async function round(k) {
  const s = m.store(), events = [];
  m.listen(s, (e) => { events.push(e); return true; });
  m.listen(s, (e) => { m.echo(e); return false; });
  for (let i = 0; i < 5; i++) eq(m.add(s, item(i)), 1);
  eq(m.items(s), [0, 1, 2, 3, 4].map((i) => item(i)));
  eq(events, [0, 1, 2, 3, 4].map((i) => ({ type: "Added", item: item(i) })));
  eq(m.last(s), { type: "Added", item: item(4) });
  eq(m.last(m.store()), null);
  for (const e of [{ type: "Batch", value: [item(1), item(2)] }, { type: "None" }, { type: "Removed", id: -5n }]) eq(m.echo(e), e);
  const all = [[{ type: "None" }, null], [], [null, { type: "Added", item: item(3) }]];
  eq(m.echo_all(all), all);
  const results = [{ ok: true, value: item(1) }, { ok: false, error: "bad" }];
  eq(m.result(results), results);
  const f = m.compose((x) => `f${x}`, (x) => `g${x}`);
  eq(f("x"), "fg(x)");
  eq(m.compose(f, f)("y"), "fg(fg((y)))");
  const bus = new Bus();
  eq(m.notify(bus, item(7)), `x;${item(7).name};7;`);
  eq(bus.log[0], item(7));
  eq(m.emitters(bus)[1] === bus, true);
  eq(m.find("abc"), item(3)); eq(m.find("null"), null);
  eq(throws(() => m.find("no"), "CodiraError", "not found: no").error, "not found: no");
  eq(throws(() => m.find("odd"), "CodiraError", "a string").error, "a string");
  if (WebAssembly.Suspending) {
    eq(await m.find_all(s, ["ab", "c"]), 11);
    try { await m.find_all(s, ["no"]); throw new Error("did not throw"); } catch (e) { eq(e.name, "CodiraError"); eq(e.error, "later: no"); }
  }
  const typed = [new Int8Array([-1, 2]), new Uint16Array([65535]), new BigInt64Array([-1n]), new Float32Array([0.1]), [true, false], new Uint8Array([0, 255])];
  eq(m.numbers(...typed), typed);
  eq(m.numbers([-1, 2], [65535], [-1], [0.1], [true, false], [0, 255]), typed);
  const scalars = [-128, 255, -32768, 65535, 4294967295, -(2n ** 63n), 2n ** 64n - 1n, -(2n ** 127n), 2n ** 128n - 1n, 0.5, true, 4294967295];
  eq(m.scalars(...scalars), scalars);
  eq(m.u32_id(4294967295), 4294967295); eq(m.u64_id(2n ** 64n - 1n), 2n ** 64n - 1n); eq(m.i8_id(-128), -128); eq(m.u8_id(255), 255);
  eq(m.f32_id(0.1), Math.fround(0.1)); eq(m.bool_id(true), true); eq(m.i128_id(-5), -5n); eq(Object.is(m.f32_id(-0), -0), true);
  for (const t of ["", "a", "ß", "€", "🎈", "x".repeat(23) + "é", "é".repeat(50), "\0", "\ufeffbom"]) eq(m.text(t), [t, t + t, t.replace(/[a-z]/g, (c) => c.toUpperCase()), ""]);
  eq(m.text("a\ud800b")[0], "a\ufffdb");
  eq(m.fail(3), 3); eq(throws(() => m.fail(0), "CodiraError", "Removed").error, { type: "Removed", id: 9n });
  throws(() => m.panics(), "CodiraPanic", "index out of bounds");
  throws(() => m.call_twice(() => { throw new RangeError("mine"); }), "RangeError", "mine");
  throws(() => m.call_twice(() => { m.panics(); }), "CodiraPanic", "index out");
  let deep = 0; eq(m.call_twice(() => (deep++ < 20 ? m.call_twice(() => 1) : 0)), 4);
  throws(() => m.call_twice(() => "x"), "TypeError", "the result of a function given to Codira: expected an integer");
  throws(() => m.i8_id(128), "TypeError", "i8_id: a: expected an integer from -128 to 127, got 128");
  throws(() => m.u64_id(-1n), "TypeError", "u64_id: a"); throws(() => m.u64_id(2 ** 60), "TypeError", "u64_id: a");
  throws(() => m.text(5), "TypeError", "text: s: expected a string, got 5");
  throws(() => m.add(s, item(1, { tags: [1] })), "TypeError", "add: item: expected a string, got 1");
  throws(() => m.items({}), "TypeError", "items: s: expected a Store, got a Object");
  throws(() => new s.constructor(), "TypeError", "only Codira code can make this object");
  const t = m.store(); t.free(); t.free(); throws(() => m.items(t), "TypeError", "items: s: this Store was freed");
  const u = m.store(); eq(m.items(u), []); u[Symbol.dispose ?? Symbol.for("dispose")]();
  s.free();
}
await round(0);
const gc = globalThis.Bun ? () => Bun.gc(true) : globalThis.gc;
const settle = async () => {
  // What one heap frees may be all that kept something in the other alive.
  for (let i = 0; i < 12; i++) {
    gc?.();
    await new Promise((r) => setTimeout(r, 10));
    codira.memory();
  }
};
codira.stress(true);
for (let i = 0; i < 3; i++) await round(i);
codira.stress(false);
for (let i = 0; i < 300; i++) await round(i);
await settle();
if (gc) eq(codira.memory(), { bytes: 0, held: 0, values: 0 }, "left behind");
console.log("everything crosses");
