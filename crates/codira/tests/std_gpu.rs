//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.gpu` modules that a program imports and runs:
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

/// The program's standard output and standard error, when it succeeds.
fn ok_both(source: &str) -> (String, String) {
    let out = run(source);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn a_profile_block_times_a_block_and_reports_on_stderr() {
    let (stdout, stderr) = ok_both(
        r#"
import std.gpu.profiler.{ProfileBlock, time_block, perf_counter_ns}

func work() {
    var i: i64 = 0
    var acc: i64 = 0
    while i < 100000 {
        acc += i
        i += 1
    }
}

public func main() {
    let block = ProfileBlock.new("demo")
    work()
    let elapsed = block.elapsed_ns()
    let measured = elapsed > 0
    let name = block.name()
    println(f"{name} {measured}")
    block.finish()
    let t = time_block(work)
    let positive = t > 0
    println(f"time_block {positive}")
    let a = perf_counter_ns()
    let b = perf_counter_ns()
    let monotonic = b >= a
    println(f"monotonic {monotonic}")
    let fixed = ProfileBlock.from_start("fixed", 0)
    let start = fixed.start_time()
    println(f"{start}")
}
"#,
    );
    assert_eq!(stdout, "demo true\ntime_block true\nmonotonic true\n0\n");
    assert!(
        stderr.starts_with("@ demo ") && stderr.trim_end().ends_with(" ns"),
        "{stderr}"
    );
}
