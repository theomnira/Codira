//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Tasks sharing one clock, rate limiter, circuit breaker, cache, router and
//!   flight and health record through the real `codira` binary. Eight tasks
//!   work on each at once, and the totals are exact only if no update is lost.
//!   The programs also run with a collection every few hundred allocations,
//!   which stops tasks while one of them holds a lock.
//! - A run that does not end is killed well before the test runner's own limit,
//!   and the failure shows every thread's stack where a debugger is installed:
//!   such a hang has been seen once, on Windows.

use std::{
    io::Read,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

/// Several times what the slowest of these programs takes on any system.
const HUNG_AFTER: Duration = Duration::from_secs(600);

/// Every thread's stack of the running process `pid`, from the system's
/// debugger: `cdb` on Windows, `gdb` elsewhere.
fn stacks(pid: u32) -> String {
    let pid = pid.to_string();
    let mut debugger = if cfg!(windows) {
        let kits = std::env::var("ProgramFiles(x86)").unwrap_or_default();
        let mut cdb = Command::new(format!(r"{kits}\Windows Kits\10\Debuggers\x64\cdb.exe"));
        // Attach without changing the process, print the stacks, detach.
        cdb.args(["-pv", "-p", &pid, "-c", "~*kp 60; qd"]);
        cdb
    } else {
        let mut gdb = Command::new("gdb");
        gdb.args(["-batch", "-p", &pid, "-ex", "thread apply all bt 60"]);
        gdb
    };
    match debugger.stdin(Stdio::null()).output() {
        Ok(found) => format!(
            "{}{}",
            String::from_utf8_lossy(&found.stdout),
            String::from_utf8_lossy(&found.stderr)
        ),
        Err(error) => format!("no debugger: {error}"),
    }
}

/// `Command::output`, for a program that must end within [`HUNG_AFTER`].
fn output_or_stacks(command: &mut Command) -> Output {
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn codira");
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let deadline = Instant::now() + HUNG_AFTER;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let stacks = stacks(child.id());
            child.kill().unwrap();
            child.wait().unwrap();
            panic!(
                "codira did not end within {HUNG_AFTER:?}\nstdout:\n{}\nstderr:\n{}\nstacks:\n{stacks}",
                String::from_utf8_lossy(&stdout.join().unwrap()),
                String::from_utf8_lossy(&stderr.join().unwrap()),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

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
    let output = output_or_stacks(&mut command);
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

const FLIGHTS: &str = r#"
import std.resilience.single_flight.{Flight}
import std.resilience.limit.{TokenBucket, token_bucket}
import std.time.clock.{clock_system, clock_manual}

let PAGES: Flight[i64, String] = Flight.new()

// Each run of the work takes one token, so what is missing counts the runs.
// The wait gives the other callers time to arrive while it runs.
func ask(runs: TokenBucket, key: i64, task: i64, go: Channel[i64], done: Channel[String]) {
    let _ = <-go
    let answer = PAGES.run(key, func() {
        let _ = runs.try_take(1)
        clock_system().sleep_millis(500)
        f"page {key} made by {task}"
    })
    done <- answer
}

public func main() {
    let runs = token_bucket(1000, 0, clock_manual())
    var wave = 0
    while wave < 2 {
        scope {
            let go: Channel[i64] = channel(32)
            let done: Channel[String] = channel(32)
            var task = 0
            while task < 32 {
                spawn ask(runs, task % 4, task, go, done)
                task += 1
            }
            var started = 0
            while started < 32 {
                go <- 0
                started += 1
            }
            let answers: [String] = []
            var n = 0
            while n < 32 {
                let answer = <-done
                var seen = false
                var i = 0
                while i < answers.len() {
                    if answers[i] == answer { seen = true }
                    i += 1
                }
                if !seen { answers.push(answer) }
                n += 1
            }
            let different = answers.len()
            let left = runs.available()
            let waiting = PAGES.in_flight()
            println(f"wave {wave}: answers {different} left {left} running {waiting}")
        }
        wave += 1
    }
}
"#;

#[test]
fn tasks_that_ask_for_the_same_key_share_one_run_of_the_work() {
    // Four keys, eight askers each: four runs and four answers a wave, and
    // nothing is kept from the first wave for the second.
    let expected = "wave 0: answers 4 left 996 running 0\nwave 1: answers 4 left 992 running 0\n";
    assert_eq!(run(FLIGHTS, false), expected);
    assert_eq!(run(FLIGHTS, true), expected);
}

const HEALTH: &str = r#"
import std.health.health.{Health, HealthState, health_checks}
import std.time.clock.{Clock, clock_manual}

func show(health: Health, step: String) {
    let code = health.status_code()
    let body = health.to_json()
    println(f"{step} {code} {body}")
}

// Eight tasks report one part each, over and over.
func report(health: Health, name: String, done: Channel[i64]) {
    var i = 0
    var known = 0
    while i < 2000 {
        if health.report(name, HealthState.Up, "") { known += 1 }
        i += 1
    }
    done <- known
}

public func main() {
    let clock = clock_manual()
    let health = health_checks(clock)
    show(health, "empty")
    let added = health.add("db", true, 100)
    let again = health.add("db", false, 0)
    let cache = health.add("cache", false, 0)
    println(f"added {added} {again} {cache}")
    show(health, "silent")
    let _ = health.report("db", HealthState.Up, "")
    let _ = health.report("cache", HealthState.Down, "refused \"x\"\n")
    show(health, "optional down")
    clock.advance_millis(101)
    show(health, "stale")
    let _ = health.report("db", HealthState.Degraded, "slow")
    let _ = health.report("cache", HealthState.Up, "")
    show(health, "degraded")
    let unknown = health.report("queue", HealthState.Up, "")
    println(f"unknown {unknown}")
    health.drain()
    show(health, "draining")

    let busy = health_checks(clock)
    scope {
        let done: Channel[i64] = channel(8)
        var task = 0
        while task < 8 {
            let name = f"part {task}"
            let _ = busy.add(name, true, 0)
            spawn report(busy, name, done)
            task += 1
        }
        var known = 0
        var n = 0
        while n < 8 {
            known += <-done
            n += 1
        }
        let ready = busy.ready()
        println(f"reports {known} ready {ready}")
    }
}
"#;

#[test]
fn a_service_is_ready_only_while_its_required_parts_report() {
    let db = |status: &str, reason: &str| serde_json::json!({"name": "db", "status": status, "required": true, "reason": reason});
    let cache = |status: &str, reason: &str| serde_json::json!({"name": "cache", "status": status, "required": false, "reason": reason});
    let whole = |status: &str, ready: bool, parts: Vec<serde_json::Value>| serde_json::json!({"status": status, "ready": ready, "components": parts});
    let expected = [
        ("empty", 200, whole("up", true, vec![])),
        (
            "silent",
            503,
            whole(
                "down",
                false,
                vec![db("down", "no report yet"), cache("down", "no report yet")],
            ),
        ),
        (
            "optional down",
            200,
            whole(
                "degraded",
                true,
                vec![db("up", ""), cache("down", "refused \"x\"\n")],
            ),
        ),
        (
            "stale",
            503,
            whole(
                "down",
                false,
                vec![
                    db("down", "no report in time"),
                    cache("down", "refused \"x\"\n"),
                ],
            ),
        ),
        (
            "degraded",
            200,
            whole(
                "degraded",
                true,
                vec![db("degraded", "slow"), cache("up", "")],
            ),
        ),
        (
            "draining",
            503,
            whole(
                "degraded",
                false,
                vec![db("degraded", "slow"), cache("up", "")],
            ),
        ),
    ];
    let output = run(HEALTH, false);
    let mut lines = output.lines();
    let mut shown = expected.iter();
    let mut check = |line: &str| {
        let (step, code, body) = shown.next().unwrap();
        let prefix = format!("{step} {code} ");
        let text = line
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("expected `{prefix}..`, got `{line}`"));
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(text).unwrap(),
            body
        );
    };
    check(lines.next().unwrap());
    assert_eq!(lines.next(), Some("added true false true"));
    for _ in 0..4 {
        check(lines.next().unwrap());
    }
    assert_eq!(lines.next(), Some("unknown false"));
    check(lines.next().unwrap());
    assert_eq!(lines.next(), Some("reports 16000 ready true"));
}

#[cfg(unix)]
const LIMITS: &str = r#"
import std.process.process.{Command, command, output_within, run_within, LimitError, Captured, STDIO_PIPE}

func shell(script: str) -> Command {
    let sh = command("sh")
    sh.arg("-c")
    sh.arg(script)
    sh
}

func show(name: str, result: Result[Captured, LimitError]) {
    match result {
        Result.Ok(done) -> {
            let code = done.status.code
            let out = done.stdout.len()
            let err = done.stderr.len()
            println(f"{name}: exit {code}, {out} and {err} bytes")
        },
        Result.Err(error) -> match error {
            LimitError.TimedOut -> println(f"{name}: timed out"),
            LimitError.TooMuchOutput -> println(f"{name}: too much output"),
            LimitError.Failed(_) -> println(f"{name}: failed"),
        },
    }
}

public func main() {
    show("both", output_within(shell("printf hello; exit 3"), 20000, 1000))
    let piped = shell("printf out; printf error >&2")
    piped.stderr(STDIO_PIPE())
    show("stderr", output_within(piped, 20000, 1000))
    show("exact", output_within(shell("printf 12345678"), 20000, 8))
    show("over", output_within(shell("printf 123456789"), 20000, 8))
    show("endless", output_within(shell("yes"), 20000, 100000))
    show("large", output_within(shell("yes | head -c 300000"), 20000, 1000000))
    show("slow", output_within(shell("sleep 30"), 300, 1000))
    // The shell ends at once; what it started holds the pipe open.
    show("left behind", output_within(shell("sleep 30 & printf x"), 300, 1000))
    // Closing stdout does not end the child.
    show("silent", output_within(shell("exec >&-; sleep 30"), 300, 1000))
    // A grandchild that would write a file later must die with its parent.
    show("group", output_within(shell("(sleep 1; : > marker) & sleep 30"), 300, 1000))
    show("missing", output_within(command("no-such-program-here"), 1000, 10))
    match run_within(shell("exit 7"), 20000) {
        Result.Ok(status) -> {
            let code = status.code
            println(f"run: exit {code}")
        },
        Result.Err(_) -> println("run: error"),
    }
    let waited = output_within(shell("sleep 2; test -e marker && echo alive"), 20000, 100)
    show("marker", waited)
}
"#;

#[cfg(unix)]
#[test]
fn a_child_that_passes_a_limit_is_killed_with_what_it_started() {
    let started = std::time::Instant::now();
    let expected = "both: exit 3, 5 and 0 bytes\n\
                    stderr: exit 0, 3 and 5 bytes\n\
                    exact: exit 0, 8 and 0 bytes\n\
                    over: too much output\n\
                    endless: too much output\n\
                    large: exit 0, 300000 and 0 bytes\n\
                    slow: timed out\n\
                    left behind: timed out\n\
                    silent: timed out\n\
                    group: timed out\n\
                    missing: failed\n\
                    run: exit 7\n\
                    marker: exit 1, 0 and 0 bytes\n";
    assert_eq!(run(LIMITS, false), expected);
    // Nothing waited for a `sleep 30`.
    assert!(started.elapsed() < std::time::Duration::from_secs(25));
}
