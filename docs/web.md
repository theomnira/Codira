# Codira for the web

The aim is that a program's browser interface, server and tools can all be
written in Codira, next to TypeScript while a code base moves over. This page
is the design: the decisions that carry risk, what has been built to test
them, what was measured, and what comes next.

The riskiest part was built first: a garbage-collected Codira program in
WebAssembly that exchanges rich values with JavaScript and waits for promises
in the middle of a call. That part works. Most of the rest does not exist yet
(see [What does not work](#what-does-not-work)).

## Use

```codira
import std.js.value.{Value};

public struct Point { x: f64, y: f64 }

extern "js" {
    @async
    @js("fetchPoints")
    func fetch_points(url: String) -> Result[[Point], String];

    @js("document.getElementById")
    func element(id: String) -> Value;

    @js("set textContent")
    func set_text(element: Value, text: String);
}

@export
@async
public func show_longest(url: String) -> Result[f64, String] {
    var longest = 0.0;
    for p in fetch_points(url)? {
        let d = p.x * p.x + p.y * p.y;
        if d > longest { longest = d; }
    }
    set_text(element("out"), f"{longest}");
    Result.Ok(longest)
}
```

```bash
codira build --target web
```

This writes `target/web/<name>.wasm`, `<name>.js` and `<name>.d.ts`. The same
three files load in a browser, Bun and Node:

```ts
import { show_longest } from "./target/web/app.js"; // show_longest(url: string): Promise<number>
```

`--mode dev` also exports `codira.memory()` and `codira.stress()`, which the
tests use to find leaks and references the collector does not know about.

- `@export` without an ABI exports a function to JavaScript. `@export("C")`
  and `codira bindgen` are unchanged.
- `extern "js"` declares JavaScript that Codira calls: a global
  (`console.log`), a member of a module (`extern "js:./chart.js"`), or with
  `@js(...)` a `new`, `get`, `set`, `call` or `value`.
- `@async` marks a declaration that returns a promise, and an export that may
  wait for one.

## npm modules

```bash
codira import-ts node_modules/chart/index.d.ts --module chart -o src/chart.code
```

This writes an `extern "js:chart"` module, imported with `import root.chart.*`.
A function stays a function (`Promise<T>` makes it `@async`); an object type
whose properties are all required data is a `struct`, copied; a class, or an
interface with methods, is a `class` with a function for its constructor and
for each method and property; a union of string literals is an `enum`; `any`,
`unknown` and the browser's own objects are `Value`.

An object type with an optional property, such as an options object, is a
`class` too: `x_new(..)` makes one from the required properties, `x_set_p`
sets a property and `x_get_p` reads it, `nil` if it is absent. A function with
optional parameters comes twice: `f` without them and `f_with` with them.

It never approximates a type. What has no exact form is left out and listed
with the reason, in the file and on stderr: generics, unions of different
types, types declared in another file, overloads and rest parameters.

Run over the 1,009 declaration files found on the development machine, it
crashed on none, and all 236 files it wrote declarations into passed
`codira check`. It declared 10,073 things and listed 8,881 notes, so **expect
to write part of a real library's declarations by hand**. Following imports
between files is what would help most.

A bare module name such as `chart` resolves in Bun and Node. In a browser it
needs an import map or a path, until `codira` bundles.

## Where it started

Checked in the repository before this work:

| claim | found |
|---|---|
| `@export("C")` functions work from Bun and Node-API addons with C types | yes |
| in an addon a panic is an exception | yes |
| through `bun:ffi` a panic ends the process | yes, and so does an allocation: Bun crashes with a segmentation fault. `bindgen` warns. |
| the addon host lacks text formatting and float printing | yes: the call fails with a message naming the missing service |
| the WebAssembly backend is not proven in a browser | it had no runtime: no allocation, strings or collector |
| standard library: 99 modules import, 20 fail, 48 planned | 100, 20 and 47 (`std.regex` was added since) |

## Decisions that carry risk

### One WebAssembly module for all three hosts

A native addon and a browser build would be two sets of semantics to keep
equal. `@export` therefore compiles to WebAssembly everywhere. The price is
speed where native code would win, and no threads yet. The native routes stay
for C-compatible functions.

### The heap is in linear memory, not WebAssembly GC

Compiled code lays objects out the same way for native and web targets, and a
move to WebAssembly GC would be a second backend. The web runtime has its own
mark-and-sweep collector (`crates/codira_web`). The compiler records each
function's live references in a shadow stack, because WebAssembly cannot scan
its own. The risk is that this is a collector we have to get right: see the
stress mode under [Tests](#tests).

### No serialization at the boundary

The compiler knows the offset of every field, so for each type that crosses it
writes JavaScript that reads and writes memory directly. There is no encoder
to run, and a type that cannot cross is an error of the build. The price is
that the generated code grows with the number of distinct types (see
[Size](#size)).

| Codira | JavaScript |
|---|---|
| `bool`, `f32`, `f64`, integers to 32 bits | `boolean`, `number`, range-checked |
| `i64`, `u64`, `i128`, `u128` | `bigint`; a safe-integer `number` is accepted |
| `String` | `string`, copied |
| `[u8]`, `[f64]`, … | typed arrays, copied |
| `[T]`, tuples | arrays, copied |
| `struct` | plain object, copied |
| `enum` | string union, or `{ type: "Circle", radius }` |
| `T?` | `T \| null` |
| `Result[T, E]` returned | `T`, or throws `CodiraError<E>` |
| `class` | an object that stands for it, not a copy |
| function | function, in both directions |

### Who owns memory

- **Values** (strings, arrays, structs, enums) are copied. Each side owns its
  copy, so neither can use the other's after it is freed.
- **Objects** (`class`) and **functions** stay where they are. JavaScript's
  wrapper keeps the Codira object alive until `free()`, `Symbol.dispose` or
  `FinalizationRegistry`. Use after `free()` throws.
- **JavaScript values** held by Codira are released when Codira's collector
  frees what holds them.
- **A cycle across the boundary is never freed**: a Codira object that holds a
  JavaScript function that holds that object. Neither collector sees the whole
  cycle. `free()` breaks it.

### Waiting uses JavaScript Promise Integration

Codira code that waits is ordinary direct code: no `async` colouring inside
the program, only on the boundary. Each waiting call has its own 64 KiB stack.
The risk is engine support. Chromium 158, Firefox 155, WebKit 26.6, Bun 1.4.4
and Node 24 have it; Node 22 does not, so calls that wait fail there with a
message. The alternative, rewriting functions into state machines, needs no
engine support and costs code size; it stays possible.

### Errors

- A returned `Err` throws `CodiraError<E>`, with the value in `.error`.
- A failed check, an overflow or an index out of bounds throws `CodiraPanic`
  with the file, line and column, and the module goes on.
- Stack overflow or an engine trap may stop the runtime half way through
  something, so the module refuses every later call.
- A JavaScript exception passes through Codira code, unless the declaration
  returns `Result`, which receives it.

### What is not proven

`extern "js"` is outside Codira's proof boundary. A value that comes back is
checked against the declared type when it is converted, with one exception: a
class declared over a `Handle` is not checked to be that kind of object.
Contracts on code that calls JavaScript may assume nothing about it.

## Measured

On 4 x86-64 cores with Bun 1.4.4 and Node 24.22.3. Times are the best of 7
runs of small kernels, which is not a benchmark suite.

### Speed

| | Bun | Node 24 | native Codira | C (`clang -O3`) |
|---|---:|---:|---:|---:|
| sieve to 20 million, ms | 144 | 133 | 123 | 113 |
| 20 million steps of float arithmetic, ms | 230 | 188 | 211 | 231 |
| 3 million short-lived objects, ms | 43 | 49 | 89 | |
| one call of `add(i32, i32)` from JavaScript, ns | 5 | 8 | | |
| a 12-byte string there and back, ns | 373 | 699 | | |
| a 1000-byte string there and back, ns | 911 | 1021 | | |

The sieve is 1.18 to 1.27 times C. The string round trip is the weakest
number: small strings cost far more than their bytes.

### Size

Gzipped, release build:

| program | WebAssembly | JavaScript |
|---|---:|---:|
| `add` | 171 B | 1.8 KB |
| every kind of value crossing (the test program) | 8.3 KB | 7.6 KB |

A release build **fails** when its JavaScript is over 10 KB gzipped
(`--max-glue` sets another limit). Each type that crosses adds a reader or a
writer, so the limit is a limit on how many do. With exported structs of five
fields each:

| structs | WebAssembly | JavaScript |
|---:|---:|---:|
| 1 | 2.7 KB | 3.5 KB |
| 10 | 2.8 KB | 4.0 KB |
| 40 | 2.9 KB | 5.3 KB |
| 100 | 3.2 KB | 8.0 KB |

At this shape the limit is reached near 130 structs. An application with more
needs the per-type code turned into compact tables read by shared code.

### Tests

- `crates/codira/tests/web.rs`: every kind of value both ways, waiting calls,
  an imported module, refusals and sizes, in Node and Bun.
- `scripts/web_browsers.cjs`: the same scripts in Chromium, Firefox and WebKit.
- The stress mode collects at every allocation and overwrites what is freed. A
  planted bug (building arguments while collection is allowed) makes it fail.
- After 1,500 rounds in Bun and Node the runtime holds no bytes and no
  handles. Browsers cannot be told to collect; their counts stay level instead
  of growing.
- `crates/codira/tests/differential.rs` compares random programs on the web
  with the native backends. It found one difference in 1,500 programs, a
  property of the target and not a miscompilation: see `usize` below.

## What does not work

- No typed bindings for the DOM, events, `fetch`, storage, history, timers or
  WebSocket. They are declared by hand, with `Value` where no class fits.
- `import-ts` reads one file at a time and leaves out generics and overloads
  (see [npm modules](#npm-modules)).
- No source maps. A panic names the Codira line; a debugger shows WebAssembly.
- No tasks, groups or channels on the web, no threads, and only the runtime
  services that printing, strings, arrays and collections need. A program that
  needs another is refused, with its name.
- `usize` and `isize` have 32 bits on the web. A cast from a wider integer
  keeps the low 32, as in C and Rust, so an index computed that way can differ
  from the native build.
- A waiting call has a fixed 64 KiB stack; deep recursion in one fails.
- No UI framework, server library, `codira dev`, component tests or
  `codira migrate`.

## Order of work

Each step is usable when it lands.

1. **Interop, completed**: `import-ts` following imports; compact per-type
   code so a large program fits the size limit; source maps.
2. **Browser**: typed bindings generated from WebIDL.
3. **UI**: first two small prototypes, fine-grained reactivity and a virtual
   DOM, measured on a table of 10,000 rows; then components, checked markup,
   server rendering, hydration and mounting inside and around React.
4. **Server**: HTTP, routing, WebSockets, validation, sessions and PostgreSQL,
   standalone and in Bun; typed calls from one definition.
5. **Tooling**: `new`, `dev`, `test`, bundling and editor support for markup.
6. **Migration**: `codira migrate`, which converts what it is sure of and
   lists the rest.

The proof is one application written twice, in React and TypeScript and in
Codira, with its sizes, load time, interaction delay, memory, throughput and
line counts published, including where Codira loses.
