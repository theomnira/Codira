//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Builds a Node-API addon with `codira bindgen --runtime node` and calls it
//!   from Node.js and from Bun, whichever are installed.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{path::Path, process::Command};

const LIBRARY: &str = r#"
@export("C")
public func echo_bool(x: bool) -> bool { x }
@export("C")
public func echo_i8(x: i8) -> i8 { x }
@export("C")
public func echo_u8(x: u8) -> u8 { x }
@export("C")
public func echo_i16(x: i16) -> i16 { x }
@export("C")
public func echo_u16(x: u16) -> u16 { x }
@export("C")
public func echo_i32(x: i32) -> i32 { x }
@export("C")
public func echo_u32(x: u32) -> u32 { x }
@export("C")
public func echo_i64(x: i64) -> i64 { x }
@export("C")
public func echo_u64(x: u64) -> u64 { x }
@export("C")
public func echo_isize(x: isize) -> isize { x }
@export("C")
public func echo_usize(x: usize) -> usize { x }
@export("C")
public func echo_f32(x: f32) -> f32 { x }
@export("C")
public func echo_f64(x: f64) -> f64 { x }
@export("C")
public func nothing() {}
@export("C")
public func mixed(a: i32, b: f64, c: bool, d: i64) -> f64 {
    if c { b + (a as f64) + (d as f64) } else { 0.0 }
}
/// A name JavaScript cannot declare.
@export("C")
public func delete(x: i32) -> i32 { x + 1 }
@export("C")
public func wide(x: i128) -> i128 { x }

// What needs a host: panics, memory, values computed once, other libraries.
struct Break { from: i64, percent: i32 }
public class Counter { value: i64 }
extern "C" { func labs(x: i64) -> i64; }
func breaks() -> [Break] { [Break { from: 10, percent: 5 }, Break { from: 50, percent: 12 }] }
func total() -> i64 { let mut t = 0; for b in breaks() { t += b.from; } t }
let all: i64 = total();
let undefined: i64 = 1 / (total() - 60);
func twice(f: func(i64) -> i64, x: i64) -> i64 { f(f(x)) }
@export("C")
public func percent(n: i64) -> i32 {
    let mut p = 0i32;
    for b in breaks() { if n >= b.from { p = b.percent; } }
    p
}
@export("C")
public func pick(i: i64) -> i64 { breaks()[i].from }
@export("C")
public func divide(a: i64, b: i64) -> i64 { a / b }
@export("C")
public func grown(n: i64) -> i64 {
    let mut a: [i128] = [];
    let mut i = 0;
    while i < n { a.push(i as i128); i += 1; }
    let mut sum = 0i128;
    for x in a { sum += x; }
    (sum as i64) + (a.len() as i64)
}
@export("C")
public func counted(n: i64) -> i64 { let c = Counter { value: n }; let d = c; d.value += 1; c.value }
@export("C")
public func computed() -> i64 { all }
@export("C")
public func impossible() -> i64 { undefined }
@export("C")
public func closed(n: i64) -> i64 { twice(func(x) { x * n }, 1) }
@export("C")
public func absolute(x: i64) -> i64 { labs(x) }
@export("C")
public func written(x: i64) -> i64 { x.to_string().len() as i64 }
"#;

const SCRIPT: &str = r#"
import assert from "node:assert/strict";
import { Worker, isMainThread, parentPort } from "node:worker_threads";
import native, * as lib from "./out/lib.mjs";

