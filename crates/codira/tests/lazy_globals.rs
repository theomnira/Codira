//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of lazily initialised module-level `let`s: programs built
//!   and run by the real `codira` binary read `let`s whose initializers call
//!   functions or build records and strings, from one task and from many.
//! - The refusals each have a test in `codira_hir::lazy_derive` (types,
//!   effects, cycles); here the programs that must be accepted run, and the
//!   run-time cycle backstop (through a function value) is checked.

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
    run_files(&[("mod.code", source)])
}

fn run_files(files: &[(&str, &str)]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    for (name, text) in files {
        std::fs::write(dir.path().join("src").join(name), text).unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn ok(source: &str) -> String {
    let output = run(source);
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    stdout(&output)
}

#[test]
fn lazily_initialised_lets_hold_computed_strings_records_and_numbers() {
    let out = ok(r#"
struct Pair { a: i64, b: i64 }

func answer() -> i64 { 6 * 7 }
func greeting() -> String { "hello" + ", world" }
func pair() -> Pair { Pair { a: 3, b: 4 } }
func maybe() -> i64? { 9 }

let ANSWER: i64 = answer()
let GREETING: String = greeting()
let POINT: Pair = pair()
let MAYBE: i64? = maybe()
let COPY: String = "plain"
let TOTAL: i64 = ANSWER + POINT.a + POINT.b

public func main() {
    println(f"{ANSWER} {GREETING} {POINT.a} {POINT.b} {TOTAL} {COPY}")
    println(f"{ANSWER} {GREETING} {TOTAL}")
    let m = MAYBE!
    println(f"{m}")
}
"#);
    assert_eq!(out, "42 hello, world 3 4 49 plain\n42 hello, world 49\n9\n");
}

#[test]
fn many_tasks_reading_one_lazy_let_all_see_the_one_value() {
    let out = ok(r#"
func build() -> i64 {
    var i: i64 = 0
    var total: i64 = 0
    while i < 3000000 {
        total += i % 7
        i += 1
    }
    total
}

func label() -> String { "table" + "-" + "label" }

let TABLE: i64 = build()
let LABEL: String = label()

func reader(results: Channel[i64]) {
    results <- TABLE + LABEL.len() as i64
}

public func main() {
    scope {
        let ch = channel(32)
        var i = 0
        while i < 16 {
            spawn reader(ch)
            i += 1
        }
        var first: i64 = -1
        var same = true
        var k = 0
        while k < 16 {
            let v = <-ch
            if first < 0 { first = v } else if v != first { same = false }
            k += 1
        }
        println(f"{same} {first}")
    }
}
"#);
    // 8_999_994 (the sum of i % 7 for i < 3_000_000) plus the label's length,
    // 11.
    assert_eq!(out, "true 9000005\n");
}

#[test]
fn a_public_lazy_let_is_read_from_another_module() {
    let output = run_files(&[
        (
            "limits.code",
            "func compute() -> i64 { 40 + 2 }\nfunc name() -> String { \"lim\" + \"its\" }\npublic let LIMIT: i64 = compute()\npublic let NAME: String = name()\n",
        ),
        (
            "mod.code",
            "import limits.{LIMIT, NAME}\npublic func main() { println(f\"{LIMIT} {NAME}\") }\n",
        ),
    ]);
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "42 limits\n");
}

#[test]
fn noblock_and_realtime_code_cannot_read_a_lazy_let() {
    let output = run(r#"
func compute() -> i64 { 1 + 2 }
let ANSWER: i64 = compute()

@noblock
func hot() -> i64 { ANSWER }

public func main() { println(hot()) }
"#);
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("lazily initialised") && err.contains("may block"),
        "{err}"
    );
    // Read into a local first, outside the region: fine.
    let out = ok(r#"
func compute() -> i64 { 1 + 2 }
let ANSWER: i64 = compute()

@noblock
func hot(x: i64) -> i64 { x + 1 }

public func main() { let x = ANSWER; println(hot(x)) }
"#);
    assert_eq!(out, "4\n");
}

#[test]
fn an_initializer_that_panics_ends_the_program_at_the_first_read() {
    let output = run(r#"
import std.sys.terminate.{panic}

func bad() -> i64 { panic("boom") }
let VALUE: i64 = bad()

public func main() {
    println("before")
    println(VALUE)
    println("after")
}
"#);
    assert!(!output.status.success());
    // The `let` is not read until the second line.
    let out = stdout(&output);
    assert!(out.contains("before") && !out.contains("after"), "{out}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("boom"));
}

#[test]
fn a_program_that_never_reads_a_lazy_let_never_runs_its_initializer() {
    let out = ok(r#"
import std.sys.terminate.{panic}

func bad() -> i64 { panic("never runs") }
let UNUSED: i64 = bad()

public func main() { println("fine") }
"#);
    assert_eq!(out, "fine\n");
}

#[test]
fn frozen_arrays_and_maps_are_lazily_initialised_and_shared_by_tasks() {
    let out = ok(r#"
import std.collections.frozen.{FrozenArray, FrozenMap, freeze_array, freeze_map}
import std.collections.map.{Map}

func squares() -> FrozenArray[i64] {
    var xs: [i64] = []
    var i: i64 = 0
    while i < 10 {
        xs.push(i * i)
        i += 1
    }
    freeze_array(xs)
}

func routes() -> FrozenMap[str, i64] {
    let m: Map[str, i64] = Map.new()
    m.insert("home", 1)
    m.insert("about", 2)
    m.insert("blog", 3)
    freeze_map(m)
}

let SQUARES: FrozenArray[i64] = squares()
let ROUTES: FrozenMap[str, i64] = routes()

func reader(results: Channel[i64]) {
    let blog = ROUTES.get_or("blog", 0)
    results <- SQUARES.get(9) + blog + ROUTES.len() as i64
}

public func main() {
    let about = ROUTES.get_or("about", 0)
    let has_nope = ROUTES.contains_key("nope")
    let count = SQUARES.len()
    let third = SQUARES.get(3)
    println(f"{count} {third} {about} {has_nope}")
    // A copy is mutable and the frozen value is not affected.
    var copy = SQUARES.to_array()
    copy[0] = 100
    let original = SQUARES.get(0)
    let changed = copy[0]
    println(f"{changed} {original}")
    scope {
        let ch = channel(8)
        var i = 0
        while i < 8 {
            spawn reader(ch)
            i += 1
        }
        var total: i64 = 0
        var k = 0
        while k < 8 {
            total += <-ch
            k += 1
        }
        println(f"{total}")
    }
}
"#);
    assert_eq!(out, "10 9 2 false\n100 0\n696\n");
}

#[test]
fn only_the_standard_librarys_containers_are_shareable() {
    // The attribute means nothing outside the standard library: a class with
    // an array is not shareable, so it cannot be a lazy `let`.
    let output = run(r#"
@frozen_container
class Fake { items: [i64] }

func make() -> Fake { Fake { items: [1, 2] } }
let FAKE: Fake = make()

public func main() { println(FAKE.items.len()) }
"#);
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("`FAKE` is lazily initialised") && err.contains("a shareable type"),
        "{err}"
    );

    // A frozen array of arrays is not shareable either: the inner arrays are
    // mutable objects.
    let output = run(r#"
import std.collections.frozen.{FrozenArray, freeze_array}

func make() -> FrozenArray[[i64]] { freeze_array([[1], [2]]) }
let NESTED: FrozenArray[[i64]] = make()

public func main() { println(NESTED.len()) }
"#);
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("`NESTED` is lazily initialised"), "{err}");

    // A frozen array of frozen arrays is.
    let out = ok(r#"
import std.collections.frozen.{FrozenArray, freeze_array}

func inner() -> FrozenArray[i64] { freeze_array([1, 2, 3]) }
func make() -> FrozenArray[FrozenArray[i64]] { freeze_array([inner(), inner()]) }
let NESTED: FrozenArray[FrozenArray[i64]] = make()

public func main() {
    let row = NESTED.get(1)
    let n = row.get(2)
    println(n)
}
"#);
    assert_eq!(out, "3\n");
}

#[test]
fn a_frozen_array_is_passed_to_tasks_without_a_copy() {
    let out = ok(r#"
import std.collections.frozen.{FrozenArray, freeze_array}

func total(shared: FrozenArray[i64], results: Channel[i64]) {
    var sum: i64 = 0
    var i: usize = 0
    while i < shared.len() {
        sum += shared.get(i)
        i += 1
    }
    results <- sum
}

public func main() {
    var xs: [i64] = []
    var i: i64 = 0
    while i < 100 { xs.push(i); i += 1 }
    let frozen = freeze_array(xs)
    // Changing the original afterwards does not reach the frozen copy.
    xs[0] = 1000000
    scope {
        let ch = channel(4)
        spawn total(frozen, ch)
        spawn total(frozen, ch)
        let a = <-ch
        let b = <-ch
        println(f"{a} {b}")
    }
}
"#);
    assert_eq!(out, "4950 4950\n");
}

#[test]
fn the_verifier_uses_the_initializers_verified_postconditions_and_nothing_more() {
    // `compute()` promises a positive result, so every read of the `let` is.
    let out = ok(r#"
func compute() -> i64
    ensures result > 0
{
    5
}

let LIMIT: i64 = compute()

public func read() -> i64
    ensures result > 0
{
    LIMIT
}

public func main() { println(read()) }
"#);
    assert_eq!(out, "5\n");

    // Without the promise nothing is known about the value.
    let output = run(r#"
func compute() -> i64 { 5 }

let LIMIT: i64 = compute()

public func read() -> i64
    ensures result > 0
{
    LIMIT
}

public func main() { println(read()) }
"#);
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("result > 0"), "{err}");

    // An initializer that is not just such a call is opaque, however the
    // function it wraps is specified.
    let output = run(r#"
func compute() -> i64
    ensures result > 0
{
    5
}

let LIMIT: i64 = compute() - 10

public func read() -> i64
    ensures result > 0
{
    LIMIT
}

public func main() { println(read()) }
"#);
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("result > 0"), "{err}");
}

#[test]
fn freezing_copies_the_outer_array_and_nested_arrays_are_not_shareable() {
    // The frozen array is a copy of the array it was made from. An element
    // that is itself an array is still shared with whoever else holds it
    // (that is why a `FrozenArray[[i64]]` is refused wherever sharing is
    // needed; see `only_the_standard_librarys_containers_are_shareable`), so
    // this test only looks at what is a copy.
    let out = ok(r#"
import std.collections.frozen.{FrozenArray, freeze_array}

public func main() {
    var inner: [i64] = [1, 2, 3]
    var outer: [[i64]] = [inner]
    let frozen = freeze_array(outer)
    // Mutations after the freeze, through `outer` and through `inner`.
    outer[0] = [9, 9, 9]
    inner[0] = 100
    // A `FrozenArray[[i64]]` is not shareable, but it is still a copy of the
    // outer array: replacing an element of `outer` is not seen.
    let seen = frozen.get(0)
    println(seen.len())
    let again = frozen.to_array()
    println(again.len())

    // Frozen elements are what a shareable frozen array holds: nothing to
    // write through.
    var base: [i64] = [1, 2, 3]
    let row = freeze_array(base)
    let rows = freeze_array([row, row])
    base[0] = 500
    let first = rows.get(0)
    let value = first.get(0)
    println(value)
}
"#);
    assert_eq!(out, "3\n1\n1\n");
}

#[test]
fn what_a_frozen_value_hands_out_is_a_fresh_copy_and_it_iterates() {
    let out = ok(r#"
import std.collections.frozen.{FrozenArray, FrozenMap, freeze_array, freeze_map}
import std.collections.map.{Map}

public func main() {
    // `to_array` is a copy: writing it leaves the frozen value alone.
    let frozen = freeze_array([1, 2, 3])
    var copy = frozen.to_array()
    copy[0] = 100
    copy.push(4)
    let again = frozen.to_array()
    let a = frozen.get(0)
    let n = frozen.len()
    let m = again.len()
    println(f"{a} {n} {m}")

    let source: Map[i64, i64] = Map.new()
    let _ = source.insert(1, 10)
    let _ = source.insert(2, 20)
    let map = freeze_map(source)
    // `keys`, `values` and `entries` are copies too.
    var keys = map.keys()
    var values = map.values()
    var entries = map.entries()
    keys[0] = 99
    values[0] = 99
    entries[0] = (99, 99)
    keys.push(5)
    let mut_keys = keys.len()
    let k_total = map.keys().len()
    var sum_values: i64 = 0
    for v in map.values() { sum_values += v }
    var key_sum: i64 = 0
    for k in map.keys() { key_sum += k }
    println(f"{mut_keys} {k_total} {sum_values} {key_sum}")
    // The source map is separate: changing it does not reach the frozen one.
    let _ = source.insert(3, 30)
    let after = map.len()
    println(f"{after}")

    // `for x in frozen.iter()` and the same for a map.
    var total: i64 = 0
    for x in frozen.iter() { total += x }
    var pairs: i64 = 0
    for (k, v) in map.iter() { pairs += k * v }
    println(f"{total} {pairs}")
}
"#);
    assert_eq!(
        out,
        "1 3 3
3 2 30 3
2
6 50
"
    );
}

/// What the checks of a function body find in a lazy `let`'s initializer --
/// a precondition the verifier cannot prove, a literal out of range -- is
/// reported at the initializer as it is written. The initializer function
/// the compiler makes from it is spliced onto the end of the file, past the
/// programmer's text: a diagnostic pointing there crashed the renderer
/// ("SourceAnnotation range ... is beyond the end of buffer"), and then was
/// dropped altogether, so a violated precondition went unreported.
#[test]
fn an_initializers_errors_are_reported_where_it_is_written() {
    let output = run(r#"
func make(n: i64) -> String
    requires n > 0
{ f"{n}" }
let S: String = make(0)
let T: String = make(300 as u8 as i64)
public func main() { println(S) }
"#);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("__lazy_init"), "{stderr}");
    assert!(
        stderr.contains(
            "error: precondition of `make` might not hold: `n > 0` (counterexample: the \
             initializer of `S`"
        ),
        "{stderr}"
    );
    assert!(stderr.contains(" --> mod.code:5:17"), "{stderr}");
    assert!(stderr.contains("5 | let S: String = make(0)"), "{stderr}");
    assert!(stderr.contains(" --> mod.code:6:22"), "{stderr}");
}
