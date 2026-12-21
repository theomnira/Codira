//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The persistent proof cache and the stability sweep of `codira check`,
//!   through the real binary: a second run replays what the first stored; a
//!   changed contract never reuses the old proof; a damaged entry costs time
//!   and never changes the verdict; a stable program passes `--stability-ci`.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

const PROGRAM: &str = r#"
public func clamp(x: i64) -> i64
    ensures result >= 0 && result <= 100
{
    if x < 0 { return 0 }
    if x > 100 { 100 } else { x }
}

public func halve(n: i64) -> i64
    requires n >= 0 && n <= 1000
    ensures result >= 0 && result <= n
{
    n / 2
}
"#;

fn project(source: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"proofs\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    dir
}

fn check(project: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("check")
        .arg("--path")
        .arg(project.join("src"))
        .arg("--no-counterexample-tests")
        .args(extra)
        .env_remove("CODIRA_PROOF_CACHE")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// `(replayed, not cached, brittle, stored)` from the cache report line.
fn counts(o: &Output) -> (u64, u64, u64, u64) {
    let text = stdout(o);
    let line = text
        .lines()
        .find(|l| l.starts_with("proof cache"))
        .unwrap_or_else(|| panic!("no cache report in:\n{text}"));
    let numbers: Vec<u64> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
        .collect();
    let n = numbers.len();
    (
        numbers[n - 4],
        numbers[n - 3],
        numbers[n - 2],
        numbers[n - 1],
    )
}

fn entries(cache: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for shard in std::fs::read_dir(cache).unwrap().flatten() {
        for entry in std::fs::read_dir(shard.path()).unwrap().flatten() {
            found.push(entry.path());
        }
    }
    found
}

#[test]
fn the_second_run_replays_what_the_first_stored() {
    let project = project(PROGRAM);
    let cache = tempfile::tempdir().unwrap();
    let cache_arg = cache.path().to_str().unwrap();

    let cold = check(project.path(), &["--proof-cache", cache_arg]);
    assert!(cold.status.success(), "{}", stdout(&cold));
    let (hits, misses, brittle, stored) = counts(&cold);
    assert_eq!((hits, brittle), (0, 0));
    assert!(stored > 0 && misses == stored, "{}", stdout(&cold));

    let warm = check(project.path(), &["--proof-cache", cache_arg]);
    assert!(warm.status.success());
    assert_eq!(counts(&warm), (stored, 0, 0, 0), "{}", stdout(&warm));
}

#[test]
fn a_changed_contract_never_reuses_the_old_proof() {
    let project = project(PROGRAM);
    let cache = tempfile::tempdir().unwrap();
    let cache_arg = cache.path().to_str().unwrap();
    assert!(check(project.path(), &["--proof-cache", cache_arg])
        .status
        .success());

    // Now false: halve(1) is 0, which is not >= 1.
    let broken = PROGRAM.replace("ensures result >= 0 && result <= n", "ensures result >= 1");
    std::fs::write(project.path().join("src/mod.code"), broken).unwrap();
    let out = check(project.path(), &["--proof-cache", cache_arg]);
    assert!(
        !out.status.success(),
        "a false contract verified from a warm cache:\n{}",
        stdout(&out)
    );
}

#[test]
fn damaged_entries_cost_time_not_correctness() {
    let project = project(PROGRAM);
    let cache = tempfile::tempdir().unwrap();
    let cache_arg = cache.path().to_str().unwrap();
    assert!(check(project.path(), &["--proof-cache", cache_arg])
        .status
        .success());
    let all = entries(cache.path());
    assert!(!all.is_empty());

    // Garbage in one, a core that claims an impossible premise in the rest.
    for (i, path) in all.iter().enumerate() {
        if i == 0 {
            std::fs::write(path, "not a cache entry").unwrap();
        } else {
            let text = std::fs::read_to_string(path).unwrap();
            let forged: String = text
                .lines()
                .map(|l| {
                    if l.starts_with("conjuncts ") {
                        "conjuncts 999".to_string()
                    } else if l.starts_with("core") {
                        "core 998".to_string()
                    } else {
                        l.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(path, forged).unwrap();
        }
    }
    let out = check(project.path(), &["--proof-cache", cache_arg]);
    assert!(out.status.success(), "{}", stdout(&out));
    let (hits, _, brittle, _) = counts(&out);
    assert_eq!(hits, 0, "{}", stdout(&out));
    assert!(brittle > 0 || all.len() == 1, "{}", stdout(&out));
}

#[test]
fn a_stable_program_passes_the_stability_gate() {
    let project = project(PROGRAM);
    let out = check(project.path(), &["--stability", "6", "--stability-ci"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(stdout(&out).contains("0 unstable"), "{}", stdout(&out));
}
