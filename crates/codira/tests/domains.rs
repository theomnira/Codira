//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of memory domains (`T domain(..)`): a program that keeps
//!   its host pointers in the host domain builds and runs; `codira check`
//!   rejects handing a device pointer to host code, a pointer made from a
//!   number, a region pointer that leaves its region, and a move out of secret
//!   memory that is not declared -- each at its line.

use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;
use codira_runtime::Runtime;

const INTRINSICS: &str = r#"
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func load_u64(addr: usize domain(host)) -> u64;
    func store_u64(addr: usize domain(host), value: u64);
}

// The one place an address the program owns becomes a host pointer.
@domain_trusted
func host(addr: usize) -> usize domain(host) { addr }

extern func device_alloc(n: usize) -> usize domain(device);
extern func device_free(p: usize domain(device));
extern func copy_to_device(dst: usize domain(device), src: usize domain(host), n: usize);
extern func read_secret(src: usize domain(secret)) -> u64 secret;
@declassifies
extern func copy_secret_out(dst: usize domain(host), src: usize domain(secret), n: usize);
"#;

const GOOD: &str = r#"
// Fills `n` words from `base` upwards and adds them up, through host pointers.
func fill_and_sum(base: usize domain(host), n: usize) -> u64 {
    var i: usize = 0;
    while i < n {
        store_u64(base + i * 8, (i + 1) as u64);
        i += 1;
    }
    var total: u64 = 0;
    var j: usize = 0;
    while j < n {
        total += load_u64(base + j * 8);
        j += 1;
    }
    total
}

public func sum() -> u64 {
    let buf = host(stack_alloc(80, 8));
    fill_and_sum(buf, 10)
}
"#;

const BAD: &str = r#"
func dereference_device(d: usize domain(device)) -> u64 { load_u64(d) }
func forge() -> u64 { load_u64(4096) }
func swap(h: usize domain(host)) -> usize domain(device) { h }
func upload(h: usize domain(host)) {
    let d = device_alloc(8);
    copy_to_device(h, d, 8);
}
@region
func leak() -> usize domain(region) { arena_alloc(8) }
extern func arena_alloc(n: usize) -> usize domain(region);
extern func reveal(dst: usize domain(host), src: usize domain(secret));
func print_secret(k: usize domain(secret)) -> usize { k }
"#;

fn write_package(dir: &Path, source: &str) {
    std::fs::write(
        dir.join("codira.toml"),
        "[package]\nname=\"domains\"\nauthors=[]\nversion=\"0.1.0\"\n",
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
fn host_pointers_in_the_host_domain_build_and_run() {
    let project = tempfile::tempdir().unwrap();
    write_package(
        project.path(),
        // Only the intrinsics and the checked code: the device and secret
        // externs are declared for the other test.
        &format!(
            "{}{GOOD}",
            INTRINSICS.split("extern func device_alloc").next().unwrap()
        ),
    );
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
    let total: u64 = runtime.invoke("sum", ()).unwrap();
    assert_eq!(total, 55);
}

#[test]
fn check_rejects_every_way_across_a_domain_boundary() {
    let project = tempfile::tempdir().unwrap();
    write_package(project.path(), &format!("{INTRINSICS}{BAD}"));
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
    for needle in [
        "argument `addr` of `load_u64` must be in the `host` domain, but this value is in the `device` domain",
        "argument `addr` of `load_u64` must be in the `host` domain, but this value is in no domain",
        "the result must be in the `device` domain, but this value is in the `host` domain",
        "argument `dst` of `copy_to_device` must be in the `device` domain, but this value is in the `host` domain",
        "`leak` is `@region` and returns a `region` pointer",
        "`reveal` moves data between the `secret` domain and another",
        "secret value",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
}
