//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end test of `std.env.env`: a Codira program run by the real
//!   `codira` binary, in a process of its own with a known environment and
//!   working directory, reads, sets and removes variables, lists them, reads
//!   and changes the current directory, and reports the temporary directory and
//!   its process id.
//! - The error paths: an unset variable and an invalid name, and a directory
//!   that does not exist.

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

/// `path` without the `\\?\` prefix `canonicalize` puts on Windows paths,
/// as the process reports its directories.
fn plain(path: std::path::PathBuf) -> std::path::PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) => std::path::PathBuf::from(rest),
        None => path,
    }
}

#[test]
fn std_env_reads_and_changes_the_process_environment() {
    let dir = tempfile::Builder::new()
        .prefix("codira_env_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let target = tempfile::tempdir().unwrap();
    let target_path = plain(target.path().canonicalize().unwrap());
    let program = r#"
import std.env.env.*
import std.result.result.{Result}
import std.error.error.{Error}

func show(label: str, r: Result[String, EnvError]) {
    match r {
        Result.Ok(text) -> println(f"{label}: {text}"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

func show_unit(label: str, r: Result[i64, EnvError]) {
    match r {
        Result.Ok(_) -> println(f"{label}: ok"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

public func main() {
    // Set by the test, before the program starts.
    show("preset", get_var("CODIRA_TEST_PRESET"))
    show("unset", get_var("CODIRA_TEST_UNSET"))
    show("bad name", get_var("A=B"))
    show_unit("set", set_var("CODIRA_TEST_NEW", "héllo"))
    show("new", get_var("CODIRA_TEST_NEW"))
    println(has_var("CODIRA_TEST_NEW"))
    let fallback = var_or("CODIRA_TEST_UNSET", "dflt")
    println(fallback)
    show_unit("set long", set_var("CODIRA_TEST_LONG", "{long}"))
    match get_var("CODIRA_TEST_LONG") {
        Result.Ok(text) -> {
            let n = text.len()
            println(f"long {n}")
        },
        Result.Err(_) -> println("long failed"),
    }
    show_unit("remove", remove_var("CODIRA_TEST_NEW"))
    println(has_var("CODIRA_TEST_NEW"))
    var found = false
    let all = vars()
    var i: usize = 0
    while i < all.len() {
        if all[i] == "CODIRA_TEST_PRESET=present" { found = true }
        i += 1
    }
    println(found)
    show("cwd", current_dir())
    show_unit("chdir missing", set_current_dir("/definitely/not/here"))
    show_unit("chdir", set_current_dir("{target}"))
    show("cwd after", current_dir())
    show("tmp", temp_dir())
    println(process_id() > 0)
}
"#
    .replace(
        "{target}",
        &target_path.to_str().unwrap().replace('\\', "\\\\"),
    )
    .replace("{long}", &"x".repeat(6000));
    std::fs::write(dir.path().join("src/mod.code"), program).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = plain(tmp.path().canonicalize().unwrap());
    let work = tempfile::tempdir().unwrap();
    let work_path = plain(work.path().canonicalize().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .current_dir(&work_path)
        .env("CODIRA_STD_PATH", std_dir())
        .env("CODIRA_TEST_PRESET", "present")
        .env("TMPDIR", &tmp_path)
        // Where Windows looks for the temporary directory.
        .env("TMP", &tmp_path)
        .env("TEMP", &tmp_path)
        .env_remove("CODIRA_TEST_UNSET")
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = format!(
        "preset: present
unset: error variable not set
bad name: error invalid name, value or path
set: ok
new: héllo
true
dflt
set long: ok
long 6000
remove: ok
false
true
cwd: {work}
chdir missing: error operating system error
chdir: ok
cwd after: {target}
tmp: {tmp}
true
",
        work = work_path.display(),
        target = target_path.display(),
        tmp = tmp_path.display()
    );
    assert_eq!(stdout, expected);
}
