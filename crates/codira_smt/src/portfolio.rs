//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Optional second and third solvers for the verifier's queries: cvc5,
//!   Bitwuzla and the `z3` command, run as separate processes on the same
//!   SMT-LIB2 text the proof cache and the certificate use.
//! - Discovery on `PATH` (or `CODIRA_CVC5` / `CODIRA_BITWUZLA` / `CODIRA_Z3`),
//!   a single run, and a race in which the first `unsat` wins and the others
//!   are killed.
//!
//! Soundness rules, all enforced here:
//! - A solver that is absent is absent: it contributes nothing, and a query no
//!   present solver proves stays unproven. Nothing is ever assumed.
//! - Only a clean `unsat` line is a proof. Anything else -- `sat`, `unknown`, a
//!   timeout, a crash, output that is not one of those words -- is "not proven
//!   by this solver".
//! - If one solver says `unsat` and another says `sat` for the same text, the
//!   result is [`Outcome::Disagreement`], which callers must treat as unproven
//!   and loud.
//!
//! The external solvers take wall-clock deadlines. A deadline makes *which*
//! queries get proved depend on machine load at the margin, which the
//! in-process Z3 `rlimit` never does, so the portfolio is opt-in.

use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

/// A solver this module knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Cvc5,
    Bitwuzla,
    Z3,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Bitwuzla, Kind::Cvc5, Kind::Z3];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Cvc5 => "cvc5",
            Kind::Bitwuzla => "bitwuzla",
            Kind::Z3 => "z3",
        }
    }

    fn env(self) -> &'static str {
        match self {
            Kind::Cvc5 => "CODIRA_CVC5",
            Kind::Bitwuzla => "CODIRA_BITWUZLA",
            Kind::Z3 => "CODIRA_Z3",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Kind::Cvc5 => &["--lang=smt2", "--no-interactive", "-"],
            Kind::Bitwuzla => &[],
            Kind::Z3 => &["-in", "-smt2"],
        }
    }

    /// Whether the text needs a `(set-logic ..)` line in front. Z3 does not;
    /// cvc5 and Bitwuzla take it as the cue for which theories to load.
    fn wants_logic(self) -> bool {
        !matches!(self, Kind::Z3)
    }
}

/// An installed solver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub kind: Kind,
    pub path: PathBuf,
    /// The first line of `--version`, for reports.
    pub version: String,
}

fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Finds `kind`: the executable named by its environment variable if that is
/// set, else its name on `PATH`. `None` when it is not there -- a missing
/// solver is not an error, it is a solver that is not in the portfolio.
pub fn find(kind: Kind) -> Option<Installed> {
    let path = match std::env::var_os(kind.env()).filter(|v| !v.is_empty()) {
        Some(explicit) => PathBuf::from(explicit),
        None => on_path(kind.name())?,
    };
    let output = Command::new(&path).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let text = if text.trim().is_empty() {
        String::from_utf8_lossy(&output.stderr).into_owned()
    } else {
        text.into_owned()
    };
    let version = text.lines().next().unwrap_or("").trim().to_string();
    // A program that does not even answer `--version` is not a solver.
    (output.status.success() || !version.is_empty()).then_some(Installed {
        kind,
        path,
        version,
    })
}

/// Every solver of `kinds` that is installed, in the order given.
pub fn discover(kinds: &[Kind]) -> Vec<Installed> {
    kinds.iter().filter_map(|&k| find(k)).collect()
}

/// What one solver said about one query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Unsat,
    Sat,
    /// `unknown`, a timeout, a cancel, a crash or unreadable output.
    Unknown(String),
}

/// The logic line for `text`: bit-vector-and-boolean queries get `QF_BV`;
/// anything with arrays or functions of arguments gets `ALL`.
fn logic_for(text: &str) -> &'static str {
    let functions = text
        .lines()
        .any(|l| l.starts_with("(declare-fun") && !l.contains(" () "));
    if text.contains("(Array ") || text.contains("Int") || functions {
        "ALL"
    } else {
        "QF_BV"
    }
}

fn parse(output: &str) -> Answer {
    match output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("(error") && !l.starts_with(';'))
    {
        Some("unsat") => Answer::Unsat,
        Some("sat") => Answer::Sat,
        Some("unknown") => Answer::Unknown("unknown".to_string()),
        Some(other) => Answer::Unknown(format!("unreadable answer `{other}`")),
        None => Answer::Unknown("no answer".to_string()),
    }
}

