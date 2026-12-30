//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Tasks sharing one clock, rate limiter, circuit breaker, cache and router
//!   through the real `codira` binary. Eight tasks work on each at once, and
//!   the totals are exact only if no update is lost. The programs also run with
//!   a collection every few hundred allocations, which stops tasks while one of
//!   them holds a lock.

use std::process::Command;

fn run(source: &str, gc_stress: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codira"));
    command
        .args(["run", "--color", "disable"])
        .current_dir(dir.path())
        .env(
            "CODIRA_STD_PATH",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        );
    if gc_stress {
        command.env("CODIRA_GC_STRESS", "200");
    }
    let output = command.output().expect("failed to spawn codira");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "codira run failed\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

const SOURCE: &str = r#"
import std.time.clock.{Clock, clock_manual}
import std.resilience.limit.{TokenBucket, token_bucket}
import std.resilience.breaker.{Breaker, BreakerConfig, BreakerState, breaker}
import std.collections.lru_cache.{LruCache}
import std.http.router.{Router, router, Lookup}

func ROUNDS() -> i64 { ROUNDS_HERE }

func tick(clock: Clock, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    var i = 0
    while i < ROUNDS() {
        clock.advance_millis(1)
        i += 1
    }
    done <- 0
}

func take(bucket: TokenBucket, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    var taken = 0
    var i = 0
    while i < ROUNDS() {
        if bucket.try_take(1) { taken += 1 }
        i += 1
    }
    done <- taken
}

// Every other call fails.
func call(circuit: Breaker, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    var i = 0
    while i < ROUNDS() {
        if let permit = circuit.admit() {
            circuit.record(permit, i % 2 == 0)
        }
        i += 1
    }
    done <- 0
}

// The keys every task shares, each made by whoever gets there first.
func fill(cache: LruCache[i64, i64], task: i64, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    var sum = 0
    var i = 0
    while i < ROUNDS() {
        let key = i % 64
        sum += cache.get_or_insert_with(key, func() { task * 1000 + key })
        i += 1
    }
    done <- sum
}

// A small cache that every task writes past its capacity.
func churn(cache: LruCache[i64, String], task: i64, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    var wrong = 0
    var i = 0
    while i < ROUNDS() {
        let key = (i * 7 + task) % 97
        cache.set(key, f"v{key}")
        if let value = cache.get((i * 3) % 97) {
            let other = (i * 3) % 97
            if value != f"v{other}" { wrong += 1 }
        }
        if i % 11 == 0 { let _ = cache.remove(i % 97) }
        i += 1
    }
    done <- wrong
}

func serve(routes: Router[send func() -> i64], task: i64, go: Channel[i64], done: Channel[i64]) {
    let _ = <-go
    let handler: send func() -> i64 = func() { task }
    let added = routes.add("GET", f"/task/{task}/{{id}}", handler).is_ok()
    var found = 0
    var i = 0
    while i < ROUNDS() {
        match routes.lookup("GET", f"/task/{task}/{i}") {
            Lookup.Found(m) -> {
                if (m.handler)() == task && m.params.len() == 1 { found += 1 }
            },
            _ -> {},
        }
        i += 1
    }
    done <- if added { found } else { -1 }
}

public func main() {
    let clock = clock_manual()
    // Never refills: exactly its capacity can be taken, however many ask.
    let bucket = token_bucket(3 * (ROUNDS() as u64), 0, clock_manual())
    // Opens once it has seen every call, half of which failed; a lost count
    // leaves it closed.
    let circuit = breaker(BreakerConfig { failure_percent: 50, min_calls: 8 * (ROUNDS() as u64), window_millis: 1000000, open_millis: 1000000 }, clock_manual())
    let shared: LruCache[i64, i64] = LruCache.new(1000)
    let small: LruCache[i64, String] = LruCache.new(32)
    let routes: Router[send func() -> i64] = router()
    scope {
        let go: Channel[i64] = channel(48)
        let ticks: Channel[i64] = channel(8)
        let takes: Channel[i64] = channel(8)
        let calls: Channel[i64] = channel(8)
        let fills: Channel[i64] = channel(8)
        let churns: Channel[i64] = channel(8)
        let served: Channel[i64] = channel(8)
        var task = 0
        while task < 8 {
            spawn tick(clock, go, ticks)
            spawn take(bucket, go, takes)
            spawn call(circuit, go, calls)
            spawn fill(shared, task, go, fills)
            spawn churn(small, task, go, churns)
            spawn serve(routes, task, go, served)
            task += 1
        }
        var started = 0
        while started < 48 {
            go <- 0
            started += 1
        }
        var ticked = 0
        var taken = 0
        var called = 0
        var sum = 0
        var wrong = 0
        var found = 0
        var n = 0
        while n < 8 {
            ticked += <-ticks
            taken += <-takes
            called += <-calls
            sum += <-fills
            wrong += <-churns
            found += <-served
            n += 1
        }
        let now = clock.now_millis()
        println(f"clock {now}")
        let left = bucket.available()
        println(f"taken {taken} left {left}")
        let state = match circuit.state() {
            BreakerState.Open -> "open",
            BreakerState.Closed -> "closed",
            BreakerState.HalfOpen -> "half open",
        }
        println(f"breaker {state}")
        // Every task read the same value for a key, so the sum is 8 times
        // one task's reading of what the cache holds.
        var held = 0
        var i = 0
        while i < ROUNDS() {
            held += shared.get(i % 64)!
            i += 1
        }
        let entries = shared.len()
        let agrees = sum == held * 8
        println(f"cache {entries} agrees {agrees}")
        let within = small.len() <= 32
        println(f"small {within} wrong {wrong}")
        println(f"routes found {found}")
    }
}
"#;

fn expected(rounds: u64) -> String {
    format!(
        "clock {}\ntaken {} left 0\nbreaker open\ncache 64 agrees true\nsmall true wrong 0\nroutes found {}\n",
        8 * rounds,
        3 * rounds,
        8 * rounds
    )
}

#[test]
fn tasks_share_the_std_containers_without_losing_an_update() {
    let source = SOURCE.replace("ROUNDS_HERE", "20000");
    // A lost update is a race, so one clean run proves little.
    for _ in 0..3 {
        assert_eq!(run(&source, false), expected(20000));
    }
}

#[test]
fn tasks_share_the_std_containers_while_the_collector_interrupts_them() {
    let source = SOURCE.replace("ROUNDS_HERE", "2000");
    assert_eq!(run(&source, true), expected(2000));
}
