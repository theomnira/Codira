//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - `codira infer` through the real binary: it proposes loop invariants and
//!   writes nothing without `--apply`; `--apply` needs `--yes` off a terminal;
//!   `--suggest-requires` proposes a contract for a raw load, proves it, and
//!   never edits a file.

use std::{
    path::Path,
    process::{Command, Output},
};

const LOOPS: &str = r#"
func count(n: i64) -> i64
    requires n >= 0
    ensures result == n
{
    var i = 0
    while i < n {
        i += 1
    }
    i
}
"#;

const RAW: &str = r#"
extern "codira-intrinsic" {
    func load_u8(addr: usize) -> u8;
}

func total(data: usize, len: usize) -> u64 {
    var s: u64 = 0;
    var i: usize = 0;
    while i < len {
        s = s + (load_u8(data + i) as u64);
        i = i + 1;
    }
    s
}
"#;

fn source_dir(text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mod.code"), text).unwrap();
    dir
}

fn infer(dir: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("infer")
        .arg("--path")
        .arg(dir)
        .args(extra)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn infer_proposes_and_writes_nothing_by_default() {
    let dir = source_dir(LOOPS);
    let out = infer(dir.path(), &[]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("invariant i <= n"), "{text}");
    assert!(text.contains("re-proved by the checker"), "{text}");
    assert_eq!(std::fs::read_to_string(dir.path().join("mod.code")).unwrap(), LOOPS);
}

#[test]
fn apply_off_a_terminal_needs_yes_and_then_writes_the_invariants() {
    let dir = source_dir(LOOPS);
    let refused = infer(dir.path(), &["--apply"]);
    assert!(!refused.status.success());
    assert_eq!(std::fs::read_to_string(dir.path().join("mod.code")).unwrap(), LOOPS);

    let applied = infer(dir.path(), &["--apply", "--yes"]);
    assert!(applied.status.success(), "{}", stdout(&applied));
    let written = std::fs::read_to_string(dir.path().join("mod.code")).unwrap();
    assert!(written.contains("invariant i <= n"), "{written}");
    // What was written is now an ordinary proof: nothing is left to infer.
    let again = stdout(&infer(dir.path(), &[]));
    assert!(again.contains("0 before, 0 after"), "{again}");
}

#[test]
fn suggest_requires_proves_a_region_and_edits_nothing() {
    let dir = source_dir(RAW);
    let out = infer(dir.path(), &["--suggest-requires"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("requires readable(data, len)"), "{text}");
    assert!(text.contains("in the function itself: 1 of 1 proven"), "{text}");
    assert_eq!(std::fs::read_to_string(dir.path().join("mod.code")).unwrap(), RAW);
}
