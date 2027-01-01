//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 1, 2027
//!
//! Functionality:
//! - A library guards its own exports: opened as `bun:ffi` opens it, with no
//!   Codira runtime, a panic in a second entry is reported to the caller and
//!   the process goes on.

#![cfg(unix)]

use std::ffi::OsString;

use codira::run_with_args;
use libloading::{Library, Symbol};

const SOURCE: &str = r#"
@export("C")
public func divide(a: i64, b: i64) -> i64 { a / b }

func share(n: i32) -> i32 { 100 / (n - 10) }

@export("C")
public func nested(n: i32) -> i32 { share(n) + 1 }

@export("C")
@runtime_checked
public func doubled(n: i32) -> i32
    requires n >= 0
{
    n * 2
}

@export("C")
public func must(n: i32) {
    let ignored = 10 / n
}

@export("C")
public func add(a: i32, b: i32) -> i32 { a + b }

@export("C")
public func summed(n: i64) -> i64 {
    var total = 0
    var i = 1
    while i <= n {
        total += 100 / i
        i += 1
    }
    total
}

@export("C")
public func first(n: i32) -> i32 {
    let table = [n, 2, 3]
    table[0]
}
"#;

/// What a guarded entry wrote, as `codira_abi::GUARDED_EXPORT_PREFIX` says.
fn failure(report: &[u64; 8]) -> Option<String> {
    let text = |address: u64, length: u64| {
        // Safety: the library reports a string of its own, with its length.
        let bytes = unsafe { std::slice::from_raw_parts(address as *const u8, length as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    match report[0] {
        0 => None,
        1 | 2 => Some(text(report[1], report[2])),
        kind => panic!("unknown kind {kind}"),
    }
}

#[test]
fn a_panic_returns_to_a_host_without_the_runtime() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("codira.toml"),
        "[package]\nname = \"guarded\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/mod.code"), SOURCE).unwrap();
    let args: Vec<OsString> = [
        "codira",
        "build",
        "--manifest-path",
        &project.path().join("codira.toml").display().to_string(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);

    // Safety: the library was just built, and the signatures below are those
    // of its source.
    unsafe {
        let library = Library::new(project.path().join("target/mod.codiralib")).unwrap();
        type Divide = unsafe extern "C" fn(i64, i64, *mut [u64; 8]) -> i64;
        type Unary = unsafe extern "C" fn(i32, *mut [u64; 8]) -> i32;
        type Unit = unsafe extern "C" fn(i32, *mut [u64; 8]);
        let divide: Symbol<'_, Divide> = library.get(b"codira_guarded_divide").unwrap();
        let nested: Symbol<'_, Unary> = library.get(b"codira_guarded_nested").unwrap();
        let doubled: Symbol<'_, Unary> = library.get(b"codira_guarded_doubled").unwrap();
        let must: Symbol<'_, Unit> = library.get(b"codira_guarded_must").unwrap();

        let mut report = [0_u64; 8];
        assert_eq!(divide(84, 2, &mut report), 42);
        assert_eq!(failure(&report), None);

        assert_eq!(divide(1, 0, &mut report), 0);
        assert_eq!(failure(&report).unwrap(), "attempt to divide by zero");
        assert_eq!(report[5], 3, "the line of the division");

        // A panic two frames down, and the next call works.
        nested(10, &mut report);
        assert_eq!(failure(&report).unwrap(), "attempt to divide by zero");
        assert_eq!(nested(20, &mut report), 11);
        assert_eq!(failure(&report), None);

        doubled(-1, &mut report);
        assert_eq!(
            failure(&report).unwrap(),
            "precondition of `doubled` violated"
        );
        assert_eq!(doubled(21, &mut report), 42);
        assert_eq!(failure(&report), None);

        must(0, &mut report);
        assert_eq!(failure(&report).unwrap(), "attempt to divide by zero");
        must(5, &mut report);
        assert_eq!(failure(&report), None);

        // A loop, which has a safepoint poll of the runtime's in it.
        type Loop = unsafe extern "C" fn(i64, *mut [u64; 8]) -> i64;
        let summed: Symbol<'_, Loop> = library.get(b"codira_guarded_summed").unwrap();
        assert_eq!(summed(4, &mut report), 100 + 50 + 33 + 25);
        assert_eq!(failure(&report), None);

        // Each thread returns to its own call.
        let address = *divide;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    let mut report = [0_u64; 8];
                    for i in 0..20_000 {
                        let result = address(i, i % 2, &mut report);
                        assert_eq!(failure(&report).is_some(), i % 2 == 0);
                        assert_eq!(result, if i % 2 == 0 { 0 } else { i });
                    }
                });
            }
        });

        // A function that cannot fail, or that needs more of its host than
        // this, has no second entry.
        for name in ["codira_guarded_add", "codira_guarded_first"] {
            assert!(library.get::<Unary>(name.as_bytes()).is_err(), "{name}");
        }
    }
}
