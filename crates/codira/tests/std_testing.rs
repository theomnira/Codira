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
