//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Compiles `rt/web.rs` for `wasm32-unknown-unknown` into the static library
//!   the compiler embeds. Without that target's core library the compiler
//!   still builds, and `codira build --target web` says what is missing.
//! - Lists the runtime functions it defines.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=rt");
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let mut names: Vec<String> = Vec::new();
    for file in ["web", "format", "heap", "list", "text"] {
        let source =
            std::fs::read_to_string(format!("rt/{file}.rs")).expect("could not read the runtime");
        let mut exported = false;
        for line in source.lines() {
            if let Some(name) = line
                .strip_prefix("#[export_name = \"")
                .and_then(|rest| rest.strip_suffix("\"]"))
            {
                names.push(name.to_owned());
            }
            if let Some((_, rest)) = line.split_once("extern \"C\" fn ").filter(|_| exported) {
                names.push(rest.split('(').next().unwrap_or(rest).to_owned());
            }
            exported = line == "#[no_mangle]" || (exported && line.starts_with("#["));
        }
    }
    std::fs::write(out_dir.join("exports.rs"), format!("&{names:?}"))
        .expect("could not write the runtime's function list");
    let out = out_dir.join("web.a");
    let status = Command::new(env::var_os("RUSTC").expect("cargo sets RUSTC"))
        .args(["--crate-name", "codira_web_rt", "--edition", "2021"])
        .args(["--crate-type", "staticlib", "--cap-lints", "allow"])
        .args(["--target", "wasm32-unknown-unknown"])
        .args(["-C", "opt-level=2", "-C", "lto=fat"])
        .args(["-C", "codegen-units=1", "-C", "panic=abort"])
        .args(["-C", "strip=debuginfo", "-C", "overflow-checks=off"])
        .args(["-C", "target-feature=+bulk-memory,+sign-ext"])
        .arg("-o")
        .arg(&out)
        .arg("rt/web.rs")
        .output()
        .expect("could not run rustc for the web runtime");
    if !status.status.success() {
        let message = String::from_utf8_lossy(&status.stderr);
        assert!(
            message.contains("target may not be installed"),
            "the web runtime did not compile:\n{message}"
        );
        println!(
            "cargo:warning=this compiler cannot build for the web: run `rustup target add \
             wasm32-unknown-unknown` and build it again"
        );
        std::fs::write(&out, b"").expect("could not write an empty runtime archive");
    }
}
