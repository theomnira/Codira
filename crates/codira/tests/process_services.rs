//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end test of `std.process.process` (Unix): a Codira program run
//!   by the real `codira` binary starts child processes and checks what they
//!   did: an exit code, the output of a program captured through a pipe,
//!   standard input fed through a pipe and closed for end-of-file, an
//!   argument that holds shell syntax arriving unchanged, an environment
//!   variable and a working directory given to a child, a signal that ended
//!   one, a program that does not exist, and a child killed while it runs.

// The service under test is Unix-only; elsewhere the file would hold only
// unused helpers, which `-D warnings` rejects.
#![cfg(unix)]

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

#[test]
fn std_process_runs_and_controls_children() {
    let dir = tempfile::Builder::new()
        .prefix("codira_process_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    let program = r#"
import std.process.process.*
import std.result.result.{Result}
import std.error.error.{Error}

func status_line(label: str, r: Result[ExitStatus, ProcessError]) {
    match r {
        Result.Ok(s) -> {
            let code = s.code
            let sig = s.signal
            println(f"{label}: code {code} signal {sig}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

func text_of(bytes: [u8]) -> String {
    string_from_utf8(bytes)!
}

public func main() {
    // Exit codes and signals.
    let c1 = command("sh")
    c1.arg("-c")
    c1.arg("exit 7")
    status_line("exit", run(c1))
    let c2 = command("sh")
    c2.arg("-c")
    c2.arg("kill -TERM $$")
    status_line("signal", run(c2))
    status_line("missing", run(command("/no/such/program")))

    // Captured output; shell syntax in an argument is passed through.
    let c3 = command("echo")
    c3.arg("$(echo injected); `x` | &")
    match output(c3) {
        Result.Ok(out) -> {
            let text = text_of(out.stdout)
            let ok = out.status.success()
            println(f"echo {ok}: {text}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(why)
        },
    }

    // Environment and directory.
    let c4 = command("sh")
    c4.arg("-c")
    c4.arg("echo \"$CODIRA_CHILD|$PWD\"")
    c4.env("CODIRA_CHILD", "héllo")
    c4.current_dir("{cwd}")
    match output(c4) {
        Result.Ok(out) -> println(text_of(out.stdout)),
        Result.Err(_) -> println("c4 failed"),
    }

    // Standard input through a pipe, closed to end the child's input.
    let c5 = command("cat")
    c5.stdin(STDIO_PIPE())
    c5.stdout(STDIO_PIPE())
    match start(c5) {
        Result.Ok(child) -> {
            // Small enough to sit in the pipe: a child that echoes as it
            // reads, with a parent that writes before reading, would
            // deadlock on a large one (see the module header).
            let small = array_filled(66 as u8, 1000)
            write_stdin(child, small)
            close_stdin(child)
            match read_to_end(child.stdout) {
                Result.Ok(data) -> {
                    let n = data.len()
                    let first = data[0]
                    println(f"cat {n} {first}")
                },
                Result.Err(_) -> println("cat read failed"),
            }
            status_line("cat", wait(child))
        },
        Result.Err(_) -> println("cat spawn failed"),
    }

    // Kill a running child.
    let c6 = command("sleep")
    c6.arg("30")
    match start(c6) {
        Result.Ok(child) -> {
            match try_wait(child) {
                Result.Ok(nil) -> println("sleep running"),
                Result.Ok(_) -> println("sleep ended early"),
                Result.Err(_) -> println("try_wait failed"),
            }
            kill(child)
            status_line("killed", wait(child))
            status_line("waited twice", wait(child))
        },
        Result.Err(_) -> println("sleep spawn failed"),
    }
}
"#
    .replace("{cwd}", cwd_path.to_str().unwrap());
    std::fs::write(dir.path().join("src/mod.code"), program).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = format!(
        "exit: code 7 signal 0
signal: code -1 signal 15
missing: error program or directory not found
echo true: $(echo injected); `x` | &

héllo|{cwd}

cat 1000 66
cat: code 0 signal 0
sleep running
killed: code -1 signal 9
waited twice: error no such child
",
        cwd = cwd_path.display()
    );
    assert_eq!(stdout, expected);
}
