//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of the generic raw-memory intrinsics
//!   (`__intrinsic_load[T]`, `__intrinsic_store[T]`, `__intrinsic_zeroed[T]`):
//!   records of mixed alignment, optionals and enums with payloads go through
//!   raw memory intact, a zeroed value is the documented one, and every `T`
//!   that is not plain data is refused -- also when it is only reached through
//!   generic callers -- naming the part that is not.
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

/// `codira run` of a one-file program: its exit code, stdout and stderr.
fn run(source: &str) -> (Option<i32>, String, String) {
    let dir = tempfile::Builder::new()
        .prefix("codira_raw_memory")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src").join("mod.code"), source).unwrap();
    let output: Output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.path().join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

const INTRINSICS: &str = r#"
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func __intrinsic_load[T](addr: usize) -> T;
    func __intrinsic_store[T](addr: usize, value: T);
    func __intrinsic_zeroed[T]() -> T;
    func store_u8(addr: usize, value: u8);
}
"#;

#[test]
fn records_optionals_and_enums_go_through_raw_memory_intact() {
    let source = INTRINSICS.to_owned()
        + r#"
struct Mixed { a: u8, b: u64, c: u16 }
enum Shape { Dot, Circle(f64), Rect(i32, i32) }

func area(s: Shape) -> f64 {
    match s {
        Shape.Dot -> 0.0,
        Shape.Circle(r) -> r * r,
        Shape.Rect(w, h) -> (w * h) as f64,
    }
}

public func main() {
    let buffer = stack_alloc(256, 16)
    // Poison the buffer, so a load that misses a byte shows.
    var i: usize = 0
    while i < 256 { store_u8(buffer + i, 0xAB); i += 1 }

    // A record of mixed alignment (8): at offset 0 and at 24.
    __intrinsic_store(buffer, Mixed { a: 7, b: 0x0102030405060708, c: 513 })
    __intrinsic_store(buffer + 24, Mixed { a: 9, b: 42, c: 65535 })
    let m: Mixed = __intrinsic_load(buffer)
    let n: Mixed = __intrinsic_load(buffer + 24)
    println(m.a, " ", m.b, " ", m.c, " ", n.a, " ", n.b, " ", n.c)

    // A tuple aligned to 4: at offset 52 and 60, which no u64 could use.
    __intrinsic_store(buffer + 52, (3u8, 70000u32))
    __intrinsic_store(buffer + 60, (4u8, 80000u32))
    let t: (u8, u32) = __intrinsic_load(buffer + 52)
    let u: (u8, u32) = __intrinsic_load(buffer + 60)
    println(t.0, " ", t.1, " ", u.0, " ", u.1)

    // Optionals.
    let some: i64? = 5
    let none: i64? = nil
    __intrinsic_store(buffer + 72, some)
    __intrinsic_store(buffer + 88, none)
    let a: i64? = __intrinsic_load(buffer + 72)
    let b: i64? = __intrinsic_load(buffer + 88)
    println(a == nil, " ", a!, " ", b == nil)

    // An enum with payloads, every variant.
    __intrinsic_store(buffer + 104, Shape.Dot)
    __intrinsic_store(buffer + 128, Shape.Circle(1.5))
    __intrinsic_store(buffer + 152, Shape.Rect(3, 4))
    let d: Shape = __intrinsic_load(buffer + 104)
    let c: Shape = __intrinsic_load(buffer + 128)
    let r: Shape = __intrinsic_load(buffer + 152)
    println(area(d), " ", area(c), " ", area(r))

    // Zero values: zero, absent, the first variant.
    let z: i64 = __intrinsic_zeroed()
    let o: i64? = __intrinsic_zeroed()
    let s: Shape = __intrinsic_zeroed()
    let mz: Mixed = __intrinsic_zeroed()
    println(z, " ", o == nil, " ", area(s), " ", mz.a, mz.b, mz.c)
}
"#;
    let (code, stdout, stderr) = run(&source);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "7 72623859790382856 513 9 42 65535\n\
         3 70000 4 80000\n\
         false 5 true\n\
         0.0 2.25 12.0\n\
         0 true 0.0 000\n"
    );
}

#[test]
fn values_the_collector_must_see_are_refused() {
    // Directly, with the part that is not plain data named.
    let source = INTRINSICS.to_owned()
        + r#"
struct Named { id: i64, name: String }

public func main() {
    let buffer = stack_alloc(64, 8)
    __intrinsic_store(buffer, Named { id: 1, name: "x".to_string() })
}
"#;
    let (code, _, stderr) = run(&source);
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("`__intrinsic_store` at `Named`")
            && stderr.contains("`Named`'s field `name`")
            && stderr.contains("`String` holds a reference"),
        "{stderr}"
    );

    // Only through generic callers: the instance at `String` is refused at
    // the function that reaches it.
    let source = INTRINSICS.to_owned()
        + r#"
struct Cell[T] { addr: usize }

func cell_get[T](c: Cell[T]) -> T { __intrinsic_load(c.addr) }

func first[T](cells: [Cell[T]]) -> T { cell_get(cells[0]) }

public func main() {
    let c: Cell[String] = Cell { addr: stack_alloc(32, 8) }
    let s = first([c])
    println(s)
}
"#;
    let (code, _, stderr) = run(&source);
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("`__intrinsic_load` at `String`")
            && stderr.contains("in `cell_get`")
            && stderr.contains("`String` holds a reference"),
        "{stderr}"
    );

    // An array, a class, an optional of a class.
    for (ty, value, why) in [
        ("[i64]", "[1, 2]", "is an array"),
        ("Box", "Box { v: 1 }", "is a class"),
        ("Box?", "Box { v: 1 }", "is a class"),
    ] {
        let source = INTRINSICS.to_owned()
            + &format!(
                "class Box {{ v: i64 }}\npublic func main() {{\n    let v: {ty} = {value}\n    \
                 __intrinsic_store(stack_alloc(64, 8), v)\n}}\n"
            );
        let (code, _, stderr) = run(&source);
        assert_ne!(code, Some(0), "{ty}");
        assert!(stderr.contains(why), "{ty}: {stderr}");
    }
}

#[test]
fn a_type_with_no_value_has_no_zero() {
    let source = INTRINSICS.to_owned()
        + r#"
enum Empty {}

public func main() {
    let e: Empty = __intrinsic_zeroed()
}
"#;
    let (code, _, stderr) = run(&source);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("`Empty` has no variants"), "{stderr}");
}
