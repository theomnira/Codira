//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - End-to-end tests for `select`: programs that wait on several channel
//!   operations at once, compiled and run on the runtime's worker pool.
//!
//! Every assertion is on values computed from what the selects received, and
//! every test runs under a hard timeout so a select that never wakes fails
//! instead of hanging the suite.
use std::{sync::mpsc, thread, time::Duration};

#[cfg(unix)]
use codira_runtime::Limits;
use codira_test::CompileAndRunTestDriver;

const SOURCE: &str = r#"
    func produce(dest: Channel[i64], from: i64, count: i64) {
        var i = 0;
        while i < count {
            dest <- from + i;
            i += 1;
        }
    }

    public func fan_in(n: i64) -> i64 {
        scope {
            let a = channel(4);
            let b = channel(4);
            let c = channel(4);
            spawn produce(a, 0, n);
            spawn produce(b, 1000, n);
            spawn produce(c, 1000000, n);
            var total = 0;
            var got = 0;
            while got < 3 * n {
                select {
                    v = <-a -> total += v,
                    v = <-b -> total += v,
                    v = <-c -> total += v,
                };
                got += 1;
            };
            total
        }
    }

    public func fairness(rounds: i32) -> i32 {
        scope {
            let a = channel(1);
            let b = channel(1);
            a <- 1;
            b <- 2;
            var from_a = 0;
            var from_b = 0;
            var i = 0;
            while i < rounds {
                select {
                    v = <-a -> {
                        from_a += 1;
                        a <- v
                    },
                    v = <-b -> {
                        from_b += 1;
                        b <- v
                    },
                };
                i += 1;
            };
            if from_a < from_b { from_a } else { from_b }
        }
    }

    public func poll(fill: bool) -> i32 {
        scope {
            let a = channel(1);
            if fill {
                a <- 5
            };
            select {
                v = <-a -> v,
                default -> -1,
            }
        }
    }

    public func try_send() -> i32 {
        scope {
            let a = channel(1);
            var sent = 0;
            var skipped = 0;
            var i = 0;
            while i < 3 {
                select {
                    a <- i -> sent += 1,
                    default -> skipped += 1,
                };
                i += 1;
            };
            sent * 10 + skipped
        }
    }

    func double(input: Channel[i32], output: Channel[i32], n: i32) {
        var i = 0;
        while i < n {
            let x = <-input;
            output <- x * 2;
            i += 1;
        }
    }

    public func pipeline(n: i32) -> i32 {
        scope {
            let input = channel(1);
            let output = channel(1);
            spawn double(input, output, n);
            var next = 0;
            var received = 0;
            var total = 0;
            while received < n {
                if next < n {
                    select {
                        input <- next -> next += 1,
                        v = <-output -> {
                            total += v;
                            received += 1
                        },
                    }
                } else {
                    total += <-output;
                    received += 1;
                }
            };
            total
        }
    }

    func first_of(a: Channel[i64], b: Channel[i64], results: Channel[i64]) {
        let v = select {
            x = <-a -> x,
            y = <-b -> y + 100,
        };
        results <- v
    }

    public func selecting_tasks(n: i64) -> i64 {
        scope {
            let a = channel(1);
            let b = channel(1);
            let results = channel(64);
            var i = 0;
            while i < n {
                spawn first_of(a, b, results);
                i += 1;
            };
            i = 0;
            while i < n {
                if i % 2 == 0 {
                    a <- i
                } else {
                    b <- i
                };
                i += 1;
            };
            var total = 0;
            i = 0;
            while i < n {
                total += <-results;
                i += 1;
            };
            total
        }
    }

    func reply_later(out: Channel[i64], value: i64) { out <- value }

    // -1 for the timeout that found nothing, then the reply.
    public func times_out_then_receives(value: i64) -> i64 {
        scope {
            let replies = channel(1);
            let first = select {
                v = <-replies -> v,
                after(20) -> -1,
            };
            spawn reply_later(replies, value);
            let second = select {
                v = <-replies -> v,
                after(60000) -> -2,
            };
            first * 1000 + second
        }
    }

    public func only_a_timer(millis: u64) -> u64 {
        select { after(millis) -> millis + 1 }
    }

    func total_of(jobs: Channel[i64], done: Channel[i64]) {
        var total = 0;
        loop {
            let j = <-jobs;
            if j < 0 { break };
            total += j;
        };
        done <- total
    }

    // One channel and one task per worker, their number chosen by the caller.
    public func fan_out(workers: usize, jobs: i64) -> i64 {
        scope {
            let inboxes = channels(workers, 2);
            let done = channel(1);
            var w: usize = 0;
            while w < inboxes.len() {
                spawn total_of(inboxes[w], done);
                w += 1;
            };
            var j = 0;
            while j < jobs {
                inboxes[(j as usize) % workers] <- j;
                j += 1;
            };
            var total = 0;
            w = 0;
            while w < workers {
                inboxes[w] <- -1;
                total += <-done;
                w += 1;
            };
            total
        }
    }

    // Elements that hold references stay alive while they are queued.
    public func queued_text(n: usize) -> usize {
        scope {
            let all = channels(n, 1);
            var i: usize = 0;
            while i < n {
                all[i] <- "item".to_string();
                i += 1;
            };
            var churn: usize = 0;
            while churn < 20000 {
                let dropped = "garbage".to_string();
                churn += dropped.len() / 7;
            };
            var total: usize = 0;
            i = 0;
            while i < n {
                let s = <-all[i];
                total += s.len();
                i += 1;
            };
            total
        }
    }

    public func send_to(index: usize) -> i64 {
        scope {
            let all = channels(2, 1);
            all[index] <- 1;
            <-all[index]
        }
    }

    // A full channel refuses the send until the timer fires.
    public func send_times_out() -> i64 {
        scope {
            let a = channel(1);
            a <- 1;
            select {
                a <- 2 -> 0,
                after(10) -> <-a,
            }
        }
    }
    "#;

