//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - A stack frame larger than the guard page below a stack does not step over
//!   it: a task that recurses too deeply with such frames is stopped as any
//!   stack overflow is, instead of writing into the memory beyond.

#![cfg(unix)]

use std::{ffi::OsString, fmt::Write as _, process::Command};

use codira::run_with_args;

/// A program whose task recurses through frames of about `8 * 4 KiB`.
fn program() -> String {
    let fields = |prefix: &str, ty: &str, count: usize| {
        (0..count)
            .map(|i| format!("{prefix}{i}: {ty}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut source = format!("public struct A {{ {} }}\n", fields("f", "i64", 16));
    let _ = writeln!(source, "public struct B {{ {} }}", fields("a", "A", 16));
    let _ = writeln!(source, "public struct C {{ {} }}", fields("b", "B", 4));
    let _ = writeln!(
        source,
        "func a(n: i64) -> A {{ A {{ {} }} }}",
        fields("f", "n", 16)
    );
    let _ = writeln!(
        source,
        "func b(n: i64) -> B {{ let x = a(n)\n B {{ {} }} }}",
        fields("a", "x", 16)
    );
    source.push_str(
        "func deep(n: i64) -> i64 {\n\
         \x20   let v = C { b0: b(n), b1: b(n + 1), b2: b(n + 2), b3: b(n + 3) }\n\
         \x20   if n == 0 { return v.b3.a15.f15 }\n\
         \x20   deep(n - 1) + v.b0.a0.f0\n\
         }\n\
         func worker(results: Channel[i64]) { results <- deep(100000000) }\n\
         public func main() {\n\
         \x20   scope {\n\
         \x20       let results = channel(1)\n\
         \x20       spawn worker(results)\n\
         \x20       println(<-results)\n\
         \x20   }\n\
         }\n",
    );
    source
}

#[test]
fn a_large_frame_cannot_step_over_the_guard_page() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"deep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), program()).unwrap();
    let exe = dir.path().join("deep");
    std::env::set_var("CODIRA_LAUNCHER", env!("CARGO_BIN_EXE_codira-launcher"));
    // Unoptimized, so that the frames keep their size.
    let mut args: Vec<OsString> = ["codira", "build", "--exe", "-O", "0", "--manifest-path"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(dir.path().join("codira.toml").into());
    args.push("-o".into());
    args.push(exe.clone().into());
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);

    let output = Command::new(&exe).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("has overflowed its stack"),
        "{:?}\n{stderr}",
        output.status
    );
}
