//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of tensor shapes (`T shape(..)`, `@shape_op`): a program
//!   whose shapes are consistent builds, runs on the runtime's tensor services
//!   and gives the values the shapes promise; `codira check` reports a matmul
//!   with different inner dimensions, a broadcast that cannot work, a reshape
//!   that changes the element count and a value of unknown shape where a shape
//!   is required, each at its line.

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
        assert!(
            Instant::now() < deadline,
            "`codira {}` hung",
            args.join(" ")
        );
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
        "shape `(N, K)` does not fit `(K, N)`",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
}

// ---------------------------------------------------------------------------
// The static rules against the runtime, for every `std.ai` operation that has
// a shape signature: a call the compiler accepts runs without a shape error,
// and a call it rejects fails at run time with the matching code.
// ---------------------------------------------------------------------------

const AI_ERR_SHAPE: i64 = -4;
const AI_ERR_BROADCAST: i64 = -5;
const AI_ERR_MATMUL_INNER: i64 = -6;
const AI_ERR_OUT_OF_RANGE: i64 = -7;

/// Whether the compiler rejects the call: whenever the runtime does, and for
/// the one case in `CASES` where the signature is stricter than the runtime.
fn rejected_statically(case: &Case) -> bool {
    case.code != 0 || case.name == "step_y_broadcast"
}

/// One call of a `std.ai` wrapper: the shapes of its operands (`L` is a
/// Linear layer, whose handle carries its weight's shape), the call, and the
/// runtime's answer (`0` when the call is valid).
struct Case {
    name: &'static str,
    operands: &'static [(&'static str, &'static [usize])],
    call: &'static str,
    code: i64,
}

