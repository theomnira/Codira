//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.fs.file` and `std.fs.dir`: a Codira program
//!   built and run by the real `codira` binary imports them and makes
//!   directories, writes and reads files, reads text, lists a directory,
//!   reads metadata and creates a temporary file, and the tests check what
//!   it printed and what is on disk.
//! - The error paths: a missing file, a directory read as a file, a file
//!   listed as a directory, an existing directory, a non-empty directory and
//!   bytes that are not UTF-8.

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

fn run(source: &str) -> String {
    let dir = tempfile::Builder::new()
        .prefix("codira_fs_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn files_directories_and_metadata_work_through_std_fs() {
    let work = tempfile::tempdir().unwrap();
    let base = work.path().to_str().unwrap().replace('\\', "\\\\");
    let program = r#"
import std.fs.file.*
import std.result.result.{Result}
import std.error.error.{Error}
import std.fs.dir.{fs_temp_file, FS_KIND_FILE}
import std.fs.fs.{fs_close, fs_remove}

extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func load_u64(addr: usize) -> u64;
}

func show(label: str, r: Result[i64, FileError]) {
    match r {
        Result.Ok(n) -> println(f"{label}: ok {n}"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

public func main() {
    let base = "{base}"
    show("mkdir_all", create_dir_all("{base}/a/b"))
    show("mkdir_all again", create_dir_all("{base}/a/b"))
    show("write_string", write_string("{base}/a/hello.txt", "héllo, Codira"))
    let bytes = array_filled(65 as u8, 10000)
    show("write_file", write_file("{base}/a/big.bin", bytes))
    match read_to_string("{base}/a/hello.txt") {
        Result.Ok(text) -> println(text),
        Result.Err(e) -> println(e.message()),
    }
    match read_file("{base}/a/big.bin") {
        Result.Ok(data) -> {
            let n = data.len()
            let last = data[9999]
            println(f"big {n} {last}")
        },
        Result.Err(e) -> println(e.message()),
    }
    match metadata("{base}/a/hello.txt") {
        Result.Ok(m) -> {
            let size = m.size
            let ro = m.readonly
            let set = m.modified_secs > 1000000
            println(f"size {size} readonly {ro} time_set {set}")
        },
        Result.Err(e) -> println(e.message()),
    }
    match list_dir("{base}/a") {
        Result.Ok(names) -> {
            let n = names.len()
            println(f"entries {n}")
        },
        Result.Err(e) -> println(e.message()),
    }
    println(exists("{base}/a/b"))
    println(exists("{base}/nope"))
    // Errors.
    match read_file("{base}/nope") { Result.Ok(_) -> println("?"), Result.Err(e) -> println(e.message()) }
    match read_file("{base}/a") { Result.Ok(_) -> println("?"), Result.Err(e) -> println(e.message()) }
    match list_dir("{base}/a/hello.txt") { Result.Ok(_) -> println("?"), Result.Err(e) -> println(e.message()) }
    show("remove nonempty", remove_dir("{base}/a"))
    show("remove empty", remove_dir("{base}/a/b"))
    show("write into missing dir", write_string("{base}/zzz/x.txt", "x"))
    let raw = array_filled(255 as u8, 3)
    show("write bad utf8", write_file("{base}/bad.bin", raw))
    match read_to_string("{base}/bad.bin") { Result.Ok(_) -> println("?"), Result.Err(e) -> println(e.message()) }
    // A temporary file.
    let path = stack_alloc(512, 8)
    let len = stack_alloc(8, 8)
    let fd = fs_temp_file("{base}", path, 512, len)
    println(fd > 0)
    println(load_u64(len) > 0)
    println(fs_close(fd))
}
"#
    .replace("{base}", &base);
    let stdout = run(&program);
    let expected = "\
mkdir_all: ok 0
mkdir_all again: ok 0
write_string: ok 14
write_file: ok 10000
héllo, Codira
big 10000 65
size 14 readonly false time_set true
entries 3
true
false
file not found
is a directory
not a directory
remove nonempty: error directory not empty
remove empty: ok 0
write into missing dir: error file not found
write bad utf8: ok 3
not valid UTF-8
true
true
0
";
    assert_eq!(stdout, expected);
    // What is on disk: the temporary file is still there, named as promised.
    let names: Vec<String> = std::fs::read_dir(work.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().any(|n| n.starts_with(".codira-")), "{names:?}");
    assert_eq!(
        std::fs::read(work.path().join("a/hello.txt")).unwrap(),
        "héllo, Codira".as_bytes()
    );
}
