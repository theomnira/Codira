//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of the path modules of `std` (`std.os.path`,
//!   `std.pathlib.path`): programs built and run by the real `codira` binary
//!   split, join and normalise paths and ask the file system about a directory,
//!   a file and a link the test created.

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
fn os_path_splits_joins_normalises_and_asks_the_file_system() {
    let scratch = tempfile::tempdir().unwrap();
    // On Windows, `canonicalize` puts a `\\?\` prefix on the path, and such
    // a path takes no `/` separators, which `join` writes; it is dropped.
    let root = scratch.path().canonicalize().unwrap();
    let root = match root.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) => std::path::PathBuf::from(rest),
        None => root,
    };
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/data.txt"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("sub/data.txt"), root.join("link")).unwrap();
    let source = format!(
        r#"
import std.os.path.{{join, join3, split, splitext, basename, dirname, normpath, abspath, isdir, isfile, islink, exists}}

public func main() {{
    let root = "{root}"
    println(join("a", "b"))
    println(join("a/", "b"))
    println(join("a", "/b"))
    println(join3("a", "b", "c"))
    let parts = split("/usr/lib/libc.so")
    println(parts.dir)
    println(parts.base)
    let rootsplit = split("/file")
    println(rootsplit.dir)
    let bare = split("file")
    let bare_dir_empty = bare.dir == ""
    println(f"{{bare_dir_empty}}")
    let ext = splitext("dir/archive.tar.gz")
    println(ext.stem)
    println(ext.ext)
    let hidden = splitext(".bashrc")
    println(hidden.stem)
    let hidden_ext_empty = hidden.ext == ""
    println(f"{{hidden_ext_empty}}")
    println(basename("/a/b/c.txt"))
    println(dirname("/a/b/c.txt"))
    println(normpath("/a//b/./c/../d"))
    println(normpath("../x/./y/.."))
    println(normpath(""))
    let abs = abspath("/q/../r")
    println(abs)
    let rel = abspath("some/where")
    let rel_is_absolute = rel.starts_with("/")
    println(f"{{rel_is_absolute}}")
    let dir_ok = isdir(join(root, "sub"))
    let file_ok = isfile(join3(root, "sub", "data.txt"))
    let dir_is_file = isfile(join(root, "sub"))
    let missing = exists(join(root, "nope"))
    let there = exists(join(root, "sub"))
    println(f"{{dir_ok}} {{file_ok}} {{dir_is_file}} {{missing}} {{there}}")
    let link = islink(join(root, "link"))
    let plain = islink(join(root, "sub"))
    println(f"{{link}} {{plain}}")
}}
"#,
        root = root.display().to_string().replace('\\', "\\\\")
    );
    let out = ok(&source);
    let expected_link = if cfg!(unix) {
        "true false"
    } else {
        "false false"
    };
    // A relative path made absolute is under the current directory, which
    // on Windows starts with a drive rather than `/`.
    let rel_is_absolute = !cfg!(windows);
    assert_eq!(
        out,
        format!(
            "a/b\na/b\n/b\na/b/c\n/usr/lib\nlibc.so\n/\ntrue\ndir/archive.tar\n.gz\n.bashrc\ntrue\nc.txt\n/a/b\n/a/b/d\n../x\n.\n/r\n{rel_is_absolute}\ntrue true false false true\n{expected_link}\n"
        )
    );
}