const CASES: &[Case] = &[
    Case {
        name: "matmul_ok",
        operands: &[("a", &[2, 3]), ("b", &[3, 4])],
        call: "ai_matmul(a, b)",
        code: 0,
    },
    Case {
        name: "matmul_batched_ok",
        operands: &[("a", &[5, 2, 3]), ("b", &[3, 4])],
        call: "ai_matmul(a, b)",
        code: 0,
    },
    Case {
        name: "matmul_inner",
        operands: &[("a", &[2, 3]), ("b", &[4, 5])],
        call: "ai_matmul(a, b)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "matmul_batch",
        operands: &[("a", &[5, 2, 3]), ("b", &[6, 3, 4])],
        call: "ai_matmul(a, b)",
        code: AI_ERR_BROADCAST,
    },
    Case {
        name: "add_ok",
        operands: &[("a", &[2, 3]), ("b", &[3])],
        call: "ai_add(a, b)",
        code: 0,
    },
    Case {
        name: "add_ones_ok",
        operands: &[("a", &[2, 1]), ("b", &[1, 3])],
        call: "ai_add(a, b)",
        code: 0,
    },
    Case {
        name: "add_bcast",
        operands: &[("a", &[2, 3]), ("b", &[4, 3])],
        call: "ai_add(a, b)",
        code: AI_ERR_BROADCAST,
    },
    Case {
        name: "sub_ok",
        operands: &[("a", &[2, 3]), ("b", &[3])],
        call: "ai_sub(a, b)",
        code: 0,
    },
    Case {
        name: "sub_bcast",
        operands: &[("a", &[2, 3]), ("b", &[4, 3])],
        call: "ai_sub(a, b)",
        code: AI_ERR_BROADCAST,
    },
    Case {
        name: "mul_ok",
        operands: &[("a", &[4, 1, 3]), ("b", &[2, 1])],
        call: "ai_mul(a, b)",
        code: 0,
    },
    Case {
        name: "mul_bcast",
        operands: &[("a", &[2, 3]), ("b", &[2])],
        call: "ai_mul(a, b)",
        code: AI_ERR_BROADCAST,
    },
    Case {
        name: "sum_ok",
        operands: &[("a", &[5, 2, 3])],
        call: "ai_sum(a, 1)",
        code: 0,
    },
    Case {
        name: "sum_keep_ok",
        operands: &[("a", &[5, 2, 3])],
        call: "ai_sum_keep(a, 2)",
        code: 0,
    },
    Case {
        name: "sum_vector_ok",
        operands: &[("a", &[4])],
        call: "ai_sum(a, 0)",
        code: 0,
    },
    Case {
        name: "sum_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_sum(a, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "mean_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_mean(a, 0)",
        code: 0,
    },
    Case {
        name: "mean_keep_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_mean_keep(a, 3)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "sum_then_add_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_add(ai_sum_keep(a, 1), a)",
        code: 0,
    },
    Case {
        name: "sum_then_matmul",
        operands: &[("a", &[2, 3]), ("b", &[3, 4])],
        call: "ai_matmul(ai_sum(a, 0), b)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "concat_rows_ok",
        operands: &[("a", &[2, 3]), ("b", &[4, 3])],
        call: "ai_concat(a, b, 0)",
        code: 0,
    },
    Case {
        name: "concat_cols_ok",
        operands: &[("a", &[2, 3]), ("b", &[2, 5])],
        call: "ai_concat(a, b, 1)",
        code: 0,
    },
    Case {
        name: "concat_batched_ok",
        operands: &[("a", &[5, 2, 3]), ("b", &[5, 2, 1])],
        call: "ai_concat(a, b, 2)",
        code: 0,
    },
    Case {
        name: "concat_other_dim",
        operands: &[("a", &[2, 3]), ("b", &[2, 4])],
        call: "ai_concat(a, b, 0)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "concat_rank",
        operands: &[("a", &[2, 3]), ("b", &[3])],
        call: "ai_concat(a, b, 0)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "concat_axis",
        operands: &[("a", &[2, 3]), ("b", &[2, 3])],
        call: "ai_concat(a, b, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "concat_then_matmul_ok",
        operands: &[("a", &[2, 3]), ("b", &[2, 3]), ("c", &[3, 4])],
        call: "ai_matmul(ai_concat(a, b, 0), c)",
        code: 0,
    },
    Case {
        name: "concat_then_matmul",
        operands: &[("a", &[2, 3]), ("b", &[2, 3]), ("c", &[3, 4])],
        call: "ai_matmul(ai_concat(a, b, 1), c)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "div_ok",
        operands: &[("a", &[2, 3]), ("b", &[3])],
        call: "ai_div(a, b)",
        code: 0,
    },
    Case {
        name: "div_bcast",
        operands: &[("a", &[2, 3]), ("b", &[4, 3])],
        call: "ai_div(a, b)",
        code: AI_ERR_BROADCAST,
    },
    Case {
        name: "neg_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_neg(a)",
        code: 0,
    },
    Case {
        name: "neg_then_matmul",
        operands: &[("a", &[2, 3]), ("b", &[4, 5])],
        call: "ai_matmul(ai_neg(a), b)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "exp_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_exp(a)",
        code: 0,
    },
    Case {
        name: "exp_then_matmul_ok",
        operands: &[("a", &[2, 3]), ("b", &[3, 4])],
        call: "ai_matmul(ai_exp(a), b)",
        code: 0,
    },
    Case {
        name: "exp_then_matmul",
        operands: &[("a", &[2, 3]), ("b", &[4, 5])],
        call: "ai_matmul(ai_exp(a), b)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "max_ok",
        operands: &[("a", &[5, 2, 3])],
        call: "ai_max(a, 1)",
        code: 0,
    },
    Case {
        name: "max_keep_ok",
        operands: &[("a", &[5, 2, 3])],
        call: "ai_max_keep(a, 0)",
        code: 0,
    },
    Case {
        name: "max_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_max(a, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "min_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_min(a, 1)",
        code: 0,
    },
    Case {
        name: "min_keep_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_min_keep(a, 5)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "softmax_stable_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_softmax(ai_sub(a, ai_max_keep(a, 1)), 1)",
        code: 0,
    },
    Case {
        name: "slice_ok",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 0, 1, 4)",
        code: 0,
    },
    Case {
        name: "slice_cols_ok",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 1, 2, 3)",
        code: 0,
    },
    Case {
        name: "slice_empty_ok",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 0, 2, 2)",
        code: 0,
    },
    Case {
        name: "slice_past",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 0, 3, 6)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "slice_backwards",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 0, 3, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "slice_axis",
        operands: &[("a", &[5, 3])],
        call: "ai_slice(a, 2, 0, 1)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "slice_then_matmul_ok",
        operands: &[("a", &[5, 3]), ("b", &[2, 4])],
        call: "ai_matmul(ai_slice(a, 1, 0, 2), b)",
        code: 0,
    },
    Case {
        name: "slice_then_matmul",
        operands: &[("a", &[5, 3]), ("b", &[3, 4])],
        call: "ai_matmul(ai_slice(a, 1, 0, 2), b)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "reshape_ok",
        operands: &[("a", &[2, 6])],
        call: "ai_reshape2(a, 3, 4)",
        code: 0,
    },
    Case {
        name: "reshape3_ok",
        operands: &[("a", &[2, 6])],
        call: "ai_reshape3(a, 2, 2, 3)",
        code: 0,
    },
    Case {
        name: "reshape_count",
        operands: &[("a", &[2, 6])],
        call: "ai_reshape2(a, 5, 3)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "transpose_ok",
        operands: &[("a", &[5, 2, 3])],
        call: "ai_transpose(a, 1, 2)",
        code: 0,
    },
    Case {
        name: "transpose_then_matmul_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_matmul(a, ai_transpose(a, 0, 1))",
        code: 0,
    },
    Case {
        name: "transpose_then_reshape_ok",
        operands: &[("a", &[4, 2])],
        call: "ai_reshape2(ai_transpose(a, 0, 1), 4, 2)",
        code: 0,
    },
    Case {
        name: "transpose_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_transpose(a, 0, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "matmul_same_shape",
        operands: &[("a", &[2, 3]), ("b", &[2, 3])],
        call: "ai_matmul(a, b)",
        code: AI_ERR_MATMUL_INNER,
    },
    Case {
        name: "softmax_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_softmax(a, 1)",
        code: 0,
    },
    Case {
        name: "softmax_axis",
        operands: &[("a", &[2, 3])],
        call: "ai_softmax(a, 2)",
        code: AI_ERR_OUT_OF_RANGE,
    },
    Case {
        name: "relu_ok",
        operands: &[("a", &[2, 3])],
        call: "ai_relu(a)",
        code: 0,
    },
    Case {
        name: "linear_ok",
        operands: &[("L", &[3, 4]), ("x", &[2, 3])],
        call: "ai_linear_forward(L, x)",
        code: 0,
    },
    Case {
        name: "linear_batched_ok",
        operands: &[("L", &[3, 4]), ("x", &[5, 2, 3])],
        call: "ai_linear_forward(L, x)",
        code: 0,
    },
    Case {
        name: "linear_in",
        operands: &[("L", &[3, 4]), ("x", &[2, 5])],
        call: "ai_linear_forward(L, x)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "linear_rank",
        operands: &[("L", &[3, 4]), ("x", &[3])],
        call: "ai_linear_forward(L, x)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "step_ok",
        operands: &[("L", &[3, 4]), ("x", &[2, 3]), ("y", &[2, 4])],
        call: "ai_linear_mse_sgd_step(L, x, y, 0.01, 0)",
        code: 0,
    },
    Case {
        name: "step_x",
        operands: &[("L", &[3, 4]), ("x", &[2, 5]), ("y", &[2, 4])],
        call: "ai_linear_mse_sgd_step(L, x, y, 0.01, 0)",
        code: AI_ERR_SHAPE,
    },
    Case {
        name: "step_y",
        operands: &[("L", &[3, 4]), ("x", &[2, 3]), ("y", &[2, 5])],
        call: "ai_linear_mse_sgd_step(L, x, y, 0.01, 0)",
        code: AI_ERR_BROADCAST,
    },
    // The one deliberate gap: the runtime broadcasts `y` against the
    // prediction, so a `(1, 4)` target works, but the signature asks for
    // exactly `(.., N, out)`. Rejecting more than the runtime refuses is the
    // safe side; the runtime accepts it (code 0).
    Case {
        name: "step_y_broadcast",
        operands: &[("L", &[3, 4]), ("x", &[2, 3]), ("y", &[1, 4])],
        call: "ai_linear_mse_sgd_step(L, x, y, 0.01, 0)",
        code: 0,
    },
    Case {
        name: "weight_ok",
        operands: &[("L", &[3, 4])],
        call: "ai_linear_weight(L)",
        code: 0,
    },
    Case {
        name: "bias_ok",
        operands: &[("L", &[3, 4])],
        call: "ai_linear_bias(L)",
        code: 0,
    },
];

