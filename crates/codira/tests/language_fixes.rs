//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - End-to-end tests, through the real `codira` binary, of language
//!   constructs the compiler used to accept without compiling them as
//!   written:
//!   - functions returning `never`: built and run, locally, as `extern "C"`
//!     declarations and across modules, on the LLVM backend and on the
//!     Cranelift `--jit` backend;
//!   - in-place parameters (`inout`, `mut`), which compiled to a copy and
//!     now change the caller's variable under an aliasing rule, while
//!     `out`, `mut T` and `&mut T` are rejected;
//!   - module-level `let` and `var`, which were dropped and are rejected;
//!   - assignment to a `let` binding, which is rejected, while what a `let`
//!     refers to but does not hold (a class field, an array element) stays
//!     assignable;
//!   - a call of a method or an associated function of another module's
//!     type, which stopped code generation with "unknown function": method
//!     calls never reached the dispatch table, and the receiver was left out
//!     of the boxing on both sides of a call through it;
//!   - a `()` field or enum payload (`Result[(), E]`), whose type the
//!     runtime could not load: it was given a structural type id that no
//!     module exports, instead of the runtime's own `()`.
//!   - an `if` chain whose last `else if` leaves on both branches, which
//!     crashed the code generator;
//!   - non-generic methods of another module's types (value structs,
//!     classes, enums), which could not be called from outside it;
//!   - a private function named like a C library function (`error`),
//!     which the dynamic linker bound to the C library's;
//!   - an assignment to an element or a field of a number or `bool`
//!     (`xs[f()] += 1`, `xs[f()] = v`), which evaluated the place's
//!     operands twice -- once to read the old value, once for the store --
//!     and crashed the code generator when the instance was a call result
//!     (`make().n += 1`);
//!   - a record literal naming its fields in another order than the
//!     declaration (`P { y: 2.5, x: 1 }`), whose values were stored by
//!     position, not by name.

use std::{
    path::Path,
    process::{Command, Output},
};

/// Writes a package whose `src/` holds `files` (`(name, source)` pairs).
fn package_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_language_fixes")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    for (name, source) in files {
        let path = dir.path().join("src").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    dir
}

/// Runs `codira <args..>` on the package in `dir`.
fn codira(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .env("CODIRA_JIT_TIMINGS", "1")
        .output()
        .expect("failed to spawn codira")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// `codira run` of `files`: its exit code, stdout and stderr.
fn run(files: &[(&str, &str)], args: &[&str]) -> (Option<i32>, String, String) {
    let dir = package_with(files);
    let mut all = vec!["run"];
    all.extend_from_slice(args);
    let output = codira(dir.path(), &all);
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

/// `codira check` of `files`: whether it succeeded, and its stderr.
fn check(files: &[(&str, &str)]) -> (bool, String) {
    let dir = package_with(files);
    let output = codira(dir.path(), &["check"]);
    (output.status.success(), text(&output.stderr))
}

// ---- `never` ---------------------------------------------------------------

/// The program that crashed the code generator ("could not convert return
/// value"): a function returning `never`, called on a path not taken.
#[test]
fn a_function_returning_never_builds_and_runs() {
    let program = r"
func stop() -> never { loop {} }
public func main() { if false { stop() } println(1) }
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "1\n");
}

/// `never` in one branch of an `if` that has a value, and as the operand
/// of `return`.
#[test]
fn never_where_a_value_is_expected() {
    let program = r"
func stop() -> never { loop {} }
func pick(c: bool) -> i64 { if c { 5 } else { stop() } }
func early(c: bool) -> i64 {
    if !c { return stop() }
    7
}
public func main() {
    println(pick(true))
    println(early(true))
}
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "5\n7\n");
}

/// An `extern "C"` function returning `never` (the runtime's `codira_exit`,
/// registered with a unit result) is called through the dispatch table,
/// and nothing after it runs.
#[test]
fn an_extern_function_returning_never_does_not_come_back() {
    let program = r#"
extern "C" {
    func codira_exit(code: i32) -> never;
}
public func main() {
    println(1)
    codira_exit(3)
    println(2)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(3), "{stderr}");
    assert_eq!(stdout, "1\n");
}

/// A `public` function returning `never` called from another module: its
/// reflected signature agrees with the caller's dispatch-table slot.
#[test]
fn a_function_returning_never_called_from_another_module() {
    let main = r"
import other.{fail_with}
public func main() {
    let x: i64 = if true { 3 } else { fail_with(9) }
    println(x)
    fail_with(5)
}
";
    let other = r#"
extern "C" {
    func codira_exit(code: i32) -> never;
}
public func fail_with(code: i32) -> never {
    codira_exit(code)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main), ("other.code", other)], &[]);
    assert_eq!(code, Some(5), "{stderr}");
    assert_eq!(stdout, "3\n");
}

/// The Cranelift backend compiles a call to a function returning `never`
/// (a trap after it) rather than falling back to LLVM.
#[test]
fn the_jit_compiles_never() {
    let program = r"
func stop() -> never { loop {} }
func pick(c: bool) -> i64 { if c { 5 } else { stop() } }
public func main() {
    if false { stop() }
    println(pick(true))
}
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &["--jit"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.contains("cranelift: compiled in"),
        "fell back to LLVM:\n{stderr}"
    );
    assert_eq!(stdout, "5\n");
}

// ---- in-place parameters -------------------------------------------------

/// `func bump(s: mut S)` used to compile and change only a copy. Mutable
/// reference types and `out` parameters are still rejected; `inout` and
/// `mut` parameters are in-place parameters (below).
#[test]
fn mutable_reference_types_and_out_parameters_are_rejected() {
    for (program, what) in [
        (
            "struct S { v: i64 }\nfunc bump(s: mut S) { s.v = s.v + 1 }\npublic func main() {}\n",
            "mutable references (`mut T`, `&mut T`) are not supported",
        ),
        (
            "struct S { v: i64 }\nfunc bump(s: &mut S) {}\npublic func main() {}\n",
            "mutable references (`mut T`, `&mut T`) are not supported",
        ),
        (
            "func set(out x: i64) {}\npublic func main() {}\n",
            "`out` parameters are not supported yet",
        ),
    ] {
        let (ok, stderr) = check(&[("mod.code", program)]);
        assert!(!ok, "accepted:\n{program}");
        assert!(stderr.contains(what), "{program}\n{stderr}");
    }
}

