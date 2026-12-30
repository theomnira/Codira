//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Compiles `rt/nano.rs` into the static library the compiler embeds, on the
//!   targets the runtime supports; writes an empty file on every other target.
//! - Lists the runtime functions it defines, from their `export_name`s.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=rt/nano.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let source = std::fs::read_to_string("rt/nano.rs").expect("could not read rt/nano.rs");
    let names: Vec<&str> = source
        .lines()
        .filter_map(|line| line.strip_prefix("#[export_name = \"")?.strip_suffix("\"]"))
        .collect();
    std::fs::write(out_dir.join("exports.rs"), format!("&{names:?}"))
        .expect("could not write the runtime's function list");
    let out = out_dir.join("nano.a");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os != "linux" || arch != "x86_64" {
        std::fs::write(&out, b"").expect("could not write an empty runtime archive");
        return;
    }
    let status = Command::new(env::var_os("RUSTC").expect("cargo sets RUSTC"))
        .args(["--crate-name", "codira_nano_rt", "--edition", "2021"])
        .args(["--crate-type", "staticlib", "--cap-lints", "warn"])
        .args(["--target", &env::var("TARGET").expect("cargo sets TARGET")])
        .args([
            "-C",
            "opt-level=s",
            "-C",
            "lto=fat",
            "-C",
            "codegen-units=1",
        ])
        .args(["-C", "panic=abort", "-C", "relocation-model=pic"])
        .args(["-C", "strip=debuginfo", "-C", "force-unwind-tables=no"])
        .arg("-o")
        .arg(&out)
        .arg("rt/nano.rs")
        .status()
        .expect("could not run rustc for the tiny runtime");
    assert!(status.success(), "the tiny runtime did not compile");
}
