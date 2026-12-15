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
fn a_heap_refactor_is_certified_and_a_changed_write_refused() {
    // `deposit` writes a field of its argument; the equivalence compares
    // the balance it leaves as well as its result.
    let (dir, status, certificate) = prove("ledger/v1", "ledger/v4_refactor");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    assert!(certificate.obligation("equivalence:deposit").is_some());
    let (old, new) = libraries(dir.path(), &certificate);
    assert!(failures(&certificate, &old, &new).is_empty());

    let (_dir, status, certificate) = prove("ledger/v1", "ledger/v5_bonus");
    assert_eq!(status, ExitStatus::Error);
    let rejection = certificate
        .rejections
        .iter()
        .find(|r| r.subject == "deposit")
        .expect("deposit is refused");
    let RejectionReason::Refuted { counterexample } = &rejection.reason else {
        panic!("{rejection}")
    };
    assert!(
        counterexample.contains("different values in `Account.balance:i32`"),
        "{counterexample}"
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
    // `open` is not named in the intent: it is proven equal under the
    // declared relation, and that proof rests on the migration obligation.
    let open = certificate
        .obligation("equivalence:open")
        .expect("open is proven");
    assert!(open.assumes.contains(&"migration:Account".to_string()));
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

// ---- the runtime gate
// ---------------------------------------------------------

use std::time::{Duration, Instant};

use codira_runtime::{Runtime, StructRef, UpdatePolicy};

/// A directory a process runs a library from, and the runtime running it
/// under the certificate policy.
struct Deployed {
    dir: tempfile::TempDir,
    runtime: Runtime,
}

impl Deployed {
    fn start(library: &Path) -> Deployed {
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(library, dir.path().join("mod.codiralib")).unwrap();
        let runtime = unsafe {
            Runtime::builder(dir.path().join("mod.codiralib"))
                .update_policy(UpdatePolicy::RequireCertificate)
                .finish()
                .unwrap()
        };
        Deployed { dir, runtime }
    }

    /// Puts `library` (and `certificate`, if any) in place of the running
    /// library as the compiler does -- under the lockfile, the certificate
    /// first, the library renamed in, then the lockfile released -- and
    /// waits until the runtime has decided. `Ok` when it swapped,
    /// `Err(reasons)` when it refused.
    fn deploy(&mut self, library: &Path, certificate: Option<&Path>) -> Result<(), Vec<String>> {
        let decided = self.runtime.update_decisions();
        let lock = self.dir.path().join(codira_project::LOCKFILE_NAME);
        std::fs::write(&lock, b"").unwrap();
        let target = self.dir.path().join("mod.codiralib");
        let sidecar = codira_runtime::update_certificate_path(&target);
        let _ = std::fs::remove_file(&sidecar);
        if let Some(certificate) = certificate {
            std::fs::copy(certificate, &sidecar).unwrap();
        }
        let staged = target.with_extension(codira_abi::OUTPUT_TEMP_EXTENSION);
        std::fs::copy(library, &staged).unwrap();
        std::fs::rename(&staged, &target).unwrap();
        std::fs::remove_file(&lock).unwrap();
        let started = Instant::now();
        loop {
            let swapped = unsafe { self.runtime.update() };
            if self.runtime.update_decisions() > decided {
                assert_eq!(swapped, self.runtime.last_update_refusal().is_none());
                return match self.runtime.last_update_refusal() {
                    None => Ok(()),
                    Some(reasons) => Err(reasons.to_vec()),
                };
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the runtime neither swapped nor refused"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn the_runtime_swaps_only_a_certified_update() {
    let (fix, status, _) = prove("rate_limiter/v1", "rate_limiter/v2");
    assert_eq!(status, ExitStatus::Success);
    let (cosmetic, status, _) = prove("rate_limiter/v2", "rate_limiter/v4_cosmetic");
    assert_eq!(status, ExitStatus::Success);
    let old_lib = fix.path().join("old/mod.codiralib");
    let new_lib = fix.path().join("new/mod.codiralib");
    let certificate = fix.path().join("update.cert.json");

    let mut process = Deployed::start(&old_lib);
    // The bug: 65536 * 65536 wraps to 0, so a long-idle client gets nothing.
    let refill = |runtime: &Runtime| -> i32 {
        runtime
            .invoke("refill", (0i32, 65536i32, 65536i32, 1000i32))
            .unwrap()
    };
    assert_eq!(refill(&process.runtime), 0);

    // No certificate: refused, still the old code.
    let reasons = process.deploy(&new_lib, None).unwrap_err();
    assert!(reasons[0].contains("no update certificate"), "{reasons:?}");
    assert_eq!(refill(&process.runtime), 0);

    // A valid certificate for another update (v2 -> v4): the running
    // library is not its old library.
    let reasons = process
        .deploy(
            &cosmetic.path().join("new/mod.codiralib"),
            Some(&cosmetic.path().join("update.cert.json")),
        )
        .unwrap_err();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("not the file this certificate was made for")),
        "{reasons:?}"
    );
    assert_eq!(refill(&process.runtime), 0);

    // The certified fix is swapped in, and then the next update is checked
    // against it: v2 -> v4 is now admissible.
    process.deploy(&new_lib, Some(&certificate)).unwrap();
    assert_eq!(process.runtime.last_update_refusal(), None);
    assert_eq!(refill(&process.runtime), 1000);
    process
        .deploy(
            &cosmetic.path().join("new/mod.codiralib"),
            Some(&cosmetic.path().join("update.cert.json")),
        )
        .unwrap();
    assert_eq!(refill(&process.runtime), 1000);
}

#[test]
fn the_runtime_checks_the_migration_premise_on_the_live_heap() {
    let (dir, status, _) = prove("ledger/v1", "ledger/v2");
    assert_eq!(status, ExitStatus::Success);
    let old_lib = dir.path().join("old/mod.codiralib");
    let new_lib = dir.path().join("new/mod.codiralib");
    let certificate = dir.path().join("update.cert.json");

    // A balance that wrapped negative breaks the declared old invariant
    // `old.balance >= 0`: the update is refused, the heap left alone.
    let mut process = Deployed::start(&old_lib);
    let account: StructRef<'_> = process.runtime.invoke("open", (7i64,)).unwrap();
    let account = account.root();
    for _ in 0..2 {
        let () = process
            .runtime
            .invoke(
                "deposit",
                (account.as_ref(&process.runtime), 2_000_000_000i32),
            )
            .unwrap();
    }
    assert!(
        account
            .as_ref(&process.runtime)
            .get::<i32>("balance")
            .unwrap()
            < 0
    );
    let reasons = process.deploy(&new_lib, Some(&certificate)).unwrap_err();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("does not satisfy `old.balance >= 0`")),
        "{reasons:?}"
    );
    assert!(account
        .as_ref(&process.runtime)
        .get::<i32>("balance")
        .is_ok());

    // With every live account satisfying it, the swap happens and the
    // migrated value is the old one, as the certificate's relation says.
    let mut process = Deployed::start(&old_lib);
    let account: StructRef<'_> = process.runtime.invoke("open", (8i64,)).unwrap();
    let account = account.root();
    let () = process
        .runtime
        .invoke("deposit", (account.as_ref(&process.runtime), 1_234i32))
        .unwrap();
    process.deploy(&new_lib, Some(&certificate)).unwrap();
    let account = account.as_ref(&process.runtime);
    assert_eq!(account.get::<i64>("cents").unwrap(), 1_234);
    assert_eq!(account.get::<i64>("id").unwrap(), 8);
    assert!(!account.get::<bool>("frozen").unwrap());
}
