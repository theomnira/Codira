//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Measures proof time over a corpus of Codira packages: every function of
//!   every package is verified, and the time spent in `verify_function` alone
//!   (inference is forced first) is reported, split into functions whose
//!   signature is integers and booleans only and all the others.
//!
//! Run it with `CODIRA_PROOF_CORPUS=<file listing one package `src`
//! directory per line> cargo test --release -p codira_hir corpus_proof_time
//! -- --ignored --nocapture`. Each package is loaded as one fixture (its
//! `std` imports do not resolve, the same before and after a change), and
//! verified `CODIRA_PROOF_ROUNDS` times (default 5); the minimum per function
//! is kept, which filters scheduling noise.

use std::{path::Path, time::Instant};

use codira_hir_input::WithFixture;

use crate::{mock::MockDatabase, DefDatabase, HirDatabase, ModuleDef, Package};

fn collect(dir: &Path, root: &Path, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, root, out);
        } else if path.extension().is_some_and(|e| e == "code") {
            let rel = path.strip_prefix(root).expect("below the root");
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            out.push_str(&format!("//- /{}\n{text}\n", rel.display()));
        }
    }
}

#[test]
#[ignore = "a measurement, run on demand"]
fn corpus_proof_time() {
    let Ok(list) = std::env::var("CODIRA_PROOF_CORPUS") else {
        eprintln!("CODIRA_PROOF_CORPUS is not set");
        return;
    };
    let rounds: usize = std::env::var("CODIRA_PROOF_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(5);
    let dirs = std::fs::read_to_string(list).expect("readable corpus list");
    let (mut int_ns, mut other_ns) = (0u128, 0u128);
    let (mut int_fns, mut other_fns, mut obligations) = (0usize, 0usize, 0usize);
    let mut unproven = 0usize;
    // `CODIRA_PROOF_TOP=n`: the n slowest functions, by best time.
    let top: usize = std::env::var("CODIRA_PROOF_TOP")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let mut slowest: Vec<(u128, String, bool)> = Vec::new();
    for dir in dirs.lines().filter(|l| !l.trim().is_empty()) {
        let root = Path::new(dir.trim());
        let mut fixture = String::new();
        collect(root, root, &mut fixture);
        if fixture.is_empty() {
            continue;
        }
        let functions = |db: &MockDatabase| -> Vec<crate::Function> {
            Package::all(db)
                .iter()
                .flat_map(|pkg| pkg.modules(db))
                .flat_map(|module| module.declarations(db))
                .filter_map(|def| match def {
                    ModuleDef::Function(f) => Some(f),
                    _ => None,
                })
                .collect()
        };
        let mut best: Vec<u128> = Vec::new();
        let mut integer_only: Vec<bool> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for round in 0..rounds {
            let db = MockDatabase::with_files(&fixture);
            let fns = functions(&db);
            for f in &fns {
                db.infer(f.id.into());
            }
            if round == 0 {
                best = vec![u128::MAX; fns.len()];
                names = fns
                    .iter()
                    .map(|f| format!("{dir}: {}", f.name(&db)))
                    .collect();
                integer_only = fns
                    .iter()
                    .map(|f| {
                        let body = db.body(f.id.into());
                        let infer = db.infer(f.id.into());
                        body.self_param().is_none()
                            && body
                                .params()
                                .iter()
                                .all(|(p, _)| super::exec::scalar_of(&db, &infer[*p]).is_some())
                    })
                    .collect();
            }
            for (idx, f) in fns.iter().enumerate() {
                let start = Instant::now();
                let report = db.verify_function(*f);
                let ns = start.elapsed().as_nanos();
                best[idx] = best[idx].min(ns);
                if round == 0 {
                    obligations += report.obligations.len();
                    unproven += report.failures().count();
                    if std::env::var("CODIRA_PROOF_VERBOSE").is_ok() {
                        for o in report.failures() {
                            println!("{dir}: {}: {} [{:?}]", f.name(&db), o.message(), o.verdict);
                        }
                    }
                }
            }
        }
        for ((ns, int), name) in best.iter().zip(&integer_only).zip(&names) {
            if top > 0 {
                slowest.push((*ns, name.clone(), *int));
            }
            if *int {
                int_ns += ns;
                int_fns += 1;
            } else {
                other_ns += ns;
                other_fns += 1;
            }
        }
    }
    slowest.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    for (ns, name, int) in slowest.iter().take(top) {
        let kind = if *int { "integer-only" } else { "other" };
        println!("{:9.2} ms  {kind:12}  {name}", *ns as f64 / 1e6);
    }
    println!(
        "corpus: {} integer-only functions {:.1} ms, {} other functions {:.1} ms, {} obligations, {} not proven",
        int_fns,
        int_ns as f64 / 1e6,
        other_fns,
        other_ns as f64 / 1e6,
        obligations,
        unproven
    );
}
