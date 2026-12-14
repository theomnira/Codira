//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Proof-gated live updates end to end, on the case studies in
//!   `examples/updates`: `codira update prove` writes a certificate for an
//!   admissible update and refuses (with its counterexample) one that is not,
//!   and `codira update check` re-checks a certificate with Z3 alone and
//!   rejects one whose libraries, queries, identity claims or migration
//!   obligations were tampered with.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use codira::{run_with_args, ExitStatus};
use codira_update::{check, CheckOptions, RejectionReason, UpdateCertificate};

fn run(args: &[&str]) -> ExitStatus {
    let args: Vec<OsString> = std::iter::once("codira")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    run_with_args(args).unwrap()
}

fn example(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/updates")
        .join(path)
}

/// Proves `old -> new` into a fresh directory; the exit status and the
/// certificate.
fn prove(old: &str, new: &str) -> (tempfile::TempDir, ExitStatus, UpdateCertificate) {
    let out = tempfile::tempdir().unwrap();
    let status = run(&[
        "update",
        "prove",
        example(old).to_str().unwrap(),
        example(new).to_str().unwrap(),
        "-o",
        out.path().to_str().unwrap(),
    ]);
    let text = std::fs::read_to_string(out.path().join("update.cert.json")).unwrap();
    (out, status, UpdateCertificate::from_json(&text).unwrap())
}

fn libraries(dir: &Path, certificate: &UpdateCertificate) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(dir.join("old").join(&certificate.header.old.file)).unwrap(),
        std::fs::read(dir.join("new").join(&certificate.header.new.file)).unwrap(),
    )
}

fn failures(certificate: &UpdateCertificate, old: &[u8], new: &[u8]) -> Vec<String> {
    check(certificate, old, new, &CheckOptions::default()).failures
}

#[test]
fn a_bug_fix_that_keeps_the_contract_is_certified_and_rechecked() {
    let (dir, status, certificate) = prove("rate_limiter/v1", "rate_limiter/v2");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    assert!(certificate.rejections.is_empty());
    // `refill` and `admits` are declared `refines`; `spend` is skipped by
    // its fingerprint; `whole_requests` was rewritten and is proven equal,
    // its loop coupled.
    for id in [
        "contract:refill:pre",
        "contract:refill:post",
        "contract:refill:body",
        "contract:admits:body",
        "equivalence:whole_requests",
        "equivalence:whole_requests:loop0",
    ] {
        assert!(certificate.obligation(id).is_some(), "missing {id}");
    }
    assert!(
        certificate
            .obligation("equivalence:spend")
            .unwrap()
            .identical
    );
    assert_eq!(certificate.level, 3);

    // The command line and the library agree.
    assert_eq!(
        run(&[
            "update",
            "check",
            dir.path().join("update.cert.json").to_str().unwrap()
        ]),
        ExitStatus::Success
    );
    let (old, new) = libraries(dir.path(), &certificate);
    let report = check(&certificate, &old, &new, &CheckOptions::default());
    assert!(report.passed(), "{report}");
    assert_eq!(
        report.code_checked, 8,
        "every function's code is bound in both libraries"
    );
    assert_eq!(report.identical, 1);

    // Another library is not the one certified.
    let mut other = new.clone();
    let last = other.len() - 1;
    other[last] ^= 1;
    assert!(failures(&certificate, &old, &other)
        .iter()
        .any(|f| f.contains("not the file this certificate was made for")));
}

#[test]
fn an_edited_query_or_identity_claim_is_rejected() {
    let (dir, _, certificate) = prove("rate_limiter/v1", "rate_limiter/v2");
    let (old, new) = libraries(dir.path(), &certificate);

    // A query whose goal was weakened, resealed so the body hash matches.
    let mut edited = certificate.clone();
    let obligation = edited
        .obligations
        .iter_mut()
        .find(|o| o.id == "equivalence:whole_requests")
        .unwrap();
    obligation.queries[0].smtlib2 =
        obligation.queries[0]
            .smtlib2
            .replacen("(assert", "(assert true)\n(assert", 1);
    edited.seal();
    assert!(!failures(&edited, &old, &new).is_empty());

    // An identity claim for a function whose fingerprint differs.
    let mut edited = certificate.clone();
    let obligation = edited
        .obligations
        .iter_mut()
        .find(|o| o.id == "equivalence:whole_requests")
        .unwrap();
    obligation.identical = true;
    obligation.queries.clear();
    obligation.query_sha256.clear();
    edited.seal();
    assert!(failures(&edited, &old, &new)
        .iter()
        .any(|f| f.contains("fingerprints differ")));

    // An identity claim that forgets a callee's equivalence.
    let mut edited = certificate.clone();
    edited
        .facts
        .functions
        .iter_mut()
        .find(|n| n.id == "spend")
        .unwrap()
        .calls
        .push("whole_requests".into());
    edited.seal();
    assert!(failures(&edited, &old, &new)
        .iter()
        .any(|f| f.contains("calls `whole_requests`")));
}

