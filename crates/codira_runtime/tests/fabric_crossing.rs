//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Stress tests for values that hold references crossing between tasks
//!   (`codira_hir::send`): `String`s, arrays, frozen objects and enums sent on
//!   channels and passed to `spawn`ed tasks while a host thread collects back
//!   to back, with relocation off and on. Every value is checked where it
//!   arrives; the sender changes its arrays and appends to its strings after
//!   sending, which must not show at the receiver.
//!
//! In a test binary of its own: its collections stop the world for every
//! thread of the process. The tests run one at a time: they share the task
//! workers and the root regions, and the leak check at the end of one must
//! not see the other's words on a shared worker's stack (a conservative scan
//! may keep what they point at). Every test has a deadline, so a deadlock
//! fails instead of hanging.
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use codira_memory::gc::GcRuntime;
use codira_test::CompileAndRunTestDriver;

const SOURCE: &str = r#"
    class Node { let id: i64, let label: String, let next: Node? }

    // Moved to a task, which then writes it (`codira_hir::moves`).
    class Tally { var hits: i64, var name: String }

    enum Packet {
        Text(i64, String),
        Nums(i64, [i64]),
        Chain(i64, Node),
        Nested(i64, [[String]]),
    }

    // `n<i>` and then `i % 5` dots, appended in place.
    func label(i: i64) -> String {
        var s = f"n{i}";
        var k = 0;
        while k < i % 5 { s += "."; k += 1; };
        s
    }

    func chain(i: i64) -> Node {
        var node = Node { id: i, label: label(i), next: nil };
        var k = 1;
        while k < 4 {
            node = Node { id: i + k, label: label(i + k), next: node };
            k += 1;
        };
        node
    }

    // 0 when `node` is the chain `chain(i)` builds, 1 otherwise.
    func bad_chain(node: Node, i: i64) -> i64 {
        var bad = 0;
        var k = 3;
        var current: Node? = node;
        while k >= 0 {
            if let n = current {
                if n.id != i + k || n.label != label(i + k) { bad = 1 };
                current = n.next;
            } else {
                bad = 1;
            };
            k -= 1;
        };
        if current != nil { bad = 1 };
        bad
    }

    func nums(i: i64) -> [i64] {
        var xs: [i64] = [];
        var k = 0;
        while k < 8 { xs.push(i * 10 + k); k += 1; };
        xs
    }

    func nested(i: i64) -> [[String]] {
        [[label(i), label(i + 1)], [label(i + 2)]]
    }

    func packet(i: i64) -> Packet {
        let kind = i % 4;
        if kind == 0 { return Packet.Text(i, label(i)) };
        if kind == 1 { return Packet.Nums(i, nums(i)) };
        if kind == 2 { return Packet.Chain(i, chain(i)) };
        Packet.Nested(i, nested(i))
    }

    // How many things about `p` are wrong.
    func check_packet(p: Packet) -> i64 {
        match p {
            Packet.Text(i, s) -> if s != label(i) { 1 } else { 0 },
            Packet.Nums(i, xs) -> {
                var bad = 0;
                if xs.len() != 8 { bad = 1 } else {
                    var k = 0;
                    while k < 8 { if xs[k] != i * 10 + k { bad = 1 }; k += 1; };
                };
                bad
            },
            Packet.Chain(i, node) -> bad_chain(node, i),
            Packet.Nested(i, xss) -> {
                var bad = 0;
                if xss.len() != 2 || xss[0].len() != 2 || xss[1].len() != 1 { bad = 1 } else {
                    if xss[0][0] != label(i) || xss[0][1] != label(i + 1) || xss[1][0] != label(i + 2) {
                        bad = 1
                    };
                };
                bad
            },
        }
    }

    // `check_packet`, then changes what it can (its copy of the arrays, an
    // append to its string) to prove nobody else sees it.
    func bad_packet(p: Packet) -> i64 {
        let bad = check_packet(p);
        match p {
            Packet.Text(_, s) -> {
                var t = s;
                t += "-received";
                if t.len() != s.len() + 9 { return bad + 1 };
            },
            Packet.Nums(_, xs) -> xs[0] = -7,
            Packet.Chain(_, _) -> {},
            Packet.Nested(_, xss) -> xss[0].push("extra".to_string()),
        };
        bad
    }

    // Sends packets `from .. from + count`; after each send changes what
    // it still holds of it.
    func producer(dest: Channel[Packet], from: i64, count: i64) {
        var i = from;
        while i < from + count {
            let kind = i % 4;
            if kind == 0 {
                var s = label(i);
                dest <- Packet.Text(i, s);
                s += "-after-send";       // in place: the producer owns the buffer
            } else if kind == 1 {
                let xs = nums(i);
                dest <- Packet.Nums(i, xs);
                xs[1] = -1;
            } else if kind == 3 {
                let xss = nested(i);
                dest <- Packet.Nested(i, xss);
                xss[1][0] = "changed".to_string();
            } else {
                dest <- packet(i);
            };
            let garbage = [label(i), label(i + 7)];
            i += 1;
        }
    }

    // Receives `count` packets and reports the number that were wrong and
    // the sum of their indices.
    func consumer(source: Channel[Packet], report: Channel[(i64, i64)], count: i64) {
        var bad = 0;
        var sum = 0;
        // One packet in eight is kept to the end while its neighbours die,
        // so collections find sparse blocks and move what was received.
        var kept: [Packet] = [];
        var k = 0;
        while k < count {
            let p = <-source;
            if k % 8 == 0 { kept.push(p); bad += check_packet(p) } else { bad += bad_packet(p) };
            match p {
                Packet.Text(i, _) -> sum += i,
                Packet.Nums(i, _) -> sum += i,
                Packet.Chain(i, _) -> sum += i,
                Packet.Nested(i, _) -> sum += i,
            };
            k += 1;
        };
        for p in kept { bad += check_packet(p) };
        report <- (bad, sum);
    }

    // Objects with `var` fields moved along a channel, one per value.
    func tally_source(dest: Channel[Tally], count: i64) {
        var i = 0;
        while i < count {
            let t = Tally { hits: i, name: label(i) };
            t.hits += 1;
            dest <- t;
            let garbage = [label(i + 11)];
            i += 1;
        }
    }

    // Passes on what it receives (it owns it), after writing it.
    func tally_relay(source: Channel[Tally], dest: Channel[Tally], count: i64) {
        var i = 0;
        while i < count {
            let t = <-source;
            t.hits += 1;
            let garbage = [label(i + 13)];
            dest <- t;
            i += 1;
        }
    }

    // Arguments that hold references, to scope and group tasks.
    func digest(xss: [[i64]], node: Node, s: String, i: i64, t: Tally) -> i64 {
        var bad = bad_chain(node, i);
        t.hits += 1;
        t.name += "+";
        let garbage = [label(i + 3)];
        if t.hits != i + 1 || t.name != label(i) + "+" { bad += 1 };
        if s != label(i) { bad += 1 };
        if xss.len() != 2 || xss[0][0] != i || xss[1][0] != i + 1 { bad += 1 };
        xss[0][0] = -1;
        bad
    }

    // `pipes` producer/consumer pairs, `count` packets each, plus a group
    // of `count` tasks given arrays, objects and strings. The number of
    // wrong observations, negated, or else the sum of every index seen.
    public func stress(pipes: i64, count: i64) -> i64 {
        var bad = 0;
        var sum = 0;
        scope {
            let report = channel(64);
            var p = 0;
            while p < pipes {
                let ch = channel(4);
                spawn producer(ch, p * count, count);
                spawn consumer(ch, report, count);
                p += 1;
            };
            p = 0;
            while p < pipes {
                let (b, s) = <-report;
                bad += b;
                sum += s;
                p += 1;
            };
        };
        scope {
            let raw = channel(4);
            let tallies = channel(4);
            spawn tally_source(raw, count);
            spawn tally_relay(raw, tallies, count);
            var k = 0;
            while k < count {
                let t = <-tallies;
                if t.hits != k + 2 || t.name != label(k) { bad += 1 };
                t.name += "-seen";
                k += 1;
            };
        };
        let xss = [[0, 1], [1, 2]];
        let results = group {
            var i = 0;
            while i < count {
                xss[0][0] = i;
                xss[1][0] = i + 1;
                let t = Tally { hits: i, name: label(i) };
                spawn digest(xss, chain(i), label(i), i, t);
                i += 1;
            }
        };
        for r in results { bad += r };
        if xss[0][0] != count - 1 { bad += 1 };
        if bad > 0 { -bad } else { sum }
    }
