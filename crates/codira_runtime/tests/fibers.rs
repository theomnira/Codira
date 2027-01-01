//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of tasks run as fibers (`CODIRA_TASK_FIBERS=1`, which
//!   this binary sets for itself): a pipeline of mutable objects moved between
//!   fiber stages while a host thread collects with relocation on, and a reload
//!   attempted while fibers are suspended mid-pipeline, which must wait until
//!   they have finished.
//!
//! In a binary of its own: fiber mode is chosen once per process. The
//! tests run one at a time (their collections and reloads stop every
//! thread), and every test has a deadline.
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use codira_runtime::{tasks, Runtime};
use codira_test::{CompileAndRunTestDriver, CompileTestDriver};

/// Turns fiber mode on for this process, before the first task runs, and
/// keeps the tests one at a time.
fn fibers() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static ONCE: std::sync::Once = std::sync::Once::new();
    let guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ONCE.call_once(|| std::env::set_var("CODIRA_TASK_FIBERS", "1"));
    guard
}

fn supported() -> bool {
    cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}

/// Runs `test` on its own thread and fails if it takes longer than `secs`.
fn with_timeout(secs: u64, test: impl FnOnce() + Send + 'static) {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(secs))
        .expect("the test did not finish in time: a deadlock?");
}

const PIPELINE: &str = r#"
    class Job { var id: i64, var acc: i64, var label: String }

    func mix(i: i64) -> i64 {
        var x = i * 2654435761 + 1
        x = x ^ (x >> 13)
        x = x * 1274126177
        x ^ (x >> 16)
    }

    func source(dest: Channel[Job], n: i64) {
        var i = 0
        while i < n {
            let j = Job { id: i, acc: 0, label: f"job-{i}" }
            dest <- j
            i += 1
        }
    }

    func stage(from: Channel[Job], to: Channel[Job], factor: i64, n: i64) {
        var i = 0
        while i < n {
            let j = <-from
            j.acc = j.acc * factor + mix(j.id)
            // Garbage on every step, so collections find work.
            let note = f"{j.label}/{factor}"
            if note.len() == 0 { j.acc = 0 }
            to <- j
            i += 1
        }
    }

    public func pipeline(n: i64) -> i64 {
        scope {
            let a = channel(4)
            let b = channel(4)
            let c = channel(4)
            spawn source(a, n)
            spawn stage(a, b, 3, n)
            spawn stage(b, c, 5, n)
            var check = 0
            var bad = 0
            // One job in eight is kept to the end while its neighbours die,
            // so collections find sparse blocks and move what was received.
            var kept: [Job] = []
            var i = 0
            while i < n {
                let j = <-c
                if j.id != i { bad += 1 }
                if j.label != f"job-{i}" { bad += 1 }
                if j.acc != mix(i) * 5 + mix(i) { bad += 1 }
                check = check ^ (j.acc + j.id)
                if i % 8 == 0 { kept.push(j) }
                i += 1
            }
            var k = 0
            while k < kept.len() as i64 {
                let j = kept[k as usize]
                let index = k * 8
                if j.id != index || j.label != f"job-{index}" { bad += 1 }
                k += 1
            }
            if bad > 0 { 0 - bad } else { check }
        }
    }

    public func expected(n: i64) -> i64 {
        var check = 0
        var i = 0
        while i < n {
            check = check ^ (mix(i) * 5 + mix(i) + i)
            i += 1
        }
        check
    }
"#;

/// Jobs move through two fiber stages while a host thread collects with
/// relocation on: every job arrives as sent, objects move, and the stages
/// did run as fibers that suspended.
#[test]
fn moved_objects_survive_relocation_on_fibers() {
    if !supported() {
        return;
    }
    let _fibers = fibers();
    with_timeout(300, || {
        let driver =
            CompileAndRunTestDriver::new(PIPELINE, |builder| builder).expect("Failed to build");
        let gc = driver.runtime.gc();
        gc.set_compaction(true);
        let before = tasks::stats();
        let stop = AtomicBool::new(false);
        let collections = AtomicUsize::new(0);
        let moved = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(3);
        // In GC stress mode (`CODIRA_GC_STRESS`) every few safepoints
        // collect, so no block is ever sparse enough to evacuate: smaller
        // rounds, and nothing has to move (as in `fabric_crossing`).
        let stress = std::env::var("CODIRA_GC_STRESS").is_ok_and(|v| !v.is_empty() && v != "0");
        let n = if stress { 500i64 } else { 20_000 };
        let expected: i64 = driver.runtime.invoke("expected", (n,)).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    gc.collect_blocking().unwrap();
                    collections.fetch_add(1, Ordering::Relaxed);
                    moved.fetch_add(gc.last_relocation().moved, Ordering::Relaxed);
                }
            });
            let mut rounds = 0;
            while rounds < 3
                || Instant::now() < deadline
                || (!stress && moved.load(Ordering::Relaxed) == 0)
            {
                let check: i64 = driver.runtime.invoke("pipeline", (n,)).unwrap();
                assert_eq!(check, expected, "round {rounds}: a job arrived changed");
                rounds += 1;
                assert!(rounds < 2_000, "no object ever moved");
            }
            stop.store(true, Ordering::Relaxed);
        });
        let after = tasks::stats();
        assert!(tasks::fibers_enabled());
        assert!(after.fibers > before.fibers, "{after:?}");
        assert!(after.fiber_suspends > before.fiber_suspends, "{after:?}");
        eprintln!(
            "fibers: {} collections, {} objects moved",
            collections.load(Ordering::Relaxed),
            moved.load(Ordering::Relaxed)
        );
    });
}

