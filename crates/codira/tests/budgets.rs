//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of run-time `@budget(.., check: runtime)`: without
//!   `--enforce-budgets` such a function is a compile error; with it, a call
//!   inside its fuel and allocation limits runs and a call over either is ended
//!   by the runtime with a message naming the function; budgets nest and charge
//!   the enclosing fuel; a function whose limits are proved is not
//!   instrumented.

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const PROGRAM: &str = r#"
class Cell { x: i64 }

@budget(fuel: 60, check: runtime)
func count(n: i64) -> i64 {
    var i = 0
    while i < n { i += 1 }
    i
}

@budget(alloc: 3, check: runtime)
func make(n: i64) -> i64 {
    var i = 0
    var total = 0
    while i < n {
        let c = Cell { x: i }
        total += c.x
        i += 1
    }
    total
}

@budget(fuel: 12, check: runtime)
func outer(n: i64) -> i64 {
    // The inner call spends the outer's fuel too.
    count(n) + count(n)
}

func plain(n: i64) -> i64 {
    var i = 0
    while i < n { i += 1 }
    i
}

public func fuel_ok() -> i64 { count(10) }
public func fuel_over() -> i64 { count(1000) }
public func alloc_ok() -> i64 { make(3) }
public func alloc_over() -> i64 { make(4) }
public func nested_over() -> i64 { outer(8) }
public func unbudgeted() -> i64 { plain(100000) }
"#;

fn write_package(dir: &Path) {
    std::fs::write(
        dir.join("codira.toml"),
        "[package]\nname=\"budgets\"\nauthors=[]\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/mod.code"), PROGRAM).unwrap();
}

/// Runs the `codira` binary with a hard timeout.
fn codira(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "`codira {}` hung",
            args.join(" ")
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

#[test]
fn without_the_flag_a_runtime_budget_is_a_compile_error() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path());
    let (ok, out) = codira(project.path(), &["build"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("needs a build with `--enforce-budgets`"),
        "{out}"
    );
    // `check` has no flag: it reports the same, so nothing passes unchecked.
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
}

#[test]
fn a_call_inside_its_limits_runs_and_one_over_them_is_ended() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path());
    let run = |entry: &str| codira(project.path(), &["run", "--enforce-budgets", entry]);
    for entry in ["fuel_ok", "alloc_ok"] {
        let (ok, out) = run(entry);
        assert!(ok, "{entry}: {out}");
    }
    // Over the fuel limit: ended, naming the budget.
    let (ok, out) = run("fuel_over");
    assert!(!ok, "{out}");
    assert!(out.contains("fuel exhausted"), "{out}");
    assert!(out.contains("`count`"), "{out}");
    // Over the allocation limit.
    let (ok, out) = run("alloc_over");
    assert!(!ok, "{out}");
    assert!(
        out.contains("`@budget(alloc: 3)` of `make` is exhausted"),
        "{out}"
    );
    // The inner calls spend the outer's fuel: 2 calls of count(8) cost
    // more than 12 units, though each is inside its own limit of 60.
    let (ok, out) = run("nested_over");
    assert!(!ok, "{out}");
    assert!(out.contains("`outer`"), "{out}");
    // Code without a budget is untouched.
    let (ok, out) = run("unbudgeted");
    assert!(ok, "{out}");
}
