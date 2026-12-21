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

/// `dir`, resolved, as a Codira string literal's contents: without the
/// `\\?\` prefix `canonicalize` gives a path on Windows (such a path takes no
/// `/` separators, which the programs write), and with each `\` escaped.
fn literal_path(dir: &std::path::Path) -> String {
    let dir = dir.canonicalize().unwrap();
    let dir = dir.to_str().unwrap();
    dir.strip_prefix(r"\\?\")
        .unwrap_or(dir)
        .replace('\\', "\\\\")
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

#[test]
fn a_pathlib_path_names_reads_writes_lists_and_removes_files() {
    let scratch = tempfile::tempdir().unwrap();
    let root = literal_path(scratch.path());
    let source = format!(
        r#"
import std.pathlib.path.{{path_new, path_to_string, path_join, path_join_path, path_name, path_stem, path_suffix, path_suffixes, path_parent, path_exists, path_is_dir, path_is_file, path_absolute, path_cwd, path_home, path_stat, path_read_text, path_read_bytes, path_write_text, path_write_bytes, path_mkdir, path_rmdir, path_unlink, path_rename, path_iterdir, path_with_suffix, path_with_name}}

// A path from the root: `/...` on Unix, `C:\\...`, `C:/...` or `\\...` on
// Windows.
func absolute(p: String) -> bool {{
    p.starts_with("/") || p.starts_with("\\") || p.contains(":\\") || p.contains(":/")
}}

public func main() {{
    // Names, without touching the file system.
    let p = path_new("/data/archive.tar.gz")
    println(path_name(p))
    println(path_stem(p))
    println(path_suffix(p))
    let sfx = path_suffixes(p)
    let n = sfx.len()
    let last = sfx[1]
    println(f"{{n}} {{last}}")
    println(path_to_string(path_parent(p)))
    println(path_to_string(path_parent(path_new("file"))))
    println(path_to_string(path_with_suffix(p, ".zip")))
    println(path_to_string(path_with_name(p, "other.txt")))
    println(path_to_string(path_join(path_new("a"), "b")))
    println(path_to_string(path_join_path(path_new("a/"), path_new("c"))))
    println(path_to_string(path_join(path_new("a"), "/abs")))
    let rel = path_absolute(path_new("some/where"))
    let rel_abs = absolute(path_to_string(rel))
    let cwd_abs = absolute(path_to_string(path_cwd()))
    let home_abs = absolute(path_to_string(path_home()))
    println(f"{{rel_abs}} {{cwd_abs}} {{home_abs}}")

    // The file system.
    let root = path_new("{root}")
    let dir = path_join(root, "a/b/c")
    let made = path_mkdir(dir, true, false)
    let again = path_mkdir(dir, false, true)
    let strict = path_mkdir(dir, false, false)
    println(f"{{made}} {{again}} {{strict}}")
    let file = path_join(dir, "note.txt")
    let wrote = path_write_text(file, "héllo\nworld")
    let text = path_read_text(file)
    let first = text!
    println(f"{{wrote}} {{first}}")
    let bin = path_join(dir, "data.bin")
    let wrote_bin = path_write_bytes(bin, [0, 1, 2, 255])
    let bytes = path_read_bytes(bin)
    let got = bytes!
    let m = got.len()
    let b3 = got[3] as i64
    println(f"{{wrote_bin}} {{m}} {{b3}}")
    let info = path_stat(file)
    let st = info!
    println(f"{{st.size}} {{st.is_file}} {{st.is_dir}} {{st.is_symlink}}")
    let here = path_exists(file)
    let isd = path_is_dir(dir)
    let isf = path_is_file(dir)
    println(f"{{here}} {{isd}} {{isf}}")
    let entries = path_iterdir(dir)
    let count = entries.len()
    println(f"{{count}}")
    let renamed = path_rename(file, path_to_string(path_join(dir, "moved.txt")))
    let moved = renamed!
    let old_gone = path_exists(file)
    let new_here = path_exists(moved)
    println(f"{{old_gone}} {{new_here}}")
    let unlinked = path_unlink(moved)
    let bin_gone = path_unlink(bin)
    let rmd = path_rmdir(dir)
    let gone = path_exists(dir)
    println(f"{{unlinked}} {{bin_gone}} {{rmd}} {{gone}}")
    let missing = path_read_text(path_join(root, "nope.txt"))
    let none = missing == nil
    let no_stat = path_stat(path_join(root, "nope.txt")) == nil
    println(f"{{none}} {{no_stat}}")
}}
"#,
        root = root
    );
    let out = ok(&source);
    assert_eq!(
        out,
        "archive.tar.gz\narchive.tar\n.gz\n2 .gz\n/data\n.\n/data/archive.tar.zip\n/data/other.txt\na/b\na/c\n/abs\ntrue true true\ntrue true false\ntrue héllo\nworld\ntrue 4 255\n12 true false false\ntrue true false\n2\nfalse true\ntrue true true false\ntrue true\n"
    );
}

#[test]
fn os_lists_creates_renames_and_removes_and_reports_what_failed() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    std::fs::write(dir.join("seed.txt"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("seed.txt"), dir.join("link")).unwrap();
    let root = literal_path(scratch.path());
    let source = format!(
        r#"
import std.os.os.{{listdir, mkdir, mkdir_exist_ok, makedirs, rmdir, remove, rename, getcwd, chdir}}

public func main() {{
    let root = "{root}"
    let made = mkdir(root + "/one").is_ok()
    let twice = mkdir(root + "/one")
    let twice_err = twice.is_err()
    let code = twice.err()!.code
    let ok_exist = mkdir_exist_ok(root + "/one").is_ok()
    println(f"{{made}} {{twice_err}} {{code}} {{ok_exist}}")
    let deep = makedirs(root + "/a/b/c", false).is_ok()
    let deep_again = makedirs(root + "/a/b/c", true).is_ok()
    let deep_strict = makedirs(root + "/a/b/c", false).is_err()
    println(f"{{deep}} {{deep_again}} {{deep_strict}}")
    let entries = listdir(root).unwrap_or([])
    var dirs = 0
    var files = 0
    var links = 0
    for entry in entries {{
        if entry.is_dir {{ dirs += 1 }}
        if entry.is_file {{ files += 1 }}
        if entry.is_symlink {{ links += 1 }}
    }}
    println(f"{{dirs}} {{files}} {{links}}")
    let moved = rename(root + "/seed.txt", root + "/moved.txt").is_ok()
    let gone = remove(root + "/moved.txt").is_ok()
    let remove_again = remove(root + "/moved.txt").is_err()
    println(f"{{moved}} {{gone}} {{remove_again}}")
    let removed_dir = rmdir(root + "/one").is_ok()
    let missing_dir = rmdir(root + "/one").is_err()
    let not_empty = rmdir(root + "/a").is_err()
    println(f"{{removed_dir}} {{missing_dir}} {{not_empty}}")
    let bad_list = listdir(root + "/nope").is_err()
    println(f"{{bad_list}}")
    let entered = chdir(root + "/a").is_ok()
    let here = getcwd()
    let ends = here.ends_with("/a") || here.ends_with("\\a")
    println(f"{{entered}} {{ends}}")
}}
"#,
        root = root
    );
    let out = ok(&source);
    // The seed file and the link, `one` (made), `a` (made): 2 directories,
    // 1 file, 1 link on Unix.
    let counts = if cfg!(unix) { "2 1 1" } else { "2 1 0" };
    assert_eq!(
        out,
        format!(
            "true true -4 true\ntrue true true\n{counts}\ntrue true true\ntrue true true\ntrue\ntrue true\n"
        )
    );
}
