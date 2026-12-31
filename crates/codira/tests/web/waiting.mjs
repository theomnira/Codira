// Calls that wait for promises, built with `--mode dev`: many at once, each on
// a stack of its own, with a collection at every allocation.
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
globalThis.sleep = sleep;
globalThis.fetchText = async (url) => {
  await sleep(url.length % 5);
  if (url.includes("bad")) throw new Error("no " + url);
  return `<${url}>`;
};
globalThis.makeResponse = (status) => ({ status, describe(p) { return `${p} ${this.status}`; } });
globalThis.navigatorName = "nav";
globalThis.callBack = (f) => f(1) + f(2);
const m = await import(globalThis.process?.argv[2] ?? globalThis.CODIRA_MODULE);

const is = (what, value, expected) => {
  if (value !== expected) throw new Error(`${what}: ${String(value)} is not ${String(expected)}`);
};
const rejects = async (what, call, name, text) => {
  try {
    await call();
  } catch (e) {
    if (e.name !== name || !e.message.includes(text)) throw new Error(`${what}: ${e.name} ${e.message}`);
    return;
  }
  throw new Error(`${what}: did not fail`);
};

// What needs no waiting, in every engine.
is("hosts", m.hosts(), "2.5 404 is 404 /a/b nav 811");
is("parse", m.bad_json("{}"), "ok");
is("parse error", m.bad_json("{") === "ok", false);
const object = { a: 1 };
is("a value comes back the same", m.keep(object), object);
is("churn", m.churn(100), 495000);
is("deep", m.deep(1000), 1000);

if (WebAssembly.Suspending) {
  m.codira.stress(true);
  const expected = (n) => `</${n}/1>+</${n}/2>:39800`;
  is("load", await m.load("x", 200), expected("x"));
  const many = await Promise.all(Array.from({ length: 40 }, (_, i) => m.load("n" + i, 200)));
  many.forEach((value, i) => is(`load ${i}`, value, expected("n" + i)));
  is("attempt", await m.attempt("good"), "ok <good>");
  is("attempt that fails", await m.attempt("bad"), "failed: no bad");
  await rejects("an exception passes through", () => m.load("bad", 3), "Error", "no /bad/1");
  is("checked", await m.checked(4), 8);
  await rejects("an Err rejects", () => m.checked(-4), "CodiraError", "negative");
  await rejects("a panic rejects", () => m.boom_later([1, 2], 7), "CodiraPanic", "index out of bounds");
  is("after a panic", await m.boom_later([1, 2], 1), 2);
  await rejects("waiting where it cannot", () => m.sync_wait(3), "CodiraPanic", "mark the exported function `@async`");
  is("nested", await m.nested((n) => m.churn(2) * 0 + n * 10, 4), 90);
  const mixed = [];
  for (let i = 0; i < 30; i++) {
    mixed.push(m.nested((n) => (m.churn(2), n), i));
    m.churn(1);
  }
  (await Promise.all(mixed)).forEach((value, i) => is(`mixed ${i}`, value, 2 * i + 1));
  m.codira.stress(false);
} else {
  await rejects("no suspension", () => m.load("x", 1), "CodiraPanic", "WebAssembly.");
}

// The end of this instance: the engine's stack is used up.
await rejects("too deep", () => m.deep(100000000), "CodiraPanic", "stack overflow");
await rejects("after it", () => m.churn(1), "CodiraPanic", "stack overflow");
console.log("calls wait and go on");
