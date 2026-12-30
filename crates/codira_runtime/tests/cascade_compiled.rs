//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of Cascade's ownership operations in compiled code
//!   (`--cascade`): programs whose unique objects the compiler releases at
//!   their last use compute the same results as without `--cascade`, the
//!   runtime reclaims those objects (and only those), the release is refused
//!   when the host roots an object, and collections forced by a heap limit
//!   interleave with the releases.

use codira_test::CompileAndRunTestDriver;

/// Builds `source` with and without `--cascade`, invokes `entry` on both
/// and returns the two results and the Cascade build's counters.
fn both(
    source: &str,
    entry: &str,
    limit: Option<usize>,
) -> (i64, i64, codira_memory::gc::cascade::CascadeStats) {
    let configure = |b: codira_runtime::RuntimeBuilder| match limit {
        Some(limit) => b.heap_limit(limit),
        None => b,
    };
    let off = CompileAndRunTestDriver::with_cascade(source, false, configure).expect("builds");
    let on = CompileAndRunTestDriver::with_cascade(source, true, configure).expect("builds");
    let a: i64 = off.runtime.invoke(entry, ()).unwrap();
    let b: i64 = on.runtime.invoke(entry, ()).unwrap();
    assert!(
        off.runtime.gc().cascade().is_none(),
        "a build without --cascade must not attach the engine"
    );
    let stats = on
        .runtime
        .gc()
        .cascade()
        .map(|c| c.stats())
        .unwrap_or_default();
    (a, b, stats)
}

const POINTS: &str = r#"
class Point { x: i64, y: i64 }
class Pair { a: Point, b: Point }

func dot(p: Point, q: Point) -> i64 { p.x * q.x + p.y * q.y }

public func run() -> i64 {
    var total = 0
    var i = 0
    while i < 20000 {
        let p = Point { x: i, y: 2 }
        let q = Point { x: 3, y: i % 7 }
        total += dot(p, q)
        let xs = array_filled(i, 16)
        let ys = xs.map(func(v: i64) -> i64 { v + 1 })
        xs[3] = 0
        total += ys[5] + xs[3] + xs.len() as i64
        i += 1
    }
    total
}
"#;

#[test]
fn unique_objects_are_released_and_results_do_not_change() {
    let (off, on, stats) = both(POINTS, "run", None);
    assert_eq!(off, on);
    // Four unique objects per iteration: p, q, xs, ys.
    assert_eq!(stats.unique_reclaimed, 4 * 20000, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
    assert!(stats.reclaimed_bytes > 0);
}

const KEPT: &str = r#"
class Point { x: i64, y: i64 }
class Box { var p: Point }

public func run() -> i64 {
    let keep = Box { p: Point { x: 0, y: 0 } }
    var total = 0
    var i = 0
    while i < 5000 {
        let p = Point { x: i, y: 1 }
        if i % 3 == 0 { keep.p = p }
        let q = Point { x: i, y: 2 }
        total += q.x + q.y + keep.p.x
        i += 1
    }
    total + keep.p.y
}
"#;

#[test]
fn objects_that_escape_are_never_released() {
    let (off, on, stats) = both(KEPT, "run", None);
    assert_eq!(off, on);
    // `p` may be stored into `keep`: never released; `q` is unique, and so
    // is `keep` itself (only read through), released once after the tail.
    assert_eq!(stats.unique_reclaimed, 5000 + 1, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
}

const EARLY_EXIT: &str = r#"
class Point { x: i64, y: i64 }

func find(n: i64) -> i64 {
    var i = 0
    while i < n {
        let p = Point { x: i, y: i * 2 }
        if p.y > 50 { return p.x }
        if p.x % 2 == 0 { i += 1; continue }
        i += 1
    }
    -1
}

public func run() -> i64 {
    var total = 0
    var round = 0
    while round < 200 { total += find(100); round += 1 }
    total
}
"#;

#[test]
fn early_exits_skip_the_release_and_leave_the_object_to_tracing() {
    let (off, on, stats) = both(EARLY_EXIT, "run", None);
    assert_eq!(off, on);
    // Per call: p is released after its last use only on iterations that
    // fall through the block: odd `i` up to 25 (13 of them); the returning
    // iteration (`i` = 26) and the even ones that `continue` skip it.
    assert_eq!(stats.unique_reclaimed, 200 * 13, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
}

const CHURN: &str = r#"
class Node { var value: i64, var next: Node? }

func sum(xs: [i64]) -> i64 {
    var s = 0
    for x in xs { s += x }
    s
}

public func run() -> i64 {
    var head: Node? = nil
    var total = 0
    var i = 0
    while i < 30000 {
        let scratch = array_filled(i, 64)
        total += sum(scratch)
        // Kept: a list that grows, so collections find live data.
        if i % 10 == 0 { head = Node { value: i, next: head } }
        i += 1
    }
    var at = head
    while let n = at { total += n.value; at = n.next }
    total
}
"#;

#[test]
fn releases_interleave_with_collections_forced_by_a_heap_limit() {
    let limit = 2 * 1024 * 1024;
    let (off, on, stats) = both(CHURN, "run", Some(limit));
    assert_eq!(off, on);
    assert_eq!(stats.unique_reclaimed, 30000, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
}

#[test]
fn releases_reduce_collections_under_a_heap_limit() {
    // Without --cascade the scratch arrays fill the heap and force
    // collections; with it they are reclaimed as they die.
    let limit = 2 * 1024 * 1024;
    let configure = |b: codira_runtime::RuntimeBuilder| b.heap_limit(limit);
    let off = CompileAndRunTestDriver::with_cascade(CHURN, false, configure).unwrap();
    let on = CompileAndRunTestDriver::with_cascade(CHURN, true, configure).unwrap();
    let _: i64 = off.runtime.invoke("run", ()).unwrap();
    let _: i64 = on.runtime.invoke("run", ()).unwrap();
    let off_collections = off.runtime.stats().collections.total();
    let on_collections = on.runtime.stats().collections.total();
    assert!(
        on_collections < off_collections,
        "collections with --cascade: {on_collections}, without: {off_collections}"
    );
}

const RUNTIME_BUILT: &str = r#"
public func run() -> i64 {
    var total = 0
    var i = 0
    while i < 5000 {
        let line = "GET /users/" + i.to_string() + "/items/7 HTTP/1.1"
        let words = line.split(" ")
        let parts = words[1].split("/")
        let cs = parts[2].chars()
        let bs = words[2].bytes()
        total += parts[2].parse_i64()! + cs.len() as i64 + bs[0] as i64 + words.len() as i64
        i += 1
    }
    total
}
"#;

#[test]
fn arrays_the_runtime_builds_are_adopted_and_released() {
    let (off, on, stats) = both(RUNTIME_BUILT, "run", None);
    assert_eq!(off, on);
    // Four runtime-built arrays per iteration: words, parts, cs, bs.
    assert_eq!(stats.unique_reclaimed, 4 * 5000, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
}
