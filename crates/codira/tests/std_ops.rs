//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Tests of `std.log.log` and `std.metrics.metrics` through the real `codira`
//!   binary: every log line is read back with a JSON parser, and the metrics
//!   are compared with the text written here by hand.

use std::process::{Command, Output};

use serde_json::{json, Value};

fn codira(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--color", "disable"])
        .current_dir(dir.path())
        .env(
            "CODIRA_STD_PATH",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        )
        .output()
        .expect("failed to spawn codira")
}

fn run(source: &str) -> (String, String) {
    let output = codira(source);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "codira run failed\n{stdout}\n{stderr}"
    );
    (stdout, stderr)
}

/// A record without its time, which must be a time of this century.
fn record(line: &str) -> Value {
    let mut value: Value =
        serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
    let time = value
        .as_object_mut()
        .unwrap()
        .remove("time")
        .and_then(|t| t.as_i64())
        .unwrap_or_else(|| panic!("no time: {line}"));
    assert!(time > 1_600_000_000_000, "{time}");
    value
}

const LOG: &str = r#"
import std.log.log.{Logger, Level, memory_logger, stderr_logger, str_field, int_field, float_field, bool_field, personal_field}

func print_lines(logger: Logger) {
    let lines = logger.lines()
    var i: usize = 0
    while i < lines.len() {
        println(lines[i])
        i += 1
    }
}

func worker(logger: Logger, task: i64, done: Channel[i64]) {
    let mine = logger.with_fields([int_field("task", task)])
    var i = 0
    while i < 50 {
        mine.info("step", [int_field("i", i)])
        i += 1
    }
    done <- 0
}

public func main() {
    let logger = memory_logger(Level.Info)
    logger.debug("not written", [])
    let quiet = logger.enabled(Level.Debug)
    let loud = logger.enabled(Level.Error)
    println(f"{quiet} {loud}")
    logger.info("plain", [])
    logger.warn("fields", [str_field("s", "a\"b\n{\"level\":\"forged\"}"), int_field("n", -7), float_field("x", 1.5), bool_field("ok", true)])
    logger.error("reserved", [str_field("level", "x"), str_field("message", "y"), int_field("time", 1)])
    logger.info("who", [personal_field("email", "a@example.com")])
    let careful = logger.hiding(["token"])
    careful.info("hidden", [str_field("token", "abc"), str_field("other", "shown")])
    logger.info("not hidden", [str_field("token", "abc")])
    logger.showing_personal().info("shown", [personal_field("email", "a@example.com")])
    careful.showing_personal().info("still hidden", [personal_field("token", "abc")])
    let request = logger.with_fields([str_field("request", "r1"), personal_field("user", "ann")])
    request.info("carried", [int_field("n", 1)])
    print_lines(logger)

    let shared = memory_logger(Level.Info)
    scope {
        let done: Channel[i64] = channel(8)
        var task = 0
        while task < 8 {
            spawn worker(shared, task, done)
            task += 1
        }
        var n = 0
        while n < 8 {
            let _ = <-done
            n += 1
        }
    }
    print_lines(shared)

    stderr_logger(Level.Warn).error("to standard error", [int_field("n", 1)])
}
"#;

#[test]
fn every_record_is_one_line_of_json_and_redacted_fields_stay_out() {
    let (stdout, stderr) = run(LOG);
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some("false true"));
    let expected = [
        json!({"level": "info", "message": "plain"}),
        json!({"level": "warn", "message": "fields", "s": "a\"b\n{\"level\":\"forged\"}", "n": -7, "x": 1.5, "ok": true}),
        json!({"level": "error", "message": "reserved", "field.level": "x", "field.message": "y", "field.time": 1}),
        json!({"level": "info", "message": "who", "email": "[redacted]"}),
        json!({"level": "info", "message": "hidden", "token": "[redacted]", "other": "shown"}),
        json!({"level": "info", "message": "not hidden", "token": "abc"}),
        json!({"level": "info", "message": "shown", "email": "a@example.com"}),
        json!({"level": "info", "message": "still hidden", "token": "[redacted]"}),
        json!({"level": "info", "message": "carried", "request": "r1", "user": "[redacted]", "n": 1}),
    ];
    for want in &expected {
        assert_eq!(&record(lines.next().unwrap()), want);
    }
    // Eight tasks, fifty records each: all there, none torn, and each task's
    // in the order it wrote them.
    let mut next = [0i64; 8];
    for line in lines {
        let value = record(line);
        let task = value["task"].as_i64().unwrap() as usize;
        assert_eq!(value["i"].as_i64(), Some(next[task]), "{line}");
        next[task] += 1;
    }
    assert_eq!(next, [50; 8]);
    let on_stderr: Vec<&str> = stderr.lines().filter(|l| l.starts_with('{')).collect();
    assert_eq!(on_stderr.len(), 1, "{stderr}");
    assert_eq!(
        record(on_stderr[0]),
        json!({"level": "error", "message": "to standard error", "n": 1})
    );
}

