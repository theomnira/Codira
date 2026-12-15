//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of values crossing between tasks: `String`s on a channel,
//!   records of nested arrays and frozen objects as `group` task arguments (the
//!   arrays copied, so the sender's are unchanged), enums with array payloads
//!   on a channel, a session carrying `String`s and arrays, and the diagnostics
//!   for a class with a `var` field and for a task that would wait for itself.
//!   Programs are built and run by the real `codira` binary.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// The standard library of this source tree, named explicitly so that the
/// tests never pick up another checkout's.
fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

/// Writes a package whose `src/` holds `files` (`(name, source)` pairs).
fn package_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_task_values")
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

/// `codira run` of a one-file program: its exit code, stdout and stderr.
fn run(source: &str) -> (Option<i32>, String, String) {
    let dir = package_with(&[("mod.code", source)]);
    let output: Output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.path().join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

const VALUES: &str = r#"
enum Shape { Circle(f64), Poly([f64]) }
struct Batch { name: String, items: [[i64]] }
class Tag { let name: String, let weight: i64 }

func produce(dest: Channel[String], n: i64) {
    var i = 0
    while i < n {
        var s = f"msg-{i}"
        s += "!"
        dest <- s
        i += 1
    }
}

func sum_batch(b: Batch, t: Tag) -> i64 {
    var total = t.weight
    for xs in b.items { for x in xs { total += x } }
    b.items[0][0] = 1000
    total + b.name.len() as i64
}

func area(s: Shape) -> f64 {
    match s {
        Shape.Circle(r) -> r * r,
        Shape.Poly(xs) -> { var t = 0.0; for x in xs { t += x }; t },
    }
}

public func main() {
    var total = 0
    scope {
        let ch = channel(4)
        spawn produce(ch, 100)
        var i = 0
        while i < 100 { let m = <-ch; total += m.len() as i64; i += 1 }
    }
    println(total)
    let b = Batch { name: "batch".to_string(), items: [[1, 2], [3]] }
    let t = Tag { name: "t".to_string(), weight: 10 }
    let r = group { spawn sum_batch(b, t); spawn sum_batch(b, t); }
    println(r[0], " ", r[1], " ", b.items[0][0])
    scope {
        let shapes = channel(2)
        shapes <- Shape.Poly([1.0, 2.5])
        shapes <- Shape.Circle(2.0)
        let a = <-shapes
        let c = <-shapes
        println(area(a), " ", area(c))
    }
}
"#;

const SESSION: &str = r#"
session Lookup {
    send String; recv [String]
    choose { send i64; recv String } or { send bool }
}

func server(ep: dual Lookup) {
    let key = <-ep
    let hits = [key + "-1", key + "-2"]
    ep <- hits
    hits[0] = "changed"
    offer ep {
        let n = <-ep
        ep <- f"{key}:{n}"
    } or {
        let b = <-ep
    }
}

public func main() {
    scope {
        let (me, them) = Lookup.open()
        spawn server(them)
        me <- "abc".to_string()
        let hits = <-me
        me.choose(0)
        me <- 42
        let reply = <-me
        println(hits[0], " ", hits[1], " ", reply)
    }
}
"#;

#[test]
fn strings_arrays_enums_and_frozen_objects_cross_between_tasks() {
    let (code, stdout, stderr) = run(VALUES);
    assert_eq!(code, Some(0), "{stderr}");
    // 690: the lengths of `msg-0!` .. `msg-99!`; 21 from each task, and the
    // sender's array unchanged by the task that wrote to its copy.
    assert_eq!(stdout, "690\n21 21 1\n3.5 4.0\n");
}

#[test]
fn a_session_carries_strings_and_arrays() {
    let (code, stdout, stderr) = run(SESSION);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "abc-1 abc-2 abc:42\n");
}

#[test]
fn a_mutable_object_still_used_after_spawn_cannot_cross() {
    let (code, _, stderr) = run(
        // Used again after the `spawn`, so not moved.
        "class Counter { var n: i64 }\nfunc bump(c: Counter) { c.n += 1 }\npublic func main() { let c = Counter { n: 0 }; scope { spawn bump(c) }; println(c.n) }\n",
    );
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("is a class with the field `n`, which is not declared `let`")
            && stderr.contains("an object of it can still be moved to the task"),
        "{stderr}"
    );
}

#[test]
fn a_task_that_could_wait_for_itself_is_rejected() {
    let (code, _, stderr) = run(
        "session Ping { send i64; recv i64 }\nfunc pong(ep: dual Ping) { let x = <-ep; ep <- x }\npublic func main() { scope { let (a, b) = Ping.open(); a <- 1; spawn pong(b); let y = <-a; } }\n",
    );
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("the task could wait for itself"),
        "{stderr}"
    );
}