#[test]
fn a_patch_claimed_equal_that_is_not_is_refused_with_its_counterexample() {
    let (_dir, status, certificate) = prove("rate_limiter/v2", "rate_limiter/v3_offbyone");
    assert_eq!(status, ExitStatus::Error);
    let rejection = certificate
        .rejections
        .iter()
        .find(|r| r.subject == "refill")
        .expect("refill is refused");
    let RejectionReason::Refuted { counterexample } = &rejection.reason else {
        panic!("{rejection}")
    };
    assert!(
        counterexample.contains("the old version returns"),
        "{counterexample}"
    );
    // The certificate travels with its reason, and no checker admits it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("c.json"), certificate.to_json()).unwrap();
    assert!(!failures(&certificate, &[], &[]).is_empty());

    // The cosmetic change next to it is admitted.
    let (_dir, status, certificate) = prove("rate_limiter/v2", "rate_limiter/v4_cosmetic");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    assert_eq!(
        certificate.obligation("equivalence:refill").unwrap().level,
        1
    );
}

#[test]
fn an_undeclared_behaviour_change_is_refused() {
    // v1 -> v2 without its intent file: `refill` changed but is not named.
    let out = tempfile::tempdir().unwrap();
    let empty = out.path().join("empty.toml");
    std::fs::write(&empty, "").unwrap();
    let status = run(&[
        "update",
        "prove",
        example("rate_limiter/v1").to_str().unwrap(),
        example("rate_limiter/v2").to_str().unwrap(),
        "--intent",
        empty.to_str().unwrap(),
        "-o",
        out.path().join("o").to_str().unwrap(),
    ]);
    assert_eq!(status, ExitStatus::Error);
    let text = std::fs::read_to_string(out.path().join("o/update.cert.json")).unwrap();
    let certificate = UpdateCertificate::from_json(&text).unwrap();
    assert!(certificate
        .rejections
        .iter()
        .any(|r| r.subject == "refill" && matches!(r.reason, RejectionReason::Refuted { .. })));
}

#[test]
fn a_layout_change_is_certified_with_its_migration_and_heap_checks() {
    let (dir, status, certificate) = prove("ledger/v1", "ledger/v2");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    assert_eq!(certificate.changed_types, ["Account"]);
    assert!(certificate.obligation("migration:Account").is_some());
    let (old, new) = libraries(dir.path(), &certificate);
    let report = check(&certificate, &old, &new, &CheckOptions::default());
    assert!(report.passed(), "{report}");
    assert_eq!(report.heap_checks.len(), 1);
    assert_eq!(report.heap_checks[0].condition, "old.balance >= 0");
    // Functions touching `Account` must not be active at the swap.
    for f in ["open", "deposit"] {
        assert!(report.affected.contains(f), "{f}");
    }

    // A migration obligation that is not the checker's own query.
    let mut edited = certificate.clone();
    let obligation = edited
        .obligations
        .iter_mut()
        .find(|o| o.id == "migration:Account")
        .unwrap();
    obligation.queries[0].smtlib2 =
        "(declare-const x Bool)\n(assert true)\n(assert false)\n".into();
    obligation.query_sha256 = vec![codira_update::query_hash(&obligation.queries[0])];
    edited.seal();
    assert!(failures(&edited, &old, &new)
        .iter()
        .any(|f| f.contains("is not the query the layouts and the intent give")));

    // Recorded layouts that hide the narrowing are caught by the query.
    let mut edited = certificate.clone();
    edited.layouts.clear();
    edited.seal();
    assert!(failures(&edited, &old, &new)
        .iter()
        .any(|f| f.contains("records no layouts")));
}

#[test]
fn a_migration_that_cannot_establish_the_relation_is_refused() {
    let (_dir, status, certificate) = prove("ledger/v1", "ledger/v3_units");
    assert_eq!(status, ExitStatus::Error);
    let rejection = certificate
        .rejections
        .iter()
        .find(|r| r.subject == "Account")
        .expect("the migration is refused");
    assert!(
        rejection.to_string().contains("old.balance = "),
        "{rejection}"
    );
}
