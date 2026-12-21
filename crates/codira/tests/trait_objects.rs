//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of trait objects (`dyn Trait`): values of structs,
//!   classes and primitives in one `[dyn Shape]`, calls through the vtable (an
//!   overriding method and a default one), objects returned from a function,
//!   `downcast()` to the concrete type, the object-safety errors, the effects
//!   of making and calling one, and the Cranelift refusal.

use std::{path::Path, process::Command};

fn package_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_dyn")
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

fn run_err(files: &[(&str, &str)]) -> String {
    let dir = package_with(files);
    let output = codira_run(dir.path(), &[]);
    assert!(
        !output.status.success(),
        "codira run succeeded, but should have been rejected:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

const SHAPES: &str = r#"
trait Shape {
    func area(self) -> i64;
    func describe(self) -> i64 { self.area() * 10 }
}
struct Rect { w: i64, h: i64 }
class Circle { r: i64 }
extend Rect: Shape { func area(self) -> i64 { self.w * self.h } }
extend Circle: Shape {
    func area(self) -> i64 { 3 * self.r * self.r }
    func describe(self) -> i64 { 0 - self.r }
}
extend i64: Shape { func area(self) -> i64 { self } }
func total(shapes: [dyn Shape]) -> i64 {
    var sum: i64 = 0
    for s in shapes { sum += s.area() + s.describe() }
    sum
}
func pick(big: bool) -> dyn Shape {
    if big { Circle { r: 10 } } else { Rect { w: 1, h: 2 } }
}
func main_old() {
    let n: i64 = 7
    let shapes: [dyn Shape] = [Rect { w: 2, h: 3 }, Circle { r: 2 }, n]
    println(total(shapes))
    let p = pick(true)
    println(p.area())
    let q: dyn Shape = pick(false)
    println(q.describe())
    println(f"{q:?}")
}
func describe_any(s: dyn Shape) -> str {
    let r: Rect? = s.downcast()
    if let rect = r { return "rect" }
    let c: Circle? = s.downcast()
    if let circle = c { return "circle" }
    "other"
}
public func main() {
    let n: i64 = 7
    let shapes: [dyn Shape] = [Rect { w: 2, h: 3 }, Circle { r: 2 }, n]
    for s in shapes { println(describe_any(s)) }
    let r: Rect? = shapes[0].downcast()
    println(r!.w)
    let c: Circle? = shapes[1].downcast()
    c!.r = 9
    println(shapes[1].area())
}
"#;

/// A struct, a class and an `i64` in one array of trait objects; each call
/// reaches its own implementation (an override, a default); a function
/// returns one of two types as a `dyn Shape`; `downcast()` recovers the
/// concrete value, and a class inside an object is the same instance.
#[test]
fn trait_objects_dispatch_and_downcast() {
    let (stdout, _) = run_ok(&[("mod.code", SHAPES)], &[]);
    assert_eq!(stdout, "rect\ncircle\nother\n2\n243\n");
    let main_old = SHAPES
        .replace("public func main() {", "func main_new() {")
        .replace("func main_old() {", "public func main() {");
    let (stdout, _) = run_ok(&[("mod.code", &main_old)], &[]);
    assert_eq!(stdout, "153\n300\n20\n<dyn Shape>\n");
    // Cranelift refuses by name; the program runs on LLVM.
    let (jit, stderr) = run_ok(&[("mod.code", &main_old)], &["--jit"]);
    assert_eq!(jit, stdout);
    assert!(stderr.contains("running on the LLVM backend"), "{stderr}");
}

/// What cannot be a trait object, and what a trait object cannot do.
#[test]
fn object_safety_and_misuse_are_rejected() {
    let cases = [
        (
            "trait Eq2 { func eq2(self, other: Self) -> bool; }\nfunc f(x: dyn Eq2) {}\npublic func main() {}\n",
            "`Eq2` cannot be made into a trait object: `eq2` of `Eq2` mentions `Self`",
        ),
        (
            "trait Make { func make() -> i64; }\nfunc f(x: dyn Make) {}\npublic func main() {}\n",
            "`make` of `Make` has no `self`",
        ),
        (
            "trait S { func s(self) -> i64; }\nstruct P { x: i64 }\npublic func main() { let d: dyn S = P { x: 1 }\n println(d.s()) }\n",
            "the type `P` does not implement `S`, so it cannot be used as a `dyn S`",
        ),
        (
            "struct P { x: i64 }\nfunc f(x: dyn P) {}\npublic func main() {}\n",
            "`dyn` names a trait, and `P` is not one",
        ),
        (
            "trait S { func s(self) -> i64; }\nfunc f(x: S) {}\npublic func main() {}\n",
            "write `dyn Trait`",
        ),
    ];
    for (source, message) in cases {
        let stderr = run_err(&[("mod.code", source)]);
        assert!(
            stderr.contains(message),
            "expected `{message}` in:\n{stderr}"
        );
    }
}

/// Making a trait object allocates, and a call through one reaches code the
/// analysis cannot see: neither is allowed in `@noalloc` code.
#[test]
fn trait_objects_have_effects() {
    let base = "trait S { func s(self) -> i64; }\nextend i64: S { func s(self) -> i64 { self } }\n";
    let make = format!(
        "{base}@noalloc\nfunc f(n: i64) -> dyn S {{ n }}\npublic func main() {{ println(f(1).s()) }}\n"
    );
    let stderr = run_err(&[("mod.code", &make)]);
    assert!(stderr.contains("`f` is `@noalloc`"), "{stderr}");
    let call = format!(
        "{base}@noalloc\nfunc g(d: dyn S) -> i64 {{ d.s() }}\npublic func main() {{ let n: i64 = 2\n println(g(n)) }}\n"
    );
    let stderr = run_err(&[("mod.code", &call)]);
    assert!(stderr.contains("`g` is `@noalloc`"), "{stderr}");
}

/// A generic trait behind `dyn` (`dyn Iterator[i64]`, made from `std.iter`
/// adapters), and a generic function instantiated at a trait object
/// (`T = dyn Show`), whose calls go through the vtable.
#[test]
fn generic_traits_and_generic_functions_with_trait_objects() {
    let (stdout, _) = run_ok(&[("mod.code", GENERIC)], &[]);
    assert_eq!(stdout, "20\n10\n300\n");
}

const GENERIC: &str = r#"
import std.iter.iter.{Iterator, Counter, mapped}
trait Show { func show(self) -> i64; }
extend i64: Show { func show(self) -> i64 { self * 2 } }
func twice[T: Show](x: T) -> i64 { x.show() + x.show() }
func sum_all(it: dyn Iterator[i64]) -> i64 {
    var s: i64 = 0
    while let x = it.next() { s += x }
    s
}
public func main() {
    let n: i64 = 5
    let d: dyn Show = n
    println(twice(d))
    println(sum_all(Counter.range(0, 5)))
    println(sum_all(mapped(Counter.range(0, 3), func(x) { x * 100 })))
}
"#;

/// An unsuffixed number literal where a trait object is expected (an
/// argument, a `dyn Trait?`, an element of a `[dyn Trait]`) takes its
/// default type, `i64` or `f64`, and is converted as that.
#[test]
fn number_literals_convert_to_trait_objects() {
    let source = r#"
trait Representable { func repr(self) -> String; }
extend i64: Representable { func repr(self) -> String { let v = self; f"int {v}" } }
extend f64: Representable { func repr(self) -> String { let v = self; f"float {v}" } }
func repr(x: dyn Representable) -> String { x.repr() }
public func main() {
    println(repr(42))
    let x: dyn Representable? = 9
    if let v = x { println(v.repr()) }
    let xs: [dyn Representable] = [1, 2.5]
    for v in xs { println(v.repr()) }
    println(repr(-7))
}
"#;
    let (stdout, _) = run_ok(&[("mod.code", source)], &[]);
    assert_eq!(stdout, "int 42\nint 9\nint 1\nfloat 2.5\nint -7\n");
}
