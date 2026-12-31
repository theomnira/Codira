//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - `Runtime::invoke_contained`: each kind of fault ends the call it happened
//!   in and nothing else, so the same runtime answers the next call.
#![cfg(unix)]

use std::time::{Duration, Instant};

use codira_runtime::{
    domain::STACK_CONTAINED, CancelHandle, FaultKind, InvokeArgs, Limits, Runtime,
};
use codira_test::CompileTestDriver;

const SOURCE: &str = r#"
public class Cell { value: i64, next: [Cell] }

public func add(a: i64, b: i64) -> i64 { a + b }

public func third(i: i64) -> i64 {
    let xs = [10, 20, 30]
    xs[i as usize]
}

public func over(a: i64, b: i64) -> i64 { a / b }

// Panics the runtime raises itself, not compiled code.
public func cut(n: i64) -> i64 {
    let whole = f"abc"
    let part = whole.slice(0, n)
    part.len() as i64
}

public func pieces(n: i64) -> i64 {
    let separator = if n == 0 { f"" } else { f"," }
    f"a,b".split(separator).len() as i64
}

@budget(fuel: 1000, check: runtime)
public func metered(n: i64) -> i64 {
    var i = 0
    while i < n {
        i += 1
    }
    i
}

class Pair { a: i64, b: i64 }

@region
public func in_region(i: i64) -> i64 {
    let pair = Pair { a: 1, b: 2 }
    let xs = [pair.a, pair.b]
    xs[i as usize]
}

// Keeps every object it makes, so no collection can free enough.
public func hoard(n: i64) -> i64 {
    let kept: [Cell] = []
    var i = 0
    while i < n {
        kept.push(Cell { value: i, next: [] })
        i += 1
    }
    kept.len() as i64
}

// Recursion that neither allocates nor loops: nothing in it polls.
public func deep(n: i64, stop: i64) -> i64 {
    if n == stop { 0 } else { deep(n + 1, stop) * 3 + n }
}

// The same, allocating at every level.
public func deep_objects(n: i64, stop: i64) -> i64 {
    let here = Cell { value: n, next: [] }
    if n == stop { 0 } else { deep_objects(n + 1, stop) * 3 + here.value }
}

// The same, building a string at every level: the runtime's own frames, which
// are not Codira code, are as likely as any to be first to the end of it.
public func deep_text(n: i64, stop: i64) -> i64 {
    let here = f"level {n} of {stop}"
    if n == stop { 0 } else { deep_text(n + 1, stop) * 3 + here.len() as i64 }
}

public func tree(n: i64) -> i64 {
    if n < 2 { n } else { tree(n - 1) + tree(n - 2) }
}

// A chain the optimizer cannot fold.
func churn(n: i64) -> i64 {
    var i = 0
    var x = 1
    while i < n {
        x = (x * 6364136223846793005 + 1442695040888963407) ^ (x >> 29)
        i += 1
    }
    x | 1
}

let SLOW: i64 = churn(200000000)

public func slow() -> i64 { SLOW }

// A host is not held to `requires`: the entry check is what stops it.
@runtime_checked
public func checked(n: i64) -> i64 requires n > 0 { n }

public func spin(seed: i64) -> i64 {
    var x = seed
    while x != 0 || seed != 0 {
        x = x * 6364136223846793005 + 1442695040888963407
    }
    x
}
"#;

struct Driver {
    runtime: Runtime,
    _library: CompileTestDriver,
}

fn driver() -> Driver {
    let library = CompileTestDriver::from_file_with(SOURCE, |d| d.set_budget_enforcement(true));
    let builder = Runtime::builder(library.lib_path()).heap_limit(16 << 20);
    // Safety: the library was compiled just now.
    let runtime = unsafe { builder.finish() }.expect("the library loads");
    Driver {
        runtime,
        _library: library,
    }
}

/// The fault that ended `function`.
fn fault_of<A: InvokeArgs>(
    runtime: &Runtime,
    function: &str,
    arguments: A,
    limits: &Limits,
) -> (FaultKind, String) {
    match runtime.invoke_contained::<i64, A>(function, arguments, limits) {
        Ok(value) => panic!("`{function}` returned {value}"),
        Err(error) => {
            let fault = error.fault().unwrap_or_else(|| panic!("{error}"));
            (fault.kind, fault.report.clone())
        }
    }
}

