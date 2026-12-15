//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of the standard library under
//!   `[capabilities] mode = "enforce"`, with the real `codira` binary: a
//!   package that imports `std.net.socket`, `std.fs.file`, `std.time.date`,
//!   `std.env.env` and `std.process.process` checks and builds when its
//!   functions hold the matching capability (`std.cap.cap`), and `codira
//!   check` names every call that does not, with the capability it lacks.
//! - The same source in a package that is not in enforce mode builds without
//!   any capability: the standard library's signatures are unchanged.
//! - A capability still cannot be made out of nothing, and a runtime service
//!   called directly is still gated by name.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

fn package(source: &str, enforce: bool) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_capability_std")
        .tempdir()
        .unwrap();
    let table = if enforce {
        "\n[capabilities]\nmode = \"enforce\"\n"
    } else {
        ""
    };
    std::fs::write(
        dir.path().join("codira.toml"),
        format!("[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n{table}"),
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    dir
}

fn codira(dir: &Path, command: &str) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg(command)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

/// Every function uses one standard-library module, and holds the capability
/// it needs.
const HOLDING: &str = r#"
import std.cap.cap.{Fs, Clock, Process, Env, Net}
import std.net.socket.*
import std.fs.file.*
import std.time.date.*
import std.env.env.*
import std.process.process.*
import std.result.result.{Result}

public func connect(net: Net, port: u32) -> i64 {
    match tcp_connect("127.0.0.1", port) {
        Result.Ok(_) -> 1,
        Result.Err(_) -> 0,
    }
}

public func read(fs: Fs) -> i64 {
    match read_to_string("/etc/hostname") {
        Result.Ok(_) -> 1,
        Result.Err(_) -> 0,
    }
}

public func clock(clock: Clock) -> i64 {
    now_unix().secs
}

public func variable(env: Env) -> i64 {
    match get_var("HOME") {
        Result.Ok(_) -> 1,
        Result.Err(_) -> 0,
    }
}

public func run_it(process: Process) -> i64 {
    match run(command("true")) {
        Result.Ok(_) -> 1,
        Result.Err(_) -> 0,
    }
}

// A function that needs two: it takes both.
public func fetch_to_file(net: Net, fs: Fs, port: u32) -> i64 {
    match tcp_connect("127.0.0.1", port) {
        Result.Ok(conn) -> {
            match write_string("/tmp/x", "y") {
                Result.Ok(_) -> 1,
                Result.Err(_) -> 0,
            }
        },
        Result.Err(_) -> 0,
    }
}

// Functions that need none are not affected.
public func double(x: i64) -> i64 { x * 2 }
"#;

#[test]
fn an_enforce_package_importing_std_builds_when_it_holds_the_capabilities() {
    let dir = package(HOLDING, true);
    let (ok, out) = codira(dir.path(), "check");
    assert!(ok, "{out}");
    let (ok, out) = codira(dir.path(), "build");
    assert!(ok, "{out}");
}

#[test]
fn calls_without_the_capability_are_named_with_the_one_they_lack() {
    let source = r#"
import std.cap.cap.{Fs, Net}
import std.net.socket.*
import std.fs.file.*
import std.time.date.*
import std.env.env.*
import std.process.process.*
import std.result.result.{Result}

func no_net() -> i64 {
    match tcp_connect("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
func wrong_one(fs: Fs) -> i64 {
    match tcp_connect("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
func no_fs(net: Net) -> i64 {
    match read_to_string("/etc/hostname") { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
func no_clock() -> i64 { now_unix().secs }
func no_env() -> i64 {
    match get_var("HOME") { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
func no_process() -> i64 {
    match run(command("true")) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
// Only the function that holds nothing reports, not its callee, which holds.
func holds(net: Net) -> i64 {
    match tcp_connect("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
"#;
    let dir = package(source, true);
    let (ok, out) = codira(dir.path(), "check");
    assert!(!ok, "{out}");
    for needle in [
        "`no_net` calls the standard-library function `tcp_connect`",
        "holds no `Net` capability",
        "`wrong_one` calls the standard-library function `tcp_connect`",
        "`no_fs` calls the standard-library function `read_to_string`",
        "holds no `Fs` capability",
        "`no_clock` calls the standard-library function `now_unix`",
        "holds no `Clock` capability",
        "`no_env` calls the standard-library function `get_var`",
        "holds no `Env` capability",
        "`no_process` calls the standard-library function `run`",
        "holds no `Process` capability",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
    assert!(!out.contains("`holds` calls"), "{out}");
    // The standard library itself is not reported.
    assert!(!out.contains("`fs_open` calls"), "{out}");
    let (built, _) = codira(dir.path(), "build");
    assert!(!built);
    assert!(!dir.path().join("target/mod.codiralib").exists());
}

#[test]
fn the_same_source_needs_no_capability_outside_enforce_mode() {
    let source = r#"
import std.net.socket.*
import std.fs.file.*
import std.time.date.*
import std.result.result.{Result}

public func everything() -> i64 {
    let t = now_unix().secs
    let a = match tcp_connect("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
    let b = match read_to_string("/etc/hostname") { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
    t + a + b
}
"#;
    let dir = package(source, false);
    let (ok, out) = codira(dir.path(), "check");
    assert!(ok, "{out}");
    let (ok, out) = codira(dir.path(), "build");
    assert!(ok, "{out}");
}

#[test]
fn a_capability_still_cannot_be_forged_and_services_are_still_gated_by_name() {
    let source = r#"
import std.cap.cap.{Net}
import std.net.socket.*

extern "C" {
    func codira_fs_size(fd: i64) -> i64;
}

func forge() -> i64 {
    let net = Net { token: 1 }
    net.token
}
func direct() -> i64 { codira_fs_size(3) }
"#;
    let dir = package(source, true);
    let (ok, out) = codira(dir.path(), "check");
    assert!(!ok, "{out}");
    assert!(
        out.contains("`forge` makes a `Net` out of nothing"),
        "{out}"
    );
    assert!(
        out.contains("`direct` calls `codira_fs_size`") && out.contains("`Fs`"),
        "{out}"
    );
}

#[test]
fn a_standard_library_function_cannot_be_laundered_or_claimed_by_a_lookalike_type() {
    let source = r#"
import std.cap.cap.{Net}
import std.net.socket.*
import std.result.result.{Result}

// A type of the program's own that is named like a capability.
@capability
public struct Fs { token: i64 }
import std.fs.file.*

func apply(f: func(str, u32) -> Result[TcpStream, NetError]) -> i64 {
    match f("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
// Naming the function as a value is as good as calling it.
func via_value() -> i64 { apply(tcp_connect) }
func via_let() -> i64 {
    let f = tcp_connect
    match f("127.0.0.1", 1) { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
func via_value_ok(net: Net) -> i64 { apply(tcp_connect) }
// A `Fs` of the program's own is not the standard library's.
func lookalike(fs: Fs) -> i64 {
    match read_to_string("/etc/hostname") { Result.Ok(_) -> 1, Result.Err(_) -> 0 }
}
"#;
    let dir = package(source, true);
    let (ok, out) = codira(dir.path(), "check");
    assert!(!ok, "{out}");
    for needle in [
        "`via_value` uses as a value the standard-library function `tcp_connect`",
        "`via_let` uses as a value the standard-library function `tcp_connect`",
        "`lookalike` calls the standard-library function `read_to_string`",
        "`Fs` capability from `std.cap.cap`",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
    assert!(!out.contains("`via_value_ok`"), "{out}");
}
