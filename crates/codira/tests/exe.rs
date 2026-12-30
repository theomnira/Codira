//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - Builds a standalone executable with `codira build --exe`, moves it out of
//!   the project, and runs it: its output and its exit code come from the
//!   Codira program inside it.

use std::{ffi::OsString, process::Command};

use codira::run_with_args;

#[test]
fn an_executable_runs_on_its_own() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("codira.toml"),
        "[package]\nname = \"standalone\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("src/mod.code"),
        "func triple(x: i64) -> i64 { x * 3 }\n\n\
         public func main() -> i32 {\n\
         \x20   println(\"standalone says \", triple(14))\n\
         \x20   7\n\
         }\n",
    )
    .unwrap();

    // The executable is written somewhere else and the project deleted, so
    // nothing but the file itself can be what runs.
    let elsewhere = tempfile::tempdir().unwrap();
    let exe = elsewhere
        .path()
        .join(format!("standalone{}", std::env::consts::EXE_SUFFIX));
    std::env::set_var("CODIRA_LAUNCHER", env!("CARGO_BIN_EXE_codira-launcher"));
    let args: Vec<OsString> = [
        "codira",
        "build",
        "--manifest-path",
        &project.path().join("codira.toml").display().to_string(),
        "--exe",
        "-o",
        &exe.display().to_string(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);
    drop(project);

    for run in 0..2 {
        // The second run finds the libraries already unpacked.
        let output = Command::new(&exe).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "standalone says 42",
            "run {run}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(7), "run {run}");
    }
}

/// Every standalone executable is the launcher plus a payload, so whatever the
/// launcher links, every program carries. The message is one LLVM prints, and
/// is in any binary that contains it.
#[test]
fn the_launcher_does_not_contain_the_code_generator() {
    let launcher = std::fs::read(env!("CARGO_BIN_EXE_codira-launcher")).unwrap();
    let marker = b"LLVM ERROR: ";
    assert!(
        !launcher.windows(marker.len()).any(|bytes| bytes == marker),
        "codira-launcher links LLVM: it, or codira_launcher, depends on the compiler"
    );
}