fn sum(runtime: &Runtime, limits: &Limits) -> i64 {
    runtime
        .invoke_contained("add", (40i64, 2i64), limits)
        .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, (i64, i64)>| panic!("{e}"))
}

#[test]
fn a_panic_ends_the_call_and_not_the_process() {
    let driver = driver();
    let runtime = &driver.runtime;
    for limits in [Limits::new(), Limits::on_this_thread()] {
        for _ in 0..50 {
            let (kind, report) = fault_of(runtime, "third", (9i64,), &limits);
            assert_eq!(kind, FaultKind::Panic);
            assert!(report.contains("index out of bounds"), "{report}");
            let (kind, report) = fault_of(runtime, "over", (1i64, 0i64), &limits);
            assert_eq!(kind, FaultKind::Panic);
            assert!(report.contains("zero"), "{report}");
            assert_eq!(sum(runtime, &limits), 42);
        }
    }
}

#[test]
fn a_panic_the_runtime_raises_ends_the_call_too() {
    let driver = driver();
    let runtime = &driver.runtime;
    for limits in [Limits::new(), Limits::on_this_thread()] {
        for _ in 0..20 {
            let (kind, report) = fault_of(runtime, "cut", (9i64,), &limits);
            assert_eq!(kind, FaultKind::Panic, "{report}");
            let (kind, report) = fault_of(runtime, "pieces", (0i64,), &limits);
            assert_eq!(kind, FaultKind::Panic, "{report}");
            assert!(report.contains("empty separator"), "{report}");
            let (kind, report) = fault_of(runtime, "metered", (10_000i64,), &limits);
            assert_eq!(kind, FaultKind::Budget, "{report}");
            // A region the faulting call opened is closed behind it.
            let (kind, _) = fault_of(runtime, "in_region", (9i64,), &limits);
            assert_eq!(kind, FaultKind::Panic);
            for (function, argument, expected) in [
                ("cut", 2, 2),
                ("pieces", 1, 2),
                ("metered", 10, 10),
                ("in_region", 1, 2),
            ] {
                let value: i64 = runtime
                    .invoke_contained(function, (argument as i64,), &limits)
                    .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, (i64,)>| panic!("{e}"));
                assert_eq!(value, expected, "{function}");
            }
        }
    }
}

#[test]
fn running_out_of_memory_ends_the_call_and_frees_what_it_held() {
    let driver = driver();
    let runtime = &driver.runtime;
    for limits in [Limits::new(), Limits::on_this_thread()] {
        for _ in 0..3 {
            let (kind, report) = fault_of(runtime, "hoard", (100_000_000i64,), &limits);
            assert_eq!(kind, FaultKind::OutOfMemory);
            assert!(report.contains("out of memory"), "{report}");
            // What the abandoned call kept is garbage now.
            let kept: i64 = runtime
                .invoke_contained("hoard", (1000i64,), &limits)
                .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, (i64,)>| {
                    panic!("after {limits:?}: {e}")
                });
            assert_eq!(kept, 1000);
        }
    }
}

#[test]
fn a_stack_overflow_ends_the_call() {
    if !STACK_CONTAINED {
        let driver = driver();
        let refused = driver.runtime.invoke_contained::<i64, _>(
            "add",
            (1i64, 1i64),
            &Limits::new().stack(1 << 20),
        );
        assert!(refused.is_err(), "a limit that cannot be kept is refused");
        return;
    }
    let driver = driver();
    let runtime = &driver.runtime;
    let limits = Limits::new().stack(1 << 20);
    for function in ["deep_text"] {
        for _ in 0..10 {
            let (kind, _) = fault_of(runtime, function, (0i64, 100_000_000i64), &limits);
            assert_eq!(kind, FaultKind::StackOverflow, "{function}");
            assert_eq!(sum(runtime, &limits), 42);
        }
        // Recursion that fits is not disturbed.
        let shallow: i64 = runtime
            .invoke_contained(function, (0i64, 100i64), &limits)
            .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, (i64, i64)>| panic!("{e}"));
        let unguarded: i64 = runtime.invoke(function, (0i64, 100i64)).unwrap();
        assert_eq!(shallow, unguarded);
    }
}