/// Decides `text` with `solver`, giving up at `deadline` or when `cancel`
/// becomes true (the process is killed either way).
pub fn run(
    solver: &Installed,
    text: &str,
    deadline: Duration,
    cancel: &AtomicBool,
) -> (Answer, Duration) {
    let started = Instant::now();
    let mut script = String::new();
    if solver.kind.wants_logic() {
        script.push_str(&format!("(set-logic {})\n", logic_for(text)));
    }
    script.push_str(text);
    let spawned = Command::new(&solver.path)
        .args(solver.kind.args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            return (
                Answer::Unknown(format!("could not start {}: {e}", solver.kind.name())),
                started.elapsed(),
            )
        }
    };
    // Both pipes move to their own threads so a large query or a chatty
    // solver cannot deadlock against the other side.
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });

    let mut killed = false;
    let answer = loop {
        match rx.recv_timeout(Duration::from_millis(2)) {
            Ok(out) => {
                let _ = child.wait();
                break parse(&out);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if cancel.load(Ordering::Relaxed) || started.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    killed = true;
                    break Answer::Unknown(if cancel.load(Ordering::Relaxed) {
                        "cancelled".to_string()
                    } else {
                        format!("no answer within {}s", deadline.as_secs())
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.wait();
                break Answer::Unknown("the solver closed its output".to_string());
            }
        }
    };
    // A killed solver may have left a grandchild holding the pipes open;
    // its threads end when the pipes do, and are not waited for.
    if !killed {
        let _ = writer.join();
        let _ = reader.join();
    }
    (answer, started.elapsed())
}

/// Decides `text` with the in-process Z3 under `rlimit`: the baseline every
/// external solver is measured against. The time includes parsing.
pub fn run_in_process(text: &str, rlimit: u32) -> (Answer, Duration) {
    let started = Instant::now();
    let ctx = crate::Context::new();
    ctx.set_rlimit(rlimit);
    let answer = match ctx.parse_smtlib2(text) {
        Err(e) => Answer::Unknown(e),
        Ok(assertions) => {
            let solver = ctx.solver();
            for a in assertions {
                solver.assert(a);
            }
            match solver.check_detailed() {
                crate::CheckOutcome::Unsat => Answer::Unsat,
                crate::CheckOutcome::Sat => Answer::Sat,
                crate::CheckOutcome::Unknown(r) => Answer::Unknown(r.to_string()),
            }
        }
    };
    (answer, started.elapsed())
}

/// The verdict of a race.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `solver` said `unsat` and no solver that answered said `sat`.
    Proved { solver: Kind, took: Duration },
    /// No solver proved it.
    NotProved(Vec<(Kind, Answer)>),
    /// Two solvers contradict each other. A bug in one of them (or in this
    /// module); never a proof.
    Disagreement { unsat: Kind, sat: Kind },
}

/// Runs every solver of `solvers` on `text` at once. The first `unsat` ends
/// the race and the rest are killed; if none says `unsat`, waits for all.
/// Answers that arrive before the race ends are checked against each other.
pub fn race(solvers: &[Installed], text: &str, deadline: Duration) -> Outcome {
    if solvers.is_empty() {
        return Outcome::NotProved(Vec::new());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    std::thread::scope(|scope| {
        for solver in solvers {
            let tx = tx.clone();
            let cancel = Arc::clone(&cancel);
            scope.spawn(move || {
                let (answer, _) = run(solver, text, deadline, &cancel);
                let _ = tx.send((solver.kind, answer));
            });
        }
        drop(tx);
        let mut answers: Vec<(Kind, Answer)> = Vec::new();
        let mut winner: Option<(Kind, Duration)> = None;
        for (kind, answer) in rx.iter() {
            if answer == Answer::Unsat && winner.is_none() {
                winner = Some((kind, started.elapsed()));
                cancel.store(true, Ordering::Relaxed);
            }
            answers.push((kind, answer));
        }
        let sat = answers.iter().find(|(_, a)| *a == Answer::Sat);
        let unsat = answers.iter().find(|(_, a)| *a == Answer::Unsat);
        if let (Some((s, _)), Some((u, _))) = (sat, unsat) {
            return Outcome::Disagreement { unsat: *u, sat: *s };
        }
        match winner {
            Some((solver, took)) => Outcome::Proved { solver, took },
            None => Outcome::NotProved(answers),
        }
    })
}

/// What the verifier does with external solvers when Z3 gives up.
#[derive(Debug, Clone)]
pub struct Config {
    pub solvers: Vec<Installed>,
    pub deadline: Duration,
}

static GLOBAL: std::sync::RwLock<Option<Arc<Config>>> = std::sync::RwLock::new(None);
static PROVED_BY: std::sync::Mutex<std::collections::BTreeMap<Kind, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Installs (or removes) the fallback portfolio the verifier consults.
pub fn set_global(config: Option<Config>) {
    *GLOBAL.write().unwrap() = config.filter(|c| !c.solvers.is_empty()).map(Arc::new);
}

pub fn global() -> Option<Arc<Config>> {
    GLOBAL.read().unwrap().clone()
}

/// How many queries each solver proved after Z3 gave up.
pub fn proved_by() -> Vec<(Kind, u64)> {
    PROVED_BY
        .lock()
        .unwrap()
        .iter()
        .map(|(k, v)| (*k, *v))
        .collect()
}

/// What the fallback made of one query Z3 could not decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// Nothing is configured: the query stays unproven.
    NotConfigured,
    /// A configured solver proved it.
    Proved(Kind),
    /// No configured solver proved it.
    Unproven,
    /// Solvers contradict each other; reported, never a proof.
    Disagreement(String),
}

