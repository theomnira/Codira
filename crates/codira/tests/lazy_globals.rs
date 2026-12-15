//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of lazily initialised module-level `let`s: programs
//!   built and run by the real `codira` binary read `let`s whose initializers
//!   call functions or build records and strings, from one task and from many.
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
    // 8_999_994 (the sum of i % 7 for i < 3_000_000) plus the label's length, 11.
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