"#;

fn driver() -> CompileAndRunTestDriver {
    CompileAndRunTestDriver::new(SOURCE, |builder| builder).expect("Failed to build test driver")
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

/// One test at a time (see the module documentation).
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Seconds of stress per test (`CODIRA_STRESS_SECS`, default 3).
fn budget() -> Duration {
    let secs = std::env::var("CODIRA_STRESS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    Duration::from_secs(secs)
}

/// Whether `CODIRA_GC_STRESS` makes the program collect on its own.
fn stress_mode() -> bool {
    std::env::var("CODIRA_GC_STRESS").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Runs `stress` in rounds while a host thread collects back to back,
/// until the budget is spent and at least `min_collections` collections
/// overlapped the work (and, with `relocate`, objects moved).
fn stress(relocate: bool, min_collections: usize) {
    let _serial = serial();
    let driver = driver();
    let gc = driver.runtime.gc();
    gc.set_compaction(relocate);
    let stop = AtomicBool::new(false);
    let collections = AtomicUsize::new(0);
    let moved = AtomicUsize::new(0);
    let deadline = Instant::now() + budget();
    // In GC stress mode collections come so often that no block is ever
    // sparse enough to evacuate (measured: 20,767 collections, nothing
    // moved), so moving is only required otherwise.
    let must_move = relocate && !stress_mode();
    let mut rounds = 0;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                gc.collect_blocking().unwrap();
                collections.fetch_add(1, Ordering::Relaxed);
                moved.fetch_add(gc.last_relocation().moved, Ordering::Relaxed);
            }
        });
        struct SetOnDrop<'a>(&'a AtomicBool);
        impl Drop for SetOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _done = SetOnDrop(&stop);
        // In GC stress mode every 200th safepoint collects: a smaller round.
        let (pipes, count) = if stress_mode() {
            (2i64, 48i64)
        } else {
            (8i64, 400i64)
        };
        let expected = (pipes * count) * (pipes * count - 1) / 2;
        while rounds < 2000
            && (Instant::now() < deadline
                || collections.load(Ordering::Relaxed) < min_collections
                || (must_move && moved.load(Ordering::Relaxed) == 0))
        {
            let got: i64 = driver.runtime.invoke("stress", (pipes, count)).unwrap();
            assert_eq!(got, expected, "round {rounds}: wrong values arrived");
            rounds += 1;
        }
    });
    let collections = collections.load(Ordering::Relaxed);
    let moved = moved.load(Ordering::Relaxed);
    eprintln!("fabric crossing (relocation {relocate}): {rounds} rounds, {collections} collections, {moved} objects moved");
    assert!(
        collections >= min_collections,
        "only {collections} collections"
    );
    if must_move {
        assert!(moved > 0, "no collection moved an object");
    }
    gc.collect_blocking().unwrap();
    let left = GcRuntime::stats(gc).allocated_memory;
    assert_eq!(
        left, 0,
        "{left} bytes survived a collection with nothing rooted"
    );
}

#[test]
fn values_in_flight_survive_collections() {
    with_timeout(600, || stress(false, if stress_mode() { 5 } else { 50 }));
}

#[test]
fn values_in_flight_survive_relocation() {
    with_timeout(600, || stress(true, if stress_mode() { 5 } else { 50 }));
}
