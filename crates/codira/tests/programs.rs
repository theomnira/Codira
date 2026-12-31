//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Builds and runs every program in `examples/programs`; each returns 0 from
//!   `main` when its own checks pass.

use std::{ffi::OsString, path::Path};

use codira::run_with_args;
use codira_runtime::Runtime;

/// Builds `source` as a one-module package and calls its `main`.
fn run(name: &str, source: &Path) -> Result<i64, String> {
    let project = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = project.path();
    std::fs::write(
        dir.join("codira.toml"),
        format!("[package]\nname=\"{name}\"\nauthors=[]\nversion=\"0.1.0\"\n"),
    )
    .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.join("src")).map_err(|e| e.to_string())?;
    std::fs::copy(source, dir.join("src/mod.code")).map_err(|e| e.to_string())?;

    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        dir.join("codira.toml").into(),
    ];
    match run_with_args(args) {
        Ok(codira::ExitStatus::Success) => {}
        _ => return Err("does not build".to_string()),
    }
    // Safety: the library was compiled just now from this repository.
    let runtime = unsafe { Runtime::builder(dir.join("target/mod.codiralib")).finish() }
        .map_err(|e| e.to_string())?;
    runtime
        .invoke::<i64, _>("main", ())
        .map_err(|e| e.to_string())
}

#[test]
fn every_program_builds_and_passes_its_own_checks() {
    let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/programs");
    let mut sources: Vec<_> = std::fs::read_dir(programs)
        .expect("examples/programs exists")
        .map(|entry| entry.expect("a readable entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "code"))
        .collect();
    sources.sort();
    assert!(sources.len() >= 20, "found {}", sources.len());

    let mut failures = Vec::new();
    for source in sources {
        let name = source.file_stem().unwrap().to_string_lossy().into_owned();
        match run(&name, &source) {
            Ok(0) => {}
            Ok(check) => failures.push(format!("{name}: check {check} failed")),
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
