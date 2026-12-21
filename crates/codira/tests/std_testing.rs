//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.testing` modules that a program imports and runs:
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
fn a_suite_runs_its_tests_in_order_and_reports_each_outcome() {
    let out = ok(r#"
import std.testing.suite.{test_suite_new, test_suite_add_test, test_suite_run, test_suite_run_and_print, suite_results_all_passed, suite_results_failures, suite_results_report}

func adds() -> String? {
    if 2 + 2 == 4 { return nil }
    "arithmetic is broken"
}

func fails() -> String? { "expected 1, got 2" }

func also_passes() -> String? { nil }

public func main() {
    let suite = test_suite_new("demo")
    test_suite_add_test(suite, "adds", adds)
    test_suite_add_test(suite, "fails", fails)
    test_suite_add_test(suite, "also_passes", also_passes)
    let results = test_suite_run(suite)
    let all = suite_results_all_passed(results)
    let failures = suite_results_failures(results)
    let first = failures[0]
    let count = failures.len()
    let total = results.total
    let passed = results.passed
    println(f"{all} {count} {first} {total} {passed}")
    let report = suite_results_report(results)
    let has_pass = report.contains("PASS  adds")
    let has_fail = report.contains("FAIL  fails -- expected 1, got 2")
    let has_totals = report.contains("Total: 3  Passed: 2  Failed: 1")
    println(f"{has_pass} {has_fail} {has_totals}")
    let ok_suite = test_suite_new("clean")
    test_suite_add_test(ok_suite, "adds", adds)
    let clean = test_suite_run_and_print(ok_suite)
    println(f"clean {clean}")
}
"#);
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some("false 1 fails 3 2"));
    assert_eq!(lines.next(), Some("true true true"));
    // `run_and_print` prints the report, then the program prints the verdict.
    assert!(out.contains("=== Test Suite: clean ==="), "{out}");
    assert!(out.trim_end().ends_with("clean true"), "{out}");
}

#[test]
fn assertions_pass_silently_and_a_failed_one_prints_what_differed_and_aborts() {
    let out = ok(r#"
import std.testing.testing.{assert_true, expect_true, assert_false, expect_false, assert_equal, expect_equal, assert_not_equal, expect_not_equal, expect_close, expect_almost_equal, expect_greater, expect_greater_equal, expect_less, expect_none, expect_some, expect_contains, assert_is_some}

public func main() {
    assert_true(1 < 2, "ordering")
    expect_true(true)
    assert_false(2 < 1, "ordering")
    expect_false(false)
    assert_equal(4, 2 + 2, "sum")
    expect_equal("a", "a")
    expect_not_equal(1.5, 2.5)
    assert_not_equal(1, 2, "different")
    expect_close(0.1 + 0.2, 0.3)
    expect_almost_equal(100.0, 101.0, 2.0)
    expect_greater(3, 2)
    expect_greater_equal(3, 3)
    expect_less("apple", "pear")
    let nothing: i64? = nil
    expect_none(nothing)
    let something: i64? = 7
    let v = expect_some(something)
    let w = assert_is_some(something, "has a value")
    expect_contains("hello world", "o w")
    println(f"all passed {v} {w}")
}
"#);
    assert_eq!(out, "all passed 7 7\n");

    for (assertion, expected) in [
        (
            r#"assert_equal(1 + 1, 3, "sum")"#,
            "panic: assert_equal failed: sum (expected: 3, actual: 2)",
        ),
        (
            r#"expect_greater(1, 2)"#,
            "panic: assert_greater failed: value not greater (actual: 1, must exceed: 2)",
        ),
        (
            r#"expect_close(1.0, 1.5)"#,
            "panic: assert_almost_equal failed: values not almost equal (expected: 1.5, actual: 1.0, diff: 0.5, tolerance: 1e-7)",
        ),
        (
            r#"expect_contains("abc", "z")"#,
            "panic: assert_contains failed: substring not found (\"abc\" does not contain \"z\")",
        ),
    ] {
        let program = format!(
            "import std.testing.testing.{{assert_equal, expect_greater, expect_close, expect_contains}}\n\npublic func main() {{\n    println(\"before\")\n    {assertion}\n    println(\"after\")\n}}\n"
        );
        let out = run(&program);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n", "{assertion}");
        assert!(!out.status.success(), "{assertion}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "wanted `{expected}` in:\n{stderr}");
    }
}
