//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of module-level `let`: constants of integer, float,
//!   `bool` and `str` types read by name, computed from other constants (of the
//!   same module and imported), folded at compile time with the run-time
//!   arithmetic rules, read by `@noalloc @nopanic` code, and the errors for an
//!   initializer that is not a constant and for a module-level `var`.

use std::{path::Path, process::Command};

fn package_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_consts")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    for (name, source) in files {
        std::fs::write(dir.path().join("src").join(name), source).unwrap();
    }
    dir
}

fn codira_run(dir: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .args(extra)
        .output()
        .expect("failed to spawn codira")
}

fn run_ok(files: &[(&str, &str)], extra: &[&str]) -> (String, String) {
    let dir = package_with(files);
    let output = codira_run(dir.path(), extra);
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    (stdout, stderr)
}

fn run_err(files: &[(&str, &str)]) -> String {
    let dir = package_with(files);
    let output = codira_run(dir.path(), &[]);
    assert!(
        !output.status.success(),
        "codira run succeeded, but should have been rejected:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

const LIMITS: &str = r#"
public let KB: usize = 1024
public let MB: usize = KB * KB
public let NAME: str = "limits"
"#;

const MAIN: &str = r#"
import limits.{KB, MB, NAME}

let SIZE_F32: usize = 4
let BYTES: usize = SIZE_F32 * 3 + KB
let WRAPPED: u8 = 250u8 + 10u8
let SHIFTED: i32 = 1i32 << 33i32
let NEG: i64 = -(7 / 2)
let REM: i64 = -7 % 2
let HALF: f64 = 1.0 / 2.0
let SAT: u8 = 300.5 as u8
let BIG: bool = MB > 1000000 && !(HALF < 0.0)
let PICK: i64 = if BIG { 1 } else { 2 }
let GREETING: str = "hello"

@noalloc @nopanic
func scaled(n: usize) -> usize { n * SIZE_F32 + KB }

public func main() {
    println(BYTES)
    println(MB)
    println(WRAPPED)
    println(SHIFTED)
    println(NEG)
    println(REM)
    println(HALF)
    println(SAT)
    println(BIG)
    println(PICK)
    println(GREETING)
    println(NAME)
    println(scaled(2))
}
"#;

/// Constants of every scalar type and `str`, from literals, other
/// constants (one imported), and every operator family, with the run-time
/// semantics: wrapping `+`, masked shifts, truncating `/` and `%`,
/// saturating float-to-integer `as`, short-circuit `&&`. A `@noalloc
/// @nopanic` function reads them.
#[test]
fn module_constants_fold_with_the_run_time_rules() {
    let (stdout, _) = run_ok(&[("limits.code", LIMITS), ("mod.code", MAIN)], &[]);
    assert_eq!(
        stdout,
        "1036\n1048576\n4\n2\n-3\n-1\n0.5\n255\ntrue\n1\nhello\nlimits\n1032\n"
    );
}

/// An initializer that calls a function, or builds a value that needs
/// storage, is not a constant; a division by zero is reported at compile
/// time; a module-level `var` is refused, saying why.
#[test]
fn what_is_not_a_constant_is_rejected() {
    // A call is no longer an error: the `let` is initialised lazily, at its
    // first read (see `lazy_globals.rs`).
    let (stdout, _) = run_ok(
        &[(
            "mod.code",
            "func f() -> i64 { 3 }\nlet X: i64 = f()\npublic func main() { println(X) }\n",
        )],
        &[],
    );
    assert_eq!(stdout, "3\n");
    let zero = run_err(&[(
        "mod.code",
        "let Z: i64 = 0\nlet X: i64 = 1 / Z\npublic func main() { println(X) }\n",
    )]);
    assert!(
        zero.contains("`X` is not a constant: it divides by zero"),
        "{zero}"
    );
    let array = run_err(&[(
        "mod.code",
        "let XS: [i64] = [1, 2]\npublic func main() { println(XS[0]) }\n",
    )]);
    assert!(
        array.contains("`XS` is lazily initialised") && array.contains("a shareable type"),
        "{array}"
    );
    let var = run_err(&[(
        "mod.code",
        "var COUNT: i64 = 0\npublic func main() { println(1) }\n",
    )]);
    assert!(
        var.contains("module-level `var` is not supported: `spawn`ed tasks run in parallel"),
        "{var}"
    );
}

/// Cranelift refuses a constant by name, and the program runs on LLVM.
#[test]
fn jit_falls_back_to_llvm_for_constants() {
    let (stdout, stderr) = run_ok(
        &[(
            "mod.code",
            "let N: i64 = 6 * 7\npublic func main() { println(N) }\n",
        )],
        &["--jit"],
    );
    assert_eq!(stdout, "42\n");
    assert!(stderr.contains("running on the LLVM backend"), "{stderr}");
}
