//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.ffi` modules that a program imports and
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
fn cstring_is_built_from_strings_bytes_and_addresses() {
    let out = ok(r#"
import std.ffi.cstring.{cstring_from_string, cstring_from_bytes, cstring_from_address, cstring_to_string, cstring_len, cstring_is_empty, cstring_byte_at, cstring_equals, cstring_concat, null_cstring}

extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func store_u8(addr: usize, value: u8);
}

public func main() {
    let a = cstring_from_string("héllo")
    let n = cstring_len(a)
    println(f"len {n}")
    if let b = cstring_byte_at(a, 0) {
        let v = b as i64
        println(f"first {v}")
    }
    let past = cstring_byte_at(a, 6)
    let has_past = past != nil
    println(f"past end {has_past}")
    let both = cstring_concat(a, cstring_from_string("!"))
    let m = cstring_len(both)
    println(f"concat {m}")
    if let s = cstring_to_string(both) {
        println(s)
    }
    let same = cstring_equals(a, cstring_from_string("héllo"))
    let diff = cstring_equals(a, both)
    println(f"equal {same} {diff}")
    // The length stops at the first null byte.
    let cut = cstring_from_bytes([104, 105, 0, 106])
    let k = cstring_len(cut)
    println(f"cut {k}")
    // From an address: "ok" and a terminator.
    let buf = stack_alloc(3, 1)
    store_u8(buf, 111)
    store_u8(buf + 1, 107)
    store_u8(buf + 2, 0)
    let raw = cstring_from_address(buf)
    if let t = cstring_to_string(raw) {
        println(t)
    }
    let empty = cstring_is_empty(null_cstring())
    println(f"empty {empty}")
    // Bytes that are not UTF-8 do not become a String.
    let bad = cstring_from_bytes([255, 254])
    let text = cstring_to_string(bad)
    let valid = text != nil
    println(f"valid {valid}")
}
"#);
    assert_eq!(
        out,
        "len 6\nfirst 104\npast end false\nconcat 7\nhéllo!\nequal true false\ncut 2\nok\nempty true\nvalid false\n"
    );
}