#[test]
fn a_failed_run_time_check_ends_the_call() {
    // The trap is caught by the same handlers as a stack overflow.
    if !STACK_CONTAINED {
        return;
    }
    let driver = driver();
    let runtime = &driver.runtime;
    for limits in [Limits::new(), Limits::on_this_thread()] {
        for _ in 0..20 {
            let (kind, report) = fault_of(runtime, "checked", (0i64,), &limits);
            assert_eq!(kind, FaultKind::Panic);
            assert!(report.contains("run-time check"), "{report}");
            let kept: i64 = runtime
                .invoke_contained("checked", (5i64,), &limits)
                .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, (i64,)>| panic!("{e}"));
            assert_eq!(kept, 5);
        }
    }
}

#[test]
fn a_deadline_ends_a_loop() {
    let driver = driver();
    let runtime = &driver.runtime;
    let limits = Limits::new().deadline(Duration::from_millis(50));
    for _ in 0..5 {
        let start = Instant::now();
        let (kind, _) = fault_of(runtime, "spin", (1i64,), &limits);
        assert_eq!(kind, FaultKind::Deadline);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert_eq!(sum(runtime, &limits), 42);
    }
}

#[test]
fn a_deadline_ends_recursion_that_never_polls() {
    // Only the preemption signal reaches this, which Linux has.
    if !STACK_CONTAINED {
        return;
    }
    let driver = driver();
    let limits = Limits::new().deadline(Duration::from_millis(50));
    let (kind, _) = fault_of(&driver.runtime, "tree", (90i64,), &limits);
    assert_eq!(kind, FaultKind::Deadline);
    assert_eq!(sum(&driver.runtime, &limits), 42);
}

#[test]
fn an_initializer_the_call_was_ended_in_runs_again() {
    // Its counted loop has no poll, so only the signal reaches it.
    if !STACK_CONTAINED {
        return;
    }
    let driver = driver();
    let runtime = &driver.runtime;
    let brief = Limits::new().deadline(Duration::from_millis(20));
    let (kind, _) = fault_of(runtime, "slow", (), &brief);
    assert_eq!(kind, FaultKind::Deadline);
    // The `let` is neither stuck as being computed nor given up on.
    let value: i64 = runtime
        .invoke_contained("slow", (), &Limits::new())
        .unwrap_or_else(|e: codira_runtime::InvokeErr<'_, ()>| panic!("{e}"));
    assert_eq!(value & 1, 1, "the value the whole initializer computes");
}

#[test]
fn a_call_can_be_cancelled_from_another_thread() {
    let driver = driver();
    let runtime = &driver.runtime;
    let handle = CancelHandle::new();
    let limits = Limits::new().cancel_with(&handle);
    std::thread::scope(|scope| {
        let canceller = handle.clone();
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            canceller.cancel();
        });
        let (kind, _) = fault_of(runtime, "spin", (1i64,), &limits);
        assert_eq!(kind, FaultKind::Cancelled);
    });
    // The handle stays cancelled.
    let (kind, _) = fault_of(runtime, "spin", (1i64,), &limits);
    assert_eq!(kind, FaultKind::Cancelled);
    assert_eq!(sum(runtime, &Limits::new()), 42);
}

#[test]
fn faults_and_collections_on_other_threads_do_not_disturb_each_other() {
    let driver = driver();
    let runtime = &driver.runtime;
    let gc = runtime.gc();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = gc.collect_blocking();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let brief = Limits::new().deadline(Duration::from_millis(3));
        for _ in 0..100 {
            fault_of(runtime, "third", (3i64,), &Limits::new());
            fault_of(runtime, "spin", (1i64,), &brief);
            // A collection stopping the world as the stack runs out.
            if STACK_CONTAINED {
                let small = Limits::new()
                    .stack(256 << 10)
                    .deadline(Duration::from_millis(200));
                fault_of(runtime, "deep", (0i64, 100_000_000i64), &small);
            }
            assert_eq!(sum(runtime, &Limits::new()), 42);
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
    });
}
