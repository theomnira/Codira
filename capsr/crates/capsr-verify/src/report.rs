//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Check results of capsr-verify: pass, fail or skip with a reason, printed as they are recorded and summarized as one JSON object (SPEC S10.5, R10.4).

use std::io::Write;

use serde_json::{json, Map, Value};

/// Outcome class of one check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Skip => "skip",
        }
    }
}

/// Why a check stopped early.
#[derive(Debug)]
pub enum Stop {
    /// The kernel or the environment lacks something the check needs (R10.4).
    Skip(String),
    /// The system under test misbehaved.
    Fail(String),
}

impl From<String> for Stop {
    fn from(s: String) -> Self {
        Stop::Fail(s)
    }
}

impl From<&str> for Stop {
    fn from(s: &str) -> Self {
        Stop::Fail(s.to_string())
    }
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Self {
        Stop::Fail(format!("I/O error: {e}"))
    }
}

impl From<serde_json::Error> for Stop {
    fn from(e: serde_json::Error) -> Self {
        Stop::Fail(format!("JSON error: {e}"))
    }
}

/// Result of a check body: the pass detail, or why it stopped.
pub type R<T> = Result<T, Stop>;

/// Returns `Err(Stop::Fail(..))` unless the condition holds.
#[macro_export]
macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !($cond) {
            return Err($crate::report::Stop::Fail(format!($($arg)+)));
        }
    };
}

/// Returns `Err(Stop::Skip(..))`.
#[macro_export]
macro_rules! skip {
    ($($arg:tt)+) => {
        return Err($crate::report::Stop::Skip(format!($($arg)+)))
    };
}

/// One recorded check.
#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
}

/// Collects and prints checks.
#[derive(Default)]
pub struct Report {
    pub checks: Vec<Check>,
    /// Numbers worth keeping next to the verdicts (benchmarks, sizes).
    pub metrics: Map<String, Value>,
}

impl Report {
    /// Records a check and prints its line immediately.
    pub fn add(&mut self, name: &str, status: Status, detail: impl Into<String>) {
        let detail = detail.into();
        let tag = match status {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        };
        println!("[{tag}] {name}: {detail}");
        let _ = std::io::stdout().flush();
        self.checks.push(Check {
            name: name.to_string(),
            status,
            detail,
        });
    }

    /// Records the outcome of a check body.
    pub fn record(&mut self, name: &str, r: R<String>) {
        match r {
            Ok(d) => self.add(name, Status::Pass, d),
            Err(Stop::Skip(d)) => self.add(name, Status::Skip, d),
            Err(Stop::Fail(d)) => self.add(name, Status::Fail, d),
        }
    }

    /// Stores a metric.
    pub fn metric(&mut self, key: &str, v: Value) {
        self.metrics.insert(key.to_string(), v);
    }

    /// True when no check failed.
    pub fn ok(&self) -> bool {
        !self.checks.iter().any(|c| c.status == Status::Fail)
    }

    /// Number of checks with `status`.
    pub fn count(&self, status: Status) -> usize {
        self.checks.iter().filter(|c| c.status == status).count()
    }

    /// The summary object of SPEC S10.5 (plus `metrics` when any exist).
    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|c| json!({"name": c.name, "status": c.status.word(), "detail": c.detail}))
            .collect();
        let mut v = json!({"checks": checks, "ok": self.ok()});
        if !self.metrics.is_empty() {
            v["metrics"] = Value::Object(self.metrics.clone());
        }
        v
    }

    /// Prints the totals line and the JSON summary line; returns the exit code.
    pub fn finish(&self) -> std::process::ExitCode {
        println!(
            "summary: {} pass, {} fail, {} skip",
            self.count(Status::Pass),
            self.count(Status::Fail),
            self.count(Status::Skip)
        );
        println!("{}", self.to_json());
        if self.ok() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        }
    }
}
