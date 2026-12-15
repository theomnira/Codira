//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - What a probation fault's jump leaves behind (see the `probation` module):
//!   a task scope the faulting call opened is cancelled and joined (its running
//!   task finishes, so the rollback can stop the world), a transaction it began
//!   is aborted (its database can be closed), and the collector's view of the
//!   thread is put back (a collection after the fault scans no abandoned
//!   frame). An ungated swap with a probation window: every function of the
//!   reloaded library counts as replaced.

#![cfg(unix)]

use std::time::{Duration, Instant};

use codira_runtime::Probation;
use codira_test::CompileAndRunTestDriver;

/// Version 1, and the faulting version 2: `{dir}` is a directory for the
/// database.
const V1: &str = r#"
    extern "C" {
        func codira_db_open(path_addr: usize, path_len: usize, fsync: u32, checkpoint_wal_bytes: i64) -> i64;
        func codira_db_begin(db: i64) -> i64;
        func codira_db_close(db: i64) -> i32;
        func codira_time_sleep_ns(nanos: u64);
    }

    extern func nested_callback() -> i64;

    extern "codira-intrinsic" {
        func str_data(s: str) -> usize;
        func str_len(s: str) -> usize;
    }

    public class Cell { n: i64 }

    public func version() -> i64 { 1 }

    public func open_db() -> i64 {
        let dir = "{dir}";
        codira_db_open(str_data(dir), str_len(dir), 0, 0)
    }

    public func close_db(db: i64) -> i64 {
        codira_db_close(db) as i64
    }

    public func with_txn(db: i64, x: i64) -> i64 { x }

    public func with_task(x: i64) -> i64 { x }

    public func with_objects(x: i64) -> i64 { x }

    public func boom(x: i64) -> i64 { x }

    public func through_host() -> i64 { nested_callback() }
"#;

fn v2() -> String {
    V1.replace(
        "public func version() -> i64 { 1 }",
        "public func version() -> i64 { 2 }",
    )
    .replace(
        "public func with_txn(db: i64, x: i64) -> i64 { x }",
        "public func with_txn(db: i64, x: i64) -> i64 {
                let txn = codira_db_begin(db);
                txn * 0 + 100 / x
            }",
    )
    .replace(
        "public func with_task(x: i64) -> i64 { x }",
        "func wait_for_cancel() {
                while !cancelled() {
                    codira_time_sleep_ns(100000u64);
                }
            }

            public func with_task(x: i64) -> i64 {
                scope {
                    spawn wait_for_cancel();
                    100 / x
                }
            }",
    )
    .replace(
        "public func boom(x: i64) -> i64 { x }",
        "public func boom(x: i64) -> i64 { 100 / x }",
    )
    .replace(
        "public func with_objects(x: i64) -> i64 { x }",
        "func ratio(x: i64) -> i64 {
                let scratch = Cell { n: x };
                scratch.n * 0 + 100 / x
            }

            // `a` is live across the call that faults: the frame links a
            // record into the chain the collector walks.
            public func with_objects(x: i64) -> i64 {
                let a = Cell { n: x };
                let b = Cell { n: ratio(x) };
                a.n + b.n
            }",
    )
}

fn source(text: &str, dir: &std::path::Path) -> String {
    text.replace("{dir}", dir.join("store").to_str().unwrap())
}

/// Starts on version 1, swaps in version 2 on probation.
fn on_probation(dir: &std::path::Path) -> CompileAndRunTestDriver {
    let mut driver = CompileAndRunTestDriver::new(&source(V1, dir), |builder| {
        builder
            .update_probation(Probation::Calls(100))
            .insert_fn("nested_callback", nested_callback as extern "C" fn() -> i64)
    })
    .unwrap();
    driver.update_file("mod.code", &source(&v2(), dir));
    assert!(driver.runtime.on_probation());
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 2);
    driver
}