if (!isMainThread) {
  assert.throws(() => lib.divide(1, 0));
  parentPort.postMessage(lib.divide(lib.computed(), 10) + 1);
} else {
  // Every type, at both ends of its range.
  const small = [["i8", -128, 127], ["u8", 0, 255], ["i16", -32768, 32767], ["u16", 0, 65535],
                 ["i32", -2147483648, 2147483647], ["u32", 0, 4294967295]];
  for (const [type, low, high] of small) {
    const echo = native["echo_" + type];
    assert.equal(echo(low), low);
    assert.equal(echo(high), high);
    for (const bad of [low - 1, high + 1, 0.5, NaN, Infinity, -Infinity]) {
      assert.throws(() => echo(bad), RangeError, `${type} ${bad}`);
    }
    for (const bad of ["1", null, undefined, {}, 1n, true]) {
      assert.throws(() => echo(bad), TypeError, `${type} ${String(bad)}`);
    }
  }
  const safe = Number.MAX_SAFE_INTEGER;
  for (const type of ["i64", "isize"]) {
    const echo = native["echo_" + type];
    for (const x of [0, -1, 5000000000, safe, -safe]) assert.equal(echo(x), x);
    for (const x of [2n ** 63n - 1n, -(2n ** 63n), BigInt(safe) + 1n]) assert.equal(echo(x), x);
    assert.equal(echo(5n), 5);
    for (const bad of [2n ** 63n, -(2n ** 63n) - 1n, safe + 1, 1.5]) assert.throws(() => echo(bad), RangeError);
  }
  for (const type of ["u64", "usize"]) {
    const echo = native["echo_" + type];
    for (const x of [0, safe]) assert.equal(echo(x), x);
    for (const x of [2n ** 64n - 1n, 2n ** 63n]) assert.equal(echo(x), x);
    for (const bad of [2n ** 64n, -1n, -1, safe + 1]) assert.throws(() => echo(bad), RangeError);
    assert.throws(() => echo("5"), TypeError);
  }
  assert.equal(lib.echo_bool(true), true);
  assert.equal(lib.echo_bool(false), false);
  assert.throws(() => lib.echo_bool(1), TypeError);
  assert.equal(lib.echo_f64(0.1), 0.1);
  assert.ok(Number.isNaN(lib.echo_f64(NaN)));
  assert.equal(lib.echo_f32(0.1), Math.fround(0.1));
  assert.throws(() => lib.echo_f64("x"), TypeError);
  assert.equal(lib.nothing(), undefined);
  assert.equal(lib.mixed(1, 2.5, true, 3n), 6.5);

  // The bytes of a buffer: a view starts where the view does.
  const bytes = new Uint8Array(16);
  const start = BigInt(lib.echo_usize(bytes));
  assert.ok(start > 0n);
  assert.equal(BigInt(lib.echo_usize(bytes.buffer)), start);
  assert.equal(BigInt(lib.echo_usize(bytes.subarray(3))), start + 3n);
  assert.equal(BigInt(lib.echo_usize(new DataView(bytes.buffer, 4))), start + 4n);

  // The wrong number of arguments is not padded with `undefined`.
  assert.throws(() => lib.echo_i32(), /expected 1 argument, got 0/);
  assert.throws(() => lib.echo_i32(1, 2), /expected 1 argument, got 2/);

  // A reserved word is reachable through the default export only.
  assert.equal(native.delete(1), 2);
  assert.ok(!("delete" in lib));
  assert.ok(!("wide" in native));

  // Panics are exceptions, and the program goes on.
  const panics = (f, text) => assert.throws(f, (e) => e.code === "CODIRA_PANIC" && text.test(e.message), String(text));
  for (let round = 0; round < 3; round++) {
    assert.deepEqual([5, 10, 60].map((n) => lib.percent(n)), [0, 5, 12]);
    assert.equal(lib.pick(1), 50);
    panics(() => lib.pick(2), /`pick` panicked: index out of bounds: the length is 2 but the index is 2 \(mod\.code:\d+:\d+\)/);
    panics(() => lib.pick(-1), /the index is -1/);
    panics(() => lib.divide(1, 0), /zero/);
    assert.equal(lib.divide(7, 2), 3);
    // More memory than one block of the arena, and none of it kept.
    assert.equal(lib.grown(20000), 20000 * 19999 / 2 + 20000);
    assert.equal(lib.counted(4), 5);
    assert.equal(lib.computed(), 60);
    panics(() => lib.impossible(), round === 0 ? /zero/ : /computing it failed before/);
    assert.equal(lib.closed(3), 9);
    assert.equal(lib.absolute(-4), 4);
    panics(() => lib.written(12), /part of the Codira runtime/);
  }

  const worker = new Worker(new URL(import.meta.url));
  worker.on("message", (x) => { assert.equal(x, 7); console.log("ok"); worker.terminate(); });
}
"#;

fn codira(project: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(project.join("codira.toml"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "codira {args:?} failed:\n{stderr}");
    stderr
}

#[test]
fn an_addon_works_in_node_and_bun() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("out")).unwrap();
    std::fs::write(
        root.join("codira.toml"),
        "[package]\nname = \"addon\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/mod.code"), LIBRARY).unwrap();
    std::fs::write(root.join("main.mjs"), SCRIPT).unwrap();

    codira(root, &["build", "-O", "2"]);
    let addon = root.join("out/lib.node");
    let stderr = codira(
        root,
        &[
            "bindgen",
            "--runtime",
            "node",
            "-o",
            addon.to_str().unwrap(),
        ],
    );
    assert!(stderr.contains("wrote 26 bindings"), "{stderr}");
    assert!(stderr.contains("skipped `wide`"), "{stderr}");

    let types = std::fs::read_to_string(root.join("out/lib.d.mts")).unwrap();
    assert!(
        types.contains(
            "export declare function mixed(a0: number, a1: number, a2: boolean, a3: number | \
             bigint): number;"
        ),
        "{types}"
    );

    let mut ran = 0;
    let mut run = |runtime: &str| {
        let Ok(output) = Command::new(runtime).arg(root.join("main.mjs")).output() else {
            eprintln!("skipped: `{runtime}` is not on PATH");
            return;
        };
        assert!(
            output.status.success() && output.stdout == b"ok\n",
            "{runtime} failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        ran += 1;
    };
    run("node");
    run("bun");

    // Shipped side by side, away from the project the library was built in.
    let library = root.join("target/mod.codiralib");
    std::fs::rename(&library, root.join("out/mod.codiralib")).unwrap();
    run("node");
    run("bun");
    eprintln!("{ran} runs");

    // Without the library the addon says what is missing.
    std::fs::remove_file(root.join("out/mod.codiralib")).unwrap();
    if let Ok(output) = Command::new("node").arg(root.join("main.mjs")).output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains("could not load the Codira library"),
            "{stderr}"
        );
    }
}