/// `inout x: T` (or `mut x: T`) changes the caller's variable: a local, a
/// field of a value struct held in one, passed on from one in-place
/// parameter to another, of a number, a value struct, a `String` and a
/// class reference (kept alive across collections). `--jit` falls back to
/// LLVM, naming the construct.
#[test]
fn in_place_parameters_change_the_callers_variable() {
    let program = r#"
struct Point { x: i64, y: i64 }
struct Line { from: Point, to: Point }
class Node { value: i64, next: Node? }

func bump(inout n: i64) { n += 1 }
func twice(inout n: i64) { bump(n); bump(n) }
func shift(mut p: Point, by: i64) { p.x += by; p.y = p.y * 2 }
func swap(inout a: i64, inout b: i64) { let t = a; a = b; b = t }
func label(inout s: String, n: i64) { s = f"{s}-{n}" }
func push(inout head: Node?, value: i64) { head = Node { value: value, next: head } }

extend Point {
    func add_to(self, inout total: i64) { total += self.x + self.y }
}

func sum(list: Node?) -> i64 {
    var total: i64 = 0
    var cursor = list
    while let node = cursor {
        total += node.value
        cursor = node.next
    }
    total
}

public func main() {
    var n: i64 = 1
    bump(n)
    twice(n)
    println(n)

    var line = Line { from: Point { x: 1, y: 2 }, to: Point { x: 10, y: 20 } }
    shift(line.to, 5)
    println(f"{line.to.x} {line.to.y} {line.from.x}")

    var a: i64 = 3
    var b: i64 = 4
    swap(a, b)
    println(f"{a} {b}")

    var s: String = "run"
    for i in 0..3 { label(s, i) }
    println(s)

    var head: Node? = nil
    for i in 0..20000 {
        push(head, i)
        let garbage: [i64] = [i, i, i, i]
    }
    println(sum(head))

    var total: i64 = 0
    line.from.add_to(total)
    println(total)
}
"#;
    let expected = "4\n15 40 1\n4 3\nrun-0-1-2\n199990000\n3\n";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, expected);

    let (code, stdout, stderr) = run(&[("mod.code", program)], &["--jit"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, expected);
    assert!(stderr.contains("an in-place parameter"), "{stderr}");
}

/// The aliasing rule: an argument passed in place is a mutable place of the
/// caller's own storage that no other argument mentions, and a function
/// taking one is called only from its own module, directly.
#[test]
fn in_place_arguments_must_be_exclusive_mutable_places() {
    let prelude = "struct P { x: i64 }\nclass C { v: i64 }\nfunc bump(inout n: i64) { n += 1 }\nfunc add(inout n: i64, m: i64) { n += m }\nfunc grow(inout s: String) { s = f\"{s}!\" }\n";
    for (body, what) in [
        ("let n: i64 = 1\n bump(n)", "bound with `let`; declare it with `var n`"),
        ("bump(1)", "must be a local variable or a field of a value struct"),
        ("var c = C { v: 1 }\n bump(c.v)", "must be a local variable or a field of a value struct"),
        ("var xs: [i64] = [1]\n bump(xs[0])", "must be a local variable or a field of a value struct"),
        ("var n: i64 = 1\n add(n, n)", "`n` is passed in place"),
        ("var s = \"text\"\n grow(s)", "its type must be exactly the parameter's"),
        ("var n: i64 = 1\n let f = bump", "cannot be used as a function value"),
        ("var n: i64 = 1\n let g = func() { bump(n) }", "captured"),
    ] {
        let program = format!("{prelude}public func main() {{\n {body}\n}}\n");
        let (ok, stderr) = check(&[("mod.code", &program)]);
        assert!(!ok, "accepted:\n{program}");
        assert!(stderr.contains(what), "{program}\n{stderr}");
    }

    let (ok, stderr) = check(&[(
        "mod.code",
        "extern \"C\" { func fill(mut x: i64); }\npublic func main() {}\n",
    )]);
    assert!(!ok);
    assert!(stderr.contains("cannot be `extern` or `@asm`"), "{stderr}");

    // The aliasing rule holds across modules too.
    let (ok, stderr) = check(&[
        ("mod.code", "import helper.{add}\npublic func main() {\n var n: i64 = 1\n add(n, n)\n}\n"),
        ("helper.code", "public func add(inout n: i64, m: i64) { n += m }\n"),
    ]);
    assert!(!ok);
    assert!(stderr.contains("`n` is passed in place"), "{stderr}");
}

/// A `public` function may take a parameter in place, and another module
/// may call it: the exported convention passes the address of the caller's
/// storage, with the signature recording the parameter as a mutable
/// pointer to its type. A number, a value struct, two in-place arguments,
/// and a `String` the other module writes into the caller's variable
/// (kept alive across collections).
#[test]
fn in_place_parameters_cross_modules() {
    let helper = r#"
public struct Point { public x: i64, public y: i64 }
public func bump(inout n: i64) { n += 1 }
public func shift(mut p: Point, by: i64) { p.x += by; p.y += by }
public func swap(inout a: i64, inout b: i64) { let t = a; a = b; b = t }
public func label(inout s: String, n: i64) { s = f"{s}-{n}" }
"#;
    let main = r#"
import helper.{bump, Point, shift, swap, label}
public func main() {
    var n: i64 = 1
    bump(n)
    bump(n)
    println(n)
    var p = Point { x: 1, y: 2 }
    shift(p, 10)
    println(p.x + p.y)
    var a: i64 = 3
    var b: i64 = 4
    swap(a, b)
    println(a * 10 + b)
    var s: String = "a"
    for i in 0..2000 {
        label(s, i % 3)
        if s.len() > 40 { s = "a" }
        let garbage: [i64] = [i, i]
    }
    println(s.len() > 0)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main), ("helper.code", helper)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "3\n23\n43\ntrue\n");
}

/// `std.hashlib.hasher` changes a program's hasher in place across the
/// module boundary: its FNV-1a agrees with `String`'s own `hash_value`
/// (FNV-1a of the bytes), the by-value `Hasher` trait agrees with the
/// in-place functions, and `reset` starts over.
#[test]
fn the_std_hasher_takes_the_hasher_in_place() {
    let main = r#"
import std.hashlib.hasher.{Hasher, AHasher, Fnv1aHasher, ahasher_new, ahasher_write_u64,
    ahasher_write_string, ahasher_finish, ahasher_reset, fnv1a_hasher_new,
    fnv1a_write_string, fnv1a_write_u64, fnv1a_finish, hash_with}
import std.hashlib.hash.{Hashable}
public func main() {
    let k = 42
    let text: String = f"hello {k}"
    var f = fnv1a_hasher_new()
    fnv1a_write_string(f, text)
    println(fnv1a_finish(f) == text.hash_value())
    var a = ahasher_new()
    ahasher_write_u64(a, 7)
    ahasher_write_string(a, text)
    let by_value = ahasher_new().write_u64(7).write_string(text).finish()
    println(ahasher_finish(a) == by_value)
    ahasher_reset(a)
    println(ahasher_finish(a) == ahasher_new().finish())
    var g = fnv1a_hasher_new()
    fnv1a_write_u64(g, (9 as u64).hash_value())
    println(hash_with(fnv1a_hasher_new(), 9 as u64) == fnv1a_finish(g))
    println(hash_with(ahasher_new(), 5 as u64) == ahasher_new().write_u64((5 as u64).hash_value()).finish())
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "true\ntrue\ntrue\ntrue\ntrue\n");
}