/// Polls `update` until the window settled (the host's regular poll).
fn settle(driver: &mut CompileAndRunTestDriver) {
    let started = Instant::now();
    while driver.runtime.on_probation() {
        unsafe { driver.runtime.update() };
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the rollback never ran: a thread is still inside Codira code"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_task_scope_the_faulting_call_opened_is_cancelled_and_joined() {
    let dir = tempfile::tempdir().unwrap();
    let mut driver = on_probation(dir.path());
    // The task waits until it is cancelled; the call faults inside the
    // scope. Unless the scope is ended before the jump, the task keeps a
    // worker inside Codira code forever and the rollback never runs.
    let err = driver
        .runtime
        .invoke::<i64, _>("with_task", (0i64,))
        .unwrap_err();
    assert_eq!(err.fault().unwrap().function, "with_task");
    settle(&mut driver);
    assert_eq!(driver.runtime.fault_rollbacks(), 1);
    assert_eq!(driver.runtime.invoke::<i64, _>("version", ()).unwrap(), 1);
}

#[test]
fn a_transaction_the_faulting_call_began_is_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let mut driver = on_probation(dir.path());
    let db: i64 = driver.runtime.invoke("open_db", ()).unwrap();
    assert!(db > 0);
    let err = driver
        .runtime
        .invoke::<i64, _>("with_txn", (db, 0i64))
        .unwrap_err();
    assert!(err.fault().is_some());
    settle(&mut driver);
    // With the transaction still open the database could not be closed
    // (DB_ERR_BUSY, -11).
    assert_eq!(
        driver.runtime.invoke::<i64, _>("close_db", (db,)).unwrap(),
        0
    );
}

#[test]
fn a_collection_after_a_fault_scans_no_abandoned_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut driver = on_probation(dir.path());
    for _ in 0..20 {
        assert_eq!(
            driver
                .runtime
                .invoke::<i64, _>("with_objects", (1i64,))
                .unwrap(),
            101
        );
    }
    // The head of this thread's frame-record chain, which the collector
    // walks: the faulting call linked records into it and never unlinked
    // them; the jump must put the head back.
    let chain = || unsafe { *codira_memory::gc::frames::codira_gc_chain_slot() } as usize;
    let before = chain();
    let err = driver
        .runtime
        .invoke::<i64, _>("with_objects", (0i64,))
        .unwrap_err();
    assert!(err.fault().is_some());
    assert_eq!(
        chain(),
        before,
        "the chain head points into the abandoned frames"
    );
    // The frame-record chain and the mutator state are the ones from
    // before the call: a collection now (and after the rollback) walks
    // only live frames.
    driver.runtime.collect_blocking().unwrap();
    settle(&mut driver);
    driver.runtime.collect_blocking().unwrap();
    assert_eq!(
        driver
            .runtime
            .invoke::<i64, _>("with_objects", (0i64,))
            .unwrap(),
        0
    );
}

/// The function `nested_callback` calls: the new `boom`.
static BOOM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A host function that calls back into Codira code the way the runtime's
/// task runner does: under a mutator guard of its own. A panic below it
/// has a Rust frame between it and the probation guard.
extern "C" fn nested_callback() -> i64 {
    let _guard = codira_memory::gc::safepoint::enter();
    let boom = BOOM.load(std::sync::atomic::Ordering::SeqCst);
    // Safety: the address of the Codira function `boom(i64) -> i64`.
    let boom: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(boom) };
    boom(0)
}

#[test]
fn a_panic_under_a_rust_callback_is_not_taken() {
    if std::env::var("CODIRA_PROBATION_SCENARIO").is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let driver = on_probation(dir.path());
        let boom = driver
            .runtime
            .get_function_definition("boom")
            .unwrap()
            .fn_ptr;
        BOOM.store(boom as usize, std::sync::atomic::Ordering::SeqCst);
        eprintln!("calling boom(0) under a callback");
        let _ = driver.runtime.invoke::<i64, _>("through_host", ());
        // Taken (wrongly): the call returned. A distinct status.
        std::process::exit(3);
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "a_panic_under_a_rust_callback_is_not_taken",
            "--exact",
            "--nocapture",
        ])
        .env("CODIRA_PROBATION_SCENARIO", "callback")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // `boom` is replaced code and the call is in the window, but a Rust
    // frame holding a mutator guard lies between the guard and the panic:
    // the panic ends the process, as without probation.
    // 101 is the panic's own exit; 3 would mean the call returned.
    assert_eq!(out.status.code(), Some(101), "{stderr}");
    assert!(
        stderr.contains("calling boom(0) under a callback"),
        "{stderr}"
    );
    assert!(stderr.contains("panic at"), "{stderr}");
    assert!(stderr.contains("attempt to divide by zero"), "{stderr}");
}
