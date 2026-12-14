//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Moves at task crossings (`codira_hir::moves`) under Cascade (`--cascade`):
//!   an object moved to a spawned task is never also released by the sender at
//!   what would otherwise be its last use. The program builds, per iteration,
//!   one local object Cascade releases and an object and an array moved to a
//!   task that writes and reads them; it must compute what it computes without
//!   Cascade, and Cascade must release exactly the local objects.
use codira_test::CompileAndRunTestDriver;

const SOURCE: &str = r#"
class Point { x: i64, y: i64 }
class Counter { var n: i64, var label: String }

func bump(c: Counter, xs: [i64]) -> i64 {
    c.n += xs[0] + xs.len() as i64
    xs[1] = c.n
    c.label += "!"
    c.n + xs[1] + c.label.len() as i64
}

public func run() -> i64 {
    var total = 0
    var i = 0
    while i < 2000 {
        let p = Point { x: i, y: 1 }
        let c = Counter { n: i, label: "c".to_string() }
        c.n += p.x + p.y
        let xs = [i, 0, 3]
        xs.push(4)
        let r = group { spawn bump(c, xs); }
        total += r[0]
        i += 1
    }
    total
}
"#;

/// What `run` computes, by the same steps.
fn expected() -> i64 {
    (0..2000i64)
        .map(|i| {
            let n = i + i + 1 + i + 4;
            n + n + 2
        })
        .sum()
}

#[test]
fn moved_objects_are_not_released_by_the_sender() {
    let off = CompileAndRunTestDriver::with_cascade(SOURCE, false, |b| b).expect("builds");
    let on = CompileAndRunTestDriver::with_cascade(SOURCE, true, |b| b).expect("builds");
    let a: i64 = off.runtime.invoke("run", ()).unwrap();
    let b: i64 = on.runtime.invoke("run", ()).unwrap();
    assert_eq!(a, expected());
    assert_eq!(b, expected());
    let stats = on
        .runtime
        .gc()
        .cascade()
        .map(|c| c.stats())
        .expect("--cascade attaches the engine");
    // One local object per iteration (`p`); `c` and `xs` are moved.
    assert_eq!(stats.unique_reclaimed, 2000, "{stats:?}");
    assert_eq!(stats.unique_fallbacks, 0, "{stats:?}");
}
