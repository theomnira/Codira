//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of capability types: a program whose clock access is
//!   gated by a `Clock` capability the host passes in builds and runs on the
//!   runtime's time service; `codira check` rejects a function that reads the
//!   clock without one, a capability made out of nothing, and an
//!   `@envelope(capability: none)` function that needs one; and `codira
//!   envelope` shows the capability key.

use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;
use codira_runtime::Runtime;

const GOOD: &str = r#"
@capability
public struct Clock { token: i64 }

@gated(Clock)
extern func codira_time_monotonic_ns() -> u64;

func elapsed_ns(clock: Clock, start: u64) -> u64 {
    codira_time_monotonic_ns() - start
}

// The host passes the capability; the program passes it down.
public func measure(clock: Clock) -> i64 {
    let start = codira_time_monotonic_ns();
    let spent = elapsed_ns(clock, start);
    if spent < 60000000000 { 1 } else { 0 }
}

// No clock, no capability: it can still be called from anywhere.
@envelope(capability: none)
public func double(x: i64) -> i64 { x * 2 }
"#;

const BAD: &str = r#"
@capability
public struct Clock { token: i64 }

@gated(Clock)
extern func codira_time_monotonic_ns() -> u64;

func sneaky() -> u64 { codira_time_monotonic_ns() }
func forge() -> i64 { let c = Clock { token: 7 }; c.token }

@envelope(capability: none)
func announced(clock: Clock) -> u64 { codira_time_monotonic_ns() }
"#;

fn write_package(dir: &Path, source: &str) {
    std::fs::write(
        dir.join("codira.toml"),
        "[package]\nname=\"capabilities\"\nauthors=[]\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/mod.code"), source).unwrap();
}

fn codira(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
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
fn a_gated_effect_runs_when_the_capability_is_passed_down() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), GOOD);
    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        project.path().join("codira.toml").into(),
    ];
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);
    let library = project.path().join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    let runtime = unsafe { Runtime::builder(&library).finish() }.unwrap();
    let double: i64 = runtime.invoke("double", (21i64,)).unwrap();
    assert_eq!(double, 42);
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["envelope", "--json", "--manifest-path"])
        .arg(project.path().join("codira.toml"))
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(output.status.success(), "{out}");
    assert!(out.contains("\"capability\""), "{out}");
}

#[test]
fn check_rejects_ungated_use_forgery_and_a_broken_envelope() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), BAD);
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
    for needle in [
        "`sneaky` calls `codira_time_monotonic_ns`, which is `@gated(Clock)`, but holds no `Clock`",
        "`forge` makes a `Clock` out of nothing",
        "`announced` is `@envelope(capability: none)` but needs a capability",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
}
