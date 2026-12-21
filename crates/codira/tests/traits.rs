//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - End-to-end tests of traits and bounded generics: the real `codira` binary
//!   builds and runs programs whose generic functions call trait methods on
//!   primitive, struct, class, enum and generic struct types, with default
//!   methods, supertraits, `where` clauses and traits declared in another
//!   module, and checks their output; a program that breaks a bound, or an
//!   effect promise through a bound, does not build.

use std::{path::Path, process::Command};

/// Writes a package whose `src/` holds `files` (`(name, source)` pairs).
fn package_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_traits")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    for (name, source) in files {
        std::fs::write(dir.path().join("src").join(name), source).unwrap();
    }
    dir
}

/// Runs `codira run` on the package in `dir` with `extra` arguments.
fn codira_run(dir: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .args(extra)
        .output()
        .expect("failed to spawn codira")
}

/// Builds and runs the program made of `files` with `extra` arguments, and
/// returns its stdout and stderr.
fn run_ok(files: &[(&str, &str)], extra: &[&str]) -> (String, String) {
    let dir = package_with(files);
    let output = codira_run(dir.path(), extra);
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    (stdout, stderr)
}

/// Builds the program and expects it to be rejected; returns stderr.
fn run_err(files: &[(&str, &str)]) -> String {
    let dir = package_with(files);
    let output = codira_run(dir.path(), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    assert!(
        !output.status.success(),
        "codira run succeeded, but should have been rejected:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("unreachable"),
        "a rejected program ran"
    );
    stderr
}

const SHAPES: &str = r#"
trait Shape {
    func area(self) -> i64;
    func describe(self) -> i64 { self.area() * 10 }
}

trait Named: Shape {
    func id(self) -> i64;
}

trait Make {
    func make() -> Self;
}

struct Rect { w: i64, h: i64 }
class Counter { var n: i64 }
struct Box[T] { v: T }

extend Rect: Shape {
    func area(self) -> i64 { self.w * self.h }
}
extend Rect: Named {
    func id(self) -> i64 { 7 }
}
extend Rect: Make {
    func make() -> Rect { Rect { w: 2, h: 5 } }
}
extend Counter: Shape {
    func area(self) -> i64 { self.n }
    // Overrides the default.
    func describe(self) -> i64 { 0 - self.n }
}
extend i64: Shape {
    func area(self) -> i64 { self * self }
}
extend Box[T: Shape]: Shape {
    func area(self) -> i64 { self.v.area() + 1000 }
}

func total[T: Shape](x: T) -> i64 { x.area() + x.describe() }
func named[T](x: T) -> i64 where T: Named { x.id() + total(x) }
func fresh[T: Shape + Make](x: T) -> i64 { T.make().area() + x.area() }
func nested[T: Shape](x: T) -> i64 { total(Box { v: x }) }

public func main() {
    let r = Rect { w: 3, h: 4 }
    let c = Counter { n: 5 }
    let n: i64 = 6
    println(total(r))
    println(total(c))
    println(total(n))
    println(total(Box { v: r }))
    println(named(r))
    println(fresh(r))
    println(nested(n))
    println(r.describe())
    c.n = 9
    println(total(c))
}
"#;

/// A generic function bounded by a trait runs the implementation for each
/// type it is instantiated at: a struct, a class (whose overriding
/// `describe` wins over the default), a primitive, and a generic struct
/// whose own implementation is bounded. Also a supertrait through a
/// `where` clause, `A + B` with an associated function called on the type
/// parameter, a bounded parameter passed on inside a generic struct, and a
/// default method called on a concrete type.
#[test]
fn bounded_generics_dispatch_to_each_implementation() {
    let (stdout, _) = run_ok(&[("mod.code", SHAPES)], &[]);
    assert_eq!(
        stdout,
        "132\n\
         0\n\
         396\n\
         11132\n\
         139\n\
         22\n\
         11396\n\
         120\n\
         0\n"
    );
}

const ORDERING: &str = r#"
public trait Eq {
    func eq(self, other: Self) -> bool;
    func ne(self, other: Self) -> bool { !self.eq(other) }
}

public trait Ord: Eq {
    func lt(self, other: Self) -> bool;
    func le(self, other: Self) -> bool { self.lt(other) || self.eq(other) }
}

public func largest[T: Ord](xs: [T]) -> T {
    var best = xs[0]
    for x in xs {
        if best.lt(x) { best = x }
    }
    best
}

public func count_equal[T: Eq](xs: [T], x: T) -> i64 {
    var n = 0
    for y in xs {
        if y.eq(x) { n += 1 }
    }
    n
}
"#;

const ORDERING_MAIN: &str = r#"
import ordering.{Eq, Ord, largest, count_equal}

enum Color {
    Red
    Green
    Custom(level: i64)
}

extend Color {
    func level(self) -> i64 {
        match self {
            Color.Red -> 1
            Color.Green -> 2
            Color.Custom(l) -> l
        }
    }
}

extend Color: Eq {
    func eq(self, other: Color) -> bool { self.level() == other.level() }
}

class Account { var balance: i64 }

extend Account: Eq {
    func eq(self, other: Account) -> bool { self.balance == other.balance }
}
extend Account: Ord {
    func lt(self, other: Account) -> bool { self.balance < other.balance }
}

extend f64: Eq {
    func eq(self, other: f64) -> bool { self == other }
}

public func main() {
    let cs = [Color.Red, Color.Custom(2), Color.Green, Color.Custom(1)]
    println(count_equal(cs, Color.Green))
    println(Color.Red.ne(Color.Green))
    let a = Account { balance: 10 }
    let b = Account { balance: 30 }
    let c = Account { balance: 20 }
    println(largest([a, b, c]).balance)
    println(a.le(Account { balance: 10 }))
    println(b.le(c))
    println(count_equal([1.5, 2.5, 1.5], 1.5))
}
"#;

/// Traits and generic functions declared in one module, implemented for an
/// enum, a class and `f64` in another: default methods (`ne`, `le`) reach
/// the implementations through `Self`, and a supertrait's method (`eq` of
/// `Eq` for `T: Ord`) is callable through the subtrait's bound.
#[test]
fn traits_cross_modules_with_defaults_and_supertraits() {
    let (stdout, _) = run_ok(
        &[("mod.code", ORDERING_MAIN), ("ordering.code", ORDERING)],
        &[],
    );
    assert_eq!(stdout, "2\ntrue\n30\ntrue\nfalse\n2\n");
}

/// The Cranelift backend does not compile trait-method calls or generic
/// functions: it says so and the program runs on LLVM, with the same
/// output.
#[test]
fn jit_falls_back_to_llvm_for_traits() {
    let source = r#"
trait Double {
    func double(self) -> i64;
}
extend i64: Double {
    func double(self) -> i64 { self * 2 }
}
func quad[T: Double](x: T) -> i64 { x.double() * 2 }
public func main() -> i64 {
    let n: i64 = 5
    quad(n)
}
"#;
    let (stdout, stderr) = run_ok(&[("mod.code", source)], &["--jit"]);
    assert_eq!(stdout, "20\n");
    assert!(
        stderr.contains("running on the LLVM backend"),
        "stderr: {stderr}"
    );
}

/// A call whose argument does not implement the bound is an error naming
/// the type, the trait and the parameter, and the program does not run.
#[test]
fn a_type_that_does_not_implement_the_bound_is_rejected() {
    let source = r#"
trait Shape {
    func area(self) -> i64;
}
struct Rect { w: i64, h: i64 }
struct Circle { r: i64 }
extend Rect: Shape {
    func area(self) -> i64 { self.w * self.h }
}
func total[T: Shape](x: T) -> i64 { x.area() }
public func main() {
    println("unreachable")
    println(total(Circle { r: 1 }))
}
"#;
    let stderr = run_err(&[("mod.code", source)]);
    assert!(
        stderr.contains(
            "the type `Circle` does not implement the trait `Shape`, which `total` requires of \
             its parameter `T`"
        ),
        "stderr: {stderr}"
    );
}

/// An implementation missing a method, or with the wrong signature, is
/// rejected where it is written.
#[test]
fn an_implementation_that_does_not_match_is_rejected() {
    let source = r#"
trait Shape {
    func area(self) -> i64;
    func scale(self, by: i64) -> Self;
}
struct Rect { w: i64, h: i64 }
extend Rect: Shape {
    func area(self) -> f64 { 1.0 }
}
public func main() { println("unreachable") }
"#;
    let stderr = run_err(&[("mod.code", source)]);
    assert!(
        stderr.contains("the implementation of `Shape` for `Rect` is missing the method `scale`"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(
            "`area` does not match its declaration in trait `Shape` (with `Self` = `Rect`): \
             expected `func(self) -> i64`, found `func(self) -> f64`"
        ),
        "stderr: {stderr}"
    );
}

/// The effect analysis cannot see which implementation a trait-method call
/// on a type parameter reaches, so a `@noalloc` function calling a bounded
/// generic function is rejected, with the reason; calling the
/// implementation directly is fine.
#[test]
fn noalloc_through_a_bound_is_rejected() {
    let source = r#"
trait Shape {
    func area(self) -> i64;
}
struct Rect { w: i64, h: i64 }
extend Rect: Shape {
    func area(self) -> i64 { self.w * self.h }
}
func total[T: Shape](x: T) -> i64 { x.area() }
@noalloc
public func direct(r: Rect) -> i64 { r.area() }
@noalloc
public func through_bound(r: Rect) -> i64 { total(r) }
public func main() { println("unreachable") }
"#;
    let stderr = run_err(&[("mod.code", source)]);
    assert!(
        stderr.contains(
            "a trait method called on a generic type, whose implementation is chosen per \
             instantiation and is not known here"
        ),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("`direct` is `@noalloc`"),
        "stderr: {stderr}"
    );
}

/// `bool`, `str` and `f32` implement a trait, and so does a generic class
/// whose implementation, and an inherent `extend` block, are bounded: the
/// bound holds in their methods and is checked where `Cell[str]` and
/// `Cell[Cell[bool]]` are used.
#[test]
fn primitives_and_a_bounded_generic_class() {
    let source = r#"
trait Weight {
    func weight(self) -> i64;
}
extend bool: Weight {
    func weight(self) -> i64 { if self { 1 } else { 0 } }
}
extend str: Weight {
    func weight(self) -> i64 { 100 }
}
extend f32: Weight {
    func weight(self) -> i64 { 3 }
}
class Cell[T] { var v: T }
extend Cell[T: Weight]: Weight {
    func weight(self) -> i64 { self.v.weight() * 2 }
}
extend Cell[T: Weight] {
    func heavy(self) -> bool { self.v.weight() > 1 }
}
func w[T: Weight](x: T) -> i64 { x.weight() }
public func main() {
    let f: f32 = 1.5
    println(w(true) + w(false) + w("hi") + w(f))
    let c = Cell { v: "x" }
    println(w(c))
    println(c.heavy())
    println(w(Cell { v: Cell { v: true } }))
}
"#;
    let (stdout, _) = run_ok(&[("mod.code", source)], &[]);
    assert_eq!(stdout, "104\n200\ntrue\n4\n");
}

const GENERIC_TRAITS: &str = r#"
trait Conv[T] {
    func conv(self) -> T;
    func conv_twice(self) -> [T] { [self.conv(), self.conv()] }
}
trait From[T] {
    func from(value: T) -> Self;
}
trait Eq[T] {
    func eq(self, other: T) -> bool;
}
trait Ord[T]: Eq[T] {
    func lt(self, other: T) -> bool;
    func le(self, other: T) -> bool { self.lt(other) || self.eq(other) }
}
struct Celsius { deg: i64 }
struct Fahrenheit { deg: i64 }
struct Wrap[T] { v: T }
extend Celsius: Conv[i64] {
    func conv(self) -> i64 { self.deg }
}
extend Celsius: Conv[f64] {
    func conv(self) -> f64 { self.deg as f64 + 0.5 }
}
extend Celsius: From[Fahrenheit] {
    func from(value: Fahrenheit) -> Celsius { Celsius { deg: (value.deg - 32) * 5 / 9 } }
}
extend Celsius: Eq[Celsius] {
    func eq(self, other: Celsius) -> bool { self.deg == other.deg }
}
extend Celsius: Ord[Celsius] {
    func lt(self, other: Celsius) -> bool { self.deg < other.deg }
}
extend Wrap[T]: From[T] {
    func from(value: T) -> Wrap[T] { Wrap { v: value } }
}
func as_i64[T: Conv[i64]](x: T) -> i64 { x.conv() }
func convert[S: Conv[U], U](x: S) -> U { x.conv() }
func make[T: From[U], U](u: U) -> T { T.from(u) }
func least[T: Ord[T]](a: T, b: T) -> T { if a.le(b) { a } else { b } }
public func main() {
    let c = Celsius { deg: 20 }
    let f: f64 = c.conv()
    let g: f64 = convert(c)
    let w: Wrap[i64] = make(5)
    let h: Celsius = make(Fahrenheit { deg: 212 })
    let k = Celsius.from(Fahrenheit { deg: 50 })
    let m = least(h, c)
    let twice: [i64] = c.conv_twice()
    println(f)
    println(g)
    println(w.v)
    println(h.deg)
    println(k.deg)
    println(m.deg)
    println(twice[1])
    println(as_i64(c))
}
"#;

/// A generic trait implemented by one type at several arguments: each call
/// reaches the implementation at the arguments inference finds -- from the
/// expected type (`let f: f64 = c.conv()`), from a bound (`T: Conv[i64]`),
/// from the one implementation a type has (`Wrap[T]: From[T]` decides the
/// `U` of `make` over the literal's default), through an associated
/// function named on the type (`Celsius.from`), a default method using the
/// parameter, and a generic supertrait (`Ord[T]: Eq[T]`).
#[test]
fn generic_traits_dispatch_by_their_arguments() {
    let (stdout, _) = run_ok(&[("mod.code", GENERIC_TRAITS)], &[]);
    assert_eq!(stdout, "20.5\n20.5\n5\n100\n10\n20\n20\n20\n");
    // Cranelift refuses by name, and the program runs on LLVM.
    let (jit_stdout, jit_stderr) = run_ok(&[("mod.code", GENERIC_TRAITS)], &["--jit"]);
    assert_eq!(jit_stdout, stdout);
    assert!(
        jit_stderr.contains("running on the LLVM backend"),
        "{jit_stderr}"
    );
}

/// A generic trait and a function bounded by it cross modules; the
/// importing program implements it twice and the effect analysis follows a
/// concrete call to the implementation it selects, so a `@noalloc` caller
/// of an allocating implementation is rejected.
#[test]
fn generic_traits_cross_modules_and_keep_effects() {
    let conv = r#"
public trait Conv[T] {
    func conv(self) -> T;
}
public func convert[S: Conv[U], U](x: S) -> U { x.conv() }
"#;
    let main = r#"
import conv.{Conv, convert}
struct C { d: i64 }
extend C: Conv[i64] { func conv(self) -> i64 { self.d * 2 } }
extend C: Conv[bool] { func conv(self) -> bool { self.d > 0 } }
@noalloc
func direct(c: C) -> i64 { c.conv() }
public func main() {
    let c = C { d: 4 }
    let b: bool = convert(c)
    let n: i64 = convert(c)
    println(b)
    println(n)
    println(direct(c))
}
"#;
    let (stdout, _) = run_ok(&[("conv.code", conv), ("mod.code", main)], &[]);
    assert_eq!(stdout, "true\n8\n8\n");

    let allocating = main.replace(
        "func conv(self) -> i64 { self.d * 2 }",
        "func conv(self) -> i64 { let xs = [self.d]; xs[0] * 2 }",
    );
    let stderr = run_err(&[("conv.code", conv), ("mod.code", &allocating)]);
    assert!(
        stderr.contains("`direct` is `@noalloc` but calls `conv`"),
        "{stderr}"
    );
}

/// A call whose type does not implement the generic trait at the arguments
/// a bound needs is rejected, naming the trait with its arguments.
#[test]
fn a_generic_trait_bound_at_other_arguments_is_rejected() {
    let stderr = run_err(&[(
        "mod.code",
        r#"
trait Conv[T] {
    func conv(self) -> T;
}
struct A { x: i64 }
extend A: Conv[i64] { func conv(self) -> i64 { self.x } }
func as_f64[T: Conv[f64]](x: T) -> f64 { x.conv() }
public func main() {
    println(as_f64(A { x: 1 }))
}
"#,
    )]);
    assert!(
        stderr.contains("the type `A` does not implement the trait `Conv[f64]`"),
        "{stderr}"
    );
}

/// `?` passes an error on through the caller's `From[E]` implementation
/// (`std.convert.convert`'s trait), one per error type, and the module's
/// widening conversions run through `from` and `into`.
#[test]
fn question_mark_converts_through_from() {
    let (stdout, _) = run_ok(&[("mod.code", FROM_PROGRAM)], &[]);
    assert_eq!(stdout, "12\nio 2\nparse 30\n7\n");
}

const FROM_PROGRAM: &str = r#"
import std.convert.convert.{From, Into}
import std.result.result.{Result}
struct IoError { code: i64 }
struct ParseError { at: i64 }
enum AppError { Io(i64), Parse(i64), Other }
extend AppError: From[IoError] { func from(value: IoError) -> AppError { AppError.Io(value.code) } }
extend AppError: From[ParseError] { func from(value: ParseError) -> AppError { AppError.Parse(value.at * 10) } }
func read(ok: bool) -> Result[i64, IoError] { if ok { Result.Ok(5) } else { Result.Err(IoError { code: 2 }) } }
func parse(ok: bool) -> Result[i64, ParseError] { if ok { Result.Ok(7) } else { Result.Err(ParseError { at: 3 }) } }
func run(a: bool, b: bool) -> Result[i64, AppError] {
    let x = read(a)?
    let y = parse(b)?
    Result.Ok(x + y)
}
func show(r: Result[i64, AppError]) {
    match r {
        Result.Ok(v) -> println(v),
        Result.Err(AppError.Io(c)) -> println(f"io {c}"),
        Result.Err(AppError.Parse(c)) -> println(f"parse {c}"),
        Result.Err(AppError.Other) -> println("other"),
    }
}
public func main() {
    show(run(true, true))
    show(run(false, true))
    show(run(true, false))
    let n: i64 = i64.from(3 as i32)
    let m: i64 = (4 as i32).into()
    println(n + m)
}
"#;

/// Comparison operators on a type parameter go through its bounds:
/// `==`/`!=` call `eq`, `<`, `>`, `<=`, `>=` call `lt` (`std.cmp.cmp`'s
/// `Eq` and `Ord`), with the operands swapped and the result negated as the
/// operator says, resolved per instance (a struct's implementation, an
/// integer's, a float's, a `str`'s). Arithmetic on a type parameter is
/// still an error.
#[test]
fn comparison_operators_go_through_eq_and_ord() {
    let (stdout, _) = run_ok(&[("mod.code", COMPARE_PROGRAM)], &[]);
    assert_eq!(
        stdout,
        "1\n1\n9\n[false, true, false, true, false]\n[true, true, false, false, true]\n"
    );
    let stderr = run_err(&[(
        "mod.code",
        "import std.cmp.cmp.{Ord}\nfunc add[T: Ord](a: T, b: T) -> T { a + b }\npublic func main() { println(add(1, 2)) }\n",
    )]);
    assert!(stderr.contains("operators on a type parameter"), "{stderr}");
}

const COMPARE_PROGRAM: &str = r#"
import std.cmp.cmp.{Eq, Ord}
struct P { x: i64, y: i64 }
extend P: Eq { func eq(self, other: P) -> bool { self.x == other.x && self.y == other.y } }
extend P: Ord { func lt(self, other: P) -> bool { self.x < other.x || (self.x == other.x && self.y < other.y) } }
func max_of[T: Ord](xs: [T]) -> T {
    var best = xs[0]
    for x in xs { if x > best { best = x } }
    best
}
func count_eq[T: Eq](xs: [T], v: T) -> i64 {
    var n: i64 = 0
    for x in xs { if x == v { n += 1 } }
    n
}
func cmp4[T: Ord](a: T, b: T) -> [bool] { [a < b, a <= b, a > b, a >= b, a != b] }
public func main() {
    let ps = [P { x: 1, y: 2 }, P { x: 3, y: 0 }, P { x: 3, y: 1 }]
    let m = max_of(ps)
    println(m.y)
    println(count_eq(ps, P { x: 3, y: 0 }))
    let ns: [i64] = [4, 9, 2]
    println(max_of(ns))
    let r = cmp4(2.5, 2.5)
    println(f"{r:?}")
    let s = cmp4("a", "b")
    println(f"{s:?}")
}
"#;

/// A trait method may take type parameters of its own (`func apply[U]`):
/// called on a concrete type, through a bound, with a generic default body
/// that an implementation overrides under another parameter name, on a
/// generic trait, with two own parameters, and across modules. Each
/// instantiation is its own function (static dispatch).
#[test]
fn generic_trait_methods_dispatch_statically() {
    let main = r##"
import shapes.{Holder, Cell, twice_via}
trait Show { func show(self) -> String; }
extend i64: Show { func show(self) -> String { let v = self; f"i{v}" } }
extend String: Show { func show(self) -> String { let v = self; f"s{v}" } }

trait Store[K] {
    func key(self) -> K;
    func with[U: Show](self, extra: U) -> String { let e = extra.show(); f"+{e}" }
    func pair[U, V](self, u: U, v: V) -> (U, V) { (u, v) }
}
struct Named { name: String }
extend Named: Store[String] { func key(self) -> String { self.name } }
struct Numbered { n: i64 }
extend Numbered: Store[i64] {
    func key(self) -> i64 { self.n }
    func with[W: Show](self, extra: W) -> String { let n = self.n; let e = extra.show(); f"#{n}:{e}" }
}
func use_store[S: Store[K], K](s: S) -> String {
    let x: String = "x"
    s.with(5i64) + " " + s.with(x)
}

public func main() {
    println(use_store(Named { name: "a" }))
    println(use_store(Numbered { n: 9 }))
    let p = Numbered { n: 1 }.pair(3, "t")
    let a = p.0
    let b = p.1
    println(f"{a} {b}")
    let c = Cell { v: 4 }
    println(c.hold(func(x) { x * 10 }))
    println(c.hold(func(x) { x > 3 }))
    println(twice_via(c))
}
"##;
    let shapes = r#"
public trait Holder {
    func hold[U](self, f: func(i64) -> U) -> U;
}
public struct Cell { public v: i64 }
extend Cell: Holder { func hold[U](self, f: func(i64) -> U) -> U { f(self.v) } }
public func twice_via[H: Holder](h: H) -> String { h.hold(func(x) { f"{x}{x}" }) }
"#;
    let (stdout, _) = run_ok(&[("mod.code", main), ("shapes.code", shapes)], &[]);
    assert_eq!(stdout, "+i5 +sx\n#9:i5 #9:sx\n3 t\n40\ntrue\n44\n");
}

/// An implementation of a generic trait method has as many type parameters
/// of its own as the declaration (matched by position, names free), the
/// same signature with them, and no bound on them the declaration lacks: a
/// call through the trait checks only the declaration's. A generic method
/// is not callable through a trait object.
#[test]
fn generic_trait_method_implementations_must_match() {
    let source = r#"
trait Show { func show(self) -> String; }
trait Mapper {
    func apply[U](self, f: func(i64) -> U) -> U;
    func shown[U: Show](self, u: U) -> String;
    func plain[U](self, u: U) -> i64;
}
struct A { v: i64 }
extend A: Mapper {
    func apply(self, f: func(i64) -> i64) -> i64 { f(self.v) }
    func shown[U: Show](self, u: U) -> String { u.show() }
    func plain[U: Show](self, u: U) -> i64 { 1 }
}
struct B { v: i64 }
extend B: Mapper {
    func apply[V](self, f: func(i64) -> V) -> i64 { 1 }
    func shown[U](self, u: U) -> String { "fewer bounds are fine" }
    func plain[U](self, u: U) -> i64 { 2 }
}
func boxed(m: dyn Mapper) {}
public func main() { println("unreachable") }
"#;
    let stderr = run_err(&[("mod.code", source)]);
    for expected in [
        "`apply` of trait `Mapper` takes 1 type parameter(s) of its own, and this one takes 0",
        "`plain` requires `U: Show`, which its declaration in trait `Mapper` does not",
        "`apply` does not match its declaration in trait `Mapper` (with `Self` = `B`): expected \
         `func(self, func(i64) -> V) -> V`, found `func(self, func(i64) -> V) -> i64`",
        "`apply` of `Mapper` has type parameters of its own",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`:\n{stderr}");
    }
    assert_eq!(stderr.matches("^ `shown`").count(), 0, "{stderr}");
}

/// Associated types: a trait declares `type Item;` and names it `Self.Item`;
/// an implementation gives it with `type Item = T` (and may write `Self.Item`
/// for it); a generic function bounded by the trait names it `S.Item`, can
/// bound it (`where S.Item: Show`), and each call infers it from the
/// argument's implementation. A trait with both a parameter and an
/// associated type, and one declared in another module, work the same.
#[test]
fn associated_types_are_inferred_from_the_implementation() {
    let main = r##"
import sources.{Source, Counter, drain}
trait Show { func show(self) -> String; }
extend i64: Show { func show(self) -> String { let v = self; f"#{v}" } }
extend String: Show { func show(self) -> String { let v = self; f"'{v}'" } }

class Words { i: i64 }
extend Words: Source {
    type Item = String;
    func next(self) -> Self.Item? {
        self.i += 1
        if self.i > 2 { return nil }
        let w: String = "w"
        w
    }
}

func first[S: Source](s: S) -> S.Item? { s.next() }
func collect[S: Source](s: S) -> [S.Item] {
    var out: [S.Item] = []
    while let x = s.next() { out.push(x) }
    out
}
func shown[S: Source](s: S) -> String where S.Item: Show {
    var text: String = ""
    while let x = s.next() { text = text + x.show() }
    text
}

trait Convert[T] {
    type Output;
    func convert(self, extra: T) -> Self.Output;
}
struct Meters { v: i64 }
extend Meters: Convert[i64] {
    type Output = String;
    func convert(self, extra: i64) -> String { let t = self.v + extra; f"{t}m" }
}
func run[C: Convert[i64]](c: C) -> C.Output { c.convert(1) }

public func main() {
    if let v = first(Counter { n: 0 }) { println(v + 100) }
    if let w = first(Words { i: 0 }) { println(w) }
    println(collect(Counter { n: 0 }).sum())
    println(collect(Words { i: 0 }).len())
    println(shown(Counter { n: 0 }))
    println(shown(Words { i: 0 }))
    println(drain(Counter { n: 0 }))
    println(run(Meters { v: 4 }))
}
"##;
    let sources = r#"
public trait Source {
    type Item;
    func next(self) -> Self.Item?;
}
public class Counter { public n: i64 }
extend Counter: Source {
    type Item = i64;
    func next(self) -> i64? { self.n += 1; if self.n > 3 { nil } else { self.n } }
}
public func drain[S: Source](s: S) -> i64 {
    var n: i64 = 0
    while let x = s.next() { n += 1 }
    n
}
"#;
    let (stdout, _) = run_ok(&[("mod.code", main), ("sources.code", sources)], &[]);
    assert_eq!(stdout, "101\nw\n6\n2\n#1#2#3\n'w''w'\n3\n5m\n");
}

/// What an associated type requires, and where a trait with one cannot be
/// used yet, each reported once.
#[test]
fn associated_type_errors_are_reported() {
    let source = r#"
trait Source { type Item; func next(self) -> Self.Item?; }
trait Defaulted { type Item = i64; }
trait Sub: Source { func x(self); }
struct A { v: i64 }
extend A: Source { func next(self) -> i64? { nil } }
struct B { v: i64 }
extend B: Source { type Item = i64; type Item = i32; type Extra = i64; func next(self) -> i64? { nil } }
struct C { v: i64 }
extend C { type Item = i64; }
struct D { v: i64 }
extend D: Source { type Item; func next(self) -> i64? { nil } }
struct W[I] { inner: I }
extend W[I: Source] { func get(self) -> i64 { 1 } }
func boxed(s: dyn Source) {}
func g[S](s: S) -> S.Item { s }
public func main() { println("unreachable") }
"#;
    let stderr = run_err(&[("mod.code", source)]);
    for expected in [
        "an associated type of a trait has no default yet: write `type Item;`",
        "`Source` has associated types, so it cannot be a supertrait yet",
        "the implementation of `Source` is missing its associated type `Item` (`type Item = T`)",
        "the associated type `Item` is given twice",
        "`Extra` is not an associated type of `Source`",
        "`type Item` gives an associated type, and this `extend` block implements no trait",
        "the associated type `Item` needs a type: `type Item = T`",
        "`Source` has associated types, so it can bound only a function's own parameters for now",
        "a trait object of `Source` gives each of its associated types: write `dyn Source[Item = T]`",
        "`S` has no associated type `Item`",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`:\n{stderr}");
    }
    assert!(
        !stderr.contains("does not match its declaration"),
        "{stderr}"
    );
}

/// A trait with associated types is a trait object when the object gives
/// each of them (`dyn Source[Item = i64]`): values of different types that
/// implement it with that `Item` share one array, and calls go through the
/// vtable at the given types. A bound may give one too (`[S: Source[Item =
/// i64]]`), and `S.Item` is then that type. Errors: an object that leaves
/// one out, names one the trait lacks or gives one twice, and a value or
/// argument whose implementation has another `Item`.
#[test]
fn trait_objects_and_bounds_give_associated_types() {
    let source = r#"
trait Source {
    type Item;
    func next(self) -> Self.Item?;
}
class Counter { n: i64 }
extend Counter: Source {
    type Item = i64;
    func next(self) -> i64? { self.n += 1; if self.n > 3 { nil } else { self.n } }
}
class Evens { n: i64 }
extend Evens: Source {
    type Item = i64;
    func next(self) -> i64? { self.n += 2; if self.n > 6 { nil } else { self.n } }
}
class Words { i: i64 }
extend Words: Source {
    type Item = String;
    func next(self) -> String? { self.i += 1; if self.i > 2 { return nil } let w: String = "w"; w }
}
func total(s: dyn Source[Item = i64]) -> i64 {
    var t: i64 = 0
    while let x = s.next() { t += x }
    t
}
func count_words(s: dyn Source[Item = String]) -> i64 {
    var n: i64 = 0
    while let w = s.next() { n += w.len() as i64 }
    n
}
func sum_i64[S: Source[Item = i64]](s: S) -> i64 {
    var t: i64 = 0
    while let x = s.next() { t += x }
    t
}
func first_of[S: Source[Item = i64]](s: S) -> S.Item? { s.next() }
public func main() {
    let sources: [dyn Source[Item = i64]] = [Counter { n: 0 }, Evens { n: 0 }]
    for s in sources { println(total(s)) }
    println(count_words(Words { i: 0 }))
    println(sum_i64(Counter { n: 0 }))
    if let v = first_of(Evens { n: 0 }) { println(v) }
}
"#;
    let (stdout, _) = run_ok(&[("mod.code", source)], &[]);
    assert_eq!(stdout, "6\n12\n2\n6\n2\n");

    let errors = r#"
trait Source { type Item; func next(self) -> Self.Item?; }
class Words { i: i64 }
extend Words: Source { type Item = String; func next(self) -> String? { nil } }
func sum_i64[S: Source[Item = i64]](s: S) -> i64 { 0 }
func a(s: dyn Source) {}
func b(s: dyn Source[Kind = i64]) {}
func c(s: dyn Source[Item = i64, Item = i32]) {}
func d[S: Source[Kind = i64]](s: S) {}
public func main() {
    let w: dyn Source[Item = i64] = Words { i: 0 }
    println(sum_i64(Words { i: 0 }))
    println("unreachable")
}
"#;
    let stderr = run_err(&[("mod.code", errors)]);
    for expected in [
        "a trait object of `Source` gives each of its associated types: write `dyn Source[Item = T]`",
        "`Kind` is not an associated type of `Source`",
        "the associated type `Item` is given twice",
        "the type `Words` does not implement `Source[Item = i64]`, so it cannot be used as a `dyn Source[Item = i64]`",
        "the type `Words` does not implement the trait `Source[Item = i64]`, which `sum_i64` requires",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`:\n{stderr}");
    }
}
