//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.builtin` modules that a program imports and runs:
//!   each test builds and runs a program with the real `codira` binary and
//!   compares what it prints.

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

fn run(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira")
}

fn ok(source: &str) -> String {
    let out = run(source);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn string_literal_describes_static_bytes_by_address_and_length() {
    let out = ok(r#"
import std.builtin.string_literal.{string_literal_from_raw, string_literal_len, string_literal_is_empty, string_literal_empty, string_literal_byte, string_literal_eq, string_literal_cmp}

// `stack_alloc` hands out `size` bytes the program owns: the declaration
// says so, which is what `readable` in the callee's `requires` needs.
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize ensures readable(result, size);
    func store_u8(addr: usize, value: u8);
    func readable(base: usize, len: usize) -> bool;
}

public func main() {
    let a = stack_alloc(2, 1)
    let b = stack_alloc(2, 1)
    store_u8(a, 104)
    store_u8(a + 1, 105)
    store_u8(b, 104)
    store_u8(b + 1, 111)
    let x = string_literal_from_raw(a, 2)
    let y = string_literal_from_raw(b, 2)
    let n = string_literal_len(x)
    let empty = string_literal_is_empty(string_literal_empty())
    let first = string_literal_byte(x, 0) as i64
    let same = string_literal_eq(x, x)
    let diff = string_literal_eq(x, y)
    let order = string_literal_cmp(x, y) < 0
    println(f"{n} {empty} {first} {same} {diff} {order}")
}
"#);
    assert_eq!(out, "2 true 104 true false true\n");
}

#[test]
fn math_sequences_iota_arange_and_linspace() {
    let out = ok(r#"
import std.math.sequence.{iota, arange, linspace}

public func main() {
    let a = iota(5, 4)
    let n = a.len()
    let last = a[3]
    println(f"iota {n} {last}")
    let r = arange(0.0, 1.0, 0.25)
    let rn = r.len()
    let r2 = r[2]
    println(f"arange {rn} {r2}")
    let down = arange(1.0, 0.0, -0.5)
    let dn = down.len()
    println(f"down {dn}")
    let none = arange(0.0, 1.0, 0.0)
    let nn = none.len()
    println(f"zero step {nn}")
    let l = linspace(0.0, 1.0, 5)
    let ln = l.len()
    let l3 = l[3]
    println(f"linspace {ln} {l3}")
    let one = linspace(2.0, 9.0, 1)
    let o0 = one[0]
    println(f"one {o0}")
    let empty = linspace(0.0, 1.0, 0)
    let en = empty.len()
    println(f"empty {en}")
}
"#);
    assert_eq!(
        out,
        "iota 4 8\narange 4 0.5\ndown 2\nzero step 0\nlinspace 5 0.75\none 2.0\nempty 0\n"
    );
}

#[test]
fn polynomials_are_evaluated_by_every_scheme_and_built_from_roots() {
    let out = ok(r#"
import std.math.polynomial.{polynomial_evaluate, polynomial_evaluate_f32, polynomial_evaluate_fma, polynomial_evaluate_ascending, polynomial_evaluate_with_derivative, polynomial_evaluate_compensated, polynomial_evaluate_estrin, polynomial_from_roots}

public func main() {
    // x^2 - 3x + 2 at 3, highest degree first.
    let p: [f64] = [1.0, -3.0, 2.0]
    let horner = polynomial_evaluate(p, 3.0)
    let fma = polynomial_evaluate_fma(p, 3.0)
    let comp = polynomial_evaluate_compensated(p, 3.0)
    println(f"{horner} {fma} {comp}")
    let low: [f64] = [2.0, -3.0, 1.0]
    let asc = polynomial_evaluate_ascending(low, 3.0)
    let single: [f32] = [1.0, -3.0, 2.0]
    let f = polynomial_evaluate_f32(single, 3.0)
    println(f"{asc} {f}")
    let pd = polynomial_evaluate_with_derivative(p, 3.0)
    let value = pd.0
    let slope = pd.1
    println(f"{value} {slope}")
    // Estrin takes over above four coefficients: x^5 + x^4 + x^3 + x^2 + x + 1 at 2.
    let six: [f64] = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0]
    let e = polynomial_evaluate_estrin(six, 2.0)
    let h = polynomial_evaluate(six, 2.0)
    println(f"{e} {h}")
    // Odd counts too: the same value as Horner for 5 and 7 coefficients.
    let seven: [f64] = [3.0, -1.0, 4.0, -1.0, 5.0, -9.0, 2.0]
    let e7 = polynomial_evaluate_estrin(seven, 1.5)
    let h7 = polynomial_evaluate(seven, 1.5)
    let same7 = (e7 - h7) < 0.0000001 && (h7 - e7) < 0.0000001
    let five: [f64] = [1.0, 1.0, 1.0, 1.0, 1.0]
    let e5 = polynomial_evaluate_estrin(five, 2.0)
    println(f"{same7} {e5}")
    let empty: [f64] = []
    let z = polynomial_evaluate(empty, 5.0)
    println(f"{z}")
    // (x - 1)(x - 2)(x - 3) = x^3 - 6x^2 + 11x - 6
    let roots: [f64] = [1.0, 2.0, 3.0]
    let c = polynomial_from_roots(roots)
    let n = c.len()
    let c1 = c[1]
    let c2 = c[2]
    let c3 = c[3]
    println(f"{n} {c1} {c2} {c3}")
    let at_root = polynomial_evaluate(c, 2.0)
    println(f"{at_root}")
}
"#);
    assert_eq!(
        out,
        "2.0 2.0 2.0\n2.0 2.0\n2.0 3.0\n63.0 63.0\ntrue 31.0\n0.0\n4 -6.0 11.0 -6.0\n0.0\n"
    );
}
