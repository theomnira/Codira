//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - An intrinsic declared wrongly in an `extern "codira-intrinsic"` block
//!   fails the build with a message, natively and for the web. These
//!   declarations used to panic the code generator, or (for the web) build a
//!   module anyway.

use std::process::Command;

/// Builds a package declaring `declaration` and calling it as `call`.
fn build(declaration: &str, call: &str, web: bool) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/mod.code"),
        format!(
            "extern \"codira-intrinsic\" {{ {declaration} }}\n@export\npublic func go() {{ let _ = {call}\n}}\n"
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codira"));
    command.args(["build", "--color", "disable"]);
    if web {
        command.args(["--target", "web"]);
    }
    let output = command
        .current_dir(dir.path())
        .output()
        .expect("failed to spawn codira");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

#[test]
fn a_misdeclared_intrinsic_is_an_error_not_a_panic() {
    let cases = [
        (
            "func no_such_op(a: u32) -> u32;",
            "no_such_op(1)",
            "not an intrinsic",
        ),
        (
            "func bswap_u8(a: u8) -> u8;",
            "bswap_u8(1)",
            "not an intrinsic",
        ),
        (
            "func load_u8(a: usize, b: usize) -> u8;",
            "load_u8(1, 2)",
            "takes 1 argument(s)",
        ),
        ("func load_u8(a: f64) -> u8;", "load_u8(1.5)", "argument 1"),
        (
            "func memcpy(a: f32, b: f32, c: f32);",
            "memcpy(1.0, 1.0, 1.0)",
            "argument 1",
        ),
        (
            "func memset(a: usize, b: u64, c: usize);",
            "memset(0, 1, 0)",
            "argument 2",
        ),
        (
            "func sqrt_f64(a: bool) -> f64;",
            "sqrt_f64(true)",
            "argument 1",
        ),
        (
            "func popcount_u64(a: u32) -> u32;",
            "popcount_u64(1)",
            "argument 1",
        ),
        (
            "func bitcast_u64_f64(a: u32) -> f64;",
            "bitcast_u64_f64(1)",
            "argument 1",
        ),
        (
            "func atomic_cas_u64(a: usize, b: u32, c: u64) -> u64;",
            "atomic_cas_u64(0, 1, 2)",
            "argument 2",
        ),
        (
            "func str_data(a: u32) -> usize;",
            "str_data(1)",
            "argument 1",
        ),
        (
            "func string_data(a: u32) -> usize;",
            "string_data(1)",
            "argument 1",
        ),
        (
            "func stack_alloc(a: f32, b: usize) -> usize;",
            "stack_alloc(1.0, 8)",
            "argument 1",
        ),
        ("func store(a: usize);", "store(1)", "takes 2 argument(s)"),
        ("func load(a: f64) -> u8;", "load(1.0)", "an address first"),
        (
            "func zeroed(a: u8) -> u8;",
            "zeroed(1)",
            "takes 0 argument(s)",
        ),
    ];
    for (i, (declaration, call, expected)) in cases.iter().enumerate() {
        // Every case natively; a few for the web, which shares the emitter.
        for web in [false, true] {
            if web && i % 4 != 0 {
                continue;
            }
            let (built, text) = build(declaration, call, web);
            assert!(!built, "{declaration} (web: {web}) built:\n{text}");
            assert!(
                text.contains(expected) && !text.contains("panicked"),
                "{declaration} (web: {web}):\n{text}"
            );
        }
    }
}