#[cfg(target_os = "linux")]
const WAITING: &str = r#"
    func wait_one(ready: Channel[i64], go: Channel[i64], done: Channel[i64]) {
        ready <- 1
        let x = <-go
        done <- x
    }

    // `n` tasks that all wait at once, then are released.
    public func waiting(n: i64) -> i64 {
        scope {
            let ready = channel(1024)
            let go = channel(1024)
            let done = channel(1024)
            var i: i64 = 0
            while i < n { spawn wait_one(ready, go, done); i += 1 }
            var up: i64 = 0
            while up < n { up += <-ready }
            var sum: i64 = 0
            var sent: i64 = 0
            var got: i64 = 0
            while got < n {
                var b = 0
                while b < 512 && sent < n { go <- 1; sent += 1; b += 1 }
                while got < sent { sum += <-done; got += 1 }
            }
            sum
        }
    }
"#;

/// Whether the kernel can put a guard page inside a mapping (Linux 6.13).
/// Without that every fiber's stack costs two of the process's mappings.
#[cfg(target_os = "linux")]
fn guards_inside_mappings() -> bool {
    const MADV_GUARD_INSTALL: libc::c_int = 102;
    // SAFETY: the page is a new mapping of this function's own, unmapped
    // before it returns.
    unsafe {
        let page = libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(page, libc::MAP_FAILED);
        let installed = libc::madvise(page, 4096, MADV_GUARD_INSTALL) == 0;
        libc::munmap(page, 4096);
        installed
    }
}

/// More tasks wait at once than the process could map two mappings for
/// (`vm.max_map_count` is about 65,530).
#[cfg(target_os = "linux")]
#[test]
fn forty_thousand_tasks_can_wait_at_once() {
    if !supported() || !guards_inside_mappings() {
        return;
    }
    let _fibers = fibers();
    with_timeout(300, || {
        let driver =
            CompileAndRunTestDriver::new(WAITING, |builder| builder).expect("Failed to build");
        let sum: i64 = driver.runtime.invoke("waiting", (40_000i64,)).unwrap();
        assert_eq!(sum, 40_000);
    });
}

const RELOAD_V1: &str = r#"
    extern "C" {
        func codira_time_sleep_ns(nanos: u64);
    }

    func version() -> i64 { 1 }

    func wait_then_forward(from: Channel[i64], to: Channel[i64]) {
        let v = <-from
        to <- v + version()
    }

    func late_source(dest: Channel[i64]) {
        // Long enough for the host to try reloads meanwhile.
        codira_time_sleep_ns(1500000000u64);
        dest <- 10
    }

    public func held_pipeline() -> i64 {
        scope {
            let a = channel(1)
            let b = channel(1)
            let c = channel(1)
            spawn wait_then_forward(b, c)
            spawn wait_then_forward(a, b)
            spawn late_source(a)
            let v = <-c
            v
        }
    }

    public func value() -> i64 { version() }
"#;

/// A reload is attempted while fibers are suspended mid-pipeline (waiting
/// on channels for a source that sleeps): it is refused while they are,
/// the pipeline finishes on the old code, and the deferred reload happens
/// after. Reloads need no frame of the old code anywhere in the process,
/// so the pipeline runs through a second runtime on another thread.
#[test]
fn a_reload_waits_for_suspended_fibers() {
    if !supported() {
        return;
    }
    let _fibers = fibers();
    with_timeout(300, || {
        let mut compiler = CompileTestDriver::from_file(RELOAD_V1);
        // Safety: we compiled the library ourselves.
        let mut runtime = unsafe { Runtime::builder(compiler.lib_path()).finish() }
            .expect("Failed to build runtime");
        let before = tasks::stats().fiber_suspends;
        let path = compiler.lib_path().to_path_buf();
        let (send_result, result) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || {
            // Safety: as above.
            let held = unsafe { Runtime::builder(&path).finish() }.expect("runtime");
            let v: i64 = held.invoke("held_pipeline", ()).unwrap();
            // Sent as soon as the call returns: tearing the runtime down
            // takes a while after.
            send_result.send((v, Instant::now())).unwrap();
        });
        // Wait until both forwarding stages have suspended.
        while tasks::stats().fiber_suspends < before + 2 {
            std::thread::yield_now();
        }
        compiler.update_file(
            "mod.code",
            &RELOAD_V1.replace("func version() -> i64 { 1 }", "func version() -> i64 { 2 }"),
        );
        // Every update attempted while the pipeline runs is refused; one
        // that was waiting (it drains for a while) when the pipeline ended
        // may go through, after the call returned.
        let mut refused = 0;
        let mut reloaded = false;
        let pipeline = loop {
            if let Ok((value, _)) = result.try_recv() {
                break value;
            }
            // Safety: we compiled the library ourselves.
            if unsafe { runtime.update() } {
                let reloaded_at = Instant::now();
                reloaded = true;
                let (value, returned_at) = result
                    .recv_timeout(Duration::from_secs(5))
                    .expect("reloaded while fibers were suspended inside the old code");
                assert!(
                    returned_at <= reloaded_at,
                    "reloaded while fibers were suspended inside the old code"
                );
                break value;
            }
            refused += 1;
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(pipeline, 12, "the pipeline ran the old code");
        caller.join().unwrap();
        assert!(refused > 0);
        let until = Instant::now() + Duration::from_secs(60);
        // Safety: we compiled the library ourselves.
        while !reloaded && !unsafe { runtime.update() } {
            assert!(Instant::now() < until, "the deferred reload never happened");
            std::thread::sleep(Duration::from_millis(1));
        }
        let value: i64 = runtime.invoke("value", ()).unwrap();
        assert_eq!(value, 2);
    });
}
