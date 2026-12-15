//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.builtin` modules that a program imports and
//!   runs: each test builds and runs a program with the real `codira` binary
//!   and compares what it prints.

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