/// `std.atomic.atomic`: an atomic is a handle to a cell of a region, so
/// the copies spawned tasks receive share it: eight tasks adding 1000 each
/// leave 8000, and compare-exchange stores only on the expected value.
#[test]
fn std_atomics_are_shared_by_tasks() {
    let main = r#"
import std.atomic.atomic.{AtomicU64, AtomicI64, AtomicBool, MemoryOrder, atomic_fence, memory_order_name}
import std.memory.region.{region_new, region_free}
func add_many(counter: AtomicU64, n: i64) {
    for i in 0..n { let _ = counter.fetch_add(1, MemoryOrder.Relaxed) }
}
public func main() {
    let region = region_new()
    let counter = AtomicU64.new_in(region, 0)
    scope {
        for t in 0..8 { spawn add_many(counter, 1000) }
    }
    atomic_fence(MemoryOrder.SeqCst)
    println(counter.load(MemoryOrder.SeqCst))
    let signed = AtomicI64.new_in(region, -5)
    let missed = signed.compare_exchange(3, 9, MemoryOrder.AcqRel, MemoryOrder.Acquire)
    let won = signed.compare_exchange(-5, 9, MemoryOrder.AcqRel, MemoryOrder.Acquire)
    println(f"{missed.success} {won.success} {won.old_value}")
    println(signed.fetch_sub(10, MemoryOrder.SeqCst) + signed.load(MemoryOrder.SeqCst))
    let flag = AtomicBool.new_in(region, false)
    println(flag.exchange(true, MemoryOrder.SeqCst))
    println(flag.load(MemoryOrder.SeqCst))
    println(memory_order_name(MemoryOrder.AcqRel))
    let _ = region_free(region)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "8000\nfalse true -5\n8\nfalse\ntrue\nAcqRel\n");
}

/// A method's receiver on a value type is a copy of the caller's value, so
/// an assignment to it (or to a field of it) that nothing reads afterwards
/// is lost: an error naming both fixes. Assignments whose value is read
/// (returned, passed on, a loop's condition) and writes into shared
/// storage (a class's field, an array element) are not.
#[test]
fn lost_writes_to_a_receiver_are_errors() {
    let lost = r#"
struct S { x: i64, xs: [i64] }
extend S {
    func reset(self) { self.x = 0 }
    func bump(self) { self.x = self.x + 1 }
    func replace(self) { self = S { x: 0, xs: [] } }
    func next(self) -> i64 {
        let v = self.x
        self.x += 1
        v
    }
}
public func main() {}
"#;
    let (ok, stderr) = check(&[("mod.code", lost)]);
    assert!(!ok);
    assert_eq!(
        stderr.matches("error: this assignment is lost: the receiver of `").count(),
        4,
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "declare the receiver `inout self` to change the caller's variable, or return the \
             changed value (`-> S`, ending with `self`)"
        ),
        "{stderr}"
    );

    let kept = r#"
struct S { x: i64, xs: [i64] }
class C { n: i64 }
struct H { c: C }
extend S {
    func bumped(self) -> S { self.x += 1; self }
    func scaled_sum(self, k: i64) -> i64 { self.x = self.x * k; self.x + 1 }
    func set_first(self) { self.xs[0] = 7 }
    func drain(self) -> i64 {
        var total = 0
        while self.x > 0 { total += self.x; self.x -= 1 }
        total
    }
}
extend H {
    func touch(self) { self.c.n = 1 }
}
extend C {
    func reset(self) { self.n = 0 }
}
public func main() {}
"#;
    let (ok, stderr) = check(&[("mod.code", kept)]);
    assert!(ok, "{stderr}");
}

/// `inout self`: a value struct's method that changes the caller's
/// variable -- a counter, an iterator, a field of a struct held in a
/// variable, and from another module -- checked at the call like any
/// in-place argument, and refused on a class, a trait method or a receiver
/// that is not a mutable variable of the caller's.
#[test]
fn in_place_receivers() {
    let helper = r#"
public struct Counter { public n: i64 }
extend Counter {
    public func bump(inout self) { self.n += 1 }
    public func add(inout self, k: i64) -> i64 { self.n += k; self.n }
}
"#;
    let main = r#"
import helper.{Counter}
struct Pair { a: Counter, b: Counter }
struct Span { lo: i64, hi: i64 }
extend Span {
    func next(inout self) -> i64? {
        if self.lo >= self.hi { return nil }
        let v = self.lo
        self.lo += 1
        v
    }
}
extend Pair {
    func bump_both(inout self) { self.a.bump(); let _ = self.b.add(10) }
}
public func main() {
    var c = Counter { n: 1 }
    c.bump()
    c.bump()
    println(c.n)
    println(c.add(5))
    var p = Pair { a: Counter { n: 0 }, b: Counter { n: 0 } }
    p.bump_both()
    p.a.bump()
    println(p.a.n * 100 + p.b.n)
    var r = Span { lo: 3, hi: 6 }
    var total = 0
    while true {
        if let v = r.next() { total += v } else { break }
    }
    println(total)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main), ("helper.code", helper)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "3\n8\n210\n12\n");

    let wrong = r#"
struct Counter { n: i64 }
class Box { n: i64 }
trait Bumps { func bump(inout self); }
extend Counter {
    func add(inout self, k: i64) -> i64 { self.n += k; self.n }
}
extend Box {
    func clear(inout self) { self.n = 0 }
}
public func main() {
    let c = Counter { n: 1 }
    let _ = c.add(1)
    var d = Counter { n: 1 }
    let _ = d.add(d.n)
    let xs = [Counter { n: 1 }]
    let _ = xs[0].add(1)
}
"#;
    let (ok, stderr) = check(&[("mod.code", wrong)]);
    assert!(!ok);
    for message in [
        "`bump` takes a parameter in place, so it cannot be a trait method yet",
        "`clear` takes its receiver in place (`inout self`), which only a method of a value \
         struct can",
        "`c` is passed in place to `add`, which may change it, but it is bound with `let`",
        "`d` is passed in place to `add`, so no other operand of the call may use it",
        "the receiver of `add` is passed in place, so it must be a local variable or a field \
         of a value struct held in one",
    ] {
        assert!(stderr.contains(message), "{message}\n{stderr}");
    }

    // The verifier knows nothing of the receiver's new value; the
    // information-flow checker refuses a secret left in it.
    let analyses = r#"
struct Counter { n: i64 }
extend Counter {
    func bump(inout self) { self.n += 1 }
    func leak(inout self, key: secret i64) { self.n = key }
}
func unknown_after() -> i64
    ensures result == 1
{
    var c = Counter { n: 0 }
    c.bump()
    c.n
}
public func main() {}
"#;
    let (ok, stderr) = check(&[("mod.code", analyses)]);
    assert!(!ok);
    assert!(
        stderr.contains("postcondition might not hold: `result == 1`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the receiver is passed in place (`inout self`), but what it holds"),
        "{stderr}"
    );
}

/// The parameter conventions are contextual words: one followed by `:` is
/// the parameter's name (`func f(inout: i64)`), and stays usable as a name
/// in the body.
#[test]
fn convention_words_can_name_parameters() {
    let main = r#"
func f(inout: i64, read: bool, out: i64) -> i64 {
    if read { inout + out } else { 0 }
}
func g(inout n: i64) { n += 1 }
public func main() {
    var m: i64 = 1
    g(m)
    println(f(m, true, 40))
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "42\n");
}