#[test]
fn the_bare_launcher_says_what_it_is() {
    let output = Command::new(env!("CARGO_BIN_EXE_codira-launcher"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("codira build --exe"));
}

/// The small executables: the same program built on the tiny static runtime
/// and on the full one must be indistinguishable from outside.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod small {
    use std::{
        ffi::OsString,
        path::{Path, PathBuf},
        process::{Command, Output, Stdio},
    };

    use codira::run_with_args;

    /// Builds `source`, with `extra` arguments, as `dir/name`.
    fn build(dir: &Path, name: &str, source: &str, extra: &[&str]) -> PathBuf {
        std::env::set_var("CODIRA_LAUNCHER", env!("CARGO_BIN_EXE_codira-launcher"));
        let project = dir.join(format!("{name}-src"));
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("codira.toml"),
            "[package]\nname = \"small\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(project.join("src/mod.code"), source).unwrap();
        let exe = dir.join(name);
        let mut args: Vec<OsString> = ["codira", "build", "--exe", "--manifest-path"]
            .into_iter()
            .map(OsString::from)
            .collect();
        args.push(project.join("codira.toml").into());
        args.push("-o".into());
        args.push(exe.clone().into());
        args.extend(extra.iter().map(OsString::from));
        assert_eq!(
            run_with_args(args).unwrap(),
            codira::ExitStatus::Success,
            "{name}"
        );
        exe
    }

    fn size(exe: &Path) -> u64 {
        std::fs::metadata(exe).unwrap().len()
    }

    /// A small executable of `source`, after checking that it does what the
    /// full one does.
    fn same_as_full(name: &str, source: &str) -> (PathBuf, Output, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let small = build(dir.path(), name, source, &[]);
        assert!(
            size(&small) < 64 * 1024,
            "{name} carries the full runtime ({} bytes)",
            size(&small)
        );
        let full = build(
            dir.path(),
            &format!("{name}-full"),
            source,
            &["--full-runtime"],
        );
        let expected = Command::new(&full).output().unwrap();
        let got = Command::new(&small).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        assert_eq!(text(&got.stdout), text(&expected.stdout), "{name}: stdout");
        // The full runtime may explain more (it warns about a missing heap
        // limit, say); the program's own report is the last line.
        let last = |bytes: &[u8]| text(bytes).lines().last().map(str::to_owned);
        if !got.stderr.is_empty() {
            assert_eq!(last(&got.stderr), last(&expected.stderr), "{name}: stderr");
        }
        assert_eq!(
            got.status.code(),
            expected.status.code(),
            "{name}: exit status"
        );
        (small, got, dir)
    }

    #[test]
    fn hello_world_is_a_few_kilobytes_and_needs_nothing() {
        let (exe, output, _dir) = same_as_full(
            "hello",
            "public func main() {\n    println(\"Hello, world!\")\n}\n",
        );
        assert_eq!(output.stdout, b"Hello, world!\n");
        assert!(size(&exe) <= 4096, "{} bytes", size(&exe));
        // No interpreter: an empty environment and root directory are enough.
        let bytes = std::fs::read(&exe).unwrap();
        assert!(!bytes.windows(8).any(|w| w == b"ld-linux"));
    }

    #[test]
    fn values_print_the_same() {
        let mut lines = String::new();
        for value in [
            "0.1",
            "1.0",
            "1e300",
            "5e-324",
            "1.7976931348623157e308",
            "123456789.125",
            "1e16",
            "1e15",
            "0.00001",
            "0.0001",
        ] {
            lines += &format!("    println({value}, \" \", -{value})\n");
        }
        for value in ["0.1f32", "16777216.0f32", "3.4028235e38f32", "1e-45f32"] {
            lines += &format!("    println({value})\n");
        }
        for value in [
            "0i128",
            "9999999999999999999i128",
            "10000000000000000000i128",
            "10000000000000000001i128",
            "-170141183460469231731687303715884105727i128",
            "340282366920938463463374607431768211455u128",
            "100000000000000000000000000000000000000u128",
            "18446744073709551615u64",
            "-9223372036854775807i64",
            "0",
        ] {
            lines += &format!("    println({value})\n");
        }
        same_as_full(
            "values",
            &format!(
                "func zero() -> f64 {{ 0.0 }}\n\
                 public func main() {{\n{lines}\
                 \x20   println(1.0 / zero(), \" \", -1.0 / zero(), \" \", zero() / zero())\n\
                 \x20   println(true, false)\n\
                 \x20   print(\"no newline at the end\")\n}}\n"
            ),
        );
    }

    #[test]
    fn text_compares_the_same() {
        let mut lines = String::new();
        for (a, b) in [
            ("", ""),
            ("a", ""),
            ("abc", "abd"),
            ("abc", "abc"),
            ("Zürich", "Zurich"),
        ] {
            lines +=
                &format!("    println(same(\"{a}\", \"{b}\"), \" \", before(\"{a}\", \"{b}\"))\n");
        }
        same_as_full(
            "text",
            &format!(
                "func same(a: str, b: str) -> bool {{ a == b }}\n\
                 func before(a: str, b: str) -> bool {{ a < b }}\n\
                 public func main() {{\n{lines}}}\n"
            ),
        );
    }

    #[test]
    fn exit_statuses_are_the_same() {
        for (name, result, value, status) in [
            ("none", "", "", 0),
            ("three", " -> i32", "3", 3),
            ("negative", " -> i32", "-1", 255),
            ("high_byte", " -> i64", "256", 0),
            ("too_big", " -> i64", "4294967296", 1),
            ("unsigned", " -> u32", "4294967295u32", 1),
            ("unsigned_wide", " -> u64", "18446744073709551615u64", 1),
            ("byte", " -> u8", "200u8", 200),
            ("success", " -> bool", "true", 0),
            ("failure", " -> bool", "false", 1),
        ] {
            let source = format!("public func main(){result} {{\n    {value}\n}}\n");
            let (_, output, _dir) = same_as_full(name, &source);
            assert_eq!(output.status.code(), Some(status), "{name}");
        }
    }

    #[test]
    fn panics_are_the_same() {
        let (_, output, _dir) = same_as_full(
            "divide",
            "func divide(a: i64, b: i64) -> i64 { a / b }\n\
             func zero() -> i64 { 0 }\n\
             public func main() {\n\
             \x20   print(\"before\")\n\
             \x20   println(divide(1, zero()))\n}\n",
        );
        assert_eq!(output.stdout, b"before");
        assert_eq!(output.status.code(), Some(101));
        assert!(!output.stderr.is_empty());

        same_as_full(
            "error",
            "import std.result.result.{Result}\n\
             func check(x: i64) -> Result[i32, str] {\n\
             \x20   if x > 3 { Result.Err(\"too much\") } else { Result.Ok(4) }\n}\n\
             public func main() -> Result[i32, str] {\n\
             \x20   println(check(1)?)\n\
             \x20   check(5)\n}\n",
        );
    }

    /// `app | head -1` must not kill the program: the write fails, and it goes
    /// on to its own exit status.
    #[test]
    fn a_closed_pipe_does_not_kill_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = build(
            dir.path(),
            "pipe",
            "public func main() -> i32 {\n\
             \x20   var i = 0\n\
             \x20   while i < 20000 {\n\
             \x20       println(\"line \", i)\n\
             \x20       i += 1\n\
             \x20   }\n\
             \x20   9\n}\n",
            &[],
        );
        assert!(size(&exe) < 64 * 1024);
        let mut child = Command::new(&exe).stdout(Stdio::piped()).spawn().unwrap();
        drop(child.stdout.take());
        assert_eq!(child.wait().unwrap().code(), Some(9));

        let output = Command::new(&exe).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 20000);
        assert!(text.ends_with("line 19999\n"));
    }

    /// Checks of the package's libraries do not cover code compiled again.
    #[test]
    fn a_program_that_needs_the_runtime_carries_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = build(
            dir.path(),
            "array",
            "public func main() -> i32 {\n\
             \x20   var xs: [i32] = [1, 2]\n\
             \x20   xs.push(3)\n\
             \x20   println(\"sum \", xs[0] + xs[1] + xs[2])\n\
             \x20   0\n}\n",
            &[],
        );
        assert!(size(&exe) > 1024 * 1024);
        let output = Command::new(&exe).output().unwrap();
        assert_eq!(output.stdout, b"sum 6\n");
    }
}