/// Asks the configured solvers about `text`, which Z3 failed to decide.
pub fn fallback(text: &str) -> Fallback {
    let Some(config) = global() else {
        return Fallback::NotConfigured;
    };
    match race(&config.solvers, text, config.deadline) {
        Outcome::Proved { solver, .. } => {
            *PROVED_BY.lock().unwrap().entry(solver).or_insert(0) += 1;
            Fallback::Proved(solver)
        }
        Outcome::NotProved(_) => Fallback::Unproven,
        Outcome::Disagreement { unsat, sat } => Fallback::Disagreement(format!(
            "{} says unsat and {} says sat",
            unsat.name(),
            sat.name()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Context;

    fn valid() -> String {
        let ctx = Context::new();
        let x = ctx.bv_var("x", 8);
        ctx.to_smtlib2(&[x.ult(ctx.bv_lit(3, 8))], x.ugt(ctx.bv_lit(5, 8)))
    }

    fn invalid() -> String {
        let ctx = Context::new();
        let x = ctx.bv_var("x", 8);
        ctx.to_smtlib2(&[x.ult(ctx.bv_lit(9, 8))], x.ugt(ctx.bv_lit(5, 8)))
    }

    #[test]
    fn parsing_accepts_only_the_three_words() {
        assert_eq!(parse("unsat\n"), Answer::Unsat);
        assert_eq!(parse("; hello\nsat\n"), Answer::Sat);
        assert!(matches!(parse("unknown"), Answer::Unknown(_)));
        assert!(matches!(parse("unsatisfiable"), Answer::Unknown(_)));
        assert!(matches!(parse("(error \"x\")\nunsat"), Answer::Unsat));
        assert!(matches!(parse(""), Answer::Unknown(_)));
    }

    #[test]
    fn a_missing_solver_is_not_found_and_proves_nothing() {
        std::env::set_var("CODIRA_BITWUZLA", "/nonexistent/bitwuzla");
        assert!(find(Kind::Bitwuzla).is_none());
        std::env::remove_var("CODIRA_BITWUZLA");
        assert_eq!(
            race(&[], &valid(), Duration::from_secs(1)),
            Outcome::NotProved(Vec::new())
        );
    }

    #[test]
    fn a_program_that_is_not_a_solver_proves_nothing() {
        // `true` ignores its input and prints nothing: no answer.
        let Some(path) = on_path("true") else { return };
        let fake = Installed {
            kind: Kind::Cvc5,
            path,
            version: String::new(),
        };
        let (answer, _) = run(
            &fake,
            &valid(),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        assert!(matches!(answer, Answer::Unknown(_)));
    }

    #[test]
    fn installed_solvers_agree_with_the_in_process_one() {
        let installed = discover(&Kind::ALL);
        for solver in &installed {
            let none = AtomicBool::new(false);
            let (a, _) = run(solver, &valid(), Duration::from_secs(20), &none);
            assert_eq!(a, Answer::Unsat, "{}", solver.kind.name());
            let (a, _) = run(solver, &invalid(), Duration::from_secs(20), &none);
            assert_eq!(a, Answer::Sat, "{}", solver.kind.name());
        }
        if !installed.is_empty() {
            assert!(matches!(
                race(&installed, &valid(), Duration::from_secs(20)),
                Outcome::Proved { .. }
            ));
            assert!(matches!(
                race(&installed, &invalid(), Duration::from_secs(20)),
                Outcome::NotProved(_)
            ));
        }
    }

    // The slow "solver" is a shell script.
    #[test]
    #[cfg(unix)]
    fn a_deadline_kills_a_slow_solver() {
        use std::os::unix::fs::PermissionsExt;
        // A "solver" that reads its input and then never answers.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow");
        std::fs::write(&path, "#!/bin/sh\ncat >/dev/null\nsleep 30\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake = Installed {
            kind: Kind::Z3,
            path,
            version: String::new(),
        };
        let started = Instant::now();
        let (answer, _) = run(
            &fake,
            &valid(),
            Duration::from_millis(100),
            &AtomicBool::new(false),
        );
        assert!(matches!(answer, Answer::Unknown(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