/// `std.builtin.traits` and `std.sys.assert_compare` import and run: a
/// program type implementing `Comparable` gets its default methods and
/// `==`/`<` through the bound, `assert_eq`/`assert_lt` compare values of any
/// such type (and fail with the message when they differ), and an
/// `Iterable` hands out a `dyn Iterator`.
#[test]
fn std_core_traits_and_comparing_assertions() {
    let main = r#"
import std.builtin.traits.{EqualityComparable, Comparable, Stringable, Iterable, Lengthable}
import std.sys.assert_compare.{assert_eq, assert_ne, assert_lt, assert_le}
import std.iter.iter.{Iterator, Counter}
struct Version { major: i64, minor: i64 }
extend Version: EqualityComparable {
    func eq(self, other: Version) -> bool { self.major == other.major && self.minor == other.minor }
}
extend Version: Comparable {
    func lt(self, other: Version) -> bool {
        self.major < other.major || (self.major == other.major && self.minor < other.minor)
    }
}
extend Version: Stringable {
    func to_string(self) -> String { f"{self.major}.{self.minor}" }
}
struct Upto { n: i64 }
extend Upto: Iterable[i64] {
    func iter(self) -> dyn Iterator[i64] { Counter.range(0, self.n) }
}
extend Upto: Lengthable {
    func len(self) -> usize { self.n as usize }
}
func newest[T: Comparable](a: T, b: T) -> T { if a < b { b } else { a } }
public func main() {
    let a = Version { major: 1, minor: 4 }
    let b = Version { major: 1, minor: 10 }
    assert_lt(a, b)
    assert_le(a, a)
    assert_ne(a, b)
    assert_eq(newest(a, b), b)
    let ge = a.ge(b)
    let le = a.le(b)
    let order = b.cmp(a)
    let text = newest(a, b).to_string()
    println(f"{ge} {le} {order} {text}")
    let it = Upto { n: 4 }.iter()
    var total = 0
    while true {
        if let v = it.next() { total += v } else { break }
    }
    let empty = Upto { n: 0 }
    let none = empty.is_empty()
    println(f"{total} {none}")
    assert_eq(a, b)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main)], &[]);
    assert_eq!(stdout, "false true 1 1.10\n6 true\n", "{stderr}");
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("expected the two values to be equal"),
        "{stderr}"
    );
}

/// Every analysis sees a call with in-place arguments as changing exactly
/// the variables passed in place: the verifier assumes nothing about their
/// new values (and keeps what it knows of every other variable), the
/// information-flow checker carries a `secret` parameter's taint back to
/// the caller and refuses a secret left in a non-`secret` one, and the
/// escape analysis counts what is written into one as escaping.
#[test]
fn in_place_parameters_in_the_analyses() {
    let (ok, stderr) = check(&[(
        "mod.code",
        r"
func bump(inout n: i64) { n += 1 }
func unknown_after() -> i64
    ensures result == 1
{
    var n: i64 = 0
    bump(n)
    n
}
func others_kept() -> i64
    ensures result == 5
{
    var n: i64 = 0
    var m: i64 = 5
    bump(n)
    m
}
func leak(inout out: u64, key: secret u64) { out = key }
func leak_branch(inout out: u64, key: secret u64) { if key > 3 { out = 1 } }
func keep(inout out: secret u64, key: secret u64) { out = key }
func show(x: u64) { println(x) }
public func main() {
    var a: u64 = 0
    keep(a, 7)
    show(a)
}
",
    )]);
    assert!(!ok);
    assert!(
        stderr.contains("postcondition might not hold: `result == 1`"),
        "{stderr}"
    );
    assert!(!stderr.contains("`result == 5`"), "{stderr}");
    assert_eq!(
        stderr
            .matches("the in-place parameter `out` is not `secret`")
            .count(),
        2 * 2,
        "{stderr}"
    );
    assert!(
        stderr.contains("secret value passed to a non-`secret` parameter of `show`"),
        "{stderr}"
    );

    let dir = package_with(&[(
        "mod.code",
        r"
class Box { v: i64 }
func fill(inout b: Box?) { b = Box { v: 1 } }
func caller() -> i64 {
    var slot: Box? = nil
    let mine = Box { v: 3 }
    fill(slot)
    mine.v
}
public func main() { println(caller()) }
",
    )]);
    let output = codira(dir.path(), &["build", "--frame-alloc", "--explain-alloc"]);
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        stdout.contains(
            "in `fill`: class `Box`: escapes: written to the in-place parameter `b`, which the caller keeps"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("in `caller`: class `Box`: moved to the stack"), "{stdout}");
}

/// What a copy implements is still accepted: a receiver is a local copy,
/// and returning the new value is how to update one by copy.
#[test]
fn by_copy_updates_still_work() {
    let program = r"
struct S { v: i64 }
extend S {
    func bumped(self) -> S { self.v = self.v + 1; self }
}
func bump(s: S) -> S { S { v: s.v + 1 } }
public func main() {
    let s = S { v: 1 }
    let t = bump(s)
    println(s.v)
    println(t.v)
    println(t.bumped().v)
    println(t.v)
}
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "1\n2\n3\n2\n");
}

// ---- module-level bindings -----------------------------------------------

/// `public let LIMIT: i64 = 10;` used to be dropped without a word, and a
/// use of it was an undefined name. It is a constant now, readable across
/// modules; a module-level `var` is refused, saying why.
#[test]
fn module_level_bindings_are_constants_and_var_is_rejected() {
    let main = "import limits.{LIMIT}\npublic func main() { println(LIMIT * 2) }\n";
    let limits = "public let LIMIT: i64 = 10;\n";
    let (code, stdout, stderr) = run(&[("mod.code", main), ("limits.code", limits)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "20\n");

    let (ok, stderr) = check(&[("mod.code", "var COUNT: i64 = 0;\npublic func main() {}\n")]);
    assert!(!ok);
    assert!(
        stderr.contains("module-level `var` is not supported: `spawn`ed tasks run in parallel"),
        "{stderr}"
    );
}

// ---- `let` is immutable -------------------------------------------------

#[test]
fn assigning_to_a_let_binding_is_rejected() {
    for (body, name) in [
        ("let x = 1\n    x = 2", "x"),
        ("let x = 1\n    x += 2", "x"),
        ("let p = P { a: 1 }\n    p.a = 2", "p"),
        ("let x: i64\n    x = 1", "x"),
    ] {
        let program = format!("struct P {{ a: i64 }}\npublic func main() {{\n    {body}\n}}\n");
        let (ok, stderr) = check(&[("mod.code", &program)]);
        assert!(!ok, "accepted:\n{program}");
        assert!(
            stderr.contains(&format!(
                "cannot assign to `{name}`: it is bound with `let`"
            )),
            "{program}\n{stderr}"
        );
    }
}

/// `var`, `let mut`, a class field and an array element reached through a
/// `let` stay assignable, and run as before.
#[test]
fn what_a_let_does_not_hold_stays_assignable() {
    let program = r"
class C { n: i64 }
public func main() {
    var a = 1
    a += 1
    let mut b = 10
    b = b + 1
    let c = C { n: 5 }
    c.n = 6
    let xs = [1, 2, 3]
    xs[0] = 7
    println(a)
    println(b)
    println(c.n)
    println(xs[0])
}
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "2\n11\n6\n7\n");
}

// ---- methods of another module's types ------------------------------------