#[test]
fn a_secret_cannot_be_logged() {
    let output = codira(
        r#"
import std.log.log.{Level, memory_logger, int_field}

func leak(pin: secret i64) {
    memory_logger(Level.Info).info("pin", [int_field("pin", pin)])
}

public func main() {
    leak(1234)
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a secret was logged");
    assert!(stderr.contains("secret"), "{stderr}");
}

const METRICS: &str = r#"
import std.metrics.metrics.{Metrics, Counter, Histogram, metrics_registry, label}

func work(metrics: Metrics, done: Channel[i64]) {
    let calls = metrics.counter("calls_total", "Calls.", [])!
    let times = metrics.histogram("seconds", "Time taken.", [], [0.5, 1.0])!
    var i = 0
    while i < 1000 {
        calls.add(1)
        times.observe(if i % 4 == 0 { 0.5 } else if i % 4 == 1 { 0.75 } else if i % 4 == 2 { 2.0 } else { 0.25 })
        i += 1
    }
    done <- 0
}

public func main() {
    let metrics = metrics_registry()
    let get = metrics.counter("requests_total", "Requests \\ served.\nAll of them.", [label("path", "/a\"b\\c\n"), label("method", "GET")])!
    get.add(2)
    let same = metrics.counter("requests_total", "ignored", [label("method", "GET"), label("path", "/a\"b\\c\n")])!
    same.add(3)
    let post = metrics.counter("requests_total", "ignored", [label("method", "POST")])!
    post.add(1)
    let open = metrics.gauge("open", "Open now.", [])!
    open.set(5.0)
    open.add(-1.5)

    let refused = [
        if let _ = metrics.gauge("requests_total", "", []) { 0 } else { 1 },
        if let _ = metrics.counter("2x", "", []) { 0 } else { 1 },
        if let _ = metrics.counter("", "", []) { 0 } else { 1 },
        if let _ = metrics.counter("a b", "", []) { 0 } else { 1 },
        if let _ = metrics.counter("ok", "", [label("a:b", "")]) { 0 } else { 1 },
        if let _ = metrics.counter("ok", "", [label("a", "1"), label("a", "2")]) { 0 } else { 1 },
        if let _ = metrics.histogram("h", "", [label("le", "1")], []) { 0 } else { 1 },
        if let _ = metrics.histogram("h", "", [], [1.0, 1.0]) { 0 } else { 1 },
    ]
    var i: usize = 0
    var total = 0
    while i < refused.len() {
        total += refused[i]
        i += 1
    }
    println(f"refused {total}")

    scope {
        let done: Channel[i64] = channel(8)
        var task = 0
        while task < 8 {
            spawn work(metrics, done)
            task += 1
        }
        var n = 0
        while n < 8 {
            let _ = <-done
            n += 1
        }
    }
    // Many more series than there are locks: the registry holds its own lock
    // while it reads each of them.
    var k = 0
    while k < 600 {
        let value = f"{k}"
        metrics.counter("many_total", "Many.", [label("k", value)])!.add(1)
        k += 1
    }
    let text = metrics.render()
    print(text)
}
"#;

#[test]
fn metrics_are_written_in_the_prometheus_format() {
    let (stdout, _) = run(METRICS);
    let mut expected = String::from(
        "refused 8\n\
         # HELP requests_total Requests \\\\ served.\\nAll of them.\n\
         # TYPE requests_total counter\n\
         requests_total{method=\"GET\",path=\"/a\\\"b\\\\c\\n\"} 5\n\
         requests_total{method=\"POST\"} 1\n\
         # HELP open Open now.\n\
         # TYPE open gauge\n\
         open 3.5\n\
         # HELP calls_total Calls.\n\
         # TYPE calls_total counter\n\
         calls_total 8000\n\
         # HELP seconds Time taken.\n\
         # TYPE seconds histogram\n\
         seconds_bucket{le=\"0.5\"} 4000\n\
         seconds_bucket{le=\"1.0\"} 6000\n\
         seconds_bucket{le=\"+Inf\"} 8000\n\
         seconds_sum 7000.0\n\
         seconds_count 8000\n\
         # HELP many_total Many.\n\
         # TYPE many_total counter\n",
    );
    for k in 0..600 {
        expected.push_str(&format!("many_total{{k=\"{k}\"}} 1\n"));
    }
    assert_eq!(stdout, expected);
}
