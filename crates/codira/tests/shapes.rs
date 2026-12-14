//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of tensor shapes (`T shape(..)`, `@shape_op`): a
//!   program whose shapes are consistent builds, runs on the runtime's
//!   tensor services and gives the values the shapes promise; `codira check`
//!   reports a matmul with different inner dimensions, a broadcast that
//!   cannot work, a reshape that changes the element count and a value of
//!   unknown shape where a shape is required, each at its line.

use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;
use codira_runtime::Runtime;

const OPS: &str = r#"
extern "C" {
    func codira_ai_tensor_new(data_addr: usize, shape_addr: usize, rank: usize) -> i64;
    func codira_ai_tensor_read(tensor: i64, out_addr: usize, capacity: usize) -> i64;
    func codira_ai_tensor_free(tensor: i64) -> i32;
    func codira_ai_matmul(a: i64, b: i64) -> i64;
    func codira_ai_add(a: i64, b: i64) -> i64;
    func codira_ai_relu(t: i64) -> i64;
    func codira_ai_reshape(t: i64, shape_addr: usize, rank: usize) -> i64;
}
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func store_u64(addr: usize, value: u64);
    func store_f32(addr: usize, value: f32);
    func load_f32(addr: usize) -> f32;
}

@shape_op(matmul)
func matmul(a: i64, b: i64) -> i64 { codira_ai_matmul(a, b) }
@shape_op(broadcast)
func add(a: i64, b: i64) -> i64 { codira_ai_add(a, b) }
@shape_op(same)
func relu(t: i64) -> i64 { codira_ai_relu(t) }
@shape_op(reshape)
func reshape2(t: i64, d0: usize, d1: usize) -> i64 {
    let shape = stack_alloc(16, 8);
    store_u64(shape, d0 as u64);
    store_u64(shape + 8, d1 as u64);
    codira_ai_reshape(t, shape, 2)
}

// `rows * cols` copies of `value`, as a `[rows, cols]` tensor.
@shape_trusted
func filled(rows: usize, cols: usize, value: f32) -> i64 shape(rows, cols) {
    let data = stack_alloc(rows * cols * 4, 8);
    var i: usize = 0;
    while i < rows * cols {
        store_f32(data + i * 4, value);
        i += 1;
    }
    let shape = stack_alloc(16, 8);
    store_u64(shape, rows as u64);
    store_u64(shape + 8, cols as u64);
    codira_ai_tensor_new(data, shape, 2)
}

// The first element of a tensor of at most 64 elements.
func first(t: i64) -> f32 {
    let out = stack_alloc(256, 8);
    if codira_ai_tensor_read(t, out, 64) < 0 { return -1.0; }
    load_f32(out)
}
"#;

const GOOD: &str = r#"
func layer(x: i64 shape(B, 3), w: i64 shape(3, 4), bias: i64 shape(4)) -> i64 shape(B, 4) {
    relu(add(matmul(x, w), bias))
}

func flatten(t: i64 shape(2, 6)) -> i64 shape(3, 4) { reshape2(t, 3, 4) }

// 2x3 of 1.0 times 3x4 of 2.0: every element is 6.0; plus a 4-vector of
// 1.0 broadcast over the rows: 7.0.
public func forward() -> f32 {
    let x = filled(2, 3, 1.0);
    let w = filled(3, 4, 2.0);
    let b: i64 shape(1, 4) = filled(1, 4, 1.0);
    let y: i64 shape(2, 4) = add(matmul(x, w), b);
    first(y)
}


public func reshaped() -> f32 {
    let t = filled(2, 6, 5.0);
    first(flatten(t))
}
"#;

const BAD: &str = r#"
func inner(a: i64 shape(2, 3), b: i64 shape(4, 5)) -> i64 { matmul(a, b) }
func bcast(a: i64 shape(2, 3), b: i64 shape(4, 3)) -> i64 { add(a, b) }
func flat(a: i64 shape(2, 3)) -> i64 { reshape2(a, 4, 2) }
func unknown(a: i64) -> i64 shape(2, 3) { a }
func sym(a: i64 shape(N, K)) -> i64 shape(K, N) { a }
"#;

fn write_package(dir: &Path, source: &str) {
    std::fs::write(
        dir.join("codira.toml"),
        "[package]\nname=\"shapes\"\nauthors=[]\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/mod.code"), source).unwrap();
}

fn codira(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "`codira {}` hung", args.join(" "));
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

#[test]
fn consistent_shapes_build_and_the_runtime_gives_the_promised_values() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), &format!("{OPS}{GOOD}"));
    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        project.path().join("codira.toml").into(),
    ];
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);
    let library = project.path().join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    let runtime = unsafe { Runtime::builder(&library).finish() }.unwrap();
    let y: f32 = runtime.invoke("forward", ()).unwrap();
    assert_eq!(y, 7.0);
    let z: f32 = runtime.invoke("reshaped", ()).unwrap();
    assert_eq!(z, 5.0);
}

#[test]
fn check_reports_shape_errors_naming_the_dimensions() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), &format!("{OPS}{BAD}"));
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
    for needle in [
        "the inner dimensions are `3` and `4`, which must be equal",
        "`2` and `4` are not equal and neither is `1`",
        "from `(2, 3)` (6 elements) to `(4, 2)` (8 elements)",
        "the shape of this value is not known here",
        "shape `(N, K)` does not fit `(K, N)`",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
}
