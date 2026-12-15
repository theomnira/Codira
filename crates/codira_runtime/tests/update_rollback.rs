//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Rolling back a hot reload (`RuntimeBuilder::update_rollback`): after a
//!   swap that migrated live objects and ran new code on them, a rollback puts
//!   back the old code and every migrated object with its old layout and the
//!   contents it had at the swap, also across a collection; a commit makes the
//!   swap final, and the next swap commits the previous one.
use std::time::{Duration, Instant};

use codira_runtime::{RollbackError, StructRef};
use codira_test::CompileAndRunTestDriver;

/// `rollback_update`, retried while it is [`RollbackError::Busy`]: the
/// safepoint is process-wide, so another test's runtime running Codira code
/// in parallel holds it up (as `update_file` retries a reload).
fn rollback(driver: &mut CompileAndRunTestDriver) -> Result<usize, RollbackError> {
    let started = Instant::now();
    loop {
        match unsafe { driver.runtime.rollback_update() } {
            Err(RollbackError::Busy) if started.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => return other,
        }
    }
}

const V1: &str = r#"
    public class Account {
        balance: i32,
        id: i64,
    }

    public class Ledger {
        main: Account,
        count: i64,
    }

    public func open(id: i64) -> Ledger {
        Ledger { main: Account { balance: 100, id: id }, count: 1 }
    }

    public func version() -> i64 { 1 }
"#;

const V2: &str = r#"
    public class Account {
        @renamed(from: "balance")
        cents: i64,
        id: i64,
        frozen: bool,
    }

    public class Ledger {
        main: Account,
        count: i64,
    }

    public func open(id: i64) -> Ledger {
        Ledger { main: Account { cents: 0, id: id, frozen: false }, count: 1 }
    }

    public func spend(l: Ledger, amount: i64) {
        l.main.cents = l.main.cents - amount;
        l.main.frozen = true;
        l.count = l.count + 1;
    }

    public func version() -> i64 { 2 }
"#;

#[test]
fn a_rollback_restores_the_old_code_and_the_migrated_objects() {
    let mut driver =
        CompileAndRunTestDriver::new(V1, |builder| builder.update_rollback(true)).unwrap();
    let ledger: StructRef<'_> = driver.runtime.invoke("open", (7i64,)).unwrap();
    let ledger = ledger.root();
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 1);

    driver.update_file("mod.code", V2);
    assert!(driver.runtime.has_pending_rollback());
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);
    {
        let account: StructRef<'_> = ledger.as_ref(&driver.runtime).get("main").unwrap();
        assert_eq!(account.get::<i64>("cents").unwrap(), 100);
    }

    // The new code changes the migrated objects; a collection runs while
    // the old payloads are kept.
    let () = driver
        .runtime
        .invoke("spend", (ledger.as_ref(&driver.runtime), 30i64))
        .unwrap();
    driver.runtime.collect_blocking().unwrap();
    {
        let ledger = ledger.as_ref(&driver.runtime);
        let account: StructRef<'_> = ledger.get("main").unwrap();
        assert_eq!(account.get::<i64>("cents").unwrap(), 70);
        assert!(account.get::<bool>("frozen").unwrap());
        assert_eq!(ledger.get::<i64>("count").unwrap(), 2);
    }

    let restored = rollback(&mut driver).unwrap();
    assert!(restored >= 1, "the migrated account is restored");
    assert!(!driver.runtime.has_pending_rollback());
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 1);
    assert!(driver.runtime.get_function_definition("spend").is_none());
    let ledger = ledger.as_ref(&driver.runtime);
    let account: StructRef<'_> = ledger.get("main").unwrap();
    // The account is the old object again, with its old layout and the
    // value it had at the swap.
    assert_eq!(account.get::<i32>("balance").unwrap(), 100);
    assert_eq!(account.get::<i64>("id").unwrap(), 7);
    assert!(account.get::<i64>("cents").is_err());
    // `Ledger`'s layout did not change: it keeps what the new code did.
    assert_eq!(ledger.get::<i64>("count").unwrap(), 2);

    // The heap is consistent afterwards.
    driver.runtime.collect_blocking().unwrap();
    let account: StructRef<'_> = ledger.get("main").unwrap();
    assert_eq!(account.get::<i32>("balance").unwrap(), 100);
}

#[test]
fn a_commit_makes_the_swap_final() {
    let mut driver =
        CompileAndRunTestDriver::new(V1, |builder| builder.update_rollback(true)).unwrap();
    let ledger: StructRef<'_> = driver.runtime.invoke("open", (8i64,)).unwrap();
    let ledger = ledger.root();
    driver.update_file("mod.code", V2);
    driver.runtime.commit_update();
    assert!(!driver.runtime.has_pending_rollback());
    assert_eq!(rollback(&mut driver), Err(RollbackError::NothingPending));
    driver.runtime.collect_blocking().unwrap();
    let account: StructRef<'_> = ledger.as_ref(&driver.runtime).get("main").unwrap();
    assert_eq!(account.get::<i64>("cents").unwrap(), 100);
}