#[test]
fn a_fresh_array_is_not_copied_but_the_arrays_in_it_are() {
    // `[inner]` and `xs[0..2]` are made by the crossing expression, so only
    // the arrays inside them are copied: the task's writes reach neither
    // `inner` nor `xs`.
    let (code, stdout, stderr) = run(r#"
func scribble(xss: [[i64]]) -> i64 {
    xss[0][0] = 99
    xss[0][0]
}

public func main() {
    let inner = [1, 2]
    let xs = [[5], [6], [7]]
    let r = group { spawn scribble([inner]); spawn scribble(xs[0..2]); }
    println(r[0], " ", r[1], " ", inner[0], " ", xs[0][0])
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "99 99 1 5\n");
}

#[test]
fn select_receives_and_sends_strings() {
    let (code, stdout, stderr) = run(r#"
func words(dest: Channel[String], prefix: str, n: i64) {
    var i = 0
    while i < n {
        dest <- f"{prefix}{i}"
        i += 1
    }
}

func sink(source: Channel[String], n: i64, report: Channel[i64]) {
    var total = 0
    var i = 0
    while i < n { let s = <-source; total += s.len() as i64; i += 1 }
    report <- total
}

public func main() {
    scope {
        let a = channel(2)
        let b = channel(2)
        let out = channel(2)
        let report = channel(1)
        spawn words(a, "a", 50)
        spawn words(b, "bb", 50)
        spawn sink(out, 10, report)
        var total = 0
        var sent = 0
        var got = 0
        while got < 100 || sent < 10 {
            if sent < 10 && got >= 100 {
                let t = "xyz".to_string()
                select { out <- t -> sent += 1 }
            } else if got < 100 {
                select {
                    s = <-a -> { total += s.len() as i64; got += 1 },
                    s = <-b -> { total += s.len() as i64; got += 1 },
                }
            }
        }
        println(total, " ", <-report)
    }
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    // a0..a49: 50 + 90 = 140 bytes; bb0..bb49: 100 + 90 = 190; ten `xyz`.
    assert_eq!(stdout, "330 30\n");
}

#[test]
fn generic_task_functions_bounded_by_send() {
    let (code, stdout, stderr) = run(r#"
import std.task.send.{Send, Share}

class Tag { let name: String, let n: i64 }

func total[T: Send](xs: [T], weight: i64) -> i64 {
    xs.len() as i64 * weight
}

func relay[T: Send](source: Channel[T], dest: Channel[T], n: i64) {
    var i = 0
    while i < n { let v = <-source; dest <- v; i += 1 }
}

func pass[T: Send](n: i64, items: [T]) -> i64 {
    scope {
        let a = channel(2)
        let b = channel(2)
        spawn relay(a, b, n)
        var got = 0
        var i = 0
        while i < n { a <- items[i]; let v = <-b; got += 1; i += 1 }
        got
    }
}

func keep[T: Share](x: T) -> T { x }

public func main() {
    let xs = [[1, 2], [3]]
    let r = group { spawn total(xs, 10); spawn total(["a".to_string()], 5); }
    println(r[0], " ", r[1])
    println(pass(3, ["x".to_string(), "y".to_string(), "z".to_string()]))
    println(pass(2, [[1], [2, 3]]))
    let t = Tag { name: "t".to_string(), n: 4 }
    let tags = group { spawn total([t, t, t], 1); }
    println(tags[0], " ", keep(t).n)
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "20 5\n3\n2\n3 4\n");
}

#[test]
fn a_fresh_object_with_var_fields_is_moved_to_a_task() {
    let (code, stdout, stderr) = run(r#"
class Counter { var n: i64, var label: String }

func bump(c: Counter, times: i64) -> i64 {
    var i = 0
    while i < times { c.n += 1; i += 1 }
    c.label += "!"
    c.n + c.label.len() as i64
}

func sum(xs: [i64]) -> i64 { var t = 0; for x in xs { t += x }; t }

public func main() {
    let c = Counter { n: 1, label: "c".to_string() }
    c.n = 5
    let xs = [1, 2, 3]
    xs.push(4)
    let r = group { spawn bump(c, 10); spawn sum(xs); }
    println(r[0], " ", r[1])
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "17 10\n");
}

#[test]
fn objects_with_var_fields_are_moved_along_a_channel() {
    let (code, stdout, stderr) = run(r#"
class Job { var id: i64, var done: i64, var note: String }

func worker(inbox: Channel[Job], outbox: Channel[i64], n: i64) {
    var i = 0
    while i < n {
        let j = <-inbox
        j.done = j.id * 2
        j.note += "!"
        outbox <- j.done + j.note.len() as i64
        i += 1
    }
}

public func main() {
    scope {
        let inbox = channel(4)
        let outbox = channel(4)
        spawn worker(inbox, outbox, 3)
        var k = 0
        while k < 3 {
            let j = Job { id: k, done: 0, note: "job".to_string() }
            j.done = -1
            inbox <- j
            k += 1
        }
        var total = 0
        k = 0
        while k < 3 { total += <-outbox; k += 1 }
        println(total)
    }
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    // (0 + 2 + 4) + 3 * len("job!")
    assert_eq!(stdout, "18\n");
}

#[test]
fn a_pipeline_passes_received_objects_on() {
    let (code, stdout, stderr) = run(r#"
class Job { var id: i64, var trail: String }

func source(dest: Channel[Job], n: i64) {
    var i = 0
    while i < n {
        let j = Job { id: i, trail: "s".to_string() }
        dest <- j
        i += 1
    }
}

// Receives a job, writes it and moves it on: it owns what it received.
func stage(from: Channel[Job], to: Channel[Job], mark: str, n: i64) {
    var i = 0
    while i < n {
        let j = <-from
        j.trail += mark
        j.id *= 2
        to <- j
        i += 1
    }
}

func grow(from: Channel[[i64]], to: Channel[[i64]], n: i64) {
    var i = 0
    while i < n {
        let xs = <-from
        xs.push(xs.len() as i64)
        to <- xs
        i += 1
    }
}

public func main() {
    scope {
        let a = channel(2)
        let b = channel(2)
        let c = channel(2)
        spawn source(a, 4)
        spawn stage(a, b, "1", 4)
        spawn stage(b, c, "2", 4)
        var ids = 0
        var trails = 0
        var k = 0
        while k < 4 { let j = <-c; ids += j.id; trails += j.trail.len() as i64; k += 1 }
        println(ids, " ", trails)
    }
    scope {
        let x = channel(1)
        let y = channel(1)
        spawn grow(x, y, 1)
        x <- [7, 8]
        let out = <-y
        println(out.len(), " ", out[2])
    }
}
"#);
    assert_eq!(code, Some(0), "{stderr}");
    // ids: 4 * (0 + 1 + 2 + 3); trails: 4 * len("s12").
    assert_eq!(stdout, "24 12\n3 2\n");
}

/// A copy of the standard library whose pointer modules are replaced by the
/// smallest versions that compile (the real ones do not yet; see
/// `std/STATUS.md`), declared with the same crossing attributes.
fn std_with_pointer_stand_ins() -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("codira_std_pointers")
        .tempdir()
        .unwrap();
    copy(&std_dir(), dir.path());
    let memory = dir.path().join("memory");
    std::fs::write(
        memory.join("pointer.code"),
        "@task_local_pointer\npublic struct Pointer[T] { addr: usize }\n\
         public func pointer_at(addr: usize) -> Pointer[i64] { Pointer { addr: addr } }\n\
         public func pointer_addr(p: Pointer[i64]) -> usize { p.addr }\n",
    )
    .unwrap();
    std::fs::write(
        memory.join("unsafe_pointer.code"),
        "@task_local_pointer\npublic struct UnsafePointer[T] { addr: usize }\n\
         public func unsafe_at(addr: usize) -> UnsafePointer[i64] { UnsafePointer { addr: addr } }\n\
         public func unsafe_addr(p: UnsafePointer[i64]) -> usize { p.addr }\n",
    )
    .unwrap();
    std::fs::write(
        memory.join("arc_pointer.code"),
        "@shared_pointee\npublic struct ArcPointer[T] { block: usize }\n\
         public func arc_of_int(block: usize) -> ArcPointer[i64] { ArcPointer { block: block } }\n\
         public func arc_of_array(block: usize) -> ArcPointer[[i64]] { ArcPointer { block: block } }\n\
         public func arc_block(p: ArcPointer[i64]) -> usize { p.block }\n\
         public func array_arc_block(p: ArcPointer[[i64]]) -> usize { p.block }\n",
    )
    .unwrap();
    dir
}

/// `run` against `std`.
fn run_with_std(source: &str, std: &Path) -> (Option<i32>, String, String) {
    let dir = package_with(&[("mod.code", source)]);
    let output: Output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.path().join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .env("CODIRA_STD_PATH", std)
        .output()
        .expect("failed to spawn codira");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

/// The standard library's pointers carry the attributes the crossing rules
/// read (`codira_hir::send`).
#[test]
fn the_standard_librarys_pointers_declare_how_they_cross() {
    let memory = std_dir().join("memory");
    for (file, attribute) in [
        (
            "pointer.code",
            "@task_local_pointer\npublic struct Pointer[T]",
        ),
        (
            "unsafe_pointer.code",
            "@task_local_pointer\npublic struct UnsafePointer[T]",
        ),
        (
            "arc_pointer.code",
            "@shared_pointee\npublic struct ArcPointer[T]",
        ),
    ] {
        let source = std::fs::read_to_string(memory.join(file)).unwrap();
        assert!(source.contains(attribute), "{file} lacks `{attribute}`");
    }
}

#[test]
fn pointers_that_write_never_cross_between_tasks() {
    let std = std_with_pointer_stand_ins();
    // Passed to a task: both tasks could write what it points to.
    let (code, _, stderr) = run_with_std(
        r#"
import std.memory.unsafe_pointer.{UnsafePointer, unsafe_at, unsafe_addr}

func keep(p: UnsafePointer[i64]) -> i64 { unsafe_addr(p) as i64 }

public func main() {
    let p = unsafe_at(64)
    let r = group { spawn keep(p); }
    println(r[0])
}
"#,
        std.path(),
    );
    assert_ne!(code, Some(0));
    assert!(stderr.contains("writes through its address"), "{stderr}");

    // As the element of a channel: the same.
    let (code, _, stderr) = run_with_std(
        r#"
import std.memory.pointer.{Pointer, pointer_at, pointer_addr}

func pass(c: Channel[Pointer[i64]]) { c <- pointer_at(8) }

public func main() {
    let n = scope {
        let c = channel(1)
        spawn pass(c)
        let p = <-c
        pointer_addr(p)
    }
    println(n)
}
"#,
        std.path(),
    );
    assert_ne!(code, Some(0));
    assert!(stderr.contains("writes through its address"), "{stderr}");
}

#[test]
fn an_arc_pointer_crosses_when_its_pointee_can_be_shared() {
    let std = std_with_pointer_stand_ins();
    let (code, stdout, stderr) = run_with_std(
        r#"
import std.memory.arc_pointer.{ArcPointer, arc_of_int, arc_block}

func block(p: ArcPointer[i64]) -> i64 { arc_block(p) as i64 }

public func main() {
    let p = arc_of_int(42)
    let r = group { spawn block(p); }
    println(r[0])
}
"#,
        std.path(),
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "42\n");

    // An array is not shareable: an `ArcPointer` to one does not cross.
    let (code, _, stderr) = run_with_std(
        r#"
import std.memory.arc_pointer.{ArcPointer, arc_of_array, array_arc_block}

func block(p: ArcPointer[[i64]]) -> i64 { array_arc_block(p) as i64 }

public func main() {
    let p = arc_of_array(7)
    let r = group { spawn block(p); }
    println(r[0])
}
"#,
        std.path(),
    );
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("shares what it points to between tasks")
            && stderr.contains("cannot be shared"),
        "{stderr}"
    );
}

/// `run` with extra environment variables.
fn run_with_env(source: &str, env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let dir = package_with(&[("mod.code", source)]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_codira"));
    command
        .arg("run")
        .arg("--manifest-path")
        .arg(dir.path().join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .env("CODIRA_STD_PATH", std_dir());
    for (name, value) in env {
        command.env(name, value);
    }
    let output: Output = command.output().expect("failed to spawn codira");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

/// Lazily initialised `let`s read by sibling tasks at once, one of them
/// computed from the other by a slow initializer: every reader waits for the
/// one value, computed once. With tasks as fibers a reader that finds the
/// initialisation running on another worker suspends (its worker runs other
/// tasks meanwhile) instead of blocking its worker, so the initialisation is
/// owned by the reader's fiber, not its thread.
#[test]
fn lazy_lets_read_by_sibling_tasks_are_computed_once() {
    let source = r#"
func spin(n: i64) -> i64 {
    var x = 0
    var i = 0
    while i < n { x = (x * 31 + i) % 1000003; i += 1 }
    x
}

let BASE: i64 = spin(3000000) * 0 + 40
let ANSWER: i64 = BASE + spin(2000000) * 0 + 2

func read(i: i64) -> i64 { ANSWER * 10 + i }

public func main() {
    let r = group {
        spawn read(0); spawn read(1); spawn read(2); spawn read(3);
        spawn read(4); spawn read(5); spawn read(6); spawn read(7);
    }
    println(r[0], " ", r[3], " ", r[7])
}
"#;
    for (fibers, workers) in [("0", "4"), ("1", "1"), ("1", "4")] {
        let (code, stdout, stderr) = run_with_env(
            source,
            &[
                ("CODIRA_TASK_FIBERS", fibers),
                ("CODIRA_TASK_WORKERS", workers),
            ],
        );
        assert_eq!(code, Some(0), "fibers={fibers} workers={workers}: {stderr}");
        assert_eq!(stdout, "420 423 427\n", "fibers={fibers} workers={workers}");
    }
}
