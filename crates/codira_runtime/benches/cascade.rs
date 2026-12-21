//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - What Cascade's ownership operations (`--cascade`) cost and save on
//!   allocation-heavy code: small temporary objects, a temporary array literal,
//!   and run-time-length scratch arrays, each built with Cascade off and on,
//!   timed with no heap limit (allocation and release only) and with a heap
//!   limit (allocation, release and collection).
//! - Reports, per iteration, the median time, and per run the collections, the
//!   peak GC heap and the objects Cascade released.
//!
//! Run with `cargo bench -p codira_runtime --bench cascade`. Samples
//! alternate between the builds; every build must return the same
//! checksum. Under `cargo test` one tiny sample runs as a smoke test.

use std::{hint::black_box, time::Instant};

use codira_test::CompileAndRunTestDriver;

const WORKLOADS: &str = r#"
    class Vec2 { x: i64, y: i64 }

    func dot(a: Vec2, b: Vec2) -> i64 { a.x * b.x + a.y * b.y }

    // Two temporary objects per iteration, passed to a function that reads
    // them.
    public func temps(n: i64) -> i64 {
        var total = 0
        for i in 0..n {
            let a = Vec2 { x: i, y: i + 1 }
            let b = Vec2 { x: a.y, y: a.x * 3 }
            total += dot(a, b)
        }
        total
    }

    // A temporary array of four elements per iteration.
    public func temp_array(n: i64) -> i64 {
        var total = 0
        for i in 0..n {
            let xs = [i, i * 2, i + 7, 3]
            var s = 0
            for x in xs { s += x }
            total += s * xs[1] + xs.len() as i64
        }
        total
    }

    // Two scratch arrays of 256 elements per iteration, one built from the
    // other.
    public func scratch(n: i64) -> i64 {
        var total = 0
        for i in 0..n {
            let xs = array_filled(i, 256)
            let ys = xs.map(func(x: i64) -> i64 { x * 3 + 1 })
            total += ys[i as usize % 256] + xs.len() as i64
        }
        total
    }
"#;

/// Iterations per call: the scratch arrays are 2 KiB each.
fn iterations(workload: &str, bench: bool) -> i64 {
    match (workload, bench) {
        ("scratch", true) => 200_000,
        (_, true) => 2_000_000,
        (_, false) => 1_000,
    }
}

struct Build {
    name: &'static str,
    driver: CompileAndRunTestDriver,
}

fn main() {
    let bench = std::env::args().any(|arg| arg == "--bench");
    let samples = if bench { 15 } else { 1 };
    const LIMIT: usize = 16 * 1024 * 1024;
    let build = |name, cascade, limit: bool| Build {
        name,
        driver: CompileAndRunTestDriver::with_cascade(WORKLOADS, cascade, |b| {
            if limit {
                b.heap_limit(LIMIT)
            } else {
                b
            }
        })
        .expect("failed to build the workloads"),
    };
    let builds = [
        build("off", false, false),
        build("on", true, false),
        build("off, 16 MiB", false, true),
        build("on, 16 MiB", true, true),
    ];

    println!(
        "{:<11} {:<12} {:>10} {:>12} {:>14} {:>12}",
        "workload", "build", "ns/it", "collections", "peak heap KiB", "released"
    );
    for workload in ["temps", "temp_array", "scratch"] {
        let n = iterations(workload, bench);
        let mut times = vec![Vec::new(); builds.len()];
        let mut collections = vec![0u64; builds.len()];
        let mut peak = vec![0usize; builds.len()];
        let mut released = vec![0u64; builds.len()];
        let mut checksum = None;
        for sample in 0..samples {
            let mut order: Vec<usize> = (0..builds.len()).collect();
            order.rotate_left(sample % builds.len());
            for which in order {
                let runtime = &builds[which].driver.runtime;
                let before = runtime.stats();
                let released_before = runtime
                    .gc()
                    .cascade()
                    .map_or(0, |c| c.stats().unique_reclaimed);
                let start = Instant::now();
                let result: i64 = runtime.invoke(workload, (n,)).unwrap();
                times[which].push(start.elapsed().as_secs_f64() * 1e9 / n as f64);
                let after = runtime.stats();
                collections[which] += after.collections.total() - before.collections.total();
                peak[which] = peak[which].max(after.peak_heap_bytes);
                released[which] += runtime
                    .gc()
                    .cascade()
                    .map_or(0, |c| c.stats().unique_reclaimed)
                    - released_before;
                let result = black_box(result);
                assert_eq!(*checksum.get_or_insert(result), result, "{workload}");
                // The unlimited heaps grow with every call; start the next
                // sample from an empty one.
                let _ = runtime.collect_blocking();
            }
        }
        for (which, b) in builds.iter().enumerate() {
            times[which].sort_by(f64::total_cmp);
            println!(
                "{:<11} {:<12} {:>10.2} {:>12.1} {:>14} {:>12.1}",
                workload,
                b.name,
                times[which][times[which].len() / 2],
                collections[which] as f64 / samples as f64,
                peak[which] / 1024,
                released[which] as f64 / samples as f64
            );
        }
    }
}