/// Methods and associated functions of types declared in another module:
/// a value-struct receiver, `String` arguments and results, a value-struct
/// result, a class receiver and an associated function, all called through
/// the dispatch table.
#[test]
fn methods_of_another_modules_types_are_called() {
    let shapes = r#"
public struct Size { public w: i64, public h: i64 }
public class Counter { public n: i64 }

extend Size {
    public func area(self) -> i64 { self.w * self.h }
    public func describe(self, unit: String) -> String { f"{self.w}x{self.h} {unit}" }
    public func doubled(self) -> Size { Size { w: self.w * 2, h: self.h * 2 } }
    public func square(side: i64) -> Size { Size { w: side, h: side } }
}

extend Counter {
    public func bump(self, by: i64) -> i64 {
        self.n += by
        self.n
    }
}
"#;
    let main = r#"
import shapes.{Size, Counter}
public func main() {
    let s = Size { w: 2, h: 3 }
    println(s.area())
    println(s.describe("cm"))
    let d = s.doubled()
    println(d.w, " ", d.h, " ", d.area())
    let q = Size.square(4)
    println(q.area())
    let c = Counter { n: 1 }
    println(c.bump(2), " ", c.bump(3), " ", c.n)
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", main), ("shapes.code", shapes)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "6\n2x3 cm\n4 6 24\n16\n3 6 6\n");
}

// ---- the unit type in a layout ----------------------------------------------

/// `()` as an enum payload, in a generic instantiation and as a struct field.
#[test]
fn a_unit_payload_or_field_loads_and_runs() {
    let program = r#"
enum R[T, E] { Ok(T), Err(E) }
enum U { A(()), B }
struct S { unit: (), n: i64 }

func f(fail: bool) -> R[(), i64] {
    if fail { R.Err(4) } else { R.Ok(()) }
}

public func main() {
    let s = S { unit: (), n: 2 }
    match f(false) { R.Ok(_) -> println("ok ", s.n), R.Err(e) -> println(e) }
    match f(true) { R.Ok(_) -> println("ok"), R.Err(e) -> println("err ", e) }
    match U.A(()) { U.A(_) -> println("a"), U.B -> println("b") }
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "ok 2\nerr 4\na\n");
}

// ---- `if` chains whose last two branches diverge ---------------------------

/// An `else if` whose own branches both leave (`continue` and `return`)
/// ends an `if` chain that the enclosing `if` merges after: it used to
/// leave the code generator in a block it had removed from the function,
/// and the build panicked ("called `Result::unwrap()` on an `Err` value").
#[test]
fn an_if_chain_ending_in_two_diverging_branches_compiles() {
    let program = r#"
func step(x: i64) -> i64 {
    var i = 0
    var total = 0
    while i < 10 {
        if x == 1 {
            total += 1
        } else if x == 2 {
            i += 2
            continue
        } else {
            return -1
        }
        i += 1
    }
    total
}

func word(x: i64) -> String {
    var out = "".to_string()
    var i = 0
    while i < 3 {
        if x == 1 {
            out += "a"
        } else if x == 2 {
            if i == 0 { out += "b" } else { out += "c" }
            i += 1
            continue
        } else {
            return "none".to_string()
        }
        i += 1
    }
    out
}

public func main() {
    println(step(1), " ", step(2), " ", step(3))
    println(word(1), " ", word(2), " ", word(3))
}
"#;
    for level in ["0", "2"] {
        let (code, stdout, stderr) = run(&[("mod.code", program)], &["-O", level]);
        assert_eq!(code, Some(0), "-O {level}: {stderr}");
        assert_eq!(stdout, "10 0 -1\naaa bcc none\n", "-O {level}");
    }
}

// ---- methods called from another module ------------------------------------

/// The module a program calls methods of: a value struct, a class and an
/// enum with methods, three of them called `len`, and a method and a free
/// function both called `same`.
const SHAPES: &str = r#"
public struct Point {
    public x: i64,
    public y: i64,
}

extend Point {
    public func len(self) -> i64 { self.x * self.x + self.y * self.y }
    public func shifted(self, by: i64) -> Point { Point { x: self.x + by, y: self.y + by } }
    public func label(self) -> String {
        let x = self.x
        let y = self.y
        f"({x}, {y})"
    }
    public func same(self, other: Point) -> bool { self.x == other.x && self.y == other.y }
}

public class Bag {
    items: [i64],
}

extend Bag {
    public func new() -> Bag { Bag { items: [] } }
    public func add(self, item: i64) { self.items.push(item) }
    public func len(self) -> usize { self.items.len() }
    public func total(self) -> i64 { self.items.fold(0, func(a, x) { a + x }) }
}

public enum Shape {
    Dot
    Line(i64)
    Named(String)
}

extend Shape {
    public func len(self) -> i64 {
        match self {
            Shape.Dot -> 0,
            Shape.Line(n) -> n,
            Shape.Named(s) -> s.len() as i64,
        }
    }
    public func name(self) -> String {
        match self {
            Shape.Named(s) -> s,
            _ -> "anonymous".to_string(),
        }
    }
}

public func same(a: i64, b: i64) -> bool { a == b }
"#;

/// Non-generic methods of another module's types are called through the
/// dispatch table like its functions. They used to get no slot in it (the
/// build panicked with "unknown function"); a method with a value-struct
/// receiver was called with its receiver missing, and had no wrapper to
/// unbox it; and methods sharing a name with each other or with a free
/// function of their module were linked to one of them.
#[test]
fn methods_sharing_a_name_across_types_of_another_module_are_called() {
    let program = r#"
import shapes.{Point, Bag, Shape, same}

public func main() {
    let p = Point { x: 3, y: 4 }
    println(p.len(), " ", p.shifted(1).len(), " ", p.label(), " ", p.same(p.shifted(0)))
    let b = Bag.new()
    b.add(5)
    b.add(7)
    println(b.len(), " ", b.total())
    let s = Shape.Named("circle".to_string())
    let line = Shape.Line(9)
    let dot = Shape.Dot
    println(s.len(), " ", line.len(), " ", dot.len(), " ", s.name(), " ", dot.name())
    println(same(2, 2), " ", same(2, 3))
}
"#;
    for level in ["0", "2"] {
        let (code, stdout, stderr) = run(
            &[("mod.code", program), ("shapes.code", SHAPES)],
            &["-O", level],
        );
        assert_eq!(code, Some(0), "-O {level}: {stderr}");
        assert_eq!(
            stdout, "25 41 (3, 4) true\n2 12\n6 9 0 circle anonymous\ntrue false\n",
            "-O {level}"
        );
    }
}

// ---- private functions are local to their library --------------------------

/// A private function named like a C library function (`error`, `abs`)
/// is its module's own. It used to keep LLVM's default linkage, so a call
/// that was not inlined went through the dynamic linker to the C
/// library's `error(3)`, loaded first, which crashed in `printf`.
#[test]
fn a_private_function_named_like_a_c_function_is_not_interposed() {
    let checks = r"
public func check(values: [i64]) -> i64 {
    var total: i64 = 0
    for v in values {
        if v < 0 {
            total += error(v, 1)
        } else if v > 100 {
            total += error(v, 2)
        } else {
            total += abs(v - 50)
        }
    }
    total
}

func error(value: i64, kind: i64) -> i64 {
    var acc = value * kind
    var i: i64 = 0
    while i < kind * 3 {
        acc = acc * 31 + i
        i += 1
    }
    acc % 1000
}

func abs(x: i64) -> i64 { if x < 0 { -x } else { x } }
";
    let program = r"
import checks.{check}

public func main() {
    println(check([-3, 7, 250, 50, -1]))
}
";
    let error = |value: i64, kind: i64| {
        let mut acc = value * kind;
        for i in 0..kind * 3 {
            acc = acc * 31 + i;
        }
        acc % 1000
    };
    let expected = error(-3, 1) + 43 + error(250, 2) + error(-1, 1);
    for level in ["0", "2"] {
        let (code, stdout, stderr) = run(
            &[("mod.code", program), ("checks.code", checks)],
            &["-O", level],
        );
        assert_eq!(code, Some(0), "-O {level}: {stderr}");
        assert_eq!(stdout, format!("{expected}\n"), "-O {level}");
    }
}

// ---- assignment to an element or a field --------------------------------

const PLACE_OPERANDS_ONCE: &str = r#"
class C { v: i64 }
struct P { x: i32, y: i32 }
func f() -> i64 { println("f"); 0 }
func g(c: C) -> C { println("g"); c }
public func main() {
    let xs = [1, 2]
    xs[f()] += 5
    xs[f()] = xs[1] + 4
    println(xs[0])
    let c = C { v: 1 }
    g(c).v += 3
    g(c).v = g(c).v * 2
    println(c.v)
    var ps = [P { x: 1, y: 2 }]
    ps[f()].y *= 10
    println(ps[0].y)
    var b = [true]
    b[f()] = false
    var fl = [1.5]
    fl[f()] -= 0.25
    println(b[0], fl[0])
}
"#;

/// Each operand of the place of an assignment is evaluated once, on both
/// backends and at both optimization levels.
#[test]
fn an_assigned_place_is_evaluated_once() {
    let expected = "f\nf\n6\ng\ng\ng\n8\nf\n20\nf\nf\nfalse1.25\n";
    for args in [&[][..], &["-O", "0"], &["--jit"]] {
        let (code, stdout, stderr) = run(&[("mod.code", PLACE_OPERANDS_ONCE)], args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout, expected, "{args:?}");
    }
}

/// The element of a compound assignment is still checked before the right
/// operand runs, and reported at the assignment.
#[test]
fn an_assigned_element_is_checked_before_the_right_operand() {
    let program = r#"
func f() -> i64 { println("rhs"); 1 }
public func main() {
    var xs = [1, 2]
    xs[2] += f()
}
"#;
    for args in [&[][..], &["-O", "0"], &["--jit"]] {
        let (code, stdout, stderr) = run(&[("mod.code", program)], args);
        assert_eq!(code, Some(101), "{args:?}: {stderr}");
        assert_eq!(stdout, "", "{args:?}");
        assert!(
            stderr.contains(
                "panic at mod.code:5:5: index out of bounds: the length is 2 but the index is 2"
            ),
            "{args:?}: {stderr}"
        );
    }
}

// ---- record literals ---------------------------------------------------

/// A record literal stores each value in the field it names, whatever the
/// order, and evaluates the values in the order written.
#[test]
fn a_record_literal_stores_fields_by_name() {
    let program = r#"
class Foo { a: i64, b: i64 }
struct P { x: i64, y: f64, z: bool }
func p(x: i64) -> i64 { println(x); x }
public func main() {
    let f = Foo { b: p(4), a: p(3) }
    println(f.a, " ", f.b)
    let q = P { z: true, y: 2.5, x: 7 }
    println(q.x, " ", q.y, " ", q.z)
}
"#;
    for args in [&[][..], &["-O", "0"], &["--jit"]] {
        let (code, stdout, stderr) = run(&[("mod.code", program)], args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout, "4\n3\n3 4\n7 2.5 true\n", "{args:?}");
    }
}

// ---- postfix `^` (transfer) ------------------------------------------------

/// `x^` is the value of `x`, which is dead afterwards: a transfer per loop
/// iteration of a binding made in the loop runs, and a use after the
/// transfer is rejected.
#[test]
fn transfer_runs_and_kills_the_binding() {
    let source = r#"
func total(xs: [i64]) -> i64 { xs.sum() }
public func main() {
    var sum: i64 = 0
    for i in 0..3 {
        let row: [i64] = [i, i * 10]
        sum += total(row^)
    }
    let last: [i64] = [100]
    println(sum + total(last^))
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", source)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "133\n");

    let (ok, stderr) = check(&[(
        "mod.code",
        "func total(xs: [i64]) -> i64 { xs.sum() }\npublic func main() {\n let a: [i64] = [1]\n println(total(a^) + total(a))\n}\n",
    )]);
    assert!(!ok);
    assert!(stderr.contains("`a` is used after `a^` transferred it"), "{stderr}");
}

/// A number literal fits its type wherever it is written. Under `as` it is
/// typed at the target (`-9000000000 as i64` used to wrap as `i32` to
/// -410065408); everywhere, nested in calls, casts and branches too, one
/// that does not fit is an error rather than a silent wrap; directly under
/// unary minus a signed literal reaches the type's minimum; a finite float
/// beyond `f32` typed `f32` is an error rather than `inf`.
#[test]
fn number_literals_fit_their_types() {
    let program = r"
public func main() {
    println(9000000000 as i64)
    println(-9000000000 as i64)
    let min: i64 = -9223372036854775808
    println(min)
    println(-128 as i8)
    println(2.5 as i64)
    println(5 as f64)
    let small: f32 = 3.0e38
    println(small > 1e38)
}
";
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "9000000000\n-9000000000\n-9223372036854775808\n-128\n2\n5.0\ntrue\n"
    );

    for (line, ty) in [
        ("let e = 300 as u8", "u8"),
        ("let f = -129 as i8", "i8"),
        ("println(3000000000)", "i32"),
        ("if true { println(70000 as u16) }", "u16"),
        ("let n = -9223372036854775809 as i64", "i64"),
        ("let d: f32 = 1e40", "f32"),
        ("let k = 1e40 as f32", "f32"),
        ("let xs: [u8] = [1, 2, 256]", "u8"),
    ] {
        let program = format!("public func main() {{\n    {line}\n}}\n");
        let (ok, stderr) = check(&[("mod.code", &program)]);
        assert!(!ok, "accepted: {line}");
        assert!(
            stderr.contains(&format!("literal out of range for `{ty}`")),
            "{line}\n{stderr}"
        );
    }
}

/// The range check reaches a literal in every position, for every integer
/// width: a call argument, under `as`, an `if` branch, a `match` arm, a
/// closure body, an array element, a struct field initializer, a nested
/// block, a `return` and a compound assignment. (Codira has no default
/// parameter values.) The value one past the maximum is rejected in each;
/// the maximum itself is accepted.
#[test]
fn literal_range_checks_reach_every_position() {
    let widths: [(&str, u128); 8] = [
        ("i8", i8::MAX as u128),
        ("i16", i16::MAX as u128),
        ("i32", i32::MAX as u128),
        ("i64", i64::MAX as u128),
        ("u8", u8::MAX as u128),
        ("u16", u16::MAX as u128),
        ("u32", u32::MAX as u128),
        ("u64", u64::MAX as u128),
    ];
    let positions: [(&str, &str); 10] = [
        ("argument", "take(LIT)"),
        ("cast", "let v = LIT as T\n    take(v)"),
        ("if branch", "let v: T = if flag { LIT } else { 0 }\n    take(v)"),
        ("match arm", "let v: T = match flag { true -> LIT, false -> 0 }\n    take(v)"),
        ("closure body", "let f = func() -> T { LIT }\n    take(f())"),
        ("array element", "let xs: [T] = [0, LIT]\n    take(xs[0])"),
        ("struct field", "let h = Holder { v: LIT }\n    take(h.v)"),
        ("nested block", "let v: T = { let w: T = LIT; w }\n    take(v)"),
        ("return", "take(give())"),
        ("compound assignment", "var v: T = 0\n    v += LIT\n    take(v)"),
    ];
    for (ty, max) in widths {
        for (position, code) in positions {
            for (value, fits) in [(max, true), (max + 1, false)] {
                let body = code.replace("LIT", &value.to_string()).replace('T', ty);
                let give = format!("func give() -> {ty} {{ return {value} }}\n");
                let program = format!(
                    "struct Holder {{ v: {ty} }}\nfunc take(x: {ty}) {{}}\n{}public func main() {{\n    let flag = true\n    {body}\n}}\n",
                    if position == "return" { give.as_str() } else { "" },
                );
                let (ok, stderr) = check(&[("mod.code", &program)]);
                let reported = stderr.contains(&format!("literal out of range for `{ty}`"));
                if fits {
                    assert!(ok, "{ty} {value} rejected as {position}:\n{program}\n{stderr}");
                } else {
                    assert!(
                        !ok && reported,
                        "{ty} {value} accepted as {position}:\n{program}\n{stderr}"
                    );
                }
            }
        }
    }
}

/// A struct literal or constructor call of another module's class, in a
/// module that declares no types of its own, stopped code generation ("no
/// type table defined", then "unknown type"): only the group's own
/// declarations were collected into its type table, not the types its
/// literals allocate.
#[test]
fn another_modules_class_can_be_constructed() {
    let shapes = r"
public trait Tick { func tick(self) -> i64; }
public class Counter { public n: i64 }
extend Counter: Tick { func tick(self) -> i64 { self.n += 1; self.n } }
public struct Pair(public i64, public i64)
public func twice[T: Tick](t: T) -> i64 { t.tick() + t.tick() }
";
    let main = r"
import shapes.{Tick, Counter, Pair, twice}
public func main() {
    let c = Counter { n: 5 }
    println(c.n)
    println(twice(Counter { n: 0 }))
    let p = Pair(1, 2)
    println(p.0 + p.1)
}
";
    let (code, stdout, stderr) = run(&[("mod.code", main), ("shapes.code", shapes)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "5\n3\n3\n");
}

/// `if let <pattern> = <optional>` means "is present and matches", so `_`
/// there is a presence test, like a named binding. `if let _ = maybe` and
/// `while let _ = maybe` used to take the branch on `nil` (the `_` matched
/// the optional itself). Each refutable form, with `nil` and with a value:
/// `if let` and `while let` with `_`, a name, a nested `_` in a tuple and
/// in an enum payload; `match` arms, where `_` still matches `nil`. On the
/// LLVM backend and through `--jit` (which runs a `match` on LLVM).
#[test]
fn wildcard_patterns_on_optionals_test_presence() {
    let program = r"
enum Shape { Circle(i64), Square(i64) }
func none_i64() -> i64? { nil }
func some_i64() -> i64? { 5 }
func none_pair() -> (i64, i64)? { nil }
func some_pair() -> (i64, i64)? { (1, 2) }
func none_shape() -> Shape? { nil }
func some_shape() -> Shape? { Shape.Circle(3) }
func count_wild(start: i64) -> i64 {
    var left = start
    var n: i64 = 0
    while let _ = (if left > 0 { some_i64() } else { none_i64() }) { n += 1; left -= 1 }
    n
}
public func main() {
    if let _ = none_i64() { println(1) } else { println(0) }
    if let _ = some_i64() { println(1) } else { println(0) }
    if let x = none_i64() { println(x) } else { println(0) }
    if let x = some_i64() { println(x) } else { println(0) }
    if let (_, y) = none_pair() { println(y) } else { println(0) }
    if let (_, y) = some_pair() { println(y) } else { println(0) }
    if let (_, _) = none_pair() { println(1) } else { println(0) }
    if let (_, _) = some_pair() { println(1) } else { println(0) }
    if let Shape.Circle(_) = none_shape() { println(1) } else { println(0) }
    if let Shape.Circle(_) = some_shape() { println(1) } else { println(0) }
    if let Shape.Square(_) = some_shape() { println(1) } else { println(0) }
    println(count_wild(0))
    println(count_wild(3))
    let a = none_i64()
    let b = some_i64()
    match a { nil -> println(0), _ -> println(1) }
    match b { nil -> println(0), _ -> println(1) }
    match a { _ -> println(7) }
}
";
    let expected = "0\n1\n0\n5\n0\n2\n0\n1\n0\n1\n0\n0\n3\n0\n1\n7\n";
    for args in [&[][..], &["--jit"][..]] {
        let (code, stdout, stderr) = run(&[("mod.code", program)], args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout, expected, "{args:?}");
    }
}

/// `check = check ^ <-c` is xor with a received value (it parsed as the
/// transfer `check^` and a send), and a `<-a` that begins the line after a
/// `spawn f(a, n)` is its own receive (it parsed as a send continuing the
/// `spawn`).
#[test]
fn xor_with_a_receive_and_a_receive_on_its_own_line() {
    let program = r#"
func produce(ch: Channel[i64], n: i64) { for i in 0..n { ch <- i + 1 } }
public func main() {
    scope {
        let c = channel(4)
        spawn produce(c, 3)
        var check: i64 = 0
        check = check ^ <-c
        check = check ^ <-c
        check = check ^ <-c
        println(check)
    }
    scope {
        let a = channel(1)
        spawn produce(a, 1)
        <-a
    }
    println("done")
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "0\ndone\n");
}

/// A negative literal pattern matches the negative value: the unary minus
/// was dropped, so `-4 -> ..` matched `4` (and `E.Net(-4)` matched
/// `Net(4)`). Every integer width including `MIN`, `i128`, floats, enum
/// payloads and optionals; `-4` and `4` are different values to
/// exhaustiveness; a negative pattern on an unsigned type, `-` on a
/// non-number and an out-of-range pattern are errors; and a verified
/// function with such patterns checks. `--jit` runs a `match` on LLVM.
#[test]
fn negative_literal_patterns_match_negative_values() {
    let program = r"
enum E { Net(i64), Other }
func plain(x: i64) -> i64 { match x { -4 -> 1, 4 -> 2, _ -> 0 } }
func i32s(x: i32) -> i64 { match x { -1 -> 10, _ -> 0 } }
func i8s(x: i8) -> i64 { match x { -128 -> 1, 127 -> 2, _ -> 0 } }
func floats(x: f64) -> i64 { match x { -1.5 -> 1, 1.5 -> 2, _ -> 0 } }
func payload(e: E) -> i64 { match e { E.Net(-4) -> 1, E.Net(4) -> 2, E.Net(_) -> 3, E.Other -> 4 } }
func opt(o: i64?) -> i64 { match o { nil -> 0, -7 -> 1, _ -> 2 } }
func wide(x: i128) -> i64 { match x { -1 -> 1, _ -> 0 } }
func sign(x: i64) -> i64
    ensures result >= 0 && result <= 2
{
    match x { -1 -> 0, 0 -> 1, _ -> 2 }
}
public func main() {
    println(plain(-4)) println(plain(4)) println(plain(0)) println(i32s(-1)) println(i32s(1))
    println(i8s(-128)) println(i8s(127)) println(i8s(0))
    println(floats(-1.5)) println(floats(1.5)) println(floats(0.0))
    println(payload(E.Net(-4))) println(payload(E.Net(4))) println(payload(E.Net(5))) println(payload(E.Other))
    println(opt(nil)) println(opt(-7)) println(opt(7))
    println(wide(-1)) println(wide(1))
    println(sign(-1)) println(sign(1))
}
";
    let expected = "1\n2\n0\n10\n0\n1\n2\n0\n1\n2\n0\n1\n2\n3\n4\n0\n1\n2\n1\n0\n0\n2\n";
    for args in [&[][..], &["--jit"][..]] {
        let (code, stdout, stderr) = run(&[("mod.code", program)], args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout, expected, "{args:?}");
    }

    for (function, message) in [
        ("func a(x: u8) -> i64 { match x { -1 -> 1, _ -> 0 } }", "a negative pattern cannot match an unsigned `u8`"),
        ("func b(x: i8) -> i64 { match x { -129 -> 1, _ -> 0 } }", "literal out of range for `i8`"),
        ("func c(x: u8) -> i64 { match x { 300 -> 1, _ -> 0 } }", "literal out of range for `u8`"),
        ("func d(x: bool) -> i64 { match x { -true -> 1, _ -> 0 } }", "`-` in a pattern applies only to a number literal"),
        ("func e(x: i64) -> i64 { match x { -4 -> 1, 4 -> 2 } }", "`match` is not exhaustive"),
    ] {
        let program = format!("{function}\npublic func main() {{}}\n");
        let (ok, stderr) = check(&[("mod.code", &program)]);
        assert!(!ok, "accepted: {function}");
        assert!(stderr.contains(message), "{function}\n{stderr}");
    }
}

/// A name nested in a pattern binds an optional payload whole, `nil`
/// included, so `Result.Ok(found)` over a `Result[String?, E]` covers
/// `Ok(nil)` (the match used to be reported not exhaustive); after an arm
/// with `nil` at the same position (`Maybe(nil)`, then `Maybe(v)`) the name
/// binds the present value, as before; at the top of an arm or an `if let`
/// a name binds the payload, as before. Code that used such a name as the
/// payload is told how to fix it.
#[test]
fn a_nested_name_binds_an_optional_whole() {
    let program = r#"
enum E { Bad }
enum Token { Maybe(i64?), Other }
func get(c: i64) -> Result[String?, E] {
    if c == 0 { return Result.Err(E.Bad) }
    if c == 1 { return Result.Ok(nil) }
    let s: String = "found"
    Result.Ok(s)
}
func a(c: i64) -> String {
    match get(c) {
        Result.Ok(found) -> if let s = found { s } else { "absent" },
        Result.Err(e) -> "error",
    }
}
func pair(p: (i64?, i64)) -> i64 { match p { (x, y) -> if x == nil { y } else { x! + y } } }
func after_nil(t: Token) -> i64 { match t { Token.Maybe(nil) -> -1, Token.Maybe(v) -> v + 1000, Token.Other -> 0 } }
func top(o: i64?) -> i64 { match o { nil -> 0, x -> x + 1 } }
public func main() {
    println(a(0)) println(a(1)) println(a(2))
    println(pair((nil, 3))) println(pair((4, 3)))
    println(after_nil(Token.Maybe(nil))) println(after_nil(Token.Maybe(5))) println(after_nil(Token.Other))
    println(top(nil)) println(top(4))
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "error\nabsent\nfound\n3\n7\n-1\n1005\n0\n0\n5\n");

    let (ok, stderr) = check(&[(
        "mod.code",
        "enum E { Bad }\nfunc g(r: Result[i64?, E]) -> i64 { match r { Result.Ok(v) -> v + 1, Result.Err(_) -> 0 } }\npublic func main() {}\n",
    )]);
    assert!(!ok);
    assert!(
        stderr.contains("`v` is a `i64?` here: a name inside a pattern binds an optional whole"),
        "{stderr}"
    );
    assert!(stderr.contains("or unwrap it with `if let`"), "{stderr}");
}

/// `send func(A) -> R`: a function value that may cross to a task. A
/// closure gets the type where it is created, when everything it captures
/// crosses without a copy; a named function converts as it is; a `send
/// func` converts to the plain `func` of its signature. Handed to a task as
/// an argument and sent on a channel; refused, each with the reason: a
/// closure capturing an array or a class with a `var` field, a plain `func`
/// value where a `send func` is expected, and a plain `func` given to a
/// task.
#[test]
fn send_functions_cross_to_tasks() {
    let program = r#"
func double(x: i64) -> i64 { x * 2 }
func serve(h: send func(i64) -> i64, x: i64, results: Channel[i64]) { results <- h(x) }
func worker(jobs: Channel[send func(i64) -> i64], results: Channel[i64]) {
    let f = <-jobs
    results <- f(10)
}
public func main() {
    let base: i64 = 100
    let label: String = "x"
    let add_base: send func(i64) -> i64 = func(x: i64) -> i64 { x + base + label.len() as i64 }
    scope {
        let results = channel(4)
        spawn serve(add_base, 1, results)
        spawn serve(double, 21, results)
        let a = <-results
        let b = <-results
        println(a + b)
    }
    scope {
        let jobs = channel(1)
        let results = channel(1)
        spawn worker(jobs, results)
        jobs <- add_base
        println(<-results)
    }
    let plain: func(i64) -> i64 = add_base
    println(plain(0))
}
"#;
    let (code, stdout, stderr) = run(&[("mod.code", program)], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "144\n111\n101\n");

    let errors = r#"
class Counter { var n: i64 }
func serve_plain(h: func(i64) -> i64, x: i64) {}
public func main() {
    let xs: [i64] = [1, 2]
    let c = Counter { n: 0 }
    let a: send func(i64) -> i64 = func(x: i64) -> i64 { x + xs[0] }
    let b: send func(i64) -> i64 = func(x: i64) -> i64 { c.n + x }
    let p: func(i64) -> i64 = func(x: i64) -> i64 { x }
    let q: send func(i64) -> i64 = p
    scope {
        spawn serve_plain(p, 1)
    }
}
"#;
    let (ok, stderr) = check(&[("mod.code", errors)]);
    assert!(!ok);
    for expected in [
        "this closure is a `send func`, so it may run in another task, but it captures `xs`, a `[i64]`, which cannot cross to a task",
        "it captures `c`, a `Counter`, which cannot cross to a task",
        "a `send func` is expected, and this is a `func(i64) -> i64`",
        "a task cannot be given a `func(i64) -> i64`",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`:\n{stderr}");
    }
}
