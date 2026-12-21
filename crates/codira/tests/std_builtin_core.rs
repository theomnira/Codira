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
fn the_core_traits_bound_generic_code_and_supply_their_defaults() {
    let out = ok(r#"
import std.builtin.traits.{EqualityComparable, Comparable, Lengthable, Stringable, Identifiable, Defaultable}

struct Temp {
    degrees: i64,
}

extend Temp: EqualityComparable {
    func eq(self, other: Temp) -> bool { self.degrees == other.degrees }
}

extend Temp: Comparable {
    func lt(self, other: Temp) -> bool { self.degrees < other.degrees }
}

extend Temp: Stringable {
    func to_string(self) -> String { f"{self.degrees} C" }
}

extend Temp: Identifiable {
    func id(self) -> u64 { self.degrees as u64 }
}

struct Bag {
    items: [i64],
}

extend Bag: Lengthable {
    func len(self) -> usize { self.items.len() }
}

func larger[T: Comparable](a: T, b: T) -> T {
    if a.gt(b) { return a }
    b
}

func describe[T: Stringable](x: T) -> String { x.to_string() }

public func main() {
    let cold = Temp { degrees: 3 }
    let warm = Temp { degrees: 21 }
    let top = larger(cold, warm)
    println(describe(top))
    let ne = cold.ne(warm)
    let le = cold.le(cold)
    let ge = cold.ge(warm)
    let order = cold.cmp(warm)
    println(f"{ne} {le} {ge} {order}")
    let id = warm.id()
    println(f"{id}")
    let bag = Bag { items: [1, 2, 3] }
    let empty = Bag { items: [] }
    let n = bag.len()
    let e1 = bag.is_empty()
    let e2 = empty.is_empty()
    println(f"{n} {e1} {e2}")
}
"#);
    assert_eq!(out, "21 C\ntrue true false -1\n21\n3 false true\n");
}

#[test]
fn bool_values_combine_compare_convert_and_hash() {
    let out = ok(r#"
import std.builtin.bool.{Bool}

public func main() {
    let t = Bool.true_value()
    let f = Bool.false_value()
    let a = t.and(f).to_bool()
    let o = t.or(f).to_bool()
    let n = t.not().to_bool()
    let x = t.xor(f).to_bool()
    println(f"{a} {o} {n} {x}")
    let e = t.eq(t)
    let s = t.to_string()
    let r = f.repr()
    let h = t.hash_value()
    println(f"{e} {s} {r} {h}")
    let d = Bool.default().to_bool()
    let v = Bool.from_u8(7).to_bool()
    println(f"{d} {v}")
    let pick = Bool.select(t, 10, 20)
    let nand = t.nand(t).to_bool()
    println(f"{pick} {nand}")
}
"#);
    assert_eq!(
        out,
        "false true false true\ntrue true Bool(false) 1\nfalse true\n10 false\n"
    );
}

#[test]
fn ranges_count_contain_step_and_collect() {
    let out = ok(r#"
import std.builtin.range.{Range, RangeInclusive, SteppedRange, range, range_to, stepped_range}

public func main() {
    let r = Range.new(2, 7)
    let n = r.len()
    let c1 = r.contains(2)
    let c2 = r.contains(7)
    let e = r.is_empty()
    println(f"{n} {c1} {c2} {e}")
    var it = range(0, 3)
    var sum = 0
    var step = it.next()
    while step.has_value {
        sum += step.value
        step = it.next()
    }
    println(f"sum {sum}")
    var back = range_to(4)
    let last = back.next_back()
    let after = back.len()
    println(f"{last.value} {after}")
    let arr = Range.new(5, 8).to_array()
    let an = arr.len()
    let a2 = arr[2]
    println(f"{an} {a2}")
    let eq = Range.new(1, 2).eq(Range.new(1, 2))
    let s = Range.new(1, 4).to_string()
    println(f"{eq} {s}")
    var inc = RangeInclusive.new(3, 5)
    let il = inc.len()
    var total = 0
    var st = inc.next()
    while st.has_value {
        total += st.value
        st = inc.next()
    }
    println(f"{il} {total}")
    let ic = RangeInclusive.new(1, 3).contains(3)
    println(f"{ic}")
    var sr = stepped_range(10, 0, -3)
    let sl = sr.len()
    let sc = sr.contains(7)
    let sn = sr.contains(8)
    println(f"{sl} {sc} {sn}")
    var vals = 0
    var s1 = sr.next()
    while s1.has_value {
        vals = vals * 10 + s1.value
        s1 = sr.next()
    }
    println(f"{vals}")
    let ss = stepped_range(0, 10, 4).to_string()
    println(ss)
}
"#);
    assert_eq!(
        out,
        "5 true false false\nsum 3\n3 3\n3 7\ntrue 1..4\n3 12\ntrue\n4 true false\n10741\n0..10 step 4\n"
    );
}

#[test]
fn errors_carry_a_message_and_a_code_and_can_end_the_program() {
    let out = run(r#"
import std.builtin.error.{Error}

public func main() {
    let a = Error.new("boom")
    let b = Error.with_code("bad", 7)
    let u = Error.unknown()
    println(a.to_string())
    println(b.to_string())
    println(a.repr())
    let code = u.get_code()
    let has = a.has_code()
    let has2 = b.has_code()
    println(f"{code} {has} {has2}")
    let oob = Error.out_of_bounds(5, 3)
    println(oob.get_message())
    println(Error.not_found("key").to_string())
    println(Error.timeout("db").get_message())
    let same = a.eq(Error.new("boom"))
    let diff = a.ne(b)
    println(f"{same} {diff}")
    let h1 = a.hash_value()
    let h2 = Error.new("boom").hash_value()
    let hs = h1 == h2
    println(f"{hs}")
    b.panic_with_context("fatal")
}
"#);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Error: boom\nError(7): bad\nError { message: \"boom\", code: 0 }\n-1 false true\nindex out of bounds: index=5 length=3\nError(3): not found: key\ntimeout: db\ntrue true\ntrue\n"
    );
    // `panic_with_context` writes the message to standard error and aborts.
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("fatal: Error(7): bad"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_primitive_types_implement_the_comparison_and_formatting_traits() {
    let out = ok(r#"
import std.builtin.traits.{Stringable, EqualityComparable, Comparable}

func show[T: Stringable](x: T) -> String { x.to_string() }
func same[T: EqualityComparable](a: T, b: T) -> bool { a.eq(b) }
func below[T: Comparable](a: T, b: T) -> bool { a.lt(b) }

public func main() {
    let a: i64 = 5
    let f: f32 = 2.5
    println(show(a))
    println(show(f))
    println(show("hi"))
    println(show(true))
    let owned: String = "own".to_string()
    println(show(owned))
    let s1 = same(3, 3)
    let s2 = same("a", "b")
    let b1 = below(1.5, 2.5)
    let b2 = below("pear", "apple")
    println(f"{s1} {s2} {b1} {b2}")
    let x: u8 = 200
    let y = show(x)
    println(y)
}
"#);
    assert_eq!(out, "5\n2.5\nhi\ntrue\nown\ntrue false true false\n200\n");
}

#[test]
fn comparing_assertions_pass_silently_and_print_both_sides_when_they_fail() {
    let out = run(r#"
import std.sys.assert_compare.{assert_eq, assert_ne, assert_lt, assert_le}

public func main() {
    assert_eq(2 + 2, 4)
    assert_ne("a", "b")
    assert_lt(1.5, 2.5)
    assert_le(3, 3)
    println("all passed")
    assert_eq(1, 2)
    println("unreachable")
}
"#);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "all passed\n");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(
            "panic: assertion failed: expected the two values to be equal (left: 1, right: 2)"
        ),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
