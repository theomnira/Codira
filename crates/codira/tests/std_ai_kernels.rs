//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of the `std.ai` kernels that work on tensor views
//!   (`std.ai.linalg.vector`, `std.ai.quantize`, ..): a program imports the
//!   module, builds views over memory it owns and prints what the kernels
//!   compute, built and run by the real `codira` binary.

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
fn vector_kernels_dot_norm_and_scale() {
    let out = ok(r#"
import std.ai.tensor.buffer.{tensor_f32_1d}
import std.ai.linalg.vector.{dot, axpy, scale, norm_l1, norm_inf, distance_l2}

extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
}

public func main() {
    let a = tensor_f32_1d(stack_alloc(16, 8), 4)
    let b = tensor_f32_1d(stack_alloc(16, 8), 4)
    var i: usize = 0
    while i < 4 {
        a.set(i, (i + 1) as f32)
        b.set(i, 2.0)
        i += 1
    }
    let d = dot(a, b)
    println(f"dot {d}")
    axpy(0.5, a, b)
    let b0 = b.get(0)
    let b3 = b.get(3)
    println(f"axpy {b0} {b3}")
    scale(2.0, a)
    let a2 = a.get(2)
    println(f"scale {a2}")
    let l1 = norm_l1(a)
    let inf = norm_inf(a)
    println(f"l1 {l1} inf {inf}")
    let dist = distance_l2(a, a)
    println(f"dist {dist}")
}
"#);
    assert_eq!(
        out,
        "dot 20.0\naxpy 2.5 4.0\nscale 6.0\nl1 20.0 inf 8.0\ndist 0.0\n"
    );
}

#[test]
fn quantization_round_trips_within_half_a_step() {
    let out = ok(r#"
import std.ai.tensor.buffer.{tensor_f32_1d, tensor_i8}
import std.ai.tensor.shape.{shape_1d}
import std.ai.quantize.{quantize_symmetric, quantize_asymmetric, dequantize, quantization_error, quantized_dot}

extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
}

public func main() {
    let x = tensor_f32_1d(stack_alloc(16, 8), 4)
    x.set(0, 1.27)
    x.set(1, -1.27)
    x.set(2, 0.0)
    x.set(3, 0.5)
    let q = tensor_i8(stack_alloc(4, 8), shape_1d(4))
    let params = quantize_symmetric(x, q)
    let q0 = q.get(0) as i32
    let q1 = q.get(1) as i32
    let q2 = q.get(2) as i32
    println(f"codes {q0} {q1} {q2}")
    let back = tensor_f32_1d(stack_alloc(16, 8), 4)
    dequantize(q, back, params)
    let err = quantization_error(x, back)
    let tiny = err < 0.01
    println(f"round trip close {tiny}")
    let dot = quantized_dot(q, q, params, params)
    let close = dot > 3.0 && dot < 3.5
    println(f"dot close {close}")
    let q2p = tensor_i8(stack_alloc(4, 8), shape_1d(4))
    let asym = quantize_asymmetric(x, q2p)
    let zp = asym.zero_point
    println(f"zero point {zp}")
}
"#);
    assert!(
        out.starts_with("codes 127 -127 0\nround trip close true\ndot close true\n"),
        "{out}"
    );
}

#[test]
fn matmul_reductions_activations_and_a_linear_layer_run() {
    let out = ok(r#"
import std.ai.tensor.buffer.{tensor_f32_2d}
import std.ai.linalg.matmul.{matmul, transpose}
import std.ai.algorithm.reduction.{sum, row_sums, argmax}
import std.ai.nn.activation.{relu, softmax_rows}
import std.ai.nn.layer.{linear}

extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
}

public func main() {
    // a = [[1, 2, 3], [4, 5, 6]], b = [[1, 0], [0, 1], [1, 1]]
    let a = tensor_f32_2d(stack_alloc(24, 8), 2, 3)
    let b = tensor_f32_2d(stack_alloc(24, 8), 3, 2)
    let c = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    var i: usize = 0
    while i < 6 {
        a.set(i, (i + 1) as f32)
        b.set(i, 0.0)
        i += 1
    }
    b.set(0, 1.0)
    b.set(3, 1.0)
    b.set(4, 1.0)
    b.set(5, 1.0)
    matmul(a, b, c)
    let c0 = c.get(0)
    let c1 = c.get(1)
    let c2 = c.get(2)
    let c3 = c.get(3)
    println(f"matmul {c0} {c1} {c2} {c3}")
    let total = sum(c)
    println(f"sum {total}")
    let rows = tensor_f32_2d(stack_alloc(8, 8), 2, 1)
    row_sums(c, rows)
    let r1 = rows.get(1)
    println(f"row_sum {r1}")
    let hi = argmax(c)
    println(f"argmax {hi}")
    let t = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    transpose(c, t)
    let t1 = t.get(1)
    println(f"transpose {t1}")
    let neg = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    neg.set(0, -1.0)
    neg.set(1, 2.0)
    neg.set(2, 3.0)
    neg.set(3, -4.0)
    let act = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    relu(neg, act)
    let r0 = act.get(0)
    let r3 = act.get(3)
    println(f"relu {r0} {r3}")
    let sm = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    softmax_rows(c, sm)
    let s0 = sm.get(0)
    let s1 = sm.get(1)
    let rowsum = s0 + s1
    let one = rowsum > 0.99 && rowsum < 1.01
    println(f"softmax row sums to one {one}")
    // y = x w + bias: x [2, 3], w [3, 2], bias [1, 2]
    let bias = tensor_f32_2d(stack_alloc(8, 8), 1, 2)
    bias.set(0, 10.0)
    bias.set(1, 20.0)
    let y = tensor_f32_2d(stack_alloc(16, 8), 2, 2)
    linear(a, b, bias, y)
    let y0 = y.get(0)
    let y3 = y.get(3)
    println(f"linear {y0} {y3}")
}
"#);
    assert_eq!(
        out,
        "matmul 4.0 5.0 10.0 11.0\nsum 30.0\nrow_sum 21.0\nargmax 3\ntranspose 10.0\nrelu 0.0 0.0\nsoftmax row sums to one true\nlinear 14.0 31.0\n"
    );
}