/// Helpers that build a tensor of a given shape at run time (the shape the
/// compiler is told is the one `ai_tensor_2d`/`ai_reshape3` promise).
const MAKERS: &str = r#"
extern "codira-intrinsic" {
    func store_f32(addr: usize, value: f32);
}
func scratch() -> usize {
    let data = stack_alloc(1024, 8);
    var i: usize = 0;
    while i < 256 {
        store_f32(data + i * 4, 0.5);
        i += 1;
    }
    data
}
func mk1(a: usize) -> i64 { ai_tensor_1d(scratch(), a) }
func mk2(a: usize, b: usize) -> i64 { ai_tensor_2d(scratch(), a, b) }
func mk3(a: usize, b: usize, c: usize) -> i64 { ai_reshape3(ai_tensor_2d(scratch(), a * b, c), a, b, c) }
"#;

fn operand_dims(dims: &[usize]) -> String {
    dims.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The case run on the runtime: tensors are built, the call is made, and the
/// function returns the error code or `0`. It writes no shapes, so the
/// compiler does not check it: the runtime alone decides.
fn runtime_function(case: &Case) -> String {
    let mut body = String::new();
    for (name, dims) in case.operands {
        let init = if *name == "L" {
            format!("ai_linear_new({}, 7)", operand_dims(dims))
        } else {
            let maker = match dims.len() {
                1 => "mk1",
                2 => "mk2",
                _ => "mk3",
            };
            format!("{maker}({})", operand_dims(dims))
        };
        body.push_str(&format!("    let {name} = {init};\n"));
    }
    format!(
        "public func run_{}() -> i64 {{\n{body}    let r = {};\n    if r < 0 {{ return r as i64; }}\n    0\n}}\n",
        case.name, case.call
    )
}

/// The same call with the operands' shapes written as parameters: this is
/// what the compiler checks.
fn static_function(case: &Case) -> String {
    let params: Vec<String> = case
        .operands
        .iter()
        .map(|(name, dims)| format!("{name}: i64 shape({})", operand_dims(dims)))
        .collect();
    format!(
        "func static_{}({}) -> i64 {{ let r = {}; 0 }}\n",
        case.name,
        params.join(", "),
        case.call
    )
}

fn std_ai_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std/ai/runtime.code");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("import "))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn the_runtime_agrees_with_the_static_rules_for_every_shaped_std_ai_call() {
    // 1. The compiler's verdict, from the same calls with their shapes written.
    let checked = tempfile::tempdir().unwrap();
    let mut program = format!("{}{MAKERS}", std_ai_source());
    let first_line = program.lines().count() + 1;
    let mut line_of = Vec::new();
    for (i, case) in CASES.iter().enumerate() {
        line_of.push(first_line + i);
        program.push_str(&static_function(case));
    }
    write_package(checked.path(), &program);
    let (ok, out) = codira(checked.path(), &["check"]);
    let rejected: Vec<&Case> = CASES.iter().filter(|c| rejected_statically(c)).collect();
    assert_eq!(ok, rejected.is_empty(), "{out}");
    for (case, line) in CASES.iter().zip(&line_of) {
        let flagged = out.contains(&format!("mod.code:{line}:"));
        assert_eq!(
            flagged,
            rejected_statically(case),
            "`{}`: the compiler's verdict ({}) differs from the runtime's ({}):\n{out}",
            case.name,
            if flagged { "rejected" } else { "accepted" },
            case.code
        );
    }

    // 2. The runtime's verdict, on the same calls.
    let run = tempfile::tempdir().unwrap();
    let mut program = format!("{}{MAKERS}", std_ai_source());
    for case in CASES {
        program.push_str(&runtime_function(case));
    }
    write_package(run.path(), &program);
    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        run.path().join("codira.toml").into(),
    ];
    assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);
    let library = run.path().join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    let runtime = unsafe { Runtime::builder(&library).finish() }.unwrap();
    for case in CASES {
        let got: i64 = runtime.invoke(&format!("run_{}", case.name), ()).unwrap();
        assert_eq!(got, case.code, "`{}` at run time", case.name);
    }
}

const UNKNOWN: &str = r#"
func lost(a: i64) -> i64 shape(2, 3) { a }
func fine(a: i64 shape(2, 3)) -> i64 shape(2, 3) { relu(a) }
"#;

#[test]
fn an_unknown_shape_is_reported_only_under_strict() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), &format!("{OPS}{UNKNOWN}"));
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(
        ok,
        "default mode must stay silent about unknown shapes:\n{out}"
    );
    assert!(!out.contains("unknown shape"), "{out}");

    let strict = tempfile::tempdir().unwrap();
    write_package(strict.path(), &format!("{OPS}{UNKNOWN}"));
    let manifest = strict.path().join("codira.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, format!("{text}\n[shapes]\nstrict = true\n")).unwrap();
    let (ok, out) = codira(strict.path(), &["check"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("unknown shape") && out.contains("not known here"),
        "{out}"
    );

    // A misspelt key is an error, not an unchecked package.
    std::fs::write(&manifest, format!("{text}\n[shapes]\nstrcit = true\n")).unwrap();
    let (ok, out) = codira(strict.path(), &["check"]);
    assert!(!ok, "{out}");
}
