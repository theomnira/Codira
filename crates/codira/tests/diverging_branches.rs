//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - A function whose `if` and `else` both end the process (or both
//!   return) builds and runs: neither branch is followed by a jump to the
//!   merge block, and the function does not append a `return` after a
//!   block that is already terminated.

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

fn exit_code(source: &str) -> (Option<i32>, String) {
    let out = run(source);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
    )
}

#[test]
fn an_if_and_else_that_both_exit_end_the_function_cleanly() {
    let (code, stdout) = exit_code(
        r#"
import std.sys.terminate.{exit}

func finish(ok: bool) {
    if ok {
        exit(3);
    } else {
        exit(1);
    }
}

public func main() {
    println("before")
    finish(true)
}
"#,
    );
    assert_eq!(code, Some(3));
    assert_eq!(stdout, "before\n");
    let (code, _) = exit_code(
        r#"
import std.sys.terminate.{exit}

func finish(ok: bool) {
    if ok {
        exit(3);
    } else {
        exit(1);
    }
}

public func main() {
    finish(false)
}
"#,
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_chain_of_diverging_branches_and_a_value_returning_one_still_build() {
    let (code, stdout) = exit_code(
        r#"
import std.sys.terminate.{exit}

func code_for(n: i64) {
    if n < 0 {
        exit(10);
    } else if n == 0 {
        exit(20);
    } else {
        exit(30);
    }
}

func pick(n: i64) -> i64 {
    if n > 0 {
        return 1;
    } else {
        return 2;
    }
}

public func main() {
    let p = pick(5)
    println(f"{p}")
    code_for(0)
}
"#,
    );
    assert_eq!(code, Some(20));
    assert_eq!(stdout, "1\n");
}