/// Builds the program and runs `test` against it on another thread, failing
/// if the whole thing takes more than two minutes.
fn with_driver(test: impl FnOnce(&CompileAndRunTestDriver) + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let driver = CompileAndRunTestDriver::new(SOURCE, |builder| builder)
            .expect("Failed to build test driver");
        test(&driver);
        let _ = done.send(());
    });
    match finished.recv_timeout(Duration::from_secs(120)) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the test did not finish in two minutes"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the test failed"),
    }
}

/// Three producers, one consumer selecting over their channels: every value
/// arrives exactly once.
#[test]
fn select_fans_in_several_producers() {
    with_driver(|driver| {
        let total: i64 = driver.runtime.invoke("fan_in", (200i64,)).unwrap();
        let n = 200i64;
        let series = n * (n - 1) / 2;
        assert_eq!(
            total,
            series + (1000 * n + series) + (1_000_000 * n + series)
        );
    });
}

/// Both arms are ready on every round; each is chosen a fair share of the
/// time rather than the first listed every time.
#[test]
fn select_is_fair_between_ready_arms() {
    with_driver(|driver| {
        let fewer: i32 = driver.runtime.invoke("fairness", (4000i32,)).unwrap();
        assert!(
            fewer > 1500,
            "one arm was chosen only {fewer} times of 4000"
        );
    });
}

/// `default` runs exactly when no operation can proceed, for receives and
/// for sends.
#[test]
fn select_default_arm() {
    with_driver(|driver| {
        let value: i32 = driver.runtime.invoke("poll", (false,)).unwrap();
        assert_eq!(value, -1);
        let value: i32 = driver.runtime.invoke("poll", (true,)).unwrap();
        assert_eq!(value, 5);
        // The one-slot channel takes the first send; the other two find it
        // full and take `default`.
        let value: i32 = driver.runtime.invoke("try_send", ()).unwrap();
        assert_eq!(value, 12);
    });
}

/// Send and receive arms in one select, against a task that doubles what
/// it is sent: the select feeds it while it can and drains it when it must.
#[test]
fn select_mixes_sends_and_receives() {
    with_driver(|driver| {
        let total: i32 = driver.runtime.invoke("pipeline", (50i32,)).unwrap();
        assert_eq!(total, 2 * (0..50).sum::<i32>());
    });
}

/// Tasks block in a select until the main function sends; each is woken
/// and takes exactly one value.
#[test]
fn tasks_block_in_select() {
    with_driver(|driver| {
        let total: i64 = driver.runtime.invoke("selecting_tasks", (40i64,)).unwrap();
        let evens: i64 = (0..40).filter(|i| i % 2 == 0).sum();
        let odds: i64 = (0..40).filter(|i| i % 2 == 1).map(|i| i + 100).sum();
        assert_eq!(total, evens + odds);
    });
}

/// `after` runs when nothing could proceed in time, and only then: a value
/// that arrives first wins over a long timeout.
#[test]
fn select_after_times_out() {
    with_driver(|driver| {
        let started = std::time::Instant::now();
        let value: i64 = driver
            .runtime
            .invoke("times_out_then_receives", (7i64,))
            .unwrap();
        assert_eq!(value, -993);
        assert!(started.elapsed() >= Duration::from_millis(20));

        let started = std::time::Instant::now();
        let value: u64 = driver.runtime.invoke("only_a_timer", (30u64,)).unwrap();
        assert_eq!(value, 31);
        assert!(started.elapsed() >= Duration::from_millis(30));

        let kept: i64 = driver.runtime.invoke("send_times_out", ()).unwrap();
        assert_eq!(kept, 1);
    });
}

/// An array of channels made at run time: each element is a channel of its
/// own.
#[test]
fn channels_in_an_array() {
    with_driver(|driver| {
        for workers in [1usize, 7, 64] {
            let total: i64 = driver
                .runtime
                .invoke("fan_out", (workers, 1000i64))
                .unwrap();
            assert_eq!(total, 1000 * 999 / 2, "{workers} workers");
        }
        let length: usize = driver.runtime.invoke("queued_text", (500usize,)).unwrap();
        assert_eq!(length, 2000);
        let value: i64 = driver.runtime.invoke("send_to", (1usize,)).unwrap();
        assert_eq!(value, 1);
        // Past the end it panics like an array, which a contained call
        // (not available on Windows) turns into an error.
        #[cfg(unix)]
        {
            let error = driver
                .runtime
                .invoke_contained::<i64, _>("send_to", (5usize,), &Limits::default())
                .expect_err("index 5 of 2 channels");
            let report = &error.fault().expect("a fault").report;
            assert!(
                report.contains("the length is 2 but the index is 5"),
                "{report}"
            );
        }
    });
}
