//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of `[capabilities] mode = "enforce"`: a package that uses
//!   the runtime's clock, files, process or foreign code without holding the
//!   matching capability is rejected by `codira check` and `codira build` (no
//!   library is written); the same source without the table builds, so the mode
//!   is opt-in; and a package that passes its capabilities down builds and
//!   runs.

use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;
use codira_runtime::Runtime;

const SERVICES: &str = r#"
@capability
public struct Clock { token: i64 }
@capability
public struct Fs { token: i64 }

extern "C" {
    func codira_time_monotonic_ns() -> u64;
    func codira_fs_size(fd: i64) -> i64;
    func codira_exit(code: i32);
    func codira_hash_blake3(data: usize, len: usize, dest: usize) -> bool;
}
"#;

const GOOD: &str = r#"
func elapsed(clock: Clock, start: u64) -> u64 { codira_time_monotonic_ns() - start }

public func measure(clock: Clock) -> i64 {
    let start = codira_time_monotonic_ns();
    if elapsed(clock, start) < 60000000000 { 1 } else { 0 }
}

// No capability needed: it touches nothing outside the program.
public func hash_ok(a: usize) -> bool { codira_hash_blake3(a, 0, a) }

public func double(x: i64) -> i64 { x * 2 }
"#;

const BAD: &str = r#"
func sneaky() -> u64 { codira_time_monotonic_ns() }
func wrong(clock: Clock) -> i64 { codira_fs_size(3) }
func quits() { codira_exit(1) }
public func double(x: i64) -> i64 { x * 2 }
"#;

fn write_package(dir: &Path, source: &str, capabilities: bool) {
    let table = if capabilities {
        "\n[capabilities]\nmode = \"enforce\"\n"
    } else {
        ""
    };
    std::fs::write(
        dir.join("codira.toml"),
        format!("[package]\nname=\"capmode\"\nauthors=[]\nversion=\"0.1.0\"\n{table}"),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/mod.code"), format!("{SERVICES}{source}")).unwrap();
}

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

fn build(dir: &Path) -> codira::ExitStatus {
    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        dir.join("codira.toml").into(),
    ];
    run_with_args(args).unwrap()
}

#[test]
fn enforce_mode_rejects_ambient_authority_in_check_and_build() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), BAD, true);
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
    for needle in [
        "`sneaky` calls `codira_time_monotonic_ns`",
        "holds no `Clock` capability",
        "`wrong` calls `codira_fs_size`",
        "holds no `Fs` capability",
        "`quits` calls `codira_exit`",
        "holds no `Process` capability",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
    assert_eq!(build(project.path()), codira::ExitStatus::Error);
    assert!(!project.path().join("target/mod.codiralib").exists());
}

#[test]
fn the_same_source_builds_without_the_mode() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), BAD, false);
    assert_eq!(build(project.path()), codira::ExitStatus::Success);
}

#[test]
fn passing_the_capabilities_down_builds_and_runs() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), GOOD, true);
    assert_eq!(build(project.path()), codira::ExitStatus::Success);
    let library = project.path().join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    let runtime = unsafe { Runtime::builder(&library).finish() }.unwrap();
    let doubled: i64 = runtime.invoke("double", (21i64,)).unwrap();
    assert_eq!(doubled, 42);
}
