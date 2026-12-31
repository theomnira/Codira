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
fn a_certificate_records_its_prover_revision_and_a_host_can_require_one() {
    let (dir, _, certificate) = prove("rate_limiter/v1", "rate_limiter/v2");
    assert_eq!(
        certificate.header.prover_revision,
        codira_update::PROVER_REVISION
    );
    let (old, new) = libraries(dir.path(), &certificate);
    let report = check(&certificate, &old, &new, &CheckOptions::default());
    assert!(report.passed(), "{report}");
    assert_eq!(report.prover_revision, codira_update::PROVER_REVISION);
    assert!(report.to_string().contains("prover revision"), "{report}");
    assert!(!report.notes.iter().any(|n| n.contains("warning")));
    let above = CheckOptions {
        min_prover_revision: codira_update::PROVER_REVISION + 1,
        ..CheckOptions::default()
    };
    assert!(failures(&certificate, &old, &new)
        .iter()
        .all(|f| !f.contains("prover revision")));
    assert!(check(&certificate, &old, &new, &above)
        .failures
        .iter()
        .any(|f| f.contains("below the required")));

    // A certificate older than the field: it reads as revision 0, its body
    // hash still holds (the field is not written at 0), and the check warns.
    let mut older = certificate.clone();
    older.header.prover_revision = 0;
    older.seal();
    let text = older.to_json();
    assert!(!text.contains("prover_revision"));
    let older = UpdateCertificate::from_json(&text).unwrap();
    let report = check(&older, &old, &new, &CheckOptions::default());
    assert!(report.passed(), "{report}");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("warning") && n.contains("prover revision 0")),
        "{report}"
    );
    let current = CheckOptions {
        min_prover_revision: codira_update::PROVER_REVISION,
        ..CheckOptions::default()
    };
    assert!(!check(&older, &old, &new, &current).passed());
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
fn a_heap_writer_refines_within_its_frame_and_is_refused_beyond_it() {
    // v6 -> v7: `deposit` accepts more and writes what it wrote before.
    let (dir, status, certificate) = prove("ledger/v6_audited", "ledger/v7_audited_wider");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    for id in [
        "contract:deposit:pre",
        "contract:deposit:post",
        "contract:deposit:body",
    ] {
        assert!(certificate.obligation(id).is_some(), "missing {id}");
    }
    let (old, new) = libraries(dir.path(), &certificate);
    let report = check(&certificate, &old, &new, &CheckOptions::default());
    assert!(report.passed(), "{report}");

    // v6 -> v8: it also writes the account's id.
    let (_dir, status, certificate) = prove("ledger/v6_audited", "ledger/v8_audited_leak");
    assert_eq!(status, ExitStatus::Error);
    let rejection = certificate
        .rejections
        .iter()
        .find(|r| r.subject == "deposit")
        .expect("deposit is refused");
    assert!(
        rejection.to_string().contains("`Account.id` of `a`"),
        "{rejection}"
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

use codira_runtime::{Probation, Runtime, StructRef, UpdatePolicy};

/// A directory a process runs a library from, and the runtime running it
/// under the certificate policy.
struct Deployed {
    dir: tempfile::TempDir,
    runtime: Runtime,
}

impl Deployed {
    fn start(library: &Path) -> Deployed {
        Deployed::start_with(library, None)
    }

    /// As `start`, with every swap put on `probation`.
    fn start_with(library: &Path, probation: Option<Probation>) -> Deployed {
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(library, dir.path().join("mod.codiralib")).unwrap();
        let runtime = unsafe {
            let builder = Runtime::builder(dir.path().join("mod.codiralib"))
                .update_policy(UpdatePolicy::RequireCertificate);
            match probation {
                Some(window) => builder.update_probation(window),
                None => builder,
            }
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

/// Panics, naming where they differ, unless `a` and `b` hold the same bytes.
fn assert_same_bytes(a: &Path, b: &Path) {
    let (left, right) = (std::fs::read(a).unwrap(), std::fs::read(b).unwrap());
    if left == right {
        return;
    }
    let shown = |bytes: &[u8], at: usize| {
        let end = (at + 64).min(bytes.len());
        bytes[at.saturating_sub(128)..end]
            .iter()
            .map(|&b| if b.is_ascii_graphic() { b as char } else { '.' })
            .collect::<String>()
    };
    let mut ranges = Vec::new();
    let mut at = 0;
    let len = left.len().min(right.len());
    while at < len && ranges.len() < 8 {
        if left[at] != right[at] {
            let start = at;
            while at < len && left[at] != right[at] {
                at += 1;
            }
            ranges.push(format!(
                "{start:#x}..{at:#x}: {:?} / {:?}",
                shown(&left, start),
                shown(&right, start)
            ));
        }
        at += 1;
    }
    panic!(
        "two builds of the same program differ ({} and {} bytes):\n{}",
        left.len(),
        right.len(),
        ranges.join("\n")
    );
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
    // The second update starts from the library the first one built: v2 is
    // built twice, in two directories, and the certificate names it by its
    // hash, so the two builds have to be the same bytes.
    assert_same_bytes(&new_lib, &cosmetic.path().join("old/mod.codiralib"));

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

    // A host that asks for a newer prover than the one that wrote the
    // certificate refuses it.
    process
        .runtime
        .set_update_min_prover_revision(codira_update::PROVER_REVISION + 1);
    let reasons = process.deploy(&new_lib, Some(&certificate)).unwrap_err();
    assert!(
        reasons.iter().any(|r| r.contains("prover revision")),
        "{reasons:?}"
    );
    assert_eq!(refill(&process.runtime), 0);
    process
        .runtime
        .set_update_min_prover_revision(codira_update::PROVER_REVISION);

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

// ---- probation: automatic rollback on a fault
// ------------------------------------

/// The probation case study: `scale` is replaced (and faults on 0 in the
/// new version), `ratio` is proven unchanged by identity (and faults on 0
/// in both), `version` is 1 then 2.
fn probation_update() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let (dir, status, certificate) = prove("probation/v1", "probation/v2");
    assert_eq!(status, ExitStatus::Success, "{:?}", certificate.rejections);
    let old = dir.path().join("old/mod.codiralib");
    let new = dir.path().join("new/mod.codiralib");
    let cert = dir.path().join("update.cert.json");
    (dir, old, new, cert)
}

fn on_probation(window: Probation) -> (tempfile::TempDir, Deployed) {
    let (dir, old, new, cert) = probation_update();
    let mut process = Deployed::start_with(&old, Some(window));
    assert_eq!(process.runtime.invoke::<i64, _>("version", ()).unwrap(), 1);
    process.deploy(&new, Some(&cert)).unwrap();
    assert!(process.runtime.on_probation());
    assert_eq!(process.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);
    (dir, process)
}

/// Settles the window: what the host's regular `update` poll does.
fn poll(process: &mut Deployed) {
    let started = Instant::now();
    while process.runtime.on_probation() {
        unsafe { process.runtime.update() };
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the window never settled"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_fault_in_replaced_code_during_the_window_rolls_the_update_back() {
    let (_dir, mut process) = on_probation(Probation::Calls(10));
    assert_eq!(
        process.runtime.invoke::<i64, _>("scale", (3i64,)).unwrap(),
        8
    );

    // The new `scale` divides by its argument: the call fails, as a fault,
    // and is not retried.
    let err = process
        .runtime
        .invoke::<i64, _>("scale", (0i64,))
        .unwrap_err();
    let fault = err.fault().expect("a fault").clone();
    assert_eq!(fault.function, "scale");
    assert!(
        fault.report.contains("attempt to divide by zero"),
        "{fault:?}"
    );
    // Until the rollback, no call starts on the faulty code.
    let refused = process.runtime.invoke::<i64, _>("version", ()).unwrap_err();
    assert!(refused.fault().is_none() && refused.to_string().contains("refused"));

    // The host's next update rolls it back: the next call runs the old code.
    poll(&mut process);
    assert_eq!(process.runtime.fault_rollbacks(), 1);
    assert_eq!(process.runtime.last_fault(), Some(&fault));
    assert!(!process.runtime.has_pending_rollback());
    assert_eq!(process.runtime.invoke::<i64, _>("version", ()).unwrap(), 1);
    assert_eq!(
        process.runtime.invoke::<i64, _>("scale", (0i64,)).unwrap(),
        0
    );
    assert_eq!(
        process.runtime.invoke::<i64, _>("scale", (3i64,)).unwrap(),
        6
    );
}

#[test]
fn a_window_without_a_fault_commits_the_update() {
    let (_dir, mut process) = on_probation(Probation::Calls(2));
    assert_eq!(
        process.runtime.invoke::<i64, _>("scale", (1i64,)).unwrap(),
        4
    );
    assert_eq!(
        process.runtime.invoke::<i64, _>("scale", (2i64,)).unwrap(),
        4
    );
    poll(&mut process);
    assert!(!process.runtime.has_pending_rollback());
    assert_eq!(process.runtime.fault_rollbacks(), 0);
    assert_eq!(process.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);
}

/// Runs `scenario` of this test file in a child process (a panic that no
/// window takes ends the process); its exit status and standard error.
#[cfg(unix)]
fn in_child(test: &str, scenario: &str) -> (Option<i32>, String) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("CODIRA_PROBATION_SCENARIO", scenario)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(unix)]
fn child_scenario() -> Option<String> {
    std::env::var("CODIRA_PROBATION_SCENARIO").ok()
}

#[cfg(unix)]
#[test]
fn a_fault_after_the_window_ends_the_process_without_a_rollback() {
    if child_scenario().is_some() {
        let (_dir, mut process) = on_probation(Probation::Calls(1));
        assert_eq!(
            process.runtime.invoke::<i64, _>("scale", (1i64,)).unwrap(),
            4
        );
        poll(&mut process);
        assert!(!process.runtime.has_pending_rollback(), "committed");
        eprintln!("committed; calling scale(0)");
        let _ = process.runtime.invoke::<i64, _>("scale", (0i64,));
        // Taken (wrongly): the call returned. A distinct status.
        std::process::exit(3);
    }
    let (code, stderr) = in_child(
        "a_fault_after_the_window_ends_the_process_without_a_rollback",
        "after",
    );
    assert_eq!(code, Some(101), "{stderr}");
    assert!(stderr.contains("committed; calling scale(0)"), "{stderr}");
    assert!(stderr.contains("attempt to divide by zero"), "{stderr}");
    assert!(!stderr.contains("rolled back"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_fault_in_code_the_update_did_not_replace_is_not_rolled_back() {
    if child_scenario().is_some() {
        let (_dir, process) = on_probation(Probation::Calls(10));
        // `ratio` is the same in both versions (proven by identity): its
        // panic is the old program's too, and it ends the process.
        eprintln!("on probation; calling ratio(0)");
        let _ = process.runtime.invoke::<i64, _>("ratio", (0i64,));
        // Taken (wrongly): the call returned. A distinct status.
        std::process::exit(3);
    }
    let (code, stderr) = in_child(
        "a_fault_in_code_the_update_did_not_replace_is_not_rolled_back",
        "untouched",
    );
    assert_eq!(code, Some(101), "{stderr}");
    assert!(
        stderr.contains("on probation; calling ratio(0)"),
        "{stderr}"
    );
    assert!(stderr.contains("attempt to divide by zero"), "{stderr}");
    assert!(!stderr.contains("rolled back"), "{stderr}");
}

/// Proves one one-file package against another; the exit status and why it
/// was refused.
fn prove_texts(old: &str, new: &str) -> (ExitStatus, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [("old", old), ("new", new)] {
        let package = dir.path().join(name);
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(
            package.join("codira.toml"),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(package.join("src/mod.code"), text).unwrap();
    }
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    let status = run(&[
        "update",
        "prove",
        &path("old"),
        &path("new"),
        "-o",
        &path("out"),
    ]);
    let text = std::fs::read_to_string(dir.path().join("out/update.cert.json")).unwrap();
    let certificate = UpdateCertificate::from_json(&text).unwrap();
    let why = certificate
        .rejections
        .iter()
        .map(|r| format!("{}: {:?}", r.subject, r.reason))
        .collect();
    (status, why)
}

#[test]
fn a_changed_constant_changes_the_functions_that_read_it() {
    let text = "let REFUSED: i64 = 0 - 1;\n\
                public func f(age: i64) -> i64 { if age < 18 { REFUSED } else { age } }\n\
                public func g(age: i64) -> i64 { age }\n";
    let (status, why) = prove_texts(text, &text.replace("0 - 1", "0 - 2"));
    assert_eq!(status, ExitStatus::Error);
    assert!(why.len() == 1 && why[0].starts_with('f'), "{why:?}");
    // The same value spelled another way, in a body written another way.
    let turned = text.replace("0 - 1", "2 - 3").replace(
        "if age < 18 { REFUSED } else { age }",
        "if age >= 18 { age } else { REFUSED }",
    );
    let (status, why) = prove_texts(text, &turned);
    assert_eq!(status, ExitStatus::Success, "{why:?}");
}

#[test]
fn a_changed_lazy_constant_changes_the_functions_that_read_it() {
    let text = "func make() -> i64 { let mut a = 1; while a < 30 { a = a * 2; } a }\n\
                let START: i64 = make();\npublic func f() -> i64 { START }\n";
    let (status, why) = prove_texts(text, &text.replace("a < 30", "a < 90"));
    assert_eq!(status, ExitStatus::Error);
    assert!(why.iter().any(|w| w.starts_with('f')), "{why:?}");
}

#[test]
fn an_enum_whose_variants_changed_is_refused() {
    let text = "public enum Kind { Low, High }\npublic func low() -> Kind { Kind.Low }\n";
    assert_eq!(prove_texts(text, text).0, ExitStatus::Success);
    let (status, why) = prove_texts(text, &text.replace("Low, High }", "High, Low }"));
    assert_eq!(status, ExitStatus::Error);
    assert!(
        why.iter()
            .any(|w| w.starts_with("Kind") && w.contains("variants")),
        "{why:?}"
    );
}