#[test]
fn a_commit_is_final_while_another_thread_runs_codira_code() {
    // The safepoint is process-wide: a thread of any runtime inside Codira
    // code (here one parked in a blocking region, as another test's runtime
    // can be) keeps the world from being stopped exclusively. The commit
    // must still be final at once; only the release waits.
    let mut driver =
        CompileAndRunTestDriver::new(V1, |builder| builder.update_rollback(true)).unwrap();
    let ledger: StructRef<'_> = driver.runtime.invoke("open", (11i64,)).unwrap();
    let ledger = ledger.root();
    driver.update_file("mod.code", V2);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (leave_tx, leave_rx) = std::sync::mpsc::channel::<()>();
    let other = std::thread::spawn(move || {
        let _guard = codira_memory::gc::safepoint::enter();
        codira_memory::gc::safepoint::blocking(|| {
            entered_tx.send(()).unwrap();
            leave_rx.recv().unwrap();
        });
    });
    entered_rx.recv().unwrap();

    driver.runtime.commit_update();
    assert!(!driver.runtime.has_pending_rollback());
    // Not `rollback`: with the other thread parked inside Codira code the
    // attempt would be busy; a committed swap is not pending either way.
    assert_eq!(
        unsafe { driver.runtime.rollback_update() },
        Err(RollbackError::NothingPending)
    );

    leave_tx.send(()).unwrap();
    other.join().unwrap();
    // Now the release can run; the migrated data is the new version's.
    driver.runtime.commit_update();
    driver.runtime.collect_blocking().unwrap();
    let account: StructRef<'_> = ledger.as_ref(&driver.runtime).get("main").unwrap();
    assert_eq!(account.get::<i64>("cents").unwrap(), 100);
}

#[test]
fn the_next_swap_commits_the_previous_one() {
    let mut driver =
        CompileAndRunTestDriver::new(V1, |builder| builder.update_rollback(true)).unwrap();
    let ledger: StructRef<'_> = driver.runtime.invoke("open", (9i64,)).unwrap();
    let ledger = ledger.root();
    driver.update_file("mod.code", V2);
    let v3 = V2.replace(
        "public func version() -> i64 { 2 }",
        "public func version() -> i64 { 3 }",
    );
    driver.update_file("mod.code", &v3);
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 3);
    // Rolling back now returns to version 2, not 1.
    rollback(&mut driver).unwrap();
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);
    let account: StructRef<'_> = ledger.as_ref(&driver.runtime).get("main").unwrap();
    assert_eq!(account.get::<i64>("cents").unwrap(), 100);
}

#[test]
fn without_the_option_nothing_is_kept() {
    let mut driver = CompileAndRunTestDriver::new(V1, |builder| builder).unwrap();
    driver.update_file("mod.code", V2);
    assert!(!driver.runtime.has_pending_rollback());
    assert_eq!(rollback(&mut driver), Err(RollbackError::NothingPending));
}

#[test]
fn a_rollback_is_refused_while_objects_of_a_new_layout_are_reachable() {
    let v2 = V2.replace(
        "public func version() -> i64 { 2 }",
        r#"public func version() -> i64 { 2 }

    public func replace_account(l: Ledger) {
        l.main = Account { cents: 5, id: 99, frozen: true };
    }

    public func ledger_of(id: i64) -> Ledger { open(id) }"#,
    );
    let mut driver =
        CompileAndRunTestDriver::new(V1, |builder| builder.update_rollback(true)).unwrap();
    let ledger: StructRef<'_> = driver.runtime.invoke("open", (10i64,)).unwrap();
    let ledger = ledger.root();
    driver.update_file("mod.code", &v2);

    // A `Ledger` (unchanged layout) created by the new code: after a
    // rollback it must carry the old version's type again.
    let fresh: StructRef<'_> = driver.runtime.invoke("ledger_of", (11i64,)).unwrap();
    let fresh = fresh.root();

    // The new code stores an `Account` of the new layout in the old ledger.
    let () = driver
        .runtime
        .invoke("replace_account", (ledger.as_ref(&driver.runtime),))
        .unwrap();
    let refused = rollback(&mut driver).unwrap_err();
    assert!(
        matches!(&refused, RollbackError::Refused(why) if why.contains("new layout")),
        "{refused}"
    );
    // Nothing changed: still the new version, still pending.
    assert!(driver.runtime.has_pending_rollback());
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);

    // The ledger still holds the new-layout account, so a retry is refused
    // too; committing is the way forward.
    assert!(matches!(
        rollback(&mut driver),
        Err(RollbackError::Refused(_))
    ));
    drop(fresh);
    driver.runtime.commit_update();
    assert!(!driver.runtime.has_pending_rollback());
}

#[test]
fn objects_of_unchanged_types_created_by_the_new_code_survive_a_rollback() {
    let v2 = V2.replace(
        "public func version() -> i64 { 2 }",
        "public func version() -> i64 { 2 }\n    public func counter(n: i64) -> Counter { Counter { n: n } }",
    ) + "\n    public class Counter { n: i64 }\n";
    let v1 = format!("{V1}\n    public class Counter {{ n: i64 }}\n");
    let mut driver =
        CompileAndRunTestDriver::new(&v1, |builder| builder.update_rollback(true)).unwrap();
    driver.update_file("mod.code", &v2);
    let counter: StructRef<'_> = driver.runtime.invoke("counter", (41i64,)).unwrap();
    let counter = counter.root();
    rollback(&mut driver).unwrap();
    driver.runtime.collect_blocking().unwrap();
    assert_eq!(counter.as_ref(&driver.runtime).get::<i64>("n").unwrap(), 41);
    // The object is of the type the restored code knows.
    let ty = driver.runtime.get_type_info_by_name("Counter").unwrap();
    assert_eq!(counter.as_ref(&driver.runtime).type_info(), ty);
}
